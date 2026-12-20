//! The outbox: prompts and dialog answers on their way to deck sessions,
//! sent whether or not the session's attachment works.
//!
//! `send_prompt` and `answer_dialog` queue an entry and answer at once (the
//! composer empties); nothing waits for a connection. Each entry has a key
//! of this client's own, which is also the prompt's pi command id (a dialog
//! answer's id is pi's request id), and is sent with `babysit send --key`
//! ([`Transport::send_keyed`]): one short call, no attachment needed, so a
//! station stop's half minute of network is enough. The same key is sent
//! again for as long as babysit cannot say that nothing was written (no
//! answer, or `written: "none"`), backing off from [`RETRY_FIRST`],
//! doubling, to [`RETRY_MAX`]; the engine's wake (the network may work
//! again) ends the pause at once and starts the backoff over: babysit
//! writes a key at most once, so a command is never written twice. Entries of a session go one at a time, in order; sessions do not
//! wait for each other, and delivery goes on whichever session is open.
//!
//! An entry is `queued`, `sending` (a call is out), `written` (babysit says
//! pi's stdin has it) or `failed`; it leaves the outbox when pi accepts it
//! (the response to its id says `success`, and pi's own user message
//! replaces it in the transcript), when it is cancelled, or, written, when
//! that can no longer be seen: a dialog answer (pi does not answer one),
//! a prompt of a session that is not open (or that starts over from
//! a window at the end of its output, which may start after the
//! response), and any entry of an agent that answers nothing by an id
//! ([`Capabilities::acks_by_id`](crate::agent::Capabilities::acks_by_id)
//! false: Claude), which leaves once written. Responses come through
//! the open session's driver, which takes them as its own
//! ([`Controller::expect_response`](crate::agent::Controller::expect_response)).
//!
//! A prompt can be sent to a session that is not open, too (`send_prompt`
//! naming it, see [`super::Action::any_session_target`]): the engine checks
//! that session's list row instead of the open session's connection (a
//! listed session the app controls whose row does not say it ended, see
//! [`Engine::row_refusal`]), and queues the entry in the format of the
//! agent the row says it runs. Nothing opens and nothing attaches: it is
//! sent with `babysit send --key` like any entry, and leaves once written,
//! as above. Unlike the open session's, its acceptance by the agent is not
//! seen: written is as far as the outbox follows it. A prompt too long for
//! one argument is refused (there is no live path), and so is one for a
//! session whose babysit is known to have no keyed send (see Older
//! babysit). `$.outbox` shows every session's entries.
//!
//! Every prompt says `streamingBehavior: "steer"`: pi 1.9.0 uses it only
//! while a run streams (its `AgentSession.prompt` queues a steer then, and
//! otherwise starts a run, ignoring it), so pi itself decides, when the
//! prompt arrives, whether it steers the run or starts a new one.
//!
//! - **Rechecked when sent**: an entry whose session's row ended (or
//!   started again) fails (`failed`, its text kept), and so does a dialog
//!   answer whose dialog is known not to wait any more, an entry whose
//!   session its host's complete list does not have (`session not found`,
//!   see [`Engine::absent_from_list`]), and one whose host the app no
//!   longer follows ([`super::list::SessionList::host_untracked`]).
//!   babysit's answer to a send to a session that does not run (or does
//!   not exist) is no different from other failures that wrote nothing
//!   (`written: "none"`, told apart by its text only, which is for
//!   people), so such a send is tried again until the list says so.
//!   Entries never expire and are sent however old they are.
//! - **Partly written** (`written: "maybe"`): it may also have been written
//!   whole. It fails (pi's response, if it comes, still accepts it) and
//!   holds the entries after it. Retrying it first ends the line that may
//!   be torn with a lone newline (sent with a key of its own; pi takes an
//!   empty line for a bad command), then sends it with a new key and a new
//!   command id. babysit is not asked to close lines: it knows nothing of
//!   pi's JSONL.
//! - **Cancel**: a queued or failed entry that was certainly not written
//!   is cancelled at once (offline too) and its text goes back to the
//!   composer. A `sending` one cannot be called back: the cancel waits
//!   for that call, and is honoured only when it wrote nothing (it is not
//!   tried again); written, the cancel says it could not be. An entry that
//!   may have been written (a try had no answer, or babysit says part of
//!   it may have been written) is never shown as cancelled: babysit has
//!   no way to ask whether a key was written without sending it, so the
//!   cancel stops it from being sent again and leaves it `failed`, saying
//!   that it may have been sent, with its text (to copy, or to retry with
//!   a new key); the composer does not get it back, and the cancel's
//!   answer says so. Cancelled again, such a failed entry is dismissed:
//!   it leaves, its text with it.
//! - **Older babysit**: a host whose CLI rejects `--key` (a usage error) or
//!   a session whose worker predates it (`unsupported: "key"`) falls back,
//!   for that session, to the attachment: an entry is written with the
//!   driver's commands only while the session is open and live, and fails
//!   when that write fails (never tried again on its own); an entry of a
//!   session that is not open waits until it is opened. An agent
//!   without an attachment ([`ControlPath::KeyedSend`]) has no such
//!   fallback: its entries fail.
//!
//! Each entry knows its session's agent (the store keeps it as `agent`,
//! left out for pi, so entries stored before it restore as pi's).
//!
//! Commands too long for one argument (more than [`MAX_COMMAND`]) do not
//! go through the outbox: they take the live path, as do `abort`,
//! `dequeue` and the definition's `send_rpc` (a session without one, on
//! the [`ControlPath::KeyedSend`] path, refuses them). A live-path prompt
//! is refused while the session has unsent entries, which it would
//! overtake.
//!
//! The store keeps the entries not written yet across runs (see
//! [`super::store`] and [`Outbox::restore`]). An entry kept from an earlier
//! run, or queued for a session opened from a stored row, is sent only
//! once this run's list of its host says whether its session still runs;
//! one of a session that list does not have, once its row or the host's
//! ended rows are there (the list leaves out sessions that ended before
//! its stream started until then).

use std::cell::RefCell;
use std::collections::{BTreeSet, HashSet};
use std::rc::Weak;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{Value, json};

use super::open::Body;
use super::{Engine, Reply};
use crate::agent::{
    AgentCommand, AgentId, Answer, Command, CommandResponse, ControlPath, Encoded, RawKind,
    client_prefix,
};
use crate::driver::{ConnState, NoticeLevel, exit_text};
use crate::transport::{KeyedSend, SessionInfo, SessionRef, Transport as _, is_usage_error};

/// The longest command (its JSON line) the outbox sends: `babysit send`
/// takes the text as one argument, and Linux takes at most 128 KiB in one.
pub(super) const MAX_COMMAND: usize = 100 * 1024;

/// The first pause before an entry is sent again (short in tests).
const RETRY_FIRST: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(1)
};
/// The longest pause before an entry is sent again. A failure that lasts
/// (a host that is off, a session that no longer runs) costs a call a
/// minute; a network that works again (a train in a station) is not
/// waited out: the wake ends the pause.
const RETRY_MAX: Duration = if cfg!(test) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(60)
};

