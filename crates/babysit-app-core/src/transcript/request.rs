//! The lifecycle of the requests an agent waits on the user for (items of
//! kind `request`, [`ItemBody::Request`]), common to every agent: when the
//! app first saw a pending one and so when it expires, which ones are
//! pending and which were answered, and the ones found open before the
//! transcript or kept from an earlier visit (see [`crate::agent::request`]).
//!
//! What is the agent's stays with its backend: which of its records are
//! requests and what they ask ([`RequestHead`], through
//! [`crate::agent::AgentId::request_head`]), when they close with its runs
//! and what its own clock says of their timeouts (its reducer), and how
//! an answer is encoded and read back
//! ([`crate::agent::AgentId::answer_of`]).

use std::collections::HashMap;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use super::{ItemBody, Transcript, next_rev};
use crate::agent::request::{Answer, PendingRequest};

/// What the backend reads from a request record: what the request asks
/// and how long the agent waits for its answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    /// What kind of answer it takes: `select`, `confirm`, `input`,
    /// `editor` (see [`Answer::fits`]).
    pub method: String,
    /// Milliseconds after which the agent resolves it on its own; `None`
    /// when it waits for as long as it takes.
    pub timeout: Option<u64>,
}

impl Transcript {
    /// A request the agent waits on now, from its record `raw`; `in_run`:
    /// asked inside a run (see [`ItemBody::Request`]).
    pub(crate) fn push_request(
        &mut self,
        request_id: String,
        head: RequestHead,
        raw: Value,
        in_run: bool,
    ) {
        self.push(ItemBody::Request {
            request_id,
            method: head.method,
            timeout: head.timeout,
            raw,
            response: None,
            in_run,
            expires_at: None,
            followed_at: None,
            elapsed: 0,
        });
    }

    /// The pending requests `which` selects (by whether they were asked
    /// inside a run) end as `closed`: the agent no longer waits for them.
    pub(crate) fn close_requests(&mut self, which: impl Fn(bool) -> bool) {
        for item in &mut self.items {
            if let ItemBody::Request {
                response, in_run, ..
            } = &mut item.body
                && response.is_none()
                && which(*in_run)
            {
                *response = Some(Ended::Closed);
                item.rev = next_rev();
            }
        }
    }

    /// The app sees the pending requests now (`now`, milliseconds since
    /// the epoch, the app's clock): a request with a timeout and no bound
    /// yet expires at the latest after its timeout (less the time known to
    /// have passed since it) from now. The engine calls this after applying
    /// output, so a request that arrives live expires when the agent
    /// resolves it, whatever the agent's clock says.
    pub fn stamp_requests(&mut self, now: u64) {
        for item in &mut self.items {
            if let ItemBody::Request {
                timeout: Some(timeout),
                response: None,
                expires_at: expires_at @ None,
                elapsed,
                ..
            } = &mut item.body
            {
                *expires_at = Some(now.saturating_add(timeout.saturating_sub(*elapsed)));
                item.rev = next_rev();
            }
        }
    }

    /// Gives the pending requests without an expiry the one the same
    /// request (by request id) has in `old`, the transcript this one
    /// replaces, rebuilt from the same output and more: when the app saw a
    /// request is not in the output, so [`Transcript::stamp_requests`]
    /// would give it a fresh timeout from now, and one that had timed out
    /// would wait again.
    pub fn carry_request_stamps(&mut self, old: &Transcript) {
        let stamps = old.request_stamps();
        self.restore_request_stamps(&stamps);
    }

