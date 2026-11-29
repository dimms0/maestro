use std::{any::Any, collections::HashMap, sync::Arc, time::Instant};

use crate::{
    audio_params::AudioParameters,
    error::RendererError,
    event::{MaestroTimedEvent, sysex},
    helpers::{prepapre_cache_vec, sum_buffer},
    realtime::priority::Priority,
    renderer::{
        config::{
            EventProcessorConfig, PostProcessorConfig, RenderThreads, RendererConfig, SynthConfig,
        },
        event_processor::PortEventProcessor,
        port::{PortRenderer, PortSynthManager},
        post_processor::AudioPostProcessor,
        sender::PortEventSender,
        synth::{
            SoundFontHandle, SynthLibrary,
            bassmidi::{BASSMIDILib, BASSMIDISynth, parallel_threads},
            fluidsynth::{FluidSynthLib, FluidSynthSynth},
            kestrel::{KestrelLib, KestrelSynth},
            svms::{SVMSLib, SVMSSynth},
        },
    },
    soundfont::{SoundFont, SoundFontList},
    statistics::MaestroRenderStatistics,
};

pub mod config;
mod event_processor;
mod port;
mod post_processor;
pub mod sender;
mod synth;

pub use synth::kestrel::{KESTREL_VERSION, KestrelAdapter, kestrel_adapters};
pub use synth::probe::{LibraryStatus, SynthAvailability, probe_libraries};

use rayon::iter::{IndexedParallelIterator, IntoParallelRefMutIterator, ParallelIterator};

pub(crate) struct LoadedSoundFonts {
    ports: Vec<Vec<SoundFontHandle>>,
    // only held so what was prepared outlives the swap
    _prepared: Vec<Arc<dyn Any + Send + Sync>>,
}

pub(crate) struct MaestroRenderer {
    library: Arc<dyn SynthLibrary>,
    ports: Box<[PortRenderer]>,
    render_buffers: Box<[Vec<f32>]>,
    port_soundfonts: Box<[Vec<SoundFontHandle>]>,

    config: RendererConfig,
    evproc: Option<EventProcessorConfig>,
    postproc: Option<PostProcessorConfig>,
    audio_params: AudioParameters,
    post_proc: Option<AudioPostProcessor>,

    stats: Arc<MaestroRenderStatistics>,
    audio_dur_div: f32,
    audio_channels: usize,

    threadpool: Option<Arc<rayon::ThreadPool>>,
}

impl MaestroRenderer {
    pub fn new(
        port_count: u8,
        config: RendererConfig,
        audio_params: &AudioParameters,
        evproc: Option<EventProcessorConfig>,
        postproc: Option<PostProcessorConfig>,
        shared_pool: Option<Arc<rayon::ThreadPool>>,
    ) -> Result<Self, RendererError> {
        let mut ports = Vec::new();
        let library: Arc<dyn SynthLibrary> = match config.synth {
            SynthConfig::BASSMIDI(cfg) => {
                let library = BASSMIDILib::load()?;

                for i in 0..port_count {
                    let newsynth = BASSMIDISynth::new(library.clone(), &cfg, audio_params)?;
                    let port = PortSynthManager::<BASSMIDISynth>::new(
                        i,
                        newsynth,
                        evproc.clone(),
                        audio_params,
                    );
                    ports.push(PortRenderer::BASSMIDI(port));
                }

                library
            }
            SynthConfig::FluidSynth(cfg) => {
                let library = FluidSynthLib::load()?;

                for i in 0..port_count {
                    let newsynth = FluidSynthSynth::new(library.clone(), &cfg, audio_params)?;
                    let port = PortSynthManager::<FluidSynthSynth>::new(
                        i,
                        newsynth,
                        evproc.clone(),
                        audio_params,
                    );
                    ports.push(PortRenderer::FluidSynth(port));
                }

                library
            }
            SynthConfig::SVMS(cfg) => {
                let library = SVMSLib::load()?;

                for i in 0..port_count {
                    let newsynth = SVMSSynth::new(library.clone(), &cfg, audio_params)?;
                    let port = PortSynthManager::<SVMSSynth>::new(
                        i,
                        newsynth,
                        evproc.clone(),
                        audio_params,
                    );
                    ports.push(PortRenderer::SVMS(port));
                }

                library
            }
            SynthConfig::Kestrel(cfg) => {
                let library = KestrelLib::init()?;

                for i in 0..port_count {
                    let newsynth = KestrelSynth::new(library.clone(), &cfg, audio_params)?;
                    let port = PortSynthManager::<KestrelSynth>::new(
                        i,
                        newsynth,
                        evproc.clone(),
                        audio_params,
                    );
                    ports.push(PortRenderer::Kestrel(port));
                }

                library
            }
        };

        let audio_dur_div =
            audio_params.sample_rate as f32 * u16::from(audio_params.channels) as f32;

        let threadpool = match shared_pool {
            Some(pool) => Some(pool),
            None => build_threadpool(pool_threads(&config, port_count as usize))?,
        };
        let post_proc = postproc
            .map(|c| AudioPostProcessor::new(c, audio_params))
            .transpose()?;

        Ok(Self {
            library,
            ports: ports.into_boxed_slice(),
            render_buffers: vec![Vec::new(); port_count as usize].into_boxed_slice(),
            port_soundfonts: vec![Vec::new(); port_count as usize].into_boxed_slice(),
            config,
            evproc,
            postproc,
            audio_params: *audio_params,
            post_proc,
            stats: Arc::new(MaestroRenderStatistics::new()),
            audio_dur_div,
            audio_channels: audio_params.channels as usize,
            threadpool,
        })
    }

