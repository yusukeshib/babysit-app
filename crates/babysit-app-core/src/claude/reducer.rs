//! Claude Code's stream-json output into the common transcript
//! ([`crate::transcript`]): `apply(&mut Transcript, &Line)`.
//!
//! - `system` / `init` (at the start of every turn): the model, for the
//!   status line. Other `system` lines show raw.
//! - `assistant`: its `text` and `thinking` blocks go into an assistant
//!   item; the lines of one API message (one block each, sharing
//!   `message.id`) go into the same item while nothing came after it (a
//!   tool call in between starts a new one, so items keep the order of the
//!   output). Each `tool_use` block is a tool item (its name, and its
//!   `input` as the arguments), running until its result comes.
//! - `user`: each `tool_result` block finishes the tool item of its
//!   `tool_use_id` (an error when `is_error`); its content becomes the
//!   common transcript's content blocks. Text content (a prompt replayed
//!   with `--replay-user-messages`, `isReplay`) is a user item.
//! - `result`: the run ends (`streaming` false, tools without a result
//!   interrupted); its `total_cost_usd` is the status line's cost; an error
//!   result is an error notice.
//! - The first `assistant` or `user` line after the run ended starts one
//!   (`streaming`).
//! - `stream_event` and `rate_limit_event` are ignored ([`super::IGNORED`]);
//!   anything else (other types, `control_request`, …) shows raw, grouped
//!   by `type` as pi's unknown records are. A line that is not a JSON
//!   object is a text item.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::Line;
use crate::agent::{AgentSections, AgentState, ModelChoice, ModelSettingsData, ThinkingChoice};
use crate::driver::NoticeLevel;
use crate::pi::state::{ExtensionState, FooterData, Queue, SpanData};
use crate::pi::stats::StatsData;
use crate::transcript::{Block, ItemBody, ToolItem, ToolPhase, Transcript};

/// `null`, for the `state` section, which Claude has none of.
static NULL: Value = Value::Null;
/// No extension state and no queue: Claude has neither.
static NO_EXTENSION: ExtensionState = ExtensionState::EMPTY;
static NO_QUEUE: Queue = Queue::EMPTY;

/// What only a Claude transcript keeps besides its items.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClaudeState {
    /// The model `system` / `init` named last (else the latest assistant
    /// message's).
    pub model: Option<String>,
    /// The effort level `system` / `init` named last (null there: the
    /// model's default, unknown here).
    pub effort: Option<String>,
    /// The session's cost so far (`total_cost_usd` of the latest
    /// `result`).
    pub cost_usd: Option<f64>,
    /// The tool items still waiting for their result, by `tool_use_id`.
    pub(crate) tools: HashMap<String, usize>,
    /// The assistant item the lines of API message `message.id` go into
    /// (see the [module](self)).
    pub(crate) assistant: Option<(String, usize)>,
}

impl ClaudeState {
    /// The run is over: no tool waits and no message goes on.
    pub(crate) fn settle(&mut self) {
        self.tools.clear();
        self.assistant = None;
    }

    /// `$.current.stats`: the model and the cost; the other fields stay
    /// empty (Claude's usage is not added up here).
    pub fn stats_data(&self) -> StatsData {
        let cost_text = self
            .cost_usd
            .map(|c| format!("${c:.3}"))
            .unwrap_or_default();
        let model_text = self.model.clone().unwrap_or_default();
        let line = [cost_text.as_str(), model_text.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("  ");
        StatsData {
            available: self.model.is_some() || self.cost_usd.is_some(),
            text: cost_text.clone(),
            usage_text: cost_text.clone(),
            cost_text,
            model_text,
            line,
            ..StatsData::default()
        }
    }

    /// The `$.current` sections, in pi's shape: no `state`, extension or
    /// queue; the footer has the cost.
    pub(crate) fn sections(&self) -> AgentSections<'_> {
        let stats = self.stats_data();
        let spans = (!stats.cost_text.is_empty())
            .then(|| SpanData {
                text: stats.cost_text.clone(),
                url: None,
                tint: None,
                quiet: false,
            })
            .into_iter()
            .collect();
        AgentSections {
            state: &NULL,
            stats,
            extension: NO_EXTENSION.data(),
            footer: FooterData::from_spans(spans),
            queue: NO_QUEUE.data(),
            model_settings: self.model_settings(),
        }
    }

