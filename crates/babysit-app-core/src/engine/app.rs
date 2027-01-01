//! The app's state besides sessions (`$.app`): the sheets it keeps (one
//! open at a time), the actions the UI carries out, Back, the settings and
//! the app update. Every client sees and changes them through the engine;
//! what needs the app itself (the clipboard, installing an update) goes
//! through the [`super::Platform`].

use std::collections::VecDeque;

use super::Engine;
use super::history::Step;
use super::platform::{AppVersion, Report};
use crate::transport::SessionRef;
use crate::ui::action::FontRole;
use crate::ui::data::{
    AppData, DEFAULT_TEXT_SCALE, DEFAULT_TEXT_SIZE, NewSessionData, SectionSheetData, SettingsData,
    SheetsData, TextUnit, UiAction, UiRequest, UpdateCheckData, UpdateCheckStage, UpdateData,
    UpdateStage, is_text_scale, next_text_scale, next_text_size, text_size_data,
};

/// The open sheet, of those the engine keeps (the UI keeps the others: see
/// [`Engine::ask_ui`]).
#[derive(Debug, Clone, PartialEq)]
pub(super) enum Sheet {
    /// The new-session sheet, with the host chosen when it opened.
    NewSession { host: Option<String> },
    /// The Section sheet: a new user section (`section` none), which
    /// takes `session` when given, or the rename of one.
    Section {
        section: Option<String>,
        session: Option<SessionRef>,
    },
}

impl Sheet {
    /// Its key in `$.app.sheets`.
    pub(super) fn key(&self) -> &'static str {
        match self {
            Sheet::NewSession { .. } => "new_session",
            Sheet::Section { .. } => "section",
        }
    }
}

/// How many of the latest [`UiRequest`]s are kept: more than one batch of
/// changes brings.
const UI_REQUESTS: usize = 16;

/// A verified update the app offers.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct UpdateOffer {
    version: AppVersion,
    state: OfferState,
    /// The user closed its toast (`dismiss_update`). Kept while the same
    /// version is offered again; a newer one, a restart or Check for
    /// Updates… shows the toast again.
    dismissed: bool,
    /// The newest version reported while this one installs: offered when
    /// the install fails. When it succeeds, the app restarts into this
    /// one, whose update thread offers the newer version again.
    pending: Option<AppVersion>,
}

#[derive(Debug, Clone, PartialEq)]
enum OfferState {
    Ready,
    Installing,
    /// The install failed (the old app runs on); retrying is allowed.
    Failed(String),
}

impl UpdateOffer {
    /// A verified version reported while this offer installs: kept for
    /// [`Self::install_failed`] when it is at least as new as the one
    /// installing (the same version after it was staged again).
    fn hold(&mut self, version: AppVersion) {
        let newest = self.pending.unwrap_or(self.version);
        if version >= newest {
            self.pending = Some(version);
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
                self.version = next;
                self.state = OfferState::Ready;
                false
            }
            None => {
                self.state = OfferState::Failed(error);
                restage
            }
        }
    }
}

/// A check the user asked for (Check for Updates…) and its result.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum UpdateCheck {
    Checking,
    Downloading {
        version: String,
        received: u64,
        total: u64,
    },
    Verifying(String),
    UpToDate(String),
    Failed(String),
}

impl UpdateCheck {
    /// The check still runs (no result yet).
    fn runs(&self) -> bool {
        matches!(
            self,
            UpdateCheck::Checking | UpdateCheck::Downloading { .. } | UpdateCheck::Verifying(_)
        )
    }
}

/// What the engine keeps of the app (`$.app`, but the settings, which the
/// session list persists with its state).
#[derive(Debug, Default)]
pub(super) struct AppState {
    pub(super) sheet: Option<Sheet>,
    /// The latest actions the UI carries out ([`Engine::ask_ui`]).
    requests: VecDeque<UiRequest>,
    /// The font families there are to choose from, as the platform last
    /// reported them.
    pub(super) fonts: Vec<String>,
    pub(super) update: Option<UpdateOffer>,
    pub(super) update_check: Option<UpdateCheck>,
    /// The platform checks for updates ([`Report::UpdatesAvailable`]).
    pub(super) updates_available: bool,
}

