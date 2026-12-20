//! Whether an action can run now: one guard per kind of [`Action`], from
//! the engine's state alone (never the action's arguments). The same
//! guard makes both `$.actions` (what a client may offer) and the refusal
//! of an action that cannot run ([`super::Engine::action`]), so the two
//! never differ: an action whose `$.actions.<name>.enabled` is false is
//! refused with its `reason`, and one that is enabled is never refused by
//! its guard (its arguments may still be wrong: a model not offered, an
//! outbox key that is not there, another session than the open one).
//!
//! A guard checks what an action needs of the state: a transport, no
//! started action in progress (`$.deck.busy`), the open session's
//! agent taking it, a connection that takes it now (and a session whose
//! row does not say it ended, for the live commands), a choice the agent
//! offers (a model, more than one thinking level), a dialog that waits,
//! outbox entries, and an engine that does more than observe
//! ([`super::Options::observe_only`]). Whether an action names the open
//! session is not a guard (it depends on its `host` and `id`): see
//! [`Action::open_session_target`].
//!
//! The outbox's actions (`send_prompt`, `cancel_outbox`, `retry_outbox`)
//! are the exception to "whatever its arguments": their guards, and so
//! `$.actions.send_prompt`, `$.actions.cancel_outbox` and
//! `$.actions.retry_outbox`, speak of the open session only (what the
//! composer and the outbox list offer). Named another session
//! ([`Action::any_session_target`]), they are checked against that
//! session's list row instead ([`Engine::session_refusal`]), which
//! `$.actions` does not show: such an action may run while `$.actions`
//! says no (no session is open, say), and be refused while it says yes.

use std::borrow::Cow;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::ser::SerializeMap as _;
use serde::{Serialize, Serializer};

use super::open::Body;
use super::{Action, Engine};
use crate::agent::{AgentCommand, Answer, Capabilities};
use crate::driver::{NoticeLevel, exit_text};
use crate::transport::SessionRef;

/// How refusals name a session: `<id> on <host>`.
fn session_name(session: &SessionRef) -> String {
    format!("{} on {}", session.id, session.host)
}

/// Declares [`ActionKind`] with one variant per [`Action`] (an exhaustive
/// [`Action::kind`]) and their names, which a test checks against the
/// actions' JSON form.
macro_rules! action_kinds {
    ($($variant:ident = $name:literal),* $(,)?) => {
        /// The kind of an [`Action`], without its arguments: what a guard
        /// is for, and the keys of `$.actions`.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
        pub enum ActionKind {
            $($variant),*
        }

        impl ActionKind {
            /// Every kind, in the order of [`Action`].
            pub const ALL: &[ActionKind] = &[$(ActionKind::$variant),*];

            /// The action's name (its JSON form's `name`).
            pub fn name(self) -> &'static str {
                match self {
                    $(ActionKind::$variant => $name),*
                }
            }
        }

        impl Action {
            /// The kind of this action.
            pub fn kind(&self) -> ActionKind {
                match self {
                    $(Action::$variant { .. } => ActionKind::$variant),*
                }
            }
        }
    };
}

