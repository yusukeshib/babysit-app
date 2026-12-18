//! Requests an agent waits on the user for, in a shape common to every
//! agent: pi's extension dialogs (`select`, `confirm`, `input`, `editor`)
//! today; Claude Code's permission prompts (`control_request`
//! `can_use_tool`, a `confirm`) fit the same shape (a follow-up).
//!
//! The engine runs their lifecycle without knowing the agent: a request id
//! the agent waits on, shown as a transcript item of kind `request`
//! ([`crate::transcript::ItemBody::Request`]), answered with an [`Answer`]
//! (the `answer_dialog` action's vocabulary) through the outbox, answered
//! ids remembered, requests kept while their session is left
//! ([`PendingRequest`], `dialogs.json`) and found open in output before a
//! session's window ([`RequestScan`]). The backend supplies what is the
//! agent's: how a request record becomes an item, and how an answer is
//! encoded ([`super::AgentCommand::Answer`]).

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// A request which may still wait for its answer: found in the output
/// before a session's window ([`RequestScan`]), or kept by the engine from
/// an earlier visit ([`crate::transcript::Transcript::pending_requests`]).
#[derive(Debug, Clone, PartialEq)]
pub struct PendingRequest {
    /// The request id the answer must carry.
    pub id: String,
    /// The agent's request record (pi's `extension_ui_request`).
    pub record: Value,
    /// See [`crate::transcript::ItemBody::Request`]'s `in_run`.
    pub in_run: bool,
    /// See [`crate::transcript::ItemBody::Request`]'s `elapsed`.
    pub elapsed: u64,
    /// See [`crate::transcript::ItemBody::Request`]'s `expires_at` (the
    /// app's clock; `None` until the app saw it).
    pub expires_at: Option<u64>,
}

impl PendingRequest {
    /// The request id.
    pub fn id(&self) -> &str {
        &self.id
    }
}

/// What some output (the end of the output before a session's window, the
/// window and what was read since, until it is reported) says about
/// requests.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct RequestScan {
    /// The requests it leaves open.
    pub open: Vec<PendingRequest>,
    /// The ids of every request asked in it, open or not.
    pub asked: HashSet<String>,
    /// A run settled in it.
    pub settled: bool,
}

impl RequestScan {
    /// Adds `kept`, requests left pending in an earlier visit of the
    /// session, before the open ones, unless this output decides them
    /// (one it asked is open only when it says so) or closes them: they
    /// were asked before any of it, so a run settling in it is theirs
    /// when they were asked in a run.
    pub fn restore(&mut self, kept: Vec<PendingRequest>) {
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

/// An answer to a request (`answer_dialog`): `value` (select, input,
/// editor), `confirmed` (confirm; a permission prompt's allow or deny) or
/// `cancelled` (any request).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Answer {
    Value(String),
    Confirmed(bool),
    Cancelled,
}

impl Answer {
    /// Whether a request of `method` takes this answer: `value` for
    /// select, input and editor, `confirmed` for confirm, `cancelled` for
    /// all.
    pub fn fits(&self, method: &str) -> bool {
        match self {
            Answer::Cancelled => true,
            Answer::Confirmed(_) => method == "confirm",
            Answer::Value(_) => matches!(method, "select" | "input" | "editor"),
        }
    }

    /// What a request of `method` takes (for messages).
    pub fn expected(method: &str) -> &'static str {
        match method {
            "confirm" => "`confirmed` (true or false) or `cancelled`",
            _ => "`value` (text) or `cancelled`",
        }
    }

    /// The answer as a field (`value`, `confirmed` or `cancelled`) and its
    /// value, as pi's `extension_ui_response` carries it.
    pub fn field(&self) -> (&'static str, Value) {
        match self {
            Answer::Value(v) => ("value", json!(v)),
            Answer::Confirmed(c) => ("confirmed", json!(c)),
            Answer::Cancelled => ("cancelled", json!(true)),
        }
    }
}
