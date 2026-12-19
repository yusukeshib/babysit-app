//! The app update the window offers (`$.view.update`): its toast, the app
//! menu's Restart to Update and Check for Updates… items, installing it and
//! restarting, and the result of a check the user asked for
//! (`$.view.update_check`).

use std::path::PathBuf;

use anyhow::Context as _;
use gpui_kit::*;

use super::WindowView;
use super::keys::{self, AppMenuState, UpdateMenu};
use crate::update;

/// A verified update the window offers.
pub(super) struct UpdateOffer {
    /// The running bundle it replaces.
    bundle: PathBuf,
    pub(super) staged: update::Staged,
    pub(super) state: UpdateState,
    /// The user closed its toast (`dismiss_update`). Kept while the same
    /// version is offered again; a newer one, a restart or Check for
    /// Updates… shows the toast again. The app menu's Restart to Update
    /// item stays either way.
    pub(super) dismissed: bool,
    /// The newest version reported while this one installs: offered when
    /// the install fails. When it succeeds, the app restarts into this one,
    /// whose update thread offers the newer version again.
    pending: Option<update::Staged>,
}

impl UpdateOffer {
    /// A verified version reported while this offer installs: kept for
    /// [`Self::install_failed`] when it is at least as new as the one
    /// installing (the same version after it was staged again). The
    /// install goes on.
    fn hold(&mut self, staged: update::Staged) {
        let newest = self.pending.as_ref().unwrap_or(&self.staged).version;
        if staged.version >= newest {
            self.pending = Some(staged);
        }
    }

    /// The install failed with `error`: a version reported meanwhile is
    /// offered instead; otherwise the error shows and retrying is allowed.
    /// The toast shows again either way. Whether to ask the update thread
    /// to stage the update again (`restage`: its staged app is gone or
    /// broken, so retrying it cannot succeed).
    fn install_failed(&mut self, error: String, restage: bool) -> bool {
        self.dismissed = false;
        match self.pending.take() {
            Some(next) => {
                self.staged = next;
                self.state = UpdateState::Ready;
                false
            }
            None => {
                self.state = UpdateState::Failed(error);
                restage
            }
        }
    }
}

#[derive(Debug, PartialEq)]
pub(super) enum UpdateState {
    Ready,
    Installing,
    /// The install failed (the old bundle stays); retrying is allowed.
    Failed(String),
}

/// A check the user asked for (Check for Updates…) and its result.
#[derive(Debug, PartialEq)]
pub(super) enum UpdateCheck {
    Checking,
    /// A newer version downloads: `received` of `total` bytes (0:
    /// unknown).
    Downloading {
        version: String,
        received: u64,
        total: u64,
    },
    /// A newer version is verified and staged.
    Verifying(String),
    /// Nothing newer than the running version (`X.Y.Z`).
    UpToDate(String),
    Failed(String),
}

impl UpdateCheck {
    /// The check still runs (no result yet).
    pub(super) fn runs(&self) -> bool {
        matches!(
            self,
            UpdateCheck::Checking | UpdateCheck::Downloading { .. } | UpdateCheck::Verifying(_)
        )
    }
}

impl WindowView {
    /// Tells `checker` whenever the window becomes active, and enables
    /// Check for Updates… (which asks it to check at once).
    pub fn watch_updates(&mut self, checker: update::Checker, cx: &mut Context<Self>) {
        self.update_checker = Some(checker);
        self.update_changed(cx);
    }

    /// Offers a verified update of `bundle` (`$.view.update`), with its
    /// toast unless the user dismissed it for this version. Nothing is
    /// installed until the user runs `apply_update`. While an update
    /// installs, a newer one waits until that install fails.
    pub fn offer_update(
        &mut self,
        bundle: PathBuf,
        staged: update::Staged,
        cx: &mut Context<Self>,
    ) {
        if let Some(offer) = &mut self.update
            && offer.state == UpdateState::Installing
        {
            return offer.hold(staged);
        }
        let dismissed = self
            .update
            .as_ref()
            .is_some_and(|u| u.dismissed && u.staged.version == staged.version);
        // A check the user asked for found it: its toast says so.
        let asked = self.update_check.take().is_some();
        self.update = Some(UpdateOffer {
            bundle,
            staged,
            state: UpdateState::Ready,
            dismissed: dismissed && !asked,
            pending: None,
        });
        self.update_changed(cx);
    }