/// What a cancel of an entry that may have been written answers (see the
/// [module](self), Cancel).
const MAYBE_SENT: &str = "not cancelled: it may have been sent already (it stays in the list, \
                          failed, with its text)";

/// The engine's outbox (see the [module](self)).
pub(super) struct Outbox {
    /// Keys are `<prefix>-out-<n>`.
    prefix: String,
    next: u64,
    /// Every session's entries, in the order they were queued.
    pub(super) entries: Vec<Entry>,
    /// Sessions whose babysit does not take `send --key`: their entries are
    /// written over the attachment.
    unkeyed: HashSet<SessionRef>,
    /// Sessions whose input may end inside a line (a send was partly
    /// written): the next keyed send there is a lone newline first.
    torn: HashSet<SessionRef>,
    /// Sessions with a delivery task.
    delivering: HashSet<SessionRef>,
    /// Sessions whose entries wait for their row (see
    /// [`Engine::next_job`]).
    held: HashSet<SessionRef>,
}

impl Default for Outbox {
    fn default() -> Self {
        Self {
            prefix: client_prefix(),
            next: 1,
            entries: Vec::new(),
            unkeyed: HashSet::new(),
            torn: HashSet::new(),
            delivering: HashSet::new(),
            held: HashSet::new(),
        }
    }
}

impl Outbox {
    /// A key no other send of this client (of any session) has.
    fn new_key(&mut self) -> String {
        let key = format!("{}-out-{}", self.prefix, self.next);
        self.next += 1;
        key
    }

    fn find(&self, key: &str) -> Option<usize> {
        self.entries.iter().position(|e| e.key == key)
    }

    /// Whether `session` had a list row when one of its entries was queued
    /// (see [`Engine::absent_from_list`]).
    fn had_row(&self, session: &SessionRef) -> bool {
        self.entries
            .iter()
            .any(|e| e.session == *session && e.started_at.is_some())
    }

    /// `session` has entries (`failed`: failed ones).
    pub(super) fn has_entries(&self, session: &SessionRef, failed: bool) -> bool {
        self.entries.iter().any(|e| {
            e.session == *session && (!failed || matches!(e.state, EntryState::Failed { .. }))
        })
    }

    /// `session`'s babysit does not take `send --key`: its entries are
    /// written over the open session's attachment only.
    pub(super) fn is_unkeyed(&self, session: &SessionRef) -> bool {
        self.unkeyed.contains(session)
    }

    /// `session` has entries that will still be sent (queued or sending).
    pub(super) fn has_unsent(&self, session: &SessionRef) -> bool {
        self.entries
            .iter()
            .any(|e| e.session == *session && e.state.unsent())
    }

    /// What the store keeps (see [`super::store`]): the entries not written
    /// yet, in order, and the sessions whose input may be torn. Written
    /// ones are not kept: their responses cannot be seen after a restart
    /// (no session is open then), as for a session switched away from.
    pub(super) fn saved(&self) -> Value {
        let entries: Vec<Value> = self
            .entries
            .iter()
            .filter_map(|e| {
                let (state, error, maybe) = match &e.state {
                    EntryState::Queued => ("queued", None, false),
                    EntryState::Sending => ("sending", None, false),
                    EntryState::Failed { error, maybe } => ("failed", Some(error), *maybe),
                    EntryState::Written => return None,
                };
                let request_id = match &e.kind {
                    EntryKind::Prompt => None,
                    EntryKind::Answer { request_id } => Some(request_id),
                };
                let mut saved = json!({
                    "key": e.key,
                    "host": e.session.host,
                    "id": e.session.id,
                    "started_at": e.started_at,
                    "request_id": request_id,
                    "rpc": e.rpc,
                    "text": e.text,
                    "state": state,
                    "error": error,
                    "maybe": maybe,
                    "uncertain": e.uncertain,
                    "cancel": e.cancel.is_some(),
                });
                // Left out for pi: entries without it are pi's (stored
                // before there were other agents).
                if e.agent != AgentId::Pi {
                    saved["agent"] = json!(e.agent.name());
                }
                Some(saved)
            })
            .collect();
        let torn: std::collections::BTreeSet<&SessionRef> = self.torn.iter().collect();
        json!({ "entries": entries, "torn": torn })
    }

    /// Takes in the entries the store kept (see [`Self::saved`]), before
    /// any of this run, with their keys (another process's, which this
    /// one's never equal). One that was being sent may have been written:
    /// it is queued again, uncertain, and sent with the same key, which
    /// babysit writes at most once. One whose cancel waited for that send
    /// fails instead: sent again, it might be written although cancelled.
    /// What cannot be read is left out (counted in the result).
    pub(super) fn restore(&mut self, v: &Value) -> Restored {
        let mut out = Restored::default();
        let mut entries = Vec::new();
        for e in v
            .get("entries")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            match restore_entry(e) {
                Some(entry) => {
                    if let (EntryKind::Answer { request_id }, true) =
                        (&entry.kind, entry.state.unsent())
                    {
                        out.answering.push(request_id.clone());
                    }
                    out.hosts.insert(entry.session.host.clone());
                    entries.push(entry);
                }
                None => out.dropped += 1,
            }
        }
        for s in v
            .get("torn")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Ok(s) = serde_json::from_value::<SessionRef>(s.clone()) {
                out.hosts.insert(s.host.clone());
                self.torn.insert(s);
            }
        }
        entries.append(&mut self.entries);
        self.entries = entries;
        out
    }
}

/// What [`Outbox::restore`] took in.
#[derive(Default)]
pub(super) struct Restored {
    /// The hosts of the entries' sessions.
    pub(super) hosts: std::collections::BTreeSet<String>,
    /// The dialogs answers are on their way to.
    pub(super) answering: Vec<String>,
    /// Entries that could not be read.
    pub(super) dropped: usize,
}

/// An entry the store kept (see [`Outbox::restore`]); `None` when it cannot
/// be read.
fn restore_entry(v: &Value) -> Option<Entry> {
    let s = |k: &str| v.get(k).and_then(Value::as_str).map(str::to_owned);
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    let key = s("key").filter(|k| !k.is_empty())?;
    let session = SessionRef::new(s("host")?, s("id")?);
    // pi's without one; an agent this version does not know cannot be
    // sent.
    let agent = match v.get("agent") {
        None | Some(Value::Null) => AgentId::Pi,
        Some(a) => AgentId::from_name(a.as_str()?)?,
    };
    let kind = match s("request_id") {
        Some(request_id) => EntryKind::Answer { request_id },
        None => EntryKind::Prompt,
    };
    let rpc = v.get("rpc").filter(|r| r.is_object())?.clone();
    let mut uncertain = flag("uncertain");
    let state = match s("state")?.as_str() {
        "queued" => EntryState::Queued,
        "sending" if flag("cancel") => {
            uncertain = true;
            EntryState::Failed {
                error: "cancelled while it was being sent, then the app stopped: it may have \
                        been sent"
                    .into(),
                maybe: false,
            }
        }
        "sending" => {
            uncertain = true;
            EntryState::Queued
        }
        "failed" => EntryState::Failed {
            error: s("error").unwrap_or_else(|| "failed".into()),
            maybe: flag("maybe"),
        },
        _ => return None,
    };
    Some(Entry {
        key,
        session,
        agent,
        started_at: s("started_at"),
        kind,
        rpc,
        text: s("text")?,
        state,
        uncertain,
        retrying: None,
        cancel: None,
        uncancelled: false,
    })
}

