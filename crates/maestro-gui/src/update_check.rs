use crate::{AppState, MainWindow};
use slint::Global;

pub fn spawn_check(weak: slint::Weak<MainWindow>) {
    if cfg!(debug_assertions) {
        return;
    }

    std::thread::spawn(move || {
        let Ok(mut response) =
            ureq::get("https://api.github.com/repos/dimms0/maestro/releases?per_page=100").call()
        else {
            return;
        };
        let Ok(releases) = response.body_mut().read_json::<Vec<serde_json::Value>>() else {
            return;
        };
        let Some((latest_version, notes)) = missed_notes(&releases, maestro_core::VERSION) else {
            return;
        };
        let url = "https://dimms.gr/maestro/#download";

        let _ = slint::invoke_from_event_loop(move || {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            let state = AppState::get(&ui);
            state.set_update_url(url.into());
            state.set_update_notes(styled_notes(&notes));
            state.set_update_available(latest_version.into());
        });
    });
}

fn missed_notes(releases: &[serde_json::Value], current: &str) -> Option<(String, String)> {
    let mut stable = releases
        .iter()
        .filter(|r| {
            !r["draft"].as_bool().unwrap_or(false) && !r["prerelease"].as_bool().unwrap_or(false)
        })
        .filter_map(|r| {
            let version = r["tag_name"].as_str()?.trim_start_matches('v');
            Some((
                version,
                r["body"].as_str().unwrap_or("").replace("\r\n", "\n"),
            ))
        });

    let (latest, latest_notes) = stable.next()?;
    if latest == current {
        return None;
    }

    let newest_only = format!("----- v{latest} -----\n\n{latest_notes}");
    let mut notes = newest_only.clone();
    for (version, body) in stable {
        if version == current {
            return Some((latest.to_string(), notes));
        }
        notes += &format!("\n\n----- v{version} -----\n\n{body}");
    }

    Some((latest.to_string(), newest_only))
}

fn styled_notes(notes: &str) -> slint::StyledText {
    let md = notes
        .lines()
        .map(
            |line| match line.trim_start_matches('#').strip_prefix(' ') {
                Some(title) if line.starts_with('#') => format!("\n**{}**\n", title.trim()),
                _ => line.to_string(),
            },
        )
        .collect::<Vec<_>>()
        .join("\n");
    slint::StyledText::from_markdown(&md)
        .unwrap_or_else(|_| slint::StyledText::from_plain_text(notes))
}

#[test]
fn missed_notes_stop_at_current() {
    let releases = serde_json::json!([
        {"tag_name": "v0.3.7", "body": "c", "prerelease": true},
        {"tag_name": "v0.3.6", "body": "b\r\nb2"},
        {"tag_name": "v0.3.5", "body": "a"},
        {"tag_name": "v0.3.4", "body": "old"},
    ]);
    let releases = releases.as_array().unwrap();
    let (latest, notes) = missed_notes(releases, "0.3.4").unwrap();
    assert_eq!(latest, "0.3.6");
    assert_eq!(
        notes,
        "----- v0.3.6 -----\n\nb\nb2\n\n----- v0.3.5 -----\n\na"
    );
    assert!(slint::StyledText::from_markdown(&notes).is_ok());
    assert_eq!(missed_notes(releases, "0.3.6"), None);
    assert_eq!(
        missed_notes(releases, "0.1.0").unwrap().1,
        "----- v0.3.6 -----\n\nb\nb2"
    );
}
