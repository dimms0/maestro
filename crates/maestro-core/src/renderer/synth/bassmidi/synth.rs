use std::{
    cmp::Reverse,
    sync::Arc,
    time::{Duration, Instant},
};

use rayon::iter::{ParallelBridge, ParallelIterator};

use crate::{
    audio_params::AudioParameters,
    error::RendererError,
    event::{MaestroEvent, MaestroTimedEvent, sysex},
    helpers::{prepapre_cache_vec, sum_buffer},
    realtime::priority::Priority,
    renderer::{
        SoundFontHandle,
        config::bassmidi::BASSMIDIConfig,
        synth::{
            SynthModule,
            bassmidi::{BASSMIDILib, BASSMIDIStream},
        },
    },
};

struct Instance {
    stream: BASSMIDIStream,
    buffer: Vec<f32>,
    cost: Duration,
}

pub(crate) struct BASSMIDISynth {
    instances: Box<[Instance]>,

    divisor: usize,
    kbdiv: usize,
    parallel: bool,
    config: BASSMIDIConfig,
}

impl BASSMIDISynth {
    pub fn new(
        lib: Arc<BASSMIDILib>,
        config: &BASSMIDIConfig,
        audio_params: &AudioParameters,
    ) -> Result<Self, RendererError> {
        let mut instances = Vec::new();

        let threads = parallel_threads(config);
        let (count, kbdiv) = layout(config, threads);

        for i in 0..count {
            let stream_config = split_voices(config, i, count);
            let mut stream = BASSMIDIStream::initialize(lib.clone(), &stream_config, audio_params)?;

            if kbdiv > 0 && i / kbdiv == 9 {
                stream.set_drum_channel(9, true);
            }

            instances.push(Instance {
                stream,
                buffer: Vec::new(),
                cost: Duration::ZERO,
            });
        }

        Ok(Self {
            instances: instances.into_boxed_slice(),
            divisor: if kbdiv == 0 { count } else { kbdiv },
            kbdiv,
            parallel: threads > 1,
            config: *config,
        })
    }
}

pub(crate) fn parallel_threads(config: &BASSMIDIConfig) -> usize {
    match config.multithreading.map(|m| m.thread_count) {
        None | Some(1) => 0,
        Some(0) => std::thread::available_parallelism()
            .map(|v| v.get())
            .unwrap_or(4),
        Some(count) => count.min(128) as usize,
    }
}

fn layout(config: &BASSMIDIConfig, threads: usize) -> (usize, usize) {
    match config.multithreading {
        Some(mt) if mt.divide_channels && threads >= 16 => (threads / 16 * 16, threads / 16),
        // spare instances even out the load between the threads
        Some(mt) if mt.thread_count == 0 && threads > 1 => ((threads * 2).min(128), 0),
        _ => (threads.max(1), 0),
    }
}

fn split_voices(config: &BASSMIDIConfig, index: usize, instances: usize) -> BASSMIDIConfig {
    let instances = instances as u32;
    let index = index as u32;
    let base = config.voice_limit / instances;
    let extra = u32::from(index < config.voice_limit % instances);

    BASSMIDIConfig {
        voice_limit: (base + extra).max(1),
        ..*config
    }
}

impl SynthModule for BASSMIDISynth {
    type Config = BASSMIDIConfig;

    fn reload_config(&mut self, config: &BASSMIDIConfig) -> bool {
        // Threading decides the stream layout and the `sf_*` flags were baked
        // into the loaded soundfonts, everything else is a stream setting
        let fixed = |c: &BASSMIDIConfig| BASSMIDIConfig {
            voice_limit: 0,
            render_time_limit: 0.0,
            interpolation: Default::default(),
            disable_effects: false,
            fade_out_killing: false,
            note_off1: false,
            exclusive_keys: 0,
            ..*c
        };
        if fixed(&self.config) != fixed(config) {
            return false;
        }

        let count = self.instances.len();
        for (i, instance) in self.instances.iter_mut().enumerate() {
            instance
                .stream
                .reload_config(&split_voices(config, i, count));
        }
        self.config = *config;
        true
    }

    fn set_soundfonts(&mut self, handles: &[SoundFontHandle]) -> Result<(), RendererError> {
        for instance in &mut self.instances {
            instance.stream.set_soundfonts(handles)?;
        }

        Ok(())
    }

    fn reset(&mut self) {
        for instance in &mut self.instances {
            instance.stream.reset();
        }
    }

    fn process_event(&mut self, event: MaestroTimedEvent) {
        match event.event {
            MaestroEvent::NoteOn { channel, key, .. } | MaestroEvent::NoteOff { channel, key } => {
                let idx = channel as usize * self.kbdiv + key as usize % self.divisor;
                self.instances[idx].stream.process_event(event);
            }

            MaestroEvent::ControlChange { channel, .. }
            | MaestroEvent::PitchBendChange { channel, .. }
            | MaestroEvent::ProgramChange { channel, .. }
            | MaestroEvent::ChannelAftertouch { channel, .. }
            | MaestroEvent::PolyphonicAftertouch { channel, .. } => {
                for i in 0..self.divisor {
                    let idx = channel as usize * self.kbdiv + i;
                    self.instances[idx].stream.process_event(event);
                }
            }
            _ => {
                if let MaestroEvent::SystemExclusive { id } = event.event {
                    sysex::retain(id, self.instances.len() - 1);
                }

                for instance in &mut self.instances {
                    instance.stream.process_event(event);
                }
            }
        }
    }

    fn read_audio(&mut self, buffer: &mut [f32]) {
        let render_len = buffer.len();

        if self.parallel {
            let priority = Priority::current();

            // hand them out in order so the slowest ones start first
            let mut queue = self.instances.iter_mut().collect::<Vec<_>>();
            queue.sort_unstable_by_key(|i| Reverse(i.cost));
            queue.into_iter().par_bridge().for_each(|i| {
                if let Some(priority) = priority {
                    priority.promote();
                }
                let start = Instant::now();
                prepapre_cache_vec(&mut i.buffer, render_len, 0.0);
                i.stream.read_audio(&mut i.buffer);
                i.cost = start.elapsed();
            });

            for instance in &self.instances {
                sum_buffer(&instance.buffer, buffer);
            }
        } else {
            self.instances[0].stream.read_audio(buffer);
        }
    }

    fn voice_count(&self) -> u64 {
        self.instances.iter().map(|i| i.stream.voice_count()).sum()
    }
}
