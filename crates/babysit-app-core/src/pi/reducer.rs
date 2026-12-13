//! Pure conversation reducer: `apply(&mut Transcript, Line)`.
//!
//! Nothing that arrives is silently dropped: records without a dedicated
//! item become [`ItemBody::Raw`], non-JSON lines become [`ItemBody::Text`].
//! Records that only change state (run lifecycle, the steering / follow-up
//! queue, extension status and widgets) update [`Transcript`] fields instead
//! of adding items.
//!
//! Tool calls: a tool item ([`ItemBody::Tool`]) is created as soon as the
//! assistant starts streaming a tool-call block (`toolcall_start`), or from
//! the final message's tool-call blocks, and is then followed by
//! `tool_execution_*` events and the `toolResult` message, all correlated by
//! `toolCallId`. The assistant message keeps its tool-call blocks too.

pub mod data;
pub mod preview;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use crate::pi::rpc::{
    AssistantEvent, Content, ContentBlock, ExtensionUiRequest, Kind, Line, Message, QueueUpdate,
    Record, ToolExecution,
};

/// Item revisions, unique in the process (across transcripts).
static NEXT_REV: AtomicU64 = AtomicU64::new(1);

fn next_rev() -> u64 {
    NEXT_REV.fetch_add(1, Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Transcript {
    pub items: Vec<Item>,
    /// A run is active (between `agent_start` and `agent_settled`).
    pub streaming: bool,
    /// Last `get_state` data.
    pub state: Option<Value>,
    /// Last `get_session_stats` data (see [`crate::pi::stats`]).
    pub session_stats: Option<Value>,
    /// What the transcript tells about the status line: the latest
    /// assistant message's `usage` (its cache hit rate is pi's `CH`), the
    /// context it used and its model (see [`crate::pi::stats`]).
    pub observed: crate::pi::stats::Observed,
    /// Extension `setStatus` / `setWidget` / `setTitle` state.
    pub extension: ExtensionState,
    /// Pending steering and follow-up messages (`queue_update`).
    pub queue: Queue,
    /// Index of the assistant message between its `message_start` (or the
    /// first `message_update` of a stream joined mid-message) and its
    /// `message_end`.
    open_assistant: Option<usize>,
    /// Index of the message of another role between its `message_start`
    /// and `message_end`. Kept apart from `open_assistant`, so a message of
    /// another role that starts while the assistant streams does not make
    /// the assistant message lose track of its item.
    in_flight: Option<usize>,
    /// What new items' keys derive from (see [`Transcript::set_source`]).
    source: u64,
    /// Items keyed from `source` so far.
    sub: u64,
    /// Whether a run was active before the first line is not known (a
    /// replay that starts inside the output, see
    /// [`Transcript::run_state_unknown`]), and no run boundary came since.
    run_unknown: bool,
}

/// What extensions set through fire-and-forget UI requests.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ExtensionState {
    /// `setStatus` texts by `statusKey`.
    pub statuses: BTreeMap<String, String>,
    /// `setWidget` lines by `widgetKey`.
    pub widgets: BTreeMap<String, Widget>,
    /// Last `setTitle`.
    pub title: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Widget {
    pub lines: Vec<String>,
    /// `widgetPlacement: "belowEditor"` (default is above the editor).
    pub below: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Queue {
    pub steering: Vec<String>,
    pub follow_up: Vec<String>,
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
    rev: u64,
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
    /// An extension dialog (`select`, `confirm`, `input`, `editor`). pi
    /// waits for an `extension_ui_response` with `request_id`.
    ExtensionDialog {
        request_id: String,
        method: String,
        raw: Value,
        /// How it ended, once it has: how we answered (`cancelled`,
        /// `confirmed: true`, `answered: <value>`), `closed` (its run
        /// settled or the session ended, so pi no longer waits) or `timed
        /// out`. `None` while it is pending.
        response: Option<String>,
        /// Asked inside a run (after its `agent_start`, before its
        /// `agent_settled`): that run settles only once pi no longer waits
        /// for it. A dialog of an extension command (which runs outside any
        /// run) is not.
        in_run: bool,
        /// A dialog with a `timeout`: the latest time (milliseconds since
        /// the epoch, by the app's clock) at which pi has resolved it on its
        /// own: its timeout, less the time known to have passed since it
        /// (`elapsed`), after the app saw it ([`Transcript::stamp_dialogs`]).
        /// pi's own timestamps are never compared with the app's clock.
        expires_at: Option<u64>,
        /// The `timestamp` of the first `message_start` after it (pi's
        /// clock), and the time (milliseconds) known to have passed since
        /// it: the latest such timestamp less the first. A dialog whose
        /// `elapsed` reaches its timeout has timed out.
        followed_at: Option<u64>,
        elapsed: u64,
    },
    /// Records shown as JSON. Consecutive unknown records of the same type
    /// are grouped: `records` holds all of them, in order.
    Raw {
        records: Vec<Value>,
        reason: String,
    },
    Text {
        text: String,
    },
    Notice {
        level: NoticeLevel,
        text: String,
        /// An info `notify` from an extension, shown as pi's status line:
        /// the next one replaces it while it is the last item.
        status: bool,
    },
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
    /// events); `Null` while only streamed text is known.
    pub args: Value,
    pub phase: ToolPhase,
    pub partial: Option<Value>,
    pub result: Option<Value>,
    pub is_error: bool,
    pub duration_ms: Option<u64>,
    /// The links of the latest result (partial or final) that carried
    /// `details.links` (see [`result_links`]).
    pub links: Vec<ToolLink>,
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

/// How serious a notice is: of a transcript (`notice` items) or of an
/// action (`$.deck.notice`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warning,
    Error,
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

/// A streamed change to a tool-call block, applied to its tool item.
struct ToolBlockChange {
    block: (u64, usize),
    id: String,
    name: String,
    delta: String,
    /// `toolcall_end`: the final arguments.
    final_args: Option<Value>,
}

impl Transcript {
    pub fn new() -> Self {
        Self::default()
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
    /// boundary tells, as [`scan_dialogs`] infers it: an `agent_start`
    /// means none was, an `agent_settled` that one was, so the dialogs
    /// asked before it were that run's and close with it.
    pub fn run_state_unknown(&mut self) {
        self.run_unknown = true;
    }

    /// The current key source (see [`Transcript::set_source`]).
    pub fn source(&self) -> u64 {
        self.source
    }

    fn push(&mut self, body: ItemBody) -> usize {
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
    fn touch(&mut self, idx: usize) {
        self.items[idx].rev = next_rev();
    }

    pub fn push_notice(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.push(ItemBody::Notice {
            level,
            text: text.into(),
            status: false,
        });
    }

    /// An info `notify`, as pi's interactive mode shows it (`showStatus`):
    /// a quiet line in the transcript that the next one replaces while
    /// nothing came after it.
    fn push_status(&mut self, message: &str) {
        if let Some(Item {
            body: ItemBody::Notice {
                text, status: true, ..
            },
            rev,
            ..
        }) = self.items.last_mut()
        {
            if text != message {
                message.clone_into(text);
                *rev = next_rev();
            }
            return;
        }
        self.push(ItemBody::Notice {
            level: NoticeLevel::Info,
            text: message.to_owned(),
            status: true,
        });
    }

    fn push_raw(&mut self, record: Value, reason: impl Into<String>) {
        self.push(ItemBody::Raw {
            records: vec![record],
            reason: reason.into(),
        });
    }

    /// Records of an unknown type join the previous item when it holds
    /// unknown records of the same type.
    fn push_unknown(&mut self, record: Value) {
        const REASON: &str = "unknown record type";
        let ty = record.get("type").cloned();
        if let Some(Item {
            body: ItemBody::Raw { records, reason },
            rev,
            ..
        }) = self.items.last_mut()
            && reason == REASON
            && records.last().and_then(|r| r.get("type")).cloned() == ty
        {
            records.push(record);
            *rev = next_rev();
            return;
        }
        self.push_raw(record, REASON);
    }

    /// Rebuilds the transcript from a `get_messages` response. Notices stay.
    pub fn reset_from_messages(&mut self, messages: &[Value]) {
        self.items
            .retain(|i| matches!(i.body, ItemBody::Notice { .. }));
        self.in_flight = None;
        self.open_assistant = None;
        self.observed = Default::default();
        for m in messages {
            let record = Record::from_value(json!({"type": "message_end", "message": m}));
            match &record.kind {
                Kind::MessageEnd(msg) => self.message_end(msg, m),
                _ => self.push_raw(m.clone(), "unparsable message"),
            }
        }
        // Tool calls without a result in the history were interrupted, except
        // those of the last assistant message while a run is still active.
        let live = if self.streaming {
            self.items
                .iter()
                .rev()
                .find(|i| matches!(i.body, ItemBody::Assistant { .. }))
                .map(|i| i.key)
        } else {
            None
        };
        for item in &mut self.items {
            if let ItemBody::Tool(t) = &mut item.body
                && !t.phase.is_finished()
                && (live.is_none() || t.block.map(|b| b.0) != live)
            {
                t.phase = ToolPhase::Interrupted;
                item.rev = next_rev();
            }
        }
    }

    pub fn set_state(&mut self, state: Value) {
        if let Some(s) = state.get("isStreaming").and_then(Value::as_bool) {
            self.streaming = s;
        }
        self.state = Some(state);
    }

    /// The run is over (`agent_settled`, or the session ended): nothing
    /// streams any more and unfinished tools are marked interrupted.
    pub fn settle(&mut self) {
        self.streaming = false;
        self.in_flight = None;
        self.open_assistant = None;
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

    /// The session is gone: settle, nothing is queued any more, and no
    /// dialog waits.
    pub fn session_ended(&mut self) {
        self.settle();
        self.queue = Queue::default();
        self.close_dialogs(|_| true);
    }

    /// The transcript is only shown, never answered in (a deck session's
    /// preview until its snapshot comes): its pending dialogs end as
    /// `closed`, so they show without answer controls. Whether pi waits
    /// for them is the synced transcript's to say.
    pub fn close_pending_dialogs(&mut self) {
        self.close_dialogs(|_| true);
    }

    /// The pending dialogs `which` selects end as `closed` (pi no longer
    /// waits for them).
    fn close_dialogs(&mut self, which: impl Fn(bool) -> bool) {
        for item in &mut self.items {
            if let ItemBody::ExtensionDialog {
                response, in_run, ..
            } = &mut item.body
                && response.is_none()
                && which(*in_run)
            {
                *response = Some("closed".to_owned());
                item.rev = next_rev();
            }
        }
    }

    /// A message started at `at` (pi's clock): the time pi's own messages
    /// show passing since a pending dialog counts towards its timeout, and
    /// one whose timeout passed that way has timed out.
    fn dialogs_followed_at(&mut self, at: u64) {
        for item in &mut self.items {
            if let ItemBody::ExtensionDialog {
                raw,
                response: response @ None,
                followed_at,
                elapsed,
                ..
            } = &mut item.body
                && let Some(timeout) = dialog_timeout(raw)
            {
                let first = *followed_at.get_or_insert(at);
                *elapsed = (*elapsed).max(at.saturating_sub(first));
                if *elapsed >= timeout {
                    *response = Some("timed out".to_owned());
                    item.rev = next_rev();
                }
            }
        }
    }

    /// The app sees the pending dialogs now (`now`, milliseconds since the
    /// epoch, the app's clock): a dialog with a `timeout` and no bound yet
    /// expires at the latest after its timeout (less the time known to
    /// have passed since it) from now. The engine calls this after applying
    /// output, so a dialog that arrives live expires when pi resolves it,
    /// whatever pi's clock says.
    pub fn stamp_dialogs(&mut self, now: u64) {
        for item in &mut self.items {
            if let ItemBody::ExtensionDialog {
                raw,
                response: None,
                expires_at: expires_at @ None,
                elapsed,
                ..
            } = &mut item.body
                && let Some(timeout) = dialog_timeout(raw)
            {
                *expires_at = Some(now.saturating_add(timeout.saturating_sub(*elapsed)));
                item.rev = next_rev();
            }
        }
    }

    /// Gives the pending dialogs without an expiry the one the same dialog
    /// (by request id) has in `old`, the transcript this one replaces,
    /// rebuilt from the same output and more: when the app saw a dialog is
    /// not in the output, so [`Transcript::stamp_dialogs`] would give it a
    /// fresh timeout from now, and one that had timed out would wait again.
    pub fn carry_dialog_stamps(&mut self, old: &Transcript) {
        let stamps = old.dialog_stamps();
        self.restore_dialog_stamps(&stamps);
    }

    /// The expiry of every dialog that has one, by request id (see
    /// [`Transcript::stamp_dialogs`]).
    pub fn dialog_stamps(&self) -> HashMap<&str, u64> {
        self.items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::ExtensionDialog {
                    request_id,
                    expires_at: Some(at),
                    ..
                } => Some((request_id.as_str(), *at)),
                _ => None,
            })
            .collect()
    }

    /// Gives the pending dialogs without an expiry the one `stamps` has
    /// for their request id: when the app first saw them, kept apart from
    /// the output they were rebuilt from (see
    /// [`Transcript::carry_dialog_stamps`]).
    pub fn restore_dialog_stamps(&mut self, stamps: &HashMap<&str, u64>) {
        for item in &mut self.items {
            if let ItemBody::ExtensionDialog {
                request_id,
                response: None,
                expires_at: expires_at @ None,
                ..
            } = &mut item.body
                && let Some(at) = stamps.get(request_id.as_str())
            {
                *expires_at = Some(*at);
                item.rev = next_rev();
            }
        }
    }

    /// Marks the pending dialogs whose timeout has passed at `now`
    /// (milliseconds since the epoch) `timed out`. Returns when the next
    /// pending one expires, if any does.
    pub fn expire_dialogs(&mut self, now: u64) -> Option<u64> {
        let mut next: Option<u64> = None;
        for item in &mut self.items {
            if let ItemBody::ExtensionDialog {
                response: response @ None,
                expires_at: Some(at),
                ..
            } = &mut item.body
            {
                if *at <= now {
                    *response = Some("timed out".to_owned());
                    item.rev = next_rev();
                } else {
                    next = Some(next.map_or(*at, |n| n.min(*at)));
                }
            }
        }
        next
    }

    /// Some dialog waits for an answer.
    pub fn has_pending_dialog(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.body, ItemBody::ExtensionDialog { response: None, .. }))
    }

    /// The dialog `request_id`: its method and whether it is pending.
    pub fn dialog(&self, request_id: &str) -> Option<(&str, bool)> {
        self.items.iter().rev().find_map(|i| match &i.body {
            ItemBody::ExtensionDialog {
                request_id: id,
                method,
                response,
                ..
            } if id == request_id => Some((method.as_str(), response.is_none())),
            _ => None,
        })
    }

    /// Adds the dialogs found open in the output before the snapshot (see
    /// [`scan_dialogs`]), or kept from an earlier visit, that the
    /// transcript does not show yet.
    pub fn add_open_dialogs(&mut self, dialogs: &[OpenDialog]) {
        for d in dialogs {
            let record = Record::from_value(d.record.clone());
            let Kind::ExtensionUiRequest(req) = &record.kind else {
                continue;
            };
            if !req.is_dialog() || self.dialog(&req.id).is_some() {
                continue;
            }
            self.push(ItemBody::ExtensionDialog {
                request_id: req.id.clone(),
                method: req.method.clone(),
                raw: d.record.clone(),
                response: None,
                in_run: d.in_run,
                expires_at: d.expires_at,
                followed_at: None,
                elapsed: d.elapsed,
            });
        }
    }

    /// The pending dialogs, to show again when the session is opened again
    /// (see [`DialogScan::restore`]).
    pub fn pending_dialogs(&self) -> Vec<OpenDialog> {
        self.items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::ExtensionDialog {
                    raw,
                    response: None,
                    in_run,
                    expires_at,
                    elapsed,
                    ..
                } => Some(OpenDialog {
                    record: raw.clone(),
                    in_run: *in_run,
                    elapsed: *elapsed,
                    expires_at: *expires_at,
                }),
                _ => None,
            })
            .collect()
    }

    /// Records that we answered an extension dialog. Returns false when no
    /// such dialog is shown.
    pub fn extension_ui_responded(&mut self, request_id: &str, response: &Value) -> bool {
        let how = if response.get("cancelled").and_then(Value::as_bool) == Some(true) {
            "cancelled".to_owned()
        } else if let Some(c) = response.get("confirmed").and_then(Value::as_bool) {
            format!("confirmed: {c}")
        } else if let Some(v) = response.get("value") {
            format!(
                "answered: {}",
                v.as_str().map_or_else(|| v.to_string(), str::to_owned)
            )
        } else {
            "answered".to_owned()
        };
        for item in self.items.iter_mut().rev() {
            if let ItemBody::ExtensionDialog {
                request_id: id,
                response,
                ..
            } = &mut item.body
                && id == request_id
            {
                *response = Some(how);
                item.rev = next_rev();
                return true;
            }
        }
        false
    }

    fn message_start(&mut self, msg: &Message, raw: &Value) {
        let body = message_body(msg, raw, true);
        if msg.role != "assistant" {
            let idx = self.push(body);
            self.in_flight = Some(idx);
            return;
        }
        if let Some(i) = self.open_assistant {
            if let ItemBody::Assistant {
                placeholder: placeholder @ true,
                ..
            } = &mut self.items[i].body
            {
                // Its updates came first: the placeholder is this message.
                *placeholder = false;
                self.touch(i);
                return;
            }
            // The previous assistant message never ended: it streams no
            // more.
            self.stop_streaming(i);
        }
        let idx = self.push(body);
        self.open_assistant = Some(idx);
    }

    /// The assistant item at `idx` no longer streams.
    fn stop_streaming(&mut self, idx: usize) {
        if let ItemBody::Assistant { streaming, .. } = &mut self.items[idx].body
            && *streaming
        {
            *streaming = false;
            self.touch(idx);
        }
    }

    fn message_end(&mut self, msg: &Message, raw: &Value) {
        match msg.role.as_str() {
            "assistant" => self.observed.assistant(raw),
            // The first message after a compaction (a `get_messages`
            // snapshot).
            "compactionSummary" => self.observed.compacted(),
            _ => {}
        }
        if msg.role == "toolResult"
            && let Some(id) = raw.get("toolCallId").and_then(Value::as_str)
        {
            let tool_name = raw.get("toolName").and_then(Value::as_str).unwrap_or("");
            let result = json!({"content": raw.get("content").cloned().unwrap_or(Value::Null),
                "details": raw.get("details").cloned().unwrap_or(Value::Null)});
            let is_error = raw.get("isError").and_then(Value::as_bool).unwrap_or(false);
            let t = self.tool_mut(id, tool_name, None);
            if let Some(links) = result_links(&result) {
                t.links = links;
            }
            if t.result.is_none() {
                t.result = Some(result);
                t.is_error = is_error;
            }
            t.phase = ToolPhase::Done;
            return;
        }
        let body = message_body(msg, raw, false);
        // The open item of this role is this message (for an assistant
        // message synced mid-run, its placeholder). A message of another
        // role that is open stays open.
        let target = if msg.role == "assistant" {
            self.open_assistant.take()
        } else {
            match self.in_flight {
                Some(i) if item_role(&self.items[i].body) == Some(msg.role.as_str()) => {
                    self.in_flight.take()
                }
                _ => None,
            }
        };
        let idx = match target {
            Some(i) => {
                self.items[i].body = body;
                self.touch(i);
                i
            }
            None => self.push(body),
        };
        if msg.role == "assistant"
            && let Content::Blocks(blocks) = &msg.content
        {
            let akey = self.items[idx].key;
            for (ci, b) in blocks.iter().enumerate() {
                if let ContentBlock::ToolCall {
                    id,
                    name,
                    arguments,
                } = b
                {
                    let t = self.tool_mut(id, name, Some((akey, ci)));
                    t.tool_call_id = id.clone();
                    t.tool_name = name.clone();
                    t.block = Some((akey, ci));
                    t.args = arguments.clone();
                    if t.phase == ToolPhase::Streaming {
                        t.phase = ToolPhase::Pending;
                    }
                }
            }
        }
    }

    /// The assistant message currently streaming, creating a placeholder if
    /// the run was already streaming when we synced.
    fn streaming_assistant(&mut self) -> usize {
        if let Some(i) = self.open_assistant {
            return i;
        }
        let idx = self.push(ItemBody::Assistant {
            blocks: Vec::new(),
            streaming: true,
            placeholder: true,
            stop_reason: None,
            error: None,
        });
        self.open_assistant = Some(idx);
        idx
    }

    fn message_update(&mut self, ev: &AssistantEvent) {
        let idx = self.streaming_assistant();
        self.touch(idx);
        let akey = self.items[idx].key;
        let ItemBody::Assistant { blocks, .. } = &mut self.items[idx].body else {
            unreachable!()
        };
        let Some(ci) = ev.content_index else {
            return; // start / done / error carry no block data
        };
        let delta = ev.delta.as_deref().unwrap_or("");
        let content = ev.content.as_ref().and_then(Value::as_str);
        let ensure = |blocks: &mut Vec<Block>, make: Block| {
            while blocks.len() <= ci {
                blocks.push(Block::Text(String::new()));
            }
            let same = std::mem::discriminant(&blocks[ci]) == std::mem::discriminant(&make);
            if !same {
                blocks[ci] = make;
            }
        };
        let mut tool_change = None;
        match ev.kind.as_str() {
            "text_start" | "text_delta" | "text_end" => {
                ensure(blocks, Block::Text(String::new()));
                if let Block::Text(t) = &mut blocks[ci] {
                    match content {
                        Some(c) if ev.kind == "text_end" => *t = c.to_owned(),
                        _ => t.push_str(delta),
                    }
                }
            }
            "thinking_start" | "thinking_delta" | "thinking_end" => {
                ensure(blocks, Block::Thinking(String::new()));
                if let Block::Thinking(t) = &mut blocks[ci] {
                    match content {
                        Some(c) if ev.kind == "thinking_end" => *t = c.to_owned(),
                        _ => t.push_str(delta),
                    }
                }
            }
            "toolcall_start" | "toolcall_delta" | "toolcall_end" => {
                ensure(
                    blocks,
                    Block::ToolCall {
                        id: String::new(),
                        name: String::new(),
                        arguments: String::new(),
                    },
                );
                if let Block::ToolCall {
                    id,
                    name,
                    arguments,
                } = &mut blocks[ci]
                {
                    if let Some(v) = &ev.id {
                        *id = v.clone();
                    }
                    if let Some(v) = &ev.tool_name {
                        *name = v.clone();
                    }
                    let mut final_args = None;
                    match &ev.tool_call {
                        Some(tc) if ev.kind == "toolcall_end" => {
                            if let ContentBlock::ToolCall {
                                id: i,
                                name: n,
                                arguments: a,
                            } = ContentBlock::from_value(tc.clone())
                            {
                                *id = i;
                                *name = n;
                                *arguments = a.to_string();
                                final_args = Some(a);
                            }
                        }
                        _ => arguments.push_str(delta),
                    }
                    tool_change = Some(ToolBlockChange {
                        block: (akey, ci),
                        id: id.clone(),
                        name: name.clone(),
                        delta: if final_args.is_none() {
                            delta.to_owned()
                        } else {
                            String::new()
                        },
                        final_args,
                    });
                }
            }
            _ => {}
        }
        if let Some(c) = tool_change {
            let t = self.tool_mut(&c.id, &c.name, Some(c.block));
            t.block = Some(c.block);
            if !c.id.is_empty() {
                t.tool_call_id = c.id;
            }
            if !c.name.is_empty() {
                t.tool_name = c.name;
            }
            match c.final_args {
                Some(args) => {
                    t.args = args;
                    if t.phase == ToolPhase::Streaming {
                        t.phase = ToolPhase::Pending;
                    }
                }
                None => t.args_stream.push_str(&c.delta),
            }
        }
    }

    /// The tool item for `id` (or for the tool-call `block`), created when
    /// there is none yet.
    fn tool_mut(
        &mut self,
        id: &str,
        tool_name: &str,
        block: Option<(u64, usize)>,
    ) -> &mut ToolItem {
        let found = self.items.iter().rposition(|i| match &i.body {
            ItemBody::Tool(t) => {
                (!id.is_empty() && t.tool_call_id == id) || (block.is_some() && t.block == block)
            }
            _ => false,
        });
        let idx = match found {
            Some(i) => i,
            None => self.push(ItemBody::Tool(Box::new(ToolItem {
                tool_call_id: id.to_owned(),
                tool_name: tool_name.to_owned(),
                block,
                args_stream: String::new(),
                args: Value::Null,
                phase: ToolPhase::Streaming,
                partial: None,
                result: None,
                is_error: false,
                duration_ms: None,
                links: Vec::new(),
            }))),
        };
        // Callers change what they get.
        self.touch(idx);
        match &mut self.items[idx].body {
            ItemBody::Tool(t) => t,
            _ => unreachable!(),
        }
    }

    fn tool_event(&mut self, x: &ToolExecution, phase: ExecPhase) {
        let t = self.tool_mut(&x.tool_call_id, x.tool_name.as_deref().unwrap_or(""), None);
        if t.tool_name.is_empty()
            && let Some(n) = &x.tool_name
        {
            t.tool_name = n.clone();
        }
        if let Some(a) = &x.args
            && !a.is_null()
        {
            t.args = a.clone();
        }
        let result = match phase {
            ExecPhase::Start => {
                t.phase = ToolPhase::Running;
                None
            }
            ExecPhase::Update => {
                t.phase = ToolPhase::Running;
                t.partial = x.partial_result.clone();
                t.partial.as_ref()
            }
            ExecPhase::End => {
                t.result = x.result.clone();
                t.is_error = x.is_error.unwrap_or(false);
                t.duration_ms = x.duration_ms;
                t.phase = ToolPhase::Done;
                t.result.as_ref()
            }
        };
        if let Some(links) = result.and_then(result_links) {
            t.links = links;
        }
    }

    fn extension_ui(&mut self, req: &ExtensionUiRequest, raw: &Value) {
        let s = |k: &str| req.str(k);
        match req.method.as_str() {
            // pi's interactive mode shows warnings and errors in the
            // transcript, and info as a status line there that the next
            // info replaces while nothing came after it.
            "notify" => match s("notifyType") {
                Some("error") => {
                    self.push_notice(NoticeLevel::Error, s("message").unwrap_or_default())
                }
                Some("warning") => {
                    self.push_notice(NoticeLevel::Warning, s("message").unwrap_or_default())
                }
                _ => self.push_status(s("message").unwrap_or_default()),
            },
            "setStatus" => {
                let key = s("statusKey").unwrap_or("").to_owned();
                match s("statusText") {
                    Some(text) => {
                        self.extension.statuses.insert(key, text.to_owned());
                    }
                    None => {
                        self.extension.statuses.remove(&key);
                    }
                }
            }
            "setWidget" => {
                let key = s("widgetKey").unwrap_or("").to_owned();
                match req.extra.get("widgetLines").and_then(Value::as_array) {
                    Some(lines) => {
                        let lines = lines
                            .iter()
                            .map(|l| l.as_str().map_or_else(|| l.to_string(), str::to_owned))
                            .collect();
                        let below = s("widgetPlacement") == Some("belowEditor");
                        self.extension.widgets.insert(key, Widget { lines, below });
                    }
                    None => {
                        self.extension.widgets.remove(&key);
                    }
                }
            }
            "setTitle" => {
                let title = s("title").unwrap_or_default().to_owned();
                self.push_notice(
                    NoticeLevel::Info,
                    format!("extension set the title: {title}"),
                );
                self.extension.title = Some(title);
            }
            "set_editor_text" => {
                self.push_notice(
                    NoticeLevel::Info,
                    format!(
                        "extension set the editor text: {}",
                        s("text").unwrap_or_default()
                    ),
                );
            }
            _ if req.is_dialog() => {
                self.push(ItemBody::ExtensionDialog {
                    request_id: req.id.clone(),
                    method: req.method.clone(),
                    raw: raw.clone(),
                    response: None,
                    in_run: self.streaming,
                    expires_at: None,
                    followed_at: None,
                    elapsed: 0,
                });
            }
            _ => self.push_raw(raw.clone(), "unknown extension UI method"),
        }
    }

    fn queue_update(&mut self, q: &QueueUpdate) {
        self.queue = Queue {
            steering: q.steering.clone(),
            follow_up: q.follow_up.clone(),
        };
    }
}

enum ExecPhase {
    Start,
    Update,
    End,
}

fn item_role(body: &ItemBody) -> Option<&str> {
    match body {
        ItemBody::User { .. } => Some("user"),
        ItemBody::Assistant { .. } => Some("assistant"),
        ItemBody::Message { role, .. } => Some(role),
        _ => None,
    }
}

fn message_body(msg: &Message, raw: &Value, streaming: bool) -> ItemBody {
    match msg.role.as_str() {
        "user" => ItemBody::User {
            text: msg.content.text(),
        },
        "assistant" => {
            let blocks = match &msg.content {
                Content::Empty => Vec::new(),
                Content::Text(t) => vec![Block::Text(t.clone())],
                Content::Blocks(b) => b
                    .iter()
                    .map(|b| match b {
                        ContentBlock::Text { text } => Block::Text(text.clone()),
                        ContentBlock::Thinking { thinking } => Block::Thinking(thinking.clone()),
                        ContentBlock::ToolCall {
                            id,
                            name,
                            arguments,
                        } => Block::ToolCall {
                            id: id.clone(),
                            name: name.clone(),
                            arguments: arguments.to_string(),
                        },
                        ContentBlock::Image { .. } | ContentBlock::Other(_) => {
                            Block::Other(block_value(b))
                        }
                    })
                    .collect(),
            };
            ItemBody::Assistant {
                blocks,
                streaming,
                placeholder: false,
                stop_reason: msg.stop_reason().map(str::to_owned),
                error: msg.error_message().map(str::to_owned),
            }
        }
        role => ItemBody::Message {
            role: role.to_owned(),
            text: msg.content.text(),
            raw: raw.clone(),
        },
    }
}

fn block_value(b: &ContentBlock) -> Value {
    match b {
        ContentBlock::Image { mime_type } => json!({"type": "image", "mimeType": mime_type}),
        ContentBlock::Other(v) => v.clone(),
        _ => Value::Null,
    }
}

/// Applies one line to the transcript.
pub fn apply(t: &mut Transcript, line: &Line) {
    let record = match line {
        Line::Text(text) => {
            t.push(ItemBody::Text { text: text.clone() });
            return;
        }
        Line::Json(r) => r,
    };
    match &record.kind {
        Kind::Response(r) => {
            if r.command.as_deref() == Some("get_session_stats") {
                // A pi without the command: no status line (and no
                // notice after every turn).
                t.session_stats = r.data.clone().filter(|d| r.success && d.is_object());
            } else if !r.success {
                t.push_notice(
                    NoticeLevel::Error,
                    format!(
                        "{} failed: {}",
                        r.command.as_deref().unwrap_or("command"),
                        r.error.as_deref().unwrap_or("unknown error")
                    ),
                );
            } else if r.command.as_deref() == Some("get_state")
                && let Some(d) = &r.data
            {
                t.set_state(d.clone());
            }
        }
        Kind::AgentStart => {
            t.streaming = true;
            t.run_unknown = false;
        }
        Kind::AgentSettled { aborted } => {
            // pi settles a run once nothing of it waits, its extensions'
            // dialogs included: a dialog of this run still pending here was
            // answered elsewhere, timed out or was aborted. Dialogs asked
            // outside it (an extension command's) may still wait. The first
            // boundary of a transcript that started inside the output was
            // a run's end: every dialog before it was that run's.
            let all = std::mem::take(&mut t.run_unknown);
            t.settle();
            t.close_dialogs(|in_run| in_run || all);
            if *aborted {
                t.push_notice(NoticeLevel::Info, "aborted");
            }
        }
        Kind::AgentEnd | Kind::TurnStart | Kind::TurnEnd => {}
        Kind::MessageStart(m) => {
            // A message starts when pi sends it: its time follows every
            // dialog before it.
            if let Some(at) = message_time(&record.raw) {
                t.dialogs_followed_at(at);
            }
            if m.role == "toolResult" {
                return; // shown through its tool item
            }
            t.message_start(m, &record.raw["message"]);
        }
        Kind::MessageUpdate(ev) => t.message_update(ev),
        Kind::MessageEnd(m) => t.message_end(m, &record.raw["message"]),
        Kind::ToolExecutionStart(x) => t.tool_event(x, ExecPhase::Start),
        Kind::ToolExecutionUpdate(x) => t.tool_event(x, ExecPhase::Update),
        Kind::ToolExecutionEnd(x) => t.tool_event(x, ExecPhase::End),
        Kind::ExtensionUiRequest(req) => t.extension_ui(req, &record.raw),
        Kind::QueueUpdate(q) => t.queue_update(q),
        Kind::Unknown => {
            if is_compaction(&record.raw) {
                t.observed.compacted();
            }
            t.push_unknown(record.raw.clone())
        }
        Kind::Malformed { error } => {
            t.push_raw(record.raw.clone(), format!("could not parse: {error}"))
        }
    }
}

/// The `timeout` of a dialog's `extension_ui_request` (`raw`), in
/// milliseconds: pi resolves the dialog on its own (with its default) once
/// it has passed.
fn dialog_timeout(raw: &Value) -> Option<u64> {
    raw.get("timeout")
        .and_then(Value::as_u64)
        .filter(|t| *t > 0)
}

/// The `timestamp` (milliseconds since the epoch) of a `message_start`'s
/// message.
fn message_time(raw: &Value) -> Option<u64> {
    raw.get("message")?.get("timestamp")?.as_u64()
}

/// A dialog request which may still wait for its answer: found in the
/// output before a snapshot (see [`scan_dialogs`]), or kept by the engine
/// from an earlier visit ([`Transcript::pending_dialogs`]).
#[derive(Debug, Clone, PartialEq)]
pub struct OpenDialog {
    /// The `extension_ui_request` record.
    pub record: Value,
    /// See [`ItemBody::ExtensionDialog`]'s `in_run`.
    pub in_run: bool,
    /// See [`ItemBody::ExtensionDialog`]'s `elapsed`.
    pub elapsed: u64,
    /// See [`ItemBody::ExtensionDialog`]'s `expires_at` (the app's clock;
    /// `None` until the app saw it).
    pub expires_at: Option<u64>,
}

impl OpenDialog {
    /// The request id.
    pub fn id(&self) -> &str {
        self.record.get("id").and_then(Value::as_str).unwrap_or("")
    }
}

/// What some output (the end of the output before a snapshot, through to
/// when it is reported) says about dialogs.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct DialogScan {
    /// The dialogs it leaves open.
    pub open: Vec<OpenDialog>,
    /// The ids of every dialog asked in it, open or not.
    pub asked: HashSet<String>,
    /// A run settled in it.
    pub settled: bool,
}

