//! The transcript every agent's session shows: its items ([`Item`],
//! [`ItemBody`]), how they are keyed ([`Transcript::set_source`]) and
//! revised ([`Item::rev`]), notices, and the transcript as the data model
//! shows it ([`data`]). Agent-neutral: an agent's reducer (each
//! backend's, dispatched by [`crate::agent::AgentLine::apply`]) writes into it, and keeps what only its agent
//! has (pi's status line, extension state and queue) in the transcript's
//! agent state ([`AgentState`]), from which the backend makes the
//! `$.current` sections ([`crate::agent::AgentData`]).
//!
//! Requests the agent waits on the user for ([`ItemBody::Request`], e.g.
//! pi's extension dialogs) are items like any other here; their common
//! lifecycle (pending, expired, answered, kept) is in [`request`], and
//! what is the agent's (which records are requests, when its runs close
//! them) stays with its backend.

pub mod content;
pub mod data;
pub mod request;

use std::sync::atomic::{AtomicU64, Ordering};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use self::request::Ended;

use crate::agent::{AgentData, AgentId, AgentState};
use crate::driver::NoticeLevel;

/// Item revisions, unique in the process (across transcripts).
static NEXT_REV: AtomicU64 = AtomicU64::new(1);

pub(crate) fn next_rev() -> u64 {
    NEXT_REV.fetch_add(1, Ordering::Relaxed)
}

/// A session's transcript: its items, whether a run is active, and its
/// agent's own state.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// A run is active (between the run's start and its settling).
    pub streaming: bool,
    /// What only the transcript's agent keeps (see [`AgentState`]).
    pub(crate) agent: AgentState,
    /// What new items' keys derive from (see [`Transcript::set_source`]).
    source: u64,
    /// Items keyed from `source` so far.
    sub: u64,
}

#[derive(Debug, Clone)]
pub struct Item {
    /// Unique per transcript; used as the list key in the UI. Derived from
    /// the source of the update that created the item (see
    /// [`Transcript::set_source`]), so a transcript rebuilt from the same
    /// lines gives the same items the same keys.
    pub key: u64,
    /// Changed only by [`Transcript`]'s methods, which give the item a new
    /// [`Item::rev`] whenever they change it.
    pub body: ItemBody,
    pub(crate) rev: u64,
}

/// Items are equal when their content is; the revision is bookkeeping.
impl PartialEq for Item {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && self.body == other.body
    }
}

