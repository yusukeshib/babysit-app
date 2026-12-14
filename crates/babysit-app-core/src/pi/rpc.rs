//! The subset of the pi RPC protocol the app sends and renders.
//!
//! Hand-written and tolerant: every record keeps its full
//! [`serde_json::Value`]; typed parsing is attempted on top. An unknown
//! `type`, a known type whose typed parse fails, and unknown fields never
//! produce an error. They surface as [`Kind::Unknown`] / [`Kind::Malformed`]
//! (rendered as raw JSON) or land in `extra` maps.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

/// One line of the session output.
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    /// A JSON object record.
    Json(Box<Record>),
    /// Anything else: stderr diagnostics, non-JSON or non-object lines.
    Text(String),
}

impl Line {
    /// Parses one framed line (without its LF).
    pub fn parse(bytes: &[u8]) -> Line {
        match serde_json::from_slice::<Value>(bytes) {
            Ok(value @ Value::Object(_)) => Line::Json(Box::new(Record::from_value(value))),
            _ => Line::Text(String::from_utf8_lossy(bytes).into_owned()),
        }
    }
}

/// A JSON record: the raw value plus its typed interpretation.
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub raw: Value,
    pub kind: Kind,
}

impl Record {
    pub fn from_value(raw: Value) -> Record {
        let kind = Kind::parse(&raw);
        Record { raw, kind }
    }

