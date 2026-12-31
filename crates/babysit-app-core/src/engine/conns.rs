//! The connections to sessions, and which one the window shows.
//!
//! Every connection is one [`OpenSession`] in [`Engine::conns`], by its
//! session; [`Engine::shown`] says which one the window shows (the open
//! session). A connection is built one way, whether it is shown or not
//! ([`Engine::connect_as`]): opening a session connects it, then shows it
//! ([`Engine::show`]); work that names a session that is not connected (an
//! action of [`Action::session_target`], a read or a subscription with a
//! session) connects it without showing it. Showing a session that is
//! connected only moves [`Engine::shown`]; the one shown before stays
//! connected, in the background.
//!
//! Everything per session takes the session it acts on: the guards and
//! the handlers of the actions (the target: the session the action
//! names, else the shown one), the updates of a driver (they carry their
//! session), the dialogs, the outbox, the mirror, the tasks and timers
//! (they look their session up again when they run). Only what exists for
//! the display works on the shown session alone: the screen poller,
//! progress redraws, `$.current` and its scrolling, the session opened
//! last.
//!
//! Work naming a session that is not connected connects it (its row
//! decides how, as for an open; a session without a row is waited for as
//! an open waits, then looked up in its host's full list) and waits for
//! the connection to be usable ([`OpenSession::usable`]), at most
//! [`HOLD_TIMEOUT`]; it is refused when the session cannot be connected.
//! A connection that is not shown (a background one) goes when nothing
//! named it for [`BACKGROUND_IDLE`] (a subscription naming it keeps it),
//! when there are more than [`MAX_BACKGROUND`] (the least recently used
//! goes), and when its session ends; going, it does what leaving a
//! session does: its dialogs and transcript are kept. The shown
//! connection never goes for these reasons.

use std::time::{Duration, Instant};

use async_io::Timer;
use serde_json::{Value, json};

use super::open::OpenSession;
use super::{Action, Actor, Engine, Reply};
use crate::driver::ConnState;
use crate::transport::SessionRef;
use crate::ui::DataUses;

/// A background connection nothing named (an action, a read, a
/// subscription) for this long goes. (Short in tests.)
pub(super) const BACKGROUND_IDLE: Duration = if cfg!(test) {
    Duration::from_millis(600)
} else {
    Duration::from_secs(60)
};
/// The most background connections kept: beyond it, the least recently
/// used goes.
pub(super) const MAX_BACKGROUND: usize = 8;
/// How long work naming a session waits for its new connection to be
/// usable before it runs against the connection as it is: as long as an
/// open waits for its session's row.
pub(super) const HOLD_TIMEOUT: Duration = super::open::PENDING_OPEN_TIMEOUT;

/// Work that names a session, waiting for its connection.
pub(super) enum Held {
    Action {
        action: Action,
        actor: Actor,
        reply: Reply,
    },
    State {
        uses: DataUses,
        reply: Reply,
    },
}

impl Held {
    fn refuse(self, e: &mut Engine, why: String) {
        match self {
            Held::Action { reply, .. } | Held::State { reply, .. } => e.done(reply, Err(why)),
        }
    }
}

/// The work held for one session (see [`Engine::held`]), and the number
/// of the timer that runs it at the latest.
pub(super) struct Holding {
    work: Vec<Held>,
    seq: u64,
}

/// The fields of `$` that speak of one session: a read naming a session
/// builds them for its connection.
pub(super) const SESSION_KEYS: [&str; 7] = [
    "session",
    "current",
    "children",
    "children_summary",
    "actions",
    "log",
    "screen",
];

impl Engine {
    /// The shown session's connection.
    pub(super) fn shown_conn(&self) -> Option<&OpenSession> {
        self.conns.get(self.shown.as_ref()?)
    }

    /// The shown session's connection.
    #[cfg(test)]
    pub(super) fn shown_conn_mut(&mut self) -> Option<&mut OpenSession> {
        self.conns.get_mut(self.shown.as_ref()?)
    }

    /// Whether `session` is the shown one.
    pub(super) fn is_shown(&self, session: &SessionRef) -> bool {
        self.shown.as_ref() == Some(session)
    }

    /// Whether the shown session is `id` on `host`.
    pub(super) fn shown_is(&self, host: &str, id: &str) -> bool {
        self.shown
            .as_ref()
            .is_some_and(|s| s.host == host && s.id == id)
    }

