//! Pure conversation reducer: `apply(&mut Transcript, Line)`.
//!
//! Nothing that arrives is silently dropped: records without a dedicated
//! item become [`ItemBody::Raw`], non-JSON lines become [`ItemBody::Text`].
//! Records that only change state (run lifecycle, the steering / follow-up
//! queue, extension status and widgets) update the transcript's run state
//! and its pi state ([`crate::pi::state::PiState`]) instead of adding
//! items. The transcript ([`crate::transcript`]) is the common model; what
//! is pi's here is how its lines change it.
//!
//! Extension dialogs become the transcript's requests
//! ([`ItemBody::Request`], whose common lifecycle is
//! [`crate::transcript::request`]); what is pi's stays here: which records
//! are dialogs ([`request_head`]), that they close when their run settles,
//! that pi's message times count towards their timeouts, and which ones
//! output before a session's window leaves open ([`scan_dialogs`],
//! [`RequestScan`]).
//!
//! Tool calls: a tool item ([`ItemBody::Tool`]) is created as soon as the
//! assistant starts streaming a tool-call block (`toolcall_start`), or from
//! the final message's tool-call blocks, and is then followed by
//! `tool_execution_*` events and the `toolResult` message, all correlated by
//! `toolCallId`. The assistant message keeps its tool-call blocks too.

use crate::agent::request::RequestScan;

use serde_json::{Value, json};

use crate::driver::NoticeLevel;
use crate::pi::rpc::{
    AssistantEvent, Content, ExtensionUiRequest, Kind, Line, Message, QueueUpdate, Record,
    ToolExecution, is_compaction,
};
use crate::pi::state::{PiModel, Queue, Widget};
use crate::transcript::content::ContentBlock;
use crate::transcript::request::{Ended, RequestHead};
use crate::transcript::{
    Block, Item, ItemBody, NoticeAbout, RawHead, ToolItem, ToolLink, ToolPhase, Transcript,
    next_rev, record_type,
};

