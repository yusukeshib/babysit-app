//! Actions on sessions other than the open one's commands: Stop, New and
//! Rename, the busy state, and their notices.
//!
//! One error path: an action that fails shows why in `$.deck.notices` (an
//! error, a toast) and answers with it ([`Engine::fail`]). An action that
//! succeeds says nothing when its result shows by itself: a new session
//! opens, a stopped one dims and its header says it ended, a renamed one
//! shows its title. A command the app could
//! not send to the open session is a warning notice too (see
//! [`Engine::send`]); the open session's connection shows in its header
//! (`$.session.status_text`), and its exit in its transcript. An action of the display
//! for a session that is no longer shown is refused without a notice
//! (see [`super::Action::shown_session_target`]).

use std::time::{Duration, Instant};

use anyhow::Result;
use serde_json::json;

use super::data::{Started, StartedKind};
use super::{Engine, Reply};
use crate::agent::{Access, AgentId, SessionClass};
use crate::driver::NoticeLevel;
use crate::sessions;
use crate::transport::{
    ProcessFailed, RunSpec, SessionRef, SessionScope, SharedTransport, Transport as _,
};
use crate::ui::data::Notice as UiNotice;
use crate::wake::Wake;

/// How often [`run_once`] repeats a `run` whose answer was lost, after
/// the first try.
const RUN_RETRIES: u32 = 3;
/// The first pause before [`run_once`] repeats a `run`, doubling (short in
/// tests).
const RUN_RETRY: Duration = if cfg!(test) {
    Duration::from_millis(20)
} else {
    Duration::from_secs(1)
};

/// Starts `spec` (which names its id) with `babysit run`, repeating it
/// while its answer is lost (the call failed in transport or timed out;
/// babysit may have started it): up to [`RUN_RETRIES`] times, after pauses
/// the wake cuts short. A repeat that babysit refuses because the id
/// exists started it, when that session runs the spec's command without a
/// parent, as the app starts it (ids are the app's own, so it is the one
/// started before). babysit refusing anything else fails at once.
async fn run_once(transport: &SharedTransport, spec: &RunSpec, wake: &Wake) -> Result<SessionRef> {
    let mut delay = RUN_RETRY;
    let mut repeated = false;
    let mut tries = 0;
    loop {
        let error = match transport.run(spec).await {
            Ok(s) => return Ok(s),
            Err(e) => e,
        };
        // babysit answered (its exit status), unless the connection to
        // the host failed (ssh's and serve's 255) or it was killed.
        let decided = error
            .downcast_ref::<ProcessFailed>()
            .is_some_and(|f| f.code.is_some_and(|c| c != 255));
        if decided {
            // By its text: babysit (0.52.0) says that the id exists with
            // neither an exit status of its own (it exits 1, as for any
            // failure) nor a JSON outcome. The list check below makes a
            // wrong match harmless: only the session the app started is
            // taken.
            let exists = format!("{error:#}").contains("already exists");
            if repeated
                && exists
                && let Some(id) = &spec.id
                && let Ok(rows) = transport.list(&spec.host, SessionScope::RECENT).await
                && rows
                    .iter()
                    .any(|r| r.id == *id && r.parent.is_none() && r.cmd == spec.command)
            {
                return Ok(SessionRef::new(spec.host.clone(), id.clone()));
            }
            return Err(error);
        }
        if spec.id.is_none() || tries >= RUN_RETRIES {
            return Err(error);
        }
        tries += 1;
        repeated = true;
        wake.sleep(delay).await;
        delay *= 2;
    }
}

/// A confirming Stop sooner than this after the first one is the second
/// click of a double-click on the same place, and is ignored. (Short in
/// tests.)
pub const CONFIRM_DELAY: Duration = if cfg!(test) {
    Duration::from_millis(150)
} else {
    Duration::from_millis(500)
};

/// How many notices the engine keeps (`$.deck.notices`): a newer one
/// drops the oldest.
pub const MAX_NOTICES: usize = 3;

/// An entry of `$.deck.notices`: the outcome of a user's action, until
/// it is dismissed ([`super::Action::DismissNotice`]) or newer ones push
/// it out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Notice {
    pub(super) id: u64,
    pub(super) level: NoticeLevel,
    pub(super) text: String,
    /// What it tells, for the UI's words (see [`Engine::notify_about`]).
    pub(super) about: Option<Box<UiNotice>>,
}

