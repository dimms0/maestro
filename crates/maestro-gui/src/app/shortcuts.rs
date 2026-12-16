use slint::{
    Global, Model,
    winit_030::winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey},
};

use crate::{
    AppState, DeviceComponent, DeviceManagerState, IntegrationStatus, Keyboard, MainWindow,
    RendererState, SettingsEditorState, SoundfontEditorState, StandaloneMode,
    SystemIntegrationState, Tab,
};

const TABS: [Tab; 4] = [Tab::Soundfonts, Tab::Converter, Tab::Device, Tab::System];

const PRIMARY: ModifiersState = if cfg!(target_os = "macos") {
    ModifiersState::SUPER
} else {
    ModifiersState::CONTROL
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Shortcut {
    Save,
    Open,
    Render,
    Tab(usize),
    Cycle { forward: bool },
}

impl Shortcut {
    pub fn from_key(mods: ModifiersState, key: &Key, physical: PhysicalKey) -> Option<Self> {
        if *key == Key::Named(NamedKey::Tab) && mods.control_key() {
            return match mods - ModifiersState::CONTROL {
                ModifiersState::SHIFT => Some(Self::Cycle { forward: false }),
                rest if rest.is_empty() => Some(Self::Cycle { forward: true }),
                _ => None,
            };
        }

        if mods != PRIMARY && mods != ModifiersState::ALT {
            return None;
        }

        match physical {
            PhysicalKey::Code(KeyCode::Digit1) => return Some(Self::Tab(0)),
            PhysicalKey::Code(KeyCode::Digit2) => return Some(Self::Tab(1)),
            PhysicalKey::Code(KeyCode::Digit3) => return Some(Self::Tab(2)),
            PhysicalKey::Code(KeyCode::Digit4) => return Some(Self::Tab(3)),
            _ => {}
        }

        if mods != PRIMARY {
            return None;
        }
        match key {
            Key::Named(NamedKey::Enter) => Some(Self::Render),
            _ => match physical {
                PhysicalKey::Code(KeyCode::KeyS) => Some(Self::Save),
                PhysicalKey::Code(KeyCode::KeyO) => Some(Self::Open),
                _ => None,
            },
        }
    }
}

pub fn run(ui: &MainWindow, shortcut: Shortcut) {
    let keyboard = Keyboard::get(ui);
    let renderer = RendererState::get(ui);
    if ui.get_is_error()
        || keyboard.get_top_layer() > 0
        || keyboard.get_view_modal()
        || !renderer.get_archive_path().is_empty()
    {
        return;
    }

    let app = AppState::get(ui);
    let settings = SettingsEditorState::get(ui);
    let mode = app.get_standalone_mode();
    // The tab in view, if the tabbed window is what is showing.
    let tab =
        (mode == StandaloneMode::Combined && !settings.get_open()).then(|| app.get_active_tab());
    let soundfonts = mode == StandaloneMode::EditList
        || (mode == StandaloneMode::EditConfig && !settings.get_open())
        || tab == Some(Tab::Soundfonts);

    match shortcut {
        Shortcut::Save if settings.get_open() => settings.invoke_save_current(),
        Shortcut::Save if soundfonts => SoundfontEditorState::get(ui).invoke_save_current(),
        Shortcut::Save if tab == Some(Tab::Device) => {
            let device = DeviceManagerState::get(ui);
            if device.get_system().dirty {
                device.invoke_save(DeviceComponent::System);
            }
            if device.get_kdmapi().dirty
                && SystemIntegrationState::get(ui).get_kdmapi().status == IntegrationStatus::Ok
            {
                device.invoke_save(DeviceComponent::Kdmapi);
            }
        }
        Shortcut::Open if soundfonts => {
            let state = SoundfontEditorState::get(ui);
            if state.get_selected_sublist_index() >= 0 {
                state.invoke_pick_soundfont();
            }
        }
        Shortcut::Open if tab == Some(Tab::Converter) && !renderer.get_is_rendering() => {
            renderer.invoke_add_midis();
        }
        Shortcut::Render
            if tab == Some(Tab::Converter)
                && !renderer.get_is_rendering()
                && renderer.get_render_queue().row_count() > 0 =>
        {
            renderer.invoke_start_render();
        }
        Shortcut::Tab(i) if tab.is_some() => app.set_active_tab(TABS[i]),
        Shortcut::Cycle { forward } => {
            if let Some(tab) = tab {
                let step = if forward { 1 } else { TABS.len() - 1 };
                let next = match TABS.iter().position(|t| *t == tab) {
                    Some(i) => (i + step) % TABS.len(),
                    None if forward => 0,
                    None => TABS.len() - 1,
                };
                app.set_active_tab(TABS[next]);
            }
        }
        _ => {}
    }
}