impl Item {
    /// Changes whenever the transcript changes the item, and is unique in
    /// the process: an item with the same key and revision as before is
    /// unchanged, so its [`Item::to_value`] can be reused.
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// What the agent's own interface does not display: a message the
    /// agent marks `display: false`, and the rows of records it does not
    /// show ([`Transcript::push_quiet`]). Drawn in gray, and left out of
    /// `$.current.items` unless the user shows them (Settings, Show
    /// Records the Agent Does Not Display). Never an unknown record.
    pub fn quiet(&self) -> bool {
        match &self.body {
            ItemBody::Raw { quiet, .. } => *quiet,
            ItemBody::Message { raw, .. } => {
                raw.get("display").and_then(Value::as_bool) == Some(false)
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ItemBody {
    User {
        text: String,
    },
    Assistant {
        blocks: Vec<Block>,
        /// Still streaming (no `message_end` yet).
        streaming: bool,
        /// Created by a `message_update` without a known `message_start`
        /// (the run was already streaming when we synced).
        placeholder: bool,
        stop_reason: Option<String>,
        error: Option<String>,
    },
    /// Any other message role (system, bashExecution, custom, ...).
    Message {
        role: String,
        text: String,
        raw: Value,
    },
    /// A tool call and its execution.
    Tool(Box<ToolItem>),
    /// A request the agent waits on the user for (`select`, `confirm`,
    /// `input`, `editor`; pi's extension dialogs), answered with
    /// `request_id` (see [`request`]).
    Request {
        request_id: String,
        method: String,
        /// Milliseconds after which the agent resolves it on its own
        /// ([`request::RequestHead::timeout`]).
        timeout: Option<u64>,
        /// The agent's request record.
        raw: Value,
        /// How it ended, once it has: how we answered (`cancelled`,
        /// `confirmed: true`, `answered: <value>`), `closed` (its run
        /// settled or the session ended, so the agent no longer waits) or
        /// `timed out`. `None` while it is pending.
        response: Option<Ended>,
        /// Asked inside a run: that run ends only once the agent no longer
        /// waits for it (pi: after its `agent_start`, before its
        /// `agent_settled`). One asked outside any run (pi: an extension
        /// command's) is not.
        in_run: bool,
        /// A request with a timeout: the latest time (milliseconds since
        /// the epoch, by the app's clock) at which the agent has resolved
        /// it on its own: its timeout, less the time known to have passed
        /// since it (`elapsed`), after the app saw it
        /// ([`Transcript::stamp_requests`]). The agent's own timestamps are
        /// never compared with the app's clock.
        expires_at: Option<u64>,
        /// The agent's time (its clock) of the first record after it that
        /// has one, and the time (milliseconds) known to have passed since
        /// it: the latest such time less the first (pi: the `timestamp`s
        /// of `message_start`s). A request whose `elapsed` reaches its
        /// timeout has timed out.
        followed_at: Option<u64>,
        elapsed: u64,
    },
    /// Records shown as they are (as JSON). Consecutive ones of the same
    /// label ([`RawHead::label`]) for the same reason are grouped:
    /// `records` holds all of them, in order.
    Raw {
        records: Vec<Value>,
        reason: String,
        /// Records the agent's interface does not show ([`Item::quiet`]).
        quiet: bool,
        /// What every record of it is headed with ([`RawHead::label`]).
        label: String,
        /// The last record's one-line preview ([`RawHead::preview`]), made
        /// when it was added, not on every data build.
        preview: String,
    },
    Text {
        text: String,
    },
    Notice {
        level: NoticeLevel,
        text: String,
        /// What it says, when the app words it: `text` is that in plain
        /// words.
        about: Option<NoticeAbout>,
        /// An info `notify` from an extension, shown as pi's status line:
        /// the next one replaces it while it is the last item.
        status: bool,
    },
}

/// What a notice of the transcript says, for the UI to word.
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum NoticeAbout {
    /// The session ended.
    Exited {
        /// How it ended, e.g. `exited` or `killed`.
        state: String,
        exit_code: Option<i64>,
    },
    /// The run was aborted.
    Aborted,
    /// The run was interrupted.
    Interrupted,
    /// The run failed.
    RunFailed { error: String },
    /// The agent refused a command.
    CommandFailed {
        /// Absent when the agent did not say which.
        command: Option<String>,
        /// Absent when the agent did not say why.
        error: Option<String>,
    },
    /// An extension set the title.
    ExtensionTitle { title: String },
    /// An extension set the text of the editor.
    ExtensionEditorText { text: String },
}

impl NoticeAbout {
    /// It in plain words: what the CLI prints, and what shows when no
    /// component words it.
    pub fn plain(&self) -> String {
        match self {
            Self::Exited { state, exit_code } => match exit_code {
                Some(c) => format!("session {state}, exit code {c}"),
                None => format!("session {state}"),
            },
            Self::Aborted => "aborted".to_owned(),
            Self::Interrupted => "interrupted".to_owned(),
            Self::RunFailed { error } => format!("the run failed: {error}"),
            Self::CommandFailed { command, error } => format!(
                "{} failed: {}",
                command.as_deref().unwrap_or("command"),
                error.as_deref().unwrap_or("unknown error")
            ),
            Self::ExtensionTitle { title } => format!("extension set the title: {title}"),
            Self::ExtensionEditorText { text } => {
                format!("extension set the editor text: {text}")
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ToolItem {
    /// Empty while unknown (a tool-call block seen mid-stream without its
    /// `toolcall_start`).
    pub tool_call_id: String,
    pub tool_name: String,
    /// Key of the assistant item and content index of the tool-call block
    /// this item was created from.
    pub block: Option<(u64, usize)>,
    /// Argument JSON text as streamed (`toolcall_delta`).
    pub args_stream: String,
    /// Final arguments (`toolcall_end`, the final message, or the execution
    /// events); `Null` while only streamed text is known. Changed only by
    /// [`ToolItem::set_args`], so what derives from them is made once
    /// per arguments ([`ArgsDerived`]).
    args: Value,
    /// What the item's data derives from `args`, made when first needed
    /// after they last changed.
    derived: ArgsCache,
    pub phase: ToolPhase,
    pub partial: Option<Value>,
    pub result: Option<Value>,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
    /// The links of the latest result (partial or final) that carried
    /// `details.links` (see [`result_links`]).
    pub links: Vec<ToolLink>,
}

impl ToolItem {
    /// A tool item without a result yet.
    pub fn new(
        tool_call_id: String,
        tool_name: String,
        block: Option<(u64, usize)>,
        args: Value,
        phase: ToolPhase,
    ) -> Self {
        Self {
            tool_call_id,
            tool_name,
            block,
            args_stream: String::new(),
            args,
            derived: ArgsCache::default(),
            phase,
            partial: None,
            result: None,
            is_error: false,
            duration_ms: None,
            links: Vec::new(),
        }
    }

    /// The final arguments (`Null` while only streamed text is known).
    pub fn args(&self) -> &Value {
        &self.args
    }

    /// Sets the final arguments; what derives from them is made again
    /// when next needed (unless they are the same).
    pub fn set_args(&mut self, args: Value) {
        if args != self.args {
            self.args = args;
            self.derived = ArgsCache::default();
        }
    }

    /// What the item's data derives from its arguments (see
    /// [`ArgsDerived`]): made once per arguments, not on every view of the
    /// item (a running tool's item changes with every partial result).
    pub(crate) fn derived(&self) -> &ArgsDerived {
        self.derived
            .0
            .get_or_init(|| std::sync::Arc::new(ArgsDerived::of(&self.args)))
    }
}

/// What a tool item's data derives from its final arguments alone: the
/// arguments as pretty JSON and an edit's diff, each capped as the data
/// shows them.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct ArgsDerived {
    /// `args` as pretty JSON, capped (empty for `Null`).
    pub(crate) args_text: String,
    /// The lines it leaves out.
    pub(crate) args_more_lines: usize,
    /// An edit's changes ([`data::edit_diff`]), capped; empty for others.
    pub(crate) diff_text: String,
    /// The lines it leaves out.
    pub(crate) diff_more_lines: usize,
    /// There is a diff.
    pub(crate) has_diff: bool,
}

impl ArgsDerived {
    fn of(args: &Value) -> Self {
        let pretty = if args.is_null() {
            String::new()
        } else {
            serde_json::to_string_pretty(args).unwrap_or_default()
        };
        let diff = data::edit_diff(args);
        let (args_text, args_more_lines) = data::cap_lines(&pretty, 200, 20_000);
        let (diff_text, diff_more_lines) = data::cap_lines(&diff, 200, 20_000);
        Self {
            args_text,
            args_more_lines,
            diff_text,
            diff_more_lines,
            has_diff: !diff.is_empty(),
        }
    }
}

/// A tool item's [`ArgsDerived`], once made. Bookkeeping: equal whatever it
/// holds (it derives from the arguments, which are compared), and shared
/// by the item's clones.
#[derive(Clone, Default)]
struct ArgsCache(std::sync::OnceLock<std::sync::Arc<ArgsDerived>>);

impl PartialEq for ArgsCache {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl std::fmt::Debug for ArgsCache {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.get().is_some() {
            "ArgsCache(made)"
        } else {
            "ArgsCache(empty)"
        })
    }
}

/// A link a tool result carries in `details.links`: `{text, url}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, JsonSchema)]
pub struct ToolLink {
    /// What to show (one line).
    pub text: String,
    /// What a click opens.
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolPhase {
    /// The assistant is streaming the arguments.
    Streaming,
    /// Arguments complete, execution not started.
    Pending,
    Running,
    Done,
    /// The run ended (abort, exit) before the tool finished or started.
    Interrupted,
}

impl ToolPhase {
    pub fn is_finished(self) -> bool {
        matches!(self, ToolPhase::Done | ToolPhase::Interrupted)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Text(String),
    Thinking(String),
    ToolCall {
        id: String,
        name: String,
        /// Streamed argument JSON text, or the final arguments serialized.
        arguments: String,
    },
    Other(Value),
}

impl Transcript {
    /// An empty transcript of the default format ([`AgentState::default`]:
    /// the one a process's transcript, which holds only notices, and no
    /// open session use); an agent's is [`Transcript::for_agent`].
    pub fn new() -> Self {
        Self::default()
    }

    /// An empty transcript of `agent`'s format.
    pub fn for_agent(agent: AgentId) -> Self {
        Self {
            agent: AgentState::new(agent),
            ..Self::default()
        }
    }

    /// The agent whose format it is in.
    pub fn agent(&self) -> AgentId {
        self.agent.agent()
    }

    /// Applies a line of the output (without its LF), parsed in the
    /// transcript's agent's format.
    pub fn apply_line(&mut self, bytes: &[u8]) {
        let line = self.agent().parse(bytes);
        line.apply(self);
    }

    /// The `$.current` sections the transcript's agent makes from its
    /// state.
    pub fn agent_data(&self) -> AgentData<'_> {
        self.agent.data()
    }

    /// `$.current.model_settings` (one of [`Self::agent_data`]).
    pub fn model_settings(&self) -> crate::agent::ModelSettingsData {
        self.agent.model_settings()
    }

    /// Keeps what `old`, the transcript this one replaces (rebuilt from
    /// the same output, more or less of it), knows from the answers to
    /// commands when this one read none (see [`AgentState::keep_status_of`]).
    pub fn keep_status_of(&mut self, old: &Transcript) {
        self.agent.keep_status_of(&old.agent);
    }

    /// Gives each item equal to an item of `old` (same key and content;
    /// a rebuild from the same lines keys them the same) `old`'s
    /// [`Item::rev`], so a rebuilt transcript publishes only the items that
    /// changed: loading earlier output rebuilds every item, and without
    /// this every row (images included) would be built and sent again.
    pub(crate) fn keep_revs_of(&mut self, old: &Transcript) {
        let old: std::collections::HashMap<u64, &Item> =
            old.items.iter().map(|i| (i.key, i)).collect();
        for item in &mut self.items {
            if let Some(o) = old.get(&item.key)
                && o.body == item.body
            {
                item.rev = o.rev;
            }
        }
    }

    /// Sets what the keys of the next new items derive from: `source`
    /// (shifted left by [`SUB_BITS`]) plus a count of the items created from
    /// it. Callers use an odd `2 * offset + 1` for the line starting at
    /// `offset`, and even numbers for updates between lines, so the same
    /// line keys its items the same in every rebuild. Without calls the keys
    /// are 0, 1, 2, ... A source must not be revisited after another one
    /// created items. A source that keyed `SUB_MASK + 1` items goes on as
    /// the next source (a deck transcript, which never sets one, keys every
    /// item from source 0 and counts on; one line never makes that many).
    pub fn set_source(&mut self, source: u64) {
        if source != self.source {
            self.source = source;
            self.sub = 0;
        }
    }

    /// The lines applied next start inside the output, where whether a run
    /// is active is not known (a read-only replay of its end). The first run
    /// boundary tells, as pi's reducer (and its `scan_dialogs`) infers
    /// it: an `agent_start`
    /// means none was, an `agent_settled` that one was, so the dialogs
    /// asked before it were that run's and close with it.
    pub fn run_state_unknown(&mut self) {
        self.agent.run_state_unknown();
    }

    /// The current key source (see [`Transcript::set_source`]).
    pub fn source(&self) -> u64 {
        self.source
    }

    pub(crate) fn push(&mut self, body: ItemBody) -> usize {
        if self.sub > SUB_MASK {
            self.source += 1;
            self.sub = 0;
        }
        let key = (self.source << SUB_BITS) | self.sub;
        self.sub += 1;
        self.items.push(Item {
            key,
            body,
            rev: next_rev(),
        });
        self.items.len() - 1
    }

    /// The item at `idx` changed (see [`Item::rev`]).
    pub(crate) fn touch(&mut self, idx: usize) {
        self.items[idx].rev = next_rev();
    }

    /// A record shown as JSON, headed with `head` (made by the agent's
    /// reducer, see [`RawHead`]), with why.
    pub(crate) fn push_raw(&mut self, record: Value, head: RawHead, reason: impl Into<String>) {
        self.push(ItemBody::Raw {
            records: vec![record],
            reason: reason.into(),
            quiet: false,
            label: head.label,
            preview: head.preview,
        });
    }

    /// A record of a type the transcript's reducer does not know: always
    /// shown.
    pub(crate) fn push_unknown(&mut self, record: Value, head: RawHead) {
        self.push_event(record, head, "unknown record type", false);
    }

    /// A record the agent's interface does not show, known to change
    /// nothing else in the transcript (e.g. pi's `turn_start`): a gray row
    /// the user can hide ([`Item::quiet`]).
    pub(crate) fn push_quiet(&mut self, record: Value, head: RawHead, why: &str) {
        self.push_event(record, head, why, true);
    }

    /// A record the transcript shows as it is (`reason` says why): every
    /// record is shown, also one that changes nothing else in the
    /// transcript (e.g. pi's `turn_start`). It joins the previous item when
    /// that holds records of the same label ([`RawHead::label`]) for the
    /// same reason.
    fn push_event(&mut self, record: Value, head: RawHead, why: &str, is_quiet: bool) {
        if let Some(Item {
            body:
                ItemBody::Raw {
                    records,
                    reason,
                    quiet,
                    label,
                    preview,
                },
            rev,
            ..
        }) = self.items.last_mut()
            && reason == why
            && *quiet == is_quiet
            && *label == head.label
        {
            *preview = head.preview;
            records.push(record);
            *rev = next_rev();
            return;
        }
        self.push(ItemBody::Raw {
            records: vec![record],
            reason: why.to_owned(),
            quiet: is_quiet,
            label: head.label,
            preview: head.preview,
        });
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push(ItemBody::Notice {
            level,
            text: text.into(),
            about: None,
            status: false,
        });
    }

    /// A notice the app words.
    pub fn push_about(&mut self, level: NoticeLevel, about: NoticeAbout) {
        self.push(ItemBody::Notice {
            level,
            text: about.plain(),
            about: Some(about),
            status: false,
        });
    }

    /// The run is over (`agent_settled`, or the session ended): nothing
    /// streams any more and unfinished tools are marked interrupted.
    pub fn settle(&mut self) {
        self.streaming = false;
        self.agent.settle();
        for item in &mut self.items {
            match &mut item.body {
                ItemBody::Tool(t) if !t.phase.is_finished() => {
                    t.phase = ToolPhase::Interrupted;
                    item.rev = next_rev();
                }
                ItemBody::Assistant { streaming, .. } if *streaming => {
                    *streaming = false;
                    item.rev = next_rev();
                }
                _ => {}
            }
        }
    }

    /// The session is gone: settle, no request waits any more, and what
    /// its agent keeps of a session that runs goes (for pi: nothing is
    /// queued any more).
    pub fn session_ended(&mut self) {
        self.settle();
        self.close_requests(|_| true);
        crate::agent::session_ended(self);
    }
}

/// The first non-empty line of `s`, trimmed, at most `max` characters
/// (`…` marks a cut or further lines).
pub fn one_line(s: &str, max: usize) -> String {
    let mut lines = s.lines().map(str::trim).filter(|l| !l.is_empty());
    let first = lines.next().unwrap_or("");
    let more = lines.next().is_some();
    let mut out: String = first.chars().take(max).collect();
    if first.chars().count() > max || more {
        out.push('…');
    }
    out
}

/// How a record shown as it is ([`ItemBody::Raw`]) is headed, as a
/// message is headed with its role: a label (consecutive records of one
/// label for one reason are grouped) and a one-line preview. The agent's
/// reducer makes it, by its own records' rules (pi heads an
/// `entry_appended` with its entry; Claude a `system` record with its
/// subtype), else with [`RawHead::of`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawHead {
    /// What the record is headed with.
    pub label: String,
    /// Its fields but `type`, as compact JSON on one line (see
    /// [`RawHead::new`]).
    pub preview: String,
}

impl RawHead {
    /// Headed with its `type` (`record` without one), previewing its own
    /// fields.
    pub fn of(record: &Value) -> Self {
        Self::new(record_type(record), record)
    }

    /// Headed with `label`, previewing `body` (the record, or the part of
    /// it that says what it is): its fields but `type`, as compact JSON,
    /// at most [`RAW_PREVIEW_CHARS`] characters (empty when there are
    /// none; a body that is not an object as it is).
    pub fn new(label: String, body: &Value) -> Self {
        Self {
            label,
            preview: raw_preview(body, RAW_PREVIEW_CHARS),
        }
    }
}

/// A record's `type`, or `record` without one.
pub fn record_type(record: &Value) -> String {
    record
        .get("type")
        .and_then(Value::as_str)
        .map_or_else(|| "record".to_owned(), str::to_owned)
}

/// The most characters of a raw row's preview ([`RawHead::preview`]).
const RAW_PREVIEW_CHARS: usize = 300;

/// A one-line preview of `body`: its fields but `type`, as compact JSON,
/// at most `max` characters. Empty when there are none.
fn raw_preview(body: &Value, max: usize) -> String {
    let Value::Object(fields) = body else {
        return one_line(&body.to_string(), max);
    };
    let mut rest = fields.clone();
    rest.remove("type");
    if rest.is_empty() {
        return String::new();
    }
    one_line(&Value::Object(rest).to_string(), max)
}

/// Bits of an item key that count the items of one key source (see
/// [`Transcript::set_source`]).
pub(crate) const SUB_BITS: u32 = 20;
pub(crate) const SUB_MASK: u64 = (1 << SUB_BITS) - 1;

/// The purpose a tool call states in its arguments: a `description`
/// string, trimmed, when it is not empty. Any tool's call can have one.
pub(crate) fn tool_description(args: &Value) -> Option<&str> {
    args.get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
}
