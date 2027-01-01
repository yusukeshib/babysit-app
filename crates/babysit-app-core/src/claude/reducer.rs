//! Claude Code's stream-json output into the common transcript
//! ([`crate::transcript`]): `apply(&mut Transcript, &Line)`.
//!
//! - `system` / `init` (printed at the start of every turn, right after
//!   the prompt is written): a run starts; the model and the login
//!   (`apiKeySource` `none`: a subscription), for the status line. It
//!   names no effort. It is a gray row ([`NOT_SHOWN_BY_CLAUDE`]).
//! - `control_response`: a successful answer's model settings (the models
//!   on offer of `initialize`, the model and the effort in use of
//!   `get_settings`, the model of `set_model`; see
//!   [`crate::claude::agent`]). A gray row.
//! - `assistant`: its `text` and `thinking` blocks go into an assistant
//!   item; the lines of one API message (one block each, sharing
//!   `message.id`) go into the same item while nothing came after it (a
//!   tool call in between starts a new one, so items keep the order of the
//!   output). Each `tool_use` block is a tool item (its name, and its
//!   `input` as the arguments), running until its result comes. The
//!   `usage` of a line of the main conversation (`parent_tool_use_id`
//!   null, not a Task tool's sidechain) is the context in use.
//! - `user`: each `tool_result` block finishes the tool item of its
//!   `tool_use_id` (an error when `is_error`); its content becomes the
//!   common transcript's content blocks. Text content of a prompt
//!   replayed with `--replay-user-messages` (`isReplay`) is a user item;
//!   other user text (Claude's own, such as `[Request interrupted by user
//!   for tool use]`) is a message of role `user`.
//! - `result`: the run ends (`streaming` false, tools without a result
//!   interrupted); its `total_cost_usd` is the status line's cost (the
//!   process's so far, so a transcript read from the middle of the output
//!   has it too), its `modelUsage[<model>].contextWindow` the context
//!   window. A successful result is a gray row; an interrupted run's
//!   (`terminal_reason` `aborted…`) an info notice `interrupted`; another
//!   error result an error notice.
//! - The first `assistant` or `user` line after the run ended starts one
//!   (`streaming`) too, for output read from a turn's middle.
//! - Gray rows, as Claude's own interface does not show them: `system`
//!   `hook_started`, `hook_response` that succeeded (exit code 0, nothing
//!   on stderr), `task_started`, `task_notification`, `thinking_tokens`;
//!   `rate_limit_event` whose status is `allowed`.
//! - `stream_event` is ignored ([`super::IGNORED`]); anything else (other
//!   types and `system` subtypes, a failing hook, a rate limit that is not
//!   `allowed`, `control_request`, …) shows raw, grouped by `type` (a
//!   `system` record by `system/<subtype>`). A line that is not a JSON
//!   object is a text item.

use std::collections::HashMap;

use serde_json::{Value, json};

use super::{ClaudeData, Line};
use crate::agent::status::{Context, FooterData, StatsData, cost_text, stats_spans};
use crate::agent::{
    AgentData, AgentState, ModelChoice, ModelOption, ModelSettingsData, ThinkingChoice,
    ThinkingOption,
};
use crate::driver::NoticeLevel;
use crate::transcript::{Block, ItemBody, NoticeAbout, RawHead, ToolItem, ToolPhase, Transcript};

/// Why the gray rows of a Claude transcript are gray.
const NOT_SHOWN_BY_CLAUDE: &str = "not shown by Claude";

/// A model Claude offers (an element of `initialize`'s `models`).
#[derive(Debug, Clone, PartialEq)]
pub struct ClaudeModel {
    /// What `set_model` takes (`opus`, `default`, `claude-opus-5`).
    pub value: String,
    /// Its display name (`Opus 5.5`), else its value.
    pub label: String,
    /// The model id it stands for now (`claude-opus-5-5`).
    pub resolved: Option<String>,
    /// The effort levels it takes (none: it takes no effort).
    pub effort_levels: Vec<String>,
}

impl ClaudeModel {
    /// `initialize`'s description of a model; `None` without a value.
    fn from_value(m: &Value) -> Option<Self> {
        let value = m["value"].as_str().filter(|v| !v.is_empty())?.to_owned();
        let supports_effort = m["supportsEffort"].as_bool().unwrap_or(true);
        Some(ClaudeModel {
            label: m["displayName"]
                .as_str()
                .filter(|l| !l.is_empty())
                .map_or_else(|| value.clone(), str::to_owned),
            resolved: m["resolvedModel"].as_str().map(str::to_owned),
            effort_levels: if supports_effort {
                m["supportedEffortLevels"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            } else {
                Vec::new()
            },
            value,
        })
    }
}

/// What only a Claude transcript keeps besides its items.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ClaudeState {
    /// The model in use: the latest of `system` / `init`'s, `get_settings`'
    /// (`applied.model`) and `set_model`'s answer (else the latest
    /// assistant message's).
    pub model: Option<String>,
    /// The effort in use (`get_settings`' `applied.effort`, resolved by
    /// Claude: the model's default when none was set); unknown before an
    /// answer, and null there for a model without effort.
    pub effort: Option<String>,
    /// The models on offer (`initialize`'s `models`); unknown before an
    /// answer.
    pub models: Option<Vec<ClaudeModel>>,
    /// The session's cost so far (`total_cost_usd` of the latest
    /// `result`).
    pub cost_usd: Option<f64>,
    /// The latest `init` said `apiKeySource: "none"`: logged in with a
    /// subscription (Claude Max). Not verified with an API key login,
    /// whose `apiKeySource` names the key's source.
    pub subscription: bool,
    /// The context in use: all input and output tokens of the latest
    /// assistant line of the main conversation (as pi counts
    /// `totalTokens`).
    pub context_tokens: Option<u64>,
    /// The model's context window (`contextWindow` of the latest
    /// `result`'s `modelUsage` for the model); unknown before a result.
    pub context_window: Option<u64>,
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

