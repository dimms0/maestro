use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicPtr, AtomicU32},
};

use maestro_core::{
    ipc::{PublishOptions, STATE_OFF, SharedStats, process_name, publish},
    realtime::{MaestroRealtimeEngine, RealtimeEventSender},
    system_cfg::ConfigComponent,
};

use crate::watcher::WatcherHandle;

pub struct State {
    pub realtime: Mutex<Option<MaestroRealtimeEngine>>,
    pub sender: AtomicPtr<RealtimeEventSender>,
    pub senders: Mutex<[Option<Box<RealtimeEventSender>>; 2]>,
    pub statistics: SharedStats,
    pub ipc_state: Arc<AtomicU32>,
    pub deb_counter: AtomicU32,
    pub watcher: Mutex<Option<WatcherHandle>>,
}

// the realtime engine owns a cpal, which is not Sync on all
// platforms; access to it is serialized through the realtime mutex.
unsafe impl Sync for State {}

pub(super) fn get_state() -> &'static State {
    static GLOBAL_STATE: OnceLock<State> = OnceLock::new();
    GLOBAL_STATE.get_or_init(|| {
        let statistics = SharedStats::default();
        let ipc_state = Arc::new(AtomicU32::new(STATE_OFF));

        if let Err(err) = publish(
            &format!("KDMAPI — {}", process_name()),
            statistics.clone(),
            &ConfigComponent::KDMAPI,
            PublishOptions {
                state: Some(ipc_state.clone()),
                on_reset: Some(Box::new(|| crate::ResetKDMAPIStream())),
                ..Default::default()
            },
        ) {
            crate::log_info(format!("Statistics are unavailable: {err}"));
        }

        State {
            realtime: Mutex::new(None),
            sender: AtomicPtr::new(std::ptr::null_mut()),
            senders: Mutex::default(),
            statistics,
            ipc_state,
            deb_counter: AtomicU32::new(0),
            watcher: Mutex::new(None),
        }
    })
}