    /// `$.current.model_settings`: the model and the effort, without
    /// options (Claude's are not read, see [`crate::claude::agent`]).
    pub(crate) fn model_settings(&self) -> ModelSettingsData {
        ModelSettingsData {
            model: self.model.as_ref().map(|m| ModelChoice {
                value: m.clone(),
                id: m.clone(),
                label: m.clone(),
            }),
            thinking: self.effort.as_ref().map(|e| ThinkingChoice {
                value: e.clone(),
                label: e.clone(),
            }),
            models: Vec::new(),
            thinking_levels: Vec::new(),
        }
    }
}

impl Transcript {
    /// The transcript's Claude state. Only for a Claude transcript (the
    /// Claude reducer applies Claude's lines only to those): panics on
    /// another agent's.
    pub fn claude(&self) -> &ClaudeState {
        match &self.agent {
            AgentState::Claude(c) => c,
            other => panic!("the Claude state of a {:?} transcript", other.agent()),
        }
    }

    /// See [`Self::claude`].
    pub fn claude_mut(&mut self) -> &mut ClaudeState {
        match &mut self.agent {
            AgentState::Claude(c) => c,
            other => panic!("the Claude state of a {:?} transcript", other.agent()),
        }
    }

    /// An `assistant` or `user` line: a run starts unless one is going on.
    fn claude_run_starts(&mut self) {
        self.streaming = true;
    }

    /// The assistant item for API message `id` that a text, thinking or
    /// other block goes into: the one its earlier lines made while it is
    /// the last item, else a new one.
    fn claude_assistant(&mut self, id: Option<&str>) -> usize {
        let last = self.items.len().checked_sub(1);
        if let (Some(id), Some((open, idx))) = (id, &self.claude().assistant)
            && open == id
            && Some(*idx) == last
            && matches!(self.items[*idx].body, ItemBody::Assistant { .. })
        {
            return *idx;
        }
        let idx = self.push(ItemBody::Assistant {
            blocks: Vec::new(),
            streaming: false,
            placeholder: false,
            stop_reason: None,
            error: None,
        });
        self.claude_mut().assistant = id.map(|id| (id.to_owned(), idx));
        idx
    }

    fn claude_assistant_line(&mut self, raw: &Value) {
        self.claude_run_starts();
        let message = &raw["message"];
        if let Some(m) = message["model"].as_str().filter(|m| !m.is_empty())
            && self.claude().model.is_none()
        {
            self.claude_mut().model = Some(m.to_owned());
        }
        let id = message["id"].as_str();
        let stop = message["stop_reason"].as_str();
        let blocks = message["content"].as_array().cloned().unwrap_or_default();
        for block in blocks {
            let new = match block["type"].as_str() {
                Some("tool_use") => {
                    self.claude_tool_use(&block);
                    continue;
                }
                Some("text") => Block::Text(block["text"].as_str().unwrap_or("").to_owned()),
                Some("thinking") => {
                    Block::Thinking(block["thinking"].as_str().unwrap_or("").to_owned())
                }
                _ => Block::Other(block),
            };
            let idx = self.claude_assistant(id);
            self.touch(idx);
            if let ItemBody::Assistant {
                blocks,
                stop_reason,
                ..
            } = &mut self.items[idx].body
            {
                blocks.push(new);
                if let Some(s) = stop {
                    *stop_reason = Some(s.to_owned());
                }
            }
        }
    }

    /// A `tool_use` block: a tool item, running until its result.
    fn claude_tool_use(&mut self, block: &Value) {
        let id = block["id"].as_str().unwrap_or("").to_owned();
        let idx = self.push(ItemBody::Tool(Box::new(ToolItem {
            tool_call_id: id.clone(),
            tool_name: block["name"].as_str().unwrap_or("").to_owned(),
            block: None,
            args_stream: String::new(),
            args: block.get("input").cloned().unwrap_or(Value::Null),
            phase: ToolPhase::Running,
            partial: None,
            result: None,
            is_error: false,
            duration_ms: None,
            links: Vec::new(),
        })));
        if !id.is_empty() {
            self.claude_mut().tools.insert(id, idx);
        }
    }

    fn claude_user_line(&mut self, raw: &Value) {
        self.claude_run_starts();
        let message = &raw["message"];
        if let Some(blocks) = message["content"].as_array() {
            for block in blocks.iter().filter(|b| b["type"] == "tool_result") {
                self.claude_tool_result(block);
            }
        }
        if let Some(text) = super::message_text(message) {
            self.push(ItemBody::User { text });
        }
    }

