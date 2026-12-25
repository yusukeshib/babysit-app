//! The actions of a UI definition: [`ActionSpec`] is the one definition of
//! every action and its typed arguments. The rest is derived from it:
//!
//! - its JSON form (a definition writes `"name"` or `{"name": ..., <args>}`),
//! - the action names and the arguments of each ([`catalog`]), from its JSON
//!   Schema, which `ui check` validates against and `babysit-app schema` shows,
//! - what an action does: [`resolve`] evaluates its bindings and yields an
//!   engine [`Action`] or a window-only [`LocalAction`].
//!
//! Resolving is pure; the window executes the result.

use std::borrow::Cow;
use std::marker::PhantomData;
use std::sync::OnceLock;

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema, schema_for};
use serde::de::{DeserializeOwned, Error as _};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value, json};

use super::path::{self, Scope};
use crate::agent::Answer;
use crate::engine::{Action, ActionKind, SessionHeader, View};
use crate::filter::{FilterField, parse_kind};
use crate::sessions::{Direction, GroupBy, SessionGroup, SessionKind, SortBy};
use crate::transcript::item_text::ItemPart;
use crate::transport::SessionRef;

/// Text with `{{ path }}` interpolation, evaluated when the action runs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Text(pub String);

impl Text {
    /// The interpolated text as is.
    fn raw(&self, scope: Scope<'_>) -> String {
        path::interpolate(&self.0, scope)
    }
    /// The interpolated text, trimmed; `None` when empty.
    fn text(&self, scope: Scope<'_>) -> Option<String> {
        Some(self.raw(scope).trim().to_owned()).filter(|s| !s.is_empty())
    }
}

/// The text a font setting is for (`set_font`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FontRole {
    /// All text but code: SF Pro by default.
    Ui,
    /// Code, diffs and raw JSON: SF Mono by default.
    Mono,
}

impl From<&str> for Text {
    fn from(s: &str) -> Self {
        Text(s.to_owned())
    }
}

impl JsonSchema for Text {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        "Text".into()
    }
    fn json_schema(_: &mut SchemaGenerator) -> Schema {
        json_schema!({"type": "string", "x-template": true})
    }
}

/// A typed argument: a literal `T` (checked when the definition loads), or
/// text with `{{ path }}` interpolation that must give one when the action
/// runs.
pub struct Bound<T> {
    text: String,
    _t: PhantomData<fn() -> T>,
}

impl<T> Bound<T> {
    pub fn as_str(&self) -> &str {
        &self.text
    }
}

impl<T: DeserializeOwned> Bound<T> {
    /// Interpolates the text and reads it as a `T`.
    pub fn eval(&self, scope: Scope<'_>) -> Result<T, String> {
        let text = path::interpolate(&self.text, scope).trim().to_owned();
        serde_json::from_value(Value::String(text.clone())).map_err(|_| format!("`{text}`"))
    }
}

impl<T: Serialize> From<T> for Bound<T> {
    fn from(value: T) -> Self {
        let text = match serde_json::to_value(value) {
            Ok(Value::String(s)) => s,
            other => panic!("a bound literal serializes to a string, not {other:?}"),
        };
        Bound {
            text,
            _t: PhantomData,
        }
    }
}

impl<T> Clone for Bound<T> {
    fn clone(&self) -> Self {
        Bound {
            text: self.text.clone(),
            _t: PhantomData,
        }
    }
}

impl<T> PartialEq for Bound<T> {
    fn eq(&self, other: &Self) -> bool {
        self.text == other.text
    }
}

impl<T> std::fmt::Debug for Bound<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.text.fmt(f)
    }
}

impl<T> Serialize for Bound<T> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.text.serialize(s)
    }
}

impl<'de, T: DeserializeOwned> Deserialize<'de> for Bound<T> {
    /// A literal is checked as [`Bound::eval`] reads it: trimmed.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let text = String::deserialize(d)?;
        if !text.contains("{{") {
            serde_json::from_value::<T>(Value::String(text.trim().to_owned()))
                .map_err(D::Error::custom)?;
        }
        Ok(Bound {
            text,
            _t: PhantomData,
        })
    }
}

impl<T: JsonSchema> JsonSchema for Bound<T> {
    fn inline_schema() -> bool {
        true
    }
    fn schema_name() -> Cow<'static, str> {
        format!("Bound_{}", T::schema_name()).into()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let literal = generator.subschema_for::<T>();
        json_schema!({
            "anyOf": [literal, {"type": "string", "pattern": "\\{\\{"}],
            "x-template": true,
        })
    }
}