    /// The connection a view of `session` speaks of: the shown one without
    /// a session.
    pub(super) fn viewed_conn(&self, session: Option<&SessionRef>) -> Option<&OpenSession> {
        match session {
            Some(s) => self.conn(s),
            None => self.shown_conn(),
        }
    }

    /// Whether a client displays `session`: it is the shown one, or a
    /// subscription names it (a window beside the shown session).
    pub(super) fn is_displayed(&self, session: &SessionRef) -> bool {
        self.is_shown(session) || self.publishing.names(session)
    }

    /// Whether the engine has a connection to `session`.
    pub(super) fn is_connected(&self, session: &SessionRef) -> bool {
        self.conns.contains_key(session)
    }

    /// The connection to `session`, shown or not.
    pub(super) fn conn(&self, session: &SessionRef) -> Option<&OpenSession> {
        self.conns.get(session)
    }

    /// The connection to `session`, shown or not.
    pub(super) fn conn_mut(&mut self, session: &SessionRef) -> Option<&mut OpenSession> {
        self.conns.get_mut(session)
    }

    /// Every connected session, for what is done for every connection.
    pub(super) fn conn_refs(&self) -> Vec<SessionRef> {
        self.conns.keys().cloned().collect()
    }

    /// The sessions connected in the background (not shown).
    pub(super) fn background_refs(&self) -> impl Iterator<Item = &SessionRef> {
        self.conns.keys().filter(|s| !self.is_shown(s))
    }

    /// Shows `session`, which is connected: the window shows it now. The
    /// one shown before stays connected, in the background (see
    /// [`Self::hide`]).
    pub(super) fn show(&mut self, session: &SessionRef) {
        if !self.is_connected(session) {
            return;
        }
        if !self.is_shown(session) {
            let before = self.shown.replace(session.clone());
            self.history.visit(session);
            if let Some(o) = self.conns.get_mut(session) {
                o.used = Instant::now();
            }
            if let Some(before) = before {
                self.hide(&before);
            }
        }
        self.shown_now(session);
        // A process shown in the Screen view (the view chosen last).
        self.sync_screen_poller();
        self.mark();
    }

    /// `session` is no longer shown: it stays connected, without what
    /// only the display needs (its screenshots), and goes as any
    /// background connection does.
    fn hide(&mut self, session: &SessionRef) {
        let Some(conn) = self.conns.get_mut(session) else {
            return;
        };
        if let Some(p) = conn.process_mut() {
            p.poller = None;
        }
        conn.used = Instant::now();
        // Tests of a connection that went while it was not shown (see
        // `drop_left` in the tests): it goes at once, as after its idle
        // time.
        #[cfg(test)]
        if self.drop_left {
            return self.drop_background(session);
        }
        self.arm_sweeper();
        self.cap_background();
        // A session that ended goes now.
        self.drop_if_ended(session);
    }

    /// Something named `session`: its connection is used now (see
    /// [`BACKGROUND_IDLE`]).
    pub(super) fn touch(&mut self, session: &SessionRef) {
        if let Some(o) = self.conns.get_mut(session) {
            o.used = Instant::now();
        }
    }

    /// Connects `session` in the background unless it is connected (or
    /// being connected): as an open does, without showing it. Its row says
    /// how; without one, it waits for it as an open does (see
    /// [`Self::connect_waited`]). Err: why it cannot be.
    pub(super) fn connect(&mut self, session: &SessionRef) -> Result<(), String> {
        if self.is_connected(session) || self.connecting.contains_key(session) {
            return Ok(());
        }
        if self.transport.is_none() {
            return Err("cannot connect to sessions here (no transport)".to_owned());
        }
        if !self.list.is_listed(session) {
            self.pending_open_seq += 1;
            let seq = self.pending_open_seq;
            self.connecting.insert(session.clone(), seq);
            self.want_ended_rows();
            let s = session.clone();
            self.spawn_task(|weak| async move {
                Timer::after(super::open::PENDING_OPEN_TIMEOUT).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                if e.connecting.get(&s) == Some(&seq) {
                    e.connect_waited(&s, seq);
                    e.mark();
                }
            })
            .detach();
            return Ok(());
        }
        self.connecting.remove(session);
        let class = self.class_of(session);
        if !self.connect_as(session.clone(), class, false) {
            return Err(format!(
                "cannot connect to {} on {}",
                session.id, session.host
            ));
        }
        self.touch(session);
        self.arm_sweeper();
        self.cap_background();
        Ok(())
    }