action_kinds! {
    OpenSession = "open_session",
    OpenLink = "open_link",
    OpenAdjacentSession = "open_adjacent_session",
    RenameSession = "rename_session",
    RestoreSession = "restore_session",
    NewSession = "new_session",
    StopSession = "stop_session",
    CancelStop = "cancel_stop",
    SendPrompt = "send_prompt",
    Abort = "abort",
    Dequeue = "dequeue",
    SendRpc = "send_rpc",
    SetModel = "set_model",
    SetThinking = "set_thinking",
    AnswerDialog = "answer_dialog",
    CancelOutbox = "cancel_outbox",
    RetryOutbox = "retry_outbox",
    SetFilter = "set_filter",
    ToggleFilter = "toggle_filter",
    ResetFilter = "reset_filter",
    ToggleHost = "toggle_host",
    SetGroupBy = "set_group_by",
    SetSortBy = "set_sort_by",
    ToggleGroup = "toggle_group",
    SetCollapsible = "set_collapsible",
    AddHost = "add_host",
    RenameHost = "rename_host",
    HideHost = "hide_host",
    ShowHost = "show_host",
    ShowQuietRecords = "show_quiet_records",
    ToggleQuietRecords = "toggle_quiet_records",
    Reconnect = "reconnect",
    NetworkChanged = "network_changed",
    Flush = "flush",
    DismissNotice = "dismiss_notice",
    SetView = "set_view",
    LoadEarlier = "load_earlier",
    GoBack = "go_back",
    BeginNewSession = "begin_new_session",
    CancelNewSession = "cancel_new_session",
    BeginRename = "begin_rename",
    BeginRenameHost = "begin_rename_host",
    CancelRename = "cancel_rename",
    ShowSettings = "show_settings",
    HideSettings = "hide_settings",
    MakeTextBigger = "make_text_bigger",
    MakeTextSmaller = "make_text_smaller",
    MakeTextNormalSize = "make_text_normal_size",
    SetTextScale = "set_text_scale",
    SetFont = "set_font",
    CheckForUpdates = "check_for_updates",
    ApplyUpdate = "apply_update",
    DismissUpdate = "dismiss_update",
    CopyText = "copy_text",
}

impl ActionKind {
    /// The action writes to, starts, stops or renames a session: an
    /// engine that only observes (`ui render --live`) refuses it. Every
    /// kind is classified here, without a catch-all, so a new one must be.
    pub fn writes_session(self) -> bool {
        use ActionKind as K;
        match self {
            K::NewSession
            | K::StopSession
            | K::RenameSession
            | K::SendPrompt
            | K::Abort
            | K::Dequeue
            | K::SendRpc
            | K::SetModel
            | K::SetThinking
            | K::AnswerDialog
            | K::RetryOutbox
            // Writes the host's label (`babysit host-label`).
            | K::RenameHost => true,
            // Reading sessions, and the app's own state (the filter,
            // collapsed hosts are in `state.json`).
            K::OpenSession
            | K::OpenLink
            | K::OpenAdjacentSession
            | K::RestoreSession
            | K::CancelStop
            // Takes an entry out of the outbox; writes nothing.
            | K::CancelOutbox
            | K::SetFilter
            | K::ToggleFilter
            | K::ResetFilter
            | K::ToggleHost
            | K::SetGroupBy
            | K::SetSortBy
            | K::ToggleGroup
            | K::SetCollapsible
            | K::HideHost
            | K::ShowHost
            | K::ShowQuietRecords
            | K::ToggleQuietRecords
            | K::AddHost
            | K::Reconnect
            | K::NetworkChanged
            // The app's own store, not a session.
            | K::Flush
            | K::DismissNotice
            | K::SetView
            | K::LoadEarlier
            // The app's own state: sheets, settings, the app update, the
            // clipboard. (`begin_new_session` that starts a session at
            // once runs as `new_session`, with its guard.)
            | K::GoBack
            | K::BeginNewSession
            | K::CancelNewSession
            | K::BeginRename
            | K::BeginRenameHost
            | K::CancelRename
            | K::ShowSettings
            | K::HideSettings
            | K::MakeTextBigger
            | K::MakeTextSmaller
            | K::MakeTextNormalSize
            | K::SetTextScale
            | K::SetFont
            | K::CheckForUpdates
            | K::ApplyUpdate
            | K::DismissUpdate
            | K::CopyText => false,
        }
    }
}

/// Whether an action can run now (`$.actions.<name>`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct Availability {
    /// The action can run now (its arguments may still be refused).
    pub enabled: bool,
    /// Why it cannot (the error it is refused with), null while it can.
    pub reason: Option<String>,
}

/// What else a live command needs of the engine's state: why not, if
/// it does not hold.
type Needs = dyn Fn(&Engine) -> Option<String>;