    /// The update thread's report: a verified update is offered (for
    /// `bundle`); the result of Check for Updates… is shown in its toast.
    pub fn update_reported(
        &mut self,
        bundle: PathBuf,
        report: update::Report,
        cx: &mut Context<Self>,
    ) {
        match report {
            update::Report::Ready(staged) => return self.offer_update(bundle, staged, cx),
            update::Report::UpToDate { version } => match &mut self.update {
                // The offered build is still the newest: show it again.
                Some(offer) => {
                    offer.dismissed = false;
                    self.update_check = None;
                }
                None => self.update_check = Some(UpdateCheck::UpToDate(version)),
            },
            update::Report::Failed(e) => {
                eprintln!("babysit-app: check for updates: {e}");
                self.update_check = Some(UpdateCheck::Failed(e));
            }
            // Only while the check's toast is open: one closed stays
            // closed until the result.
            update::Report::Progress(p) => {
                if !self.update_check.as_ref().is_some_and(UpdateCheck::runs) {
                    return;
                }
                self.update_check = Some(match p {
                    update::Progress::Downloading {
                        version,
                        received,
                        total,
                    } => UpdateCheck::Downloading {
                        version,
                        received,
                        total,
                    },
                    update::Progress::Verifying { version } => UpdateCheck::Verifying(version),
                });
            }
        }
        self.update_changed(cx);
    }

    /// Check for Updates…: asks the update thread to check at once. Its
    /// result comes as [`Self::update_reported`].
    pub(super) fn check_for_updates(&mut self, cx: &mut Context<Self>) {
        if self.update_check.as_ref().is_some_and(UpdateCheck::runs) {
            return;
        }
        let Some(checker) = &self.update_checker else {
            return;
        };
        self.update_check = if checker.check_now() {
            Some(UpdateCheck::Checking)
        } else {
            Some(UpdateCheck::Failed("the update thread stopped".into()))
        };
        self.update_changed(cx);
    }

