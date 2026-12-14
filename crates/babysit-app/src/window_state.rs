//! The main window's position, size and state (`~/.config/babysit-app/window.json`):
//! its bounds and the widths of `resizable` containers. (The text size,
//! kept here before there were Settings, is in `settings.json`:
//! [`take_text_size`] moves it.)
//!
//! The app owns this file; the engine owns `state.json`. Keeping them apart
//! means the two never overwrite each other's writes.

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use gpui_kit::*;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Mode {
    Windowed,
    Maximized,
    Fullscreen,
}

/// The file. Bounds are in logical pixels; for `maximized` and `fullscreen`
/// they are the bounds to restore to. Read field by field ([`parse`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
struct Saved {
    mode: Mode,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    /// Widths of `resizable` containers by node id.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    widths: BTreeMap<String, f32>,
}

/// What the window starts with.
#[derive(Debug, Default)]
pub struct Loaded {
    /// The saved bounds, when they are valid and still overlap a connected
    /// display.
    pub bounds: Option<WindowBounds>,
    /// Saved widths of `resizable` containers by node id (the view clamps
    /// them to each node's limits).
    pub widths: HashMap<String, f32>,
}

pub fn path() -> PathBuf {
    crate::definition::config_dir().join("window.json")
}

/// The parts of a saved file, each read on its own, so one bad field (a
/// width written as `null`, a field missing from an older file) loses only
/// itself. Defaults when the text is not a JSON object.
#[derive(Debug, Default, PartialEq)]
struct Parsed {
    bounds: Option<WindowBounds>,
    widths: HashMap<String, f32>,
}

fn parse(text: &str) -> Parsed {
    use serde_json::Value;
    let Ok(Value::Object(o)) = serde_json::from_str::<Value>(text) else {
        return Parsed::default();
    };
    let number = |v: &Value| v.as_f64().map(|f| f as f32).filter(|f| f.is_finite());
    let field = |k: &str| o.get(k).and_then(number);
    let mode = o
        .get("mode")
        .and_then(|m| Mode::deserialize(m).ok())
        .unwrap_or(Mode::Windowed);
    let bounds = match (field("x"), field("y"), field("width"), field("height")) {
        (Some(x), Some(y), Some(width), Some(height)) if width >= 1. && height >= 1. => {
            let b = Bounds::new(point(px(x), px(y)), size(px(width), px(height)));
            Some(match mode {
                Mode::Windowed => WindowBounds::Windowed(b),
                Mode::Maximized => WindowBounds::Maximized(b),
                Mode::Fullscreen => WindowBounds::Fullscreen(b),
            })
        }
        _ => None,
    };
    let widths = o
        .get("widths")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| number(v).filter(|w| *w > 0.).map(|w| (k.clone(), w)))
                .collect()
        })
        .unwrap_or_default();
    Parsed { bounds, widths }
}

/// Takes the text size out of the file at `path`: an older app kept it
/// here. Returns it (a positive number, else `None`) and writes the file
/// again without it, so it moves once to `settings.json` and a later
/// change there is not undone by it.
pub fn take_text_size(path: &Path) -> Option<f32> {
    use serde_json::Value;
    let text = std::fs::read_to_string(path).ok()?;
    let Ok(Value::Object(mut o)) = serde_json::from_str::<Value>(&text) else {
        return None;
    };
    let size = o.remove("text_size")?;
    let json = serde_json::to_string_pretty(&o).expect("serializable") + "\n";
    crate::settings::write_file(path, &json);
    size.as_f64()
        .map(|s| s as f32)
        .filter(|s| s.is_finite() && *s > 0.)
}

/// The saved state; defaults when the file is missing or unreadable.
pub fn load(path: &Path, cx: &App) -> Loaded {
    let parsed = parse(&std::fs::read_to_string(path).unwrap_or_default());
    Loaded {
        bounds: parsed.bounds.filter(|b| {
            cx.displays()
                .iter()
                .any(|d| d.bounds().intersects(&b.get_bounds()))
        }),
        widths: parsed.widths,
    }
}