/// An action of a UI definition, with its arguments. In a definition it is
/// written as its name (when it needs no argument) or as an object with
/// `name` and the arguments. Session arguments (`session`, `host`) default to
/// the template item's `id` and `host`; which other argument defaults to
/// which key of the item is [`ActionSpec::item_default`].
///
/// Each variant's documentation is the action's description in the schema
/// (`x-actions`); each field's is the argument's.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "name", rename_all = "snake_case", deny_unknown_fields)]
pub enum ActionSpec {
    /// Send the input textarea's text as `prompt` (with streamingBehavior
    /// `steer`, which pi uses only while it streams); clears it once the
    /// outbox has it (connected or not: it is sent once the network lets
    /// it, see `$.session.outbox`).
    SendPrompt {
        /// Id of the textarea whose text is sent (and cleared). Default: the
        /// textarea that runs the action.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        input: Option<String>,
    },
    /// Interrupt the run as pi's TUI does (Esc): send `clear_queue`, then
    /// `abort`; the queued steering and follow-up messages go back to the
    /// composer (before its text).
    Abort {},
    /// Put the queued steering and follow-up messages back in the composer
    /// (before its text) without interrupting: `clear_queue` (pi's Alt+Up).
    Dequeue {},
    /// Open a session: `session` (and `host`), or the template item's
    /// `host`/`id`. Closes the previously open session's connection (the
    /// session keeps running). Deck sessions (top-level pi agents) get
    /// full control; pi_rpc sessions (children of other sessions, and pi
    /// behind a wrapper) a read-only transcript; processes read-only Log
    /// and Screen views.
    OpenSession {
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// Session id. Default: the template item's `host` and `id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
    },
    /// Open the session of the sidebar row before (`previous`) or after
    /// (`next`) the open session's, among the session rows of
    /// `$.sessions` (the filter's, without those of closed host sections).
    /// Nothing past either end; when no row is the open session's, `next`
    /// opens the first row and `previous` the last.
    OpenAdjacentSession {
        /// previous (the row above) or next (the row below).
        direction: Direction,
    },
    /// Go back from the open session (`$.actions.go_back`): show its
    /// parent session (the listed session it was started from); without
    /// one, show the session list (a compact window opens its drawer; a
    /// wide one shows the list beside the session and does nothing).
    GoBack {},
    /// Open the session list drawer where the list and the session share
    /// no window (`$.view.compact`, see `$.view.hide_list`). Elsewhere both
    /// are shown and it does nothing.
    ShowList {},
    /// Close the session list drawer (back to the session shown; nothing
    /// while none is).
    HideList {},
    /// Connect again at once: every host's session list and the open
    /// session, without waiting for their retry (the iOS app does this
    /// when it comes back to the foreground).
    Reconnect {},
    /// Start `agent` under babysit on `host` (in the home folder there;
    /// there is no choice of folder) as a top-level agent (no parent
    /// session), then open it. Closes the new-session sheet.
    NewSession {
        /// babysit host (`local`, `ts://<name>`, ...), e.g.
        /// `{{ $.input.<select id> }}`.
        host: Text,
        /// `pi` (`pi --mode rpc`, the default, also when empty) or
        /// `claude` (Claude Code in stream-json mode).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<Text>,
    },
    /// Open the new-session sheet with `host` chosen (default: the open
    /// session's host, else none; given but empty is an error);
    /// `$.app.sheets.new_session` is set while it is open. On the Mac a `host`
    /// given starts the session there at once, without the sheet.
    BeginNewSession {
        /// babysit host (`local`, `ts://<name>`, ...).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
    },
    /// Close the new-session sheet.
    CancelNewSession {},
    /// Kill a session (`session`/`host`, the template item, or the open
    /// one) with babysit kill. Every session needs a second, confirming
    /// Stop: the first sets `$.deck.confirm_stop` (the
    /// default definition shows a confirmation sheet).
    StopSession {
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// Session id. Default: the template item's, else the open session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
        /// `true`: the user confirmed already; the session is killed at
        /// once, without a confirming Stop.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        confirmed: bool,
    },
    /// Drop a Stop waiting for its confirmation (`$.deck.confirm_stop`).
    /// Any other action drops it too.
    CancelStop {},
    /// Open the Rename sheet for a session (`session`/`host`, the template
    /// item, or the open one); `$.app.sheets.rename` is set while it is open.
    BeginRename {
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// Session id. Default: the template item's, else the open session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
        /// Its current title (`$.app.sheets.rename.title`). Default: the template
        /// item's `title` (without `session`), or the open session's.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<Text>,
    },
    /// Close the Rename sheet (a session's, a host's) or the Section
    /// sheet.
    CancelRename {},
    /// Open the Rename sheet for a host (`host`, else the template item's
    /// `host`); `$.app.sheets.rename_host` is set while it is open, and
    /// `cancel_rename` closes it.
    BeginRenameHost {
        /// The host (`local`, `ts://<name>`, ...). Default: the template
        /// item's `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// Its label now
        /// (`$.app.sheets.rename_host.custom_label`). Default: the template
        /// item's `custom_label` (without `host`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<Text>,
    },
    /// Open the Settings sheet; `$.app.sheets.settings` is set while it is open.
    ShowSettings {},
    /// Close the Settings sheet.
    HideSettings {},
    /// One text size step up: on the Mac as ⌘+ (points), on iOS the next
    /// text scale. Every text role follows; the app keeps it
    /// (`settings.json`).
    MakeTextBigger {},
    /// One text size step down (⌘- on the Mac).
    MakeTextSmaller {},
    /// The normal text size (⌘0 on the Mac; 100% of the system's on iOS).
    MakeTextNormalSize {},
    /// Set the iOS app's text size to `value` percent of the system's
    /// (Dynamic Type) sizes: 85, 90, 100, 110, 120, 135 or 150; 100
    /// matches the system. Every text role follows; the app keeps it
    /// (`settings.json`). The Mac's text size is in points and ignores it
    /// (`make_text_bigger` and `make_text_smaller` work on both).
    SetTextScale {
        /// The scale in percent, e.g. `{{ $.app.sheets.settings.larger }}`.
        value: Text,
    },
    /// Set the font family of `role` to `value` (one of
    /// `$.app.sheets.settings.fonts`; empty: the system's). The app keeps it
    /// (`settings.json`).
    SetFont {
        /// ui (all text but code) or mono (code, diffs, raw JSON).
        role: FontRole,
        /// The family, e.g. `{{ $.input.settings-ui-font }}`.
        value: Text,
    },
    /// Set a session's title (`session`/`host`, the template item, or the
    /// open one) to `value` with babysit title; an empty `value` removes it.
    /// Closes the Rename sheet.
    RenameSession {
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// Session id. Default: the template item's, else the open session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
        /// The new title (empty removes it).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Send `rpc` (interpolated) as a pi RPC command. Never sent to
    /// read-only sessions.
    SendRpc {
        /// The command: an object with a string `type`. Strings are
        /// interpolated; a string that is exactly one `{{ path }}` takes the
        /// bound JSON value. The `id` is assigned by the app.
        rpc: Value,
    },
    /// Switch the open session's model to `value`, one of
    /// `$.current.model_settings.models` (while `$.actions.set_model`
    /// is enabled). Refused unless the session is connected and its
    /// agent offers that model now.
    SetModel {
        /// The model option's `value`. Default: the template item's
        /// `value` (an element of `$.current.model_settings.models`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Switch the open session's thinking level to `value`, one of
    /// `$.current.model_settings.thinking_levels` (while
    /// `$.actions.set_thinking` is enabled), as `set_model`.
    SetThinking {
        /// The level option's `value`. Default: the template item's
        /// `value` (an element of `$.current.model_settings.thinking_levels`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Answer an extension dialog of the open session with an
    /// `extension_ui_response`: one of `value` (select, input, editor),
    /// `confirmed` (confirm) or `cancelled` (any). Refused unless the
    /// dialog is pending and takes that answer; it goes through the outbox
    /// as a prompt does (`$.actions.send_prompt`), and once written the dialog
    /// shows how it was answered.
    AnswerDialog {
        /// The dialog's request id. Default: the template item's
        /// `request_id` (a dialog item, or an entry of its `choices`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        request_id: Option<Text>,
        /// select, input, editor: the answer, e.g. `{{ item.value }}` (an
        /// entry of `item.choices`) or `{{ $.input.<textarea id> }}` (sent
        /// as is, not trimmed).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
        /// confirm: the answer (true or false).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        confirmed: Option<bool>,
        /// Dismiss the dialog (`true`); pi gets its default (no value,
        /// or false for confirm).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        cancelled: bool,
    },
    /// Cancel an entry of the open session's outbox (`$.session.outbox`,
    /// its `can_cancel`): a queued or failed one at once (offline too), and
    /// a prompt's text goes back to the composer (before its text). One
    /// being sent is cancelled only if that send wrote nothing; otherwise
    /// a notice says it could not be. One that may have been sent already
    /// (a try had no answer, or part of it may have been written) is
    /// cancelled the same way, and a warning notice says it may have been
    /// sent. It is the only action on a failed entry.
    CancelOutbox {
        /// The entry's key. Default: the template item's `key` (an entry of
        /// `$.session.outbox`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Text>,
    },
    /// Set filter `field` (query, hosts, kinds, running_only, online_only,
    /// active_only) to `value`; lists are comma-separated, hosts `all` means every host.
    /// Persisted.
    SetFilter {
        /// The filter field.
        field: FilterField,
        /// The new value (not trimmed: a query may end in a space while the
        /// user types).
        value: Text,
    },
    /// Flip `running_only`, `online_only` or `active_only`, or add/remove
    /// `value` in `kinds` or `hosts` (adding `all` to `hosts`: every
    /// host). Persisted.
    ToggleFilter {
        /// The filter field: running_only, online_only, active_only, kinds
        /// or hosts.
        field: FilterField,
        /// `kinds` / `hosts`: the kind or host to add or remove.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Restore the default filter (agent and subagent, running only,
    /// every host).
    ResetFilter {},
    /// Open or close the sidebar section of host `value` (default: the
    /// template item's `host`). Persisted.
    ToggleHost {
        /// The host whose section opens or closes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Divide the sidebar (`$.sessions`) into a section per host (`host`,
    /// the default) or per type of session (`kind`: agents, subagents,
    /// processes), or list it without sections, each session under its
    /// parent (`parent`); `$.group_by`, `$.group_by_host`,
    /// `$.group_by_kind` and `$.group_by_parent` tell which.
    /// Persisted; not part of the filter (`reset_filter` keeps it).
    SetGroupBy {
        /// host, kind or parent.
        value: Bound<GroupBy>,
    },
    /// Order the rows of each sidebar section (`$.sessions`) newest first
    /// (`recent`, the default) or by label (`label`: title, else id, A to
    /// Z); `$.sort_by` and `$.sort_by_label` tell which. Persisted; not
    /// part of the filter (`reset_filter` keeps it).
    SetSortBy {
        /// recent or label.
        value: Bound<SortBy>,
    },
    /// Open or close the sidebar section of the type `value` (agents,
    /// subagents or processes, when the sidebar is grouped by type);
    /// default: the template item's `group`. Persisted, apart from the hosts' sections.
    ToggleGroup {
        /// The type whose section opens or closes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Follow host `value` besides the transport's own hosts (where the
    /// app has no `local` host, only `ts://<name>`; a bare `<name>` means
    /// that). Persisted.
    AddHost {
        /// The host.
        value: Text,
    },
    /// Set a host's label (`host`, else the template item's `host`) to
    /// `value` on the host (`babysit host-label`, babysit 0.40.0 there):
    /// the sidebar, menus, sheets, every other app and `babysit hosts` show
    /// it instead of the host's own name, which stays as `name` beside it.
    /// An empty `value` removes it. Closes the host's Rename sheet.
    RenameHost {
        /// The host (`local`, `ts://<name>`, ...). Default: the template
        /// item's `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// The new name (empty: the host's own).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        value: Option<Text>,
    },
    /// Add a sidebar section named `value` below the other sections at
    /// the top of `$.sessions` (a `section` item), and move session
    /// `session`/`host` into it when given. Persisted. Closes the Section
    /// sheet.
    CreateSection {
        /// The section's name (an empty one is an error).
        value: Text,
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// A session to move into the new section.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
    },
    /// Rename a sidebar section (`section`, else the template item's) to
    /// `value`. Persisted. Closes the Section sheet.
    RenameSection {
        /// The section's id. Default: the template item's `section`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<Text>,
        /// The new name (an empty one is an error).
        value: Text,
    },
    /// Remove a sidebar section (`section`, else the template item's):
    /// its sessions go back to their own sections. Persisted.
    DeleteSection {
        /// The section's id. Default: the template item's `section`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<Text>,
    },
    /// Move a sidebar section (`section`, else the template item's) to
    /// the place of section `to`: onto the one above (a `section` item's
    /// `prev`) or below (`next`), it moves one up or down. Persisted.
    MoveSection {
        /// The section's id. Default: the template item's `section`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<Text>,
        /// The id of the section whose place it takes.
        to: Text,
    },
    /// Open or close a sidebar section (`section`, else the template
    /// item's). Persisted.
    ToggleSection {
        /// The section's id. Default: the template item's `section`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<Text>,
    },
    /// Move a session (`session`/`host`, the template item, or the open
    /// one) into sidebar section `section`, out of the one it was in (a
    /// session is in one at most); an empty `section` moves it out of
    /// every section. A session in a section is listed there (a row's
    /// `section`), whatever the filter shows, as long as babysit lists
    /// it. Persisted.
    MoveToSection {
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// Session id. Default: the template item's, else the open session.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
        /// The section's id; empty: none.
        section: Text,
    },
    /// Open the Section sheet for a new sidebar section;
    /// `$.app.sheets.section` is set while it is open (`new` true), and
    /// `cancel_rename` closes it. The new section takes session
    /// `session`/`host` when given.
    BeginNewSection {
        /// Host of `session` (default `local`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
        /// A session the new section takes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session: Option<Text>,
    },
    /// Open the Section sheet to rename a sidebar section (`section`,
    /// else the template item's); `$.app.sheets.section` is set while it
    /// is open, and `cancel_rename` closes it.
    BeginRenameSection {
        /// The section's id. Default: the template item's `section`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        section: Option<Text>,
    },
    /// Hide a host (`host`, else the template item's `host`) while its
    /// list is not followed (Hide While Offline): its section and rows,
    /// its entries in `$.filter.host_items` and `$.host_items` are left
    /// out while it is offline, failed or still being connected; it shows
    /// while its list is followed. Listed in `$.hidden_hosts` until
    /// `show_host`. Persisted. `local` cannot be hidden.
    HideHost {
        /// The host (`ts://<name>`, ...). Default: the template item's
        /// `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
    },
    /// Show a hidden host (`host`, else the template item's `host`) again
    /// whether its list is followed or not (see `hide_host`). Persisted.
    ShowHost {
        /// The host. Default: the template item's `host`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        host: Option<Text>,
    },
    /// Show the rows of what the agent's interface does not display (a
    /// `display: false` message, records it does not show) in every
    /// transcript: `$.current.quiet_shown`. Persisted.
    ShowQuietRecords {},
    /// Leave those rows out again (the default; see
    /// `show_quiet_records`). Persisted.
    HideQuietRecords {},
    /// Show those rows while they are left out, else leave them out
    /// (one key for both, ⇧⌘. by default). Persisted.
    ToggleQuietRecords {},
    /// Switch the open session's view to `value`: transcript, log or screen
    /// (log and screen are for process sessions).
    SetView {
        /// The view.
        value: Bound<View>,
    },
    /// Install the verified update in `$.app.update` (replaces
    /// Babysit.app) and restart the app. Only from a click: the app never
    /// restarts on its own.
    ApplyUpdate {},
    /// Close the result of Check for Updates… when
    /// `$.app.update_check` shows one; else hide the update toast for the
    /// version in `$.app.update` (its `toast` turns false) until a newer
    /// version is offered, the app restarts or Check for Updates… finds
    /// it again. The update stays offered (`$.app.update`).
    DismissUpdate {},
    /// Close a toast of `$.view.toasts`: an engine notice is removed from
    /// `$.deck.notices`, a window notice goes, the update toasts close as
    /// `dismiss_update` closes them.
    DismissToast {
        /// The toast's key. Default: the template item's `key` (an element
        /// of `$.view.toasts`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Text>,
    },
    /// Copy `text` to the clipboard, e.g. a session row's `info`.
    CopyText {
        /// The text, trimmed (nothing to copy is an error).
        text: Text,
    },
    /// Copy the complete text of an item of the open transcript, or of one
    /// `part` of it, to the clipboard: never the shortened text the window
    /// shows.
    CopyItem {
        /// The item's key. Default: the template item's `key` (an item of
        /// `$.current.items`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Text>,
        /// Which part of the item (default `all`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<ItemPart>,
    },
    /// Show the complete text of a transcript item, or of one `part` of
    /// it, in a sheet where the system's own text selection works (iOS; on
    /// the Mac text is selected in place, and this says so).
    SelectItemText {
        /// The item's key. Default: the template item's `key` (an item of
        /// `$.current.items`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Text>,
        /// Which part of the item (default `all`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<ItemPart>,
    },
    /// Offer the complete text of a transcript item, or of one `part` of
    /// it, in the system's share sheet (iOS only).
    ShareItem {
        /// The item's key. Default: the template item's `key` (an item of
        /// `$.current.items`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        key: Option<Text>,
        /// Which part of the item (default `all`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        part: Option<ItemPart>,
    },
    /// Choose files to attach to the prompt being written: a file picker
    /// (the Files app's on iOS, an Open panel on the Mac) whose files go
    /// into the textarea `value` as files dropped on a `drop_files`
    /// container do (uploaded first to a session on another host). Nothing
    /// goes in while that textarea is hidden or disabled.
    AttachFiles {
        /// Id of the textarea of `layout` the files go into.
        value: String,
    },
    /// Load the output before what the open transcript shows
    /// (its `earlier` row), e.g. as the transcript list's
    /// `on_reach_start`. Does nothing when there is none, or while it
    /// loads.
    LoadEarlier {},
}

/// An action prop as written in a definition: a known action with valid
/// arguments, or anything else (kept as written; `ui check` says what is
/// wrong, and an unknown action renders its node as a placeholder).
#[derive(Debug, Clone, PartialEq)]
pub enum ActionProp {
    Valid(ActionSpec),
    /// `raw` as written, and why it does not parse as an [`ActionSpec`]
    /// (serde's message, kept from [`ActionProp::parse`]).
    Invalid {
        raw: Value,
        why: String,
    },
}

impl ActionProp {
    /// The action, when it is valid.
    pub fn spec(&self) -> Option<&ActionSpec> {
        match self {
            ActionProp::Valid(s) => Some(s),
            ActionProp::Invalid { .. } => None,
        }
    }

    /// The action name as written, if any.
    pub fn name(&self) -> Option<&str> {
        match self {
            ActionProp::Valid(s) => Some(s.name()),
            ActionProp::Invalid {
                raw: Value::String(s),
                ..
            } => Some(s),
            ActionProp::Invalid { raw, .. } => raw.get("name").and_then(Value::as_str),
        }
    }

    /// Why an invalid prop does not run, for a notice: an unknown action,
    /// or arguments that do not fit a known one. `None` when it is valid.
    pub fn invalid_reason(&self) -> Option<String> {
        let ActionProp::Invalid { why, .. } = self else {
            return None;
        };
        let Some(name) = self.name() else {
            return Some("invalid action: it needs a string `name`".into());
        };
        if info(name).is_none() {
            return Some(format!("unknown action `{name}`"));
        }
        Some(format!("`{name}`: {why}"))
    }

    /// Reads a prop: a name or an object with `name`.
    pub fn parse(raw: Value) -> Self {
        let object = match &raw {
            Value::String(s) => json!({ "name": s }),
            v => v.clone(),
        };
        match serde_json::from_value(object) {
            Ok(spec) => ActionProp::Valid(spec),
            Err(e) => ActionProp::Invalid {
                raw,
                why: e.to_string(),
            },
        }
    }
}

impl From<ActionSpec> for ActionProp {
    fn from(spec: ActionSpec) -> Self {
        ActionProp::Valid(spec)
    }
}

impl<'de> Deserialize<'de> for ActionProp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Value::deserialize(d).map(ActionProp::parse)
    }
}

impl Serialize for ActionProp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            ActionProp::Valid(spec) => spec.serialize(s),
            ActionProp::Invalid { raw, .. } => raw.serialize(s),
        }
    }
}

impl JsonSchema for ActionProp {
    fn schema_name() -> Cow<'static, str> {
        "Action".into()
    }
    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let spec = generator.subschema_for::<ActionSpec>();
        let bare: Vec<&str> = catalog()
            .iter()
            .filter(|a| a.args.iter().all(|x| !x.required))
            .map(|a| a.name.as_str())
            .collect();
        json_schema!({
            "description": "An action: its name (when it needs no argument), or an object with `name` and its arguments.",
            "anyOf": [{"type": "string", "enum": bare}, spec],
        })
    }
}

/// An action as its schema describes it (see [`catalog`]).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ActionInfo {
    pub name: String,
    pub description: String,
    pub args: Vec<ArgInfo>,
}

impl ActionInfo {
    pub fn arg(&self, name: &str) -> Option<&ArgInfo> {
        self.args.iter().find(|a| a.name == name)
    }
    /// The argument names, for messages.
    pub fn arg_list(&self) -> String {
        if self.args.is_empty() {
            "no arguments".to_owned()
        } else {
            let names: Vec<&str> = self.args.iter().map(|a| a.name.as_str()).collect();
            names.join(", ")
        }
    }
}

/// An argument of an action.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ArgInfo {
    pub name: String,
    pub required: bool,
    pub description: String,
    pub kind: ArgKind,
}

/// What an argument takes.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ArgKind {
    /// Text with `{{ path }}` interpolation ([`Text`]).
    Text,
    /// One of `values` (a `what`, e.g. "filter field"), or with `template`
    /// a `{{ path }}` text that gives one ([`Bound`]).
    Choice {
        what: String,
        values: Vec<String>,
        template: bool,
    },
    /// A plain string, not interpolated (e.g. a node id).
    Plain,
    /// Any JSON; its strings are interpolated.
    Json,
}