    pub fn process_timed_events<I>(&mut self, port: u8, events: I) -> Result<(), RendererError>
    where
        I: Iterator<Item = MaestroTimedEvent>,
    {
        let Some(portmgr) = self.ports.get_mut(port as usize) else {
            for event in events {
                sysex::release(&event.event);
            }

            return Err(RendererError::InvalidPort(port));
        };

        for event in events {
            portmgr.process_event(event);
        }

        Ok(())
    }

    pub fn render(&mut self, buffer: &mut [f32]) -> usize {
        let start = Instant::now();

        buffer.fill(0.0);
        let render_len = buffer.len();
        if render_len < self.audio_channels || !render_len.is_multiple_of(self.audio_channels) {
            return 0;
        }

        if let Some(pool) = &self.threadpool {
            let ports = &mut self.ports;
            let buffers = &mut self.render_buffers;
            let priority = Priority::current();

            pool.install(|| {
                ports
                    .par_iter_mut()
                    .zip(buffers.par_iter_mut())
                    .for_each(|(port, buf)| {
                        if let Some(priority) = priority {
                            priority.promote();
                        }
                        prepapre_cache_vec(buf, render_len, 0.0);
                        port.read_audio(buf);
                    });

                for buf in buffers {
                    sum_buffer(buf, buffer);
                }
            });
        } else {
            for (port, port_buffer) in self.ports.iter_mut().zip(self.render_buffers.iter_mut()) {
                prepapre_cache_vec(port_buffer, render_len, 0.0);
                port.read_audio(port_buffer);
            }

            for buf in self.render_buffers.iter_mut() {
                sum_buffer(buf, buffer);
            }
        }

        if let Some(p) = &mut self.post_proc {
            p.process(buffer);
        }

        let render_duration = start.elapsed().as_secs_f32();
        let audio_duration = render_len as f32 / self.audio_dur_div;
        self.stats
            .add_render_time(100.0 * render_duration / audio_duration);
        self.stats
            .set_voices(self.ports.iter().map(|p| p.voice_count()).sum());

        render_len
    }

    pub fn load_soundfonts(&mut self, list: &SoundFontList) -> Result<(), RendererError> {
        let loaded = self.soundfont_loader()(list)?;
        self.apply_soundfonts(loaded)
    }

    pub(crate) fn soundfont_loader(
        &self,
    ) -> impl FnOnce(&SoundFontList) -> Result<LoadedSoundFonts, RendererError> + use<> {
        let (library, synth, num_ports, sample_rate) = (
            self.library.clone(),
            self.config.synth,
            self.ports.len(),
            self.audio_params.sample_rate,
        );

        move |list| {
            let load_handles =
                |filtered: &[&SoundFont]| -> Result<Vec<SoundFontHandle>, RendererError> {
                    let mut vec = Vec::new();

                    for sf in filtered {
                        match library.load_soundfont_handle(&synth, sf) {
                            Ok(handle) => vec.push(handle),
                            Err(err) => {
                                for handle in vec.drain(..) {
                                    library.free_soundfont_handle(handle);
                                }
                                return Err(err);
                            }
                        }
                    }

                    Ok(vec)
                };

            let mut loaded_lists: HashMap<&str, Vec<SoundFontHandle>> = HashMap::new();
            let mut port_handles = Vec::with_capacity(num_ports);
            let mut prepared = Vec::new();

            for i in 0..num_ports {
                let list_name = list.port_assignments.get(&i).or(list.default_list.as_ref());

                if let Some(name) = list_name
                    && !loaded_lists.contains_key(name.as_str())
                {
                    let filtered = list.lists.get(name).map(|sfs| {
                        let supported = library.supported_soundfont_types();
                        sfs.iter()
                            .rev()
                            .filter(|sf| sf.enabled && supported.contains(&sf.font_type()))
                            .collect::<Vec<_>>()
                    });
                    let handles = filtered
                        .ok_or_else(|| {
                            RendererError::SoundFont(format!("Sub-list '{}' not found", name))
                        })
                        .and_then(|filtered| load_handles(&filtered))
                        .and_then(|handles| {
                            match library.prepare_soundfonts(&synth, sample_rate, &handles) {
                                Ok(keep) => {
                                    prepared.extend(keep);
                                    Ok(handles)
                                }
                                Err(err) => {
                                    for handle in handles {
                                        library.free_soundfont_handle(handle);
                                    }
                                    Err(err)
                                }
                            }
                        });

                    match handles {
                        Ok(handles) => loaded_lists.insert(name, handles),
                        Err(err) => {
                            for handle in loaded_lists.into_values().flatten() {
                                library.free_soundfont_handle(handle);
                            }
                            return Err(err);
                        }
                    };
                }

                let handles = list_name.and_then(|name| loaded_lists.get(name.as_str()));
                port_handles.push(handles.cloned().unwrap_or_default());
            }

            Ok(LoadedSoundFonts {
                ports: port_handles,
                _prepared: prepared,
            })
        }
    }