    /// `$.current.stats`: the cost (` (sub)` on a subscription), the
    /// context in use of the window, and the model with the effort, in
    /// pi's formats ([`crate::agent::status`]).
    pub fn stats_data(&self) -> StatsData {
        if self.model.is_none() && self.cost_usd.is_none() && self.context_tokens.is_none() {
            return StatsData::default();
        }
        let cost = self
            .cost_usd
            .map(|c| {
                let sub = if self.subscription { " (sub)" } else { "" };
                format!("{}{sub}", cost_text(c))
            })
            .unwrap_or_default();
        let mut model_text = self.model.clone().unwrap_or_default();
        if let Some(e) = &self.effort {
            model_text = format!("{model_text} \u{2022} {e}");
        }
        StatsData {
            cost: self.cost_usd,
            subscription: self.cost_usd.is_some() && self.subscription,
            model: Some(self.model.clone().unwrap_or_default()),
            thinking: self.effort.clone(),
            ..StatsData::compose(
                cost,
                Context {
                    tokens: self.context_tokens,
                    window: self.context_window,
                    suffix: "",
                },
                model_text,
            )
        }
    }

    /// What `$.current` shows of it: the status line (its footer the
    /// stats' spans), the model settings and Claude's own section
    /// (`$.current.claude`).
    pub(crate) fn data(&self) -> AgentData<'static> {
        let stats = self.stats_data();
        AgentData {
            footer: FooterData::from_spans(stats_spans(&stats)),
            stats,
            model_settings: self.model_settings(),
            pi: None,
            claude: Some(ClaudeData {}),
        }
    }

    /// The option of the model in use: the first that stands for it (an
    /// alias such as `default` and the model's own name may both do).
    fn current_option(&self) -> Option<&ClaudeModel> {
        let model = self.model.as_deref()?;
        self.models
            .iter()
            .flatten()
            .find(|m| m.resolved.as_deref() == Some(model))
    }

    /// `$.current.model_settings`: the model and the effort in use, and the
    /// options Claude reported (see [`crate::claude::agent`]): its models,
    /// and the effort levels of the one in use.
    pub(crate) fn model_settings(&self) -> ModelSettingsData {
        let current = self.current_option();
        let models = self
            .models
            .iter()
            .flatten()
            .map(|m| ModelOption {
                value: m.value.clone(),
                id: m.resolved.clone().unwrap_or_else(|| m.value.clone()),
                label: m.label.clone(),
                group: String::new(),
                checked: current.is_some_and(|c| c.value == m.value),
            })
            .collect();
        let thinking_levels = current
            .map(|c| &c.effort_levels)
            .into_iter()
            .flatten()
            .map(|l| ThinkingOption {
                value: l.clone(),
                label: l.clone(),
                checked: self.effort.as_deref() == Some(l.as_str()),
            })
            .collect();
        ModelSettingsData {
            model: self.model.as_ref().map(|m| ModelChoice {
                value: current.map_or_else(|| m.clone(), |c| c.value.clone()),
                id: m.clone(),
                label: current.map_or_else(|| m.clone(), |c| c.label.clone()),
                qualified_id: m.clone(),
            }),
            thinking: self.effort.as_ref().map(|e| ThinkingChoice {
                value: e.clone(),
                label: e.clone(),
            }),
            models,
            thinking_levels,
        }
    }

    /// The model settings `old` had from answers (`initialize`,
    /// `get_settings`), when this state read none (see
    /// [`AgentState::keep_status_of`]).
    pub(crate) fn keep_status_of(&mut self, old: &ClaudeState) {
        if self.models.is_none() {
            self.models.clone_from(&old.models);
        }
        if self.model.is_none() {
            self.model.clone_from(&old.model);
        }
        if self.effort.is_none() {
            self.effort.clone_from(&old.effort);
        }
    }

    /// A successful `control_response`'s `response`: the model settings in
    /// it, by its shape (any client's answer, also on a rebuild): the
    /// models of `initialize`, what `get_settings` says is in use, the
    /// model `set_model` switched to.
    fn answer(&mut self, body: &Value) {
        if let Some(models) = body["models"].as_array() {
            self.models = Some(models.iter().filter_map(ClaudeModel::from_value).collect());
        }
        let applied = &body["applied"];
        if applied.is_object() {
            if let Some(m) = applied["model"].as_str().filter(|m| !m.is_empty()) {
                self.model = Some(m.to_owned());
            }
            if applied.get("effort").is_some() {
                self.effort = applied["effort"]
                    .as_str()
                    .filter(|e| !e.is_empty())
                    .map(str::to_owned);
            }
        } else if let Some(m) = body["model"].as_str().filter(|m| !m.is_empty())
            && body.as_object().is_some_and(|o| o.len() == 1)
        {
            self.model = Some(m.to_owned());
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

    /// `system` / `init`, or an `assistant` or `user` line: a run starts
    /// unless one is going on.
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
        let usage = &message["usage"];
        if raw["parent_tool_use_id"].is_null() && usage.is_object() {
            let tokens = [
                "input_tokens",
                "cache_creation_input_tokens",
                "cache_read_input_tokens",
                "output_tokens",
            ]
            .iter()
            .filter_map(|k| usage[*k].as_u64())
            .sum();
            self.claude_mut().context_tokens = Some(tokens);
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
        let idx = self.push(ItemBody::Tool(Box::new(ToolItem::new(
            id.clone(),
            block["name"].as_str().unwrap_or("").to_owned(),
            None,
            block.get("input").cloned().unwrap_or(Value::Null),
            ToolPhase::Running,
        ))));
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
            if raw["isReplay"] == true {
                self.push(ItemBody::User { text });
            } else {
                self.push(ItemBody::Message {
                    role: "user".to_owned(),
                    text,
                    raw: raw.clone(),
                });
            }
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
            self.push(ItemBody::Tool(Box::new(ToolItem::new(
                id.to_owned(),
                String::new(),
                None,
                Value::Null,
                ToolPhase::Running,
            ))))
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
        let model = self.claude().model.clone().unwrap_or_default();
        if let Some(w) = raw["modelUsage"][model.as_str()]["contextWindow"].as_u64() {
            self.claude_mut().context_window = Some(w);
        }
        self.settle();
        let subtype = raw["subtype"].as_str().unwrap_or("");
        let failed = raw["is_error"].as_bool().unwrap_or(false) || subtype != "success";
        let aborted = raw["terminal_reason"]
            .as_str()
            .is_some_and(|r| r.starts_with("aborted"));
        if !failed {
            self.push_quiet(raw.clone(), raw_head(raw), NOT_SHOWN_BY_CLAUDE);
        } else if aborted {
            self.push_about(NoticeLevel::Info, NoticeAbout::Interrupted);
        } else {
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
            self.push_about(NoticeLevel::Error, NoticeAbout::RunFailed { error: why });
        }
    }
}

/// A `tool_result` block's `content` as the common transcript's content
/// blocks ([`crate::transcript::content`]): a string is one text block; an image's base64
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

/// How a record of Claude's shown as it is is headed ([`RawHead`]): a
/// `system` record with `system/<subtype>` (`init`, hooks and tasks each
/// their own group), any other with its `type`.
pub(crate) fn raw_head(raw: &Value) -> RawHead {
    match (raw["type"].as_str(), raw["subtype"].as_str()) {
        (Some("system"), Some(sub)) => RawHead::new(format!("system/{sub}"), raw),
        _ => RawHead::of(raw),
    }
}

/// A record Claude's own interface does not show and that changes nothing
/// else here (see the [module](self)): a gray row.
fn quiet(raw: &Value) -> bool {
    match raw["type"].as_str() {
        Some("system") => match raw["subtype"].as_str() {
            Some("hook_started" | "task_started" | "task_notification" | "thinking_tokens") => true,
            Some("hook_response") => {
                raw["exit_code"] == 0 && raw["stderr"].as_str().is_none_or(str::is_empty)
            }
            _ => false,
        },
        Some("rate_limit_event") => raw["rate_limit_info"]["status"] == "allowed",
        _ => false,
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
            t.claude_run_starts();
            if let Some(m) = raw["model"].as_str().filter(|m| !m.is_empty()) {
                t.claude_mut().model = Some(m.to_owned());
            }
            if let Some(source) = raw["apiKeySource"].as_str() {
                t.claude_mut().subscription = source == "none";
            }
            t.push_quiet((**raw).clone(), raw_head(raw), NOT_SHOWN_BY_CLAUDE);
        }
        Some("control_response") => {
            let r = &raw["response"];
            if r["subtype"] == "success" {
                t.claude_mut().answer(&r["response"]);
            }
            t.push_quiet((**raw).clone(), raw_head(raw), NOT_SHOWN_BY_CLAUDE);
        }
        Some(_) if quiet(raw) => t.push_quiet((**raw).clone(), raw_head(raw), NOT_SHOWN_BY_CLAUDE),
        Some("assistant") => t.claude_assistant_line(raw),
        Some("user") => t.claude_user_line(raw),
        Some("result") => t.claude_result_line(raw),
        Some(ty) if super::IGNORED.contains(&ty) => {}
        _ => t.push_unknown((**raw).clone(), raw_head(raw)),
    }
}

#[cfg(test)]
mod tests;
