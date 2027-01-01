//! The engine's in-process API, used through [`super::EngineHandle`]:
//!
//! - a [`Request`] (the data model, an [`Action`], or the fields in use)
//!   gets one [`Response`];
//! - a subscription ([`super::EngineHandle::subscribe`]) gets [`Event`]s: a
//!   snapshot of the data model, then patches (see [`super::patch`]).
//!
//! Actions, events and patch ops have a JSON form (actions are tagged by
//! `name`, events by `event`, ops by `op`).
//!
//! Actions are resolved: every binding of a plugin (`$.input`,
//! `item`) was evaluated by the client that owns it.

use std::collections::BTreeSet;
use std::sync::Arc;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::View;
use crate::agent::Answer;
use crate::driver::NoticeLevel;
use crate::filter::FilterField;
use crate::sessions::{Direction, GroupBy, ListRules, SortBy};
use crate::transport::SessionRef;
use crate::ui::DataUses;

/// A request to the engine.
#[derive(Debug, Clone, PartialEq)]
pub struct Request {
    pub id: u64,
    /// Who asks: the actions of `$.app`'s subscribers record it (see
    /// [`Event`]), and an agent's action that changes what the human sees
    /// shows a notice saying so.
    pub actor: Actor,
    pub method: Method,
}

/// Who takes an action: the human at the window, or an agent (a client
/// of the control socket, by the name it gave, see [`crate::control`]).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Actor {
    Human,
    Agent(String),
}

impl Actor {
    /// As notices name it: an agent by its name.
    pub fn name(&self) -> &str {
        match self {
            Actor::Human => "human",
            Actor::Agent(name) => name,
        }
    }
}

/// What a request asks for.
#[derive(Debug, Clone, PartialEq)]
pub enum Method {
    /// The data model (`$` without the client's `input` and view keys),
    /// with the optional fields in `uses` (`None`: every field). The
    /// result is `{"rev": n, "value": $}`: the state now, which shows
    /// revision `n` (and possibly changes not published yet). With
    /// `min_rev`, the answer waits until revision `min_rev` is published.
    /// With a `session` other than the shown one, `$.session`,
    /// `$.current`, `$.actions`, `$.log` and `$.screen` speak of that
    /// session: the engine connects to it in the background if need be
    /// and answers once its connection is usable (see `engine::conns`;
    /// `min_rev` then does not apply), or fails when it cannot connect.
    State {
        uses: Option<DataUses>,
        min_rev: Option<u64>,
        session: Option<crate::transport::SessionRef>,
    },
    /// Run an action. The result is `{"rev": n}`: the revision whose patch
    /// (or snapshot) shows the action's effect.
    Action(Action),
    /// The optional fields of the data model the client wants
    /// (see [`DataUses`]): the client's subscriptions (those of its
    /// [`super::EngineHandle`] and its clones) leave the others out from
    /// then on; other clients keep theirs. Until a client says, every
    /// field is there. The result is `{"rev": n}`.
    Uses(DataUses),
    /// What the platform found out (see [`super::platform`]): not an
    /// action. The result is `{"rev": n}`.
    Report(super::Report),
}

