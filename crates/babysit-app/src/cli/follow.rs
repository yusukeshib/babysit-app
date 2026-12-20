//! `watch` and `wait`: a subscription to the app's state (a snapshot,
//! then patches), kept up to date here.

use std::io;
use std::time::Instant;

use babysit_app_core::control::protocol::Call;
use babysit_app_core::control::{self, Client};
use babysit_app_core::engine::{Actor, Event, patch};
use babysit_app_core::ui::path::truthy;
use serde_json::{Value, json};

use super::connect::{connect, lost, request};
use super::{Failure, Global, REFUSED, TIMEOUT, WaitArgs, WatchArgs, emit, print_json};

/// The state `$` a subscription has shown so far.
#[derive(Default)]
pub(super) struct Follower {
    pub(super) data: Value,
    pub(super) rev: u64,
}

impl Follower {
    /// Takes `event` in: the revision it shows, and who acted in it.
    pub(super) fn take(&mut self, event: Event) -> Result<Vec<Actor>, Failure> {
        match event {
            Event::Snapshot {
                rev, data, actors, ..
            } => {
                self.data = data;
                self.rev = rev;
                Ok(actors)
            }
            Event::Patch {
                rev, ops, actors, ..
            } => {
                for op in &ops {
                    patch::apply(&mut self.data, op).map_err(|e| {
                        Failure::new(1, format!("revision {rev} does not apply: {e}"))
                    })?;
                }
                self.rev = rev;
                Ok(actors)
            }
        }
    }

    pub(super) fn at(&self, path: &str) -> Result<Value, Failure> {
        control::select(&self.data, path).map_err(|e| Failure::new(REFUSED, e))
    }
}

/// Checks `path` before connecting.
fn check_path(path: &str) -> Result<(), Failure> {
    control::select(&Value::Null, path)
        .map(drop)
        .map_err(|e| Failure::new(REFUSED, e))
}

/// The next event; `None` once `client`'s read timeout passed.
pub(super) fn next_event(client: &mut Client) -> Result<Option<Event>, Failure> {
    match client.next_event() {
        Ok(Some(event)) => Ok(Some(event)),
        Ok(None) => Err(Failure::new(
            super::NO_APP,
            "the app closed the connection".to_owned(),
        )),
        Err(e) if timed_out(&e) => Ok(None),
        Err(e) => Err(lost(e)),
    }
}

fn timed_out(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
    )
}

pub fn watch(a: WatchArgs, g: &Global) -> Result<(), Failure> {
    if let Some(path) = &a.path {
        check_path(path)?;
    }
    let mut client = connect(g)?;
    let session = super::shortcuts::given_session(&mut client, a.session.as_deref())?;
    request(
        &mut client,
        Call::Subscribe {
            uses: None,
            session,
        },
    )?;
    let mut follower = Follower::default();
    let mut last: Option<Value> = None;
    loop {
        let Some(event) = next_event(&mut client)? else {
            continue;
        };
        let Some(path) = &a.path else {
            emit(&serde_json::to_string(&event).expect("an event"))?;
            continue;
        };
        let actors = follower.take(event)?;
        let value = follower.at(path)?;
        if last.as_ref() != Some(&value) {
            let line = json!({"rev": follower.rev, "actors": actors, "value": value});
            emit(&line.to_string())?;
            last = Some(value);
        }
    }
}

/// What `wait` waits for.
enum Condition {
    Equals(Value),
    /// Another value than the first one seen.
    Changed(Option<Value>),
    Truthy,
}

impl Condition {
    fn met(&mut self, value: &Value) -> bool {
        match self {
            Condition::Equals(v) => v == value,
            Condition::Truthy => truthy(value),
            Condition::Changed(first) => match first {
                None => {
                    *first = Some(value.clone());
                    false
                }
                Some(first) => first != value,
            },
        }
    }
}

pub fn wait(a: WaitArgs, g: &Global) -> Result<(), Failure> {
    check_path(&a.path)?;
    let deadline = a.timeout.0.map(|t| Instant::now() + t);
    let mut condition = match (a.equals, a.changed) {
        (Some(v), _) => Condition::Equals(v),
        (None, true) => Condition::Changed(None),
        (None, false) => Condition::Truthy,
    };
    let mut follower = Follower::default();
    let expired = |follower: &Follower| {
        let now = match follower.rev {
            0 => String::new(),
            _ => match follower.at(&a.path) {
                Ok(v) => format!(" ({} is {v} at revision {})", a.path, follower.rev),
                Err(_) => String::new(),
            },
        };
        Failure::new(TIMEOUT, format!("timed out after {}{now}", a.timeout))
    };
    // The time left, set as the read timeout; `false` once it is up.
    let set_left = |client: &Client| -> bool {
        let Some(deadline) = deadline else {
            return true;
        };
        let left = deadline.saturating_duration_since(Instant::now());
        !left.is_zero() && client.set_read_timeout(Some(left)).is_ok()
    };
    let mut client = connect(g)?;
    let session = super::shortcuts::given_session(&mut client, a.session.as_deref())?;
    if !set_left(&client) {
        return Err(expired(&follower));
    }
    match client.call(Call::Subscribe {
        uses: None,
        session,
    }) {
        Ok(Ok(_)) => {}
        Ok(Err(e)) => return Err(Failure::new(REFUSED, e)),
        Err(e) if timed_out(&e) => return Err(expired(&follower)),
        Err(e) => return Err(lost(e)),
    }
    loop {
        if !set_left(&client) {
            return Err(expired(&follower));
        }
        let Some(event) = next_event(&mut client)? else {
            return Err(expired(&follower));
        };
        follower.take(event)?;
        let value = follower.at(&a.path)?;
        if condition.met(&value) {
            return print_json(&json!({"rev": follower.rev, "value": value}), g.json);
        }
    }
}
