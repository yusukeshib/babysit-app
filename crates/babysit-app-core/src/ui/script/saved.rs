//! The values of `ui.saved`: one JSON file per plugin.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use super::BUILTIN;

/// Most one plugin may keep, as JSON.
const LIMIT: usize = 1 << 20;

/// The built-in UI's value with [`SavedFiles::earlier`].
const EARLIER: &str = "earlier";

/// Where the values of `ui.saved` are.
#[derive(Debug, Clone, Default)]
pub struct SavedFiles {
    /// The plugins' files.
    pub dir: PathBuf,
    /// The built-in UI's file, the same whichever plugins run.
    pub builtin_dir: PathBuf,
    /// What earlier versions of the app kept and the built-in UI takes
    /// over, as its value `earlier`. Never written.
    pub earlier: Value,
    /// What of it could not be read.
    pub problems: Vec<String>,
    /// Never write: the values are kept as long as the app runs.
    pub read_only: bool,
}

/// Without files, kept only as long as the app runs.
#[derive(Default)]
pub(super) struct Saved {
    files: Option<SavedFiles>,
    plugins: RefCell<HashMap<String, Map<String, Value>>>,
    changed: RefCell<HashSet<String>>,
    /// The plugins whose file could not be read, and why: writing it would
    /// lose what it has.
    unread: RefCell<HashMap<String, String>>,
    /// What to report, by plugin.
    problems: RefCell<Vec<(String, String)>>,
}

impl Saved {
    pub(super) fn at(files: SavedFiles) -> Self {
        let problems = files.problems.iter();
        let problems = problems.map(|p| (BUILTIN.to_owned(), p.clone())).collect();
        Self {
            files: Some(files),
            problems: RefCell::new(problems),
            ..Self::default()
        }
    }

    fn file(&self, plugin: &str) -> Option<PathBuf> {
        let name = format!("{}.json", plugin.replace('/', "-"));
        self.files.as_ref().map(|f| {
            let dir = if plugin == BUILTIN {
                &f.builtin_dir
            } else {
                &f.dir
            };
            dir.join(name)
        })
    }

    fn read(&self, plugin: &str) -> Map<String, Value> {
        let Some(file) = self.file(plugin) else {
            return Map::new();
        };
        let (shown, read_only) = (file.display(), self.files.as_ref().unwrap().read_only);
        let failed = |why: String| {
            self.unread.borrow_mut().insert(plugin.into(), why.clone());
            self.problems.borrow_mut().push((plugin.into(), why));
            Map::new()
        };
        let text = match std::fs::read(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == ErrorKind::NotFound => return Map::new(),
            Err(e) => return failed(format!("cannot read {shown}: {e}")),
        };
        match serde_json::from_slice(&text) {
            Ok(values) => values,
            Err(e) if read_only => failed(format!("cannot read {shown}: {e}")),
            // Not lost when the next value is written.
            Err(e) => {
                let mut bad = file.with_extension("json.bad");
                for n in 2.. {
                    if !bad.exists() {
                        break;
                    }
                    bad = file.with_extension(format!("json.bad{n}"));
                }
                match std::fs::rename(&file, &bad) {
                    Ok(()) => {
                        let why = format!("cannot read {shown}: {e}; it is now {}", bad.display());
                        self.problems.borrow_mut().push((plugin.into(), why));
                        Map::new()
                    }
                    Err(moving) => {
                        failed(format!("cannot read {shown}: {e}, nor move it: {moving}"))
                    }
                }
            }
        }
    }

    /// Reads the file of `plugin` the first time.
    fn with<T>(&self, plugin: &str, f: impl FnOnce(&mut Map<String, Value>) -> T) -> T {
        let mut all = self.plugins.borrow_mut();
        let values = all
            .entry(plugin.into())
            .or_insert_with(|| self.read(plugin));
        f(values)
    }

    pub(super) fn get(&self, plugin: &str, name: &str) -> Option<Value> {
        if (plugin, name) == (BUILTIN, EARLIER) {
            let earlier = self.files.as_ref().map(|f| f.earlier.clone());
            return earlier.filter(|v| !v.is_null());
        }
        self.with(plugin, |v| v.get(name).cloned())
    }

    pub(super) fn set(&self, plugin: &str, name: &str, v: Value) -> Result<(), String> {
        if (plugin, name) == (BUILTIN, EARLIER) {
            return Err(format!("`{EARLIER}` is what earlier versions kept"));
        }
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

    /// Writes what changed. Returns what went wrong since the last time, by
    /// plugin; what could not be written is tried again the next time.
    pub(super) fn write(&self) -> Vec<(String, String)> {
        let mut failed = std::mem::take(&mut *self.problems.borrow_mut());
        if self.files.as_ref().is_none_or(|f| f.read_only) {
            return failed;
        }
        let changed = std::mem::take(&mut *self.changed.borrow_mut());
        for plugin in changed {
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
            let why = match self.unread.borrow().get(&plugin) {
                Some(why) => format!("not saved, as it would replace what is there: {why}"),
                None => match write() {
                    Ok(()) => continue,
                    Err(e) => format!("cannot write {}: {e}", file.display()),
                },
            };
            self.changed.borrow_mut().insert(plugin.clone());
            failed.push((plugin, why));
        }
        failed
    }
}
