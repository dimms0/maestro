use std::path::PathBuf;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::time::{Duration, Instant};

use maestro_core::soundfont::SoundFontList;
use maestro_core::system_cfg::{ConfigComponent, MaestroConfigManager};
use maestro_core::{notify, sysinfo};

use crate::{
    config::MaestroSystemConfig,
    engine::{EngineController, engine_ports},
    error::DaemonError,
    gate::GateMode,
    log_error, log_info, log_warn, logging,
    platform::{DeviceSpec, MidiBackend, create_backend},
    watcher::{ConfigWatcher, ServiceEvent},
};

const DEBOUNCE: Duration = Duration::from_millis(300);
const ACTIVITY_TICK: Duration = Duration::from_secs(5);
const IDLE_PARK: Duration = Duration::from_secs(60 * 60);
const IDLE_REMINDER: Duration = Duration::from_secs(30 * 60);
// Least time between failed engine starts, so a broken device is not hammered
const START_RETRY: Duration = Duration::from_secs(5);

pub struct Service {
    cfg_manager: MaestroConfigManager,
    config_path: PathBuf,
    config: MaestroSystemConfig,
    engine: EngineController,
    backend: Option<Box<dyn MidiBackend>>,
    last_activity: Instant,
    reminded: bool,
    failed_at: Option<Instant>,
    rx: Receiver<ServiceEvent>,
    tx: Sender<ServiceEvent>,
    _watcher: Option<ConfigWatcher>,
}

impl Service {
    pub fn new() -> Result<Self, DaemonError> {
        let cfg_manager = MaestroConfigManager::default();
        let config_path = cfg_manager.get_component_config_path(&ConfigComponent::System);
        let (tx, rx) = channel();

        let config: MaestroSystemConfig = match cfg_manager.load_component(&config_path) {
            Ok(c) => c,
            Err(err) => {
                log_error!(
                    "Failed to load {}: {err}. Using default configuration.",
                    config_path.display()
                );
                MaestroSystemConfig::default()
            }
        };

        Ok(Self {
            cfg_manager,
            config_path,
            config,
            engine: EngineController::new(tx.clone()),
            backend: None,
            last_activity: Instant::now(),
            reminded: false,
            failed_at: None,
            rx,
            tx,
            _watcher: None,
        })
    }

    pub fn event_sender(&self) -> Sender<ServiceEvent> {
        self.tx.clone()
    }

    fn load_soundfonts(&self) -> Result<SoundFontList, DaemonError> {
        let (list, missing) = self.cfg_manager.load_soundfont_list(&self.config.sflist)?;
        for path in &missing {
            log_info!("Skipping missing SoundFont {}", path.display());
        }
        Ok(list)
    }

    fn apply_current_config(&mut self) {
        self.recreate_backend();

        let no_devices = !self
            .backend
            .as_deref()
            .is_none_or(MidiBackend::has_devices_connected);

        if self.idle_timeout().is_some() || no_devices {
            self.last_activity = Instant::now();
            self.reminded = false;
            self.engine.stop(GateMode::Idle);
            log_info!("Starting idle; the realtime engine will start on the first MIDI event");
            logging::notify(
                "Maestro is available",
                "Maestro is now visible in your apps and will load when activity is detected.",
            );
        } else {
            self.start_engine();
        }
    }

    fn recreate_backend(&mut self) {
        self.backend = None;

        match create_backend(&DeviceSpec::from_config(&self.config), self.engine.gate()) {
            Ok(backend) => {
                log_info!("{}", backend.describe());
                self.backend = Some(backend);
            }
            Err(err) => log_error!("Failed to create MIDI devices: {err}"),
        }
    }

    fn start_engine(&mut self) {
        self.last_activity = Instant::now();
        self.reminded = false;

        let result = self
            .load_soundfonts()
            .map_err(|err| format!("Failed to load soundfont list: {err}"))
            .and_then(|sf| {
                self.engine
                    .start(&self.config, sf)
                    .map_err(|err| format!("Failed to start realtime engine: {err}"))
            });
        match result {
            Ok(()) => {
                self.failed_at = None;
                let txt = if self.config.custom.idle_timeout_minutes > 0 {
                    "Maestro detected activity and is now loaded and running."
                } else {
                    "Maestro is loaded and running."
                };

                logging::notify("Maestro is ready", txt);
            }
            Err(err) => {
                self.engine.stop(GateMode::Failed);
                // One notification per failure streak, retries only reach the log
                if self.failed_at.is_none() {
                    log_error!("{err}. Playing anything retries.");
                } else {
                    log_warn!("Retry: {err}");
                }
                self.failed_at = Some(Instant::now());
            }
        }
    }

