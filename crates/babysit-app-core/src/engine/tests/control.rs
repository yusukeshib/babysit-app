//! The control socket ([`crate::control`]) on an engine with a fake
//! transport, and the clients' own fields of `$`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::{Value, json};

use super::{Deck, Fake, wait_for};
use crate::control::protocol::{Call, SchemaKind};
use crate::control::{Bound, Client, Hooks, bind_or_connect};
use crate::engine::{Actor, Event, Method, patch};
use crate::ui::DataUses;

/// A socket path of its own for test `name`.
fn socket(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("bsa-ctl-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    dir.join(crate::control::SOCKET_NAME)
}

/// Serves `deck`'s engine on a socket; the number of activations.
fn serve(deck: &Deck, name: &str) -> (std::path::PathBuf, Arc<AtomicUsize>) {
    let path = socket(name);
    let Bound::Listening(listener) = bind_or_connect(&path).unwrap() else {
        panic!("no app answers yet");
    };
    let activated = Arc::new(AtomicUsize::new(0));
    let count = activated.clone();
    listener.serve(
        deck.h.clone(),
        Hooks {
            activate: Box::new(move || {
                count.fetch_add(1, Ordering::SeqCst);
            }),
            window: None,
        },
    );
    (path, activated)
}

#[test]
fn the_window_answers_view_and_screenshot() {
    use crate::control::protocol::WindowQuery;
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    // Without a window: an error, `no window`.
    let (path, _) = serve(&deck, "nowindow");
    let mut c = Client::connect(&path).unwrap();
    let none = call(
        &mut c,
        Call::View {
            node: None,
            all: false,
        },
    );
    assert_eq!(none, Err("no window".to_owned()));
    let none = call(
        &mut c,
        Call::Screenshot {
            node: None,
            scale: None,
        },
    );
    assert_eq!(none, Err("no window".to_owned()));
    // With one: its answer, on its own thread; a sender dropped
    // unanswered is `no window` too.
    let path = socket("window");
    let Bound::Listening(listener) = bind_or_connect(&path).unwrap() else {
        panic!("no app answers yet");
    };
    listener.serve(
        deck.h.clone(),
        Hooks {
            activate: Box::new(|| {}),
            window: Some(Box::new(|query, reply| {
                std::thread::spawn(move || match query {
                    WindowQuery::View { node, all } => {
                        let _ = reply.send(Ok(json!({"node": node, "all": all})));
                    }
                    WindowQuery::Screenshot { .. } => drop(reply),
                });
            })),
        },
    );
    let mut c = Client::connect(&path).unwrap();
    let view = call(
        &mut c,
        Call::View {
            node: Some("composer".into()),
            all: true,
        },
    );
    assert_eq!(view, Ok(json!({"node": "composer", "all": true})));
    let shot = call(
        &mut c,
        Call::Screenshot {
            node: None,
            scale: None,
        },
    );
    assert_eq!(shot, Err("no window".to_owned()));
    // A scale out of range is refused before asking.
    let bad = call(
        &mut c,
        Call::Screenshot {
            node: None,
            scale: Some(0.),
        },
    );
    assert!(bad.unwrap_err().contains("scale"));
}

fn call(c: &mut Client, call: Call) -> Result<Value, String> {
    c.call(call).expect("the connection works")
}

fn act(c: &mut Client, action: Value) -> Result<Value, String> {
    call(
        c,
        Call::Action {
            action: serde_json::from_value(action).unwrap(),
        },
    )
}

#[test]
fn the_socket_binds_once_and_is_private() {
    use std::os::unix::fs::PermissionsExt as _;
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let (path, activated) = serve(&deck, "bind");
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&path), 0o600);
    assert_eq!(mode(path.parent().unwrap()), 0o700);
    // A second app finds the first, and hands its session over.
    let Bound::Running(mut c) = bind_or_connect(&path).unwrap() else {
        panic!("the first app answers");
    };
    call(
        &mut c,
        Call::Activate {
            session: Some(crate::transport::SessionRef::new("local", "s1")),
        },
    )
    .unwrap();
    assert_eq!(activated.load(Ordering::SeqCst), 1);
    // The human's: no notice.
    wait_for("the open session", || deck.data()["session"]["id"] == "s1");
    assert_eq!(deck.data()["deck"]["notices"][0], Value::Null);
    // A socket left by an app that ended is replaced.
    let stale = socket("stale");
    std::fs::create_dir_all(stale.parent().unwrap()).unwrap();
    drop(std::os::unix::net::UnixListener::bind(&stale).unwrap());
    assert!(matches!(
        bind_or_connect(&stale).unwrap(),
        Bound::Listening(_)
    ));
}