/// A prompt or dialog answer in the outbox.
pub(super) struct Entry {
    /// The `babysit send --key` key; a prompt's command id too. A new one
    /// only when a failed entry is retried.
    pub(super) key: String,
    pub(super) session: SessionRef,
    /// The agent the session runs (what its command is in, and whether an
    /// answer accepts it).
    agent: AgentId,
    /// The session's start when it was queued (its list row's): a session
    /// that started again since is not the one it was meant for.
    started_at: Option<String>,
    kind: EntryKind,
    /// The command, in the agent's format.
    rpc: Value,
    /// What it shows: the prompt, or the answer.
    text: String,
    pub(super) state: EntryState,
    /// A try had no answer: it may have been written (the same key keeps
    /// it from being written twice).
    uncertain: bool,
    /// Why the last try wrote nothing, while it is tried again.
    retrying: Option<String>,
    /// A cancel waiting for the call that is out (`sending`).
    cancel: Option<Reply>,
    /// It was sent although cancelled.
    uncancelled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum EntryKind {
    Prompt,
    Answer { request_id: String },
}

impl Entry {
    /// Whether it may have been written to the agent although no try said
    /// it was: a try had no answer, or part of it may have been written.
    /// A cancel cannot take such an entry back (see the [module](self)).
    fn may_be_sent(&self) -> bool {
        self.uncertain || matches!(self.state, EntryState::Failed { maybe: true, .. })
    }
}

/// Where an [`Entry`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum EntryState {
    Queued,
    /// A call is out (or, on the live path, a write).
    Sending,
    /// babysit (or the attachment) wrote it to pi's stdin.
    Written,
    /// Not sent, with why; `maybe`: part of it may have been written.
    Failed {
        error: String,
        maybe: bool,
    },
}

impl EntryState {
    fn unsent(&self) -> bool {
        matches!(self, EntryState::Queued | EntryState::Sending)
    }
}

/// One `babysit send --key`: an entry's command, or the newline that ends
/// a torn line (`entry` `None`).
struct Job {
    key: String,
    text: String,
    entry: Option<String>,
}

/// An entry of `$.outbox`: one of any session's, with its session.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OutboxEntryData {
    /// Its session's host.
    host: String,
    /// Its session's id.
    id: String,
    #[serde(flatten)]
    item: OutboxItemData,
}

/// An entry of `$.session.outbox`.
#[derive(Debug, Serialize, JsonSchema)]
pub struct OutboxItemData {
    /// Its key, for `cancel_outbox` and `retry_outbox`.
    key: String,
    /// prompt or answer (to a dialog).
    kind: &'static str,
    /// The prompt, or the dialog's answer.
    text: String,
    /// queued, sending, sent (written to pi, not accepted yet) or failed.
    state: &'static str,
    /// One flag per state.
    queued: bool,
    sending: bool,
    sent: bool,
    failed: bool,
    /// The state for people, e.g. `waiting to send`, `sending…`, `sent`
    /// or why it failed.
    state_text: String,
    /// `cancel_outbox` applies (queued, sending without a cancel pending,
    /// failed).
    can_cancel: bool,
    /// `retry_outbox` applies (failed, and the session still takes
    /// entries).
    can_retry: bool,
}

/// The JSON line of `rpc` as `babysit send` takes it (babysit adds the
/// newline).
fn line_of(rpc: &Value) -> String {
    serde_json::to_string(rpc).expect("serializable")
}

/// How an answer shows in the outbox.
fn answer_text(answer: &Answer) -> String {
    match answer {
        Answer::Value(v) => format!("answer: {v}"),
        Answer::Confirmed(true) => "answer: confirm".into(),
        Answer::Confirmed(false) => "answer: deny".into(),
        Answer::Cancelled => "answer: cancel".into(),
    }
}

/// Why an entry fails whose session its host's complete list does not have
/// (see [`Engine::absent_from_list`]).
const NOT_FOUND: &str = "not sent: session not found";

/// Why an entry fails whose host the app no longer follows (see
/// [`super::list::SessionList::host_untracked`]).
fn untracked(host: &str) -> String {
    format!(
        "not sent: {} is no longer among the hosts",
        crate::sessions::host_name(host)
    )
}

/// Why an entry for a session started at `started_at` can no longer be
/// sent to the session of `row`: it ended, or started again.
fn row_gone(row: &SessionInfo, started_at: &Option<String>) -> Option<String> {
    if let Some(s) = row.ended_status() {
        return Some(format!("not sent: the session ended ({})", exit_text(&s)));
    }
    if started_at.is_some() && row.started_at.is_some() && row.started_at != *started_at {
        return Some("not sent: the session started again".into());
    }
    None
}

impl Engine {
    /// The open session takes outbox entries: a controlled session that
    /// runs, opened with its driver (or waiting for this run's row, see
    /// [`super::open::OpenSession::unconfirmed`]), by an engine with a
    /// transport: a deck session (attached), or one taking keyed sends
    /// only (read by the read-only driver).
    pub(super) fn outbox_open(&self) -> Option<SessionRef> {
        self.outbox_open_as(false)
    }

    /// [`Self::outbox_open`]; `preview`: as it would be with a transport
    /// and the open session's driver (see [`super::Options::preview`]).
    pub(super) fn outbox_open_as(&self, preview: bool) -> Option<SessionRef> {
        let open = self.open.as_ref()?;
        let ended = self
            .list
            .live_row(&open.session)
            .is_some_and(|r| r.ended_status().is_some());
        let opened = match open.body {
            Body::Deck { .. } => open.conn.control,
            Body::Replay(_) => open.conn.keyed,
            Body::Process(_) => false,
        };
        let usable = (self.transport.is_some() || preview)
            && opened
            && (open.driver.is_some() || open.unconfirmed || preview)
            && !ended
            && !matches!(open.conn.state, ConnState::Exited(_));
        usable.then(|| open.session.clone())
    }

    /// The open session takes messages only through the outbox (no live
    /// path, see [`ControlPath::KeyedSend`]).
    fn keyed_only(&self) -> bool {
        self.open.as_ref().is_some_and(|o| o.conn.keyed)
    }

    /// Whether a live-path command of kind `kind` named `ty` (see
    /// [`Self::send`]) would overtake the open session's unsent entries: a
    /// prompt (or another message for the agent, as its backend describes
    /// it) while it has some. Returns why it is refused.
    pub(super) fn overtakes_outbox(&self, kind: &RawKind, ty: &str) -> Option<String> {
        if !matches!(kind, RawKind::Prompt { .. }) {
            return None;
        }
        self.overtakes_outbox_now(ty)
    }

    /// A prompt to the open session may steer a run (its agent's
    /// [`Capabilities::steer`](crate::agent::Capabilities::steer)).
    fn steers(&self) -> bool {
        self.open
            .as_ref()
            .is_some_and(|o| o.transcript.agent().capabilities().steer)
    }

