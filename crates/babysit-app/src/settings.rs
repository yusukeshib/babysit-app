//! The app's own settings (`settings.json` in the configuration
//! directory): for now the iOS app's Text Size ([`TextScale`]).
//!
//! The app owns this file; the engine owns `state.json` and the Mac window
//! `window.json`. It is written as soon as a setting changes: iOS may end
//! the app in the background without notice.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::style::TextScale;

pub fn path() -> PathBuf {
    crate::definition::config_dir().join("settings.json")
}

/// The file.
#[derive(Debug, Serialize)]
struct Saved {
    /// The text scale in percent, when not 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    text_scale: Option<u16>,
}

/// The saved settings; a missing, unreadable or invalid value is the
/// default (100 %).
pub fn load(path: &Path) -> TextScale {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    parse(&text)
}

fn parse(text: &str) -> TextScale {
    let value = serde_json::from_str::<serde_json::Value>(text).ok();
    let scale = value
        .as_ref()
        .and_then(|v| v.get("text_scale"))
        .and_then(serde_json::Value::as_u64)
        .and_then(|s| u16::try_from(s).ok());
    TextScale::valid(scale)
}

/// Saves `scale`. Written to a temporary file that then replaces the file,
/// so a crash mid-write leaves the old file. Errors are logged.
pub fn save(path: &Path, scale: TextScale) {
    let saved = Saved {
        text_scale: (scale != TextScale::default()).then_some(scale.0),
    };
    let json = serde_json::to_string_pretty(&saved).expect("serializable") + "\n";
    let mut temp = path.as_os_str().to_os_string();
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    let result = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&temp, json))
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        eprintln!("babysit-app: cannot save {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::{load, parse, save};
    use crate::style::TextScale;

    #[test]
    fn invalid_or_missing_values_are_the_default() {
        assert_eq!(parse(""), TextScale(100));
        assert_eq!(parse("not json"), TextScale(100));
        assert_eq!(parse(r#"{"text_scale": 105}"#), TextScale(100));
        assert_eq!(parse(r#"{"text_scale": -1}"#), TextScale(100));
        assert_eq!(parse(r#"{"text_scale": "120"}"#), TextScale(100));
        assert_eq!(parse(r#"{"text_scale": 120}"#), TextScale(120));
    }

    #[test]
    fn saves_and_loads() {
        let dir = std::env::temp_dir().join(format!("babysit-app-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sub").join("settings.json");
        save(&path, TextScale(85));
        assert_eq!(load(&path), TextScale(85));
        save(&path, TextScale(100));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("text_scale"), "{text}");
        assert_eq!(load(&path), TextScale(100));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
