//! The window's part of the app update, whose offer and check the engine
//! keeps (`$.app.update`, `$.app.update_check`): the update thread's
//! reports go to the engine, the app menu's Restart to Update and Check
//! for Updates… items follow the engine's header, and the window installs
//! the staged update and restarts when the engine asks (see
//! [`crate::platform`]).

use std::path::PathBuf;

use anyhow::Context as _;
use babysit_app_core::engine::{AppVersion, Report};
use gpui_kit::*;

use super::WindowView;
use babysit_app_core::ui::script;

use super::keys::{self, AppMenuState};
use crate::platform::{Request, app_version};
use crate::update;

/// The updates of a release app bundle.
pub(super) struct Updates {
    /// The running bundle an update replaces.
    bundle: PathBuf,
    /// The update thread: told when the window becomes active.
    pub(super) checker: update::Checker,
    /// The verified updates reported, newest last: the engine offers
    /// one of them by its version.
    staged: Vec<update::Staged>,
}

impl WindowView {
    /// Updates of `bundle`, checked by `checker`: tells it whenever the
    /// window becomes active, and tells the engine that Check for
    /// Updates… can run.
    pub fn watch_updates(
        &mut self,
        bundle: PathBuf,
        checker: update::Checker,
        cx: &mut Context<Self>,
    ) {
        self.updates = Some(Updates {
            bundle,
            checker,
            staged: Vec::new(),
        });
        self.report(Report::UpdatesAvailable);
        self.update_changed(cx);
    }

    /// The update thread's report, for the engine.
    pub fn update_reported(&mut self, report: update::Report) {
        let report = match report {
            update::Report::Ready(staged) => {
                let version = app_version(staged.version);
                if let Some(u) = &mut self.updates {
                    u.staged.retain(|s| s.version != staged.version);
                    u.staged.push(staged);
                }
                Report::UpdateReady(version)
            }
            update::Report::UpToDate { version } => Report::UpToDate(version),
            update::Report::Failed(e) => {
                eprintln!("babysit-app: check for updates: {e}");
                Report::UpdateCheckFailed(e)
            }
            update::Report::Progress(update::Progress::Downloading {
                version,
                received,
                total,
            }) => Report::UpdateDownloading {
                version,
                received,
                total,
            },
            update::Report::Progress(update::Progress::Verifying { version }) => {
                Report::UpdateVerifying(version)
            }
        };
        self.report(report);
    }

    /// Tells the engine `report`.
    pub(super) fn report(&mut self, report: Report) {
        let Some(engine) = &self.engine else { return };
        let reply = engine.report(report);
        // Tests wait for the engine's answer (see `in_flight`).
        #[cfg(test)]
        if let Ok(r) = futures::executor::block_on(reply) {
            let rev = r["rev"].as_u64().unwrap_or(0);
            self.in_flight.1 = self.in_flight.1.max(rev);
        }
        #[cfg(not(test))]
        drop(reply);
    }

    /// Carries out what the engine asks of the app (see
    /// [`crate::platform::AppPlatform`]).
    pub fn serve_platform(
        &mut self,
        mut requests: futures::channel::mpsc::UnboundedReceiver<Request>,
        cx: &mut Context<Self>,
    ) {
        cx.spawn(async move |this, cx| {
            use futures::StreamExt as _;
            while let Some(request) = requests.next().await {
                let served = this.update(cx, |v, cx| match request {
                    Request::CopyText(text) => {
                        cx.write_to_clipboard(ClipboardItem::new_string(text))
                    }
                    Request::ApplyUpdate(version) => v.install_update(version, cx),
                });
                if served.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    /// Installs the staged update to `version` and restarts: replaces the
    /// bundle on a background thread, then opens the new one (with this
    /// one's `--ui`) and quits. On failure the old bundle stays, and the
    /// engine is told why.
    fn install_update(&mut self, version: AppVersion, cx: &mut Context<Self>) {
        let found = self.updates.as_ref().and_then(|u| {
            let staged = u
                .staged
                .iter()
                .rev()
                .find(|s| app_version(s.version) == version)?;
            Some((u.bundle.clone(), staged.clone()))
        });
        let Some((bundle, staged)) = found else {
            return self.install_failed(update::InstallError::Other(anyhow::anyhow!(
                "the staged update is gone"
            )));
        };
        let cwd = std::env::current_dir().unwrap_or_default();
        let args = update::relaunch_args(std::env::args_os().skip(1), &cwd);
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
                Err(e) => v.install_failed(e),
            });
        })
        .detach();
    }

    /// The install failed: the engine offers a build reported meanwhile
    /// instead, else shows the error. When the staged app is gone or
    /// broken, it has the update thread stage the update again.
    fn install_failed(&mut self, error: update::InstallError) {
        let restage = matches!(error, update::InstallError::Staged(_));
        let error = format!("{:#}", error.into_error());
        eprintln!("babysit-app: update: {error}");
        self.report(Report::InstallFailed { error, restage });
    }

    /// What the menus show now.
    pub(super) fn app_menu_state(&self) -> AppMenuState {
        let script = script::current();
        let data = self.data["app"].is_object().then_some(&self.data);
        let app = &self.header.app;
        AppMenuState {
            installing: app.update.as_ref().is_some_and(|u| u.is_installing()),
            can_check: self.can_check_for_updates(),
            titles: script
                .commands()
                .iter()
                .filter(|c| c.menu().is_some())
                .map(|c| (c.id.clone(), script.title(c, data)))
                .collect(),
            checked: script.checked(&self.data),
        }
    }

    /// Whether the app menu's Restart to Update item runs now.
    pub(super) fn can_apply_update(&self) -> bool {
        self.header
            .app
            .update
            .as_ref()
            .is_some_and(|u| !u.is_installing())
    }

    /// Whether Check for Updates… runs now: a release app bundle, no check
    /// running, no install running.
    pub(super) fn can_check_for_updates(&self) -> bool {
        let app = &self.header.app;
        self.updates.is_some()
            && !app.update_check.as_ref().is_some_and(|c| c.runs())
            && !app.update.as_ref().is_some_and(|u| u.is_installing())
    }

    /// The offer or check changed: `$.view` (the toasts), the app menu
    /// and the window.
    pub(super) fn update_changed(&mut self, cx: &mut Context<Self>) {
        self.compose();
        keys::set_app_menu_state(self.app_menu_state(), &self.layout, cx);
        cx.notify();
    }
}