/// A resolved action. A plugin's actions
/// ([`crate::ui::action::ActionSpec`]) resolve to these (or to window-only
/// ones).
///
/// Actions on a session (`send_prompt`, `abort`, `dequeue`, `send_rpc`,
/// `set_model`, `set_thinking`, `answer_dialog`, `cancel_outbox`) name it with `host` and `id`, shown or not: the engine
/// runs them against that session's connection, made in the background
/// when it is not shown, with the same guard and handler (see
/// [`Action::session_target`]). Nothing is shown, and what the human sees
/// does not change.
///
/// Actions of the display (`set_view`, `load_earlier`, `go_back`, `go_forward`) name
/// the shown session; the engine refuses them for any other (the
/// client's view of the open session can lag behind the engine's). That
/// refusal is the action's error only, without a notice: it belongs to a
/// session that is no longer shown (see
/// [`Action::shown_session_target`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "name", rename_all = "snake_case")]
pub enum Action {
    /// Open a session with the kind of its list row (read-only unless it is
    /// a deck session). Before the first list arrives, it opens once the
    /// list tells its kind.
    OpenSession {
        host: String,
        id: String,
    },
    /// Open the session a `babysit://open` link names (`host` and `id` as
    /// the link has them), as [`Action::OpenSession`] does. `from` is the
    /// host of the session whose view shows the link (`None` for a link
    /// from outside, e.g. the system URL handler): there, `local` means
    /// that host (see [`crate::link::resolve`]); this machine's own
    /// tailnet host is `local`. A session its host does not list is not
    /// opened: a notice says it was not found.
    OpenLink {
        host: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        from: Option<String>,
    },
    /// Open the session of the sidebar row before or after the open
    /// session's (in `$.sessions`: the rows the filter shows, without those
    /// of closed host sections). Nothing past either end; when no row is
    /// the open session's, the first row (`next`) or the last
    /// (`previous`).
    OpenAdjacentSession {
        direction: Direction,
    },
    /// Set a session's title (`babysit title`); `None` removes it.
    RenameSession {
        host: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Reopen the session opened last (saved in the state file), once the
    /// list shows it. Nothing happens when it is no longer listed or another
    /// session is opened first.
    RestoreSession,
    /// Start `agent` (default pi, `pi --mode rpc`) on `host`, in the
    /// home folder there, then open it. There is no choice of folder.
    NewSession {
        host: String,
        #[serde(default, skip_serializing_if = "crate::agent::AgentId::is_pi")]
        agent: crate::agent::AgentId,
    },
    /// Kill a session. Every session needs a second, confirming call with
    /// no other action than [`Action::LoadEarlier`] (which a list scrolled
    /// to its start runs), [`Action::NetworkChanged`] (which the system's
    /// network does) or [`Action::Flush`] (which the app going away does)
    /// in between, at least [`super::CONFIRM_DELAY`] after the first (an earlier one is the second
    /// click of a double-click and is ignored). The first call sets
    /// `$.deck.confirm_stop` (the built-in UI's confirmation sheet).
    /// `confirmed`: the caller has asked already (a CLI's `--yes`): the
    /// session is killed at once, as by a confirming call, without a
    /// first one and its delay.
    StopSession {
        host: String,
        id: String,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        confirmed: bool,
    },
    /// Drop a Stop waiting for its confirmation (`$.deck.confirm_stop`).
    CancelStop,
    /// Send a prompt to a session; steers while it streams
    /// (`streamingBehavior: "steer"`, which pi uses only then). The open
    /// (deck) session, when it runs, takes it into the outbox, connected or
    /// not: the reply comes once it is queued, and `$.session.outbox`
    /// follows it until pi accepts it. A prompt too long for the outbox
    /// (100 KiB of JSON) is written on the live path: the reply comes once
    /// it is written (or refused, while not connected or behind unsent
    /// outbox entries). A controlled Claude session takes prompts the same
    /// way, as user messages, without steering; it has no live path (a
    /// prompt too long is refused), and an entry leaves the outbox once
    /// written.
    ///
    /// A session that is not shown takes it the same way, through its
    /// connection, made in the background if need be (see
    /// [`Action::session_target`]); nothing is shown.
    SendPrompt {
        host: String,
        id: String,
        text: String,
    },
    /// Interrupt the open session's run as pi's TUI does (Esc): send
    /// `clear_queue`, then `abort` (also when `clear_queue` fails; `abort`
    /// alone would go on with the queued messages). The reply holds the
    /// texts taken from the queue, for the client to put back in its
    /// editor: `{"steering": [...], "follow_up": [...]}` (empty when
    /// `clear_queue` failed, which is a transcript notice). An error only
    /// when no texts were taken and `abort` was not written (whether
    /// `clear_queue` was or not).
    Abort {
        host: String,
        id: String,
    },
    /// Take the queued steering and follow-up messages back without
    /// interrupting (pi's `app.message.dequeue`, Alt+Up): send
    /// `clear_queue`; the reply holds their texts as for [`Action::Abort`].
    Dequeue {
        host: String,
        id: String,
    },
    /// Send a pi RPC command to the open (deck) session on the live path:
    /// only while connected (a prompt also only while the outbox has no
    /// unsent entries for the session). The reply comes once it is written
    /// (or failed).
    SendRpc {
        host: String,
        id: String,
        rpc: Value,
    },
    /// Switch the open session's model to option `value` of
    /// `$.current.model_settings.models`, on the live path as
    /// [`Action::SendRpc`] is: only while connected, and only to a model
    /// offered now. The reply comes once it is written; the status line
    /// follows the agent's answer.
    SetModel {
        host: String,
        id: String,
        value: String,
    },
    /// Switch the open session's thinking level to option `value` of
    /// `$.current.model_settings.thinking_levels`, as [`Action::SetModel`].
    SetThinking {
        host: String,
        id: String,
        value: String,
    },
    /// Answer the open (deck) session's pending extension dialog
    /// `request_id` with an `extension_ui_response`: `{"value": text}`
    /// (select, input, editor), `{"confirmed": bool}` (confirm) or
    /// `"cancelled"` (any). Refused for a dialog that is not pending, that
    /// an answer is being sent to already, or that does not take the
    /// answer. Sent through the outbox as [`Action::SendPrompt`] is (the
    /// reply comes once it is queued); once written, the dialog shows how
    /// it was answered.
    AnswerDialog {
        host: String,
        id: String,
        request_id: String,
        answer: Answer,
    },
    /// Cancel outbox entry `key` of session `host`/`id`, open or not
    /// (`$.session.outbox`, `$.outbox`):
    /// a queued or failed one at once, offline too; the reply holds the
    /// prompt's `text` for the client's composer (`null` for a dialog
    /// answer), and a warning notice says when it may have been sent
    /// already. One being sent is cancelled only if that send wrote
    /// nothing; otherwise it was sent and the reply is an error saying it
    /// could not be cancelled. Written to pi already: an error.
    CancelOutbox {
        host: String,
        id: String,
        key: String,
    },
    /// Set filter `field` to `value`.
    SetFilter {
        field: FilterField,
        value: String,
    },
    /// Toggle filter `field` (or `value` in it).
    ToggleFilter {
        field: FilterField,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<String>,
    },
    ResetFilter,
    /// Open or close the sidebar section of `host`.
    ToggleHost {
        host: String,
    },
    /// Divide the sidebar into a section per host (`host`, the default)
    /// or per type of session (`kind`: agents, subagents, processes), or
    /// list it without sections, each session under its parent (`parent`).
    /// Saved in the state file (`group_by`); not part of the filter, so
    /// [`Action::ResetFilter`] keeps it.
    SetGroupBy {
        value: GroupBy,
    },
    /// Order the rows of each sidebar section newest first (`recent`, the
    /// default) or by label (`label`). Saved in the state file
    /// (`sort_by`); not part of the filter, so [`Action::ResetFilter`]
    /// keeps it.
    SetSortBy {
        value: SortBy,
    },
    /// Open or close the sidebar section of the type `group` (when
    /// grouped by type). Saved in the state file (`collapsed_groups`),
    /// apart from the hosts' sections.
    ToggleGroup {
        group: String,
    },
    /// What the window's plugins say of the sessions of the list, instead
    /// of the filter and the order (null: nothing). Not saved. Sent by the
    /// window.
    SetListRules {
        rules: Option<ListRules>,
    },
    /// Keep a collapsible of session `host`/`id`'s page (a layout one
    /// with `remember`, by its node id `key`) open or closed: saved in the
    /// state file, shown in `$.session.collapsibles` while it is open.
    SetCollapsible {
        host: String,
        id: String,
        key: String,
        open: bool,
    },
    /// Follow `host` besides the transport's own hosts, and ask it for
    /// more (`babysit hosts`); saved in the state file. Trimmed; where the
    /// transport has no `local` (iOS), only tailnet hosts, and a bare
    /// `<name>` means `ts://<name>`. A host followed already is left as
    /// it is. The host is kept only once it answers (its session list is
    /// read first, under `$.deck.busy`); else the action fails with an
    /// error notice and nothing is saved.
    AddHost {
        host: String,
    },
    /// Set `host`'s label on the host (`babysit host-label`, babysit
    /// 0.40.0): the human-readable name every app and `babysit hosts` show
    /// instead of the host's own name. `None` or an empty label removes
    /// it. The reply comes once babysit answered.
    RenameHost {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Add a user section named `label` (trimmed; an empty one is an
    /// error) below the others at the top of the sidebar, and move
    /// session `host`/`id` into it when given. Saved in the state file
    /// (`sections`). Closes the Section sheet.
    CreateSection {
        label: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Rename user section `section` to `label` (trimmed; an empty one is
    /// an error). Saved. Closes the Section sheet.
    RenameSection {
        section: String,
        label: String,
    },
    /// Remove user section `section`: its sessions go back to their own
    /// sections. Saved.
    DeleteSection {
        section: String,
    },
    /// Move user section `section` to the place of section `to` (the
    /// sections between shift one toward where it came from: onto the
    /// one above or below, it moves one up or down). Saved.
    MoveSection {
        section: String,
        to: String,
    },
    /// Open or close user section `section`. Saved.
    ToggleSection {
        section: String,
    },
    /// Move session `host`/`id` into user section `section` (out of the
    /// one it was in: a session is in one at most), or, with none, out of
    /// every section. A session in a section is listed there at the top of
    /// the sidebar instead of its own section, whatever the filter shows,
    /// as long as babysit lists it. Saved in the state file (`sections`).
    MoveToSection {
        host: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<String>,
    },
    /// Hide `host` while its list is not followed (Hide While Offline):
    /// its section, its rows, its entries in `$.filter.host_items` and
    /// `$.host_items` are left out until its list is followed again.
    /// Saved in the state file (`hidden_hosts`) until [`Action::ShowHost`].
    /// `local` cannot be hidden (an error).
    HideHost {
        host: String,
    },
    /// Show `host` again whether its list is followed or not (see
    /// [`Action::HideHost`]). Saved; a host not hidden is left as it is.
    ShowHost {
        host: String,
    },
    /// Show (`shown: true`) or leave out the rows of what the agent's
    /// interface does not display in every transcript (`$.current.items`;
    /// see [`crate::transcript::Item::quiet`]). Saved in the state file
    /// (`show_quiet_records`); left out by default.
    ShowQuietRecords {
        shown: bool,
    },
    /// [`Action::ShowQuietRecords`] with the opposite of the current
    /// choice.
    ToggleQuietRecords,
    /// Connect again at once: restart every host's list watcher (its
    /// events stream and backoff) and the open session's connection.
    Reconnect,
    /// The system says the network path changed (the iOS app's path
    /// monitor): end every pause before trying again after a failure (see
    /// [`crate::wake`]). Unlike [`Action::Reconnect`], no connection is
    /// dropped: one through the tailnet can outlive the change. Sent by the
    /// window's platform code, not a plugin action.
    NetworkChanged,
    /// Write what the engine keeps between runs (its store: the session
    /// list, the outbox, the dialogs' state) now rather than within a
    /// second: the iOS app sends it when it goes to the background, where
    /// it can be ended without notice, and the Mac app when it quits. The
    /// reply comes once it is written (an error when writing failed).
    /// Sent by the window's platform code, not a plugin action.
    Flush,
    /// Remove notice `id` from `$.deck.notices` (its toast was closed, or
    /// its time to show ran out). One that is gone already is no error.
    /// Sent by the window (`dismiss_toast`, its timer).
    DismissNotice {
        id: u64,
    },
    /// Switch the open session's view: `transcript`, `log` or `screen`.
    SetView {
        host: String,
        id: String,
        view: View,
    },
    /// Load the output before what a transcript shows.
    LoadEarlier {
        host: String,
        id: String,
    },
    /// Go back from the open session (`$.actions.go_back`): on the Mac to
    /// the session shown before, as in a browser; on a touch screen to its
    /// parent session (the listed session it was started from). Refused
    /// without one.
    GoBack {
        host: String,
        id: String,
    },
    /// Go forward again after `go_back` (`$.actions.go_forward`; the Mac
    /// only). Refused without a session to go to.
    GoForward {
        host: String,
        id: String,
    },
    /// Open the new-session sheet (`$.app.sheets.new_session`), where the
    /// host is chosen, `host` first. `given`: the UI named `host`
    /// (not the open session's): where the platform says so (the Mac), a
    /// session starts there at once, as [`Action::NewSession`], without
    /// the sheet.
    BeginNewSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        given: bool,
    },
    /// Close the new-session sheet.
    CancelNewSession,
    /// Open the Rename sheet of session `host`/`id`, whose title is `title`
    /// (the UI does: `$.app.requests`, as for the next one, `CancelRename`,
    /// `ShowSettings` and `HideSettings`).
    BeginRename {
        host: String,
        id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
    },
    /// Open the Rename sheet of `host`, which the user named `label`.
    BeginRenameHost {
        host: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    /// Open the Section sheet for a new user section
    /// (`$.app.sheets.section`), which then takes session `host`/`id`
    /// when given.
    BeginNewSection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        id: Option<String>,
    },
    /// Open the Section sheet to rename user section `section`.
    BeginRenameSection {
        section: String,
    },
    /// Close the Rename sheet (a session's, a host's or a section's).
    CancelRename,
    /// Open the Settings sheet.
    ShowSettings,
    /// Close the Settings sheet.
    HideSettings,
    /// One text size step up, in the platform's unit (points on the Mac,
    /// the text scale on iOS). Saved in the state file.
    MakeTextBigger,
    /// One text size step down.
    MakeTextSmaller,
    /// The normal text size.
    MakeTextNormalSize,
    /// Set the text scale (percent, one of `TEXT_SCALES`). Saved.
    SetTextScale {
        scale: u16,
    },
    /// Use `family` for the text of `role` (`None` or empty: the
    /// system's). Saved.
    SetFont {
        role: crate::ui::action::FontRole,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        family: Option<String>,
    },
    /// Check for an update at once (Check for Updates…): its progress and
    /// result show in `$.app.update_check`.
    CheckForUpdates,
    /// Install the offered update (`$.app.update`) and restart into it.
    ApplyUpdate,
    /// Hide the update toast: the result of Check for Updates… when it
    /// shows one, else the offered version's.
    DismissUpdate,
    /// Put `text` on the clipboard of the app's machine.
    CopyText {
        text: String,
    },
}

impl Action {
    /// The action writes to, starts, stops or renames a session: an engine
    /// that only observes (`ui render --live`) refuses it (see
    /// [`super::ActionKind::writes_session`]).
    pub fn writes_session(&self) -> bool {
        self.kind().writes_session()
    }

    /// The session an action of the display names (the view, loading
    /// earlier output, Back): it works on the shown session only, and the
    /// engine refuses it for any other.
    pub fn shown_session_target(&self) -> Option<(&str, &str)> {
        match self {
            Action::SetView { host, id, .. }
            | Action::LoadEarlier { host, id }
            | Action::GoBack { host, id }
            | Action::GoForward { host, id } => Some((host, id)),
            _ => None,
        }
    }

    /// The session an action on a session names, shown or not: the engine
    /// runs it against that session's connection, connecting it in the
    /// background when it is not shown (see `engine::conns`), with the
    /// same guard and handler.
    pub fn session_target(&self) -> Option<(&str, &str)> {
        match self {
            Action::Abort { host, id }
            | Action::Dequeue { host, id }
            | Action::SendRpc { host, id, .. }
            | Action::SetModel { host, id, .. }
            | Action::SetThinking { host, id, .. }
            | Action::AnswerDialog { host, id, .. }
            | Action::SendPrompt { host, id, .. }
            | Action::CancelOutbox { host, id, .. } => Some((host, id)),
            _ => None,
        }
    }
}

/// The engine's answer to a request.
#[derive(Debug, Clone, PartialEq)]
pub struct Response {
    pub id: u64,
    pub result: Result<Value, String>,
}

/// An event of a subscription. Each carries the [`SessionHeader`] of its
/// revision, and who took the actions in it (`actors`: those of the
/// actions the engine took since the revision before, each once; empty
/// when only the sessions and the hosts changed it).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum Event {
    /// The whole data model at revision `rev`. Always the first event.
    Snapshot {
        rev: u64,
        data: Value,
        header: SessionHeader,
        #[serde(default)]
        actors: Vec<Actor>,
    },
    /// The changes that make revision `rev` from the one before. A
    /// subscriber (but a window that fell behind, which gets a new
    /// [`Self::Snapshot`] instead) gets every revision, also one that changes nothing it
    /// has (one only fields it leaves out changed, see [`Method::Uses`]):
    /// `ops` is empty then.
    Patch {
        rev: u64,
        ops: Vec<Op>,
        header: SessionHeader,
        #[serde(default)]
        actors: Vec<Actor>,
    },
}

/// What a client needs to know about the open session to act on it,
/// typed: the client never reads these from `$` by fixed paths, which
/// belong to its UI. Each but [`Self::listed`] is also in `$`
/// (named on each field), where a plugin shows it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionHeader {
    /// The open session (`$.session.host` and `$.session.id` while
    /// `$.session.open`).
    pub session: Option<SessionRef>,
    /// The listed session it was started from (its `parent`, resolved as
    /// the sidebar nests it), when there is one.
    #[serde(default)]
    pub parent: Option<SessionRef>,
    /// Its status (`$.session.status`): whether it has loaded what it
    /// shows ([`Status::settled`]).
    pub status: Status,
    /// Every known host has reported its sessions or an error
    /// (`$.deck.list_loaded`).
    pub list_loaded: bool,
    /// Its title (`$.session.title`).
    pub title: Option<String>,
    /// The session shows a process's Log view (`$.session.view_log`): the
    /// list of [`Self::items`] is `$.log.lines`, else `$.current.items`.
    pub log_view: bool,
    /// How far the items of [`Self::items`] moved down since the session
    /// opened, by loading earlier output (`$.current.prepended`, or
    /// `$.log.prepended` in a Log view): a client keeps its scroll position
    /// with it.
    pub prepended: i64,
    /// Earlier output can be loaded now ([`Action::LoadEarlier`]): the
    /// list of [`Self::items`] starts with its earlier row, which is not
    /// loading (and, in a Log view, the log can keep more).
    pub can_load_earlier: bool,
    /// The engine's notices, newest first (`$.deck.notices`).
    #[serde(default)]
    pub notices: Vec<EngineNotice>,
    /// Every session the hosts list, whether the filter shows it or not
    /// (`$.sessions` has only those it shows): a client drops sessions
    /// that no longer exist, e.g. from its history of sessions shown.
    pub listed: Arc<BTreeSet<SessionRef>>,
    /// What `$.app` shows that the client acts on.
    #[serde(default)]
    pub app: AppHeader,
}

/// What a client needs of `$.app`, typed (see [`SessionHeader`]).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AppHeader {
    /// The open sheet of those the engine keeps, by its key in
    /// `$.app.sheets`.
    pub sheet: Option<String>,
    /// The settings (`$.app.settings`), which the client's style follows.
    pub settings: crate::ui::data::AppSettings,
    /// The offered update (`$.app.update`).
    pub update: Option<crate::ui::data::UpdateData>,
    /// Check for Updates… (`$.app.update_check`).
    pub update_check: Option<crate::ui::data::UpdateCheckData>,
}

/// A notice of the engine: the outcome of a user's action
/// (`$.deck.notices`), until [`Action::DismissNotice`] removes it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineNotice {
    pub id: u64,
    pub level: NoticeLevel,
    pub text: String,
    /// What it tells, where the UI finds the words; `None`: only `text`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub about: Option<Box<crate::ui::data::Notice>>,
}

