//! Loading the UI: the built-in one, with the plugins of
//! `~/.config/babysit-app/plugins` (or `--ui PATH`) over it. Keeps the last
//! good version of a plugin when it does not load, and writes the status
//! next to the folder (`plugins.status.json`).

use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;

use babysit_app_core::ui::data::PluginItem;
use babysit_app_core::ui::script::snapshot::Snapshot;
use babysit_app_core::ui::script::{self, Problem, SavedFiles, Script, Stamp};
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

/// The plugins turned off, as the engine saved them: known before it runs,
/// so none of them starts.
fn plugins_off(config: &Path) -> Vec<String> {
    let text = std::fs::read(config.join("state.json")).unwrap_or_default();
    let state: Value = serde_json::from_slice(&text).unwrap_or_default();
    serde_json::from_value(state["settings"]["plugins_off"].clone()).unwrap_or_default()
}

/// The app's state file.
#[cfg(not(target_os = "ios"))]
pub fn state_path() -> PathBuf {
    config_dir().join("state.json")
}

/// Where the values of `ui.saved` are for the plugins at `path` with the
/// app's configuration in `config`, and what earlier versions kept there:
/// `earlier.state`, the state file's sidebar sections and closed groups,
/// and `earlier.folders`, those of the plugin `folders.luau` that came
/// before the built-in folders. Only read: an earlier version finds them as
/// they were.
fn saved_files(config: &Path, path: &Path) -> SavedFiles {
    let builtin_dir = config.join("plugins.saved");
    let mut problems = Vec::new();
    let mut read = |file: PathBuf| -> Value {
        let text = match std::fs::read(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Value::Null,
            Err(e) => {
                problems.push(format!("cannot read {}: {e}", file.display()));
                return Value::Null;
            }
        };
        serde_json::from_slice(&text).unwrap_or_else(|e| {
            problems.push(format!("cannot read {}: {e}", file.display()));
            Value::Null
        })
    };
    let state = read(config.join("state.json"));
    let folders: Vec<Value> = ["folders.luau.json", "folders.json"]
        .into_iter()
        .flat_map(|name| match read(builtin_dir.join(name)).get("folders") {
            Some(Value::Array(all)) => all.clone(),
            None | Some(Value::Null) => Vec::new(),
            // An empty table.
            Some(Value::Object(o)) if o.is_empty() => Vec::new(),
            // No folder: the UI says so.
            Some(other) => vec![other.clone()],
        })
        .collect();
    SavedFiles {
        dir: path.with_extension("saved"),
        builtin_dir,
        earlier: json!({
            "state": {
                "sections": state["sections"],
                "collapsed_groups": state["collapsed_groups"],
            },
            "folders": folders,
        }),
        problems,
        read_only: false,
    }
}

/// The UI with `plugins`, read from `path` when there is one, and the values
/// of `ui.saved`, which it does not write.
#[cfg(not(target_os = "ios"))]
pub fn read_only_script(plugins: &[script::Plugin], path: Option<&Path>) -> Script {
    let default = default_ui_path();
    let mut files = saved_files(&config_dir(), path.unwrap_or(&default));
    files.read_only = true;
    Script::load_saved(plugins, None, files)
}

/// Tracks the plugins' files and what runs of them.
pub struct PluginStore {
    pub path: PathBuf,
    /// What is wrong now: plugins that did not load, and parts that failed
    /// (empty when all is well).
    pub errors: Vec<Problem>,
    /// The plugins there are, also those turned off.
    pub items: Vec<PluginItem>,
    /// The names of those turned off.
    off: Vec<String>,
    script: Rc<Script>,
    stamp: Stamp,
    write_status: bool,
    /// Why the copy for other devices is not as the plugins are.
    snapshot_error: Option<Problem>,
    /// The app's configuration directory.
    config: PathBuf,
}

impl PluginStore {
    /// Loads the plugins at `path` (the built-in UI alone when there are
    /// none).
    pub fn load(path: PathBuf, write_status: bool) -> Self {
        Self::load_in(config_dir(), path, write_status)
    }

