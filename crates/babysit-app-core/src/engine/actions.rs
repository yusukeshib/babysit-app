//! Actions on sessions other than the open one's commands: Stop, New and
//! Rename, the busy state, and their notices.
//!
//! One error path: an action that fails shows why in `$.deck.notice` (an
//! error) and answers with it ([`Engine::fail`]); an outcome worth telling
//! is an info notice ([`Engine::notify`]). What happens in the open
//! session (its connection, its exit, a command it refused) is a notice in
//! its transcript instead (see [`Engine::send`]). An action for a session
//! that is no longer open is refused without a notice (see
//! [`super::Action::open_session_target`]).

use std::time::{Duration, Instant};

use serde_json::json;

use super::{Engine, Reply};
use crate::pi::reducer::NoticeLevel;
use crate::sessions::{self, SessionKind};
use crate::transport::{SessionRef, Transport as _};

/// A confirming Stop sooner than this after the first one is the second
/// click of a double-click on the same place, and is ignored. (Short in
/// tests.)
pub const CONFIRM_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_millis(500)
};

/// `$.deck.notice`: the outcome of the last session action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Notice {
    pub(super) level: NoticeLevel,
    pub(super) text: String,
}

/// A Stop of a read-only session waiting for its confirming call
/// (`$.deck.confirm_stop`, and the session row's `stop_pending`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PendingStop {
    pub(super) session: SessionRef,
    /// When it was asked for (see [`CONFIRM_DELAY`]).
    at: Instant,
}

impl PendingStop {
    pub(super) fn new(session: SessionRef) -> Self {
        Self {
            session,
            at: Instant::now(),
        }
    }
}

impl Engine {
    /// Shows `text` in `$.deck.notice`.
    pub(super) fn notify(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.notice = Some(Notice {
            level,
            text: text.into(),
        });
    }

    /// An action failed: shows why (an error notice) and returns it as the
    /// action's error.
    pub(super) fn fail(&mut self, text: impl Into<String>) -> Result<(), String> {
        let text = text.into();
        self.notify(NoticeLevel::Error, text.clone());
        Err(text)
    }

    /// Answers `reply` with a failure (see [`Self::fail`]).
    pub(super) fn fail_reply(&mut self, reply: Reply, text: impl Into<String>) {
        let r = self.fail(text);
        self.done(reply, r.map(|()| json!({})));
    }

    /// Drops a Stop waiting for its confirmation, and its notice.
    pub(super) fn cancel_pending_stop(&mut self) {
        if self.pending_stop.take().is_some() {
            self.notice = None;
        }
    }

    /// Sets (or with `None` removes) `session`'s title. A session renamed
    /// here is never titled from a prompt afterwards.
    pub(super) fn rename_session(
        &mut self,
        session: SessionRef,
        title: Option<String>,
        reply: Reply,
    ) {
        let Some(transport) = self.transport.clone() else {
            return self.fail_reply(reply, "cannot rename sessions here (no transport)");
        };
        let title = title.map(|t| t.trim().to_owned()).filter(|t| !t.is_empty());
        self.titled.insert(session.clone());
        self.spawn_task(|weak| async move {
            let r = transport.set_title(&session, title.as_deref()).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            // The new title comes with the host's next list event.
            let result = match r {
                Ok(()) => Ok(json!({})),
                Err(err) => e
                    .fail(format!(
                        "renaming {} on {} failed (babysit 0.22.0 or newer is needed): {err:#}",
                        session.id, session.host
                    ))
                    .map(|()| json!({})),
            };
            e.mark();
            e.done(reply, result);
        })
        .detach();
    }

