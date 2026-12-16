use std::path::Path;

use slint::{ComponentHandle, Global};

use crate::{
    AppState, MainWindow, RendererState, SettingsEditorState, SoundfontEditorState, StandaloneMode,
    Tab,
    app::{
        AppContext, quit,
        shortcuts::{self, Shortcut},
    },
    errors,
    state::AppData,
    sync::sync_sflist_to_slint,
    views::renderer,
};
use maestro_core::soundfont::SoundFont;

const SOUNDFONT_EXTENSIONS: [&str; 3] = ["sf2", "sf3", "sfz"];

pub fn setup(ui: &MainWindow, cx: &AppContext) {
    use slint::winit_030::{EventResult, WinitWindowAccessor, winit};

    let cx = cx.clone();
    let mut mods = winit::keyboard::ModifiersState::empty();
    ui.window().on_winit_window_event(move |_window, event| {
        match event {
            winit::event::WindowEvent::DroppedFile(path) => {
                cx.with(|ui, data| handle_drop(ui, data, path));
            }
            winit::event::WindowEvent::CloseRequested if quit::intercept_close(&cx) => {
                return EventResult::PreventDefault;
            }
            winit::event::WindowEvent::ModifiersChanged(m) => mods = m.state(),
            winit::event::WindowEvent::KeyboardInput {
                event,
                is_synthetic: false,
                ..
            } if event.state.is_pressed() => {
                if let Some(shortcut) =
                    Shortcut::from_key(mods, &event.logical_key, event.physical_key)
                {
                    if !event.repeat {
                        // Deferred: some of these open a blocking file dialog.
                        let ui = cx.ui.clone();
                        let _ = ui.upgrade_in_event_loop(move |ui| shortcuts::run(&ui, shortcut));
                    }
                    return EventResult::PreventDefault;
                }
            }
            _ => {}
        }
        EventResult::Propagate
    });
}

fn handle_drop(ui: &MainWindow, data: &mut AppData, path: &Path) {
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();

    if renderer::MIDI_FILTER.contains(&ext.as_str()) {
        queue_midi(ui, data, path);
    } else if SOUNDFONT_EXTENSIONS.contains(&ext.as_str()) {
        add_soundfont(ui, data, path);
    }
}

fn queue_midi(ui: &MainWindow, data: &mut AppData, path: &Path) {
    // The render queue only exists in combined mode, and it must not
    // change under a running render
    if data.standalone_mode != StandaloneMode::Combined || RendererState::get(ui).get_is_rendering()
    {
        return;
    }
    renderer::queue_midis(ui, data, vec![path.to_path_buf()]);
    AppState::get(ui).set_active_tab(Tab::Converter);
}

fn add_soundfont(ui: &MainWindow, data: &mut AppData, path: &Path) {
    if data.standalone_mode == StandaloneMode::EditConfig && SettingsEditorState::get(ui).get_open()
    {
        return;
    }
    let sub_idx = SoundfontEditorState::get(ui).get_selected_sublist_index();
    let combined = data.standalone_mode == StandaloneMode::Combined;

    let Some(file) = data.selected_sflist_mut() else {
        errors::report(
            "SoundFont Drop",
            "Select a SoundFont list in the SoundFont List Editor before dropping SoundFont files onto the window.",
        );
        return;
    };
    let Some(sublist) = file.sublist_name(sub_idx) else {
        return;
    };

    file.list.lists.entry(sublist).or_default().push(SoundFont {
        enabled: true,
        path: path.to_path_buf(),
        bank: 0,
        preset: -1,
    });
    file.dirty = true;

    sync_sflist_to_slint(ui, data);
    if combined {
        AppState::get(ui).set_active_tab(Tab::Soundfonts);
    }
}