    fn load_in(config: PathBuf, path: PathBuf, write_status: bool) -> Self {
        let mut s = Self {
            path,
            errors: Vec::new(),
            items: Vec::new(),
            off: plugins_off(&config),
            script: Rc::new(Script::builtin()),
            stamp: Stamp::new(),
            write_status,
            snapshot_error: None,
            config,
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
        if self.script.problems() != self.errors {
            self.report();
            return true;
        }
        false
    }

    /// Runs the plugins but those in `off`. Returns whether that changed.
    pub fn set_off(&mut self, off: Vec<String>) -> bool {
        if off == self.off {
            return false;
        }
        self.off = off;
        self.reload();
        true
    }

    fn reload(&mut self) {
        self.stamp = script::stamp(&self.path);
        let mut plugins = script::read_plugins(&self.path);
        let on = |name: &str| !self.off.iter().any(|o| o == name);
        self.items = plugins
            .iter()
            .map(|p| PluginItem {
                name: p.name.clone(),
                on: on(&p.name),
            })
            .collect();
        plugins.retain(|p| on(&p.name));
        // What the version before saved last is read again from there.
        self.script.save();
        let files = saved_files(&self.config, &self.path);
        self.script = Rc::new(Script::load_saved(&plugins, Some(&self.script), files));
        script::install(self.script.clone());
        // Not for `--ui PATH`: what is tried out stays on this Mac.
        let own = self.path == self.config.join("plugins");
        if self.write_status && own && !cfg!(target_os = "ios") {
            self.write_snapshot();
        }
        self.report();
    }

    fn report(&mut self) {
        self.errors = self.script.problems();
        self.errors.extend(self.snapshot_error.clone());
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
            "errors": self.errors
                .iter()
                .map(|p| json!({"plugin": p.plugin, "part": p.what, "message": p.message}))
                .collect::<Vec<_>>(),
            "updated_at_unix_ms": SystemTime::now()
                .duration_since(SystemTime::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
        })
    }