/// A Stop waiting for its confirming call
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
    /// Adds a notice saying `text` to `$.deck.notices` (the oldest goes
    /// beyond [`MAX_NOTICES`]).
    pub(super) fn notify(&mut self, level: NoticeLevel, text: impl Into<String>) {
        self.add_notice(level, text.into(), None);
    }

    /// Adds a notice of what happened: the UI says it in its own words
    /// (`ToastText`), `text` is what the CLI prints.
    pub(super) fn notify_about(
        &mut self,
        level: NoticeLevel,
        text: impl Into<String>,
        about: UiNotice,
    ) {
        let text = text.into();
        // The built-in UI says what the CLI prints.
        #[cfg(test)]
        assert_eq!(
            crate::ui::script::Script::builtin().toast_text(&about, &Default::default()),
            Some((text.clone(), String::new()))
        );
        self.add_notice(level, text, Some(Box::new(about)));
    }

    fn add_notice(&mut self, level: NoticeLevel, text: String, about: Option<Box<UiNotice>>) {
        self.next_notice += 1;
        self.notices.push_back(Notice {
            id: self.next_notice,
            level,
            text,
            about,
        });
        while self.notices.len() > MAX_NOTICES {
            self.notices.pop_front();
        }
        self.mark();
    }

    /// Removes notice `id` (closed, or timed out in the window). One that
    /// is gone already is no error.
    pub(super) fn dismiss_notice(&mut self, id: u64) {
        let before = self.notices.len();
        self.notices.retain(|n| n.id != id);
        if self.notices.len() != before {
            self.mark();
        }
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

    /// The transport of an action whose guard needs one (see
    /// [`super::guard`]): it ran, so there is one.
    pub(super) fn guarded_transport(&self) -> SharedTransport {
        self.transport
            .clone()
            .expect("the action's guard needs a transport")
    }

    /// Drops a Stop waiting for its confirmation.
    pub(super) fn cancel_pending_stop(&mut self) {
        self.pending_stop = None;
    }

    /// Sets (or with `None` removes) `session`'s title. A session renamed
    /// here is never titled from a prompt afterwards. (Its guard needs a
    /// transport.)
    pub(super) fn rename_session(
        &mut self,
        session: SessionRef,
        title: Option<String>,
        reply: Reply,
    ) {
        let transport = self.guarded_transport();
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

    /// Starts `agent` (`pi --mode rpc`, or Claude Code in stream-json
    /// mode) on `host` (in the home folder there), then opens it (see
    /// [`sessions::new_session_spec`]). The session gets an id of the app's own (`run --id`), so
    /// a `run` whose answer was lost is repeated with it (see
    /// [`run_once`]): it never starts two sessions. (Its guard needs a
    /// transport and no started action in progress.)
    pub(super) fn new_session(&mut self, host: String, agent: AgentId, reply: Reply) {
        let transport = self.guarded_transport();
        let spec = sessions::new_session_spec(&host, agent);
        let class = SessionClass::Agent {
            agent,
            access: Access::Control,
            child: false,
        };
        let label = class.label();
        self.busy = Some(Started {
            agent: Some(label),
            ..Started::new(StartedKind::Start, &host)
        });
        self.mark();
        let wake = self.wake.clone();
        self.spawn_task(|weak| async move {
            let r = run_once(&transport, &spec, &wake).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            let result = match r {
                Ok(s) => {
                    // No notice: the session opens, which says it started.
                    let started = json!({"host": s.host, "id": s.id});
                    // The user's latest open: a session still waiting for
                    // its row must not replace this one when the row comes
                    // or the wait ends. (Not in `open_session_as`, which
                    // also reopens the open session as its row's kind.)
                    e.pending_open = None;
                    // An agent without a parent: a deck session.
                    // Its row comes with the host's next list event.
                    e.open_session_as(s, class);
                    Ok(json!({"session": started}))
                }
                Err(err) => e
                    .fail(format!("starting {label} on {host} failed: {err:#}"))
                    .map(|()| json!({})),
            };
            e.done(reply, result);
        })
        .detach();
    }

    /// Kills `session` (`babysit kill`). Only ever runs from an explicit
    /// action. Killing cannot be undone, so every session, the app's own
    /// too, needs a second, confirming Stop (no other action than
    /// `load_earlier` in between), at least [`CONFIRM_DELAY`] after the
    /// first: a sooner one is the second click of a double-click, and is
    /// ignored (the Stop stays pending). While it waits,
    /// `$.deck.confirm_stop` names it (the built-in UI asks in a
    /// sheet). `confirmed`: the caller asked already; killed at once,
    /// as by a confirming call. (Its guard needs a transport and no
    /// started action in progress.)
    pub(super) fn stop_session(&mut self, session: SessionRef, confirmed: bool, reply: Reply) {
        let transport = self.guarded_transport();
        let pending = self.pending_stop.as_ref().filter(|p| p.session == session);
        match pending {
            _ if confirmed => {}
            // The second click of a double-click.
            Some(p) if p.at.elapsed() < CONFIRM_DELAY => {
                return self.done(reply, Ok(json!({"confirm": true})));
            }
            Some(_) => {}
            None => {
                // Kept until confirmed (or another action cancels it).
                self.pending_stop = Some(PendingStop::new(session));
                return self.done(reply, Ok(json!({"confirm": true})));
            }
        }
        self.pending_stop = None;
        self.busy = Some(Started {
            id: Some(session.id.clone()),
            ..Started::new(StartedKind::Stop, &session.host)
        });
        self.mark();
        self.spawn_task(|weak| async move {
            let r = transport.kill(&session).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            e.busy = None;
            // No notice on success: the row dims and the header says the
            // session ended.
            let result = match r {
                Ok(()) => Ok(json!({})),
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
