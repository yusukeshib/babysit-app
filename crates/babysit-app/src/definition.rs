//! Loading the UI: the built-in one, with the plugins of
//! `~/.config/babysit-app/plugins` (or `--ui PATH`) over it. Keeps the last
//! good version of a plugin when it does not load, and writes the status
//! next to the folder (`plugins.status.json`).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use babysit_app_core::ui::script::{self, Problem, Script, Stamp};
use babysit_app_core::ui::{self, Definition, Issue};
use serde_json::{Value, json};

/// `~/.config/babysit-app`; on iOS, where the app's sandbox has no
/// `.config`, its `Library/Application Support/babysit-app`.
pub fn config_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    if cfg!(target_os = "ios") {
        home.join("Library/Application Support/babysit-app")
    } else {
        home.join(".config").join("babysit-app")
    }
}

pub fn default_ui_path() -> PathBuf {
    config_dir().join("plugins")
}

/// Where the status of the plugins at `path` is written: next to it, named
/// after it (`plugins`: `plugins.status.json`), so two app windows on
/// different plugins do not overwrite each other's status.
pub fn status_path_for(path: &Path) -> PathBuf {
    let mut name = path.file_stem().unwrap_or_default().to_os_string();
    name.push(".status.json");
    path.with_file_name(name)
}

pub fn builtin() -> Definition {
    let mut d = ui::check(ui::DEFAULT_DEFINITION)
        .definition
        .expect("the built-in definition is valid");
    // A plugin may read any of them.
    d.uses = ui::DataUses::ALL;
    d
}

/// Tracks the plugins' files and what runs of them.
pub struct DefinitionStore {
    pub path: PathBuf,
    pub definition: Definition,
    /// What is wrong now: plugins that did not load, and parts that failed
    /// (empty when all is well).
    pub errors: Vec<Issue>,
    script: Rc<Script>,
    problems: Vec<Problem>,
    stamp: Stamp,
    write_status: bool,
}

impl DefinitionStore {
    /// Loads the plugins at `path` (the built-in UI alone when there are
    /// none).
    pub fn load(path: PathBuf, write_status: bool) -> Self {
        let mut s = Self {
            path,
            definition: builtin(),
            errors: Vec::new(),
            script: Rc::new(Script::builtin()),
            problems: Vec::new(),
            stamp: Stamp::new(),
            write_status,
        };
        s.reload();
        s
    }

    /// Reloads when a file changed. Returns true when anything changed,
    /// also when a part failed since.
    pub fn poll(&mut self) -> bool {
        if script::stamp(&self.path) != self.stamp {
            self.reload();
            return true;
        }
        if self.script.problems() != self.problems {
            self.report();
            return true;
        }
        false
    }

    fn reload(&mut self) {
        self.stamp = script::stamp(&self.path);
        let plugins = script::read_plugins(&self.path);
        // What the version before saved last is read again from there.
        self.script.save();
        let saved = self.path.with_extension("saved");
        self.script = Rc::new(Script::load_saved(&plugins, Some(&self.script), &saved));
        script::install(self.script.clone());
        self.report();
    }

    fn report(&mut self) {
        self.problems = self.script.problems();
        self.errors = self
            .problems
            .iter()
            .map(|p| Issue {
                severity: ui::Severity::Error,
                pointer: String::new(),
                message: p.to_string(),
                expected: None,
            })
            .collect();
        if self.write_status {
            self.write_status_file();
        }
    }

    /// Where the plugins' status is written.
    pub fn status_path(&self) -> PathBuf {
        status_path_for(&self.path)
    }

    pub fn status_json(&self) -> Value {
        json!({
            "status": if self.errors.is_empty() { "ok" } else { "error" },
            "path": self.path.display().to_string(),
            "running": self.script.running(),
            "errors": self
                .problems
                .iter()
                .map(|p| json!({"plugin": p.plugin, "part": p.what, "message": p.message}))
                .collect::<Vec<_>>(),
            "updated_at_unix_ms": SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
    }

    fn write_status_file(&self) {
        let path = self.status_path();
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let text = serde_json::to_string_pretty(&self.status_json()).unwrap_or_default();
        if let Err(e) = std::fs::write(&path, text + "\n") {
            eprintln!("babysit-app: cannot write {}: {e}", path.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::{DefinitionStore, status_path_for};

    #[test]
    fn the_plugins_load_reload_and_report() {
        let dir = std::env::temp_dir().join(format!("babysit-app-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = DefinitionStore::load(dir.clone(), false);
        assert!(store.script.running().is_empty() && store.errors.is_empty());
        assert!(!store.poll());

        std::fs::create_dir_all(&dir).unwrap();
        let write = |name: &str, text: &str| std::fs::write(dir.join(name), text).unwrap();
        write("a.luau", "local ui = require('babysit/ui')");
        write("b.luau", "");
        assert!(store.poll());
        assert_eq!(store.script.running(), ["a.luau", "b.luau"]);
        assert_eq!(store.errors, []);

        // One that does not load is reported; its last good version stays.
        write("a.luau", "local ui = = 1");
        assert!(store.poll());
        assert!(store.errors[0].message.contains("a.luau"));
        assert_eq!(store.script.running(), ["a.luau", "b.luau"]);

        // So is a part that fails as it draws, once.
        write(
            "a.luau",
            "require('babysit/ui').replace('ToolRow', function() error('boom') end)",
        );
        assert!(store.poll());
        assert_eq!(store.errors, []);
        let null = std::rc::Rc::new(serde_json::Value::Null);
        store.script.draw("ToolRow", "k", &null, &null);
        assert!(store.poll());
        assert!(store.errors.iter().any(|e| e.message.contains("boom")));
        assert!(!store.poll());

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(store.poll());
        assert!(store.script.running().is_empty() && store.errors.is_empty());
    }

    #[test]
    fn the_status_file_is_named_after_the_plugins() {
        assert_eq!(
            status_path_for(Path::new("/home/u/.config/babysit-app/plugins")),
            PathBuf::from("/home/u/.config/babysit-app/plugins.status.json")
        );
        assert_eq!(
            status_path_for(Path::new("/tmp/other.luau")),
            PathBuf::from("/tmp/other.status.json")
        );
        assert_eq!(
            status_path_for(Path::new("layouts/compact")),
            PathBuf::from("layouts/compact.status.json")
        );
    }
}