    /// Writes the plugins as one file next to their folder, for an iPhone
    /// or iPad to follow. A folder that cannot be read whole leaves the
    /// last one, and is reported: the other device would not know.
    fn write_snapshot(&mut self) {
        let path = self.path.with_extension("snapshot.json");
        let app = std::env::current_exe().map(|p| p.to_string_lossy().into_owned());
        let text = Snapshot::read(&self.path).and_then(|s| {
            let app = app.ok();
            Snapshot { app, ..s }.to_json()
        });
        self.snapshot_error = text.as_ref().err().map(|e| Problem {
            plugin: "plugins.snapshot.json".into(),
            what: None,
            message: e.clone(),
        });
        if let Ok(text) = text {
            crate::settings::write_file(&path, &text);
        }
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
    use babysit_app_core::ui::script::snapshot::Snapshot;
    use std::path::{Path, PathBuf};

    use super::{PluginStore, status_path_for};

    #[test]
    fn the_plugins_load_reload_and_report() {
        let dir = std::env::temp_dir().join(format!("babysit-app-store-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut store = PluginStore::load_in(dir.join("config"), dir.clone(), false);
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
        assert!(store.errors[0].plugin.contains("a.luau"));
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

    /// The app's sections and the folders of the plugin `folders.luau` that
    /// came before come as folders, with what it takes to go back left as it
    /// is: also while that plugin is still there, which replaces a component
    /// that is gone.
    #[test]
    fn the_files_of_earlier_versions_are_taken_over() {
        let dir = std::env::temp_dir().join(format!("babysit-app-earlier-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        let saved = dir.join("plugins.saved");
        std::fs::create_dir_all(&plugins).unwrap();
        std::fs::create_dir_all(&saved).unwrap();
        let state = r#"{"sections": [{"id": "s1", "name": "Work",
            "sessions": [{"host": "ts://gone", "id": "off"}]}]}"#;
        let own = r#"{"folders": [{"id": "f1", "name": "Mine", "sessions": ["local/a"]}]}"#;
        let plugin = "local ui = require('babysit/ui')
            local folders = ui.saved('folders', {})
            ui.replace('SessionRow', function() return text { id = 'mine', text = 'x' } end)
            ui.replace('SectionRow', function() end)";
        let old = [
            (dir.join("state.json"), state),
            (saved.join("folders.luau.json"), own),
            (plugins.join("folders.luau"), plugin),
        ];
        for (file, text) in &old {
            std::fs::write(file, text).unwrap();
        }
        // Another place for the plugins does not change where the folders are.
        for path in [plugins.clone(), plugins.clone(), dir.join("other")] {
            let store = PluginStore::load_in(dir.clone(), path.clone(), false);
            let groups = store.script.session_groups(&std::rc::Rc::default());
            let named: Vec<(&str, usize)> = groups
                .iter()
                .map(|g| (g.title.as_str(), g.sessions.len()))
                .collect();
            assert_eq!(named, [("Work", 1), ("Mine", 1)]);
            let errors: Vec<String> = store.errors.iter().map(ToString::to_string).collect();
            if path == plugins {
                assert_eq!(errors.len(), 1);
                assert!(errors[0].contains("no component SectionRow"), "{errors:?}");
            } else {
                assert!(errors.is_empty(), "{errors:?}");
            }
            assert!(store.script.running().is_empty());
        }
        for (file, text) in &old {
            assert_eq!(std::fs::read_to_string(file).unwrap(), *text);
        }

        // A state file that cannot be read is told, and the rest comes.
        std::fs::remove_file(saved.join("babysit-default.json")).unwrap();
        std::fs::write(dir.join("state.json"), "{").unwrap();
        let store = PluginStore::load_in(dir.clone(), dir.join("other"), false);
        assert!(store.errors[0].message.contains("state.json"));
        assert_eq!(
            store.script.session_groups(&std::rc::Rc::default()).len(),
            1
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// An iPhone or iPad reads the plugins as one file, with each change,
    /// also one that does not load. Plugins tried out from elsewhere are
    /// not in it.
    #[test]
    fn the_plugins_are_kept_as_one_file_too() {
        let dir = std::env::temp_dir().join(format!("babysit-app-snapshot-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(plugins.join("b")).unwrap();
        std::fs::write(plugins.join("b/init.luau"), "").unwrap();
        let read = || Snapshot::parse(&std::fs::read(dir.join("plugins.snapshot.json")).unwrap());
        let mut store = PluginStore::load_in(dir.clone(), plugins.clone(), true);
        assert_eq!(
            read().unwrap().files,
            Snapshot::read(&plugins).unwrap().files
        );
        assert!(read().unwrap().app.is_some());
        std::fs::write(plugins.join("a.luau"), "= 1").unwrap();
        assert!(store.poll());
        assert_eq!(read().unwrap().files.len(), 2);
        let snapshot_errors = |store: &PluginStore| {
            let of = |p: &&super::Problem| p.plugin == "plugins.snapshot.json";
            store.errors.iter().filter(of).count()
        };
        assert_eq!(snapshot_errors(&store), 0);
        // One that cannot be copied is told, and the last copy stays.
        std::fs::write(plugins.join("c.luau"), [0xff]).unwrap();
        assert!(store.poll());
        assert_eq!(snapshot_errors(&store), 1);
        assert_eq!(read().unwrap().files.len(), 2);
        std::fs::remove_file(plugins.join("c.luau")).unwrap();
        assert!(store.poll());
        assert_eq!(snapshot_errors(&store), 0);

        let other = dir.join("other");
        std::fs::create_dir_all(&other).unwrap();
        PluginStore::load_in(dir.clone(), other, true);
        assert!(!dir.join("other.snapshot.json").exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// One turned off does not run, from the start too, and is listed.
    #[test]
    fn a_plugin_turned_off_does_not_run() {
        let dir = std::env::temp_dir().join(format!("babysit-app-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let plugins = dir.join("plugins");
        std::fs::create_dir_all(&plugins).unwrap();
        for name in ["a.luau", "b.luau"] {
            std::fs::write(plugins.join(name), "").unwrap();
        }
        let state = r#"{"settings": {"plugins_off": ["a.luau"]}}"#;
        std::fs::write(dir.join("state.json"), state).unwrap();
        let mut store = PluginStore::load_in(dir.clone(), plugins, false);
        let items = |s: &PluginStore| -> Vec<(String, bool)> {
            s.items.iter().map(|p| (p.name.clone(), p.on)).collect()
        };
        assert_eq!(store.script.running(), ["b.luau"]);
        assert_eq!(
            items(&store),
            [("a.luau".into(), false), ("b.luau".into(), true)]
        );
        assert!(!store.set_off(vec!["a.luau".into()]), "as it was");
        assert!(store.set_off(vec!["b.luau".into()]));
        assert_eq!(store.script.running(), ["a.luau"]);
        assert!(store.set_off(Vec::new()));
        assert_eq!(store.script.running(), ["a.luau", "b.luau"]);
        std::fs::remove_dir_all(&dir).unwrap();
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
