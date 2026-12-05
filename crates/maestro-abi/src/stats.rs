use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};

use maestro_core::{
    ipc::{
        PublishOptions, STATE_FAILED, STATE_LIVE, STATE_OFF, STATE_STARTING, SharedStats,
        process_name, publish,
    },
    realtime::MaestroRealtimeStatistics,
    system_cfg::ConfigComponent,
};

use crate::realtime::Shared;

struct Publisher {
    shared: SharedStats,
    live: Mutex<Vec<(usize, MaestroRealtimeStatistics)>>,
    loading: Mutex<Vec<usize>>,
    failed: Mutex<Vec<usize>>,
    state: Arc<AtomicU32>,
    instances: Mutex<Vec<Weak<Shared>>>,
}

static PUBLISHER: OnceLock<Publisher> = OnceLock::new();

fn publisher() -> &'static Publisher {
    init(&format!("Maestro API - {}", process_name()))
}

fn init(name: &str) -> &'static Publisher {
    PUBLISHER.get_or_init(|| {
        let shared = SharedStats::default();
        let state = Arc::new(AtomicU32::new(STATE_OFF));
        let _ = publish(
            name,
            shared.clone(),
            &ConfigComponent::Api,
            PublishOptions {
                state: Some(state.clone()),
                on_reset: Some(Box::new(reset_all)),
                ..Default::default()
            },
        );
        Publisher {
            shared,
            live: Mutex::new(Vec::new()),
            loading: Mutex::new(Vec::new()),
            failed: Mutex::new(Vec::new()),
            state,
            instances: Mutex::new(Vec::new()),
        }
    })
}

pub fn set(id: usize, stats: Option<MaestroRealtimeStatistics>) {
    let publisher = publisher();
    let mut live = publisher.live.lock().unwrap();
    live.retain(|(other, _)| *other != id);
    live.extend(stats.map(|s| (id, s)));
    *publisher.shared.lock().unwrap() = live.last().map(|(_, s)| s.clone());
    drop(live);
    publisher.refresh();
}

pub fn set_loading(id: usize, loading: bool) {
    let publisher = publisher();
    flag(&publisher.loading, id, loading);
    publisher.refresh();
}

pub fn set_failed(id: usize, failed: bool) {
    let publisher = publisher();
    flag(&publisher.failed, id, failed);
    publisher.refresh();
}

fn flag(ids: &Mutex<Vec<usize>>, id: usize, on: bool) {
    let mut ids = ids.lock().unwrap();
    ids.retain(|other| *other != id);
    if on {
        ids.push(id);
    }
}

impl Publisher {
    fn refresh(&self) {
        let state = if !self.loading.lock().unwrap().is_empty() {
            STATE_STARTING
        } else if !self.failed.lock().unwrap().is_empty() {
            STATE_FAILED
        } else if self.live.lock().unwrap().is_empty() {
            STATE_OFF
        } else {
            STATE_LIVE
        };
        self.state.store(state, Ordering::Relaxed);
    }
}

pub fn register(instance: Weak<Shared>, name: Option<&str>) {
    let mut instances = name.map_or_else(publisher, init).instances.lock().unwrap();
    instances.retain(|i| i.strong_count() > 0);
    instances.push(instance);
}

fn reset_all() {
    let instances = publisher().instances.lock().unwrap().clone();
    for instance in instances.iter().filter_map(Weak::upgrade) {
        let _ = instance.reset();
    }
}