/// How a guard checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gate {
    /// What runs: [`Engine::action`], and `$.actions` of every engine but
    /// a preview.
    Run,
    /// `$.actions` of a preview engine ([`super::Options::preview`]): as
    /// the app's engine would check, which has a transport and the open
    /// session's driver and does more than observe. Only those are left
    /// out: the state (a session open, connected, busy, the outbox, what
    /// its agent takes) is checked as when it runs. (An engine that only
    /// observes opens sessions read-only, which a preview does not undo:
    /// that is the session's state.)
    Preview,
}

/// Why an action is refused by its guard, and how the refusal shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Refusal {
    /// The action's error (and the notice's text).
    pub(super) text: String,
    /// The notice it leaves in `$.deck.notices`, if any.
    pub(super) notice: Option<NoticeLevel>,
}

impl Refusal {
    /// Refused without a notice.
    fn quiet(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            notice: None,
        }
    }

    /// Refused with a warning notice (a command the session does not take
    /// now).
    fn warning(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            notice: Some(NoticeLevel::Warning),
        }
    }

    /// Refused with an error notice (an action the app cannot carry out).
    fn error(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            notice: Some(NoticeLevel::Error),
        }
    }
}

/// `$.actions`: the [`Availability`] of every action, by name, in the
/// order of [`ActionKind::ALL`].
#[derive(Debug)]
pub struct ActionsData(Vec<(ActionKind, Availability)>);

impl Serialize for ActionsData {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let mut map = s.serialize_map(Some(self.0.len()))?;
        for (kind, availability) in &self.0 {
            map.serialize_entry(kind.name(), availability)?;
        }
        map.end()
    }
}

impl JsonSchema for ActionsData {
    fn schema_name() -> Cow<'static, str> {
        "ActionsData".into()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let availability = generator.subschema_for::<Availability>();
        let properties: serde_json::Map<String, serde_json::Value> = ActionKind::ALL
            .iter()
            .map(|k| {
                let schema = serde_json::to_value(&availability).expect("a schema");
                (k.name().to_owned(), schema)
            })
            .collect();
        let required: Vec<&str> = ActionKind::ALL.iter().map(|k| k.name()).collect();
        json_schema!({
            "description": "Whether each action can run now, by name (every action of the engine).",
            "type": "object",
            "properties": properties,
            "required": required,
            "additionalProperties": false,
        })
    }
}

impl Engine {
    /// Refuses an action its guard refused: its notice, and its error.
    pub(super) fn refuse(&mut self, reply: super::Reply, refusal: Refusal) {
        if let Some(level) = refusal.notice {
            self.notify(level, refusal.text.clone());
        }
        self.done(reply, Err(refusal.text));
    }

    /// `$.actions`.
    pub(super) fn actions_data(&self) -> ActionsData {
        ActionsData(
            ActionKind::ALL
                .iter()
                .map(|&k| (k, self.availability(k)))
                .collect(),
        )
    }

    /// Whether an action of kind `kind` can run now (`$.actions.<name>`):
    /// refused neither by [`Self::observe_refusal`] nor by
    /// [`Self::refusal`], which [`Engine::action`] checks in that order.
    /// A preview engine ([`super::Options::preview`]) says what the app's
    /// engine would: it leaves out what only its own lack of a transport,
    /// a driver or the right to write refuses (see [`Gate::Preview`]);
    /// [`Engine::action`] still refuses that.
    pub(super) fn availability(&self, kind: ActionKind) -> Availability {
        let refusal = if self.preview {
            self.refusal_as(kind, Gate::Preview)
        } else {
            self.observe_refusal(kind)
                .or_else(|| self.refusal_as(kind, Gate::Run))
        };
        match refusal {
            Some(r) => Availability {
                enabled: false,
                reason: Some(r.text),
            },
            None => Availability {
                enabled: true,
                reason: None,
            },
        }
    }