    /// The expiry of every request that has one, by request id (see
    /// [`Transcript::stamp_requests`]).
    pub fn request_stamps(&self) -> HashMap<&str, u64> {
        self.items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::Request {
                    request_id,
                    expires_at: Some(at),
                    ..
                } => Some((request_id.as_str(), *at)),
                _ => None,
            })
            .collect()
    }

    /// Gives the pending requests without an expiry the one `stamps` has
    /// for their request id: when the app first saw them, kept apart from
    /// the output they were rebuilt from (see
    /// [`Transcript::carry_request_stamps`]).
    pub fn restore_request_stamps(&mut self, stamps: &HashMap<&str, u64>) {
        for item in &mut self.items {
            if let ItemBody::Request {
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

    /// Marks the pending requests whose timeout has passed at `now`
    /// (milliseconds since the epoch) `timed out`. Returns when the next
    /// pending one expires, if any does.
    pub fn expire_requests(&mut self, now: u64) -> Option<u64> {
        let mut next: Option<u64> = None;
        for item in &mut self.items {
            if let ItemBody::Request {
                response: response @ None,
                expires_at: Some(at),
                ..
            } = &mut item.body
            {
                if *at <= now {
                    *response = Some(Ended::TimedOut);
                    item.rev = next_rev();
                } else {
                    next = Some(next.map_or(*at, |n| n.min(*at)));
                }
            }
        }
        next
    }

    /// Some request waits for an answer.
    pub fn has_pending_request(&self) -> bool {
        self.items
            .iter()
            .any(|i| matches!(i.body, ItemBody::Request { response: None, .. }))
    }

    /// The request `request_id`: its method and whether it is pending.
    pub fn request(&self, request_id: &str) -> Option<(&str, bool)> {
        self.items.iter().rev().find_map(|i| match &i.body {
            ItemBody::Request {
                request_id: id,
                method,
                response,
                ..
            } if id == request_id => Some((method.as_str(), response.is_none())),
            _ => None,
        })
    }

    /// Adds the requests found open in the output before a session's
    /// window ([`crate::agent::RequestScan`]), or kept from an earlier
    /// visit, that the transcript does not show yet. A record its agent
    /// does not read as a request ([`crate::agent::AgentId::request_head`])
    /// is left out.
    pub fn add_open_requests(&mut self, requests: &[PendingRequest]) {
        for d in requests {
            let Some(head) = self.agent().request_head(&d.record) else {
                continue;
            };
            if self.request(d.id()).is_some() {
                continue;
            }
            self.push(ItemBody::Request {
                request_id: d.id.clone(),
                method: head.method,
                timeout: head.timeout,
                raw: d.record.clone(),
                response: None,
                in_run: d.in_run,
                expires_at: d.expires_at,
                followed_at: None,
                elapsed: d.elapsed,
            });
        }
    }

    /// The pending requests, to show again when the session is opened
    /// again (see [`crate::agent::RequestScan::restore`]).
    pub fn pending_requests(&self) -> Vec<PendingRequest> {
        self.items
            .iter()
            .filter_map(|i| match &i.body {
                ItemBody::Request {
                    request_id,
                    raw,
                    response: None,
                    in_run,
                    expires_at,
                    elapsed,
                    ..
                } => Some(PendingRequest {
                    id: request_id.clone(),
                    record: raw.clone(),
                    in_run: *in_run,
                    elapsed: *elapsed,
                    expires_at: *expires_at,
                }),
                _ => None,
            })
            .collect()
    }

    /// Records that the app answered request `request_id` with `answer`,
    /// the answer as written, in the agent's format (as the outbox and the
    /// engine's answered requests keep it; its backend reads it,
    /// [`crate::agent::AgentId::answer_of`]). Returns false when no such
    /// request waits: one that already ended (answered, closed or timed
    /// out) keeps how it ended.
    pub fn request_answered(&mut self, request_id: &str, answer: &Value) -> bool {
        let how = Ended::by(self.agent().answer_of(answer));
        for item in self.items.iter_mut().rev() {
            if let ItemBody::Request {
                request_id: id,
                response: response @ None,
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
}

/// How a request ended ([`ItemBody::Request`]'s `response`).
#[derive(Debug, Clone, PartialEq, Serialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Ended {
    /// The user cancelled it.
    Cancelled,
    /// The user confirmed it or did not.
    Confirmed { yes: bool },
    /// The user answered it.
    Answered {
        /// The answer; absent when it could not be read.
        value: Option<String>,
    },
    /// Its run settled or the session ended: the agent no longer waits.
    Closed,
    /// Its timeout passed.
    TimedOut,
}

impl Ended {
    /// By `answer`; `None`: one its backend could not read.
    fn by(answer: Option<Answer>) -> Self {
        match answer {
            Some(Answer::Cancelled) => Self::Cancelled,
            Some(Answer::Confirmed(yes)) => Self::Confirmed { yes },
            Some(Answer::Value(v)) => Self::Answered { value: Some(v) },
            None => Self::Answered { value: None },
        }
    }

    /// It in plain words.
    pub fn plain(&self) -> String {
        match self {
            Self::Cancelled => "cancelled".to_owned(),
            Self::Confirmed { yes } => format!("confirmed: {yes}"),
            Self::Answered { value: Some(v) } => format!("answered: {v}"),
            Self::Answered { value: None } => "answered".to_owned(),
            Self::Closed => "closed".to_owned(),
            Self::TimedOut => "timed out".to_owned(),
        }
    }
}