impl SessionHeader {
    /// The list whose items [`Self::prepended`] counts and whose earlier
    /// row [`Self::can_load_earlier`] is about: the transcript's, or a
    /// process's Log view's.
    pub fn items(&self) -> &'static str {
        if self.log_view {
            "$.log.lines"
        } else {
            "$.current.items"
        }
    }
}

/// The open session's status (`$.session.status`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// No session is open.
    #[default]
    None,
    Connecting,
    /// A read-only backlog is being read.
    Loading,
    Live,
    Reconnecting,
    Exited,
    Error,
}

impl Status {
    /// The session shows what there is to load: it is live, has ended or
    /// failed (not opening, reading its backlog or reconnecting).
    pub fn settled(self) -> bool {
        match self {
            Status::Live | Status::Exited | Status::Error => true,
            Status::None | Status::Connecting | Status::Loading | Status::Reconnecting => false,
        }
    }

    /// As `$.session.status` names it.
    pub fn as_str(self) -> &'static str {
        match self {
            Status::None => "none",
            Status::Connecting => "connecting",
            Status::Loading => "loading",
            Status::Live => "live",
            Status::Reconnecting => "reconnecting",
            Status::Exited => "exited",
            Status::Error => "error",
        }
    }
}

/// One change of a patch. Paths are JSON pointers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Replace (or add) the value at `path`.
    Set { path: String, value: Value },
    /// Remove the value at `path`.
    Remove { path: String },
    /// Replace `delete` items of the list at `path` from `start` with
    /// `insert`.
    Splice {
        path: String,
        start: usize,
        delete: usize,
        insert: Vec<Value>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn action(v: Value) -> Action {
        serde_json::from_value(v).unwrap()
    }

    #[test]
    fn decodes_every_action() {
        let cases = [
            (
                json!({"name": "open_session", "host": "ts://a", "id": "s1"}),
                Action::OpenSession {
                    host: "ts://a".into(),
                    id: "s1".into(),
                },
            ),
            (
                json!({"name": "open_link", "host": "local", "id": "s1", "from": "ts://a"}),
                Action::OpenLink {
                    host: "local".into(),
                    id: "s1".into(),
                    from: Some("ts://a".into()),
                },
            ),
            (
                json!({"name": "open_link", "host": "ts://a", "id": "s1"}),
                Action::OpenLink {
                    host: "ts://a".into(),
                    id: "s1".into(),
                    from: None,
                },
            ),
            (
                json!({"name": "new_session", "host": "local"}),
                Action::NewSession {
                    host: "local".into(),
                    agent: crate::agent::AgentId::Pi,
                },
            ),
            (
                json!({"name": "new_session", "host": "local", "agent": "claude"}),
                Action::NewSession {
                    host: "local".into(),
                    agent: crate::agent::AgentId::Claude,
                },
            ),
            (
                json!({"name": "stop_session", "host": "local", "id": "x"}),
                Action::StopSession {
                    host: "local".into(),
                    id: "x".into(),
                    confirmed: false,
                },
            ),
            (
                json!({"name": "stop_session", "host": "local", "id": "x", "confirmed": true}),
                Action::StopSession {
                    host: "local".into(),
                    id: "x".into(),
                    confirmed: true,
                },
            ),
            (
                json!({"name": "send_prompt", "host": "local", "id": "x", "text": "hi"}),
                Action::SendPrompt {
                    host: "local".into(),
                    id: "x".into(),
                    text: "hi".into(),
                },
            ),
            (
                json!({"name": "abort", "host": "local", "id": "x"}),
                Action::Abort {
                    host: "local".into(),
                    id: "x".into(),
                },
            ),
            (
                json!({"name": "dequeue", "host": "local", "id": "x"}),
                Action::Dequeue {
                    host: "local".into(),
                    id: "x".into(),
                },
            ),
            (
                json!({"name": "send_rpc", "host": "local", "id": "x", "rpc": {"type": "get_state"}}),
                Action::SendRpc {
                    host: "local".into(),
                    id: "x".into(),
                    rpc: json!({"type": "get_state"}),
                },
            ),
            (
                json!({"name": "answer_dialog", "host": "local", "id": "x", "request_id": "r1",
                    "answer": {"value": "Allow"}}),
                Action::AnswerDialog {
                    host: "local".into(),
                    id: "x".into(),
                    request_id: "r1".into(),
                    answer: Answer::Value("Allow".into()),
                },
            ),
            (
                json!({"name": "answer_dialog", "host": "local", "id": "x", "request_id": "r2",
                    "answer": {"confirmed": false}}),
                Action::AnswerDialog {
                    host: "local".into(),
                    id: "x".into(),
                    request_id: "r2".into(),
                    answer: Answer::Confirmed(false),
                },
            ),
            (
                json!({"name": "answer_dialog", "host": "local", "id": "x", "request_id": "r3",
                    "answer": "cancelled"}),
                Action::AnswerDialog {
                    host: "local".into(),
                    id: "x".into(),
                    request_id: "r3".into(),
                    answer: Answer::Cancelled,
                },
            ),
            (
                json!({"name": "cancel_outbox", "host": "local", "id": "x", "key": "k"}),
                Action::CancelOutbox {
                    host: "local".into(),
                    id: "x".into(),
                    key: "k".into(),
                },
            ),
            (
                json!({"name": "set_filter", "field": "query", "value": "a "}),
                Action::SetFilter {
                    field: FilterField::Query,
                    value: "a ".into(),
                },
            ),
            (
                json!({"name": "toggle_filter", "field": "running_only"}),
                Action::ToggleFilter {
                    field: FilterField::RunningOnly,
                    value: None,
                },
            ),
            (json!({"name": "reset_filter"}), Action::ResetFilter),
            (json!({"name": "cancel_stop"}), Action::CancelStop),
            (
                json!({"name": "dismiss_notice", "id": 4}),
                Action::DismissNotice { id: 4 },
            ),
            (
                json!({"name": "toggle_host", "host": "ts://h"}),
                Action::ToggleHost {
                    host: "ts://h".into(),
                },
            ),
            (
                json!({"name": "set_group_by", "value": "kind"}),
                Action::SetGroupBy {
                    value: GroupBy::Kind,
                },
            ),
            (
                json!({"name": "set_group_by", "value": "parent"}),
                Action::SetGroupBy {
                    value: GroupBy::Parent,
                },
            ),
            (
                json!({"name": "toggle_group", "group": "subagents"}),
                Action::ToggleGroup {
                    group: "subagents".into(),
                },
            ),
            (
                json!({"name": "set_list_rules", "rules": null}),
                Action::SetListRules { rules: None },
            ),
            (
                json!({"name": "rename_host", "host": "ts://h", "label": "Work"}),
                Action::RenameHost {
                    host: "ts://h".into(),
                    label: Some("Work".into()),
                },
            ),
            (
                json!({"name": "rename_host", "host": "ts://h"}),
                Action::RenameHost {
                    host: "ts://h".into(),
                    label: None,
                },
            ),
            (
                json!({"name": "hide_host", "host": "ts://h"}),
                Action::HideHost {
                    host: "ts://h".into(),
                },
            ),
            (
                json!({"name": "show_host", "host": "ts://h"}),
                Action::ShowHost {
                    host: "ts://h".into(),
                },
            ),
            (
                json!({"name": "set_view", "host": "local", "id": "x", "view": "screen"}),
                Action::SetView {
                    host: "local".into(),
                    id: "x".into(),
                    view: View::Screen,
                },
            ),
            (
                json!({"name": "load_earlier", "host": "local", "id": "x"}),
                Action::LoadEarlier {
                    host: "local".into(),
                    id: "x".into(),
                },
            ),
        ];
        let mut kinds = std::collections::BTreeSet::new();
        for (json, expected) in cases {
            assert_eq!(action(json.clone()), expected, "{json}");
            // And back to the same JSON.
            assert_eq!(serde_json::to_value(&expected).unwrap(), json);
            // Its kind has its name.
            assert_eq!(expected.kind().name(), json["name"], "{json}");
            kinds.insert(expected.kind());
        }
        // The kinds of the actions without arguments, and of those the
        // cases above leave out.
        for json in [
            json!({"name": "open_adjacent_session", "direction": "next"}),
            json!({"name": "rename_session", "host": "local", "id": "x"}),
            json!({"name": "restore_session"}),
            json!({"name": "set_model", "host": "local", "id": "x", "value": "m"}),
            json!({"name": "set_thinking", "host": "local", "id": "x", "value": "t"}),
            json!({"name": "set_sort_by", "value": "label"}),
            json!({"name": "set_collapsible", "host": "local", "id": "x", "key": "k", "open": true}),
            json!({"name": "add_host", "host": "ts://h"}),
            json!({"name": "show_quiet_records", "shown": true}),
            json!({"name": "toggle_quiet_records"}),
            json!({"name": "reconnect"}),
            json!({"name": "network_changed"}),
            json!({"name": "flush"}),
            json!({"name": "go_back", "host": "local", "id": "x"}),
            json!({"name": "go_forward", "host": "local", "id": "x"}),
            json!({"name": "begin_new_session", "host": "ts://h", "given": true}),
            json!({"name": "begin_new_session"}),
            json!({"name": "cancel_new_session"}),
            json!({"name": "begin_rename", "host": "local", "id": "x", "title": "T"}),
            json!({"name": "begin_rename_host", "host": "ts://h"}),
            json!({"name": "cancel_rename"}),
            json!({"name": "show_settings"}),
            json!({"name": "hide_settings"}),
            json!({"name": "make_text_bigger"}),
            json!({"name": "make_text_smaller"}),
            json!({"name": "make_text_normal_size"}),
            json!({"name": "set_text_scale", "scale": 110}),
            json!({"name": "set_font", "role": "ui", "family": "Lato"}),
            json!({"name": "check_for_updates"}),
            json!({"name": "apply_update"}),
            json!({"name": "dismiss_update"}),
            json!({"name": "create_section", "label": "Work"}),
            json!({"name": "rename_section", "section": "s1", "label": "Work"}),
            json!({"name": "delete_section", "section": "s1"}),
            json!({"name": "move_section", "section": "s1", "to": "s2"}),
            json!({"name": "toggle_section", "section": "s1"}),
            json!({"name": "move_to_section", "host": "local", "id": "x", "section": "s1"}),
            json!({"name": "begin_new_section"}),
            json!({"name": "begin_rename_section", "section": "s1"}),
            json!({"name": "copy_text", "text": "x"}),
        ] {
            let a = action(json.clone());
            assert_eq!(a.kind().name(), json["name"], "{json}");
            kinds.insert(a.kind());
        }
        // Every kind, so every name was checked.
        assert_eq!(
            kinds.into_iter().collect::<Vec<_>>(),
            super::super::ActionKind::ALL.to_vec()
        );
        // Required arguments.
        for bad in [
            json!({"name": "open_session", "host": "local"}),
            json!({"name": "send_prompt"}),
            json!({"name": "set_view"}),
            // The open session's actions name it.
            json!({"name": "abort"}),
            json!({"name": "dequeue"}),
            json!({"name": "send_prompt", "text": "hi"}),
            json!({"name": "load_earlier"}),
            json!({"name": "fly"}),
            // Arguments are typed.
            json!({"name": "set_filter", "field": "color", "value": "x"}),
            json!({"name": "set_view", "host": "local", "id": "x", "view": "movie"}),
            json!({"name": "set_group_by", "value": "color"}),
        ] {
            assert!(
                serde_json::from_value::<Action>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn writing_actions_are_those_that_write_start_stop_or_rename() {
        let writing = [
            "new_session",
            "stop_session",
            "rename_session",
            "send_prompt",
            "abort",
            "dequeue",
            "send_rpc",
            "answer_dialog",
            "rename_host",
        ];
        let s = json!({"host": "local", "id": "s1"});
        let with = |name: &str, extra: Value| {
            let mut v = s.clone();
            v["name"] = json!(name);
            for (k, x) in extra.as_object().unwrap() {
                v[k] = x.clone();
            }
            action(v)
        };
        let cases = [
            with("open_session", json!({})),
            with("open_link", json!({})),
            action(json!({"name": "open_adjacent_session", "direction": "next"})),
            with("rename_session", json!({"title": "t"})),
            action(json!({"name": "restore_session"})),
            action(json!({"name": "new_session", "host": "local"})),
            with("stop_session", json!({})),
            action(json!({"name": "cancel_stop"})),
            action(json!({"name": "dismiss_notice", "id": 1})),
            with("send_prompt", json!({"text": "hi"})),
            with("abort", json!({})),
            with("dequeue", json!({})),
            with("send_rpc", json!({"rpc": {"type": "get_state"}})),
            with(
                "answer_dialog",
                json!({"request_id": "q", "answer": "cancelled"}),
            ),
            action(json!({"name": "set_filter", "field": "query", "value": "x"})),
            action(json!({"name": "toggle_filter", "field": "running_only"})),
            action(json!({"name": "reset_filter"})),
            action(json!({"name": "toggle_host", "host": "local"})),
            action(json!({"name": "set_group_by", "value": "host"})),
            action(json!({"name": "toggle_group", "group": "agents"})),
            action(json!({"name": "set_list_rules", "rules": {"sessions": [], "groups": []}})),
            action(json!({"name": "rename_host", "host": "local", "label": "Studio"})),
            action(json!({"name": "hide_host", "host": "ts://h"})),
            action(json!({"name": "show_host", "host": "ts://h"})),
            action(json!({"name": "create_section", "label": "Work", "host": "local", "id": "x"})),
            with("move_to_section", json!({"section": "s1"})),
            action(json!({"name": "move_section", "section": "s1", "to": "s2"})),
            with("set_view", json!({"view": "log"})),
            with("load_earlier", json!({})),
        ];
        for a in cases {
            let name = serde_json::to_value(&a).unwrap()["name"].clone();
            let name = name.as_str().unwrap();
            assert_eq!(a.writes_session(), writing.contains(&name), "{name}");
        }
    }

    #[test]
    fn events_round_trip() {
        let patch = Event::Patch {
            rev: 2,
            ops: vec![
                Op::Set {
                    path: "/session".into(),
                    value: json!({"open": true}),
                },
                Op::Splice {
                    path: "/sessions".into(),
                    start: 1,
                    delete: 0,
                    insert: vec![json!({"key": "a"})],
                },
            ],
            header: SessionHeader {
                session: Some(SessionRef::new("local", "s1")),
                parent: Some(SessionRef::new("ts://h", "lead")),
                status: Status::Live,
                list_loaded: true,
                title: Some("Fix".into()),
                log_view: false,
                prepended: 3,
                can_load_earlier: true,
                notices: vec![EngineNotice {
                    id: 7,
                    level: NoticeLevel::Error,
                    text: "failed".into(),
                    about: None,
                }],
                listed: Arc::new(
                    [
                        SessionRef::new("local", "s1"),
                        SessionRef::new("ts://a", "s2"),
                    ]
                    .into(),
                ),
                app: Default::default(),
            },
            actors: vec![Actor::Human, Actor::Agent("pi 0151".into())],
        };
        let json = serde_json::to_value(&patch).unwrap();
        assert_eq!(
            json,
            json!({"event": "patch", "rev": 2, "ops": [
                {"op": "set", "path": "/session", "value": {"open": true}},
                {"op": "splice", "path": "/sessions", "start": 1, "delete": 0, "insert": [{"key": "a"}]},
            ], "header": {"session": {"host": "local", "id": "s1"},
                "parent": {"host": "ts://h", "id": "lead"}, "status": "live",
                "list_loaded": true, "title": "Fix", "log_view": false,
                "prepended": 3, "can_load_earlier": true,
                "notices": [{"id": 7, "level": "error", "text": "failed"}],
                "listed": [{"host": "local", "id": "s1"}, {"host": "ts://a", "id": "s2"}],
                "app": {"sheet": null, "update": null, "update_check": null,
                    "settings": {"text_size": 13, "text_scale": 100,
                        "ui_font": null, "mono_font": null}}},
                "actors": ["human", {"agent": "pi 0151"}]})
        );
        assert_eq!(serde_json::from_value::<Event>(json).unwrap(), patch);
        let snap = Event::Snapshot {
            rev: 0,
            data: json!({}),
            header: SessionHeader::default(),
            actors: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(&snap).unwrap(),
            json!({"event": "snapshot", "rev": 0, "data": {}, "header": {"session": null, "parent": null,
                "status": "none", "list_loaded": false,
                "title": null, "log_view": false, "prepended": 0, "can_load_earlier": false, "notices": [],
                "listed": [], "app": {"sheet": null, "update": null, "update_check": null,
                    "settings": {"text_size": 13, "text_scale": 100,
                        "ui_font": null, "mono_font": null}}}, "actors": []})
        );
    }
}