    /// An engine that only observes refuses every action that writes to,
    /// starts, stops or renames a session ([`ActionKind::writes_session`]).
    pub(super) fn observe_refusal(&self, kind: ActionKind) -> Option<Refusal> {
        (self.observe_only && kind.writes_session())
            .then(|| Refusal::error("this engine only observes sessions: refused"))
    }

    /// The guard of `kind`: why an action of that kind cannot run now
    /// (besides [`Self::observe_refusal`]), whatever its arguments.
    pub(super) fn refusal(&self, kind: ActionKind) -> Option<Refusal> {
        self.refusal_as(kind, Gate::Run)
    }

    /// [`Self::refusal`], as `gate` checks it.
    fn refusal_as(&self, kind: ActionKind, gate: Gate) -> Option<Refusal> {
        use ActionKind as K;
        match kind {
            K::RenameSession => {
                self.needs_transport("cannot rename sessions here (no transport)", gate)
            }
            K::RenameHost => self.needs_transport("cannot rename hosts here (no transport)", gate),
            K::NewSession => self
                .needs_transport("cannot start sessions here (no transport)", gate)
                .or_else(|| self.busy_refusal()),
            K::StopSession => self
                .needs_transport("cannot stop sessions here (no transport)", gate)
                .or_else(|| self.busy_refusal()),
            K::AddHost => self
                .needs_transport("cannot add hosts here (no transport)", gate)
                .or_else(|| self.busy_refusal()),
            K::SendPrompt => self.no_session().or_else(|| {
                // Through the outbox, connected or not; else on the live
                // path, which a prompt must not overtake the outbox on.
                if self.outbox_takes(gate) {
                    return None;
                }
                self.overtakes_outbox_now("prompt")
                    .or_else(|| self.live_refusal_as("prompt", gate))
                    .map(Refusal::warning)
            }),
            K::Abort => {
                self.live_command(|c| c.abort, "interrupts", AgentCommand::Abort, None, gate)
            }
            K::Dequeue => self.live_command(
                |c| c.dequeue,
                "interrupts",
                AgentCommand::ClearQueue,
                None,
                gate,
            ),
            K::SendRpc => self.no_session().or_else(|| {
                self.unsupported(|c| c.raw_commands, "raw commands")
                    // Its name depends on the command (an argument).
                    .or_else(|| self.ended_refusal("command"))
                    .or_else(|| self.live_refusal_as("command", gate))
                    .map(Refusal::warning)
            }),
            // Only while the agent offers a choice: a model to switch to,
            // more than one thinking level (which value is offered is an
            // argument, refused by `set_model` and `set_thinking`).
            K::SetModel => self.live_command(
                |c| c.set_model,
                "model changes",
                AgentCommand::SetModel { value: "" },
                Some(&|e: &Engine| {
                    let open = e.open.as_ref()?;
                    (!open.transcript.model_settings().model_choice())
                        .then(|| "no model is offered to switch to".to_owned())
                }),
                gate,
            ),
            K::SetThinking => self.live_command(
                |c| c.set_thinking,
                "thinking level changes",
                AgentCommand::SetThinking { value: "" },
                Some(&|e: &Engine| {
                    let open = e.open.as_ref()?;
                    (!open.transcript.model_settings().thinking_choice())
                        .then(|| "no other thinking level is offered".to_owned())
                }),
                gate,
            ),
            K::AnswerDialog => self.no_session().or_else(|| {
                let open = self.open.as_ref()?;
                self.unsupported(|c| c.dialogs, "dialog answers")
                    .or_else(|| {
                        (!open.transcript.has_pending_request())
                            .then(|| "no dialog waits for an answer: answer not sent".to_owned())
                    })
                    .or_else(|| {
                        // Through the outbox, connected or not; else on
                        // the live path.
                        if self.outbox_takes(gate) {
                            return None;
                        }
                        let answer = AgentCommand::Answer {
                            request_id: "",
                            answer: &Answer::Cancelled,
                        };
                        self.live_refusal_as(&self.command_name(answer), gate)
                    })
                    .map(Refusal::warning)
            }),
            K::CancelOutbox => self.no_session().or_else(|| {
                let session = self.current_ref()?;
                (!self.outbox.has_entries(&session, false))
                    .then(|| Refusal::quiet("cancel_outbox: the outbox is empty"))
            }),
            K::RetryOutbox => self.no_session().or_else(|| {
                let session = self.current_ref()?;
                if !self.outbox.has_entries(&session, true) {
                    return Some(Refusal::quiet("retry_outbox: no message failed"));
                }
                (!self.outbox_takes(gate))
                    .then(|| Refusal::quiet("retry_outbox: the session takes no messages"))
            }),
            K::SetView | K::LoadEarlier => self.no_session(),
            K::GoBack => self.no_session().or_else(|| {
                self.go_back_target()
                    .is_none()
                    .then(|| Refusal::quiet("go_back: the open session has no listed parent"))
            }),
            K::CheckForUpdates => self.check_refusal().map(Refusal::quiet),
            K::ApplyUpdate => self.apply_refusal().map(Refusal::error),
            K::DismissUpdate => self.dismiss_update_refusal().map(Refusal::error),
            K::OpenSession
            | K::OpenLink
            | K::OpenAdjacentSession
            | K::RestoreSession
            | K::CancelStop
            | K::SetFilter
            | K::ToggleFilter
            | K::ResetFilter
            | K::ToggleHost
            | K::SetGroupBy
            | K::SetSortBy
            | K::ToggleGroup
            | K::SetCollapsible
            | K::HideHost
            | K::ShowHost
            | K::ShowQuietRecords
            | K::ToggleQuietRecords
            | K::Reconnect
            | K::NetworkChanged
            | K::Flush
            | K::DismissNotice
            | K::BeginNewSession
            | K::CancelNewSession
            | K::BeginRename
            | K::BeginRenameHost
            | K::CancelRename
            | K::ShowSettings
            | K::HideSettings
            | K::MakeTextBigger
            | K::MakeTextSmaller
            | K::MakeTextNormalSize
            | K::SetTextScale
            | K::SetFont
            | K::CopyText => None,
        }
    }