    pub(crate) fn apply_soundfonts(
        &mut self,
        loaded: LoadedSoundFonts,
    ) -> Result<(), RendererError> {
        let mut replaced = Vec::new();
        let mut res = Ok(());

        for (idx, handles) in loaded.ports.into_iter().enumerate() {
            res = self.ports[idx].set_soundfonts(&handles);
            if res.is_err() {
                break;
            }
            replaced.push(std::mem::replace(&mut self.port_soundfonts[idx], handles));
        }

        for handle in replaced.into_iter().flatten() {
            self.library.free_soundfont_handle(handle);
        }

        res
    }

    pub fn reset(&mut self) {
        for port in &mut self.ports {
            port.reset();
        }

        if let Some(p) = &mut self.post_proc {
            p.reset();
        }
    }

    pub(crate) fn reload_config(
        &mut self,
        config: RendererConfig,
        evproc: Option<EventProcessorConfig>,
        postproc: Option<PostProcessorConfig>,
    ) -> Result<bool, RendererError> {
        if config.synth != self.config.synth
            && (self.ports.is_empty()
                || !self
                    .ports
                    .iter_mut()
                    .all(|p| p.reload_config(&config.synth)))
        {
            return Ok(false);
        }

        let threads = pool_threads(&config, self.ports.len());
        if threads
            != self
                .threadpool
                .as_ref()
                .map_or(1, |p| p.current_num_threads())
        {
            self.threadpool = build_threadpool(threads)?;
        }

        if postproc != self.postproc {
            self.post_proc = postproc
                .map(|c| AudioPostProcessor::new(c, &self.audio_params))
                .transpose()?;
        }

        if evproc != self.evproc {
            for (i, port) in self.ports.iter_mut().enumerate() {
                let processor = evproc
                    .clone()
                    .map(|c| PortEventProcessor::new(i as u8, c, &self.audio_params));
                port.get_buffer().set_event_processor(processor);
                port.reset();
            }
        }

        self.config = config;
        self.evproc = evproc;
        self.postproc = postproc;
        Ok(true)
    }

    pub(crate) fn rebuild_threadpool(&mut self) -> Result<(), RendererError> {
        self.threadpool = build_threadpool(pool_threads(&self.config, self.ports.len()))?;
        Ok(())
    }

    pub fn get_statistics(&self) -> Arc<MaestroRenderStatistics> {
        self.stats.clone()
    }

    pub(crate) fn set_statistics(&mut self, stats: Arc<MaestroRenderStatistics>) {
        self.stats = stats;
    }

    pub(crate) fn get_port_senders(&self) -> Vec<Arc<PortEventSender>> {
        self.ports.iter().map(|p| p.get_buffer()).collect()
    }
}

pub fn pool_threads(config: &RendererConfig, port_count: usize) -> usize {
    let synth = match &config.synth {
        SynthConfig::BASSMIDI(cfg) => parallel_threads(cfg),
        _ => 0,
    };
    let ports = match config.render_threads {
        RenderThreads::Auto => std::thread::available_parallelism().map_or(1, |n| n.get()),
        RenderThreads::Fixed(threads) => threads,
    };
    ports.min(port_count).max(synth)
}

fn build_threadpool(threads: usize) -> Result<Option<Arc<rayon::ThreadPool>>, RendererError> {
    Ok((threads > 1)
        .then(|| {
            rayon::ThreadPoolBuilder::new()
                .num_threads(threads)
                // the synths render on these threads too, decaying tails would hit denormals
                .start_handler(|_| fundsp::denormal::prevent_denormals())
                .build()
                .map(Arc::new)
        })
        .transpose()?)
}
