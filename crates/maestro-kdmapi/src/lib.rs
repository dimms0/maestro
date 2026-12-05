#![allow(static_mut_refs)]
#![allow(non_snake_case)]

use native_dialog::DialogBuilder;
use std::{ffi::c_void, sync::atomic::Ordering};

use crate::config::MaestroKdmapiConfig;
use crate::state::get_state;
use maestro_core::{
    ipc::{STATE_FAILED, STATE_LIVE, STATE_OFF, STATE_STARTING},
    realtime::{MaestroRealtimeEngine, RealtimeEngineOptions},
    soundfont::SoundFontList,
    system_cfg::{ConfigComponent, MaestroConfigManager},
};

mod config;
mod platform;
mod state;
mod watcher;

fn log_error<T: std::fmt::Display>(err: T) {
    let errstr = format!("{err}");

    std::thread::spawn(|| {
        let _ = DialogBuilder::message()
            .set_level(native_dialog::MessageLevel::Error)
            .set_title("Maestro KDMAPI")
            .set_text(errstr)
            .alert()
            .show();
    });

    eprintln!("[Maestro KDMAPI] Error: {err}");
}

fn log_info<T: std::fmt::Display>(msg: T) {
    eprintln!("[Maestro KDMAPI] {msg}");
}

fn load_config() -> Result<MaestroKdmapiConfig, maestro_core::error::ConfigError> {
    let config_manager = MaestroConfigManager::default();
    let path = config_manager.get_component_config_path(&ConfigComponent::KDMAPI);
    config_manager.load_component(&path)
}

fn engine_options(config: &MaestroKdmapiConfig) -> RealtimeEngineOptions {
    RealtimeEngineOptions {
        ports: None,
        config: config.realtime.clone(),
        renderer: config.renderer,
        audio_params: config.audio_params,
        event_processor: config.event_processor.clone(),
        post_processor: config.post_processor,
    }
}

fn reload_engine(config: &MaestroKdmapiConfig) -> bool {
    let state = get_state();
    let mut realtime = state.realtime.lock().unwrap();
    let Some(engine) = realtime.as_mut() else {
        return false;
    };

    match engine.reload_config(engine_options(config)) {
        Ok(applied) => {
            if applied {
                log_info("Config changed; engine reloaded in place");
            }
            applied
        }
        Err(err) => {
            log_info(format!("Failed to reload engine config ({err})"));
            false
        }
    }
}

fn load_soundfonts(engine: &MaestroRealtimeEngine, list: SoundFontList) {
    let state = get_state();
    let deb_cnt_curr = state.deb_counter.fetch_add(1, Ordering::SeqCst) + 1;
    state.ipc_state.store(STATE_STARTING, Ordering::Relaxed);
    let load = engine.soundfont_loader();
    std::thread::spawn(move || {
        let state = get_state();
        let current = || state.deb_counter.load(Ordering::SeqCst) == deb_cnt_curr;
        let result = load(list, &current);
        if let Err(err) = &result {
            log_error(err);
        }
        if current() {
            let code = if result.is_ok() {
                STATE_LIVE
            } else {
                STATE_FAILED
            };
            state.ipc_state.store(code, Ordering::Relaxed);
        }
    });
}

fn start_engine(config: &MaestroKdmapiConfig) -> bool {
    let config_manager = MaestroConfigManager::default();
    let sflist = match config_manager.get_soundfont_list(&config.sflist) {
        Ok(s) => s,
        Err(err) => {
            get_state().ipc_state.store(STATE_FAILED, Ordering::Relaxed);
            log_error(err);
            return false;
        }
    };

    let engine = match MaestroRealtimeEngine::new(engine_options(config)) {
        Ok(e) => e,
        Err(err) => {
            get_state().ipc_state.store(STATE_FAILED, Ordering::Relaxed);
            log_error(err);
            return false;
        }
    };

    load_soundfonts(&engine, sflist);

    let state = get_state();
    *state.statistics.lock().unwrap() = Some(engine.get_statistics());

    {
        let sender = Box::new(engine.get_event_sender());
        state
            .sender
            .store(std::ptr::from_ref(&*sender).cast_mut(), Ordering::Release);
        let mut senders = state.senders.lock().unwrap();
        senders[0] = senders[1].replace(sender);
    }

    *state.realtime.lock().unwrap() = Some(engine);

    true
}

