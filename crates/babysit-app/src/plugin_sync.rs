//! Copies the Mac's plugins to the user's iPhone and iPad with iCloud's
//! key-value store. One way: the Mac sends the text of all its plugins as
//! one value, so a device never has a part of them, and the others put it in
//! place of theirs.
//!
//! The Mac sends only after its files changed from what it sent last, so two
//! Macs do not overwrite each other in turns: what was sent last stays.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use babysit_app_core::ui::data::{PluginsSync, SyncProblem};
use babysit_app_core::ui::script::{plugin_files, read_plugins};
use serde::{Deserialize, Serialize};

/// The value's key in the store.
#[cfg(any(target_os = "macos", target_os = "ios"))]
const KEY: &str = "plugins";
/// iCloud's store holds 1 MB; some is left for its own bookkeeping.
const MAX_BYTES: usize = 900_000;
/// How often the files and the store are compared.
const EVERY: Duration = Duration::from_secs(2);

/// The text of plugins, by path in their folder.
type Files = BTreeMap<String, String>;

/// What is in the store, and in the record of what was sent or put in place
/// last.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Snapshot {
    sent_at_unix_ms: u64,
    files: Files,
}

/// Where the value is: iCloud, or a test's.
pub trait Cloud {
    /// False when this build may not use it.
    fn available(&self) -> bool;
    fn get(&self) -> Option<String>;
    fn set(&self, value: &str);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// The Mac's.
    #[cfg_attr(target_os = "ios", allow(dead_code))]
    Send,
    /// The iPhone's and iPad's.
    #[cfg_attr(not(target_os = "ios"), allow(dead_code))]
    Receive,
}

pub struct PluginSync {
    cloud: Box<dyn Cloud>,
    direction: Direction,
    /// The plugins' folder.
    dir: PathBuf,
    /// The last snapshot sent or put in place.
    record: PathBuf,
    last: Option<Snapshot>,
    /// Read from the files the time before: they are sent once they rest.
    seen: Option<Files>,
    checked: Option<Instant>,
}

impl PluginSync {
    /// `config`: the app's configuration directory, which holds the plugins.
    pub fn new(cloud: Box<dyn Cloud>, direction: Direction, config: &Path) -> Self {
        let record = config.join("plugins.synced.json");
        let last = std::fs::read(&record)
            .ok()
            .and_then(|text| serde_json::from_slice(&text).ok());
        Self {
            cloud,
            direction,
            dir: config.join("plugins"),
            record,
            last,
            seen: None,
            checked: None,
        }
    }

    /// Called often; compares now and then. The state when it did.
    pub fn poll(&mut self) -> Option<PluginsSync> {
        if self.checked.is_some_and(|at| at.elapsed() < EVERY) {
            return None;
        }
        self.checked = Some(Instant::now());
        Some(self.step())
    }

    fn step(&mut self) -> PluginsSync {
        let done = if !self.cloud.available() {
            Err(SyncProblem::Unavailable)
        } else {
            match self.direction {
                Direction::Send => self.send(),
                Direction::Receive => self.receive(),
            }
        };
        PluginsSync {
            at_unix_ms: self.last.as_ref().map(|s| s.sent_at_unix_ms),
            problem: done.err(),
        }
    }

    fn send(&mut self) -> Result<(), SyncProblem> {
        // No folder is not "no plugins": it may be on its way back.
        if !self.dir.is_dir() {
            return Ok(());
        }
        let files = read_files(&self.dir).ok_or(SyncProblem::Unreadable)?;
        let rests = self.seen.as_ref() == Some(&files);
        self.seen = Some(files.clone());
        let sent = match &self.last {
            Some(last) => last.files == files,
            // A Mac that never had plugins does not take others' away.
            None => files.is_empty(),
        };
        if sent || !rests {
            return Ok(());
        }
        let snapshot = Snapshot {
            sent_at_unix_ms: now_unix_ms(),
            files,
        };
        let text = serde_json::to_string(&snapshot).map_err(|_| SyncProblem::Unreadable)?;
        if text.len() > MAX_BYTES {
            return Err(SyncProblem::TooLarge);
        }
        self.cloud.set(&text);
        self.keep(snapshot)
    }