    /// The check of an outbox action of kind `kind` for `session`, which
    /// is not open (see [`Action::any_session_target`]): what its guard is
    /// for the open session, from `session`'s list row and its outbox
    /// entries. Not a guard: it depends on the action's `host` and `id`,
    /// so `$.actions` (the open session's) does not show it. `send_prompt`
    /// needs a session that takes entries ([`Self::row_refusal`]; a
    /// warning notice, as a prompt the open session does not take);
    /// `cancel_outbox` an entry of `session`; `retry_outbox` a failed one,
    /// and a session that takes entries (both refused without a notice).
    pub(super) fn session_refusal(
        &self,
        kind: ActionKind,
        session: &SessionRef,
    ) -> Option<Refusal> {
        use ActionKind as K;
        let s = session_name(session);
        match kind {
            K::SendPrompt => self
                .row_refusal(session)
                .map(|why| Refusal::warning(format!("{why}: prompt not sent"))),
            K::CancelOutbox => (!self.outbox.has_entries(session, false))
                .then(|| Refusal::quiet(format!("cancel_outbox: the outbox has nothing for {s}"))),
            K::RetryOutbox => {
                if !self.outbox.has_entries(session, true) {
                    return Some(Refusal::quiet(format!(
                        "retry_outbox: no message to {s} failed"
                    )));
                }
                self.row_refusal(session)
                    .map(|why| Refusal::quiet(format!("retry_outbox: {why}")))
            }
            _ => None,
        }
    }