    fn retry_wait(&self) -> Option<Duration> {
        self.failed_at
            .map(|at| (at + START_RETRY).saturating_duration_since(Instant::now()))
            .filter(|wait| !wait.is_zero())
    }

    fn idle_timeout(&self) -> Option<Duration> {
        let minutes = self.config.custom.idle_timeout_minutes;
        (minutes > 0).then(|| Duration::from_secs(u64::from(minutes) * 60))
    }

    fn next_wait(&self) -> Duration {
        if !self.engine.is_running() {
            return self.retry_wait().unwrap_or(IDLE_PARK);
        }
        let deadline = self.idle_timeout().unwrap_or(IDLE_REMINDER);
        (self.last_activity + deadline)
            .saturating_duration_since(Instant::now())
            .min(ACTIVITY_TICK)
    }

    fn service_idle_state(&mut self) {
        if !self.engine.is_running() {
            if self.retry_wait().is_none() && self.engine.gate().wants_start() {
                log_info!("MIDI arrived while paused; restarting the realtime engine");
                self.start_engine();
            }
            return;
        }

        let devices_connected = self
            .backend
            .as_deref()
            .is_none_or(MidiBackend::has_devices_connected)
            || self.last_activity.elapsed() < ACTIVITY_TICK;

        if !devices_connected {
            log_info!("No MIDI devices connected; unloading the realtime engine");
            self.engine.stop(GateMode::Idle);
            logging::notify(
                "Maestro has been paused",
                "No MIDI apps are connected. Playing anything will start Maestro again.",
            );
            return;
        }

        match self.idle_timeout() {
            Some(timeout) if self.last_activity.elapsed() >= timeout => {
                log_info!(
                    "No MIDI for {} minute(s); stopping the realtime engine",
                    self.config.custom.idle_timeout_minutes
                );
                self.engine.stop(GateMode::Idle);
                logging::notify(
                    "Maestro has been paused due to inactivity",
                    "The soundfonts have been unloaded. Playing anything will start Maestro again.",
                );
            }
            None if !self.reminded && self.last_activity.elapsed() >= IDLE_REMINDER => {
                self.reminded = true;
                let using = sysinfo::rss_bytes()
                    .map(|rss| format!(" and is using {}", notify::format_bytes(rss)))
                    .unwrap_or_default();
                logging::notify(
                    "Maestro is still running",
                    &format!(
                        "It has been idle for {} minutes{using}.",
                        IDLE_REMINDER.as_secs() / 60
                    ),
                );
            }
            _ => {}
        }
    }

    pub fn run(&mut self) -> Result<(), DaemonError> {
        log_info!(
            "Maestro daemon starting (config: {})",
            self.config_path.display()
        );

        self._watcher = match ConfigWatcher::spawn(
            self.config_path.clone(),
            self.cfg_manager.sflist_dirs(),
            self.tx.clone(),
        ) {
            Ok(w) => Some(w),
            Err(err) => {
                log_error!("Failed to start file watcher, live changes are disabled: {err}");
                None
            }
        };

        let shutdown_tx = self.tx.clone();
        let reset_tx = self.tx.clone();
        if let Err(err) = maestro_core::ipc::publish(
            maestro_core::ipc::DAEMON_LABEL,
            self.engine.shared_stats(),
            &ConfigComponent::System,
            maestro_core::ipc::PublishOptions {
                state: Some(self.engine.gate().state_cell()),
                on_shutdown: Some(Box::new(move || {
                    let _ = shutdown_tx.send(ServiceEvent::Shutdown);
                })),
                on_reset: Some(Box::new(move || {
                    let _ = reset_tx.send(ServiceEvent::Reset);
                })),
            },
        ) {
            log_error!("Failed to publish statistics: {err}");
        }

        self.apply_current_config();

        loop {
            let event = match self.rx.recv_timeout(self.next_wait()) {
                Ok(event) => Some(event),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            };

            if self.engine.gate().take_activity() {
                self.last_activity = Instant::now();
                self.reminded = false;
            }

            match event {
                Some(ServiceEvent::Shutdown) => break,
                Some(ServiceEvent::WakeEngine) => {}
                Some(ServiceEvent::Reset) => self.engine.reset(),
                Some(event @ (ServiceEvent::ConfigChanged | ServiceEvent::SoundfontsChanged)) => {
                    match self.debounce(event) {
                        ServiceEvent::Shutdown => break,
                        ServiceEvent::ConfigChanged => self.reload_config(),
                        ServiceEvent::SoundfontsChanged => self.reload_soundfonts(),
                        _ => {}
                    }
                }
                None => {}
            }

            self.service_idle_state();
        }

        log_info!("Shutting down");
        // Backend first so no producer thread is mid-dispatch when the engine
        // goes away
        self.backend = None;
        self.engine.stop(GateMode::Off);
        Ok(())
    }

