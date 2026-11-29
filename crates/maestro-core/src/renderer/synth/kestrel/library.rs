use std::any::Any;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock, Weak};

use kestrel::{
    Bank,
    gpu::{GpuShared, GpuSynth},
    phase::PhaseBank,
    session::Placement,
};

use crate::{
    error::RendererError,
    helpers::Arena,
    renderer::{
        config::{SynthConfig, kestrel::KestrelConfig},
        synth::{SoundFontHandle, SynthLibrary, kestrel::synth::engine_config},
    },
    soundfont::{SoundFont, SoundFontType},
};

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct KestrelFont {
    pub path: PathBuf,
    pub bank: i16,
    pub program: Option<u16>,
}

// One device and sample pool, shared by every port playing the same stack
pub(crate) struct KestrelBank {
    pub bank: Arc<Bank>,
    pub shared: GpuShared,
}

type BankKey = (Vec<KestrelFont>, KestrelConfig, u32);

fn placement(font: &KestrelFont) -> Placement {
    let bank = font.bank.max(0) as u16;
    match font.program {
        None => Placement::Offset(font.bank),
        // An SFZ is a single preset, which goes wherever the entry says
        Some(program) if SoundFontType::from_path(&font.path) == SoundFontType::Sfz => {
            Placement::MoveTo { bank, program }
        }
        Some(program) => Placement::Only { bank, program },
    }
}

// Each file is loaded once, however many layers use it
fn load_stack(fonts: &[KestrelFont], cfg: &kestrel::Config) -> anyhow::Result<Bank> {
    let mut files = Vec::new();
    let layers: Vec<_> = fonts
        .iter()
        .map(|font| {
            let file = files.iter().position(|&f| f == &font.path);
            let file = file.unwrap_or_else(|| {
                files.push(&font.path);
                files.len() - 1
            });
            (file, placement(font))
        })
        .collect();
    let loaded = files
        .into_iter()
        .map(|path| kestrel::load_bank(path, cfg))
        .collect::<anyhow::Result<_>>()?;

    kestrel::session::stack_placed(loaded, &layers, cfg)
}

pub(super) fn bank_settings(c: &KestrelConfig) -> KestrelConfig {
    KestrelConfig {
        gpu: c.gpu,
        resample_pool: c.resample_pool,
        pool_budget_mib: c.pool_budget_mib,
        decay_curve: c.decay_curve,
        release_curve: c.release_curve,
        release_floor_db: c.release_floor_db,
        filter: c.filter,
        ..Default::default()
    }
}

pub(crate) struct KestrelLib {
    soundfonts: RwLock<Arena<KestrelFont>>,
    banks: Mutex<Vec<(BankKey, Weak<KestrelBank>)>>,
}

impl KestrelLib {
    pub fn init() -> Result<Arc<Self>, RendererError> {
        Ok(Arc::new(Self {
            soundfonts: RwLock::new(Arena::new()),
            banks: Mutex::new(Vec::new()),
        }))
    }

    pub fn get_soundfont(&self, handle: &SoundFontHandle) -> Option<KestrelFont> {
        self.soundfonts.read().unwrap().get(*handle).cloned()
    }

    // `fonts` is bottom layer first
    pub fn bank(
        &self,
        fonts: &[KestrelFont],
        config: &KestrelConfig,
        cfg: &kestrel::Config,
    ) -> Result<Arc<KestrelBank>, RendererError> {
        let key = (fonts.to_vec(), bank_settings(config), cfg.sample_rate);
        let mut banks = self.banks.lock().unwrap();
        banks.retain(|(_, weak)| weak.strong_count() > 0);

        if let Some(bank) = banks
            .iter()
            .find(|(k, _)| *k == key)
            .and_then(|(_, weak)| weak.upgrade())
        {
            return Ok(bank);
        }

        let bank =
            load_stack(fonts, cfg).map_err(|e| RendererError::SoundFont(format!("{e:#}")))?;

        let init_err = |e: anyhow::Error| {
            RendererError::SynthInit(format!(
                "Kestrel could not set up a GPU for rendering: {e:#}"
            ))
        };
        let phase = PhaseBank::prepare(&bank, &cfg.phase).map_err(init_err)?;
        // Ports render in parallel, so each waits for its own blocks
        let shared = GpuShared::new(cfg, &bank, &phase)
            .map_err(init_err)?
            .concurrent();

        let loaded = Arc::new(KestrelBank {
            bank: Arc::new(bank),
            shared,
        });
        banks.push((key, Arc::downgrade(&loaded)));

        Ok(loaded)
    }

    pub fn synth(
        &self,
        bank: &KestrelBank,
        cfg: &kestrel::Config,
    ) -> Result<GpuSynth, RendererError> {
        GpuSynth::on_shared(cfg, bank.bank.clone(), &bank.shared).map_err(|e| {
            RendererError::SynthInit(format!("Kestrel could not start rendering: {e:#}"))
        })
    }
}

impl SynthLibrary for KestrelLib {
    fn load_soundfont_handle(
        &self,
        config: &SynthConfig,
        soundfont: &SoundFont,
    ) -> Result<SoundFontHandle, RendererError> {
        if !matches!(config, SynthConfig::Kestrel(_)) {
            return Err(RendererError::ConfigMismatch);
        }

        if !soundfont.path.is_file() {
            return Err(RendererError::SoundFont(format!(
                "SoundFont file not found: {:?}",
                soundfont.path
            )));
        }

        // The fonts are only loaded once a port knows its whole stack
        let font = KestrelFont {
            path: soundfont.path.clone(),
            bank: soundfont.bank,
            program: (soundfont.preset >= 0).then_some(soundfont.preset as u16),
        };

        Ok(self.soundfonts.write().unwrap().insert(font))
    }

    fn free_soundfont_handle(&self, handle: SoundFontHandle) {
        let _ = self.soundfonts.write().unwrap().remove(handle);
    }

    fn supported_soundfont_types(&self) -> &'static [SoundFontType] {
        &[SoundFontType::Sf2, SoundFontType::Sfz]
    }

    fn prepare_soundfonts(
        &self,
        config: &SynthConfig,
        sample_rate: u32,
        handles: &[SoundFontHandle],
    ) -> Result<Option<Arc<dyn Any + Send + Sync>>, RendererError> {
        let SynthConfig::Kestrel(config) = config else {
            return Ok(None);
        };
        let fonts: Vec<_> = handles
            .iter()
            .rev()
            .filter_map(|h| self.get_soundfont(h))
            .collect();
        if fonts.is_empty() {
            return Ok(None);
        }

        let config = config.clamped();
        let bank = self.bank(&fonts, &config, &engine_config(&config, sample_rate))?;
        Ok(Some(bank))
    }
}