impl Engine {
    /// `$.app`.
    pub(super) fn app_data(&self) -> AppData {
        let mut sheets = SheetsData::default();
        match &self.app.sheet {
            None => {}
            Some(Sheet::NewSession { host }) => {
                sheets.new_session = Some(NewSessionData::new(host.as_deref(), &self.host_items()))
            }
            Some(Sheet::Section { section, session }) => {
                let name = section.as_deref().and_then(|id| {
                    self.list
                        .user_sections
                        .iter()
                        .find(|u| u.id == id)
                        .map(|u| u.name.as_str())
                });
                sheets.section = Some(SectionSheetData::new(
                    section.as_deref(),
                    name,
                    session.as_ref(),
                ))
            }
        }
        AppData {
            sheets,
            requests: self.app.requests.iter().cloned().collect(),
            settings: self.list.settings.clone(),
            settings_info: self.settings_data(),
            update: self.update_data(),
            update_check: self.update_check_data(),
        }
    }

    /// `$.app.settings_info`.
    fn settings_data(&self) -> SettingsData {
        let s = &self.list.settings;
        // A family that is not installed is the system's.
        let fonts = &self.app.fonts;
        let installed = |f: &'_ Option<String>| -> Option<String> {
            f.clone().filter(|f| fonts.iter().any(|k| k == f))
        };
        let (ui, mono) = (installed(&s.ui_font), installed(&s.mono_font));
        SettingsData::new(
            text_size_data(self.platform.text_unit(), s),
            s.text_scale,
            &self.app.fonts,
            ui.as_deref(),
            mono.as_deref(),
        )
    }

    /// `$.app.update`.
    pub(super) fn update_data(&self) -> Option<UpdateData> {
        self.app.update.as_ref().map(|u| {
            let stage = match &u.state {
                OfferState::Ready => UpdateStage::Ready,
                OfferState::Installing => UpdateStage::Installing,
                OfferState::Failed(e) => UpdateStage::Failed(e.clone()),
            };
            // The check's toast shows instead while it has a result.
            let toast = !u.dismissed && self.app.update_check.is_none();
            UpdateData::new(u.version.to_string(), stage, toast)
        })
    }

    /// `$.app.update_check`.
    pub(super) fn update_check_data(&self) -> Option<UpdateCheckData> {
        self.app.update_check.as_ref().map(|c| {
            UpdateCheckData::new(match c.clone() {
                UpdateCheck::Checking => UpdateCheckStage::Checking,
                UpdateCheck::Downloading {
                    version,
                    received,
                    total,
                } => UpdateCheckStage::Downloading {
                    version,
                    received,
                    total,
                },
                UpdateCheck::Verifying(v) => UpdateCheckStage::Verifying(v),
                UpdateCheck::UpToDate(v) => UpdateCheckStage::UpToDate(v),
                UpdateCheck::Failed(e) => UpdateCheckStage::Failed(e),
            })
        })
    }

    /// Where Back or Forward goes: through the sessions shown where the
    /// platform navigates so (the Mac), else Back to the open session's
    /// listed parent session and Forward nowhere.
    pub(super) fn go_target(&self, step: Step) -> Option<SessionRef> {
        let shown = self.shown.as_ref()?;
        if self.platform.navigates_by_history() {
            return self
                .history
                .target(step, |s| self.list.is_listed(s))
                .cloned();
        }
        match step {
            Step::Back => self.list.parent_of(shown),
            Step::Forward => None,
        }
    }

    /// Shows the session of [`Self::go_target`], if any.
    pub(super) fn go(&mut self, step: Step) {
        if !self.platform.navigates_by_history() {
            if let Some(session) = self.go_target(step) {
                self.open_session(session);
            }
            return;
        }
        let before = self.history.clone();
        let list = &self.list;
        let Some(session) = self.history.go(step, |s| list.is_listed(s)) else {
            return;
        };
        // A listed session shows at once; if it could not, the history
        // stays at the one shown.
        self.open_session(session.clone());
        if !self.is_shown(&session) {
            self.history = before;
        }
    }

    // -- Sheets --------------------------------------------------------------

    /// Opens `sheet` instead of any other.
    pub(super) fn open_sheet(&mut self, sheet: Sheet) {
        self.app.sheet = Some(sheet);
        self.mark();
    }

    /// Has the UI carry out `action`, whoever ran it (`$.app.requests`;
    /// `ui.on("action")` in Luau). Only the latest are kept: the UI follows
    /// them as they come.
    pub(super) fn ask_ui(&mut self, action: UiAction) {
        // One sheet shows at a time: the UI's replaces the engine's.
        if action.opens_sheet() {
            self.app.sheet = None;
        }
        let requests = &mut self.app.requests;
        let n = requests.back().map_or(1, |r| r.n + 1);
        requests.push_back(UiRequest { n, action });
        if requests.len() > UI_REQUESTS {
            requests.pop_front();
        }
        self.mark();
    }

    /// Closes the sheet open when it is one of `keys` (of [`Sheet::key`]).
    pub(super) fn close_sheet(&mut self, keys: &[&str]) {
        if self
            .app
            .sheet
            .as_ref()
            .is_some_and(|s| keys.contains(&s.key()))
        {
            self.app.sheet = None;
            self.mark();
        }
    }

    // -- Settings ------------------------------------------------------------

    /// One text size step (`make_text_bigger`, `make_text_smaller`,
    /// `make_text_normal_size`, `bigger`: `None` for the normal size), in
    /// the platform's unit.
    pub(super) fn step_text_size(&mut self, bigger: Option<bool>) {
        let s = &mut self.list.settings;
        match self.platform.text_unit() {
            TextUnit::Points => {
                s.text_size = match bigger {
                    Some(b) => next_text_size(s.text_size, b).unwrap_or(s.text_size),
                    None => DEFAULT_TEXT_SIZE,
                }
            }
            TextUnit::Percent => {
                s.text_scale = match bigger {
                    Some(b) => next_text_scale(s.text_scale, b).unwrap_or(s.text_scale),
                    None => DEFAULT_TEXT_SCALE,
                }
            }
        }
        self.settings_changed();
    }

    /// `set_text_scale`.
    pub(super) fn set_text_scale(&mut self, scale: u16) -> Result<(), String> {
        if !is_text_scale(scale) {
            return Err(format!(
                "set_text_scale: `{scale}` is not a text scale ({})",
                crate::ui::data::TEXT_SCALES
                    .map(|s| s.to_string())
                    .join(", ")
            ));
        }
        self.list.settings.text_scale = scale;
        self.settings_changed();
        Ok(())
    }

    /// `set_font`: `family` (`None` or empty: the system's) for `role`.
    pub(super) fn set_font(&mut self, role: FontRole, family: Option<String>) {
        let family = family.filter(|f| !f.trim().is_empty());
        let s = &mut self.list.settings;
        match role {
            FontRole::Ui => s.ui_font = family,
            FontRole::Mono => s.mono_font = family,
        }
        self.settings_changed();
    }

    fn settings_changed(&mut self) {
        self.save_state();
        self.mark();
    }

    // -- Update --------------------------------------------------------------

    /// A verified update to `version`: offered with its toast unless the
    /// user dismissed it for this version. While one installs, a newer one
    /// waits until that install fails.
    fn offer_update(&mut self, version: AppVersion) {
        if let Some(offer) = &mut self.app.update
            && offer.state == OfferState::Installing
        {
            return offer.hold(version);
        }
        let dismissed = self
            .app
            .update
            .as_ref()
            .is_some_and(|u| u.dismissed && u.version == version);
        // A check the user asked for found it: its toast says so.
        let asked = self.app.update_check.take().is_some();
        self.app.update = Some(UpdateOffer {
            version,
            state: OfferState::Ready,
            dismissed: dismissed && !asked,
            pending: None,
        });
    }

    /// `check_for_updates`: asks the platform to check at once.
    pub(super) fn check_for_updates(&mut self) {
        self.app.update_check = if self.platform.check_for_updates() {
            Some(UpdateCheck::Checking)
        } else {
            Some(UpdateCheck::Failed("the update thread stopped".into()))
        };
        self.mark();
    }

    /// `apply_update`: installs the offered update and restarts (the
    /// platform does). Its toast shows again.
    pub(super) fn apply_update(&mut self) {
        let Some(offer) = &mut self.app.update else {
            return;
        };
        offer.state = OfferState::Installing;
        offer.dismissed = false;
        let version = offer.version;
        self.app.update_check = None;
        self.platform.apply_update(version);
        self.mark();
    }

    /// `dismiss_update`: hides the result of Check for Updates… when it
    /// shows one, else the offered version's toast.
    pub(super) fn dismiss_update(&mut self) {
        if self.app.update_check.take().is_none()
            && let Some(offer) = &mut self.app.update
        {
            offer.dismissed = true;
        }
        self.mark();
    }

    // -- Reports -------------------------------------------------------------

    /// What the platform reported.
    pub(super) fn report(&mut self, report: Report) {
        match report {
            Report::Fonts(fonts) => self.app.fonts = fonts,
            Report::UpdatesAvailable => self.app.updates_available = true,
            Report::UpdateReady(version) => self.offer_update(version),
            Report::UpToDate(version) => match &mut self.app.update {
                // The offered build is still the newest: show it again.
                Some(offer) => {
                    offer.dismissed = false;
                    self.app.update_check = None;
                }
                None => self.app.update_check = Some(UpdateCheck::UpToDate(version)),
            },
            Report::UpdateCheckFailed(e) => self.app.update_check = Some(UpdateCheck::Failed(e)),
            // Only while the check's toast is open: one closed stays
            // closed until the result.
            Report::UpdateDownloading {
                version,
                received,
                total,
            } => {
                if self
                    .app
                    .update_check
                    .as_ref()
                    .is_some_and(UpdateCheck::runs)
                {
                    self.app.update_check = Some(UpdateCheck::Downloading {
                        version,
                        received,
                        total,
                    });
                }
            }
            Report::UpdateVerifying(version) => {
                if self
                    .app
                    .update_check
                    .as_ref()
                    .is_some_and(UpdateCheck::runs)
                {
                    self.app.update_check = Some(UpdateCheck::Verifying(version));
                }
            }
            Report::InstallFailed { error, restage } => {
                if let Some(offer) = &mut self.app.update
                    && offer.install_failed(error, restage)
                {
                    self.platform.restage_update();
                }
            }
        }
        self.mark();
    }

    /// The update guards: why `check_for_updates`, `apply_update` and
    /// `dismiss_update` cannot run.
    pub(super) fn check_refusal(&self) -> Option<String> {
        if !self.app.updates_available {
            return Some("this app does not check for updates".into());
        }
        if self
            .app
            .update_check
            .as_ref()
            .is_some_and(UpdateCheck::runs)
        {
            return Some("a check for updates runs already".into());
        }
        self.installing()
            .then(|| "an update is being installed".into())
    }

    pub(super) fn apply_refusal(&self) -> Option<String> {
        match &self.app.update {
            None => Some("apply_update: no update is ready".into()),
            Some(u) if u.state == OfferState::Installing => {
                Some("an update is being installed".into())
            }
            Some(_) => None,
        }
    }

    pub(super) fn dismiss_update_refusal(&self) -> Option<String> {
        (self.app.update_check.is_none() && self.app.update.is_none())
            .then(|| "dismiss_update: no update is offered".into())
    }

    fn installing(&self) -> bool {
        self.app
            .update
            .as_ref()
            .is_some_and(|u| u.state == OfferState::Installing)
    }
}