impl DialogScan {
    /// Adds `kept`, dialogs left pending in an earlier visit of the
    /// session, before the open ones, unless this output decides them
    /// (one it asked is open only when it says so) or closes them: they
    /// were asked before any of it, so a run settling in it is theirs
    /// when they were asked in a run.
    pub fn restore(&mut self, kept: Vec<OpenDialog>) {
        let mut earlier = Vec::new();
        for d in kept {
            if !self.asked.contains(d.id()) {
                if !(d.in_run && self.settled) {
                    earlier.push(d);
                }
            } else if let Some(open) = self.open.iter_mut().find(|o| o.id() == d.id()) {
                // The app's own bound, from when it first saw it, holds.
                open.expires_at = open.expires_at.or(d.expires_at);
            }
        }
        self.open.splice(0..0, earlier);
    }
}

/// What of `line` decides which dialogs [`scan_dialogs`] leaves open: a
/// dialog request, `agent_start`, `agent_settled`, or a `message_start`
/// with its time (its message left out). `None` for any other line.
pub fn dialog_mark(line: &Line) -> Option<Line> {
    let Line::Json(r) = line else { return None };
    match &r.kind {
        Kind::ExtensionUiRequest(req) if req.is_dialog() => Some(line.clone()),
        Kind::AgentStart | Kind::AgentSettled { .. } => Some(line.clone()),
        Kind::MessageStart(_) => {
            let at = message_time(&r.raw)?;
            let v = json!({"type": "message_start",
                "message": {"role": "mark", "content": "", "timestamp": at}});
            Some(Line::parse(v.to_string().as_bytes()))
        }
        _ => None,
    }
}

