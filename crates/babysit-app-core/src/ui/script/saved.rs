//! The values of `ui.saved`: one JSON file per plugin.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

/// Most one plugin may keep, as JSON.
const LIMIT: usize = 1 << 20;

/// Without a folder, kept only as long as the app runs.
#[derive(Default)]
pub(super) struct Saved {
    dir: Option<PathBuf>,
    plugins: RefCell<HashMap<String, Map<String, Value>>>,
    changed: RefCell<HashSet<String>>,
}

impl Saved {
    pub(super) fn at(dir: &Path) -> Self {
        Self {
            dir: Some(dir.into()),
            ..Self::default()
        }
    }

    fn file(&self, plugin: &str) -> Option<PathBuf> {
        let name = format!("{}.json", plugin.replace('/', "-"));
        self.dir.as_ref().map(|d| d.join(name))
    }

    /// Reads the file of `plugin` the first time.
    fn with<T>(&self, plugin: &str, f: impl FnOnce(&mut Map<String, Value>) -> T) -> T {
        let mut all = self.plugins.borrow_mut();
        let values = all.entry(plugin.into()).or_insert_with(|| {
            let Some(file) = self.file(plugin) else {
                return Map::new();
            };
            let Ok(text) = std::fs::read(&file) else {
                return Map::new();
            };
            serde_json::from_slice(&text).unwrap_or_else(|_| {
                // Not lost when the next value is written.
                let _ = std::fs::rename(&file, file.with_extension("json.bad"));
                Map::new()
            })
        });
        f(values)
    }

    pub(super) fn get(&self, plugin: &str, name: &str) -> Option<Value> {
        self.with(plugin, |v| v.get(name).cloned())
    }

    pub(super) fn set(&self, plugin: &str, name: &str, v: Value) -> Result<(), String> {
        self.with(plugin, |values| {
            let before = values.insert(name.into(), v);
            let size = serde_json::to_string(values).map_or(0, |s| s.len());
            if size > LIMIT {
                match before {
                    Some(b) => values.insert(name.into(), b),
                    None => values.remove(name),
                };
                return Err("a plugin can save 1 MB at most".to_owned());
            }
            Ok(())
        })?;
        self.changed.borrow_mut().insert(plugin.into());
        Ok(())
    }

    /// Writes what changed. Returns the plugins it could not write, and why.
    pub(super) fn write(&self) -> Vec<(String, String)> {
        let mut failed = Vec::new();
        for plugin in std::mem::take(&mut *self.changed.borrow_mut()) {
            let Some(file) = self.file(&plugin) else {
                continue;
            };
            let text = self.with(&plugin, |v| Value::Object(v.clone()).to_string());
            let write = || {
                let part = file.with_extension("json.part");
                std::fs::create_dir_all(file.parent().unwrap_or(Path::new(".")))?;
                std::fs::write(&part, text)?;
                std::fs::rename(&part, &file)
            };
            if let Err(e) = write() {
                failed.push((plugin, format!("cannot write {}: {e}", file.display())));
            }
        }
        failed
    }
}