    fn debounce(&mut self, first: ServiceEvent) -> ServiceEvent {
        if first == ServiceEvent::Shutdown {
            return first;
        }

        let mut result = first;
        let deadline = Instant::now() + DEBOUNCE;
        loop {
            let now = Instant::now();
            let timeout = deadline.saturating_duration_since(now);
            match self.rx.recv_timeout(timeout) {
                Ok(ServiceEvent::Shutdown) => return ServiceEvent::Shutdown,
                Ok(ServiceEvent::ConfigChanged) => result = ServiceEvent::ConfigChanged,
                Ok(ServiceEvent::SoundfontsChanged) => {}
                // Safe to swallow: the control loop re-derives the start
                // decision from the gate on every iteration.
                Ok(ServiceEvent::WakeEngine) => {}
                Ok(ServiceEvent::Reset) => self.engine.reset(),
                Err(RecvTimeoutError::Timeout) => return result,
                Err(RecvTimeoutError::Disconnected) => return result,
            }
            if timeout.is_zero() {
                return result;
            }
        }
    }

    fn reload_config(&mut self) {
        let new: MaestroSystemConfig = match self.cfg_manager.load_component(&self.config_path) {
            Ok(c) => c,
            Err(err) => {
                log_error!(
                    "Config file changed but failed to load ({err}); keeping previous settings"
                );
                return;
            }
        };

        let old = std::mem::replace(&mut self.config, new);
        let diff = diff_configs(&old, &self.config);

        if !diff.any() {
            return;
        }
        log_info!(
            "Config changed (engine: {}, devices: {}, soundfonts: {}, idle: {})",
            diff.engine,
            diff.devices,
            diff.soundfonts,
            diff.idle
        );

        if diff.devices {
            self.recreate_backend();
        }

        // a sleeping engine picks up the new config when it wakes
        if diff.engine
            && !self.engine.reload_config(&self.config)
            && self.engine.gate().mode() != GateMode::Idle
        {
            self.start_engine();
            return;
        }

        if diff.soundfonts {
            self.reload_soundfonts();
        }
        if diff.idle {
            // Only the timeout moved. Re-arm from now rather than restarting.
            self.last_activity = Instant::now();
            self.reminded = false;
        }
    }

    fn reload_soundfonts(&mut self) {
        if !self.engine.is_running() {
            return;
        }
        match self.load_soundfonts() {
            Ok(sf) => {
                if let Err(err) = self.engine.set_soundfonts(sf) {
                    log_error!("Failed to reload soundfonts: {err}");
                }
            }
            Err(err) => log_error!("Failed to load soundfont list: {err}"),
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
pub struct ConfigDiff {
    pub engine: bool,
    pub devices: bool,
    pub soundfonts: bool,
    pub idle: bool,
}

impl ConfigDiff {
    pub fn any(&self) -> bool {
        self.engine || self.devices || self.soundfonts || self.idle
    }
}

pub fn diff_configs(old: &MaestroSystemConfig, new: &MaestroSystemConfig) -> ConfigDiff {
    let engine = engine_ports(old) != engine_ports(new)
        || old.audio_params != new.audio_params
        || old.realtime != new.realtime
        || old.renderer != new.renderer
        || old.event_processor != new.event_processor
        || old.post_processor != new.post_processor;

    let devices = old.custom.device_name != new.custom.device_name
        || old.custom.midi2_enabled != new.custom.midi2_enabled
        || (!new.custom.midi2_enabled && old.custom.num_ports != new.custom.num_ports);

    let soundfonts = old.sflist != new.sflist;

    // Deliberately not part of `engine`: changing the timeout must re-arm the
    // clock, never rebuild the engine and interrupt playback.
    let idle = old.custom.idle_timeout_minutes != new.custom.idle_timeout_minutes;

    ConfigDiff {
        engine,
        devices,
        soundfonts,
        idle,
    }
}