#[cfg(test)]
mod tests {
    use super::{AppVersion, OfferState, UpdateOffer};

    fn v(minor: u64, patch: u64) -> AppVersion {
        AppVersion {
            major: 0,
            minor,
            patch,
        }
    }

    /// An offer of `0.1.<patch>` whose install runs, its toast closed
    /// before.
    fn installing(patch: u64) -> UpdateOffer {
        UpdateOffer {
            version: v(1, patch),
            state: OfferState::Installing,
            dismissed: true,
            pending: None,
        }
    }

    #[test]
    fn a_newer_build_reported_during_an_install_is_offered_when_it_fails() {
        let mut offer = installing(5);
        offer.hold(v(1, 7));
        // An older report does not replace the newest.
        offer.hold(v(1, 6));
        offer.hold(v(1, 4));
        // Versions are compared by their numbers: 0.2.0 is newer than 0.1.7.
        offer.hold(v(2, 0));
        offer.hold(v(1, 166));
        // The newer version is staged afresh: no need to stage it again.
        assert!(!offer.install_failed("copying the update failed".into(), true));
        assert_eq!(offer.version, v(2, 0));
        assert_eq!(offer.state, OfferState::Ready);
        assert!(!offer.dismissed);
        assert!(offer.pending.is_none());
    }

    #[test]
    fn the_same_build_staged_again_during_an_install_replaces_the_offer() {
        let mut offer = installing(5);
        offer.hold(v(1, 5));
        assert!(!offer.install_failed("gone".into(), true));
        assert_eq!(offer.version, v(1, 5));
        assert_eq!(offer.state, OfferState::Ready);
    }

    #[test]
    fn a_failed_install_asks_to_stage_again_only_when_the_staged_app_is_gone() {
        let mut offer = installing(5);
        assert!(offer.install_failed("the staged update is gone".into(), true));
        assert_eq!(
            offer.state,
            OfferState::Failed("the staged update is gone".into())
        );
        assert_eq!(offer.version, v(1, 5));
        assert!(!offer.dismissed);
        let mut offer = installing(5);
        assert!(!offer.install_failed("permission denied".into(), false));
        assert_eq!(offer.state, OfferState::Failed("permission denied".into()));
    }
}