/// What `lines` (output in order, e.g. the end of the output before a
/// snapshot) say about dialogs, by the transcript's own rules: a dialog
/// asked inside a run (after its `agent_start`) was resolved once that run
/// settles (pi settles a run only once nothing of it waits), and one with
/// a `timeout` has timed out once pi's messages show that much time passing
/// after it. A dialog asked outside a run (an extension command's) stays
/// open: pi does not say when another client answered it.
///
/// `streaming`: whether a run is active at the end of `lines` (pi's
/// `isStreaming`). Whether the first lines are inside a run is known from
/// the first `agent_start` (no) or `agent_settled` (yes) in them, or, with
/// neither, from `streaming`.
pub fn scan_dialogs<'a>(lines: impl IntoIterator<Item = &'a Line>, streaming: bool) -> DialogScan {
    let marks: Vec<Line> = lines.into_iter().filter_map(dialog_mark).collect();
    let mut t = Transcript::new();
    t.streaming = marks
        .iter()
        .find_map(|m| match m {
            Line::Json(r) => match r.kind {
                Kind::AgentStart => Some(false),
                Kind::AgentSettled { .. } => Some(true),
                _ => None,
            },
            Line::Text(_) => None,
        })
        .unwrap_or(streaming);
    let mut scan = DialogScan::default();
    for mark in &marks {
        if let Line::Json(r) = mark {
            match &r.kind {
                Kind::ExtensionUiRequest(req) => {
                    scan.asked.insert(req.id.clone());
                }
                Kind::AgentSettled { .. } => scan.settled = true,
                _ => {}
            }
        }
        apply(&mut t, mark);
    }
    scan.open = t.pending_dialogs();
    scan
}