    /// Why `session`, which is not open, takes no outbox entries now, by
    /// its list row (the one `$.sessions` is made from): the engine has no
    /// transport or only observes, the session is not listed, its row's
    /// agent is not one the app controls (read-only: a process, an agent
    /// run behind a wrapper), its row says it ended, its host is no longer
    /// followed, or its babysit has no keyed send (`babysit send --key`;
    /// the attachment it falls back on is the open session's only).
    pub(super) fn row_refusal(&self, session: &SessionRef) -> Option<String> {
        let s = session_name(session);
        if self.observe_only {
            return Some("this engine only observes sessions".to_owned());
        }
        if self.transport.is_none() {
            return Some("no transport".to_owned());
        }
        if self.list.host_untracked(&session.host) {
            return Some(format!(
                "{} is no longer among the hosts",
                crate::sessions::host_name(&session.host)
            ));
        }
        let Some(row) = self.list.row(session) else {
            return Some(format!("{s} is not in the session list"));
        };
        let class = crate::agent::detect(row);
        if !class.controlled() {
            return Some(format!(
                "{s} is read-only ({}): the app does not write to it",
                class.label()
            ));
        }
        if !class.capabilities().prompt {
            return Some(format!("{} sessions take no prompts", class.label()));
        }
        if let Some(status) = row.ended_status() {
            return Some(format!("{s} ended ({})", exit_text(&status)));
        }
        if self.outbox.is_unkeyed(session) {
            return Some(format!(
                "{s}: its babysit has no keyed send (`babysit send --key`): open it first"
            ));
        }
        None
    }

    /// Refused without a transport (`ui render`): an error notice saying
    /// `text`. Not in a preview.
    fn needs_transport(&self, text: &str, gate: Gate) -> Option<Refusal> {
        (self.transport.is_none() && gate == Gate::Run).then(|| Refusal::error(text))
    }

    /// The open session takes outbox entries ([`Self::outbox_open`]); in
    /// a preview, as it would with a transport and its driver.
    fn outbox_takes(&self, gate: Gate) -> bool {
        match gate {
            Gate::Run => self.outbox_open().is_some(),
            Gate::Preview => self.outbox_open_as(true).is_some(),
        }
    }

    /// Why a command named `ty` is not sent to the open session while its
    /// list row says it ended (its connection may still be up for a
    /// moment).
    fn ended_refusal(&self, ty: &str) -> Option<String> {
        let open = self.open.as_ref()?;
        self.list
            .row(&open.session)
            .is_some_and(|r| r.ended_status().is_some())
            .then(|| format!("the session ended: {ty} not sent"))
    }

    /// Refused while a started action is in progress (`$.deck.busy`).
    fn busy_refusal(&self) -> Option<Refusal> {
        self.busy
            .as_ref()
            .map(|busy| Refusal::error(format!("busy: {busy}")))
    }

    /// An action on the open session, with none open. (An action names
    /// the session it is for, so [`Engine::action`] refuses it before its
    /// guard; `$.actions` says why it cannot run.)
    fn no_session(&self) -> Option<Refusal> {
        self.open
            .is_none()
            .then(|| Refusal::quiet("no session is open"))
    }

    /// The guard of a command on the live path: the open session's agent
    /// takes it (`takes`, said as `what`), its row does not say it ended,
    /// its connection takes commands now ([`Self::live_refusal`], naming
    /// `cmd` as its agent does), and what else the command needs
    /// (`needs`) holds.
    fn live_command(
        &self,
        takes: impl Fn(Capabilities) -> bool,
        what: &str,
        cmd: AgentCommand<'_>,
        needs: Option<&Needs>,
        gate: Gate,
    ) -> Option<Refusal> {
        self.no_session().or_else(|| {
            let name = self.command_name(cmd);
            self.unsupported(takes, what)
                .or_else(|| self.ended_refusal(&name))
                .or_else(|| self.live_refusal_as(&name, gate))
                .or_else(|| needs.and_then(|n| n(self)))
                .map(Refusal::warning)
        })
    }

