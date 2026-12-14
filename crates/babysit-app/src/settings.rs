//! The app's own settings (`settings.json` in the configuration
//! directory), what the Settings sheet changes: the text size (the Mac's,
//! in points) or text scale (the iOS app's, in percent), and the font
//! families (the Mac's).
//!
//! The app owns this file; the engine owns `state.json` and the Mac window
//! `window.json`. It is written as soon as a setting changes: iOS may end
//! the app in the background without notice.

use std::path::{Path, PathBuf};

use serde::Serialize;
use serde_json::Value;

use crate::style::{TextScale, TextSize};

pub fn path() -> PathBuf {
    crate::definition::config_dir().join("settings.json")
}

/// The settings. Each is its default when the file does not have it, or
/// has an invalid value.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Settings {
    /// The Mac's text size (⌘+ / ⌘-); `None` when the file has none.
    pub text_size: Option<TextSize>,
    /// The iOS app's text scale.
    pub text_scale: TextScale,
    /// The family of text; `None`: the system's.
    pub ui_font: Option<String>,
    /// The family of monospaced text; `None`: the system's.
    pub mono_font: Option<String>,
}

/// The file. Defaults are left out.
#[derive(Debug, Serialize)]
struct Saved<'a> {
    /// The body text size in points, when not the default.
    #[serde(skip_serializing_if = "Option::is_none")]
    text_size: Option<f32>,
    /// The text scale in percent, when not 100.
    #[serde(skip_serializing_if = "Option::is_none")]
    text_scale: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    ui_font: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    mono_font: Option<&'a str>,
}

/// The saved settings; defaults when the file is missing or unreadable.
pub fn load(path: &Path) -> Settings {
    let text = std::fs::read_to_string(path).unwrap_or_default();
    parse(&text)
}

/// The settings in `text`, each read on its own, so one bad value loses
/// only itself.
fn parse(text: &str) -> Settings {
    let value = serde_json::from_str::<Value>(text).ok();
    let field = |k: &str| value.as_ref().and_then(|v| v.get(k));
    let scale = field("text_scale")
        .and_then(Value::as_u64)
        .and_then(|s| u16::try_from(s).ok());
    let family = |k: &str| {
        field(k)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
    };
    Settings {
        text_size: field("text_size")
            .and_then(Value::as_f64)
            .map(|s| s as f32)
            .filter(|s| s.is_finite() && *s > 0.)
            .map(TextSize::clamped),
        text_scale: TextScale::valid(scale),
        ui_font: family("ui_font"),
        mono_font: family("mono_font"),
    }
}

/// Saves `settings` ([`write_file`]).
pub fn save(path: &Path, settings: &Settings) {
    let saved = Saved {
        text_size: settings.text_size.filter(|s| !s.is_default()).map(|s| s.0),
        text_scale: (settings.text_scale != TextScale::default()).then_some(settings.text_scale.0),
        ui_font: settings.ui_font.as_deref(),
        mono_font: settings.mono_font.as_deref(),
    };
    let json = serde_json::to_string_pretty(&saved).expect("serializable") + "\n";
    write_file(path, &json);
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
    use super::{Settings, load, parse, save};
    use crate::style::{TextScale, TextSize};

    #[test]
    fn invalid_or_missing_values_are_the_default() {
        assert_eq!(parse(""), Settings::default());
        assert_eq!(parse("not json"), Settings::default());
        assert_eq!(parse(r#"{"text_scale": 105}"#).text_scale, TextScale(100));
        assert_eq!(parse(r#"{"text_scale": -1}"#).text_scale, TextScale(100));
        assert_eq!(parse(r#"{"text_scale": "120"}"#).text_scale, TextScale(100));
        assert_eq!(parse(r#"{"text_scale": 120}"#).text_scale, TextScale(120));
        assert_eq!(parse(r#"{"text_size": -2}"#).text_size, None);
        assert_eq!(parse(r#"{"text_size": "16"}"#).text_size, None);
        assert_eq!(parse(r#"{"text_size": 16}"#).text_size, Some(TextSize(16.)));
        // Out of range: the nearest size there is.
        assert_eq!(parse(r#"{"text_size": 99}"#).text_size, Some(TextSize(20.)));
        assert_eq!(parse(r#"{"ui_font": ""}"#).ui_font, None);
        assert_eq!(parse(r#"{"ui_font": 3}"#).ui_font, None);
        assert_eq!(
            parse(r#"{"ui_font": " Lato ", "mono_font": "Menlo"}"#),
            Settings {
                ui_font: Some("Lato".into()),
                mono_font: Some("Menlo".into()),
                ..Settings::default()
            }
        );
        // One bad value keeps the others.
        assert_eq!(
            parse(r#"{"text_scale": "big", "ui_font": "Lato"}"#).ui_font,
            Some("Lato".into())
        );
    }

    #[test]
    fn saves_and_loads() {
        let dir = std::env::temp_dir().join(format!("babysit-app-settings-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("sub").join("settings.json");
        let changed = Settings {
            text_size: Some(TextSize(16.)),
            text_scale: TextScale(85),
            ui_font: Some("Lato".into()),
            mono_font: Some("Menlo".into()),
        };
        save(&path, &changed);
        assert_eq!(load(&path), changed);
        // Defaults are left out.
        save(
            &path,
            &Settings {
                text_size: Some(TextSize::default()),
                ..Settings::default()
            },
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.trim(), "{}");
        assert_eq!(load(&path), Settings::default());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
