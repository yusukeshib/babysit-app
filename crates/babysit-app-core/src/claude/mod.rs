//! Claude Code: an example agent backend ([`crate::agent`]) for sessions
//! that run `claude -p --output-format stream-json`, to show that the
//! backend seam takes a second agent. Not full Claude Code support: it is
//! written from the documented stream-json format (not verified against a
//! real CLI), and has no interrupt and no permission prompts (their
//! control protocol is not officially documented).
//!
//! - [`detect`]: how a session is recognised as Claude's, and when the app
//!   controls it (`claude` run directly with stream-json input).
//! - [`agent`]: Claude as a backend: capabilities (prompts only), the
//!   prompt as a stream-json user message, what the engine needs to know
//!   about a line.
//! - [`reducer`]: the stream-json lines into the common transcript
//!   ([`crate::transcript`]), and what only a Claude transcript keeps
//!   ([`ClaudeState`]).
//!
//! A controlled session follows the [`crate::agent::ControlPath::KeyedSend`]
//! path: the read-only driver follows its output, and prompts go only
//! through the outbox (`babysit send --key`); an entry leaves once
//! written, as Claude answers no message by an id.

pub mod agent;
pub mod detect;
pub mod reducer;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

pub use self::reducer::ClaudeState;

/// `$.current.claude`: what only a Claude transcript shows besides its
/// items and the common status line. Empty for now: present (an object)
/// means the transcript is Claude's.
#[derive(Debug, Serialize, JsonSchema)]
pub struct ClaudeData {}

/// The line types a Claude transcript omits: the only ones it does not
/// show (`docs/design.md`, Transparency above all), each a duplicate of
/// what it shows. Partial messages (`--include-partial-messages`): the
/// complete `assistant` lines repeat their content. The generic reading
/// of output ([`crate::tail`]) is given them to leave out when babysit can
/// ([`TRANSCRIPT_SKIP`]); the reducer ignores them otherwise.
pub const IGNORED: &[&str] = &["stream_event"];

/// The lines a Claude transcript leaves out when it reads the output
/// ([`crate::transport::LogFilter::skip`]): [`IGNORED`]. A babysit that
/// cannot leave them out sends them, and the reducer ignores them.
pub const TRANSCRIPT_SKIP: &[&str] = &["type=stream_event"];

/// One line of a Claude session's output.
#[derive(Debug, Clone, PartialEq)]
pub enum Line {
    /// A JSON object.
    Json(Box<Value>),
    /// Anything else: stderr diagnostics, non-JSON or non-object lines.
    Text(String),
}

impl Line {
    /// Parses one framed line (without its LF).
    pub fn parse(bytes: &[u8]) -> Line {
        match serde_json::from_slice::<Value>(bytes) {
            Ok(value @ Value::Object(_)) => Line::Json(Box::new(value)),
            _ => Line::Text(String::from_utf8_lossy(bytes).into_owned()),
        }
    }

    /// The line's top-level `type`.
    pub fn type_name(&self) -> Option<&str> {
        match self {
            Line::Json(v) => v.get("type").and_then(Value::as_str),
            Line::Text(_) => None,
        }
    }
}

/// The text of an API message's `content` (a string, or its text blocks
/// joined with blank lines); `None` without any.
pub(crate) fn message_text(message: &Value) -> Option<String> {
    let text = match message.get("content")? {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b["type"] == "text")
            .filter_map(|b| b["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => return None,
    };
    (!text.is_empty()).then_some(text)
}

#[cfg(test)]
mod independence {
    /// The Claude backend uses nothing of pi's: what both need lives in
    /// [`crate::agent`] (e.g. [`crate::agent::status`]).
    #[test]
    fn no_pi_imports() {
        let sources = [
            ("mod.rs", include_str!("mod.rs")),
            ("agent.rs", include_str!("agent.rs")),
            ("detect.rs", include_str!("detect.rs")),
            ("reducer.rs", include_str!("reducer.rs")),
            ("reducer/tests.rs", include_str!("reducer/tests.rs")),
        ];
        let needles = [concat!("crate", "::pi"), concat!("super::super", "::pi")];
        for (file, text) in sources {
            for needle in needles {
                assert!(!text.contains(needle), "claude/{file} uses {needle}");
            }
        }
    }
}
