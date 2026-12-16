mod panic;
mod quit;
mod shortcuts;
mod startup;
mod window_events;

use std::sync::{Arc, Mutex};

use slint::{ComponentHandle, Global};

use crate::{AppState, MainWindow, errors, state::AppData, sync, views};

#[derive(Clone)]
pub struct AppContext {
    ui: slint::Weak<MainWindow>,
    data: Arc<Mutex<AppData>>,
}

impl AppContext {
    fn new(ui: &MainWindow, data: Arc<Mutex<AppData>>) -> Self {
        Self {
            ui: ui.as_weak(),
            data,
        }
    }

    pub fn with<R>(&self, f: impl FnOnce(&MainWindow, &mut AppData) -> R) -> Option<R> {
        let ui = self.ui.upgrade()?;
        let mut data = self.data.lock().unwrap();
        Some(f(&ui, &mut data))
    }

    pub fn with_ui<R>(&self, f: impl FnOnce(&MainWindow) -> R) -> Option<R> {
        self.ui.upgrade().map(|ui| f(&ui))
    }
}

pub fn run(args: &[String]) {
    if let Some(code) = crate::privileged::handle(args) {
        std::process::exit(code);
    }

    let single = !startup::is_standalone(args);
    if single && !maestro_core::ipc::try_lock_single_instance("gui") {
        maestro_core::ipc::request_activate("gui");
        return;
    }

    let ui = MainWindow::new().expect("Failed to create Slint UI");

    if single {
        let ui_weak = ui.as_weak();
        let _ = maestro_core::ipc::listen_activate("gui", move || {
            let _ = ui_weak.upgrade_in_event_loop(focus);
        });
    }

    let _ = slint::set_xdg_app_id("gr.dimms.maestro");

    errors::init(&ui);

    maestro_core::realtime::set_stream_error_handler(|msg| {
        errors::report("Audio Stream", msg);
    });

    panic::install_hook(&ui);

    let data = Arc::new(Mutex::new(startup::load(args)));
    let cx = AppContext::new(&ui, data);

    {
        let data = cx.data.lock().unwrap();
        AppState::get(&ui).set_standalone_mode(data.standalone_mode);

        let global_cfg = crate::config::load_global_config();
        let initial_tab = if data.standalone_mode == crate::StandaloneMode::Combined
            && global_cfg.remember_last_tab
        {
            crate::slint_conv::tab_from_key(&global_cfg.last_tab).unwrap_or(crate::Tab::Welcome)
        } else {
            crate::Tab::Welcome
        };
        AppState::get(&ui).set_active_tab(initial_tab);
        AppState::get(&ui).set_version(maestro_core::VERSION.into());
        AppState::get(&ui).set_build_label(
            format!(
                "Version {} | Build {}",
                maestro_core::VERSION,
                maestro_core::BUILD_ID
            )
            .into(),
        );
        // `edit-config` opens on the config; `open` then decides which of the
        // two editors that window shows (see app.slint).
        let settings = crate::SettingsEditorState::get(&ui);
        settings.set_open(data.standalone_mode == crate::StandaloneMode::EditConfig);
        if let Some(cfg) = data.selected_config() {
            settings.set_standalone_config(cfg.name.as_str().into());
        }
        sync::sync_all(&ui, &data);
    }

    let ui_weak = ui.as_weak();
    AppState::get(&ui).on_open_update_page(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let _ = views::system_integration::open_path(&AppState::get(&ui).get_update_url());
        }
    });

    #[cfg(feature = "update-check")]
    crate::update_check::spawn_check(ui.as_weak());

    views::soundfont_editor::setup(&ui, &cx);
    views::settings_editor::setup(&ui, &cx);
    views::renderer::setup(&ui, &cx);
    views::device_manager::setup(&ui, &cx);
    views::system_integration::setup(&ui);
    views::welcome::setup(&ui);
    quit::setup(&ui, &cx);
    window_events::setup(&ui, &cx);

    let ui_weak = ui.as_weak();
    ui.on_exit_app(move || {
        if let Some(ui) = ui_weak.upgrade() {
            let _ = ui.hide();
        }
    });

    ui.run().expect("Slint event loop failed");
}

fn focus(ui: MainWindow) {
    use slint::winit_030::{WinitWindowAccessor, winit::window::UserAttentionType};

    let _ = ui.show();
    ui.window().with_winit_window(|w| {
        w.set_minimized(false);
        w.focus_window();
        w.request_user_attention(Some(UserAttentionType::Critical));
    });
}