    /// Installs the offered update and restarts: replaces the bundle on a
    /// background thread, then opens the new one (with this one's `--ui`)
    /// and quits. On failure the old bundle stays and the toast says why
    /// (shown again if it was closed), see [`Self::install_failed`].
    pub(super) fn apply_update(&mut self, cx: &mut Context<Self>) {
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("apply_update: no update is ready", cx);
        };
        if offer.state == UpdateState::Installing {
            return;
        }
        offer.state = UpdateState::Installing;
        offer.dismissed = false;
        let (bundle, staged) = (offer.bundle.clone(), offer.staged.clone());
        let cwd = std::env::current_dir().unwrap_or_default();
        let args = update::relaunch_args(std::env::args_os().skip(1), &cwd);
        self.update_check = None;
        self.update_changed(cx);
        let task = cx.background_spawn(async move {
            let bundle = update::install(&bundle, &staged)?;
            update::relaunch_after_exit(&bundle, &args)
                .context("installed; quit and open Babysit again")
                .map_err(update::InstallError::Other)
        });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |v, cx| match result {
                Ok(()) => cx.quit(),
                Err(e) => v.install_failed(e, cx),
            });
        })
        .detach();
    }

    /// The install failed: a build reported meanwhile is offered instead,
    /// else the toast shows the error. When the staged app is gone or
    /// broken, the update thread stages the update again; its report
    /// offers it anew.
    fn install_failed(&mut self, error: update::InstallError, cx: &mut Context<Self>) {
        let restage = matches!(error, update::InstallError::Staged(_));
        let error = format!("{:#}", error.into_error());
        eprintln!("babysit-app: update: {error}");
        let Some(offer) = &mut self.update else {
            return;
        };
        if offer.install_failed(error, restage)
            && let Some(checker) = &self.update_checker
        {
            checker.restage();
        }
        self.update_changed(cx);
    }

    /// Hides the update toast (`dismiss_update`): the result of Check for
    /// Updates… when it shows one, else the offered version's.
    pub(super) fn dismiss_update(&mut self, cx: &mut Context<Self>) {
        if self.update_check.is_some() {
            self.update_check = None;
            return self.update_changed(cx);
        }
        let Some(offer) = &mut self.update else {
            return self.set_local_notice("dismiss_update: no update is offered", cx);
        };
        offer.dismissed = true;
        self.update_changed(cx);
    }

    /// The app menu's update items now.
    pub(super) fn app_menu_state(&self) -> AppMenuState {
        AppMenuState {
            update: match &self.update {
                None => UpdateMenu::None,
                Some(u) if u.state == UpdateState::Installing => UpdateMenu::Installing,
                Some(u) => UpdateMenu::Ready(u.staged.version.to_string()),
            },
            can_check: self.update_checker.is_some(),
            checking: self.update_check.as_ref().is_some_and(UpdateCheck::runs),
            quiet_shown: self.data["current"]["quiet_shown"].as_bool() == Some(true),
        }
    }

    /// Whether the app menu's Restart to Update item runs now.
    pub(super) fn can_apply_update(&self) -> bool {
        self.update
            .as_ref()
            .is_some_and(|u| u.state != UpdateState::Installing)
    }

    /// Whether Check for Updates… runs now: a release app bundle, no check
    /// running, no install running.
    pub(super) fn can_check_for_updates(&self) -> bool {
        let state = self.app_menu_state();
        state.can_check && !state.checking && state.update != UpdateMenu::Installing
    }

    /// The offer or check changed: `$.view`, the app menu and the window.
    pub(super) fn update_changed(&mut self, cx: &mut Context<Self>) {
        self.compose();
        keys::set_app_menu_state(self.app_menu_state(), &self.definition, cx);
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI Kit's `test` attribute would replace `#[test]`.
    use std::path::PathBuf;

    use super::{UpdateOffer, UpdateState};
    use crate::update;

    /// A staged version `0.<minor>.<patch>`.
    fn staged(minor: u64, patch: u64) -> update::Staged {
        update::Staged {
            version: update::Version {
                major: 0,
                minor,
                patch,
            },
            app: PathBuf::from(format!("/cache/0.{minor}.{patch}/Babysit.app")),
        }
    }

    /// An offer of `0.1.<patch>` whose install runs, its toast closed
    /// before.
    fn installing(patch: u64) -> UpdateOffer {
        UpdateOffer {
            bundle: PathBuf::from("/Applications/Babysit.app"),
            staged: staged(1, patch),
            state: UpdateState::Installing,
            dismissed: true,
            pending: None,
        }
    }

    #[test]
    fn a_newer_build_reported_during_an_install_is_offered_when_it_fails() {
        let mut offer = installing(5);
        offer.hold(staged(1, 7));
        // An older report does not replace the newest.
        offer.hold(staged(1, 6));
        offer.hold(staged(1, 4));
        // Versions are compared by their numbers: 0.2.0 is newer than 0.1.7.
        offer.hold(staged(2, 0));
        offer.hold(staged(1, 166));
        // The newer version is staged afresh: no need to stage it again.
        assert!(!offer.install_failed("copying the update failed".into(), true));
        assert_eq!(offer.staged, staged(2, 0));
        assert_eq!(offer.state, UpdateState::Ready);
        assert!(!offer.dismissed);
        assert!(offer.pending.is_none());
    }

    #[test]
    fn the_same_build_staged_again_during_an_install_replaces_the_offer() {
        let mut offer = installing(5);
        let mut again = staged(1, 5);
        again.app = PathBuf::from("/elsewhere/0.1.5/Babysit.app");
        offer.hold(again.clone());
        assert!(!offer.install_failed("gone".into(), true));
        assert_eq!(offer.staged, again);
    }

    #[test]
    fn a_failed_install_asks_to_stage_again_only_when_the_staged_app_is_gone() {
        let mut offer = installing(5);
        assert!(offer.install_failed("the staged update is gone".into(), true));
        assert_eq!(
            offer.state,
            UpdateState::Failed("the staged update is gone".into())
        );
        assert_eq!(offer.staged, staged(1, 5));
        assert!(!offer.dismissed);
        // Any other failure: retrying the same staged app may work.
        let mut offer = installing(5);
        assert!(!offer.install_failed("permission denied".into(), false));
        assert_eq!(offer.state, UpdateState::Failed("permission denied".into()));
    }
}
