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
            bassmidi::{BASSMIDILib, BASSMIDIStream, mt_routing::Router},
        },
    },
};

struct Instance {
    stream: BASSMIDIStream,
    buffer: Vec<f32>,
    cost: Duration,
    voice_limit: u32,
}

pub(crate) struct BASSMIDISynth {
    instances: Box<[Instance]>,
    router: Router,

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
        let count = instance_count(config, threads);

        for _ in 0..count {
            instances.push(Instance {
                stream: BASSMIDIStream::initialize(lib.clone(), config, audio_params)?,
                buffer: Vec::new(),
                cost: Duration::ZERO,
                voice_limit: config.voice_limit,
            });
        }

        let mut synth = Self {
            router: Router::new(count),
            instances: instances.into_boxed_slice(),
            parallel: threads > 1,
            config: *config,
        };
        synth.rebalance_voices();

        Ok(synth)
    }

    fn rebalance_voices(&mut self) {
        let count = self.instances.len() as u64;
        let active = self
            .instances
            .iter()
            .map(|i| i.stream.voice_count())
            .sum::<u64>();
        let headroom = (self.config.voice_limit as u64).saturating_sub(active);
        let (spare, rest) = (headroom / count, headroom % count);

        for (idx, i) in self.instances.iter_mut().enumerate() {
            let extra = u64::from((idx as u64) < rest);
            let limit = (i.stream.voice_count() + spare + extra).clamp(1, u32::MAX as u64) as u32;
            if limit != i.voice_limit {
                i.stream.set_voice_limit(limit);
                i.voice_limit = limit;
            }
        }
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

fn instance_count(config: &BASSMIDIConfig, threads: usize) -> usize {
    match config.multithreading {
        // spare instances even out the load between the threads
        Some(mt) if mt.thread_count == 0 && threads > 1 => (threads * 2).min(128),
        _ => threads.max(1),
    }
}

impl SynthModule for BASSMIDISynth {
    type Config = BASSMIDIConfig;

    fn reload_config(&mut self, config: &BASSMIDIConfig) -> bool {
        // Threading decides the stream layout and the `sf_*` flags were baked
        // into the loaded soundfonts, everything else is a stream setting
        let fixed = |c: &BASSMIDIConfig| BASSMIDIConfig {
            voice_limit: 0,
            cpu_limit: 0.0,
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

        for instance in &mut self.instances {
            instance.stream.reload_config(config);
            instance.voice_limit = config.voice_limit;
        }
        self.config = *config;
        self.rebalance_voices();
        true
    }

    fn set_soundfonts(&mut self, handles: &[SoundFontHandle]) -> Result<(), RendererError> {
        for instance in &mut self.instances {
            instance.stream.set_soundfonts(handles)?;
        }

        Ok(())
    }

    fn reset(&mut self) {
        self.router.clear();
        for instance in &mut self.instances {
            instance.stream.reset();
        }
    }

    fn process_event(&mut self, event: MaestroTimedEvent) {
        if !self.parallel {
            return self.instances[0].stream.process_event(event);
        }

        match event.event {
            MaestroEvent::NoteOn { channel, key, .. } => {
                let idx = self.router.note_on(channel, key);
                self.instances[idx].stream.process_event(event);
            }
            MaestroEvent::NoteOff { channel, key } => {
                if let Some(idx) = self.router.note_off(channel, key, self.config.note_off1) {
                    self.instances[idx].stream.process_event(event);
                }
            }
            _ => {
                match event.event {
                    MaestroEvent::SystemExclusive { id } => {
                        sysex::with(id, |data| self.router.system_exclusive(data));
                        sysex::retain(id, self.instances.len() - 1)
                    }
                    MaestroEvent::SystemReset => self.router.clear(),
                    MaestroEvent::ControlChange {
                        channel,
                        param,
                        val,
                    } => self.router.control_change(channel, param, val),
                    _ => {}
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

            self.router.plan(self.instances.iter().map(|i| i.cost));
            self.rebalance_voices();
        } else {
            self.instances[0].stream.read_audio(buffer);
        }
    }

    fn voice_count(&self) -> u64 {
        self.instances.iter().map(|i| i.stream.voice_count()).sum()
    }
}