    /// The name of command `cmd` in the open session's agent's format, as
    /// messages name it (`abort`, `clear_queue`, ...); `command` when its
    /// agent cannot encode it.
    fn command_name(&self, cmd: AgentCommand<'_>) -> String {
        self.encode(cmd, None)
            .map(|(agent, e)| agent.command_name(&e.value))
            .unwrap_or_else(|_| "command".to_owned())
    }

    /// Why the open session, controlled, does not take `what` (its
    /// agent's [`Capabilities`] lack it). A session that is not
    /// controlled is refused as read-only by [`Self::live_refusal`]
    /// instead.
    pub(super) fn unsupported(
        &self,
        takes: impl Fn(Capabilities) -> bool,
        what: &str,
    ) -> Option<String> {
        let open = self.open.as_ref().filter(|o| o.conn.class.controlled())?;
        let class = open.conn.class;
        (!takes(class.capabilities()))
            .then(|| format!("{} sessions take no {what}: not sent", class.label()))
    }

    /// Why a prompt named `ty` on the live path would overtake the open
    /// session's unsent outbox entries (see [`Self::overtakes_outbox`]).
    pub(super) fn overtakes_outbox_now(&self, ty: &str) -> Option<String> {
        let session = self.current_ref()?;
        self.outbox
            .has_unsent(&session)
            .then(|| format!("earlier messages are still being sent: {ty} not sent"))
    }

    /// Why the open session's live path does not take a command named
    /// `ty` now: it is not connected (connecting, reconnecting, exited),
    /// or read-only (nothing is ever written to a read-only session). A
    /// session taking keyed sends only takes one-off commands while its
    /// output is read live. [`Self::submit`] gives commands to it only
    /// when this says nothing.
    pub(super) fn live_refusal(&self, ty: &str) -> Option<String> {
        self.live_refusal_as(ty, Gate::Run)
    }

    /// [`Self::live_refusal`], as `gate` checks it: a preview does not
    /// refuse for want of a transport.
    fn live_refusal_as(&self, ty: &str, gate: Gate) -> Option<String> {
        let Some(open) = self.open.as_ref() else {
            return Some("no session is open: not sent".into());
        };
        let not_connected = || format!("not connected ({}): {ty} not sent", open.conn.status().1);
        match &open.body {
            _ if open.conn.keyed && open.conn.is_live() => (self.transport.is_none()
                && gate == Gate::Run)
                .then(|| format!("no transport: {ty} not sent")),
            _ if open.conn.keyed => Some(not_connected()),
            _ if !open.conn.control => Some(format!("read-only session: {ty} not sent")),
            _ if !open.conn.is_live() => Some(not_connected()),
            Body::Deck { .. } => None,
            Body::Replay(_) | Body::Process(_) => Some(format!("not connected: {ty} not sent")),
        }
    }
}

#[cfg(test)]
impl ActionsData {
    /// The reasons of the actions that cannot run.
    pub(super) fn reasons(&self) -> Vec<String> {
        self.0
            .iter()
            .filter_map(|(_, a)| a.reason.clone())
            .collect()
    }
}

/// Checks the outcome of action `name` against the guards as they stood
/// when it began (`before`, its own; `reasons`, every refusing guard's):
/// one its guard refused fails with its guard's reason, and one its guard
/// let through never fails with a guard's reason (a handler checking the
/// state again, which only its guard may). Every action of every engine
/// test is checked (see [`super::Reply`]).
#[cfg(test)]
pub(super) fn check_guarded(
    name: &str,
    before: &Availability,
    reasons: &[String],
    result: &Result<serde_json::Value, String>,
) {
    match (&before.reason, result) {
        (Some(reason), Err(e)) => assert_eq!(e, reason, "`{name}` refused by its guard"),
        (Some(reason), Ok(v)) => {
            panic!("`{name}` ran although its guard refused it ({reason}): {v}")
        }
        (None, Err(e)) => assert!(
            !reasons.contains(e),
            "`{name}`, which its guard let run, failed with a guard's reason: {e}"
        ),
        (None, Ok(_)) => {}
    }
}
