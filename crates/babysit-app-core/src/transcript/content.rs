//! The content blocks of the common transcript: the shape a tool item's
//! `result` (and `partial`) keeps its `content` in, as an array of blocks
//! (`{type: text, text}`, `{type: thinking, thinking}`,
//! `{type: toolCall, id, name, arguments}`, `{type: image, data,
//! mimeType}`), which the data model reads ([`super::data`]). A backend
//! whose agent writes another shape converts into it (Claude's
//! `tool_result` content does); pi's messages are in it already, so pi's
//! records parse their content with it.

use serde_json::{Value, json};

/// One content block. Unknown or malformed blocks are kept as they are.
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

    /// A block that has no field of its own in a transcript item (an
    /// image, a block of an unknown type) as JSON (`null` for the others).
    pub fn value(&self) -> Value {
        match self {
            ContentBlock::Image { mime_type } => {
                json!({"type": "image", "mimeType": mime_type})
            }
            ContentBlock::Other(v) => v.clone(),
            _ => Value::Null,
        }
    }
}