impl ArgInfo {
    /// What would be valid, for messages.
    pub fn expected(&self) -> String {
        match &self.kind {
            ArgKind::Choice {
                values, template, ..
            } => {
                let values = values.join(", ");
                if *template {
                    format!("{values} (or a `{{{{ path }}}}` giving one)")
                } else {
                    values
                }
            }
            _ => self.description.clone(),
        }
    }
}

/// Every action (in the order of [`ActionSpec`]) and its arguments (by
/// name), from the JSON Schema of [`ActionSpec`].
pub fn catalog() -> &'static [ActionInfo] {
    static CATALOG: OnceLock<Vec<ActionInfo>> = OnceLock::new();
    CATALOG
        .get_or_init(|| catalog_of(&serde_json::to_value(schema_for!(ActionSpec)).expect("schema")))
}

/// Every action the engine takes ([`crate::engine::Action`], in its
/// order) and its arguments (by name), from its JSON Schema, as
/// [`catalog`] has the definition's: what a client of the control socket
/// sends (see [`crate::control`]).
pub fn engine_catalog() -> &'static [ActionInfo] {
    static CATALOG: OnceLock<Vec<ActionInfo>> = OnceLock::new();
    CATALOG.get_or_init(|| {
        catalog_of(&serde_json::to_value(schema_for!(crate::engine::Action)).expect("schema"))
    })
}

/// The actions of a tagged enum's JSON Schema `schema`.
fn catalog_of(schema: &Value) -> Vec<ActionInfo> {
    let empty = Map::new();
    let defs = schema
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    schema["oneOf"]
        .as_array()
        .expect("actions are a tagged enum")
        .iter()
        .map(|v| action_info(v, defs))
        .collect()
}

/// The action named `name`.
pub fn info(name: &str) -> Option<&'static ActionInfo> {
    catalog().iter().find(|a| a.name == name)
}

/// Every action name.
pub fn names() -> Vec<&'static str> {
    catalog().iter().map(|a| a.name.as_str()).collect()
}

fn action_info(variant: &Value, defs: &Map<String, Value>) -> ActionInfo {
    let props = variant["properties"]
        .as_object()
        .expect("an action has properties");
    let name = const_str(&props["name"])
        .expect("an action's `name` is a constant")
        .to_owned();
    let required: Vec<&str> = variant["required"]
        .as_array()
        .map(|r| r.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    let mut args: Vec<ArgInfo> = props
        .iter()
        .filter(|(k, _)| *k != "name")
        .map(|(k, v)| ArgInfo {
            name: k.clone(),
            required: required.contains(&k.as_str()),
            description: description(v),
            kind: arg_kind(v, defs),
        })
        .collect();
    // By name, whatever order the JSON map keeps.
    args.sort_by(|a, b| a.name.cmp(&b.name));
    ActionInfo {
        name,
        description: description(variant),
        args,
    }
}

fn description(v: &Value) -> String {
    v.get("description")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .replace('\n', " ")
}

fn const_str(v: &Value) -> Option<&str> {
    v.get("const")
        .and_then(Value::as_str)
        .or_else(|| v.get("enum")?.get(0)?.as_str())
}

fn arg_kind(v: &Value, defs: &Map<String, Value>) -> ArgKind {
    let template = v.get("x-template") == Some(&Value::Bool(true));
    let def = |r: &str| {
        let name = r.rsplit('/').next().unwrap_or(r);
        (words(name), defs.get(name))
    };
    // A typed template: `anyOf` with the literal's schema first.
    let alternatives = v.get("anyOf").and_then(Value::as_array);
    if let Some(alts) = alternatives {
        let not_null: Vec<&Value> = alts
            .iter()
            .filter(|a| a.get("type") != Some(&json!("null")))
            .collect();
        match not_null.as_slice() {
            [one] => {
                let mut kind = arg_kind(one, defs);
                if let ArgKind::Choice { template: t, .. } = &mut kind {
                    *t |= template;
                }
                return if template && kind == ArgKind::Plain {
                    ArgKind::Text
                } else {
                    kind
                };
            }
            [literal, ..] if template => {
                if let ArgKind::Choice { what, values, .. } = arg_kind(literal, defs) {
                    return ArgKind::Choice {
                        what,
                        values,
                        template: true,
                    };
                }
            }
            _ => {}
        }
    }
    if template {
        return ArgKind::Text;
    }
    if let Some(r) = v.get("$ref").and_then(Value::as_str) {
        let (what, def) = def(r);
        return match def.map(choices) {
            Some(values) if !values.is_empty() => ArgKind::Choice {
                what,
                values,
                template: false,
            },
            _ => ArgKind::Json,
        };
    }
    let ty = v.get("type");
    if ty == Some(&json!("string")) || ty == Some(&json!(["string", "null"])) {
        ArgKind::Plain
    } else {
        ArgKind::Json
    }
}

/// The values of a string enum's schema.
fn choices(def: &Value) -> Vec<String> {
    if let Some(e) = def.get("enum").and_then(Value::as_array) {
        return e
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    def.get("oneOf")
        .and_then(Value::as_array)
        .map(|alts| {
            alts.iter()
                .filter_map(const_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

/// `FilterField` → `filter field`.
fn words(type_name: &str) -> String {
    let mut out = String::new();
    for (i, c) in type_name.chars().enumerate() {
        if c.is_uppercase() && i > 0 {
            out.push(' ');
        }
        out.extend(c.to_lowercase());
    }
    out
}

/// A problem with a valid action's arguments that its types do not rule
/// out (see [`ActionSpec::problems`]).
#[derive(Debug, Clone, PartialEq)]
pub struct Problem {
    /// The argument, or `None` for the action as a whole.
    pub arg: Option<&'static str>,
    pub message: String,
    pub expected: String,
}

/// An argument that, left out, takes a key of the template item (see
/// [`ActionSpec::item_default`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ItemDefault<'a> {
    /// The argument.
    pub arg: &'static str,
    /// The key of the item it takes when it is left out.
    pub key: &'static str,
    /// The argument as given; `None` when it is left out.
    pub given: Option<&'a Text>,
    /// Without it (no item, or an item without `key`), the action takes
    /// the open session: it never lacks one. A session action
    /// (`stop_session`, `begin_rename`, `rename_session`).
    pub or_open: bool,
}

impl ActionSpec {
    /// The action name: its `name` tag in a definition (serde's
    /// `snake_case` of the variant; a test checks it against the catalog).
    pub fn name(&self) -> &'static str {
        match self {
            ActionSpec::SendPrompt { .. } => "send_prompt",
            ActionSpec::Abort { .. } => "abort",
            ActionSpec::Dequeue { .. } => "dequeue",
            ActionSpec::OpenSession { .. } => "open_session",
            ActionSpec::OpenAdjacentSession { .. } => "open_adjacent_session",
            ActionSpec::GoBack { .. } => "go_back",
            ActionSpec::ShowList { .. } => "show_list",
            ActionSpec::HideList { .. } => "hide_list",
            ActionSpec::Reconnect { .. } => "reconnect",
            ActionSpec::NewSession { .. } => "new_session",
            ActionSpec::BeginNewSession { .. } => "begin_new_session",
            ActionSpec::CancelNewSession { .. } => "cancel_new_session",
            ActionSpec::StopSession { .. } => "stop_session",
            ActionSpec::CancelStop { .. } => "cancel_stop",
            ActionSpec::BeginRename { .. } => "begin_rename",
            ActionSpec::CancelRename { .. } => "cancel_rename",
            ActionSpec::BeginRenameHost { .. } => "begin_rename_host",
            ActionSpec::ShowSettings { .. } => "show_settings",
            ActionSpec::HideSettings { .. } => "hide_settings",
            ActionSpec::MakeTextBigger { .. } => "make_text_bigger",
            ActionSpec::MakeTextSmaller { .. } => "make_text_smaller",
            ActionSpec::MakeTextNormalSize { .. } => "make_text_normal_size",
            ActionSpec::SetTextScale { .. } => "set_text_scale",
            ActionSpec::SetFont { .. } => "set_font",
            ActionSpec::RenameSession { .. } => "rename_session",
            ActionSpec::SendRpc { .. } => "send_rpc",
            ActionSpec::SetModel { .. } => "set_model",
            ActionSpec::SetThinking { .. } => "set_thinking",
            ActionSpec::AnswerDialog { .. } => "answer_dialog",
            ActionSpec::CancelOutbox { .. } => "cancel_outbox",
            ActionSpec::SetFilter { .. } => "set_filter",
            ActionSpec::ToggleFilter { .. } => "toggle_filter",
            ActionSpec::ResetFilter { .. } => "reset_filter",
            ActionSpec::ToggleHost { .. } => "toggle_host",
            ActionSpec::SetGroupBy { .. } => "set_group_by",
            ActionSpec::SetSortBy { .. } => "set_sort_by",
            ActionSpec::ToggleGroup { .. } => "toggle_group",
            ActionSpec::AddHost { .. } => "add_host",
            ActionSpec::RenameHost { .. } => "rename_host",
            ActionSpec::CreateSection { .. } => "create_section",
            ActionSpec::RenameSection { .. } => "rename_section",
            ActionSpec::DeleteSection { .. } => "delete_section",
            ActionSpec::MoveSection { .. } => "move_section",
            ActionSpec::ToggleSection { .. } => "toggle_section",
            ActionSpec::MoveToSection { .. } => "move_to_section",
            ActionSpec::BeginNewSection { .. } => "begin_new_section",
            ActionSpec::BeginRenameSection { .. } => "begin_rename_section",
            ActionSpec::HideHost { .. } => "hide_host",
            ActionSpec::ShowHost { .. } => "show_host",
            ActionSpec::ShowQuietRecords {} => "show_quiet_records",
            ActionSpec::HideQuietRecords {} => "hide_quiet_records",
            ActionSpec::ToggleQuietRecords {} => "toggle_quiet_records",
            ActionSpec::SetView { .. } => "set_view",
            ActionSpec::ApplyUpdate { .. } => "apply_update",
            ActionSpec::DismissUpdate { .. } => "dismiss_update",
            ActionSpec::DismissToast { .. } => "dismiss_toast",
            ActionSpec::CopyText { .. } => "copy_text",
            ActionSpec::CopyItem { .. } => "copy_item",
            ActionSpec::SelectItemText { .. } => "select_item_text",
            ActionSpec::ShareItem { .. } => "share_item",
            ActionSpec::AttachFiles { .. } => "attach_files",
            ActionSpec::LoadEarlier { .. } => "load_earlier",
        }
    }

    /// Its schema description.
    pub fn info(&self) -> &'static ActionInfo {
        info(self.name()).expect("every action is in the catalog")
    }

    /// The arguments given, with what they take.
    pub fn args(&self) -> Vec<(&'static ArgInfo, Value)> {
        let info = self.info();
        let Ok(Value::Object(v)) = serde_json::to_value(self) else {
            return Vec::new();
        };
        v.into_iter()
            .filter_map(|(k, v)| Some((info.arg(&k)?, v)))
            .collect()
    }

    /// The one table of which argument of an action, left out, takes which
    /// key of the template item: [`resolve`] reads the item through it, and
    /// `ui check` reports an action that leaves the argument out where no
    /// item can give it (it would fail every time it runs, unless
    /// [`ItemDefault::or_open`]). A session's `session` takes the item's
    /// `id`, and its `host` comes along with it (the item's `host`, else
    /// `local`). `None` for an action without such an argument.
    ///
    /// Not here: defaults that only fill in a text (`begin_rename`'s
    /// `title`, `begin_rename_host`'s `label`) and those that are not the
    /// item's (`send_prompt`'s `input`, `begin_new_session`'s `host`).
    pub fn item_default(&self) -> Option<ItemDefault<'_>> {
        use ActionSpec as A;
        let (arg, key, given, or_open) = match self {
            A::OpenSession { session, .. } => ("session", "id", session, false),
            A::StopSession { session, .. }
            | A::BeginRename { session, .. }
            | A::RenameSession { session, .. }
            | A::MoveToSection { session, .. } => ("session", "id", session, true),
            A::RenameSection { section, .. }
            | A::DeleteSection { section }
            | A::MoveSection { section, .. }
            | A::ToggleSection { section }
            | A::BeginRenameSection { section } => ("section", "section", section, false),
            A::AnswerDialog { request_id, .. } => ("request_id", "request_id", request_id, false),
            A::SetModel { value } | A::SetThinking { value } => ("value", "value", value, false),
            A::CancelOutbox { key }
            | A::DismissToast { key }
            | A::CopyItem { key, .. }
            | A::SelectItemText { key, .. }
            | A::ShareItem { key, .. } => ("key", "key", key, false),
            A::ToggleHost { value } => ("value", "host", value, false),
            A::ToggleGroup { value } => ("value", "group", value, false),
            A::HideHost { host }
            | A::ShowHost { host }
            | A::RenameHost { host, .. }
            | A::BeginRenameHost { host, .. } => ("host", "host", host, false),
            _ => return None,
        };
        Some(ItemDefault {
            arg,
            key,
            given: given.as_ref(),
            or_open,
        })
    }

    /// What `ui check` reports beyond the argument types.
    pub fn problems(&self) -> Vec<Problem> {
        let mut out = Vec::new();
        let mut problem = |arg, message: String, expected: &str| {
            out.push(Problem {
                arg,
                message,
                expected: expected.to_owned(),
            })
        };
        // A `host` names the host of a `session`: alone it is ignored.
        if let ActionSpec::OpenSession { host, session }
        | ActionSpec::StopSession { host, session, .. }
        | ActionSpec::BeginRename { host, session, .. }
        | ActionSpec::RenameSession { host, session, .. }
        | ActionSpec::MoveToSection { host, session, .. }
        | ActionSpec::CreateSection { host, session, .. }
        | ActionSpec::BeginNewSection { host, session } = self
            && host.is_some()
            && session.is_none()
        {
            problem(
                Some("host"),
                format!(
                    "`host` without `session` has no effect on `{}`",
                    self.name()
                ),
                "`session` with `host`, or neither (use the item)",
            );
        }
        match self {
            ActionSpec::AnswerDialog {
                value,
                confirmed,
                cancelled,
                ..
            } if usize::from(value.is_some())
                + usize::from(confirmed.is_some())
                + usize::from(*cancelled)
                != 1 =>
            {
                problem(
                    None,
                    "answer_dialog takes exactly one of `value`, `confirmed` or `cancelled: true`"
                        .into(),
                    r#""value": "{{ item.value }}", "confirmed": true, or "cancelled": true"#,
                )
            }
            ActionSpec::SendRpc { rpc } if !rpc.get("type").is_some_and(Value::is_string) => {
                problem(
                    Some("rpc"),
                    "send_rpc needs an `rpc` object with a string `type`".into(),
                    r#"{"type": "<pi command>", ...}"#,
                )
            }
            ActionSpec::ToggleFilter { field, .. } if field.is_text() => problem(
                Some("field"),
                format!("`{}` is text and cannot be toggled", field.as_str()),
                "running_only, online_only, active_only, kinds, hosts (or set_filter)",
            ),
            ActionSpec::ToggleFilter { field, value: None } if field.is_list() => problem(
                None,
                format!("toggle_filter `{}` needs a `value`", field.as_str()),
                "\"value\": \"...\" ({{ path }} interpolation)",
            ),
            // A group written as it is must be one.
            ActionSpec::ToggleGroup {
                value: Some(Text(v)),
            } if !v.contains("{{") && SessionGroup::parse(v.trim()).is_none() => problem(
                Some("value"),
                format!("unknown group `{}`", v.trim()),
                "agents, subagents, processes (or a `{{ path }}` giving one)",
            ),
            _ => {}
        }
        // Kinds written as they are must be session kinds: a list for
        // set_filter, exactly one for toggle_filter.
        let all: Vec<&str> = SessionKind::ALL.iter().map(|k| k.as_str()).collect();
        let all = all.join(", ");
        let unknown = |k: &str| (format!("unknown session kind `{k}`"), all.clone());
        let kinds: Vec<(String, String)> = match self {
            ActionSpec::SetFilter {
                field: FilterField::Kinds,
                value: Text(v),
            } if !v.contains("{{") => v
                .split(',')
                .map(str::trim)
                .filter(|k| !k.is_empty() && parse_kind(k).is_err())
                .map(unknown)
                .collect(),
            ActionSpec::ToggleFilter {
                field: FilterField::Kinds,
                value: Some(Text(v)),
            } if !v.contains("{{") => {
                let v = v.trim();
                if v.contains(',') {
                    vec![(
                        format!(
                            "toggle_filter `kinds` adds or removes one kind, not the list `{v}`"
                        ),
                        format!("one of {all} (set_filter takes a list)"),
                    )]
                } else if !v.is_empty() && parse_kind(v).is_err() {
                    vec![unknown(v)]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        };
        for (message, expected) in kinds {
            problem(Some("value"), message, &expected);
        }
        out
    }
}

/// An action only the window carries out: reading the composer, its
/// toasts and its drawer.
#[derive(Debug, Clone, PartialEq)]
pub enum LocalAction {
    /// Send the text of textarea `input` to the open session: the window
    /// sends [`Action::SendPrompt`] and clears the textarea once it is
    /// written.
    SendPrompt { input: String },
    /// Close the toast with this key (`$.view.toasts`).
    DismissToast { key: String },
    /// Choose files with a file picker and put them into the textarea
    /// `input` as dropped files.
    AttachFiles { input: String },
    /// Ask the engine for the complete text of `part` of item `key` of the
    /// open `session` ([`Action::ItemText`]), and do `to` with it.
    ItemText {
        session: SessionRef,
        key: u64,
        part: ItemPart,
        to: ItemTextUse,
    },
    /// Open the session list drawer (compact windows).
    ShowList,
    /// Close the session list drawer.
    HideList,
}

/// What the window does with an item's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ItemTextUse {
    /// `copy_item`: put it on the clipboard.
    Copy,
    /// `select_item_text`: show it in the system's selectable text view.
    Select,
    /// `share_item`: offer it in the system's share sheet.
    Share,
}

impl ActionSpec {
    /// The engine action that running this one comes to, whose guard
    /// (`$.actions.<name>`) decides whether it can run now; `None` for an
    /// action only the window carries out without the engine. The one
    /// table from a definition's actions (window-only ones included: the
    /// composer's `send_prompt` sends the engine's) to the engine's.
    pub fn engine_kind(&self) -> Option<ActionKind> {
        use ActionKind as K;
        use ActionSpec as A;
        Some(match self {
            A::SendPrompt { .. } => K::SendPrompt,
            A::Abort {} => K::Abort,
            A::Dequeue {} => K::Dequeue,
            A::OpenSession { .. } => K::OpenSession,
            A::OpenAdjacentSession { .. } => K::OpenAdjacentSession,
            A::GoBack {} => K::GoBack,
            A::ShowList {} | A::HideList {} | A::DismissToast { .. } | A::AttachFiles { .. } => {
                return None;
            }
            A::Reconnect {} => K::Reconnect,
            A::NewSession { .. } => K::NewSession,
            A::BeginNewSession { .. } => K::BeginNewSession,
            A::CancelNewSession {} => K::CancelNewSession,
            A::StopSession { .. } => K::StopSession,
            A::CancelStop {} => K::CancelStop,
            A::BeginRename { .. } => K::BeginRename,
            A::CancelRename {} => K::CancelRename,
            A::BeginRenameHost { .. } => K::BeginRenameHost,
            A::ShowSettings {} => K::ShowSettings,
            A::HideSettings {} => K::HideSettings,
            A::MakeTextBigger {} => K::MakeTextBigger,
            A::MakeTextSmaller {} => K::MakeTextSmaller,
            A::MakeTextNormalSize {} => K::MakeTextNormalSize,
            A::SetTextScale { .. } => K::SetTextScale,
            A::SetFont { .. } => K::SetFont,
            A::RenameSession { .. } => K::RenameSession,
            A::SendRpc { .. } => K::SendRpc,
            A::SetModel { .. } => K::SetModel,
            A::SetThinking { .. } => K::SetThinking,
            A::AnswerDialog { .. } => K::AnswerDialog,
            A::CancelOutbox { .. } => K::CancelOutbox,
            A::SetFilter { .. } => K::SetFilter,
            A::ToggleFilter { .. } => K::ToggleFilter,
            A::ResetFilter {} => K::ResetFilter,
            A::ToggleHost { .. } => K::ToggleHost,
            A::SetGroupBy { .. } => K::SetGroupBy,
            A::SetSortBy { .. } => K::SetSortBy,
            A::ToggleGroup { .. } => K::ToggleGroup,
            A::AddHost { .. } => K::AddHost,
            A::RenameHost { .. } => K::RenameHost,
            A::CreateSection { .. } => K::CreateSection,
            A::RenameSection { .. } => K::RenameSection,
            A::DeleteSection { .. } => K::DeleteSection,
            A::MoveSection { .. } => K::MoveSection,
            A::ToggleSection { .. } => K::ToggleSection,
            A::MoveToSection { .. } => K::MoveToSection,
            A::BeginNewSection { .. } => K::BeginNewSection,
            A::BeginRenameSection { .. } => K::BeginRenameSection,
            A::HideHost { .. } => K::HideHost,
            A::ShowHost { .. } => K::ShowHost,
            A::ShowQuietRecords {} | A::HideQuietRecords {} => K::ShowQuietRecords,
            A::ToggleQuietRecords {} => K::ToggleQuietRecords,
            A::SetView { .. } => K::SetView,
            A::ApplyUpdate {} => K::ApplyUpdate,
            A::DismissUpdate {} => K::DismissUpdate,
            A::CopyText { .. } => K::CopyText,
            A::CopyItem { .. } | A::SelectItemText { .. } | A::ShareItem { .. } => K::ItemText,
            A::LoadEarlier {} => K::LoadEarlier,
        })
    }

    /// Why the engine cannot run this action now, as `data` (`$`) says
    /// (`$.actions.<name>`, from its guard): `None` while it can, for an
    /// action of the window alone, and for data without the entry (not
    /// an engine's). The window and `view` treat an element or a key
    /// whose action this refuses as disabled, whatever the definition's
    /// `disabled` and `when` say: a definition can narrow what the
    /// engine allows, never widen it. The guard does not depend on the
    /// action's arguments, so one answer serves every row of a list.
    ///
    /// One exception, the window's own: Back in a compact window with a
    /// session open opens the session list's drawer where the engine has
    /// no parent to go to, so it is not refused there.
    pub fn refusal(&self, data: &Value) -> Option<String> {
        if matches!(self, ActionSpec::GoBack {})
            && data["view"]["compact"] == true
            && data["session"]["open"] == true
        {
            return None;
        }
        let kind = self.engine_kind()?;
        let entry = &data["actions"][kind.name()];
        (entry["enabled"] == Value::Bool(false)).then(|| {
            entry["reason"]
                .as_str()
                .unwrap_or("not available now")
                .to_owned()
        })
    }
}

impl ActionProp {
    /// [`ActionSpec::refusal`] of a valid action (`None` for an invalid
    /// one, which runs nothing anyway).
    pub fn refusal(&self, data: &Value) -> Option<String> {
        self.spec()?.refusal(data)
    }
}

/// What a resolved action does.
#[derive(Debug, Clone, PartialEq)]
pub enum Resolved {
    /// Send it to the engine.
    Engine(Action),
    /// Carry it out in the window.
    Local(LocalAction),
    /// Nothing to do (e.g. `load_earlier` with nothing earlier).
    Nothing,
}

/// Where an action runs.
#[derive(Debug, Clone, Copy)]
pub struct Context<'a> {
    /// The data model (with `$.input`) and the template `item`, if any.
    pub scope: Scope<'a>,
    /// The engine's header of the revision the window shows: the session
    /// it shows open.
    pub header: &'a SessionHeader,
    /// The textarea that runs the action, if one does.
    pub textarea: Option<&'a str>,
}

/// The value of the argument of `spec`'s [`ActionSpec::item_default`]:
/// the text given, else the template item's key; `None` when it is left out
/// and there is no item with that key (or the action has no such
/// argument). An argument that is given but interpolates to nothing is an
/// error, not "none given": falling back to the item or the open session
/// would act on another one than meant (a confirmed Stop whose pending
/// session was dropped would kill the open session).
fn item_arg(spec: &ActionSpec, scope: Scope<'_>) -> Result<Option<String>, String> {
    let Some(d) = spec.item_default() else {
        return Ok(None);
    };
    match d.given {
        Some(t) => t
            .text(scope)
            .map(Some)
            .ok_or_else(|| format!("{}: `{}` is empty", spec.name(), d.arg)),
        None => Ok(scope.item.and_then(|i| i.get(d.key)).and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            // A transcript item's key.
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })),
    }
}