/// Saves `bounds` and `widths` ([`crate::settings::write_file`]).
pub fn save(path: &Path, bounds: WindowBounds, widths: &HashMap<String, f32>) {
    let (mode, b) = match bounds {
        WindowBounds::Windowed(b) => (Mode::Windowed, b),
        WindowBounds::Maximized(b) => (Mode::Maximized, b),
        WindowBounds::Fullscreen(b) => (Mode::Fullscreen, b),
    };
    let saved = Saved {
        mode,
        x: f32::from(b.origin.x),
        y: f32::from(b.origin.y),
        width: f32::from(b.size.width),
        height: f32::from(b.size.height),
        widths: widths.iter().map(|(k, w)| (k.clone(), *w)).collect(),
    };
    let json = serde_json::to_string_pretty(&saved).expect("serializable") + "\n";
    crate::settings::write_file(path, &json);
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI's `test` attribute would replace the standard one.
    use std::collections::HashMap;
    use std::path::PathBuf;

    use gpui_kit::{Bounds, WindowBounds, point, px, size};

    use super::{parse, save, take_text_size};

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "babysit-app-window-state-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        dir.join("window.json")
    }

    fn windowed(x: f32, y: f32, width: f32, height: f32) -> Option<WindowBounds> {
        Some(WindowBounds::Windowed(Bounds::new(
            point(px(x), px(y)),
            size(px(width), px(height)),
        )))
    }

    #[test]
    fn round_trip_with_widths() {
        let path = scratch("widths");
        let b = Bounds::new(point(px(10.), px(20.)), size(px(1200.), px(800.)));
        let widths = HashMap::from([("sidebar".to_owned(), 320.)]);
        save(&path, WindowBounds::Maximized(b), &widths);
        let saved = parse(&std::fs::read_to_string(&path).unwrap());
        assert_eq!(saved.bounds, Some(WindowBounds::Maximized(b)));
        assert_eq!(saved.widths, widths);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn round_trip_without_widths() {
        let path = scratch("none");
        let b = Bounds::new(point(px(0.), px(0.)), size(px(900.), px(600.)));
        save(&path, WindowBounds::Windowed(b), &HashMap::new());
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("widths"), "{text}");
        let saved = parse(&text);
        assert_eq!(saved.bounds, Some(WindowBounds::Windowed(b)));
        assert!(saved.widths.is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// The file is replaced whole: no temporary file stays, and an old
    /// file's content is gone.
    #[test]
    fn saving_replaces_the_file() {
        let path = scratch("replace");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{\"mode\": \"windowed\", \"x\": 1, \"trunc").unwrap();
        let b = Bounds::new(point(px(3.), px(4.)), size(px(700.), px(500.)));
        save(&path, WindowBounds::Windowed(b), &HashMap::new());
        assert_eq!(
            parse(&std::fs::read_to_string(&path).unwrap()).bounds,
            Some(WindowBounds::Windowed(b))
        );
        let names: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["window.json"]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    /// Files written before containers were resizable still load.
    #[test]
    fn old_file_without_widths_loads() {
        let saved =
            parse(r#"{"mode": "windowed", "x": 5.0, "y": 6.0, "width": 1000.0, "height": 700.0}"#);
        assert_eq!(saved.bounds, windowed(5., 6., 1000., 700.));
        assert!(saved.widths.is_empty());
    }

    /// An older file's text size is taken out once; the rest stays.
    #[test]
    fn the_text_size_is_taken_out() {
        let path = scratch("take");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"mode": "windowed", "x": 1, "y": 2, "width": 900, "height": 600,
                "widths": {"sidebar": 300}, "text_size": 16.0}"#,
        )
        .unwrap();
        assert_eq!(take_text_size(&path), Some(16.));
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("text_size"), "{text}");
        let saved = parse(&text);
        assert_eq!(saved.bounds, windowed(1., 2., 900., 600.));
        assert_eq!(saved.widths, HashMap::from([("sidebar".to_owned(), 300.)]));
        assert_eq!(take_text_size(&path), None);
        // An invalid one is dropped as well.
        std::fs::write(&path, r#"{"text_size": -3}"#).unwrap();
        assert_eq!(take_text_size(&path), None);
        assert!(
            !std::fs::read_to_string(&path)
                .unwrap()
                .contains("text_size")
        );
        // No file: nothing to take, and none is written.
        std::fs::remove_file(&path).unwrap();
        assert_eq!(take_text_size(&path), None);
        assert!(!path.exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn invalid_widths_are_dropped() {
        let saved = parse(
            r#"{"mode": "windowed", "x": 0, "y": 0, "width": 1000, "height": 700,
                "widths": {"sidebar": 300, "bad": -4, "zero": 0}}"#,
        );
        assert_eq!(saved.widths, HashMap::from([("sidebar".to_owned(), 300.)]));
    }

    /// One bad field loses only itself: a width written as `null` (how
    /// serde_json writes a non-finite number), a mode that is not one,
    /// bounds with a field missing.
    #[test]
    fn a_bad_field_keeps_the_others() {
        let saved = parse(
            r#"{"mode": "windowed", "x": 10, "y": 20, "width": 1200, "height": 800,
                "widths": {"sidebar": 300, "inspector": null}}"#,
        );
        assert_eq!(saved.bounds, windowed(10., 20., 1200., 800.));
        assert_eq!(saved.widths, HashMap::from([("sidebar".to_owned(), 300.)]));
        let saved =
            parse(r#"{"mode": "sideways", "x": 10, "y": 20, "width": 1200, "height": 800}"#);
        assert_eq!(saved.bounds, windowed(10., 20., 1200., 800.));
        let saved = parse(
            r#"{"mode": "windowed", "x": 10, "width": 1200, "height": 800,
                "widths": {"sidebar": 300}}"#,
        );
        assert_eq!(saved.bounds, None);
        assert_eq!(saved.widths, HashMap::from([("sidebar".to_owned(), 300.)]));
        // A truncated file is no state at all.
        let saved = parse(r#"{"mode": "windowed", "x": 10, "y"#);
        assert_eq!(saved, super::Parsed::default());
    }
}