fn stop_engine() {
    let state = get_state();
    *state.realtime.lock().unwrap() = None;
    // Not freed here, start_engine keeps the last two so a racing send stays valid
    state.sender.store(std::ptr::null_mut(), Ordering::Release);
    *state.statistics.lock().unwrap() = None;
    state.deb_counter.fetch_add(1, Ordering::SeqCst);
    state.ipc_state.store(STATE_OFF, Ordering::Relaxed);
}

pub(crate) fn send_long(data: &[u8]) -> bool {
    let state = get_state();
    let sender = state.sender.load(Ordering::Acquire);
    if sender.is_null() {
        return false;
    }

    unsafe {
        (*sender).process_long(0, data, 0);
    }

    true
}

#[unsafe(no_mangle)]
#[allow(clippy::missing_safety_doc)]
pub unsafe extern "C" fn ReturnKDMAPIVer(
    Major: *mut u32,
    Minor: *mut u32,
    Build: *mut u32,
    Revision: *mut u32,
) -> u32 {
    unsafe {
        *Major = 4;
        *Minor = 1;
        *Build = 0;
        *Revision = 5;
    }

    1
}

#[unsafe(no_mangle)]
pub extern "C" fn IsKDMAPIAvailable() -> i32 {
    match load_config() {
        Ok(config) => {
            if config.enabled {
                1
            } else {
                0
            }
        }
        Err(err) => {
            log_error(err);
            1
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn InitializeKDMAPIStream() -> i32 {
    let state = get_state();
    {
        let realtime = state.realtime.lock().unwrap();
        if realtime.is_some() {
            return 1;
        }
    }

    let config = match load_config() {
        Ok(c) => c,
        Err(err) => {
            log_error(err);
            Default::default()
        }
    };

    if !config.enabled {
        return 0;
    }

    if !start_engine(&config) {
        return 0;
    }

    *state.watcher.lock().unwrap() = watcher::spawn(config);

    1
}

#[unsafe(no_mangle)]
pub extern "C" fn TerminateKDMAPIStream() -> i32 {
    let state = get_state();

    // The watcher must go down first so the reload thread cannot resurrect
    // (or race the teardown of) the engine below.
    let handle = state.watcher.lock().unwrap().take();
    if let Some(handle) = handle {
        handle.shutdown();
    }

    if state.realtime.lock().unwrap().is_none() {
        state.ipc_state.store(STATE_OFF, Ordering::Relaxed);
        return 1;
    }

    stop_engine();

    1
}

#[unsafe(no_mangle)]
pub extern "C" fn ResetKDMAPIStream() {
    let state = get_state();
    if let Some(synth) = state.realtime.lock().unwrap().as_mut() {
        synth.reset();
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn SendCustomEvent(_eventtype: u32, _chan: u32, _param: u32) -> u32 {
    // Not supported
    0
}

#[unsafe(no_mangle)]
pub extern "C" fn SendDirectData(short: u32) {
    let state = get_state();
    let ptr = state.sender.load(Ordering::Acquire);
    if !ptr.is_null() {
        unsafe {
            (*ptr).process_short(0, short, 0);
        }
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn SendDirectDataNoBuf(short: u32) {
    SendDirectData(short);
}

#[unsafe(no_mangle)]
pub extern "C" fn GetVoiceCount() -> u64 {
    let state = get_state();
    if let Some(stats) = state.statistics.lock().unwrap().as_ref() {
        stats.get_renderer().read_voice_count()
    } else {
        0
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn GetRenderingTime() -> f32 {
    let state = get_state();
    if let Some(stats) = state.statistics.lock().unwrap().as_ref() {
        stats.get_renderer().get_average_render_time()
    } else {
        0.0
    }
}

#[unsafe(no_mangle)]
pub extern "C" fn GetDriverDebugInfo() -> *mut c_void {
    std::ptr::null_mut()
}

#[unsafe(no_mangle)]
pub extern "C" fn DriverSettings(
    _dwparam: u32,
    _dwcmd: u32,
    _lpvalue: *mut c_void,
    _cbsize: u32,
) -> u32 {
    // Not supported
    0
}

// Presence of this export is how the GUI tells a Maestro-installed OmniMIDI
// library apart from one belonging to the OmniMIDI project itself.
#[unsafe(no_mangle)]
pub extern "C" fn Maestro_KDMAPI_Version() -> u32 {
    let part = |s: Option<&str>| s.and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    let mut it = env!("CARGO_PKG_VERSION").split('.');
    (part(it.next()) << 16) | (part(it.next()) << 8) | part(it.next())
}