/// The session a session action names: its `session` (on `host`, else
/// `local`), else the template item's (its `id`, on its `host`, else
/// `local`); `None` when it names none. A `session` or `host` given but
/// empty is an error (see [`item_arg`]).
fn target(
    spec: &ActionSpec,
    host: &Option<Text>,
    scope: Scope<'_>,
) -> Result<Option<SessionRef>, String> {
    let given = spec.item_default().is_some_and(|d| d.given.is_some());
    let Some(id) = item_arg(spec, scope)? else {
        return Ok(None);
    };
    let host = match host {
        Some(h) if given => h
            .text(scope)
            .ok_or_else(|| format!("{}: `host` is empty", spec.name()))?,
        _ if given => "local".to_owned(),
        _ => item_host(scope).unwrap_or_else(|| "local".to_owned()),
    };
    Ok(Some(SessionRef::new(host, id)))
}

/// The template item's `host`, if it has one.
fn item_host(scope: Scope<'_>) -> Option<String> {
    scope
        .item?
        .get("host")
        .and_then(Value::as_str)
        .map(str::to_owned)
}

/// Resolves `spec` in `cx`: evaluates its bindings. Errors are messages for
/// the user.
pub fn resolve(spec: &ActionSpec, cx: Context<'_>) -> Result<Resolved, String> {
    use Resolved::{Engine, Local};
    let scope = cx.scope;
    let current = cx.header.session.as_ref();
    let text = |t: &Option<Text>| t.as_ref().and_then(|t| t.text(scope));
    // Actions on the open session name the session this window shows: the
    // engine refuses them when it has opened another one meanwhile.
    let open = || {
        current
            .cloned()
            .ok_or_else(|| format!("{}: no session is open", spec.name()))
    };
    let target_or_open = |host, missing: &str| {
        target(spec, host, scope)?
            .or_else(|| current.cloned())
            .ok_or_else(|| format!("{}: {missing}", spec.name()))
    };
    // The argument of `spec.item_default()`, which it needs.
    let from_item = |missing: &str| -> Result<String, String> {
        item_arg(spec, scope)?.ok_or_else(|| format!("{}: {missing}", spec.name()))
    };
    // A session named only by the action's own `session` (on `host`, else
    // `local`), never the item's or the open one: none without `session`
    // or with an empty one (as nothing else stands in for it, an empty one
    // cannot act on another session than meant; see [`item_arg`]).
    let given_session = |host: &Option<Text>,
                         session: &Option<Text>|
     -> Result<(Option<String>, Option<String>), String> {
        let Some(id) = session.as_ref().and_then(|s| s.text(scope)) else {
            return Ok((None, None));
        };
        let host = match host {
            Some(h) => h
                .text(scope)
                .ok_or_else(|| format!("{}: `host` is empty", spec.name()))?,
            None => "local".to_owned(),
        };
        Ok((Some(host), Some(id)))
    };
    Ok(match spec {
        ActionSpec::SendPrompt { input } => Local(LocalAction::SendPrompt {
            input: input
                .as_deref()
                .or(cx.textarea)
                .ok_or("send_prompt: no input textarea")?
                .to_owned(),
        }),
        ActionSpec::Abort {} => {
            let s = open()?;
            Engine(Action::Abort {
                host: s.host,
                id: s.id,
            })
        }
        ActionSpec::Dequeue {} => {
            let s = open()?;
            Engine(Action::Dequeue {
                host: s.host,
                id: s.id,
            })
        }
        ActionSpec::SendRpc { rpc } => {
            let rpc = path::interpolate_value(rpc, scope);
            let s = open()?;
            Engine(Action::SendRpc {
                host: s.host,
                id: s.id,
                rpc,
            })
        }
        ActionSpec::SetModel { .. } | ActionSpec::SetThinking { .. } => {
            let value = from_item("no value (needs `value` or an option item)")?;
            let s = open()?;
            Engine(match spec {
                ActionSpec::SetModel { .. } => Action::SetModel {
                    host: s.host,
                    id: s.id,
                    value,
                },
                _ => Action::SetThinking {
                    host: s.host,
                    id: s.id,
                    value,
                },
            })
        }
        ActionSpec::AnswerDialog {
            value,
            confirmed,
            cancelled,
            ..
        } => {
            let request_id = from_item("no `request_id` (needs one or a dialog item)")?;
            let answer = match (value, confirmed, cancelled) {
                (None, None, true) => Answer::Cancelled,
                (Some(v), None, false) => Answer::Value(v.raw(scope)),
                (None, Some(c), false) => Answer::Confirmed(*c),
                _ => {
                    return Err(
                        "answer_dialog: give one of `value`, `confirmed` or `cancelled`".into(),
                    );
                }
            };
            let s = open()?;
            Engine(Action::AnswerDialog {
                host: s.host,
                id: s.id,
                request_id,
                answer,
            })
        }
        ActionSpec::CancelOutbox { .. } => {
            let key = from_item("no `key` (needs one or an outbox item)")?;
            let s = open()?;
            Engine(Action::CancelOutbox {
                host: s.host,
                id: s.id,
                key,
            })
        }
        ActionSpec::OpenSession { host, .. } => {
            let s = target(spec, host, scope)?
                .ok_or("open_session: no session (needs `session` or a session item)".to_owned())?;
            Engine(Action::OpenSession {
                host: s.host,
                id: s.id,
            })
        }
        ActionSpec::OpenAdjacentSession { direction } => Engine(Action::OpenAdjacentSession {
            direction: *direction,
        }),
        // Without an open session, Back does nothing.
        ActionSpec::GoBack {} => match current {
            Some(s) => Engine(Action::GoBack {
                host: s.host.clone(),
                id: s.id.clone(),
            }),
            None => Resolved::Nothing,
        },
        ActionSpec::ShowList {} => Local(LocalAction::ShowList),
        ActionSpec::HideList {} => Local(LocalAction::HideList),
        ActionSpec::Reconnect {} => Engine(Action::Reconnect),
        ActionSpec::NewSession { host, agent } => Engine(Action::NewSession {
            host: host.text(scope).ok_or("new_session: choose a host")?,
            agent: match agent.as_ref().and_then(|a| a.text(scope)) {
                None => crate::agent::AgentId::Pi,
                Some(a) => crate::agent::AgentId::from_name(&a)
                    .ok_or_else(|| format!("new_session: unknown agent `{a}`"))?,
            },
        }),
        // A `host` given but empty is an error, not the open session's.
        ActionSpec::BeginNewSession { host } => Engine(Action::BeginNewSession {
            given: host.is_some(),
            host: match host {
                Some(h) => Some(h.text(scope).ok_or("begin_new_session: `host` is empty")?),
                None => current.map(|s| s.host.clone()),
            },
        }),
        ActionSpec::CancelNewSession {} => Engine(Action::CancelNewSession),
        ActionSpec::StopSession {
            host, confirmed, ..
        } => {
            let s = target_or_open(host, "no session is open")?;
            Engine(Action::StopSession {
                host: s.host,
                id: s.id,
                confirmed: *confirmed,
            })
        }
        ActionSpec::CancelStop {} => Engine(Action::CancelStop),
        ActionSpec::BeginRename {
            host,
            session: id,
            title,
        } => {
            let named = target(spec, host, scope)?;
            let session = named
                .clone()
                .or_else(|| current.cloned())
                .ok_or("begin_rename: no session is open")?;
            // The title of the session it names: the item's, or the open
            // session's.
            let item_title = || {
                let item = scope.item.filter(|_| id.is_none())?;
                (item.get("id").and_then(Value::as_str) == Some(session.id.as_str()))
                    .then(|| item.get("title").and_then(Value::as_str).map(str::to_owned))?
            };
            let title = match title {
                Some(t) => t.text(scope),
                None if named.is_some() => item_title(),
                None => cx.header.title.clone(),
            };
            Engine(Action::BeginRename {
                host: session.host,
                id: session.id,
                title,
            })
        }
        ActionSpec::CancelRename {} => Engine(Action::CancelRename),
        ActionSpec::BeginRenameHost { host: named, label } => {
            let host = from_item("no host (needs `host` or a host item)")?;
            let label = match label {
                Some(l) => l.text(scope),
                // The item's, when it is the host's.
                None if named.is_none() => scope
                    .item
                    .and_then(|i| i.get("custom_label"))
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                None => None,
            };
            Engine(Action::BeginRenameHost { host, label })
        }
        ActionSpec::ShowSettings {} => Engine(Action::ShowSettings),
        ActionSpec::HideSettings {} => Engine(Action::HideSettings),
        ActionSpec::MakeTextBigger {} => Engine(Action::MakeTextBigger),
        ActionSpec::MakeTextSmaller {} => Engine(Action::MakeTextSmaller),
        ActionSpec::MakeTextNormalSize {} => Engine(Action::MakeTextNormalSize),
        ActionSpec::SetFont { role, value } => Engine(Action::SetFont {
            role: *role,
            family: value.text(scope),
        }),
        ActionSpec::SetTextScale { value } => {
            let raw = value.raw(scope);
            let scale = raw
                .trim()
                .trim_end_matches('%')
                .parse::<u16>()
                .ok()
                .filter(|s| super::data::is_text_scale(*s))
                .ok_or_else(|| {
                    format!(
                        "set_text_scale: `{}` is not a text scale ({})",
                        raw.trim(),
                        super::data::TEXT_SCALES.map(|s| s.to_string()).join(", ")
                    )
                })?;
            Engine(Action::SetTextScale { scale })
        }
        ActionSpec::ApplyUpdate {} => Engine(Action::ApplyUpdate),
        ActionSpec::DismissUpdate {} => Engine(Action::DismissUpdate),
        ActionSpec::CopyText { text } => Engine(Action::CopyText {
            text: text.text(scope).ok_or("copy_text: `text` is empty")?,
        }),
        ActionSpec::CopyItem { part, .. }
        | ActionSpec::SelectItemText { part, .. }
        | ActionSpec::ShareItem { part, .. } => {
            let key = from_item("no `key` (needs one or a transcript item)")?;
            Local(LocalAction::ItemText {
                session: open()?,
                key: key
                    .trim()
                    .parse()
                    .map_err(|_| format!("{}: `{key}` is not an item's key", spec.name()))?,
                part: part.unwrap_or_default(),
                to: match spec {
                    ActionSpec::CopyItem { .. } => ItemTextUse::Copy,
                    ActionSpec::SelectItemText { .. } => ItemTextUse::Select,
                    _ => ItemTextUse::Share,
                },
            })
        }
        ActionSpec::AttachFiles { value } => Local(LocalAction::AttachFiles {
            input: value.clone(),
        }),
        ActionSpec::DismissToast { .. } => Local(LocalAction::DismissToast {
            key: from_item("no `key` (needs one or a toast item)")?,
        }),
        ActionSpec::RenameSession { host, value, .. } => {
            let s = target_or_open(host, "no session")?;
            Engine(Action::RenameSession {
                host: s.host,
                id: s.id,
                title: text(value),
            })
        }
        ActionSpec::SetFilter { field, value } => Engine(Action::SetFilter {
            field: *field,
            value: value.raw(scope),
        }),
        ActionSpec::ToggleFilter { field, value } => Engine(Action::ToggleFilter {
            field: *field,
            value: value
                .as_ref()
                .map(|v| v.raw(scope))
                .filter(|v| !v.trim().is_empty()),
        }),
        ActionSpec::ResetFilter {} => Engine(Action::ResetFilter),
        ActionSpec::ToggleHost { .. } => Engine(Action::ToggleHost {
            host: from_item("no host (needs `value` or a host item)")?,
        }),
        ActionSpec::SetGroupBy { value } => Engine(Action::SetGroupBy {
            value: value
                .eval(scope)
                .map_err(|v| format!("set_group_by: {v} is not a grouping (host, kind, parent)"))?,
        }),
        ActionSpec::SetSortBy { value } => Engine(Action::SetSortBy {
            value: value
                .eval(scope)
                .map_err(|v| format!("set_sort_by: {v} is not an order (recent, label)"))?,
        }),
        ActionSpec::ToggleGroup { .. } => {
            let group = from_item("no group (needs `value` or a group item)")?;
            Engine(Action::ToggleGroup {
                group: SessionGroup::parse(group.trim()).ok_or_else(|| {
                    format!(
                        "toggle_group: `{}` is not a group ({})",
                        group.trim(),
                        SessionGroup::NAMES
                    )
                })?,
            })
        }
        ActionSpec::AddHost { value } => Engine(Action::AddHost {
            host: value.raw(scope),
        }),
        ActionSpec::RenameHost { value, .. } => Engine(Action::RenameHost {
            host: from_item("no host (needs `host` or a host item)")?,
            label: text(value),
        }),
        ActionSpec::CreateSection {
            value,
            host,
            session,
        } => {
            let (host, id) = given_session(host, session)?;
            Engine(Action::CreateSection {
                label: value
                    .text(scope)
                    .ok_or("create_section: the name is empty")?,
                host,
                id,
            })
        }
        ActionSpec::RenameSection { value, .. } => Engine(Action::RenameSection {
            section: from_item("no section (needs `section` or a section item)")?,
            label: value
                .text(scope)
                .ok_or("rename_section: the name is empty")?,
        }),
        ActionSpec::DeleteSection { .. } => Engine(Action::DeleteSection {
            section: from_item("no section (needs `section` or a section item)")?,
        }),
        ActionSpec::MoveSection { to, .. } => Engine(Action::MoveSection {
            section: from_item("no section (needs `section` or a section item)")?,
            to: to.text(scope).ok_or("move_section: `to` is empty")?,
        }),
        ActionSpec::ToggleSection { .. } => Engine(Action::ToggleSection {
            section: from_item("no section (needs `section` or a section item)")?,
        }),
        ActionSpec::MoveToSection { host, section, .. } => {
            let s = target_or_open(host, "no session is open")?;
            Engine(Action::MoveToSection {
                host: s.host,
                id: s.id,
                section: section.text(scope).map(|s| s.trim().to_owned()),
            })
        }
        ActionSpec::BeginNewSection { host, session } => {
            let (host, id) = given_session(host, session)?;
            Engine(Action::BeginNewSection { host, id })
        }
        ActionSpec::BeginRenameSection { .. } => Engine(Action::BeginRenameSection {
            section: from_item("no section (needs `section` or a section item)")?,
        }),
        ActionSpec::HideHost { .. } => Engine(Action::HideHost {
            host: from_item("no host (needs `host` or a host item)")?,
        }),
        ActionSpec::ShowHost { .. } => Engine(Action::ShowHost {
            host: from_item("no host (needs `host` or a host item)")?,
        }),
        ActionSpec::ShowQuietRecords {} => Engine(Action::ShowQuietRecords { shown: true }),
        ActionSpec::HideQuietRecords {} => Engine(Action::ShowQuietRecords { shown: false }),
        ActionSpec::ToggleQuietRecords {} => Engine(Action::ToggleQuietRecords),
        ActionSpec::LoadEarlier {} => {
            if !cx.header.can_load_earlier {
                return Ok(Resolved::Nothing);
            }
            let s = open()?;
            Engine(Action::LoadEarlier {
                host: s.host,
                id: s.id,
            })
        }
        ActionSpec::SetView { value } => {
            let view = value
                .eval(scope)
                .map_err(|v| format!("set_view: {v} is not a view (transcript, log, screen)"))?;
            let s = open()?;
            Engine(Action::SetView {
                host: s.host,
                id: s.id,
                view,
            })
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(v: Value) -> ActionSpec {
        match ActionProp::parse(v.clone()) {
            ActionProp::Valid(s) => s,
            ActionProp::Invalid { .. } => panic!("invalid action {v}"),
        }
    }

    fn cx<'a>(scope: Scope<'a>, current: Option<&'a SessionRef>) -> Context<'a> {
        let header = SessionHeader {
            session: current.cloned(),
            title: current.map(|s| format!("title of {}", s.id)),
            ..SessionHeader::default()
        };
        Context {
            scope,
            header: Box::leak(Box::new(header)),
            textarea: None,
        }
    }

    fn engine(r: Result<Resolved, String>) -> Action {
        match r {
            Ok(Resolved::Engine(a)) => a,
            other => panic!("not an engine action: {other:?}"),
        }
    }

    #[test]
    fn the_catalog_lists_every_action_with_its_arguments() {
        assert_eq!(
            names(),
            [
                "send_prompt",
                "abort",
                "dequeue",
                "open_session",
                "open_adjacent_session",
                "go_back",
                "show_list",
                "hide_list",
                "reconnect",
                "new_session",
                "begin_new_session",
                "cancel_new_session",
                "stop_session",
                "cancel_stop",
                "begin_rename",
                "cancel_rename",
                "begin_rename_host",
                "show_settings",
                "hide_settings",
                "make_text_bigger",
                "make_text_smaller",
                "make_text_normal_size",
                "set_text_scale",
                "set_font",
                "rename_session",
                "send_rpc",
                "set_model",
                "set_thinking",
                "answer_dialog",
                "cancel_outbox",
                "set_filter",
                "toggle_filter",
                "reset_filter",
                "toggle_host",
                "set_group_by",
                "set_sort_by",
                "toggle_group",
                "add_host",
                "rename_host",
                "create_section",
                "rename_section",
                "delete_section",
                "move_section",
                "toggle_section",
                "move_to_section",
                "begin_new_section",
                "begin_rename_section",
                "hide_host",
                "show_host",
                "show_quiet_records",
                "hide_quiet_records",
                "toggle_quiet_records",
                "set_view",
                "apply_update",
                "dismiss_update",
                "dismiss_toast",
                "copy_text",
                "copy_item",
                "select_item_text",
                "share_item",
                "attach_files",
                "load_earlier",
            ]
        );
        let args = |name: &str| -> Vec<(String, bool, ArgKind)> {
            info(name)
                .unwrap()
                .args
                .iter()
                .map(|a| (a.name.clone(), a.required, a.kind.clone()))
                .collect()
        };
        assert_eq!(args("abort"), []);
        assert_eq!(args("load_earlier"), []);
        for name in ["set_model", "set_thinking"] {
            assert_eq!(args(name), [("value".into(), false, ArgKind::Text)]);
        }
        assert_eq!(
            args("cancel_outbox"),
            [("key".into(), false, ArgKind::Text)]
        );
        assert_eq!(args("go_back"), []);
        assert_eq!(args("make_text_bigger"), []);
        assert_eq!(
            args("set_font"),
            [
                (
                    "role".into(),
                    true,
                    ArgKind::Choice {
                        what: "font role".into(),
                        values: ["ui", "mono"].map(String::from).to_vec(),
                        template: false
                    }
                ),
                ("value".into(), true, ArgKind::Text),
            ]
        );
        assert_eq!(
            args("open_adjacent_session"),
            [(
                "direction".into(),
                true,
                ArgKind::Choice {
                    what: "direction".into(),
                    values: ["previous", "next"].map(String::from).to_vec(),
                    template: false
                }
            )]
        );
        assert_eq!(
            args("answer_dialog"),
            [
                ("cancelled".into(), false, ArgKind::Json),
                ("confirmed".into(), false, ArgKind::Json),
                ("request_id".into(), false, ArgKind::Text),
                ("value".into(), false, ArgKind::Text),
            ]
        );
        assert_eq!(
            args("begin_rename"),
            [
                ("host".into(), false, ArgKind::Text),
                ("session".into(), false, ArgKind::Text),
                ("title".into(), false, ArgKind::Text)
            ]
        );
        assert_eq!(
            args("send_prompt"),
            [("input".into(), false, ArgKind::Plain)]
        );
        assert_eq!(
            args("attach_files"),
            [("value".into(), true, ArgKind::Plain)]
        );
        assert_eq!(args("send_rpc"), [("rpc".into(), true, ArgKind::Json)]);
        assert_eq!(
            args("new_session"),
            [
                ("agent".into(), false, ArgKind::Text),
                ("host".into(), true, ArgKind::Text)
            ]
        );
        assert_eq!(args("show_settings"), []);
        assert_eq!(
            args("set_text_scale"),
            [("value".into(), true, ArgKind::Text)]
        );
        let fields = [
            "query",
            "hosts",
            "kinds",
            "running_only",
            "online_only",
            "active_only",
        ]
        .map(String::from);
        assert_eq!(
            args("set_filter"),
            [
                (
                    "field".into(),
                    true,
                    ArgKind::Choice {
                        what: "filter field".into(),
                        values: fields.to_vec(),
                        template: false
                    }
                ),
                ("value".into(), true, ArgKind::Text)
            ]
        );
        assert_eq!(
            args("toggle_filter")[1],
            ("value".into(), false, ArgKind::Text)
        );
        assert_eq!(
            args("set_view"),
            [(
                "value".into(),
                true,
                ArgKind::Choice {
                    what: "view".into(),
                    values: ["transcript", "log", "screen"].map(String::from).to_vec(),
                    template: true
                }
            )]
        );
        assert_eq!(
            args("set_group_by"),
            [(
                "value".into(),
                true,
                ArgKind::Choice {
                    what: "group by".into(),
                    values: ["host", "kind", "parent"].map(String::from).to_vec(),
                    template: true
                }
            )]
        );
        assert_eq!(
            args("set_sort_by"),
            [(
                "value".into(),
                true,
                ArgKind::Choice {
                    what: "sort by".into(),
                    values: ["recent", "label"].map(String::from).to_vec(),
                    template: true
                }
            )]
        );
        assert_eq!(
            args("toggle_group"),
            [("value".into(), false, ArgKind::Text)]
        );
        for a in catalog() {
            assert!(!a.description.is_empty(), "{} has no description", a.name);
            for arg in &a.args {
                assert!(!arg.description.is_empty(), "{}.{}", a.name, arg.name);
            }
        }
    }

    #[test]
    fn every_action_is_named_as_in_the_catalog() {
        for info in catalog() {
            // The required arguments, each with a value its kind takes.
            let mut v = json!({"name": info.name});
            for arg in info.args.iter().filter(|a| a.required) {
                v[&arg.name] = match &arg.kind {
                    ArgKind::Choice { values, .. } => json!(values[0]),
                    ArgKind::Json => json!({"type": "x"}),
                    ArgKind::Text | ArgKind::Plain => json!("x"),
                };
            }
            assert_eq!(spec(v).name(), info.name);
        }
    }

    #[test]
    fn names_and_objects_parse_and_bad_arguments_do_not() {
        assert_eq!(spec(json!("abort")), ActionSpec::Abort {});
        assert_eq!(spec(json!({"name": "abort"})), ActionSpec::Abort {});
        assert_eq!(
            spec(json!({"name": "set_view", "value": "{{ $.x }}"})),
            ActionSpec::SetView {
                value: Bound {
                    text: "{{ $.x }}".into(),
                    _t: PhantomData
                }
            }
        );
        for bad in [
            json!("teleport"),
            json!("go_forward"),
            json!("new_session"),
            json!({"name": "abort", "cwd": "/"}),
            json!({"name": "reset_filter", "field": "query"}),
            json!({"name": "set_filter", "field": "color", "value": "x"}),
            json!({"name": "set_view", "value": "movie"}),
            json!("open_adjacent_session"),
            json!({"name": "open_adjacent_session", "direction": "up"}),
            json!({"name": "go_back", "session": "s1"}),
            json!({"value": "x"}),
            json!(3),
        ] {
            assert!(
                matches!(ActionProp::parse(bad.clone()), ActionProp::Invalid { .. }),
                "{bad}"
            );
        }
        // Back to the same JSON (a name becomes an object).
        let a = json!({"name": "toggle_filter", "field": "kinds", "value": "deck"});
        assert_eq!(serde_json::to_value(spec(a.clone())).unwrap(), a);
        assert_eq!(
            serde_json::to_value(ActionProp::parse(json!("abort"))).unwrap(),
            json!({"name": "abort"})
        );
        assert_eq!(
            serde_json::to_value(ActionProp::parse(json!("fly"))).unwrap(),
            json!("fly")
        );
    }

    #[test]
    fn invalid_props_say_why_they_do_not_run() {
        let why = |v: Value| ActionProp::parse(v).invalid_reason();
        assert_eq!(why(json!("stop_session")), None);
        assert_eq!(
            why(json!("teleport")),
            Some("unknown action `teleport`".into())
        );
        assert_eq!(
            why(json!({"name": "teleport", "value": "x"})),
            Some("unknown action `teleport`".into())
        );
        // A known action with arguments it does not take is not "unknown".
        let r = why(json!({"name": "stop_session", "value": "red"})).unwrap();
        assert!(r.starts_with("`stop_session`: "), "{r}");
        assert!(r.contains("`value`"), "{r}");
        assert!(!r.contains("unknown action"), "{r}");
        let r = why(json!("set_filter")).unwrap();
        assert!(r.starts_with("`set_filter`: "), "{r}");
        assert!(r.contains("`field`"), "{r}");
        assert_eq!(
            why(json!({"value": 1})),
            Some("invalid action: it needs a string `name`".into())
        );
    }

    #[test]
    fn problems_beyond_the_types() {
        let p = |v: Value| -> Vec<(Option<&str>, String)> {
            spec(v)
                .problems()
                .into_iter()
                .map(|p| (p.arg, p.message))
                .collect()
        };
        assert!(p(json!({"name": "toggle_filter", "field": "kinds", "value": "deck"})).is_empty());
        assert!(
            p(json!({"name": "set_filter", "field": "kinds", "value": "{{ $.input.k }}"}))
                .is_empty()
        );
        assert_eq!(
            p(json!({"name": "toggle_filter", "field": "query", "value": "x"})),
            [(
                Some("field"),
                "`query` is text and cannot be toggled".into()
            )]
        );
        assert_eq!(
            p(json!({"name": "toggle_filter", "field": "hosts"})),
            [(None, "toggle_filter `hosts` needs a `value`".into())]
        );
        assert_eq!(
            p(json!({"name": "set_filter", "field": "kinds", "value": "deck, robot"})),
            [(Some("value"), "unknown session kind `robot`".into())]
        );
        // set_filter takes a list of kinds; toggle_filter exactly one, as
        // `Filter::toggle` reads it.
        assert!(
            p(json!({"name": "set_filter", "field": "kinds", "value": "deck,pi_rpc"})).is_empty()
        );
        for list in ["deck,pi_rpc", "deck,", " deck , robot "] {
            let toggle = json!({"name": "toggle_filter", "field": "kinds", "value": list});
            assert_eq!(
                p(toggle.clone()),
                [(
                    Some("value"),
                    format!(
                        "toggle_filter `kinds` adds or removes one kind, not the list `{}`",
                        list.trim()
                    )
                )]
            );
            let ActionSpec::ToggleFilter { field, value } = spec(toggle) else {
                unreachable!()
            };
            let mut f = crate::filter::Filter::default();
            assert!(
                f.toggle(field, value.as_ref().map(|t| t.0.as_str()))
                    .is_err()
            );
        }
        assert_eq!(
            p(json!({"name": "toggle_filter", "field": "kinds", "value": " robot "})),
            [(Some("value"), "unknown session kind `robot`".into())]
        );
        assert!(
            p(json!({"name": "toggle_filter", "field": "kinds", "value": "{{ item.kinds }}"}))
                .is_empty()
        );
        assert_eq!(
            p(json!({"name": "send_rpc", "rpc": {"x": 1}})),
            [(
                Some("rpc"),
                "send_rpc needs an `rpc` object with a string `type`".into()
            )]
        );
        assert_eq!(
            p(json!({"name": "stop_session", "host": "local"})),
            [(
                Some("host"),
                "`host` without `session` has no effect on `stop_session`".into()
            )]
        );
    }

    #[test]
    fn session_actions_use_arguments_item_or_current() {
        let data = json!({"input": {"new-host": "ts://h2", "empty": ""}});
        let item = json!({"kind": "session", "host": "ts://h1", "id": "abc"});
        let scope = Scope::new(&data);
        let in_item = scope.with_item(&item);
        let current = SessionRef::new("local", "cur");
        let open = |host: &str, id: &str| Action::OpenSession {
            host: host.into(),
            id: id.into(),
        };
        let stop = |host: &str, id: &str| Action::StopSession {
            host: host.into(),
            id: id.into(),
            confirmed: false,
        };

        assert_eq!(
            engine(resolve(&spec(json!("open_session")), cx(in_item, None))),
            open("ts://h1", "abc")
        );
        assert!(resolve(&spec(json!("open_session")), cx(scope, Some(&current))).is_err());
        assert_eq!(
            engine(resolve(
                &spec(json!({"name": "open_session", "session": "x1"})),
                cx(in_item, None)
            )),
            open("local", "x1")
        );
        assert_eq!(
            engine(resolve(
                &spec(json!("stop_session")),
                cx(in_item, Some(&current))
            )),
            stop("ts://h1", "abc")
        );
        assert_eq!(
            engine(resolve(
                &spec(json!("stop_session")),
                cx(scope, Some(&current))
            )),
            stop("local", "cur")
        );
        assert!(resolve(&spec(json!("stop_session")), cx(scope, None)).is_err());
        assert_eq!(
            engine(resolve(&spec(json!("cancel_stop")), cx(scope, None))),
            Action::CancelStop
        );

        let new = spec(json!({"name": "new_session", "host": "{{ $.input.new-host }}"}));
        assert_eq!(
            engine(resolve(&new, cx(scope, None))),
            Action::NewSession {
                host: "ts://h2".into(),
                agent: crate::agent::AgentId::Pi,
            }
        );
        let claude = spec(json!({"name": "new_session", "host": "local", "agent": "claude"}));
        assert_eq!(
            engine(resolve(&claude, cx(scope, None))),
            Action::NewSession {
                host: "local".into(),
                agent: crate::agent::AgentId::Claude,
            }
        );
        let unknown = spec(json!({"name": "new_session", "host": "local", "agent": "x"}));
        assert!(resolve(&unknown, cx(scope, None)).is_err());
        let no_host = spec(json!({"name": "new_session", "host": "{{ $.input.empty }}"}));
        assert!(resolve(&no_host, cx(scope, None)).is_err());

        // Renaming: an empty title removes it.
        let rename = |v: &str| spec(json!({"name": "rename_session", "value": v}));
        assert_eq!(
            engine(resolve(&rename(" New "), cx(in_item, Some(&current)))),
            Action::RenameSession {
                host: "ts://h1".into(),
                id: "abc".into(),
                title: Some("New".into())
            }
        );
        assert_eq!(
            engine(resolve(
                &rename("{{ $.input.empty }}"),
                cx(scope, Some(&current))
            )),
            Action::RenameSession {
                host: "local".into(),
                id: "cur".into(),
                title: None
            }
        );
        assert_eq!(
            engine(resolve(&spec(json!("toggle_host")), cx(in_item, None))),
            Action::ToggleHost {
                host: "ts://h1".into()
            }
        );
        assert!(resolve(&spec(json!("toggle_host")), cx(scope, None)).is_err());

        // A type's section: the group item's, or the one given.
        let group = json!({"kind": "group", "group": "processes"});
        assert_eq!(
            engine(resolve(
                &spec(json!("toggle_group")),
                cx(scope.with_item(&group), None)
            )),
            Action::ToggleGroup {
                group: SessionGroup::Processes
            }
        );
        assert_eq!(
            engine(resolve(
                &spec(json!({"name": "toggle_group", "value": " agents "})),
                cx(scope, None)
            )),
            Action::ToggleGroup {
                group: SessionGroup::Agents
            }
        );
        assert!(resolve(&spec(json!("toggle_group")), cx(scope, None)).is_err());
        assert!(resolve(&spec(json!("toggle_group")), cx(in_item, None)).is_err());
        assert_eq!(
            resolve(
                &spec(json!({"name": "toggle_group", "value": "{{ $.input.new-host }}"})),
                cx(scope, None)
            ),
            Err("toggle_group: `ts://h2` is not a group (agents, subagents, processes)".into())
        );

        // A `session` or `host` given but empty is an error, not the item's
        // or the open session (a dropped pending Stop must not kill the
        // open session).
        for action in [
            json!({"name": "stop_session", "session": "{{ $.missing }}"}),
            json!({"name": "open_session", "session": "{{ $.missing }}"}),
            json!({"name": "begin_rename", "session": "{{ $.missing }}"}),
            json!({"name": "rename_session", "session": "{{ $.missing }}", "value": "t"}),
        ] {
            let err = resolve(&spec(action.clone()), cx(in_item, Some(&current)))
                .expect_err(&action.to_string());
            assert!(err.contains("`session` is empty"), "{action}: {err}");
        }
        let empty_host = spec(json!({"name": "stop_session",
            "host": "{{ $.missing }}", "session": "x1"}));
        let err = resolve(&empty_host, cx(in_item, Some(&current))).expect_err("host");
        assert!(err.contains("`host` is empty"), "{err}");
    }

    /// An item's text: the item's key (a number), the part and what to do
    /// with it.
    #[test]
    fn item_text_actions_name_the_item_and_part() {
        let item = json!({"key": 1_u64 << 60 | 3});
        let current = SessionRef::new("local", "cur");
        for (name, part, want, to) in [
            (
                "copy_item",
                Some("command"),
                ItemPart::Command,
                ItemTextUse::Copy,
            ),
            ("select_item_text", None, ItemPart::All, ItemTextUse::Select),
            (
                "share_item",
                Some("reply"),
                ItemPart::Reply,
                ItemTextUse::Share,
            ),
        ] {
            let mut v = json!({"name": name});
            if let Some(p) = part {
                v["part"] = json!(p);
            }
            let s = spec(v);
            assert_eq!(s.engine_kind(), Some(ActionKind::ItemText));
            assert_eq!(
                resolve(
                    &s,
                    cx(Scope::new(&json!({})).with_item(&item), Some(&current))
                ),
                Ok(Resolved::Local(LocalAction::ItemText {
                    session: current.clone(),
                    key: 1 << 60 | 3,
                    part: want,
                    to,
                }))
            );
        }
        assert!(
            ActionProp::parse(json!({"name": "copy_item", "part": "x"}))
                .spec()
                .is_none()
        );
    }

    #[test]
    fn sheet_actions_go_to_the_engine() {
        let data = json!({});
        let scope = Scope::new(&data);
        let item = json!({"kind": "session", "host": "ts://h1", "id": "abc"});
        let current = SessionRef::new("ts://c", "cur");
        let local = |v: Value, scope, current| match resolve(&spec(v), cx(scope, current)) {
            Ok(Resolved::Local(l)) => l,
            other => panic!("not local: {other:?}"),
        };
        let engine = |v: Value, scope, current| match resolve(&spec(v), cx(scope, current)) {
            Ok(Resolved::Engine(a)) => a,
            other => panic!("not an engine action: {other:?}"),
        };
        assert_eq!(
            engine(json!("begin_new_session"), scope, Some(&current)),
            Action::BeginNewSession {
                host: Some("ts://c".into()),
                given: false,
            }
        );
        assert_eq!(
            engine(json!("begin_new_session"), scope, None),
            Action::BeginNewSession {
                host: None,
                given: false,
            }
        );
        assert_eq!(
            engine(
                json!({"name": "begin_new_session", "host": "ts://x"}),
                scope,
                None
            ),
            Action::BeginNewSession {
                host: Some("ts://x".into()),
                given: true,
            }
        );
        assert_eq!(
            engine(json!("cancel_new_session"), scope, None),
            Action::CancelNewSession
        );
        // copy_text: the interpolated text (a session row's `info`).
        let row = json!({"kind": "session", "info": "{\"host\":\"ts://m\",\"id\":\"a\"}"});
        assert_eq!(
            engine(
                json!({"name": "copy_text", "text": "{{ item.info }}"}),
                scope.with_item(&row),
                None
            ),
            Action::CopyText {
                text: r#"{"host":"ts://m","id":"a"}"#.into()
            }
        );
        // attach_files: the textarea named, as written (no session needed).
        assert_eq!(
            local(
                json!({"name": "attach_files", "value": "input"}),
                scope,
                None
            ),
            LocalAction::AttachFiles {
                input: "input".into()
            }
        );
        assert_eq!(
            engine(
                json!("begin_rename"),
                scope.with_item(&item),
                Some(&current)
            ),
            Action::BeginRename {
                host: "ts://h1".into(),
                id: "abc".into(),
                title: None
            }
        );
        // The title: the item's, the open session's, or as given.
        let titled = json!({"kind": "session", "host": "ts://h1", "id": "abc", "title": "Fix"});
        assert_eq!(
            engine(json!("begin_rename"), scope.with_item(&titled), None),
            Action::BeginRename {
                host: "ts://h1".into(),
                id: "abc".into(),
                title: Some("Fix".into())
            }
        );
        assert_eq!(
            engine(json!("begin_rename"), scope, Some(&current)),
            Action::BeginRename {
                host: current.host.clone(),
                id: current.id.clone(),
                title: Some("title of cur".into())
            }
        );
        assert_eq!(
            engine(
                json!({"name": "begin_rename", "session": "x", "title": "T"}),
                scope.with_item(&titled),
                None
            ),
            Action::BeginRename {
                host: "local".into(),
                id: "x".into(),
                title: Some("T".into())
            }
        );
        // Another session than the item: not the item's title.
        assert_eq!(
            engine(
                json!({"name": "begin_rename", "session": "x"}),
                scope.with_item(&titled),
                None
            ),
            Action::BeginRename {
                host: "local".into(),
                id: "x".into(),
                title: None
            }
        );
        assert!(resolve(&spec(json!("begin_rename")), cx(scope, None)).is_err());
        assert_eq!(
            engine(json!("cancel_rename"), scope, None),
            Action::CancelRename
        );
        // A host's: the item's host and its label, or as given.
        let host = json!({"kind": "host", "host": "ts://h1", "custom_label": "Work"});
        assert_eq!(
            engine(json!("begin_rename_host"), scope.with_item(&host), None),
            Action::BeginRenameHost {
                host: "ts://h1".into(),
                label: Some("Work".into())
            }
        );
        let plain = json!({"kind": "host", "host": "local", "custom_label": null});
        assert_eq!(
            engine(json!("begin_rename_host"), scope.with_item(&plain), None),
            Action::BeginRenameHost {
                host: "local".into(),
                label: None
            }
        );
        // Another host than the item: not the item's name.
        assert_eq!(
            engine(
                json!({"name": "begin_rename_host", "host": "ts://x"}),
                scope.with_item(&host),
                None
            ),
            Action::BeginRenameHost {
                host: "ts://x".into(),
                label: None
            }
        );
        assert!(resolve(&spec(json!("begin_rename_host")), cx(scope, Some(&current))).is_err());
        assert_eq!(
            engine(json!("apply_update"), scope, None),
            Action::ApplyUpdate
        );
        assert_eq!(
            engine(json!("dismiss_update"), scope, None),
            Action::DismissUpdate
        );
        // Settings: the sheet and the text scale, a step from the data or
        // a literal; anything but a step is refused.
        assert_eq!(
            engine(json!("show_settings"), scope, None),
            Action::ShowSettings
        );
        assert_eq!(
            engine(json!("hide_settings"), scope, None),
            Action::HideSettings
        );
        for (name, action) in [
            ("make_text_bigger", Action::MakeTextBigger),
            ("make_text_smaller", Action::MakeTextSmaller),
            ("make_text_normal_size", Action::MakeTextNormalSize),
        ] {
            assert_eq!(engine(json!(name), scope, None), action);
        }
        // A font: the family as given, empty for the system's.
        let picked = json!({"input": {"font": " Lato "}, "empty": ""});
        let p = Scope::new(&picked);
        assert_eq!(
            engine(
                json!({"name": "set_font", "role": "ui", "value": "{{ $.input.font }}"}),
                p,
                None
            ),
            Action::SetFont {
                role: FontRole::Ui,
                family: Some("Lato".into())
            }
        );
        assert_eq!(
            engine(
                json!({"name": "set_font", "role": "mono", "value": "{{ $.empty }}"}),
                p,
                None
            ),
            Action::SetFont {
                role: FontRole::Mono,
                family: None
            }
        );
        assert!(matches!(
            ActionProp::parse(json!({"name": "set_font", "role": "serif", "value": "x"})),
            ActionProp::Invalid { .. }
        ));
        let settings = json!({"app": {"sheets": {"settings": {"larger": 110, "smaller": null}}}});
        let s = Scope::new(&settings);
        assert_eq!(
            engine(
                json!({"name": "set_text_scale", "value": "{{ $.app.sheets.settings.larger }}"}),
                s,
                None
            ),
            Action::SetTextScale { scale: 110 }
        );
        assert_eq!(
            engine(
                json!({"name": "set_text_scale", "value": "150%"}),
                scope,
                None
            ),
            Action::SetTextScale { scale: 150 }
        );
        for bad in ["105", "200", "big", "{{ $.app.sheets.settings.smaller }}"] {
            let a = spec(json!({"name": "set_text_scale", "value": bad}));
            assert!(resolve(&a, cx(s, None)).is_err(), "{bad}");
        }
        // Back names the open session; without one it does nothing.
        assert_eq!(
            resolve(&spec(json!("go_back")), cx(scope, None)),
            Ok(Resolved::Nothing)
        );
        assert_eq!(
            engine(json!("go_back"), scope, Some(&current)),
            Action::GoBack {
                host: current.host.clone(),
                id: current.id.clone(),
            }
        );
    }

    #[test]
    fn adjacent_sessions_are_the_engines() {
        let data = json!({});
        let scope = Scope::new(&data);
        for (direction, d) in [("previous", Direction::Previous), ("next", Direction::Next)] {
            let a = json!({"name": "open_adjacent_session", "direction": direction});
            assert_eq!(
                engine(resolve(&spec(a), cx(scope, None))),
                Action::OpenAdjacentSession { direction: d }
            );
        }
    }

    /// An action whose argument is left out takes the template item's key
    /// that [`ActionSpec::item_default`] names (the table `ui check`
    /// checks with), and fails without it unless it takes the open
    /// session. Given but empty, the argument is an error, never the
    /// item's or the open session's.
    #[test]
    fn item_defaults_are_what_resolve_reads() {
        let data = json!({});
        let scope = Scope::new(&data);
        let current = SessionRef::new("local", "cur");
        let with = |name: &str, args: Value| {
            let mut v = json!({"name": name});
            match name {
                "answer_dialog" => v["cancelled"] = json!(true),
                "rename_section" => v["value"] = json!("Name"),
                "move_section" => v["to"] = json!("s9"),
                "move_to_section" => v["section"] = json!("s9"),
                _ => {}
            }
            for (k, a) in args.as_object().unwrap() {
                v[k] = a.clone();
            }
            ActionProp::parse(v).spec().cloned()
        };
        let mut seen = 0;
        for name in names() {
            let Some(s) = with(name, json!({})) else {
                continue;
            };
            let Some(d) = s.item_default() else {
                continue;
            };
            seen += 1;
            // The item's key, wherever the action puts it (a typed one
            // read as its type).
            let (value, read) = match name {
                "toggle_group" => ("subagents", "Subagents"),
                "copy_item" | "select_item_text" | "share_item" => ("77", "key: 77"),
                _ => ("from-item", "\"from-item\""),
            };
            let mut item = json!({});
            item[d.key] = json!(value);
            let r = resolve(&s, cx(scope.with_item(&item), Some(&current)));
            let r = format!("{:?}", r.expect(name));
            assert!(r.contains(read), "{name}: {r}");
            // Without it: the open session, or an error.
            let other = json!({"other": "x"});
            let r = resolve(&s, cx(scope.with_item(&other), Some(&current)));
            if d.or_open {
                let r = format!("{:?}", r.expect(name));
                assert!(r.contains("\"cur\""), "{name}: {r}");
            } else {
                assert!(r.is_err(), "{name}: {r:?}");
            }
            // Given but empty: an error naming it.
            let mut arg = json!({});
            arg[d.arg] = json!("{{ $.missing }}");
            let given = with(name, arg).expect(name);
            let err = resolve(&given, cx(scope.with_item(&item), Some(&current))).expect_err(name);
            assert_eq!(err, format!("{name}: `{}` is empty", d.arg));
        }
        assert_eq!(seen, 24);
        // Not an item default, but no fallback when given empty either.
        let begin = with("begin_new_session", json!({"host": "{{ $.missing }}"})).unwrap();
        assert_eq!(
            resolve(&begin, cx(scope, Some(&current))),
            Err("begin_new_session: `host` is empty".into())
        );
    }

    /// A literal of a typed argument is read trimmed, when the definition
    /// loads as when the action runs.
    #[test]
    fn bound_literals_are_trimmed() {
        let data = json!({});
        let current = SessionRef::new("local", "cur");
        let s = spec(json!({"name": "set_view", "value": " log "}));
        assert_eq!(
            engine(resolve(&s, cx(Scope::new(&data), Some(&current)))),
            Action::SetView {
                host: "local".into(),
                id: "cur".into(),
                view: View::Log
            }
        );
        assert!(
            ActionProp::parse(json!({"name": "set_view", "value": " logs "}))
                .spec()
                .is_none()
        );
    }

    /// `rename_host` names the item's host, or the one given; an empty
    /// value clears the name.
    #[test]
    fn rename_host_names_the_item_or_the_given_host() {
        let data = json!({"input": {"name": "Work Mac", "blank": ""}});
        let scope = Scope::new(&data);
        let item = json!({"kind": "host", "host": "ts://h1"});
        let rename = |v: Value, scope| engine(resolve(&spec(v), cx(scope, None)));
        assert_eq!(
            rename(
                json!({"name": "rename_host", "value": "{{ $.input.name }}"}),
                scope.with_item(&item)
            ),
            Action::RenameHost {
                host: "ts://h1".into(),
                label: Some("Work Mac".into())
            }
        );
        assert_eq!(
            rename(
                json!({"name": "rename_host", "host": "local", "value": "{{ $.input.blank }}"}),
                scope.with_item(&item)
            ),
            Action::RenameHost {
                host: "local".into(),
                label: None
            }
        );
        let err = resolve(&spec(json!("rename_host")), cx(scope, None)).unwrap_err();
        assert!(err.contains("no host"), "{err}");
    }

    /// `hide_host` and `show_host` name the item's host, or the one given.
    #[test]
    fn hide_and_show_host_name_the_item_or_the_given_host() {
        let data = json!({});
        let scope = Scope::new(&data);
        let item = json!({"kind": "host", "host": "ts://h1"});
        let act = |v: Value, scope| engine(resolve(&spec(v), cx(scope, None)));
        assert_eq!(
            act(json!("hide_host"), scope.with_item(&item)),
            Action::HideHost {
                host: "ts://h1".into()
            }
        );
        assert_eq!(
            act(
                json!({"name": "show_host", "host": "{{ item.host }}"}),
                scope.with_item(&item)
            ),
            Action::ShowHost {
                host: "ts://h1".into()
            }
        );
        assert_eq!(
            act(json!({"name": "show_host", "host": "ts://h2"}), scope),
            Action::ShowHost {
                host: "ts://h2".into()
            }
        );
        for name in ["hide_host", "show_host"] {
            let err = resolve(&spec(json!(name)), cx(scope, None)).unwrap_err();
            assert!(err.contains("no host"), "{err}");
        }
    }

    #[test]
    fn filter_and_view_actions() {
        let data = json!({"input": {"q": "abc ", "h": "ts://a", "v": "log", "bad": "movie"}});
        let scope = Scope::new(&data);
        let item = json!({"kind": "x", "k": "deck"});
        let current = SessionRef::new("local", "s");
        assert_eq!(
            engine(resolve(
                &spec(json!({"name": "set_filter", "field": "query", "value": "{{ $.input.q }}"})),
                cx(scope, None)
            )),
            Action::SetFilter {
                field: FilterField::Query,
                value: "abc ".into()
            }
        );
        assert_eq!(
            engine(resolve(
                &spec(json!({"name": "toggle_filter", "field": "kinds", "value": "{{ item.k }}"})),
                cx(scope.with_item(&item), None)
            )),
            Action::ToggleFilter {
                field: FilterField::Kinds,
                value: Some("deck".into())
            }
        );
        assert_eq!(
            engine(resolve(
                &spec(json!({"name": "toggle_filter", "field": "running_only"})),
                cx(scope, None)
            )),
            Action::ToggleFilter {
                field: FilterField::RunningOnly,
                value: None
            }
        );
        assert_eq!(
            engine(resolve(&spec(json!("reset_filter")), cx(scope, None))),
            Action::ResetFilter
        );
        let view = |v: &str| spec(json!({"name": "set_view", "value": v}));
        assert_eq!(
            engine(resolve(&view("screen"), cx(scope, Some(&current)))),
            Action::SetView {
                host: "local".into(),
                id: "s".into(),
                view: View::Screen
            }
        );
        assert_eq!(
            engine(resolve(&view("{{ $.input.v }}"), cx(scope, Some(&current)))),
            Action::SetView {
                host: "local".into(),
                id: "s".into(),
                view: View::Log
            }
        );
        assert!(resolve(&view("{{ $.input.bad }}"), cx(scope, Some(&current))).is_err());
        assert_eq!(
            resolve(&view("screen"), cx(scope, None)),
            Err("set_view: no session is open".into())
        );
        // The grouping needs no open session.
        let group_by = |v: &str| spec(json!({"name": "set_group_by", "value": v}));
        assert_eq!(
            engine(resolve(&group_by("kind"), cx(scope, None))),
            Action::SetGroupBy {
                value: GroupBy::Kind
            }
        );
        assert_eq!(
            engine(resolve(&group_by(" host "), cx(scope, None))),
            Action::SetGroupBy {
                value: GroupBy::Host
            }
        );
        assert_eq!(
            engine(resolve(&group_by("parent"), cx(scope, None))),
            Action::SetGroupBy {
                value: GroupBy::Parent
            }
        );
        assert_eq!(
            resolve(&group_by("{{ $.input.bad }}"), cx(scope, None)),
            Err("set_group_by: `movie` is not a grouping (host, kind, parent)".into())
        );
        assert!(
            ActionProp::parse(json!({"name": "set_group_by", "value": "type"}))
                .spec()
                .is_none()
        );
        assert!(
            ActionProp::parse(json!("set_group_by")).spec().is_none(),
            "`value` is required"
        );
        let sort_by = |v: &str| spec(json!({"name": "set_sort_by", "value": v}));
        assert_eq!(
            engine(resolve(&sort_by("label"), cx(scope, None))),
            Action::SetSortBy {
                value: SortBy::Label
            }
        );
        assert!(
            ActionProp::parse(json!({"name": "set_sort_by", "value": "name"}))
                .spec()
                .is_none()
        );
    }

    #[test]
    fn prompt_abort_and_rpc() {
        let data = json!({"session": {"id": "s"}});
        let scope = Scope::new(&data);
        let current = SessionRef::new("local", "s");
        assert_eq!(
            resolve(
                &spec(json!("send_prompt")),
                Context {
                    textarea: Some("composer"),
                    ..cx(scope, None)
                }
            ),
            Ok(Resolved::Local(LocalAction::SendPrompt {
                input: "composer".into()
            }))
        );
        assert_eq!(
            resolve(
                &spec(json!({"name": "send_prompt", "input": "other"})),
                Context {
                    textarea: Some("composer"),
                    ..cx(scope, None)
                }
            ),
            Ok(Resolved::Local(LocalAction::SendPrompt {
                input: "other".into()
            }))
        );
        assert!(resolve(&spec(json!("send_prompt")), cx(scope, None)).is_err());
        assert_eq!(
            engine(resolve(&spec(json!("abort")), cx(scope, Some(&current)))),
            Action::Abort {
                host: "local".into(),
                id: "s".into()
            }
        );
        assert_eq!(
            resolve(&spec(json!("abort")), cx(scope, None)),
            Err("abort: no session is open".into())
        );
        assert_eq!(
            engine(resolve(&spec(json!("dequeue")), cx(scope, Some(&current)))),
            Action::Dequeue {
                host: "local".into(),
                id: "s".into()
            }
        );
        assert_eq!(
            engine(resolve(
                &spec(json!({"name": "send_rpc", "rpc": {"type": "x", "s": "{{ $.session.id }}"}})),
                cx(scope, Some(&current))
            )),
            Action::SendRpc {
                host: "local".into(),
                id: "s".into(),
                rpc: json!({"type": "x", "s": "s"})
            }
        );
    }

    /// `answer_dialog` names the dialog of its item (a dialog, or a choice
    /// of one) and carries exactly one answer; a value is sent untrimmed.
    #[test]
    fn answer_dialog_resolves_per_answer() {
        let data = json!({"session": {"id": "s"}});
        let input = json!({"ext-text": "  two\nlines "});
        let dialog = json!({"kind": "request", "request_id": "r1"});
        let choice = json!({"request_id": "r2", "value": "Allow", "index": 0});
        let current = SessionRef::new("local", "s");
        let answer = |a: Value, item: &Value| {
            let scope = Scope::new(&data).with_input(&input).with_item(item);
            resolve(&spec(a), cx(scope, Some(&current)))
        };
        let dialog_action = |request_id: &str, answer| Action::AnswerDialog {
            host: "local".into(),
            id: "s".into(),
            request_id: request_id.into(),
            answer,
        };
        assert_eq!(
            engine(answer(
                json!({"name": "answer_dialog", "value": "{{ item.value }}"}),
                &choice
            )),
            dialog_action("r2", Answer::Value("Allow".into()))
        );
        assert_eq!(
            engine(answer(
                json!({"name": "answer_dialog", "value": "{{ $.input.ext-text }}"}),
                &dialog
            )),
            dialog_action("r1", Answer::Value("  two\nlines ".into()))
        );
        assert_eq!(
            engine(answer(
                json!({"name": "answer_dialog", "confirmed": false}),
                &dialog
            )),
            dialog_action("r1", Answer::Confirmed(false))
        );
        assert_eq!(
            engine(answer(
                json!({"name": "answer_dialog", "request_id": "r9", "cancelled": true}),
                &dialog
            )),
            dialog_action("r9", Answer::Cancelled)
        );
        // No dialog to name, and not exactly one answer.
        assert!(
            answer(
                json!({"name": "answer_dialog", "cancelled": true}),
                &json!({})
            )
            .is_err()
        );
        for bad in [
            json!({"name": "answer_dialog"}),
            json!({"name": "answer_dialog", "value": "x", "confirmed": true}),
        ] {
            assert!(answer(bad.clone(), &dialog).is_err(), "{bad}");
            assert_eq!(spec(bad).problems().len(), 1);
        }
    }

    /// `load_earlier` goes to the engine only while the header says there
    /// is earlier output to load.
    #[test]
    fn load_earlier_follows_the_header() {
        let data = json!({});
        let scope = Scope::new(&data);
        let session = SessionRef::new("local", "s");
        let header = |can_load_earlier, session: Option<&SessionRef>| SessionHeader {
            session: session.cloned(),
            can_load_earlier,
            ..SessionHeader::default()
        };
        let run = |h: &SessionHeader| {
            resolve(
                &spec(json!("load_earlier")),
                Context {
                    header: h,
                    ..cx(scope, None)
                },
            )
        };
        assert_eq!(
            engine(run(&header(true, Some(&session)))),
            Action::LoadEarlier {
                host: "local".into(),
                id: "s".into()
            }
        );
        assert_eq!(run(&header(false, Some(&session))), Ok(Resolved::Nothing));
        assert_eq!(run(&header(false, None)), Ok(Resolved::Nothing));
    }
}