    /// Names a deck session without a title after the first line of the
    /// prompt written to it (`babysit title`), once per session. Best
    /// effort: a babysit without titles (older than 0.22.0) just leaves it
    /// unnamed.
    pub(super) fn title_from_prompt(&mut self, session: SessionRef, text: &str) {
        if self.list.title_of(&session).is_some() || !self.titled.insert(session.clone()) {
            return;
        }
        let Some(title) = text.lines().map(str::trim).find(|l| !l.is_empty()) else {
            return;
        };
        let Some(transport) = self.transport.clone() else {
            return;
        };
        let title = title.to_owned();
        self.spawn_task(|_| async move {
            // The title comes with the host's next list event.
            if let Err(err) = transport.set_title(&session, Some(&title)).await {
                eprintln!(
                    "babysit-app: cannot title {} on {}: {err:#}",
                    session.id, session.host
                );
            }
        })
        .detach();
    }

    /// Starts `pi --mode rpc` on `host` (in the home folder there), then
    /// opens it.
    pub(super) fn new_session(&mut self, host: String, reply: Reply) {
        let Some(transport) = self.transport.clone() else {
            return self.fail_reply(reply, "cannot start sessions here (no transport)");
        };
        if let Some(busy) = &self.busy {
            let text = format!("busy: {busy}");
            return self.fail_reply(reply, text);
        }
        let spec = sessions::new_session_spec(&host);
        self.busy = Some(format!("starting pi on {host}…"));
        self.notice = None;
        self.mark();
        self.spawn_task(|weak| async move {
            let r = transport.run(&spec).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            let result = match r {
                Ok(s) => {
                    e.notify(NoticeLevel::Info, format!("started {} on {}", s.id, s.host));
                    let started = json!({"host": s.host, "id": s.id});
                    // The user's latest open: a session still waiting for
                    // its row must not replace this one when the row comes
                    // or the wait ends. (Not in `open_session_as`, which
                    // also reopens the open session as its row's kind.)
                    e.pending_open = None;
                    // `pi --mode rpc` in namespace pi-rpc: a deck session.
                    // Its row comes with the host's next list event.
                    e.open_session_as(s, SessionKind::Deck);
                    Ok(json!({"session": started}))
                }
                Err(err) => e
                    .fail(format!("starting pi on {host} failed: {err:#}"))
                    .map(|()| json!({})),
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Kills `session` (`babysit kill`). Only ever runs from an explicit
    /// action. A session that is not a deck session needs a second,
    /// confirming Stop (no other action than `load_earlier` in between), at
    /// least [`CONFIRM_DELAY`] after the first: a sooner one is the second
    /// click of a double-click, and is ignored (the Stop stays pending). While
    /// it waits, `$.deck.confirm_stop` names it (the default definition
    /// asks in a sheet).
    pub(super) fn stop_session(&mut self, session: SessionRef, reply: Reply) {
        let Some(transport) = self.transport.clone() else {
            return self.fail_reply(reply, "cannot stop sessions here (no transport)");
        };
        if let Some(busy) = &self.busy {
            let text = format!("busy: {busy}");
            return self.fail_reply(reply, text);
        }
        let kind = self.kind_of(&session);
        let pending = self.pending_stop.as_ref().filter(|p| p.session == session);
        if kind.is_read_only() {
            match pending {
                // The second click of a double-click.
                Some(p) if p.at.elapsed() < CONFIRM_DELAY => {
                    return self.done(reply, Ok(json!({"confirm": true})));
                }
                Some(_) => {}
                None => {
                    // Kept until confirmed (or another action cancels it).
                    self.notice = None;
                    self.pending_stop = Some(PendingStop::new(session));
                    return self.done(reply, Ok(json!({"confirm": true})));
                }
            }
        }
        self.pending_stop = None;
        self.busy = Some(format!("stopping {} on {}…", session.id, session.host));
        self.notice = None;
        self.mark();
        self.spawn_task(|weak| async move {
            let r = transport.kill(&session).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            let result = match r {
                Ok(()) => {
                    e.notify(
                        NoticeLevel::Info,
                        format!("stopped {} on {}", session.id, session.host),
                    );
                    Ok(json!({}))
                }
                Err(err) => e
                    .fail(format!(
                        "stopping {} on {} failed: {err:#}",
                        session.id, session.host
                    ))
                    .map(|()| json!({})),
            };
            // The new state comes with the host's next list event.
            e.done(reply, result);
        })
        .detach();
    }
}