#[test]
fn another_uid_is_refused() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let path = socket("uid");
    let Bound::Listening(listener) = bind_or_connect(&path).unwrap() else {
        panic!("no app answers yet");
    };
    // SAFETY: cannot fail.
    let other = unsafe { libc::geteuid() } + 1;
    listener
        .only_uid(other)
        .serve(deck.h.clone(), Hooks::none());
    let mut c = Client::connect(&path).unwrap();
    let r = c.call(Call::Hello {
        actor: None,
        protocol: 1,
    });
    assert!(r.is_err(), "{r:?}");
}

#[test]
fn hello_actions_state_and_schemas() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let (path, _) = serve(&deck, "requests");
    let mut c = Client::connect(&path).unwrap();
    let hello = call(
        &mut c,
        Call::Hello {
            actor: Some("pi 0151".into()),
            protocol: 1,
        },
    )
    .unwrap();
    assert_eq!(
        hello,
        json!({"app_version": crate::control::APP_VERSION, "protocol": 1})
    );
    assert!(
        call(
            &mut c,
            Call::Hello {
                actor: None,
                protocol: 2
            }
        )
        .is_err()
    );
    // An action, and the state of its revision.
    let r = act(&mut c, json!({"name": "toggle_host", "host": "local"})).unwrap();
    let rev = r["rev"].as_u64().unwrap();
    let s = call(
        &mut c,
        Call::State {
            path: Some("$.sessions[0].collapsed".into()),
            min_rev: Some(rev),
            session: None,
        },
    )
    .unwrap();
    assert!(s["rev"].as_u64().unwrap() >= rev);
    assert_eq!(s["value"], true);
    let whole = call(
        &mut c,
        Call::State {
            path: None,
            min_rev: None,
            session: None,
        },
    )
    .unwrap();
    assert!(whole["value"]["deck"].is_object());
    // Every field: the raw rows too.
    assert!(
        whole["value"]["sessions"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r.get("raw").is_some())
    );
    assert!(
        call(
            &mut c,
            Call::State {
                path: Some("sessions".into()),
                min_rev: None,
                session: None
            }
        )
        .is_err()
    );
    // The guards are the window's: no update is offered.
    let refused = act(&mut c, json!({"name": "apply_update"}));
    assert!(refused.is_err(), "{refused:?}");
    // Not the open session: refused.
    assert!(
        act(
            &mut c,
            json!({"name": "abort", "host": "local", "id": "s1"})
        )
        .is_err()
    );
    // `min_rev` waits for its revision.
    let waiting = {
        let path = path.clone();
        std::thread::spawn(move || {
            let mut c = Client::connect(&path).unwrap();
            c.call(Call::State {
                path: Some("$.sessions[0].collapsed".into()),
                min_rev: Some(rev + 1),
                session: None,
            })
            .unwrap()
        })
    };
    act(&mut c, json!({"name": "toggle_host", "host": "local"})).unwrap();
    let later = waiting.join().unwrap().unwrap();
    assert!(later["rev"].as_u64().unwrap() > rev);
    // A revision far ahead is not there yet.
    let never = {
        let path = path.clone();
        std::thread::spawn(move || {
            let mut c = Client::connect(&path).unwrap();
            c.call(Call::State {
                path: None,
                min_rev: Some(rev + 1_000_000),
                session: None,
            })
        })
    };
    std::thread::sleep(std::time::Duration::from_millis(200));
    assert!(!never.is_finished());
    // Schemas.
    let actions = call(
        &mut c,
        Call::Schema {
            which: SchemaKind::Actions,
        },
    )
    .unwrap();
    let names: Vec<&str> = actions["actions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"open_session") && names.contains(&"stop_session"));
    assert!(actions["schema"]["oneOf"].is_array());
    let data = call(
        &mut c,
        Call::Schema {
            which: SchemaKind::Data,
        },
    )
    .unwrap();
    assert!(data["properties"]["sessions"].is_object(), "{data:#}");
    // A line that is no request.
    assert!(
        call(
            &mut c,
            Call::Schema {
                which: SchemaKind::Data
            }
        )
        .is_ok()
    );
}

