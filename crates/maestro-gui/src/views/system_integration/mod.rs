use std::panic::{AssertUnwindSafe, catch_unwind};
use std::process::Command;
use std::thread;

use slint::{ComponentHandle, Global, ModelRc, VecModel};

mod api;
#[cfg(windows)]
mod driver;
mod kdmapi;
mod libraries;
pub mod service;

use crate::{
    MainWindow, SlintIntegrationItem, SlintLibraryItem, SystemIntegrationState, config, errors,
};

const TITLE: &str = "System Integration";

struct Snapshot {
    service: SlintIntegrationItem,
    service_installed: bool,
    autostart: bool,
    driver: SlintIntegrationItem,
    driver_installed: bool,
    kdmapi: SlintIntegrationItem,
    kdmapi_blocked: bool,
    api: SlintIntegrationItem,
    libraries: Vec<SlintLibraryItem>,
}

fn probe(step: impl Fn(&'static str)) -> Snapshot {
    step("Checking the Maestro service…");
    let service = service::probe();
    step("Checking KDMAPI…");
    let kdmapi = kdmapi::probe();
    #[cfg(windows)]
    let (driver, driver_installed) = {
        step("Checking the driver…");
        driver::probe()
    };
    #[cfg(not(windows))]
    let (driver, driver_installed) = (SlintIntegrationItem::default(), true);
    step("Checking the Maestro API…");
    let api = api::probe();
    step("Checking audio libraries…");
    let libraries = libraries::probe();

    Snapshot {
        service: service.item,
        service_installed: service.installed,
        autostart: service.autostart,
        driver,
        driver_installed,
        kdmapi: kdmapi.item,
        kdmapi_blocked: kdmapi.blocked,
        api,
        libraries,
    }
}

fn publish(ui: &MainWindow, snapshot: Snapshot) {
    let state = SystemIntegrationState::get(ui);
    let issue = !snapshot.service_installed
        || !snapshot.driver_installed
        || snapshot
            .libraries
            .iter()
            .any(|l| l.status != crate::IntegrationStatus::Ok);
    state.set_service(snapshot.service);
    state.set_service_installed(snapshot.service_installed);
    state.set_autostart(snapshot.autostart);
    state.set_driver(snapshot.driver);
    state.set_driver_installed(snapshot.driver_installed);
    state.set_kdmapi(snapshot.kdmapi);
    state.set_kdmapi_blocked(snapshot.kdmapi_blocked);
    state.set_api(snapshot.api);
    state.set_libraries(ModelRc::new(VecModel::from(snapshot.libraries)));
    state.set_startup_issue(issue);
}

fn run(
    weak: &slint::Weak<MainWindow>,
    action: impl FnOnce() -> Result<(), String> + Send + 'static,
) {
    let Some(ui) = weak.upgrade() else {
        return;
    };
    let state = SystemIntegrationState::get(&ui);
    state.set_step("Applying changes…".into());
    state.set_busy(true);

    let weak = weak.clone();
    thread::spawn(move || {
        // catching so we can still update "busy"
        let mut failure = catch_unwind(AssertUnwindSafe(action))
            .unwrap_or_else(|_| Err("The action stopped unexpectedly.".to_string()))
            .err();
        let step = |text: &'static str| {
            let _ = weak.upgrade_in_event_loop(move |ui| {
                SystemIntegrationState::get(&ui).set_step(text.into());
            });
        };
        let snapshot = catch_unwind(AssertUnwindSafe(|| probe(step))).ok();
        if snapshot.is_none() && failure.is_none() {
            failure = Some("Checking the installed components stopped unexpectedly.".to_string());
        }

        let _ = slint::invoke_from_event_loop(move || {
            if let Some(ui) = weak.upgrade() {
                if let Some(snapshot) = snapshot {
                    publish(&ui, snapshot);
                }
                SystemIntegrationState::get(&ui).set_busy(false);
            }
            if let Some(message) = failure {
                errors::report(TITLE, message);
            }
        });
    });
}

pub fn open_path(target: &str) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let opener = "explorer";
    #[cfg(target_os = "macos")]
    let opener = "open";
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let opener = "xdg-open";

    Command::new(opener)
        .arg(target)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not open {target}: {e}"))
}

pub fn setup(ui: &MainWindow) {
    let state = SystemIntegrationState::get(ui);
    state.set_windows(cfg!(windows));
    state.set_lib_arch_hint(
        format!(
            "Place missing libraries in this folder. Libraries for applications of another architecture go in a subfolder named after it, \
             such as \"{}\".",
            if cfg!(target_pointer_width = "64") {
                "x86"
            } else {
                "x86_64"
            }
        )
        .into(),
    );

    let weak = ui.as_weak();
    state.on_refresh({
        let weak = weak.clone();
        move || run(&weak, || Ok(()))
    });

    state.on_service_action({
        let weak = weak.clone();
        move |action| run(&weak, move || service::act(action))
    });

    #[cfg(windows)]
    state.on_driver_action({
        let weak = weak.clone();
        move |action| run(&weak, move || driver::act(action))
    });

    state.on_set_autostart({
        let weak = weak.clone();
        move |on| run(&weak, move || service::set_autostart(on))
    });

    state.set_notifications(config::load_global_config().daemon_notifications);
    state.on_set_notifications({
        let weak = weak.clone();
        move |on| {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let mut cfg = config::load_global_config();
            cfg.daemon_notifications = on;
            match config::save_global_config(&cfg) {
                Ok(()) => SystemIntegrationState::get(&ui).set_notifications(on),
                Err(e) => errors::report(TITLE, format!("Failed to save settings: {e}")),
            }
        }
    });

    state.on_kdmapi_action({
        let weak = weak.clone();
        move |action| run(&weak, move || kdmapi::act(action))
    });

    state.on_kdmapi_replace({
        let weak = weak.clone();
        move || run(&weak, kdmapi::replace)
    });

    state.on_api_action({
        let weak = weak.clone();
        move |action| run(&weak, move || api::act(action))
    });

    state.on_library_action({
        let weak = weak.clone();
        move |index, action| run(&weak, move || libraries::act(index, action))
    });

    run(&weak, || Ok(()));
}