/// How far past an assistant message's blocks a `message_update`'s
/// `contentIndex` may be (pi streams blocks in order, so it is at most the
/// next one; a transcript that joined mid-message may lack a few).
const MAX_CONTENT_INDEX_AHEAD: usize = 64;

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
            about: None,
            status: true,
        });
    }

    /// pi's state (a `get_state` answer). pi turns `isStreaming` off just
    /// before it settles a run, so a state that is not streaming while the
    /// transcript is settles the run here as its `agent_settled` would
    /// (one the transcript did not read, e.g. in output it skipped).
    pub fn set_state(&mut self, state: Value) {
        if let Some(s) = state.get("isStreaming").and_then(Value::as_bool) {
            if self.streaming && !s {
                self.run_settled();
            }
            self.streaming = s;
        }
        let pi = self.pi_mut();
        let before = pi.model_value();
        pi.state = Some(state);
        pi.model_changed_from(before);
    }

    /// pi switched to `model` (a successful `set_model`'s answer): the
    /// state has it until the next `get_state`.
    fn set_model(&mut self, model: &Value) {
        let pi = self.pi_mut();
        let before = pi.model_value();
        let Some(Value::Object(state)) = pi.state.as_mut() else {
            return;
        };
        state.insert("model".to_owned(), model.clone());
        pi.model_changed_from(before);
    }

    /// pi reported its thinking level (`thinking_level_changed`): the state
    /// has it until the next `get_state`.
    fn set_thinking_level(&mut self, level: &str) {
        if let Some(Value::Object(state)) = self.pi_mut().state.as_mut() {
            state.insert("thinkingLevel".to_owned(), Value::String(level.to_owned()));
        }
    }

    /// The run settled (`agent_settled`, or pi's state says it no longer
    /// streams): nothing of it streams or runs any more, and its dialogs
    /// close. pi settles a run once nothing of it waits, its extensions'
    /// dialogs included: a dialog of this run still pending here was
    /// answered elsewhere, timed out or was aborted. Dialogs asked outside
    /// it (an extension command's) may still wait. The first boundary of a
    /// transcript that started inside the output was a run's end: every
    /// dialog before it was that run's.
    fn run_settled(&mut self) {
        let all = std::mem::take(&mut self.pi_mut().run_unknown);
        self.settle();
        self.close_requests(|in_run| in_run || all);
    }

    /// The session was compacted: the context the status line shows is
    /// unknown until pi tells it again (the stats it is asked for after
    /// a compaction, or the next assistant message), as pi shows it; the
    /// stats answered before it no longer tell it.
    fn compacted(&mut self) {
        let pi = self.pi_mut();
        pi.observed.compacted();
        if let Some(Value::Object(stats)) = pi.session_stats.as_mut() {
            let usage = stats
                .entry("contextUsage")
                .or_insert_with(|| Value::Object(Default::default()));
            if !usage.is_object() {
                *usage = Value::Object(Default::default());
            }
            if let Value::Object(usage) = usage {
                usage.insert("tokens".to_owned(), Value::Null);
                usage.insert("percent".to_owned(), Value::Null);
            }
        }
    }

    /// The session ended (see [`Transcript::session_ended`]): nothing is
    /// queued any more.
    pub(crate) fn pi_session_ended(&mut self) {
        self.pi_mut().queue = Queue::default();
    }

    /// A message started at `at` (pi's clock): the time pi's own messages
    /// show passing since a pending dialog counts towards its timeout, and
    /// one whose timeout passed that way has timed out.
    fn dialogs_followed_at(&mut self, at: u64) {
        for item in &mut self.items {
            if let ItemBody::Request {
                timeout: Some(timeout),
                response: response @ None,
                followed_at,
                elapsed,
                ..
            } = &mut item.body
            {
                let first = *followed_at.get_or_insert(at);
                *elapsed = (*elapsed).max(at.saturating_sub(first));
                if *elapsed >= *timeout {
                    *response = Some(Ended::TimedOut);
                    item.rev = next_rev();
                }
            }
        }
    }

    fn message_start(&mut self, msg: &Message, raw: &Value) {
        let body = message_body(msg, raw, true);
        if msg.role != "assistant" {
            let idx = self.push(body);
            self.pi_mut().in_flight = Some(idx);
            return;
        }
        if let Some(i) = self.pi().open_assistant {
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
        self.pi_mut().open_assistant = Some(idx);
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
            "assistant" => self.pi_mut().observed.assistant(raw),
            // The first message after a compaction.
            "compactionSummary" => self.compacted(),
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
            self.pi_mut().open_assistant.take()
        } else {
            match self.pi().in_flight {
                Some(i) if item_role(&self.items[i].body) == Some(msg.role.as_str()) => {
                    self.pi_mut().in_flight.take()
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
                    t.set_args(arguments.clone());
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
        if let Some(i) = self.pi().open_assistant {
            return i;
        }
        let idx = self.push(ItemBody::Assistant {
            blocks: Vec::new(),
            streaming: true,
            placeholder: true,
            stop_reason: None,
            error: None,
        });
        self.pi_mut().open_assistant = Some(idx);
        idx
    }

    /// Applies a streamed change to the assistant message. Refused (the
    /// record is shown as one that could not be parsed) when its
    /// `contentIndex` is more than [`MAX_CONTENT_INDEX_AHEAD`] past the
    /// message's blocks: the blocks before it are made empty, and an index
    /// from the output must not decide how many.
    fn message_update(&mut self, ev: &AssistantEvent) -> Result<(), String> {
        if let Some(ci) = ev.content_index {
            let blocks = match self.pi().open_assistant.map(|i| &self.items[i].body) {
                Some(ItemBody::Assistant { blocks, .. }) => blocks.len(),
                _ => 0,
            };
            if ci > blocks.saturating_add(MAX_CONTENT_INDEX_AHEAD) {
                return Err(format!(
                    "contentIndex {ci} is past the message's {blocks} blocks"
                ));
            }
        }
        let idx = self.streaming_assistant();
        self.touch(idx);
        let akey = self.items[idx].key;
        let ItemBody::Assistant { blocks, .. } = &mut self.items[idx].body else {
            unreachable!()
        };
        let Some(ci) = ev.content_index else {
            return Ok(()); // start / done / error carry no block data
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
                    t.set_args(args);
                    if t.phase == ToolPhase::Streaming {
                        t.phase = ToolPhase::Pending;
                    }
                }
                None => t.args_stream.push_str(&c.delta),
            }
        }
        Ok(())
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
            None => self.push(ItemBody::Tool(Box::new(ToolItem::new(
                id.to_owned(),
                tool_name.to_owned(),
                block,
                Value::Null,
                ToolPhase::Streaming,
            )))),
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
            t.set_args(a.clone());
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
                        self.pi_mut()
                            .extension
                            .statuses
                            .insert(key, text.to_owned());
                    }
                    None => {
                        self.pi_mut().extension.statuses.remove(&key);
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
                        self.pi_mut()
                            .extension
                            .widgets
                            .insert(key, Widget { lines, below });
                    }
                    None => {
                        self.pi_mut().extension.widgets.remove(&key);
                    }
                }
            }
            "setTitle" => {
                let title = s("title").unwrap_or_default().to_owned();
                self.push_about(
                    NoticeLevel::Info,
                    NoticeAbout::ExtensionTitle {
                        title: title.clone(),
                    },
                );
                self.pi_mut().extension.title = Some(title);
            }
            "set_editor_text" => {
                self.push_about(
                    NoticeLevel::Info,
                    NoticeAbout::ExtensionEditorText {
                        text: s("text").unwrap_or_default().to_owned(),
                    },
                );
            }
            _ if req.is_dialog() => {
                let head = RequestHead {
                    method: req.method.clone(),
                    timeout: dialog_timeout(raw),
                };
                self.push_request(req.id.clone(), head, raw.clone(), self.streaming);
            }
            _ => self.push_raw(raw.clone(), raw_head(raw), "unknown extension UI method"),
        }
    }

    fn queue_update(&mut self, q: &QueueUpdate) {
        self.pi_mut().queue = Queue {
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
                            Block::Other(b.value())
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

/// Why a record pi's terminal interface does not show is shown as it is.
const NOT_SHOWN_BY_PI: &str = "not shown by pi's terminal interface";

/// Applies one line to the transcript.
pub fn apply(t: &mut Transcript, line: &Line) {
    let record = match line {
        Line::Text(text) => {
            t.push(ItemBody::Text { text: text.clone() });
            return;
        }
        Line::Json(r) => r,
    };
    // Records that change no item of the transcript (pi's terminal
    // interface does not show them) are still shown as they are, so
    // nothing that happens is hidden; but the ones a transcript omits,
    // duplicates of what it shows (see `TRANSCRIPT_SKIP`), wherever they
    // were read. (`agent_end` and `turn_end` change nothing; a
    // `toolResult` message adds to its tool item what that lacks.)
    if !crate::pi::omitted(line)
        && matches!(
            record.kind,
            Kind::Response(_)
                | Kind::AgentStart
                | Kind::AgentSettled { .. }
                | Kind::TurnStart
                | Kind::ThinkingLevelChanged { .. }
                | Kind::QueueUpdate(_)
        )
    {
        t.push_quiet(record.raw.clone(), raw_head(&record.raw), NOT_SHOWN_BY_PI);
    }
    match &record.kind {
        Kind::Response(r) => {
            if r.command.as_deref() == Some("get_session_stats") {
                // A pi without the command: no status line (and no
                // notice after every turn).
                t.pi_mut().session_stats = r.data.clone().filter(|d| r.success && d.is_object());
            } else if r.command.as_deref() == Some("get_available_models") {
                // A pi without the command: no choice of models (and no
                // notice on every attachment).
                t.pi_mut().models = r
                    .data
                    .as_ref()
                    .filter(|_| r.success)
                    .and_then(|d| d.get("models"))
                    .and_then(Value::as_array)
                    .map(|ms| ms.iter().filter_map(PiModel::from_value).collect());
            } else if r.command.as_deref() == Some("get_available_thinking_levels") {
                t.pi_mut().thinking_levels = r
                    .data
                    .as_ref()
                    .filter(|_| r.success)
                    .and_then(|d| d.get("levels"))
                    .and_then(Value::as_array)
                    .map(|ls| {
                        ls.iter()
                            .filter_map(Value::as_str)
                            .map(str::to_owned)
                            .collect()
                    });
            } else if !r.success {
                t.push_about(
                    NoticeLevel::Error,
                    NoticeAbout::CommandFailed {
                        command: r.command.clone(),
                        error: r.error.clone(),
                    },
                );
            } else if r.command.as_deref() == Some("get_state")
                && let Some(d) = &r.data
            {
                t.set_state(d.clone());
            } else if r.command.as_deref() == Some("set_model")
                && let Some(d) = r.data.as_ref().filter(|d| d.is_object())
            {
                t.set_model(d);
            }
        }
        Kind::AgentStart => {
            t.streaming = true;
            t.pi_mut().run_unknown = false;
        }
        Kind::AgentSettled { aborted } => {
            t.run_settled();
            if *aborted {
                t.push_about(NoticeLevel::Info, NoticeAbout::Aborted);
            }
        }
        Kind::AgentEnd | Kind::TurnStart | Kind::TurnEnd => {}
        // Shown in the status line, as pi's terminal interface shows it.
        Kind::ThinkingLevelChanged { level } => t.set_thinking_level(level),
        // Every message is shown, whatever event brought it and whether
        // or not pi's terminal interface displays it (`display: false`).
        Kind::EntryMessage { message, raw } => t.message_end(message, raw),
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
        Kind::MessageUpdate(ev) => {
            if let Err(e) = t.message_update(ev) {
                t.push_raw(
                    record.raw.clone(),
                    raw_head(&record.raw),
                    format!("could not parse: {e}"),
                );
            }
        }
        Kind::MessageEnd(m) => t.message_end(m, &record.raw["message"]),
        Kind::ToolExecutionStart(x) => t.tool_event(x, ExecPhase::Start),
        Kind::ToolExecutionUpdate(x) => t.tool_event(x, ExecPhase::Update),
        Kind::ToolExecutionEnd(x) => t.tool_event(x, ExecPhase::End),
        Kind::ExtensionUiRequest(req) => t.extension_ui(req, &record.raw),
        Kind::QueueUpdate(q) => t.queue_update(q),
        Kind::Unknown => {
            if is_compaction(&record.raw) {
                t.compacted();
            }
            // An entry appended to the session file (an extension's
            // `usage`, ...): pi's terminal interface does not show it.
            if record.raw["type"] == "entry_appended" {
                t.push_quiet(record.raw.clone(), raw_head(&record.raw), NOT_SHOWN_BY_PI);
            } else {
                t.push_unknown(record.raw.clone(), raw_head(&record.raw));
            }
        }
        Kind::Malformed { error } => t.push_raw(
            record.raw.clone(),
            raw_head(&record.raw),
            format!("could not parse: {error}"),
        ),
    }
}

/// How a record of pi's shown as it is is headed ([`RawHead`]): with its
/// `type`, or for an `entry_appended` with the type of its entry (e.g.
/// `usage`), previewing the entry.
fn raw_head(record: &Value) -> RawHead {
    let entry = (record.get("type").and_then(Value::as_str) == Some("entry_appended"))
        .then(|| record.get("entry"))
        .flatten();
    let label = entry
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .map_or_else(|| record_type(record), str::to_owned);
    RawHead::new(label, entry.filter(|e| e.is_object()).unwrap_or(record))
}

/// The `timeout` of a dialog's `extension_ui_request` (`raw`), in
/// milliseconds: pi resolves the dialog on its own (with its default) once
/// it has passed.
fn dialog_timeout(raw: &Value) -> Option<u64> {
    raw.get("timeout")
        .and_then(Value::as_u64)
        .filter(|t| *t > 0)
}

/// What a request record of pi's asks ([`RequestHead`]): an
/// `extension_ui_request` of a dialog method, else `None` (see
/// [`crate::agent::AgentId::request_head`]).
pub fn request_head(record: &Value) -> Option<RequestHead> {
    let record = Record::from_value(record.clone());
    let Kind::ExtensionUiRequest(req) = &record.kind else {
        return None;
    };
    req.is_dialog().then(|| RequestHead {
        method: req.method.clone(),
        timeout: dialog_timeout(&record.raw),
    })
}

/// The `timestamp` (milliseconds since the epoch) of a `message_start`'s
/// message.
fn message_time(raw: &Value) -> Option<u64> {
    raw.get("message")?.get("timestamp")?.as_u64()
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

/// What `lines` (output in order, e.g. the end of the output before a deck
/// session's window) say about dialogs, by the transcript's own rules: a dialog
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
pub fn scan_dialogs<'a>(lines: impl IntoIterator<Item = &'a Line>, streaming: bool) -> RequestScan {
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
    let mut scan = RequestScan::default();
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
    scan.open = t.pending_requests();
    scan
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
