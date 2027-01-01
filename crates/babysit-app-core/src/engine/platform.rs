//! What the engine asks of the app it runs in: the [`Platform`]. The app
//! (the Mac's or the iOS app's process) implements it and gives it to the
//! engine ([`super::Options::platform`]); what it finds out comes back as
//! [`Report`]s ([`super::EngineHandle::report`]), which are not actions:
//! no client or plugin sends them.

use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::ui::data::TextUnit;
use crate::ui::script::snapshot::Snapshot;

/// A version of the app (`X.Y.Z`), ordered by its numbers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AppVersion {
    pub major: u64,
    pub minor: u64,
    pub patch: u64,
}

impl fmt::Display for AppVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)
    }
}

/// The app the engine runs in. Called on the engine's thread: an
/// implementation hands what needs the UI's thread over to it (a channel)
/// and answers at once.
pub trait Platform: Send + Sync + fmt::Debug {
    /// The unit `make_text_bigger` and `make_text_smaller` step in.
    fn text_unit(&self) -> TextUnit;

    /// `begin_new_session` with a host the UI gave starts the
    /// session there at once, without the sheet (the Mac; a touch screen
    /// shows the sheet).
    fn starts_given_host_at_once(&self) -> bool;

    /// Back and Forward go through the sessions shown, as in a browser
    /// (the Mac). Elsewhere (a touch screen, a stack of pages) Back goes
    /// to the parent session and there is no Forward.
    fn navigates_by_history(&self) -> bool;

    /// Puts `text` on the clipboard.
    fn copy_text(&self, text: String);

    /// Asks the update thread to check for an update at once; false when
    /// it cannot (it stopped). Its results come as [`Report`]s. Only
    /// called after [`Report::UpdatesAvailable`].
    fn check_for_updates(&self) -> bool;

    /// Installs the verified update to `version` (one
    /// [`Report::UpdateReady`] offered) and restarts into it. A failure
    /// comes as [`Report::InstallFailed`].
    fn apply_update(&self, version: AppVersion);

    /// Asks the update thread to stage the offered update again (its
    /// staged app was gone or broken).
    fn restage_update(&self);

    /// The app runs the plugins of a host the user chooses, as nobody can
    /// put files in its own folder (iOS).
    fn takes_plugins(&self) -> bool {
        false
    }

    /// Makes the app's plugins folder hold `snapshot` (`None`: nothing).
    /// The window loads what changed.
    fn store_plugins(&self, snapshot: Option<&Snapshot>) -> Result<(), String> {
        let _ = snapshot;
        Err("this app takes no plugins".into())
    }
}

/// A platform that does nothing (tests, `ui render`): the Mac's text
/// size and history, no clipboard, no updates.
#[derive(Debug, Default)]
pub struct NoPlatform;

impl Platform for NoPlatform {
    fn text_unit(&self) -> TextUnit {
        TextUnit::Points
    }
    fn starts_given_host_at_once(&self) -> bool {
        true
    }
    fn navigates_by_history(&self) -> bool {
        true
    }
    fn copy_text(&self, _: String) {}
    fn check_for_updates(&self) -> bool {
        false
    }
    fn apply_update(&self, _: AppVersion) {}
    fn restage_update(&self) {}
}

/// A shared platform.
pub type SharedPlatform = Arc<dyn Platform>;

/// What the platform reports to the engine: not an action (no client or
/// plugin sends one, and `$.actions` does not list them).
#[derive(Debug, Clone, PartialEq)]
pub enum Report {
    /// The font families that can be chosen in Settings, sorted (listed
    /// again before the Settings sheet opens).
    Fonts(Vec<String>),
    /// The app checks for updates (a release app bundle): Check for
    /// Updates… can run.
    UpdatesAvailable,
    /// A verified update to `version` is staged: it is offered.
    UpdateReady(AppVersion),
    /// Check for Updates… found nothing newer than the running `version`.
    UpToDate(String),
    /// Check for Updates… failed.
    UpdateCheckFailed(String),
    /// Check for Updates… downloads `version`: `received` of `total`
    /// bytes (0: unknown).
    UpdateDownloading {
        version: String,
        received: u64,
        total: u64,
    },
    /// Check for Updates… verifies the download of `version`.
    UpdateVerifying(String),
    /// Installing the update failed with `error` (the old app runs on);
    /// `restage`: its staged app is gone or broken.
    InstallFailed { error: String, restage: bool },
}