    /// The wait for `session`'s row (numbered `seq`) is over: listed now,
    /// it connects; its host lists fine without it, it is looked up in the
    /// host's full list (as an open is); else the work waiting for it is
    /// refused.
    pub(super) fn connect_waited(&mut self, session: &SessionRef, seq: u64) {
        if self.list.is_listed(session) {
            self.connecting.remove(session);
            return self.connected_or_refused(session);
        }
        if self.list.healthy_hosts.contains(&session.host) {
            return self.look_up_for_connect(session.clone(), seq);
        }
        self.connecting.remove(session);
        self.refuse_held(session, not_listed(session));
    }

    /// `session`'s row is known now (see [`Self::connect`]): connected,
    /// the work waiting for it goes on; else it is refused.
    pub(super) fn connected_or_refused(&mut self, session: &SessionRef) {
        match self.connect(session) {
            Ok(()) => self.release_held(session),
            Err(why) => self.refuse_held(session, why),
        }
    }

    /// The rows changed: sessions waiting for their row to connect, whose
    /// row is there now, connect.
    pub(super) fn connect_listed(&mut self) {
        let listed: Vec<SessionRef> = self
            .connecting
            .keys()
            .filter(|s| self.list.is_listed(s))
            .cloned()
            .collect();
        for s in listed {
            self.connecting.remove(&s);
            self.connected_or_refused(&s);
        }
    }

    /// Whether work naming `session` can run now: its connection is usable,
    /// or it was waited for long enough.
    fn ready(&self, session: &SessionRef) -> bool {
        self.conn(session)
            .is_some_and(|o| o.usable() || o.connected_at.elapsed() >= HOLD_TIMEOUT)
    }

    /// Runs `work` naming `session` (not the shown one) against its
    /// connection: at once when it is usable and nothing waits before it,
    /// else once it is (see [`Self::release_held`]); refused when it
    /// cannot be connected.
    pub(super) fn on_named(&mut self, session: SessionRef, work: Held) {
        self.touch(&session);
        if let Err(why) = self.connect(&session) {
            return work.refuse(self, why);
        }
        if self.ready(&session) && !self.held.contains_key(&session) {
            return self.run_held(&session, work);
        }
        if let Some(h) = self.held.get_mut(&session) {
            h.work.push(work);
            return;
        }
        self.pending_open_seq += 1;
        let seq = self.pending_open_seq;
        let s = session.clone();
        self.spawn_task(|weak| async move {
            Timer::after(HOLD_TIMEOUT + Duration::from_millis(50)).await;
            let Some(e) = weak.upgrade() else { return };
            let mut e = e.borrow_mut();
            if e.held.get(&s).is_some_and(|h| h.seq == seq) {
                e.release_held(&s);
                e.mark();
            }
        })
        .detach();
        self.held.insert(
            session,
            Holding {
                work: vec![work],
                seq,
            },
        );
    }

    /// Runs the work held for `session` once its connection is ready (see
    /// [`Self::ready`]).
    pub(super) fn release_held(&mut self, session: &SessionRef) {
        if !self.held.contains_key(session) || !self.ready(session) {
            return;
        }
        let Some(h) = self.held.remove(session) else {
            return;
        };
        for work in h.work {
            self.run_held(session, work);
        }
    }

    /// Refuses the work held for `session` with `why`.
    pub(super) fn refuse_held(&mut self, session: &SessionRef, why: String) {
        if let Some(h) = self.held.remove(session) {
            for work in h.work {
                work.refuse(self, why.clone());
            }
        }
    }

    fn run_held(&mut self, session: &SessionRef, work: Held) {
        // The connection may have gone meanwhile (its session ended).
        if !self.is_connected(session) {
            let why = format!("{} on {} is not connected", session.id, session.host);
            return work.refuse(self, why);
        }
        self.touch(session);
        match work {
            Held::Action {
                action,
                actor,
                reply,
            } => self.run_action(action, &actor, Some(session), reply),
            Held::State { uses, reply } => {
                let value = self.data_for(uses, Some(session));
                reply.send(Ok(json!({
                    "rev": self.publishing.rev,
                    "value": value,
                })));
            }
        }
        self.drop_if_ended(session);
        self.mark();
    }