    /// The record's `type` field, if it is a string.
    pub fn type_name(&self) -> Option<&str> {
        self.raw.get("type").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Kind {
    Response(Response),
    AgentStart,
    AgentEnd,
    AgentSettled {
        aborted: bool,
    },
    TurnStart,
    TurnEnd,
    MessageStart(Message),
    MessageUpdate(AssistantEvent),
    MessageEnd(Message),
    ToolExecutionStart(ToolExecution),
    ToolExecutionUpdate(ToolExecution),
    ToolExecutionEnd(ToolExecution),
    ExtensionUiRequest(ExtensionUiRequest),
    QueueUpdate(QueueUpdate),
    /// An extension stored a custom session entry (`pi.appendEntry()`):
    /// its own state, not part of the conversation.
    EntryAppended,
    /// The session's thinking level changed (from any client, or pi
    /// itself when the model changed).
    ThinkingLevelChanged {
        level: String,
    },
    /// A `type` the app does not know (or no `type` at all).
    Unknown,
    /// A known `type` whose typed parse failed.
    Malformed {
        error: String,
    },
}

impl Kind {
    fn parse(raw: &Value) -> Kind {
        let Some(ty) = raw.get("type").and_then(Value::as_str) else {
            return Kind::Unknown;
        };
        fn typed<T: for<'de> Deserialize<'de>>(raw: &Value, f: impl FnOnce(T) -> Kind) -> Kind {
            match T::deserialize(raw) {
                Ok(v) => f(v),
                Err(e) => Kind::Malformed {
                    error: e.to_string(),
                },
            }
        }
        fn field<T: for<'de> Deserialize<'de>>(
            raw: &Value,
            name: &str,
            f: impl FnOnce(T) -> Kind,
        ) -> Kind {
            match raw.get(name) {
                Some(v) => match T::deserialize(v) {
                    Ok(v) => f(v),
                    Err(e) => Kind::Malformed {
                        error: format!("{name}: {e}"),
                    },
                },
                None => Kind::Malformed {
                    error: format!("missing field `{name}`"),
                },
            }
        }
        match ty {
            "response" => typed(raw, Kind::Response),
            "agent_start" => Kind::AgentStart,
            "agent_end" => Kind::AgentEnd,
            "agent_settled" => Kind::AgentSettled {
                aborted: raw.get("aborted").and_then(Value::as_bool).unwrap_or(false),
            },
            "turn_start" => Kind::TurnStart,
            "turn_end" => Kind::TurnEnd,
            "message_start" => field(raw, "message", Kind::MessageStart),
            "message_update" => field(raw, "assistantMessageEvent", Kind::MessageUpdate),
            "message_end" => field(raw, "message", Kind::MessageEnd),
            "tool_execution_start" => typed(raw, Kind::ToolExecutionStart),
            "tool_execution_update" => typed(raw, Kind::ToolExecutionUpdate),
            "tool_execution_end" => typed(raw, Kind::ToolExecutionEnd),
            "extension_ui_request" => typed(raw, Kind::ExtensionUiRequest),
            "queue_update" => typed(raw, Kind::QueueUpdate),
            "entry_appended" => Kind::EntryAppended,
            "thinking_level_changed" => {
                field(raw, "level", |level| Kind::ThinkingLevelChanged { level })
            }
            _ => Kind::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Response {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub command: Option<String>,
    pub success: bool,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub data: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// An `AgentMessage`. Content blocks are parsed one by one; unknown blocks
/// are kept as [`ContentBlock::Other`].
#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct Message {
    pub role: String,
    #[serde(default)]
    pub content: Content,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl Message {
    pub fn stop_reason(&self) -> Option<&str> {
        self.extra.get("stopReason").and_then(Value::as_str)
    }
    pub fn error_message(&self) -> Option<&str> {
        self.extra.get("errorMessage").and_then(Value::as_str)
    }
}

#[derive(Debug, Clone, PartialEq, Default)]
pub enum Content {
    #[default]
    Empty,
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl<'de> Deserialize<'de> for Content {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Ok(match Value::deserialize(d)? {
            Value::Null => Content::Empty,
            Value::String(s) => Content::Text(s),
            Value::Array(items) => {
                Content::Blocks(items.into_iter().map(ContentBlock::from_value).collect())
            }
            other => Content::Blocks(vec![ContentBlock::Other(other)]),
        })
    }
}

impl Content {
    /// Concatenated text of all text blocks (or the plain string).
    pub fn text(&self) -> String {
        match self {
            Content::Empty => String::new(),
            Content::Text(s) => s.clone(),
            Content::Blocks(blocks) => blocks
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join(""),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum ContentBlock {
    Text {
        text: String,
    },
    Thinking {
        thinking: String,
    },
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    Image {
        mime_type: String,
    },
    /// Unknown or malformed block, kept verbatim.
    Other(Value),
}

impl ContentBlock {
    pub fn from_value(v: Value) -> ContentBlock {
        let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
        let parsed = match v.get("type").and_then(Value::as_str) {
            Some("text") => s("text").map(|text| ContentBlock::Text { text }),
            Some("thinking") => s("thinking").map(|thinking| ContentBlock::Thinking { thinking }),
            Some("toolCall") => match (s("id"), s("name")) {
                (Some(id), Some(name)) => Some(ContentBlock::ToolCall {
                    id,
                    name,
                    arguments: v.get("arguments").cloned().unwrap_or(Value::Null),
                }),
                _ => None,
            },
            Some("image") => Some(ContentBlock::Image {
                mime_type: s("mimeType").unwrap_or_default(),
            }),
            _ => None,
        };
        parsed.unwrap_or(ContentBlock::Other(v))
    }
}

/// `message_update.assistantMessageEvent`.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AssistantEvent {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub content_index: Option<usize>,
    #[serde(default)]
    pub delta: Option<String>,
    /// Authoritative block text on `text_end` / `thinking_end`.
    #[serde(default)]
    pub content: Option<Value>,
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub tool_call: Option<Value>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolExecution {
    pub tool_call_id: String,
    #[serde(default)]
    pub tool_name: Option<String>,
    #[serde(default)]
    pub args: Option<Value>,
    #[serde(default)]
    pub partial_result: Option<Value>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub is_error: Option<bool>,
    /// `tool_execution_end`: how long the tool ran (absent when it did not).
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// `queue_update`: the complete pending steering and follow-up queues.
#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueUpdate {
    #[serde(default)]
    pub steering: Vec<String>,
    #[serde(default)]
    pub follow_up: Vec<String>,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
pub struct ExtensionUiRequest {
    pub id: String,
    pub method: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl ExtensionUiRequest {
    /// Dialog methods block pi until an `extension_ui_response` arrives.
    pub fn is_dialog(&self) -> bool {
        matches!(
            self.method.as_str(),
            "select" | "confirm" | "input" | "editor"
        )
    }

    /// A string field of the request (`title`, `message`, ...).
    pub fn str(&self, key: &str) -> Option<&str> {
        self.extra.get(key).and_then(Value::as_str)
    }
}

/// An answer to an extension dialog, as an `extension_ui_response` carries
/// it: `value` (select, input, editor), `confirmed` (confirm) or
/// `cancelled` (any dialog).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DialogAnswer {
    Value(String),
    Confirmed(bool),
    Cancelled,
}

impl DialogAnswer {
    /// Whether a dialog of `method` takes this answer: `value` for select,
    /// input and editor, `confirmed` for confirm, `cancelled` for all.
    pub fn fits(&self, method: &str) -> bool {
        match self {
            DialogAnswer::Cancelled => true,
            DialogAnswer::Confirmed(_) => method == "confirm",
            DialogAnswer::Value(_) => matches!(method, "select" | "input" | "editor"),
        }
    }

    /// What a dialog of `method` takes (for messages).
    pub fn expected(method: &str) -> &'static str {
        match method {
            "confirm" => "`confirmed` (true or false) or `cancelled`",
            _ => "`value` (text) or `cancelled`",
        }
    }

    /// The answer as an `extension_ui_response` field (`value`,
    /// `confirmed` or `cancelled`) and its value.
    pub fn field(&self) -> (&'static str, Value) {
        match self {
            DialogAnswer::Value(v) => ("value", json!(v)),
            DialogAnswer::Confirmed(c) => ("confirmed", json!(c)),
            DialogAnswer::Cancelled => ("cancelled", json!(true)),
        }
    }
}

/// A content block that has no field of its own in a transcript item (an
/// image, a block of an unknown type) as JSON (`null` for the others).
pub fn block_value(b: &ContentBlock) -> Value {
    match b {
        ContentBlock::Image { mime_type } => json!({"type": "image", "mimeType": mime_type}),
        ContentBlock::Other(v) => v.clone(),
        _ => Value::Null,
    }
}

/// How a prompt sent while the agent streams is delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum StreamingBehavior {
    Steer,
    FollowUp,
}

/// Command builders. The `id` is assigned by the session driver.
pub mod command {
    use super::*;

    pub fn prompt(message: &str, streaming: Option<StreamingBehavior>) -> Value {
        let mut v = json!({"type": "prompt", "message": message});
        if let Some(b) = streaming {
            v["streamingBehavior"] = serde_json::to_value(b).expect("serializable");
        }
        v
    }
    pub fn abort() -> Value {
        json!({"type": "abort"})
    }
    pub fn clear_queue() -> Value {
        json!({"type": "clear_queue"})
    }
    pub fn get_state() -> Value {
        json!({"type": "get_state"})
    }
    pub fn get_session_stats() -> Value {
        json!({"type": "get_session_stats"})
    }
    pub fn get_available_models() -> Value {
        json!({"type": "get_available_models"})
    }
    pub fn get_available_thinking_levels() -> Value {
        json!({"type": "get_available_thinking_levels"})
    }
    pub fn set_model(provider: &str, model_id: &str) -> Value {
        json!({"type": "set_model", "provider": provider, "modelId": model_id})
    }
    pub fn set_thinking_level(level: &str) -> Value {
        json!({"type": "set_thinking_level", "level": level})
    }
    pub fn extension_ui_cancel(request_id: &str) -> Value {
        extension_ui_response(request_id, &DialogAnswer::Cancelled)
    }
    /// The answer to dialog `request_id` (its id is the request's).
    pub fn extension_ui_response(request_id: &str, answer: &DialogAnswer) -> Value {
        let (field, value) = answer.field();
        let mut v = json!({"type": "extension_ui_response", "id": request_id});
        v[field] = value;
        v
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unknown_and_malformed_never_error() {
        let l = Line::parse(br#"{"type":"brand_new_event","x":1}"#);
        let Line::Json(r) = l else { panic!() };
        assert_eq!(r.kind, Kind::Unknown);
        assert_eq!(r.raw["x"], 1);

        let Line::Json(r) = Line::parse(br#"{"type":"message_start","message":42}"#) else {
            panic!()
        };
        assert!(matches!(r.kind, Kind::Malformed { .. }));

        assert_eq!(Line::parse(b"not json"), Line::Text("not json".into()));
        assert_eq!(Line::parse(b"[1,2]"), Line::Text("[1,2]".into()));
    }

    #[test]
    fn unknown_fields_and_blocks_are_kept() {
        let Line::Json(r) = Line::parse(
            br#"{"type":"message_end","message":{"role":"assistant","newField":true,"content":[{"type":"text","text":"hi"},{"type":"hologram","x":1}]}}"#,
        ) else {
            panic!()
        };
        let Kind::MessageEnd(m) = r.kind else {
            panic!()
        };
        assert_eq!(m.extra["newField"], true);
        let Content::Blocks(b) = &m.content else {
            panic!()
        };
        assert_eq!(b[0], ContentBlock::Text { text: "hi".into() });
        assert!(matches!(b[1], ContentBlock::Other(_)));
    }

    #[test]
    fn prompt_command_shapes() {
        assert_eq!(
            command::prompt("x", Some(StreamingBehavior::Steer)),
            json!({"type":"prompt","message":"x","streamingBehavior":"steer"})
        );
        assert_eq!(
            command::prompt("x", None),
            json!({"type":"prompt","message":"x"})
        );
    }
}