    fn receive(&mut self) -> Result<(), SyncProblem> {
        let Some(text) = self.cloud.get() else {
            return Ok(());
        };
        let new: Snapshot = serde_json::from_str(&text).map_err(|_| SyncProblem::Unreadable)?;
        if self.last.as_ref() == Some(&new) {
            return Ok(());
        }
        if !new.files.keys().all(|path| is_plugin_path(path)) {
            return Err(SyncProblem::Unreadable);
        }
        self.swap_folder(&new.files)
            .map_err(|_| SyncProblem::NotSaved)?;
        self.keep(new)
    }

    /// Writes all files beside the folder, then swaps the two. Ended in
    /// between, it does the same again at the next start: nothing is recorded
    /// yet.
    fn swap_folder(&self, files: &Files) -> std::io::Result<()> {
        let new = self.dir.with_extension("new");
        remove_dir(&new)?;
        std::fs::create_dir_all(&new)?;
        for (path, text) in files {
            let path = new.join(path);
            if let Some(dir) = path.parent() {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::write(path, text)?;
        }
        // Those made on this device before the first time are kept.
        let before = self.dir.with_extension("before-sync");
        if self.last.is_none() && self.dir.is_dir() && !before.exists() {
            std::fs::rename(&self.dir, before)?;
        }
        remove_dir(&self.dir)?;
        std::fs::rename(new, &self.dir)
    }

    fn keep(&mut self, snapshot: Snapshot) -> Result<(), SyncProblem> {
        let text = serde_json::to_vec(&snapshot).map_err(|_| SyncProblem::NotSaved)?;
        self.last = Some(snapshot);
        std::fs::write(&self.record, text).map_err(|_| SyncProblem::NotSaved)
    }
}

fn remove_dir(dir: &Path) -> std::io::Result<()> {
    match std::fs::remove_dir_all(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
        _ => Ok(()),
    }
}

/// None when a file cannot be read: the plugins without it are not sent.
fn read_files(dir: &Path) -> Option<Files> {
    read_plugins(dir)
        .iter()
        .flat_map(|p| plugin_files(dir, &p.name))
        .map(|path| Some((path.clone(), std::fs::read_to_string(dir.join(path)).ok()?)))
        .collect()
}

/// Only Luau files inside the folder are written.
fn is_plugin_path(path: &str) -> bool {
    let path = Path::new(path);
    path.extension().is_some_and(|e| e == "luau")
        && path.components().all(|c| matches!(c, Component::Normal(_)))
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

/// iCloud's key-value store of the app, one for the Mac and iOS app (the
/// entitlement `com.apple.developer.ubiquity-kvstore-identifier`).
#[cfg(any(target_os = "macos", target_os = "ios"))]
pub struct ICloud {
    available: bool,
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl ICloud {
    pub fn new() -> Self {
        // Also asks for what changed while the app did not run. False
        // without the entitlement, as in a development build.
        let available = objc2_foundation::NSUbiquitousKeyValueStore::defaultStore().synchronize();
        Self { available }
    }
}

/// Asks iCloud for what changed while the app was in the background.
#[cfg(target_os = "ios")]
pub fn refresh() {
    objc2_foundation::NSUbiquitousKeyValueStore::defaultStore().synchronize();
}

#[cfg(any(target_os = "macos", target_os = "ios"))]
impl Cloud for ICloud {
    fn available(&self) -> bool {
        self.available
    }

    fn get(&self) -> Option<String> {
        let store = objc2_foundation::NSUbiquitousKeyValueStore::defaultStore();
        let key = objc2_foundation::NSString::from_str(KEY);
        store.stringForKey(&key).map(|s| s.to_string())
    }

    fn set(&self, value: &str) {
        use objc2_foundation::NSString;
        let store = objc2_foundation::NSUbiquitousKeyValueStore::defaultStore();
        store.setString_forKey(Some(&NSString::from_str(value)), &NSString::from_str(KEY));
        store.synchronize();
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;

    #[derive(Clone, Default)]
    struct Fake(Rc<RefCell<Option<String>>>);

    impl Cloud for Fake {
        fn available(&self) -> bool {
            true
        }
        fn get(&self) -> Option<String> {
            self.0.borrow().clone()
        }
        fn set(&self, value: &str) {
            *self.0.borrow_mut() = Some(value.to_owned());
        }
    }

    struct Device {
        config: PathBuf,
        sync: PluginSync,
    }

    impl Device {
        fn new(name: &str, cloud: &Fake, direction: Direction) -> Self {
            let name = format!("babysit-app-sync-{name}-{}", std::process::id());
            let config = std::env::temp_dir().join(name);
            let _ = std::fs::remove_dir_all(&config);
            std::fs::create_dir_all(config.join("plugins")).unwrap();
            let sync = PluginSync::new(Box::new(cloud.clone()), direction, &config);
            Self { config, sync }
        }
        fn write(&self, path: &str, text: &str) {
            let path = self.config.join("plugins").join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        fn files(&self) -> Vec<(String, String)> {
            let files = read_files(&self.config.join("plugins")).unwrap();
            files.into_iter().collect()
        }
        /// Files are sent once they rest: the second time.
        fn steps(&mut self) -> Option<SyncProblem> {
            self.sync.step();
            self.sync.step().problem
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.config);
        }
    }

    #[test]
    fn what_the_mac_has_replaces_what_the_phone_has() {
        let cloud = Fake::default();
        let mut mac = Device::new("mac", &cloud, Direction::Send);
        let mut phone = Device::new("phone", &cloud, Direction::Receive);
        phone.write("old.luau", "-- made here");
        assert_eq!(phone.steps(), None);
        assert_eq!(phone.files().len(), 1);

        mac.write("a.luau", "-- a");
        mac.write("b/init.luau", "require('./x')");
        mac.write("b/x.luau", "return 1");
        mac.sync.step();
        assert_eq!(cloud.get(), None, "an edit is sent once it rests");
        assert_eq!(mac.steps(), None);
        assert_eq!(phone.steps(), None);
        assert_eq!(phone.files(), mac.files());
        assert_eq!(phone.files().len(), 3);
        let kept = phone.config.join("plugins.before-sync/old.luau");
        assert_eq!(std::fs::read_to_string(kept).unwrap(), "-- made here");

        // What is deleted goes there too, up to the last one.
        std::fs::remove_dir_all(mac.config.join("plugins/b")).unwrap();
        mac.steps();
        phone.steps();
        assert_eq!(phone.files(), [("a.luau".into(), "-- a".into())]);
        std::fs::remove_file(mac.config.join("plugins/a.luau")).unwrap();
        mac.steps();
        phone.steps();
        assert!(phone.files().is_empty());
    }

    #[test]
    fn a_mac_sends_only_its_own_changes() {
        let cloud = Fake::default();
        let mut one = Device::new("one", &cloud, Direction::Send);
        let mut two = Device::new("two", &cloud, Direction::Send);
        one.write("a.luau", "-- one");
        one.steps();
        let sent = cloud.get();
        assert!(sent.is_some());

        // One without plugins, or without the folder, takes none away.
        two.steps();
        assert_eq!(cloud.get(), sent);
        std::fs::remove_dir_all(one.config.join("plugins")).unwrap();
        one.steps();
        assert_eq!(cloud.get(), sent);

        // What the other sent is not sent over, also after a restart.
        one.write("a.luau", "-- one");
        two.write("a.luau", "-- two");
        two.steps();
        let sent = cloud.get();
        one.steps();
        one.sync = PluginSync::new(Box::new(cloud.clone()), Direction::Send, &one.config);
        one.steps();
        assert_eq!(cloud.get(), sent);
    }

    #[test]
    fn what_cannot_be_sent_or_used_changes_nothing() {
        let cloud = Fake::default();
        let mut mac = Device::new("large", &cloud, Direction::Send);
        mac.write("a.luau", &"-".repeat(MAX_BYTES));
        assert_eq!(mac.steps(), Some(SyncProblem::TooLarge));
        std::fs::write(mac.config.join("plugins/a.luau"), [0xff]).unwrap();
        assert_eq!(mac.steps(), Some(SyncProblem::Unreadable));
        assert_eq!(cloud.get(), None);

        let mut phone = Device::new("bad", &cloud, Direction::Receive);
        phone.write("mine.luau", "");
        for path in ["../out.luau", "/out.luau", "a.txt"] {
            let files = Files::from([(path.to_owned(), String::new())]);
            let bad = Snapshot {
                sent_at_unix_ms: 1,
                files,
            };
            cloud.set(&serde_json::to_string(&bad).unwrap());
            assert_eq!(phone.steps(), Some(SyncProblem::Unreadable), "{path}");
        }
        cloud.set("no JSON");
        assert_eq!(phone.steps(), Some(SyncProblem::Unreadable));
        assert_eq!(phone.files().len(), 1);
    }
}