    /// Sends a prompt to the open session through the outbox (see the
    /// [module](self)); answers once it is queued. A session that takes no
    /// entries (read-only, ended, no transport) and a prompt longer than
    /// [`MAX_COMMAND`] take the live path, which refuses what it cannot
    /// write now.
    pub(super) fn send_prompt(&mut self, text: &str, reply: Reply) {
        if text.trim().is_empty() {
            return self.done(reply, Err("send_prompt: empty prompt".into()));
        }
        let key = self.outbox.new_key();
        // Every outbox prompt may steer (pi reads that only while a run
        // streams, so it decides when the prompt arrives).
        let steer = self.steers();
        let prompt = |steer| AgentCommand::Prompt { text, steer };
        let encoded = match self.encode(prompt(steer), Some(&key)) {
            Ok((_, e)) => e,
            Err(text) => return self.done(reply, Err(text)),
        };
        let too_long = line_of(&encoded.value).len() > MAX_COMMAND;
        if too_long && self.keyed_only() {
            let label = self.open.as_ref().map_or("", |o| o.conn.class.label());
            let text = format!(
                "{label} sessions take no prompts longer than {} KiB: not sent",
                MAX_COMMAND / 1024
            );
            self.notify(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        if self.outbox_open().is_none() || too_long {
            // A steer only while the agent streams: the live path writes at
            // once.
            let streaming = self.open.as_ref().is_some_and(|o| o.transcript.streaming);
            return self.send(prompt(steer && streaming), reply);
        }
        self.queue(key, EntryKind::Prompt, encoded, text.to_owned());
        self.done(reply, Ok(json!({})));
    }

    /// Sends a prompt to `session`, which is not open, through the outbox,
    /// in the format of the agent its list row says it runs (its row was
    /// checked: see [`Engine::session_refusal`]); answers once it is
    /// queued. Its entry leaves once written (the agent's answer is read
    /// only on the open session's attachment). There is no live path: a
    /// prompt longer than [`MAX_COMMAND`] is refused.
    pub(super) fn send_prompt_elsewhere(&mut self, session: SessionRef, text: &str, reply: Reply) {
        if text.trim().is_empty() {
            return self.done(reply, Err("send_prompt: empty prompt".into()));
        }
        let agent = self.class_of(&session).transcript_agent();
        let key = self.outbox.new_key();
        let cmd = AgentCommand::Prompt {
            text,
            steer: agent.capabilities().steer,
        };
        let encoded = match agent.encode(cmd, Some(&key)) {
            Ok(e) => e,
            Err(crate::agent::Unsupported(why)) => {
                return self.done(reply, Err(format!("{why}: not sent")));
            }
        };
        if line_of(&encoded.value).len() > MAX_COMMAND {
            let text = format!(
                "a prompt longer than {} KiB is too long for a session that is not open \
                 ({} on {}): open it first: not sent",
                MAX_COMMAND / 1024,
                session.id,
                session.host
            );
            self.notify(NoticeLevel::Warning, text.clone());
            return self.done(reply, Err(text));
        }
        self.queue_for(
            session,
            agent,
            key,
            EntryKind::Prompt,
            encoded,
            text.to_owned(),
        );
        self.done(reply, Ok(json!({})));
    }

    /// Answers dialog `request_id` of the open session through the outbox
    /// (the dialog was checked: shown, pending, not being answered, and
    /// the answer fits). False when the outbox does not take it (see
    /// [`Self::send_prompt`]): the caller writes it on the live path.
    pub(super) fn queue_answer(
        &mut self,
        request_id: &str,
        answer: &Answer,
        reply: Reply,
    ) -> Result<(), Reply> {
        let cmd = AgentCommand::Answer { request_id, answer };
        let Ok((_, encoded)) = self.encode(cmd, None) else {
            // The live path says why.
            return Err(reply);
        };
        if self.outbox_open().is_none() || line_of(&encoded.value).len() > MAX_COMMAND {
            return Err(reply);
        }
        // Until it is sent (or fails, or is cancelled), another answer is
        // refused: pi takes only the first.
        self.answering.insert(request_id.to_owned());
        let key = self.outbox.new_key();
        let kind = EntryKind::Answer {
            request_id: request_id.to_owned(),
        };
        self.queue(key, kind, encoded, answer_text(answer));
        self.done(reply, Ok(json!({})));
        Ok(())
    }

    /// Queues an entry (`encoded`, its command) for the open session and
    /// starts its delivery.
    fn queue(&mut self, key: String, kind: EntryKind, encoded: Encoded, text: String) {
        let session = self.current_ref().expect("an open session");
        let agent = self
            .open
            .as_ref()
            .expect("an open session")
            .transcript
            .agent();
        self.queue_for(session, agent, key, kind, encoded, text);
    }

    /// Queues an entry (`encoded`, its command in `agent`'s format) for
    /// `session`, open or not, and starts its delivery.
    fn queue_for(
        &mut self,
        session: SessionRef,
        agent: AgentId,
        key: String,
        kind: EntryKind,
        encoded: Encoded,
        text: String,
    ) {
        let started_at = self.list.row(&session).and_then(|r| r.started_at.clone());
        // The agent answers a prompt by its id (the key); pi never answers
        // a dialog answer.
        if encoded.expects_response {
            self.expect_responses(&session, std::slice::from_ref(&key));
        }
        let rpc = encoded.value;
        self.outbox.entries.push(Entry {
            key,
            session: session.clone(),
            agent,
            started_at,
            kind,
            rpc,
            text,
            state: EntryState::Queued,
            uncertain: false,
            retrying: None,
            cancel: None,
            uncancelled: false,
        });
        self.pump_outbox(&session);
        // Written at once: until then, it is in memory only.
        self.flush_store(false, None);
        self.mark();
    }

    /// The open session's driver takes the responses to `keys` as its own,
    /// when `session` is open with one.
    fn expect_responses(&mut self, session: &SessionRef, keys: &[String]) {
        if let Some(open) = self.open.as_ref().filter(|o| o.session == *session)
            && let Body::Deck { controller, .. } = &open.body
        {
            for key in keys {
                controller.expect_response(key);
            }
        }
    }

    /// The open session was (re)opened: its driver takes the responses to
    /// its entries' prompts as its own, and a fallback session's entries
    /// wait for it to be live.
    pub(super) fn outbox_opened(&mut self) {
        let Some(session) = self.current_ref() else {
            return;
        };
        self.expect_prompt_responses(&session);
        self.pump_outbox(&session);
    }

    /// The open session's driver takes the responses to `session`'s
    /// entries' prompts as its own.
    fn expect_prompt_responses(&mut self, session: &SessionRef) {
        let keys: Vec<String> = self
            .outbox
            .entries
            .iter()
            .filter(|e| e.session == *session && e.kind == EntryKind::Prompt)
            .map(|e| e.key.clone())
            .collect();
        self.expect_responses(session, &keys);
    }

    /// `session` is no longer open: its written prompts leave the outbox,
    /// since their responses will not be seen.
    pub(super) fn outbox_left(&mut self, session: &SessionRef) {
        self.outbox
            .entries
            .retain(|e| !(e.session == *session && e.state == EntryState::Written));
    }

    /// The open session starts over from a window at the end of its
    /// output, which may start after the responses to its written prompts:
    /// they leave the outbox (the window shows what pi took). Its driver
    /// forgot the ids it was given (their responses may be in what it
    /// skips), so it is given those of the prompts still on their way
    /// again.
    pub(super) fn outbox_resync(&mut self, session: &SessionRef) {
        self.outbox_left(session);
        self.expect_prompt_responses(session);
    }

    /// The rows changed (or `session`'s driver says it exited): entries of
    /// sessions that ended or started again, or that their host's complete
    /// list does not have, fail, and the written ones of those sessions
    /// leave (no response will come).
    pub(super) fn outbox_rows_changed(&mut self) {
        let sessions: HashSet<SessionRef> = self
            .outbox
            .entries
            .iter()
            .map(|e| e.session.clone())
            .collect();
        for session in sessions {
            self.fail_gone(&session);
            if self.absent_from_list(&session, self.outbox.had_row(&session)) {
                self.fail_unsent(&session, NOT_FOUND.into());
            }
        }
    }

    /// The host set changed: entries of sessions on hosts the app no
    /// longer follows fail (nothing would ever send them, or say that
    /// their sessions ended), and those waiting for their rows wait no
    /// more.
    pub(super) fn outbox_hosts_untracked(&mut self) {
        let sessions: HashSet<SessionRef> = self
            .outbox
            .entries
            .iter()
            .filter(|e| self.list.host_untracked(&e.session.host))
            .map(|e| e.session.clone())
            .collect();
        for session in sessions {
            self.outbox.held.remove(&session);
            self.fail_unsent(&session, untracked(&session.host));
        }
    }

    /// Forgets the outbox's state of sessions that are gone
    /// ([`Engine::session_gone`]), which nothing is sent to again: whether
    /// their input may be torn, and whether their babysit takes keyed
    /// sends.
    pub(super) fn outbox_prune(&mut self) {
        let torn: Vec<SessionRef> = self
            .outbox
            .torn
            .iter()
            .filter(|s| self.session_gone(s))
            .cloned()
            .collect();
        let unkeyed: Vec<SessionRef> = self
            .outbox
            .unkeyed
            .iter()
            .filter(|s| self.session_gone(s))
            .cloned()
            .collect();
        for s in &torn {
            self.outbox.torn.remove(s);
        }
        for s in &unkeyed {
            self.outbox.unkeyed.remove(s);
        }
        if !torn.is_empty() {
            self.store_touched();
        }
    }

    /// The lists of `hosts` arrived in this run: entries of their sessions
    /// kept from an earlier run go (or fail) as the rows now say.
    pub(super) fn outbox_hosts_listed(&mut self, hosts: &[String]) {
        if hosts.is_empty() {
            return;
        }
        let sessions: HashSet<SessionRef> = self
            .outbox
            .entries
            .iter()
            .filter(|e| hosts.contains(&e.session.host))
            .map(|e| e.session.clone())
            .collect();
        for session in sessions {
            self.pump_outbox(&session);
        }
    }

    /// The rows changed, or the ended rows of `hosts` arrived (`None`: of
    /// no host): sessions whose entries wait for their row (see
    /// [`Self::next_job`]) go on once it is there or their host's ended
    /// rows are in (without it there, their entries fail as not found when
    /// their host's list is complete, see [`Engine::absent_from_list`],
    /// and are sent as before the rows said anything otherwise).
    pub(super) fn outbox_held_rows_changed(&mut self, hosts: Option<&BTreeSet<String>>) {
        if self.outbox.held.is_empty() {
            return;
        }
        let ready: Vec<SessionRef> = self
            .outbox
            .held
            .iter()
            .filter(|s| self.list.is_listed(s) || hosts.is_some_and(|h| h.contains(&s.host)))
            .cloned()
            .collect();
        for session in ready {
            self.outbox.held.remove(&session);
            self.pump_outbox(&session);
        }
    }

    /// The open session's driver says `session` exited.
    pub(super) fn outbox_exited(&mut self, session: &SessionRef) {
        self.fail_unsent(session, "not sent: the session ended".into());
    }

    /// Fails `session`'s entries whose session ended or started again, by
    /// this run's row (a stored one does not say).
    fn fail_gone(&mut self, session: &SessionRef) {
        let Some(row) = self.list.live_row(session).cloned() else {
            return;
        };
        let gone: Vec<(String, String)> = self
            .outbox
            .entries
            .iter()
            .filter(|e| e.session == *session)
            .filter_map(|e| Some((e.key.clone(), row_gone(&row, &e.started_at)?)))
            .collect();
        for (key, why) in gone {
            self.fail_entry(&key, why);
        }
    }

    /// Fails every queued entry of `session` (and drops its written ones).
    fn fail_unsent(&mut self, session: &SessionRef, why: String) {
        let keys: Vec<String> = self
            .outbox
            .entries
            .iter()
            .filter(|e| e.session == *session)
            .map(|e| e.key.clone())
            .collect();
        for key in keys {
            self.fail_entry(&key, why.clone());
        }
    }

    /// Entry `key`'s session is gone: queued, it fails with `why`; written,
    /// it leaves; sending, the call that is out decides.
    fn fail_entry(&mut self, key: &str, why: String) {
        let Some(i) = self.outbox.find(key) else {
            return;
        };
        match self.outbox.entries[i].state {
            EntryState::Queued => self.set_failed(i, why, false),
            EntryState::Written => {
                self.outbox.entries.remove(i);
            }
            EntryState::Sending | EntryState::Failed { .. } => return,
        }
        self.mark();
    }

    /// Entry `i` failed: a cancel waiting for it is answered (see
    /// [`Self::cancel_settled`]), and a dialog it answered can be answered
    /// again.
    fn set_failed(&mut self, i: usize, error: String, maybe: bool) {
        let e = &mut self.outbox.entries[i];
        e.state = EntryState::Failed { error, maybe };
        e.retrying = None;
        if let EntryKind::Answer { request_id } = &e.kind {
            let id = request_id.clone();
            self.answering.remove(&id);
        }
        if let Some(reply) = self.outbox.entries[i].cancel.take() {
            self.cancel_settled(i, reply);
        }
    }

    /// Delivers `session`'s entries: a delivery task with `babysit send
    /// --key`, or the live path where babysit has no keyed send.
    pub(super) fn pump_outbox(&mut self, session: &SessionRef) {
        if self.transport.is_none() {
            return;
        }
        if self.outbox.unkeyed.contains(session) {
            return self.pump_live(session);
        }
        if !self.outbox.delivering.insert(session.clone()) {
            return;
        }
        let session = session.clone();
        self.spawn_task(|weak| deliver(weak, session)).detach();
    }

    /// The next send of `session`'s delivery: the first unsent entry, after
    /// a newline when a send there was partly written, unless the session
    /// writes over its attachment, a failed partial send holds the queue,
    /// or nothing is queued. Fails what can no longer be sent on the way.
    fn next_job(&mut self, session: &SessionRef) -> Option<Job> {
        loop {
            if self.outbox.unkeyed.contains(session) {
                return None;
            }
            // Nothing will say whether its session still runs.
            if self.list.host_untracked(&session.host) {
                self.fail_unsent(session, untracked(&session.host));
                return None;
            }
            // Kept from an earlier run (or queued for a session opened
            // from a stored row): sent once this run's list of its host
            // says whether it still runs (see `outbox_hosts_listed`).
            if self.list.unconfirmed.contains(&session.host) {
                return None;
            }
            // Not in this run's list of its host, which leaves out the
            // sessions that ended before its stream started until the
            // host's ended rows are in: sent once its row or those are
            // there (see `outbox_held_rows_changed`), so that the entries
            // of a session that ended fail as its row says, unsent. Not
            // the open session opened without a stored row (one just
            // started), whose row comes with the stream, unless it had a
            // row (it went since).
            let had_row = self.outbox.had_row(session);
            if !self.list.is_listed(session)
                && self.ended_rows_pending(&session.host)
                && (had_row || !self.opened_live(session))
            {
                self.outbox.held.insert(session.clone());
                self.want_ended_of(&session.host);
                return None;
            }
            // Neither among the sessions that run nor among those that
            // ended: babysit would refuse it (without saying why in a way
            // to tell from other failures), for good.
            if self.absent_from_list(session, had_row) {
                self.fail_unsent(session, NOT_FOUND.into());
                return None;
            }
            self.fail_gone(session);
            let i = self.outbox.entries.iter().position(|e| {
                e.session == *session
                    && matches!(
                        e.state,
                        EntryState::Queued
                            | EntryState::Sending
                            | EntryState::Failed { maybe: true, .. }
                    )
            })?;
            let e = &self.outbox.entries[i];
            if e.state != EntryState::Queued {
                return None;
            }
            if let Some(why) = self.answer_refused(e) {
                self.set_failed(i, why, false);
                self.mark();
                continue;
            }
            if self.outbox.torn.contains(session) {
                let key = self.outbox.new_key();
                return Some(Job {
                    key,
                    text: String::new(),
                    entry: None,
                });
            }
            let e = &mut self.outbox.entries[i];
            e.state = EntryState::Sending;
            let job = Job {
                key: e.key.clone(),
                text: line_of(&e.rpc),
                entry: Some(e.key.clone()),
            };
            self.mark();
            return Some(job);
        }
    }

    /// Why dialog answer `e` is not sent: its dialog is known not to wait
    /// any more (the open transcript says so, or a session left while it
    /// waited no longer keeps it). `None` for a prompt.
    fn answer_refused(&self, e: &Entry) -> Option<String> {
        let EntryKind::Answer { request_id } = &e.kind else {
            return None;
        };
        let waits = match self.open.as_ref().filter(|o| o.session == e.session) {
            Some(open) => open.transcript.request(request_id).is_none_or(|(_, p)| p),
            None => self
                .waiting
                .get(&e.session)
                .is_some_and(|ds| ds.iter().any(|d| d.id() == request_id)),
        };
        (!waits).then(|| format!("not sent: dialog {request_id} no longer waits"))
    }

    /// What `result` says about `job`; true when the entry is to be sent
    /// again after a pause.
    fn settle(
        &mut self,
        session: &SessionRef,
        job: Job,
        result: anyhow::Result<KeyedSend>,
    ) -> bool {
        let unsupported = match &result {
            Ok(KeyedSend::Unsupported { .. }) => true,
            Err(e) => is_usage_error(e),
            Ok(_) => false,
        };
        if unsupported {
            self.outbox.unkeyed.insert(session.clone());
            if let Some(i) = job.entry.and_then(|k| self.outbox.find(&k)) {
                // Nothing was written.
                self.outbox.entries[i].state = EntryState::Queued;
                if let Some(reply) = self.outbox.entries[i].cancel.take() {
                    self.cancel_settled(i, reply);
                }
            }
            self.pump_live(session);
            return false;
        }
        let Some(key) = job.entry else {
            // The newline that ends a torn line.
            return match result {
                Ok(KeyedSend::Sent { .. }) => {
                    self.outbox.torn.remove(session);
                    false
                }
                _ => true,
            };
        };
        // Accepted (or refused) by pi before babysit answered: done.
        let Some(i) = self.outbox.find(&key) else {
            return false;
        };
        if self.outbox.entries[i].state != EntryState::Sending {
            return false;
        }
        match result {
            Ok(KeyedSend::Sent { .. }) => {
                self.written(i);
                false
            }
            Ok(KeyedSend::Maybe { error }) => {
                self.outbox.torn.insert(session.clone());
                self.outbox.entries[i].uncertain = true;
                self.set_failed(i, format!("may have been partly sent: {error}"), true);
                false
            }
            Ok(KeyedSend::Unwritten { error }) => self.unwritten(i, error, false),
            Err(e) => self.unwritten(i, format!("{e:#}"), true),
            Ok(KeyedSend::Unsupported { .. }) => unreachable!("handled above"),
        }
    }

    /// Entry `i`'s try wrote nothing (or, `uncertain`, had no answer): it
    /// is tried again with the same key, unless a cancel waits for it (see
    /// [`Self::cancel_settled`]) or its session is gone. True when it is
    /// tried again.
    fn unwritten(&mut self, i: usize, error: String, uncertain: bool) -> bool {
        let e = &mut self.outbox.entries[i];
        e.uncertain |= uncertain;
        e.state = EntryState::Queued;
        e.retrying = Some(error);
        if let Some(reply) = e.cancel.take() {
            self.cancel_settled(i, reply);
            return false;
        }
        true
    }

    /// Entry `i` was written to the agent's stdin: a dialog it answers
    /// shows the answer, the first prompt names the session, a cancel
    /// waiting for it says it came too late, and it leaves the outbox
    /// unless its response will be seen (a prompt of the open session, to
    /// an agent that answers it by its id).
    fn written(&mut self, i: usize) {
        let e = &mut self.outbox.entries[i];
        e.state = EntryState::Written;
        e.retrying = None;
        let (session, kind, rpc, text) = (
            e.session.clone(),
            e.kind.clone(),
            e.rpc.clone(),
            e.text.clone(),
        );
        let acks = e.agent.capabilities().acks_by_id;
        if let Some(reply) = e.cancel.take() {
            e.uncancelled = true;
            self.done(reply, Err("already sent: it could not be cancelled".into()));
        }
        let open = self.current_ref().as_ref() == Some(&session);
        match kind {
            EntryKind::Answer { request_id } => {
                self.answering.remove(&request_id);
                if let Some(o) = self.open.as_mut().filter(|_| open) {
                    o.transcript.request_answered(&request_id, &rpc);
                }
                self.answered.insert(request_id, rpc);
                self.outbox.entries.remove(i);
            }
            EntryKind::Prompt => {
                self.title_from_prompt(session, &text);
                if !open || !acks {
                    self.outbox.entries.remove(i);
                }
            }
        }
        self.mark();
    }

    /// A cancel waited for the call that was out for entry `i`, which did
    /// not write it (or failed): honoured when the entry was certainly not
    /// written, else (it may have been, see [`Entry::may_be_sent`]) it is
    /// kept, failed (see [`Self::keep_maybe_sent`]).
    fn cancel_settled(&mut self, i: usize, reply: Reply) {
        if self.outbox.entries[i].may_be_sent() {
            self.keep_maybe_sent(i, reply);
        } else {
            self.cancelled(i, reply);
        }
    }

    /// Cancels entry `i`, which was certainly not written: it leaves the
    /// outbox and `reply` gets its text for the composer (a prompt's; none
    /// for a dialog answer, whose dialog can be answered again).
    fn cancelled(&mut self, i: usize, reply: Reply) {
        let e = self.remove_entry(i);
        let text = (e.kind == EntryKind::Prompt).then_some(e.text);
        self.done(reply, Ok(json!({ "text": text })));
    }

    /// Dismisses failed entry `i`, which may have been written: it leaves
    /// the outbox, its text with it (the composer does not get it back:
    /// it may have been sent).
    fn dismissed(&mut self, i: usize, reply: Reply) {
        self.remove_entry(i);
        self.done(reply, Ok(json!({ "text": null })));
    }

    /// Takes entry `i` out of the outbox (a dialog it answered can be
    /// answered again), and the session's next entry goes.
    fn remove_entry(&mut self, i: usize) -> Entry {
        let e = self.outbox.entries.remove(i);
        if let EntryKind::Answer { request_id } = &e.kind {
            self.answering.remove(request_id);
        }
        self.mark();
        self.pump_outbox(&e.session);
        e
    }

    /// A cancel of entry `i`, which may have been written: it is not sent
    /// again, but is not shown as cancelled either. It stays, failed (as
    /// it failed already, or saying that it may have been sent), with its
    /// text, and `reply` says that it was not cancelled. Cancelled again,
    /// it is dismissed (see [`Self::cancel_outbox`]).
    fn keep_maybe_sent(&mut self, i: usize, reply: Reply) {
        if !matches!(self.outbox.entries[i].state, EntryState::Failed { .. }) {
            let why = "may have been sent: cancelled after a try that had no answer";
            self.set_failed(i, why.into(), false);
        }
        let session = self.outbox.entries[i].session.clone();
        self.mark();
        self.pump_outbox(&session);
        self.done(reply, Err(MAYBE_SENT.into()));
    }

    /// `cancel_outbox`: cancels entry `key` of `session`, open or not (see
    /// the [module](self), Cancel): one certainly not written at once; one
    /// that may have been is kept, failed ([`Self::keep_maybe_sent`]), and
    /// dismissed once failed; one being sent once its call answers.
    pub(super) fn cancel_outbox(&mut self, session: &SessionRef, key: &str, reply: Reply) {
        let Some(i) = self
            .outbox
            .find(key)
            .filter(|&i| self.outbox.entries[i].session == *session)
        else {
            return self.done(reply, Err(format!("cancel_outbox: no message {key}")));
        };
        let e = &self.outbox.entries[i];
        match e.state {
            EntryState::Queued if e.may_be_sent() => self.keep_maybe_sent(i, reply),
            EntryState::Failed { .. } if e.may_be_sent() => self.dismissed(i, reply),
            EntryState::Queued | EntryState::Failed { .. } => self.cancelled(i, reply),
            EntryState::Sending if e.cancel.is_some() => {
                self.done(reply, Err("cancel_outbox: a cancel waits already".into()))
            }
            EntryState::Sending => {
                self.outbox.entries[i].cancel = Some(reply);
                self.mark();
            }
            EntryState::Written => self.done(
                reply,
                Err("already sent: it can no longer be cancelled".into()),
            ),
        }
    }

    /// Why entry `e` can no longer be sent: its session ended or started
    /// again (this run's row says so), its host is no longer followed, or
    /// its host's complete list does not have its session.
    fn entry_gone(&self, e: &Entry) -> Option<String> {
        if let Some(why) = self
            .list
            .live_row(&e.session)
            .and_then(|row| row_gone(row, &e.started_at))
        {
            return Some(why);
        }
        if self.list.host_untracked(&e.session.host) {
            return Some(untracked(&e.session.host));
        }
        self.absent_from_list(&e.session, e.started_at.is_some())
            .then(|| NOT_FOUND.to_owned())
    }

    /// `retry_outbox`: sends failed entry `key` of `session`, open or not,
    /// again, with a new key (and a prompt with a new command id); after a
    /// partial send, a newline first ends the line it may have torn.
    pub(super) fn retry_outbox(&mut self, session: &SessionRef, key: &str, reply: Reply) {
        let Some(i) = self
            .outbox
            .find(key)
            .filter(|&i| self.outbox.entries[i].session == *session)
        else {
            return self.done(reply, Err(format!("retry_outbox: no message {key}")));
        };
        if !matches!(self.outbox.entries[i].state, EntryState::Failed { .. }) {
            return self.done(
                reply,
                Err("retry_outbox: only a failed message is sent again".into()),
            );
        }
        // (Its guard needs a failed entry, and a session taking entries.)
        if let Some(why) = self.entry_gone(&self.outbox.entries[i]) {
            return self.done(reply, Err(format!("retry_outbox: {why}")));
        }
        let new = self.outbox.new_key();
        // A prompt is encoded again, with its new command id, in the
        // format of the entry's agent (the open session's, when it is
        // open).
        let prompt = match &self.outbox.entries[i].kind {
            EntryKind::Prompt => {
                let e = &self.outbox.entries[i];
                let cmd = AgentCommand::Prompt {
                    text: &e.text,
                    steer: e.agent.capabilities().steer,
                };
                match e.agent.encode(cmd, Some(&new)) {
                    Ok(e) => Some(e.value),
                    Err(crate::agent::Unsupported(why)) => {
                        return self.done(reply, Err(format!("retry_outbox: {why}: not sent")));
                    }
                }
            }
            EntryKind::Answer { .. } => None,
        };
        let e = &mut self.outbox.entries[i];
        e.key = new.clone();
        e.state = EntryState::Queued;
        e.uncertain = false;
        e.retrying = None;
        e.uncancelled = false;
        let session = e.session.clone();
        match e.kind.clone() {
            EntryKind::Prompt => {
                if let Some(rpc) = prompt {
                    e.rpc = rpc;
                }
                self.expect_responses(&session, std::slice::from_ref(&new));
            }
            EntryKind::Answer { request_id } => {
                self.answering.insert(request_id);
            }
        }
        self.pump_outbox(&session);
        self.mark();
        self.done(reply, Ok(json!({})));
    }

    /// An answer the open session's driver read: one to an entry's prompt
    /// accepts it (it leaves; the agent's user message replaces it) or, on
    /// failure, fails it with the agent's error.
    pub(super) fn outbox_response(&mut self, resp: &CommandResponse) {
        let (Some(id), Some(session)) = (resp.id.as_deref(), self.current_ref()) else {
            return;
        };
        let Some(i) = self.outbox.find(id).filter(|&i| {
            let e = &self.outbox.entries[i];
            e.session == session && e.kind == EntryKind::Prompt
        }) else {
            return;
        };
        // pi read it whole: no torn line.
        if matches!(
            self.outbox.entries[i].state,
            EntryState::Failed { maybe: true, .. }
        ) {
            self.outbox.torn.remove(&session);
        }
        if resp.success {
            if self.outbox.entries[i].state.unsent() {
                // Before babysit's answer (or after a try without one).
                self.written(i);
            }
            if let Some(i) = self.outbox.find(id) {
                let e = self.outbox.entries.remove(i);
                if let Some(reply) = e.cancel {
                    self.done(reply, Err("already sent: it could not be cancelled".into()));
                }
            }
        } else {
            let why = resp.error.clone().unwrap_or_else(|| "failed".into());
            let agent = self.open.as_ref().map(|o| o.conn.class.label());
            let agent = agent.unwrap_or("the agent");
            // The agent read it and took nothing: whatever a try without
            // an answer did, a cancel takes it back now.
            self.outbox.entries[i].uncertain = false;
            self.set_failed(i, format!("{agent} refused it: {why}"), false);
        }
        self.pump_outbox(&session);
        self.mark();
    }

    /// Writes the next entry of `session` over the open session's
    /// attachment, where babysit has no keyed send: only while it is open
    /// and live, one at a time; a failed write fails the entry (it is not
    /// written again on its own).
    fn pump_live(&mut self, session: &SessionRef) {
        // An agent without an attachment has no fallback: its entries
        // cannot be sent there.
        let attached = |a: AgentId| a.control_path() == ControlPath::Attached;
        if self
            .outbox
            .entries
            .iter()
            .any(|e| e.session == *session && !attached(e.agent))
        {
            let why = "not sent: this host's babysit has no keyed send (`babysit send --key`)";
            return self.fail_unsent(session, why.into());
        }
        if self.current_ref().as_ref() != Some(session) {
            return;
        }
        loop {
            let live = self.open.as_ref().is_some_and(|o| o.conn.is_live());
            if !live || self.outbox_open().is_none() {
                return;
            }
            self.fail_gone(session);
            let Some(i) = self
                .outbox
                .entries
                .iter()
                .position(|e| e.session == *session && e.state.unsent())
            else {
                return;
            };
            if self.outbox.entries[i].state != EntryState::Queued {
                return;
            }
            if let Some(why) = self.answer_refused(&self.outbox.entries[i]) {
                self.set_failed(i, why, false);
                continue;
            }
            let (command, written) = Command::new(self.outbox.entries[i].rpc.clone());
            let sent = match self.open.as_ref().map(|o| &o.body) {
                Some(Body::Deck { commands, .. }) => commands.unbounded_send(command).is_ok(),
                _ => false,
            };
            if !sent {
                return;
            }
            let key = self.outbox.entries[i].key.clone();
            self.outbox.entries[i].state = EntryState::Sending;
            self.mark();
            let session = session.clone();
            self.spawn_task(|weak| async move {
                let r = written
                    .await
                    .unwrap_or_else(|_| Err("not connected: not sent".into()));
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                if let Some(i) = e
                    .outbox
                    .find(&key)
                    .filter(|&i| e.outbox.entries[i].state == EntryState::Sending)
                {
                    match r {
                        Ok(()) => e.written(i),
                        Err(why) => e.set_failed(i, format!("not sent: {why}"), false),
                    }
                }
                e.pump_live(&session);
                e.mark();
            })
            .detach();
            return;
        }
    }

    /// `$.session.outbox`: the open session's entries.
    pub(super) fn outbox_data(&self) -> Vec<OutboxItemData> {
        let Some(session) = self.current_ref() else {
            return Vec::new();
        };
        self.outbox
            .entries
            .iter()
            .filter(|e| e.session == session)
            .map(|e| self.outbox_item(e))
            .collect()
    }

    /// `$.outbox`: every session's entries, open or not, in the order they
    /// were queued.
    pub(super) fn all_outbox_data(&self) -> Vec<OutboxEntryData> {
        self.outbox
            .entries
            .iter()
            .map(|e| OutboxEntryData {
                host: e.session.host.clone(),
                id: e.session.id.clone(),
                item: self.outbox_item(e),
            })
            .collect()
    }

    /// How entry `e` shows (in `$.session.outbox` and `$.outbox`).
    fn outbox_item(&self, e: &Entry) -> OutboxItemData {
        let open = self.current_ref().as_ref() == Some(&e.session);
        let unkeyed = self.outbox.unkeyed.contains(&e.session);
        let live = open && self.open.as_ref().is_some_and(|o| o.conn.is_live());
        // It can be sent again: the open session takes entries, or the
        // row of one that is not open says it does.
        let usable = if open {
            self.outbox_open().is_some()
        } else {
            self.row_refusal(&e.session).is_none()
        };
        let (state, state_text) = match &e.state {
            EntryState::Queued if unkeyed && !open => (
                "queued",
                "waiting for the session to be opened (its babysit has no keyed send)".to_owned(),
            ),
            EntryState::Queued if unkeyed && !live => {
                ("queued", "waiting for the connection".to_owned())
            }
            EntryState::Queued => match &e.retrying {
                Some(why) => ("queued", format!("waiting to send (last try: {why})")),
                None => ("queued", "waiting to send".to_owned()),
            },
            EntryState::Sending if e.cancel.is_some() => {
                ("sending", "sending… (cancel requested)".to_owned())
            }
            EntryState::Sending => ("sending", "sending…".to_owned()),
            EntryState::Written if e.uncancelled => {
                ("sent", "sent: it could not be cancelled".to_owned())
            }
            EntryState::Written => ("sent", "sent".to_owned()),
            EntryState::Failed { error, .. } => ("failed", error.clone()),
        };
        OutboxItemData {
            key: e.key.clone(),
            kind: match e.kind {
                EntryKind::Prompt => "prompt",
                EntryKind::Answer { .. } => "answer",
            },
            text: e.text.clone(),
            state,
            queued: state == "queued",
            sending: state == "sending",
            sent: state == "sent",
            failed: state == "failed",
            state_text,
            can_cancel: match e.state {
                EntryState::Queued | EntryState::Failed { .. } => true,
                EntryState::Sending => e.cancel.is_none(),
                EntryState::Written => false,
            },
            can_retry: usable
                && matches!(e.state, EntryState::Failed { .. })
                && self.entry_gone(e).is_none(),
        }
    }
}

/// Delivers `session`'s entries with `babysit send --key`, one at a time,
/// until none is left to send (see [`Engine::next_job`]); a send that wrote
/// nothing is sent again (same key) after a pause, doubling from
/// [`RETRY_FIRST`] to [`RETRY_MAX`], that the wake cuts short (and starts
/// over).
async fn deliver(weak: Weak<RefCell<Engine>>, session: SessionRef) {
    let mut delay = RETRY_FIRST;
    loop {
        let (transport, job, wake) = {
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            let Some(job) = e.next_job(&session) else {
                e.outbox.delivering.remove(&session);
                return;
            };
            let transport = e.transport.clone().expect("a transport delivers");
            (transport, job, e.wake.clone())
        };
        let result = transport.send_keyed(&session, &job.key, &job.text).await;
        let again = {
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            let again = e.settle(&session, job, result);
            e.mark();
            again
        };
        if again {
            // The network may work again: the backoff starts over.
            let woken = wake.sleep(delay).await;
            delay = if woken {
                RETRY_FIRST
            } else {
                (delay * 2).min(RETRY_MAX)
            };
        } else {
            delay = RETRY_FIRST;
        }
    }
}