    /// `$` with the optional fields in `uses`, the fields that speak of one
    /// session ([`SESSION_KEYS`]) built for `session`'s connection (the
    /// shown one's without it).
    pub(super) fn data_for(&self, uses: DataUses, session: Option<&SessionRef>) -> Value {
        self.data_of(uses, self.viewed_conn(session))
    }

    /// A subscription names `session` (`up`), or ended (`!up`): its
    /// connection is kept while it lasts.
    pub(super) fn hold_connection(&mut self, session: &SessionRef, up: bool) {
        if let Some(o) = self.conn_mut(session) {
            if up {
                o.holds += 1;
            } else {
                o.holds = o.holds.saturating_sub(1);
            }
            o.used = Instant::now();
        }
        // Its Screen view is polled while a client displays it.
        self.sync_screen_poller();
    }

    /// Drops `session`'s background connection, doing what leaving a
    /// session does: its dialogs and transcript are kept, its written
    /// prompts leave the outbox (their responses will not be seen). The
    /// shown connection never goes so.
    pub(super) fn drop_background(&mut self, session: &SessionRef) {
        if self.is_shown(session) || !self.is_connected(session) {
            return;
        }
        self.outbox_left(session);
        self.leave_session(session);
        self.keep_transcript(session);
        self.conns.remove(session);
        // A row looked up for it served its connection only.
        self.list.looked_up.remove(session);
        self.refuse_held(
            session,
            format!("the connection to {} on {} went", session.id, session.host),
        );
        self.drop_ended_waiting();
        self.mark();
    }

    /// Drops `session`'s background connection when its session ended
    /// while connected (the shown one stays, and so does one a
    /// subscription or held work names). One connected to a session that
    /// had ended already goes as an idle one does.
    pub(super) fn drop_if_ended(&mut self, session: &SessionRef) {
        let ended = !self.is_shown(session)
            && self.conn(session).is_some_and(|o| {
                o.ran && o.holds == 0 && matches!(o.conn.state, ConnState::Exited(_))
            });
        if ended && !self.held.contains_key(session) {
            self.drop_background(session);
        }
    }

    /// Whether the background connection to `session` may go (for its
    /// idle time or the cap): no subscription or held work names it.
    fn may_go(&self, session: &SessionRef, open: &OpenSession) -> bool {
        open.holds == 0 && !self.held.contains_key(session)
    }

    /// Keeps at most [`MAX_BACKGROUND`] background connections: the least
    /// recently used go first, never one a subscription or held work
    /// names.
    pub(super) fn cap_background(&mut self) {
        loop {
            if self.background_refs().count() <= MAX_BACKGROUND {
                return;
            }
            let oldest = self
                .background_refs()
                .filter_map(|s| self.conns.get(s).map(|o| (s, o)))
                .filter(|(s, o)| self.may_go(s, o))
                .min_by_key(|(_, o)| o.used)
                .map(|(s, _)| s.clone());
            let Some(s) = oldest else { return };
            self.drop_background(&s);
        }
    }

    /// Drops the background connections nothing named for
    /// [`BACKGROUND_IDLE`] (see [`Self::arm_sweeper`]).
    fn sweep_idle(&mut self) {
        let idle: Vec<SessionRef> = self
            .background_refs()
            .filter_map(|s| self.conns.get(s).map(|o| (s, o)))
            .filter(|(s, o)| self.may_go(s, o) && o.used.elapsed() >= BACKGROUND_IDLE)
            .map(|(s, _)| s.clone())
            .collect();
        for s in idle {
            self.drop_background(&s);
        }
    }

    /// Starts the task that drops idle background connections, unless it
    /// runs. It ends once there are none.
    pub(super) fn arm_sweeper(&mut self) {
        if self.sweeping || self.background_refs().next().is_none() {
            return;
        }
        self.sweeping = true;
        let tick = BACKGROUND_IDLE / 4;
        self.spawn_task(|weak| async move {
            loop {
                Timer::after(tick).await;
                let Some(e) = weak.upgrade() else { return };
                let mut e = e.borrow_mut();
                e.sweep_idle();
                if e.background_refs().next().is_none() {
                    e.sweeping = false;
                    return;
                }
            }
        })
        .detach();
    }
}

/// Why `session` cannot be connected: no row says it exists.
pub(super) fn not_listed(session: &SessionRef) -> String {
    format!(
        "{} on {} is not in the session list",
        session.id, session.host
    )
}