/// The UI's words for an agent's action are those the CLI prints (which
/// `notify_about` checks in tests), for every action that has a notice.
#[test]
fn every_action_of_an_agent_has_its_words() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let s = json!({"host": "ts://h1", "id": "s1"});
    let named = [
        ("open_session", json!({})),
        ("open_link", json!({})),
        ("open_adjacent_session", json!({"direction": "next"})),
        ("open_adjacent_session", json!({"direction": "previous"})),
        ("go_back", json!({})),
        ("go_forward", json!({})),
        ("begin_new_session", json!({"host": null})),
        ("begin_new_session", json!({})),
        ("begin_rename", json!({})),
        ("begin_rename_host", json!({})),
        ("begin_new_section", json!({})),
        ("begin_rename_section", json!({"section": "Work"})),
        ("show_settings", json!({})),
        ("new_session", json!({})),
        ("stop_session", json!({})),
        ("rename_session", json!({"title": " New \"{name}\" "})),
        ("rename_session", json!({"title": null})),
        ("rename_host", json!({"label": "Studio"})),
        ("rename_host", json!({"label": null})),
        ("send_prompt", json!({"text": "secret"})),
        ("abort", json!({})),
        // Without words of its own.
        ("cancel_stop", json!({})),
    ];
    for shown in [None, Some(crate::transport::SessionRef::new("local", "s2"))] {
        deck.h.with(move |e| e.shown = shown);
        for (name, args) in &named {
            let mut raw = s.clone();
            raw["name"] = json!(name);
            for (k, v) in args.as_object().unwrap() {
                raw[k] = v.clone();
            }
            let action: crate::engine::Action = serde_json::from_value(raw).unwrap();
            for result in [
                json!({}),
                json!({"confirm": true, "session": {"id": "new"}}),
            ] {
                let action = action.clone();
                deck.h.with(move |e| {
                    let text = e.agent_notice("cli", &action, &result);
                    let about = e.agent_facts("cli", &action, &result);
                    assert!(!format!("{about:?}").contains("secret"));
                    e.notify_about(crate::driver::NoticeLevel::Info, text, about);
                });
            }
        }
    }
}

#[test]
fn subscribers_learn_who_acted_and_agents_actions_show_notices() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    let (path, _) = serve(&deck, "subscribe");
    let mut sub = Client::connect(&path).unwrap();
    call(
        &mut sub,
        Call::Subscribe {
            uses: None,
            session: None,
        },
    )
    .unwrap();
    let Some(Event::Snapshot {
        mut data, mut rev, ..
    }) = sub.next_event().unwrap()
    else {
        panic!("a snapshot first");
    };
    // A subscribed connection takes no other request.
    assert!(
        sub.call(Call::Schema {
            which: SchemaKind::Data
        })
        .unwrap()
        .is_err()
    );
    let mut c = Client::connect(&path).unwrap();
    call(
        &mut c,
        Call::Hello {
            actor: Some("pi 0151".into()),
            protocol: 1,
        },
    )
    .unwrap();
    let r = act(
        &mut c,
        json!({"name": "open_session", "host": "local", "id": "s1"}),
    )
    .unwrap();
    let shown = r["rev"].as_u64().unwrap();
    let mut actors = Vec::new();
    while rev < shown {
        match sub.next_event().unwrap().unwrap() {
            Event::Patch {
                rev: r,
                ops,
                actors: a,
                ..
            } => {
                assert_eq!(r, rev + 1);
                for op in &ops {
                    patch::apply(&mut data, op).unwrap();
                }
                rev = r;
                actors.extend(a);
            }
            Event::Snapshot { .. } => panic!("a second snapshot"),
        }
    }
    assert!(
        actors.contains(&Actor::Agent("pi 0151".into())),
        "{actors:?}"
    );
    assert_eq!(
        data["deck"]["notices"][0]["text"],
        "pi 0151: opened s1 on local"
    );
    assert_eq!(data["deck"]["notices"][0]["level"], "info");
    // The human's actions show no notice, and name the human.
    let (tx, mut rx) = futures::channel::mpsc::unbounded();
    deck.h.with(move |e| e.subscribe(0, tx, None));
    futures::executor::block_on(deck.h.action(crate::engine::Action::ToggleHost {
        host: "local".into(),
    }))
    .unwrap();
    let mut human = Vec::new();
    while let Ok(e) = rx.try_recv() {
        if let Event::Patch { actors, .. } = e {
            human.extend(actors);
        }
    }
    assert_eq!(human, vec![Actor::Human]);
    assert_eq!(deck.data()["deck"]["notices"].as_array().unwrap().len(), 1);
    // A client going away ends its subscription.
    drop(sub);
    wait_for("the subscription to end", || {
        deck.h.with(|e| {
            e.mark();
            e.publish();
            e.publishing.subscribers.len() == 1
        })
    });
}

