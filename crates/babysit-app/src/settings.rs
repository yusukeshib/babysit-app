//! The settings an earlier app kept in its own file (`settings.json` in
//! the configuration directory): the text size (the Mac's, in points) or
//! text scale (the iOS app's, in percent), and the font families. The
//! engine keeps them in `state.json` now ([`AppSettings`]); it takes this
//! file's once, when its state file has none yet.
//!
//! [`write_file`] is how the window writes its own `window.json`.

use std::path::{Path, PathBuf};

use babysit_app_core::ui::data::{AppSettings, clamp_text_size, is_text_scale};
use serde_json::Value;

pub fn path() -> PathBuf {
    crate::plugins::config_dir().join("settings.json")
}

/// The settings in `path` for the engine to take (see
/// [`babysit_app_core::engine::Options::legacy_settings`]); `None` when the
/// file is missing or unreadable and there is no `legacy_text_size` (the
/// text size an even older app kept in `window.json`, used when the file
/// has none).
pub fn legacy(path: &Path, legacy_text_size: Option<f32>) -> Option<AppSettings> {
    let text = std::fs::read_to_string(path).ok();
    let mut settings = text.as_deref().map(parse);
    if let Some(size) = legacy_text_size.filter(|s| s.is_finite() && *s > 0.) {
        let s = settings.get_or_insert_with(|| (AppSettings::default(), false));
        if !s.1 {
            s.0.text_size = clamp_text_size(size);
        }
    }
    settings.map(|(s, _)| s)
}

/// The settings in `text`, each read on its own, so one bad value loses
/// only itself; whether it has a text size.
fn parse(text: &str) -> (AppSettings, bool) {
    let value = serde_json::from_str::<Value>(text).ok();
    let field = |k: &str| value.as_ref().and_then(|v| v.get(k));
    let family = |k: &str| {
        field(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
    };
    let size = field("text_size")
        .and_then(Value::as_f64)
        .map(|s| s as f32)
        .filter(|s| s.is_finite() && *s > 0.);
    let defaults = AppSettings::default();
    let settings = AppSettings {
        text_size: size.map_or(defaults.text_size, clamp_text_size),
        text_scale: field("text_scale")
            .and_then(Value::as_u64)
            .and_then(|s| u16::try_from(s).ok())
            .filter(|s| is_text_scale(*s))
            .unwrap_or(defaults.text_scale),
        ui_font: family("ui_font"),
        mono_font: family("mono_font"),
        plugin_host: None,
        plugins_off: Vec::new(),
    };
    (settings, size.is_some())
}

/// Writes `text` to `path` through a temporary file that then replaces
/// it, so a crash mid-write leaves the old file, not a truncated one.
/// Errors are logged: losing a setting or the window position is not
/// worth interrupting the user for.
pub(crate) fn write_file(path: &Path, text: &str) {
    let mut temp = path.as_os_str().to_os_string();
    temp.push(format!(".tmp-{}", std::process::id()));
    let temp = PathBuf::from(temp);
    let result = path
        .parent()
        .map_or(Ok(()), std::fs::create_dir_all)
        .and_then(|()| std::fs::write(&temp, text))
        .and_then(|()| std::fs::rename(&temp, path));
    if let Err(e) = result {
        let _ = std::fs::remove_file(&temp);
        eprintln!("babysit-app: cannot save {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::{AppSettings, legacy, parse};

    fn settings(text: &str) -> AppSettings {
        parse(text).0
    }

    #[test]
    fn invalid_or_missing_values_are_the_default() {
        assert_eq!(settings(""), AppSettings::default());
        assert_eq!(settings("not json"), AppSettings::default());
        assert_eq!(settings(r#"{"text_scale": 105}"#).text_scale, 100);
        assert_eq!(settings(r#"{"text_scale": -1}"#).text_scale, 100);
        assert_eq!(settings(r#"{"text_scale": "120"}"#).text_scale, 100);
        assert_eq!(settings(r#"{"text_scale": 120}"#).text_scale, 120);
        assert_eq!(settings(r#"{"text_size": -2}"#).text_size, 13);
        assert_eq!(settings(r#"{"text_size": "16"}"#).text_size, 13);
        assert_eq!(settings(r#"{"text_size": 16}"#).text_size, 16);
        // Out of range: the nearest size there is.
        assert_eq!(settings(r#"{"text_size": 99}"#).text_size, 20);
        assert_eq!(settings(r#"{"ui_font": ""}"#).ui_font, None);
        assert_eq!(settings(r#"{"ui_font": 3}"#).ui_font, None);
        assert_eq!(
            settings(r#"{"ui_font": " Lato ", "mono_font": "Menlo"}"#),
            AppSettings {
                ui_font: Some("Lato".into()),
                mono_font: Some("Menlo".into()),
                ..AppSettings::default()
            }
        );
        // One bad value keeps the others.
        assert_eq!(
            settings(r#"{"text_scale": "big", "ui_font": "Lato"}"#).ui_font,
            Some("Lato".into())
        );
    }

    #[test]
    fn the_legacy_files_give_the_settings_once_there_are_any() {
        let dir = std::env::temp_dir().join(format!("babysit-app-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        // No file, no text size of `window.json`: nothing to take.
        assert_eq!(legacy(&path, None), None);
        // Only `window.json`'s text size.
        assert_eq!(legacy(&path, Some(16.)).map(|s| s.text_size), Some(16));
        // The file's text size wins over `window.json`'s.
        std::fs::write(&path, r#"{"text_size": 15, "ui_font": "Lato"}"#).unwrap();
        let s = legacy(&path, Some(18.)).unwrap();
        assert_eq!((s.text_size, s.ui_font.as_deref()), (15, Some("Lato")));
        std::fs::write(&path, "{}").unwrap();
        assert_eq!(legacy(&path, Some(18.)).map(|s| s.text_size), Some(18));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