/// A `compaction_end` event of a compaction that happened (not aborted,
/// with a result).
fn is_compaction(raw: &Value) -> bool {
    raw.get("type").and_then(Value::as_str) == Some("compaction_end")
        && raw.get("aborted").and_then(Value::as_bool) != Some(true)
        && raw.get("result").is_some_and(Value::is_object)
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

/// Bits of an item key that count the items of one key source (see
/// [`Transcript::set_source`]).
const SUB_BITS: u32 = 20;
const SUB_MASK: u64 = (1 << SUB_BITS) - 1;

/// The purpose a tool call states in its arguments: a `description`
/// string, trimmed, when it is not empty. Any tool's call can have one.
fn tool_description(args: &Value) -> Option<&str> {
    args.get("description")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
}

/// The links a tool result (partial or final) carries: its
/// `details.links`, an array of `{text, url}`. Entries without a non-empty
/// string `text` and `url` are left out; texts are made one line. `None`
/// when the result carries no `details.links` array (it keeps the links
/// an earlier result gave).
fn result_links(result: &Value) -> Option<Vec<ToolLink>> {
    let links = result.get("details")?.get("links")?.as_array()?;
    Some(
        links
            .iter()
            .filter_map(|l| {
                let text = l.get("text")?.as_str()?;
                let text = text.replace(['\r', '\n', '\t'], " ");
                let text = text.trim();
                let url = l.get("url")?.as_str()?.trim();
                (!text.is_empty() && !url.is_empty()).then(|| ToolLink {
                    text: text.to_owned(),
                    url: url.to_owned(),
                })
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests;