/// Each client gets its own fields: the window's patches are those it got
/// alone, and a client reading every field gets the raw ones.
#[test]
fn each_client_gets_its_own_fields() {
    let fake = Fake::new();
    let deck = Deck::new(&fake);
    deck.show_all();
    let window = crate::ui::DataUses {
        session_raw: false,
        ..crate::ui::DataUses::ALL
    };
    futures::executor::block_on(deck.h.call(Method::Uses(window))).unwrap();
    let mut win_rx = deck.h.subscribe();
    let other = deck.h.client();
    let mut all_rx = other.subscribe();
    let (mut win, mut all) = (Value::Null, Value::Null);
    let (mut win_rev, mut all_rev, mut n) = (0, 0, 0);
    wait_for("the snapshots", || {
        super::drain(&mut win_rx, &mut win, &mut win_rev, &mut n);
        super::drain(&mut all_rx, &mut all, &mut all_rev, &mut n);
        !win.is_null() && !all.is_null()
    });
    let raw = |d: &Value| {
        super::sessions(d)
            .iter()
            .any(|r| r.get("raw").is_some_and(|r| !r.is_null()))
    };
    assert!(!raw(&win) && raw(&all));
    for (i, action) in [
        json!({"name": "toggle_host", "host": "local"}),
        json!({"name": "open_session", "host": "local", "id": "s1"}),
        json!({"name": "set_filter", "field": "query", "value": "s"}),
    ]
    .into_iter()
    .enumerate()
    {
        let before = deck.h.with(move |e| e.data_with(window));
        let r = deck.act(action).unwrap();
        let shown = r["rev"].as_u64().unwrap();
        let after = deck.h.with(move |e| e.data_with(window));
        let mut got = Vec::new();
        wait_for("the patches", || {
            while let Ok(e) = win_rx.try_recv() {
                if let Event::Patch { rev, ops, .. } = e {
                    assert_eq!(rev, win_rev + 1);
                    win_rev = rev;
                    for op in &ops {
                        patch::apply(&mut win, op).unwrap();
                    }
                    got.extend(ops);
                }
            }
            super::drain(&mut all_rx, &mut all, &mut all_rev, &mut n);
            win_rev >= shown && all_rev >= shown
        });
        // What the window alone would have got.
        if before != after {
            assert_eq!(got, patch::diff(&before, &after), "step {i}");
        }
        assert_eq!(win, after, "step {i}");
        assert_eq!(all_rev, win_rev);
        assert_eq!(all, deck.h.with(|e| e.data()), "step {i}");
        assert!(!raw(&win));
    }
    // Only the window's fields are built while it is the only subscriber.
    drop(all_rx);
    drop(other);
    wait_for("one set of fields", || {
        deck.h.with(move |e| {
            e.mark();
            e.publish();
            e.publishing.published(DataUses::ALL).is_none()
                && e.publishing.published(window).is_some()
        })
    });
}