    /// A `tool_result` block: the result of the tool item of its
    /// `tool_use_id` (one made for it when the output read had no
    /// `tool_use` for it, e.g. before the transcript's start).
    fn claude_tool_result(&mut self, block: &Value) {
        let id = block["tool_use_id"].as_str().unwrap_or("");
        let open = self.claude_mut().tools.remove(id);
        let idx = open
            .filter(|&i| matches!(&self.items.get(i).map(|i| &i.body), Some(ItemBody::Tool(t)) if t.tool_call_id == id))
            .or_else(|| {
                self.items.iter().rposition(
                    |i| matches!(&i.body, ItemBody::Tool(t) if !id.is_empty() && t.tool_call_id == id),
                )
            });
        let idx = idx.unwrap_or_else(|| {
            self.push(ItemBody::Tool(Box::new(ToolItem {
                tool_call_id: id.to_owned(),
                tool_name: String::new(),
                block: None,
                args_stream: String::new(),
                args: Value::Null,
                phase: ToolPhase::Running,
                partial: None,
                result: None,
                is_error: false,
                duration_ms: None,
                links: Vec::new(),
            })))
        });
        self.touch(idx);
        if let ItemBody::Tool(t) = &mut self.items[idx].body {
            t.result = Some(json!({"content": result_content(&block["content"])}));
            t.is_error = block["is_error"].as_bool().unwrap_or(false);
            t.phase = ToolPhase::Done;
        }
    }

    fn claude_result_line(&mut self, raw: &Value) {
        if let Some(cost) = raw["total_cost_usd"].as_f64() {
            self.claude_mut().cost_usd = Some(cost);
        }
        self.settle();
        let subtype = raw["subtype"].as_str().unwrap_or("");
        let failed = raw["is_error"].as_bool().unwrap_or(false) || subtype != "success";
        if failed {
            let why = raw["result"]
                .as_str()
                .filter(|r| !r.is_empty())
                .map(str::to_owned)
                .or_else(|| {
                    raw["errors"].as_array().map(|e| {
                        e.iter()
                            .filter_map(Value::as_str)
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                })
                .filter(|w| !w.is_empty())
                .unwrap_or_else(|| match subtype {
                    "" => "error".to_owned(),
                    s => s.to_owned(),
                });
            self.push_notice(NoticeLevel::Error, format!("the run failed: {why}"));
        }
    }
}

/// A `tool_result` block's `content` as the common transcript's content
/// blocks (pi's shape): a string is one text block; an image's base64
/// `source` becomes `{type: image, data, mimeType}`; other blocks stay as
/// they are.
fn result_content(content: &Value) -> Value {
    match content {
        Value::String(s) => json!([{"type": "text", "text": s}]),
        Value::Array(blocks) => Value::Array(
            blocks
                .iter()
                .map(|b| match b["type"].as_str() {
                    Some("image") if b["source"]["type"] == "base64" => json!({
                        "type": "image",
                        "data": b["source"]["data"],
                        "mimeType": b["source"]["media_type"],
                    }),
                    _ => b.clone(),
                })
                .collect(),
        ),
        Value::Null => json!([]),
        other => json!([{"type": "text", "text": other.to_string()}]),
    }
}

/// Applies one line to the transcript.
pub fn apply(t: &mut Transcript, line: &Line) {
    let raw = match line {
        Line::Text(text) => {
            t.push(ItemBody::Text { text: text.clone() });
            return;
        }
        Line::Json(raw) => raw,
    };
    match raw.get("type").and_then(Value::as_str) {
        Some("system") if raw["subtype"] == "init" => {
            if let Some(m) = raw["model"].as_str().filter(|m| !m.is_empty()) {
                t.claude_mut().model = Some(m.to_owned());
            }
            if raw.get("effort").is_some() {
                let effort = raw["effort"].as_str().filter(|e| !e.is_empty());
                t.claude_mut().effort = effort.map(str::to_owned);
            }
        }
        Some("assistant") => t.claude_assistant_line(raw),
        Some("user") => t.claude_user_line(raw),
        Some("result") => t.claude_result_line(raw),
        Some(ty) if super::IGNORED.contains(&ty) => {}
        _ => t.push_unknown((**raw).clone()),
    }
}

#[cfg(test)]
mod tests;
