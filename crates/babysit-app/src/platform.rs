//! The app as the engine's [`Platform`]: what the engine needs the app
//! itself for. The clipboard and installing an update run on the UI
//! thread, so they go to the window as [`Request`]s; asking the update
//! thread to check or stage again is a message, sent from the engine's
//! thread.

use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

use babysit_app_core::engine::{AppVersion, Platform};
use babysit_app_core::ui::data::TextUnit;
use babysit_app_core::ui::script::snapshot::Snapshot;
use futures::channel::mpsc;

use crate::update;

/// What the window carries out for the engine.
#[derive(Debug, Clone, PartialEq)]
pub enum Request {
    CopyText(String),
    /// Install the staged update of this version and restart.
    ApplyUpdate(AppVersion),
}

pub struct AppPlatform {
    /// On a touch screen (the iOS app): the text size is a scale in
    /// percent, and a host given still asks in the new-session sheet.
    touch: std::sync::atomic::AtomicBool,
    tx: mpsc::UnboundedSender<Request>,
    /// The update thread, in a release app bundle.
    checker: Mutex<Option<update::Checker>>,
    /// The plugins folder the engine fills with a host's (iOS).
    plugins: OnceLock<PathBuf>,
}

impl AppPlatform {
    /// The platform, and the requests for the window.
    pub fn new(touch: bool) -> (Arc<Self>, mpsc::UnboundedReceiver<Request>) {
        let (tx, rx) = mpsc::unbounded();
        let platform = Self {
            touch: touch.into(),
            tx,
            checker: Mutex::new(None),
            plugins: OnceLock::new(),
        };
        (Arc::new(platform), rx)
    }

    /// The update thread Check for Updates… asks.
    pub fn set_checker(&self, checker: update::Checker) {
        *self.checker.lock().expect("checker") = Some(checker);
    }

    /// The app takes the plugins of a host the user chooses into `dir`,
    /// which nobody can put files in (iOS).
    #[cfg_attr(not(any(target_os = "ios", test)), allow(dead_code))]
    pub fn take_plugins_into(&self, dir: PathBuf) {
        let _ = self.plugins.set(dir);
    }

    fn touch(&self) -> bool {
        self.touch.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Tests: a window that turns into a touch screen's.
    #[cfg(test)]
    pub fn set_touch(&self, touch: bool) {
        self.touch
            .store(touch, std::sync::atomic::Ordering::Relaxed);
    }
}

impl std::fmt::Debug for AppPlatform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppPlatform")
            .field("touch", &self.touch())
            .finish_non_exhaustive()
    }
}

impl Platform for AppPlatform {
    fn text_unit(&self) -> TextUnit {
        if self.touch() {
            TextUnit::Percent
        } else {
            TextUnit::Points
        }
    }

    fn starts_given_host_at_once(&self) -> bool {
        !self.touch()
    }

    fn navigates_by_history(&self) -> bool {
        !self.touch()
    }

    fn copy_text(&self, text: String) {
        let _ = self.tx.unbounded_send(Request::CopyText(text));
    }

    fn check_for_updates(&self) -> bool {
        self.checker
            .lock()
            .expect("checker")
            .as_ref()
            .is_some_and(update::Checker::check_now)
    }

    fn apply_update(&self, version: AppVersion) {
        let _ = self.tx.unbounded_send(Request::ApplyUpdate(version));
    }

    fn restage_update(&self) {
        if let Some(checker) = &*self.checker.lock().expect("checker") {
            checker.restage();
        }
    }

    fn takes_plugins(&self) -> bool {
        self.plugins.get().is_some()
    }

    fn store_plugins(&self, snapshot: Option<&Snapshot>) -> Result<(), String> {
        let dir = self.plugins.get().ok_or("this app takes no plugins")?;
        let none = Snapshot::default();
        let new = snapshot.unwrap_or(&none);
        // The same files again (each start reads them): nothing to load.
        if Snapshot::read(dir).is_ok_and(|old| old.files == new.files) {
            return Ok(());
        }
        new.write_to(dir)
    }
}

/// The engine's version of an update's.
pub fn app_version(v: update::Version) -> AppVersion {
    AppVersion {
        major: v.major,
        minor: v.minor,
        patch: v.patch,
    }
}
