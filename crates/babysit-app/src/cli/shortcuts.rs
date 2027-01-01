//! The shortcuts for what people do most: each names an engine action
//! (sent with the socket's `action`, as `babysit-app action` sends it) or
//! reads the state (the socket's `state`, as `babysit-app state` does),
//! without writing the action's JSON. An action on a session is for the
//! open session (`$.session`) unless `--session` names another; whether
//! the engine takes it for a session that is not open is the engine's
//! decision.

use std::collections::HashMap;
use std::io::Read as _;

use babysit_app_core::control::Client;
use babysit_app_core::control::protocol::Call;
use babysit_app_core::link::{self, Link};
use clap::{ArgGroup, Args, Subcommand};
use serde_json::{Map, Value, json};

use super::connect::{connect, request};
use super::follow::{Follower, next_event};
use super::{Failure, Global, REFUSED, USAGE, act, emit, print_json, state_at, state_of};
use babysit_app_core::transport::SessionRef;

/// `set_filter` and `toggle_filter`'s fields (`FilterField`).
const FILTER_FIELDS: [&str; 6] = [
    "query",
    "hosts",
    "kinds",
    "running_only",
    "online_only",
    "active_only",
];
/// `set_group_by`'s values (`GroupBy`).
const GROUP_BY: [&str; 3] = ["host", "kind", "parent"];
/// `set_sort_by`'s values (`SortBy`).
const SORT_BY: [&str; 2] = ["recent", "label"];
/// The sidebar's sections by type (`SessionGroup`, `toggle_group`).
const SESSION_GROUPS: [&str; 3] = ["agents", "subagents", "processes"];
/// `set_font`'s roles (`FontRole`).
const FONT_ROLES: [&str; 2] = ["ui", "mono"];

/// The shortcuts.
#[derive(Subcommand, Debug)]
pub enum Shortcut {
    /// Open a session: HOST/ID, an ID the sidebar lists (on one host;
    /// `local` when it lists none), or a `babysit://open` link.
    Open {
        /// HOST/ID (`local/4f39`, `ts://name/4f39`), ID or
        /// `babysit://open?host=...&session=...`.
        session: String,
    },
    /// Open the session of the sidebar row below the open session's.
    Next,
    /// Open the session of the sidebar row above the open session's.
    Prev,
    /// Go back to the session shown before (Back; on a touch screen the
    /// open session's parent session).
    Back,
    /// Go forward again after `back` (Forward).
    Forward,
    /// Print the open session: its host, id, title, status and kind.
    Current,
    /// List the sidebar's rows: the sessions its filter shows, under their
    /// sections (`--json`: `$.sessions`).
    Sessions,
    /// Print a session's transcript (the open session's, or --session's):
    /// a record a line, its role and text (`--json`: `$.current.items`).
    Transcript(TranscriptArgs),
    /// Start pi on HOST, in the home folder there, and open it.
    New {
        /// `local`, an SSH destination or `ts://<name>`.
        host: String,
    },
    /// Set a session's title, or remove it with --clear.
    Rename(RenameArgs),
    /// The user's sidebar sections, listed at the top of the sidebar
    /// with their sessions whatever the filter shows: list them (the
    /// default), make, rename, delete or move one, or move a session in or
    /// out (a session is in one at most).
    Sections {
        #[command(subcommand)]
        command: Option<SectionsCommand>,
    },
    /// Stop (kill) a session. With --yes at once; else the window asks the
    /// human to confirm (`$.deck.confirm_stop`).
    Stop(StopArgs),
    /// Send a prompt to a session, shown or not (it steers a run that
    /// streams). Nothing the human sees changes.
    Prompt(PromptArgs),
    /// Interrupt a session's run as Esc does; print the queued messages
    /// it took back.
    Abort(SessionArg),
    /// Take a session's queued messages back without interrupting; print
    /// them.
    Dequeue(SessionArg),
    /// Print a session's model and the models it offers, or switch to
    /// VALUE.
    Model(ChoiceArgs),
    /// Print a session's thinking level and the levels it offers, or
    /// switch to VALUE.
    Thinking(ChoiceArgs),
    /// Print a session's dialogs waiting for an answer, or answer one
    /// (--value, --confirmed or --cancelled).
    Dialog(DialogArgs),
    /// The outbox: list the open session's entries (the default; another
    /// session's with --session, every session's with --all), cancel or
    /// retry one.
    Outbox {
        #[command(subcommand)]
        command: Option<OutboxCommand>,
    },
    /// Print the sidebar's filter, or change it.
    Filter {
        #[command(subcommand)]
        command: Option<FilterCommand>,
    },
    /// Print how the sidebar is divided into sections, or set it.
    GroupBy {
        /// `host` (a section per host), `kind` (per type of session) or
        /// `parent` (no sections, each session under its parent).
        #[arg(value_parser = GROUP_BY)]
        value: Option<String>,
    },
    /// Print how the sidebar's rows are ordered, or set it.
    SortBy {
        /// `recent` (newest first) or `label` (by title, else id).
        #[arg(value_parser = SORT_BY)]
        value: Option<String>,
    },
    /// Open or close a sidebar section: a host's, a type's or a user's.
    Section {
        /// A host (`local`, `ts://name`), `agents`, `subagents` or
        /// `processes` (the sections when grouped by kind), or a user
        /// section's id or name (see `sections`).
        name: String,
    },
    /// Follow, label, hide or show a host.
    Host {
        #[command(subcommand)]
        command: HostCommand,
    },
    /// Print the settings, or change one.
    Settings {
        #[command(subcommand)]
        command: Option<SettingsCommand>,
    },
    /// Print the app's notices (`$.deck.notices`, the toasts), or dismiss
    /// one.
    Notices {
        #[command(subcommand)]
        command: Option<NoticesCommand>,
    },
}

#[derive(Args, Debug)]
pub struct SessionArg {
    /// The session, shown or not (HOST/ID, ID or a `babysit://` link;
    /// default: the open session). The app connects to it in the
    /// background if need be; nothing the human sees changes. Agents:
    /// always pass it, so the result does not depend on what the human
    /// has open.
    #[arg(long, value_name = "SESSION")]
    session: Option<String>,
}

#[derive(Args, Debug)]
pub struct TranscriptArgs {
    #[command(flatten)]
    session: SessionArg,
    /// Only the last N records.
    #[arg(long, value_name = "N")]
    last: Option<usize>,
    /// Then follow it: each record that is new or changed, once it is
    /// complete (not streaming or running), as JSON Lines. Without
    /// --session, it ends when another session is opened.
    #[arg(long)]
    follow: bool,
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("new_title").required(true).args(["title", "clear"])))]
pub struct RenameArgs {
    #[command(flatten)]
    session: SessionArg,
    /// The new title.
    title: Option<String>,
    /// Remove the title.
    #[arg(long)]
    clear: bool,
}

#[derive(Subcommand, Debug)]
pub enum SectionsCommand {
    /// Make a section named NAME, below the others; with --session, the
    /// session moves into it.
    New {
        name: String,
        /// A session to move into it (HOST/ID, ID or a `babysit://` link).
        #[arg(long, value_name = "SESSION")]
        session: Option<String>,
    },
    /// Rename SECTION (its id or name) to NAME.
    Rename { section: String, name: String },
    /// Delete SECTION (its id or name): its sessions go back to their own
    /// sections.
    Delete { section: String },
    /// Move SECTION (its id or name) to the place of section TO.
    Move {
        section: String,
        /// The section whose place it takes (its id or name).
        #[arg(long)]
        to: String,
    },
    /// Move a session into SECTION (its id or name), out of the one it
    /// was in.
    Add {
        section: String,
        #[command(flatten)]
        session: SessionArg,
    },
    /// Move a session out of its section.
    Remove {
        #[command(flatten)]
        session: SessionArg,
    },
}

#[derive(Args, Debug)]
pub struct StopArgs {
    #[command(flatten)]
    session: SessionArg,
    /// Stop it at once: the caller has asked already.
    #[arg(long, short)]
    yes: bool,
}

#[derive(Args, Debug)]
pub struct PromptArgs {
    #[command(flatten)]
    session: SessionArg,
    /// The prompt; `-` reads it from stdin.
    text: String,
}

#[derive(Args, Debug)]
pub struct ChoiceArgs {
    #[command(flatten)]
    session: SessionArg,
    /// The option's value to switch to (as listed without it).
    value: Option<String>,
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("answer").args(["value", "confirmed", "cancelled"])))]
pub struct DialogArgs {
    #[command(flatten)]
    session: SessionArg,
    /// The dialog to answer (default: the one waiting).
    #[arg(long, value_name = "ID")]
    request_id: Option<String>,
    /// Answer a select, input or editor dialog with this text.
    #[arg(long, value_name = "TEXT")]
    value: Option<String>,
    /// Answer a confirm dialog: true or false.
    #[arg(long, value_name = "BOOL")]
    confirmed: Option<bool>,
    /// Cancel the dialog (any).
    #[arg(long)]
    cancelled: bool,
}

#[derive(Subcommand, Debug)]
pub enum OutboxCommand {
    /// List the entries: key, kind, state and text (with --all, each
    /// session's HOST/ID first).
    Ls(OutboxLsArgs),
    /// Cancel entry KEY (queued or failed; one being sent if it wrote
    /// nothing).
    Cancel {
        key: String,
        #[command(flatten)]
        session: SessionArg,
    },
}

#[derive(Args, Debug)]
#[command(group(ArgGroup::new("which").args(["session", "all"])))]
pub struct OutboxLsArgs {
    /// This session's entries, open or not (HOST/ID, ID or a
    /// `babysit://` link).
    #[arg(long, value_name = "SESSION")]
    session: Option<String>,
    /// Every session's entries.
    #[arg(long)]
    all: bool,
}

#[derive(Subcommand, Debug)]
pub enum FilterCommand {
    /// Set FIELD to VALUE (`hosts`, `kinds`: comma-separated; the
    /// `*_only` fields: true or false).
    Set {
        #[arg(value_parser = FILTER_FIELDS)]
        field: String,
        value: String,
    },
    /// Toggle FIELD, or VALUE in it.
    Toggle {
        #[arg(value_parser = FILTER_FIELDS)]
        field: String,
        value: Option<String>,
    },
    /// Back to the default filter.
    Reset,
}

#[derive(Subcommand, Debug)]
pub enum HostCommand {
    /// Follow HOST besides those babysit reports (it is kept once it
    /// answers).
    Add { host: String },
    /// Set HOST's label (`babysit host-label`), or remove it with --clear.
    #[command(group(ArgGroup::new("new_label").required(true).args(["label", "clear"])))]
    Rename {
        host: String,
        label: Option<String>,
        /// Remove the label.
        #[arg(long)]
        clear: bool,
    },
    /// Hide HOST while its list is not followed.
    Hide { host: String },
    /// Show HOST again.
    Show { host: String },
}

#[derive(Subcommand, Debug)]
pub enum SettingsCommand {
    /// Change the text size: `bigger`, `smaller`, `normal`, or a scale
    /// in percent.
    TextSize { size: String },
    /// Use FAMILY for the text of ROLE (`ui` or `mono`); without it, the
    /// system's.
    Font {
        #[arg(value_parser = FONT_ROLES)]
        role: String,
        family: Option<String>,
    },
    /// Show or hide the records the agent's interface does not show.
    QuietRecords {
        #[arg(value_parser = ["show", "hide"])]
        choice: String,
    },
}

#[derive(Subcommand, Debug)]
pub enum NoticesCommand {
    /// Remove notice ID.
    Dismiss { id: u64 },
}

/// Where the shortcuts read the app's state `$`: the app, or a test's.
pub(super) trait State {
    /// The value at `path` (a missing one is null).
    fn at(&mut self, path: &str) -> Result<Value, Failure>;
    /// The value at `path`, with the fields of one session speaking of
    /// `session` (see `Call::State`): once the app's connection to it is
    /// usable.
    fn at_of(&mut self, path: &str, session: &(String, String)) -> Result<Value, Failure>;
}

impl State for Client {
    fn at(&mut self, path: &str) -> Result<Value, Failure> {
        state_at(self, path)
    }
    fn at_of(&mut self, path: &str, session: &(String, String)) -> Result<Value, Failure> {
        let s = SessionRef::new(session.0.clone(), session.1.clone());
        state_of(self, path, Some(s))
    }
}

/// The session `--session` gives (HOST/ID, ID or a `babysit://` link), if
/// any.
pub(super) fn given_session(
    state: &mut dyn State,
    given: Option<&str>,
) -> Result<Option<SessionRef>, Failure> {
    let Some(given) = given else { return Ok(None) };
    Ok(Some(match resolve(state, given)? {
        Given::Session { host, id } | Given::Link { host, id } => SessionRef::new(host, id),
    }))
}

/// What a shortcut does.
#[derive(Debug, PartialEq)]
enum Plan {
    /// Runs `action` and prints its result; then says `note` on stderr.
    Act {
        action: Value,
        note: Option<&'static str>,
    },
    /// Prints `json` with `--json`, else `text`.
    Show { json: Value, text: String },
    /// Follows a session's transcript (the open session's, or
    /// `session`'s), from its last `last` records (all without it).
    Follow {
        last: Option<usize>,
        session: Option<(String, String)>,
    },
}

/// Runs shortcut `s`.
pub fn run(s: Shortcut, g: &Global) -> Result<(), Failure> {
    let mut client = connect(g)?;
    let plan = plan(s, &mut client, &mut read_stdin)?;
    match plan {
        Plan::Act { action, note } => {
            let Value::Object(action) = action else {
                unreachable!("an action is an object");
            };
            let result = act(&mut client, action)?;
            print_json(&result, false)?;
            if let Some(note) = note {
                eprintln!("babysit-app: {note}");
            }
            Ok(())
        }
        Plan::Show { json, text } => {
            if g.json {
                print_json(&json, false)
            } else if text.trim_end().is_empty() {
                Ok(())
            } else {
                emit(text.trim_end())
            }
        }
        Plan::Follow { last, session } => follow_transcript(client, last, session),
    }
}

fn read_stdin() -> Result<String, Failure> {
    let mut text = String::new();
    std::io::stdin()
        .read_to_string(&mut text)
        .map_err(|e| Failure::new(REFUSED, format!("stdin: {e}")))?;
    Ok(text)
}

/// An action: `name` and its arguments.
fn action(name: &str, args: Value) -> Plan {
    let mut action = Map::new();
    action.insert("name".to_owned(), name.into());
    if let Value::Object(args) = args {
        action.extend(args);
    }
    Plan::Act {
        action: Value::Object(action),
        note: None,
    }
}

/// What shortcut `s` does, reading what it needs of `$` from `state`
/// (and a prompt `-` from `stdin`).
fn plan(
    s: Shortcut,
    state: &mut dyn State,
    stdin: &mut dyn FnMut() -> Result<String, Failure>,
) -> Result<Plan, Failure> {
    Ok(match s {
        Shortcut::Open { session } => match resolve(state, &session)? {
            Given::Session { host, id } => action("open_session", json!({"host": host, "id": id})),
            Given::Link { host, id } => action("open_link", json!({"host": host, "id": id})),
        },
        Shortcut::Next => action("open_adjacent_session", json!({"direction": "next"})),
        Shortcut::Prev => action("open_adjacent_session", json!({"direction": "previous"})),
        Shortcut::Back => {
            let (host, id) = open_session(state, false)?;
            action("go_back", json!({"host": host, "id": id}))
        }
        Shortcut::Forward => {
            let (host, id) = open_session(state, false)?;
            action("go_forward", json!({"host": host, "id": id}))
        }
        Shortcut::Current => {
            open_session(state, false)?;
            let s = state.at("$.session")?;
            let json = json!({
                "host": s["host"], "id": s["id"], "title": s["title"],
                "status": s["status"], "kind": s["kind"],
            });
            let text = ["host", "id", "title", "status", "kind"]
                .iter()
                .map(|k| format!("{k}: {}", text_of(&json[*k])))
                .collect::<Vec<_>>()
                .join("\n");
            Plan::Show { json, text }
        }
        Shortcut::Sessions => {
            let rows = state.at("$.sessions")?;
            let text = sessions_text(rows.as_array().map_or(&[][..], Vec::as_slice));
            Plan::Show { json: rows, text }
        }
        Shortcut::Transcript(a) => {
            let session = match &a.session.session {
                Some(_) => Some(target(state, &a.session)?),
                None => None,
            };
            if a.follow {
                return Ok(Plan::Follow {
                    last: a.last,
                    session,
                });
            }
            let items = match &session {
                Some(s) => state.at_of("$.current.items", s)?,
                None => {
                    open_session(state, false)?;
                    state.at("$.current.items")?
                }
            };
            let items = items.as_array().cloned().unwrap_or_default();
            let from = items.len().saturating_sub(a.last.unwrap_or(usize::MAX));
            let items = items[from..].to_vec();
            let text = items.iter().map(record_text).collect::<String>();
            Plan::Show {
                json: Value::Array(items),
                text,
            }
        }
        Shortcut::New { host } => action("new_session", json!({"host": host})),
        Shortcut::Rename(a) => {
            let (host, id) = target(state, &a.session)?;
            let mut args = json!({"host": host, "id": id});
            if let Some(title) = a.title.filter(|_| !a.clear) {
                args["title"] = title.into();
            }
            action("rename_session", args)
        }
        Shortcut::Sections { command } => match command {
            None => {
                let rows = state.at("$.sessions")?;
                let sections: Vec<Value> = rows
                    .as_array()
                    .map_or(&[][..], Vec::as_slice)
                    .iter()
                    .filter(|r| r["kind"] == "section")
                    .map(|r| {
                        json!({
                            "section": r["section"], "name": r["label"],
                            "count": r["count"], "collapsed": r["collapsed"],
                        })
                    })
                    .collect();
                let text = sections
                    .iter()
                    .map(|s| {
                        format!(
                            "{}  {} ({})\n",
                            text_of(&s["section"]),
                            text_of(&s["name"]),
                            text_of(&s["count"])
                        )
                    })
                    .collect();
                Plan::Show {
                    json: Value::Array(sections),
                    text,
                }
            }
            Some(SectionsCommand::New { name, session }) => {
                let mut args = json!({"label": name});
                if let Some(s) = session {
                    let (host, id) = target(state, &SessionArg { session: Some(s) })?;
                    args["host"] = host.into();
                    args["id"] = id.into();
                }
                action("create_section", args)
            }
            Some(SectionsCommand::Rename { section, name }) => action(
                "rename_section",
                json!({"section": user_section(state, &section)?, "label": name}),
            ),
            Some(SectionsCommand::Delete { section }) => action(
                "delete_section",
                json!({"section": user_section(state, &section)?}),
            ),
            Some(SectionsCommand::Move { section, to }) => action(
                "move_section",
                json!({
                    "section": user_section(state, &section)?,
                    "to": user_section(state, &to)?,
                }),
            ),
            Some(SectionsCommand::Add { section, session }) => {
                let section = user_section(state, &section)?;
                let (host, id) = target(state, &session)?;
                action(
                    "move_to_section",
                    json!({"host": host, "id": id, "section": section}),
                )
            }
            Some(SectionsCommand::Remove { session }) => {
                let (host, id) = target(state, &session)?;
                action("move_to_section", json!({"host": host, "id": id}))
            }
        },
        Shortcut::Stop(a) => {
            let (host, id) = target(state, &a.session)?;
            if a.yes {
                action(
                    "stop_session",
                    json!({"host": host, "id": id, "confirmed": true}),
                )
            } else {
                let Plan::Act { action, .. } =
                    action("stop_session", json!({"host": host, "id": id}))
                else {
                    unreachable!()
                };
                Plan::Act {
                    action,
                    note: Some(
                        "waiting for the human to confirm in the window ($.deck.confirm_stop); \
                         pass --yes to stop at once",
                    ),
                }
            }
        }
        Shortcut::Prompt(a) => {
            let (host, id) = target(state, &a.session)?;
            let text = if a.text == "-" {
                let text = stdin()?;
                text.trim_end_matches(['\n', '\r']).to_owned()
            } else {
                a.text
            };
            if text.trim().is_empty() {
                return Err(Failure::new(USAGE, "the prompt is empty".to_owned()));
            }
            action("send_prompt", json!({"host": host, "id": id, "text": text}))
        }
        Shortcut::Abort(a) => {
            let (host, id) = target(state, &a)?;
            action("abort", json!({"host": host, "id": id}))
        }
        Shortcut::Dequeue(a) => {
            let (host, id) = target(state, &a)?;
            action("dequeue", json!({"host": host, "id": id}))
        }
        Shortcut::Model(a) => choice(state, a, Choice::Model)?,
        Shortcut::Thinking(a) => choice(state, a, Choice::Thinking)?,
        Shortcut::Dialog(a) => dialog(state, a)?,
        Shortcut::Outbox { command } => match command.unwrap_or(OutboxCommand::Ls(OutboxLsArgs {
            session: None,
            all: false,
        })) {
            OutboxCommand::Ls(a) => {
                let entries = if a.all {
                    state.at("$.outbox")?
                } else if let Some(s) = &a.session {
                    let (host, id) = match resolve(state, s)? {
                        Given::Session { host, id } | Given::Link { host, id } => (host, id),
                    };
                    let all = state.at("$.outbox")?;
                    Value::Array(
                        all.as_array()
                            .into_iter()
                            .flatten()
                            .filter(|e| e["host"] == host.as_str() && e["id"] == id.as_str())
                            .cloned()
                            .collect(),
                    )
                } else {
                    open_session(state, false)?;
                    state.at("$.session.outbox")?
                };
                let text = entries
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|e| {
                        let session = if a.all {
                            format!("{}/{}  ", text_of(&e["host"]), text_of(&e["id"]))
                        } else {
                            String::new()
                        };
                        format!(
                            "{session}{}  {}  {}  {}\n",
                            text_of(&e["key"]),
                            text_of(&e["kind"]),
                            text_of(&e["state_text"]),
                            one_line(e["text"].as_str().unwrap_or_default())
                        )
                    })
                    .collect();
                Plan::Show {
                    json: entries,
                    text,
                }
            }
            OutboxCommand::Cancel { key, session } => {
                let (host, id) = target(state, &session)?;
                action("cancel_outbox", json!({"host": host, "id": id, "key": key}))
            }
        },
        Shortcut::Filter { command } => match command {
            None => {
                let filter = state.at("$.filter")?;
                let mut text: String = FILTER_FIELDS
                    .iter()
                    .map(|f| format!("{f}: {}\n", text_of(&filter[*f])))
                    .collect();
                text.push_str(&format!(
                    "shown: {} of {}\n",
                    text_of(&filter["shown"]),
                    text_of(&filter["total"])
                ));
                Plan::Show { json: filter, text }
            }
            Some(FilterCommand::Set { field, value }) => {
                action("set_filter", json!({"field": field, "value": value}))
            }
            Some(FilterCommand::Toggle { field, value }) => {
                let mut args = json!({"field": field});
                if let Some(value) = value {
                    args["value"] = value.into();
                }
                action("toggle_filter", args)
            }
            Some(FilterCommand::Reset) => action("reset_filter", json!({})),
        },
        Shortcut::GroupBy { value } => setting(state, value, "$.group_by", "set_group_by")?,
        Shortcut::SortBy { value } => setting(state, value, "$.sort_by", "set_sort_by")?,
        Shortcut::Section { name } => {
            if SESSION_GROUPS.contains(&name.as_str()) {
                action("toggle_group", json!({"group": name}))
            } else if let Some(section) = find_user_section(state, &name)?
                // A host's section first: a user section named like a host
                // does not hide it.
                && !state
                    .at("$.sessions")?
                    .as_array()
                    .is_some_and(|r| r.iter().any(|r| r["kind"] == "host" && r["host"] == *name))
            {
                action("toggle_section", json!({"section": section}))
            } else {
                action("toggle_host", json!({"host": name}))
            }
        }
        Shortcut::Host { command } => match command {
            HostCommand::Add { host } => action("add_host", json!({"host": host})),
            HostCommand::Rename { host, label, clear } => {
                let mut args = json!({"host": host});
                if let Some(label) = label.filter(|_| !clear) {
                    args["label"] = label.into();
                }
                action("rename_host", args)
            }
            HostCommand::Hide { host } => action("hide_host", json!({"host": host})),
            HostCommand::Show { host } => action("show_host", json!({"host": host})),
        },
        Shortcut::Settings { command } => match command {
            None => {
                let s = state.at("$.app.settings")?;
                let quiet = state.at("$.current.quiet_shown")?;
                let json = json!({
                    "text_size": s["text_size"], "text_scale": s["text_scale"],
                    "ui_font": s["ui_font"], "mono_font": s["mono_font"],
                    "quiet_records": if quiet == true { "show" } else { "hide" },
                });
                let text = [
                    "text_size",
                    "text_scale",
                    "ui_font",
                    "mono_font",
                    "quiet_records",
                ]
                .iter()
                .map(|k| format!("{k}: {}\n", text_of(&json[*k])))
                .collect();
                Plan::Show { json, text }
            }
            Some(SettingsCommand::TextSize { size }) => match size.as_str() {
                "bigger" => action("make_text_bigger", json!({})),
                "smaller" => action("make_text_smaller", json!({})),
                "normal" => action("make_text_normal_size", json!({})),
                scale => {
                    let scale: u16 = scale.trim_end_matches('%').parse().map_err(|_| {
                        Failure::new(
                            USAGE,
                            format!(
                                "`{size}`: expected bigger, smaller, normal or a scale in percent"
                            ),
                        )
                    })?;
                    action("set_text_scale", json!({"scale": scale}))
                }
            },
            Some(SettingsCommand::Font { role, family }) => {
                let mut args = json!({"role": role});
                if let Some(family) = family {
                    args["family"] = family.into();
                }
                action("set_font", args)
            }
            Some(SettingsCommand::QuietRecords { choice }) => {
                action("show_quiet_records", json!({"shown": choice == "show"}))
            }
        },
        Shortcut::Notices { command } => match command {
            None => {
                let notices = state.at("$.deck.notices")?;
                let text = notices
                    .as_array()
                    .into_iter()
                    .flatten()
                    .map(|n| {
                        format!(
                            "{}  {}  {}\n",
                            text_of(&n["id"]),
                            text_of(&n["level"]),
                            one_line(n["text"].as_str().unwrap_or_default())
                        )
                    })
                    .collect();
                Plan::Show {
                    json: notices,
                    text,
                }
            }
            Some(NoticesCommand::Dismiss { id }) => action("dismiss_notice", json!({"id": id})),
        },
    })
}

/// A session as given.
#[derive(Debug, PartialEq)]
enum Given {
    /// HOST/ID, or an ID.
    Session { host: String, id: String },
    /// A `babysit://open` link's host and id, as it has them.
    Link { host: String, id: String },
}

/// Resolves a session given as HOST/ID, as a `babysit://` link, or as an
/// ID: the host of the sidebar's row with that id (`$.sessions`), else
/// `local`. An ID the sidebar lists on several hosts is a usage error.
fn resolve(state: &mut dyn State, given: &str) -> Result<Given, Failure> {
    let given = given.trim();
    if given.starts_with(&format!("{}:", link::SCHEME)) {
        return match link::parse(given) {
            Ok(Link::Open(s)) => Ok(Given::Link {
                host: s.host,
                id: s.id,
            }),
            Err(e) => Err(Failure::new(USAGE, format!("`{given}`: {e}"))),
        };
    }
    if let Some((host, id)) = split_host_id(given)? {
        return Ok(Given::Session { host, id });
    }
    let rows = state.at("$.sessions")?;
    let mut hosts: Vec<&str> = rows
        .as_array()
        .into_iter()
        .flatten()
        .filter(|r| r["kind"] == "session" && r["id"] == given)
        .filter_map(|r| r["host"].as_str())
        .collect();
    hosts.sort_unstable();
    hosts.dedup();
    let host = match hosts.as_slice() {
        [] => "local",
        [host] => host,
        several => {
            return Err(Failure::new(
                USAGE,
                format!(
                    "session `{given}` is listed on several hosts ({}): give HOST/ID",
                    several.join(", ")
                ),
            ));
        }
    };
    Ok(Given::Session {
        host: host.to_owned(),
        id: given.to_owned(),
    })
}

/// HOST/ID split at its last `/` (a host can be `ts://name`); `None` for
/// an ID alone.
fn split_host_id(given: &str) -> Result<Option<(String, String)>, Failure> {
    let bad = || {
        Failure::new(
            USAGE,
            format!("`{given}`: expected HOST/ID, ID or a babysit://open link"),
        )
    };
    let (scheme, rest) = match given.find("://") {
        Some(i) => given.split_at(i + 3),
        None => ("", given),
    };
    let Some((host, id)) = rest.rsplit_once('/') else {
        return if scheme.is_empty() {
            if given.is_empty() {
                Err(bad())
            } else {
                Ok(None)
            }
        } else {
            Err(bad())
        };
    };
    let host = format!("{scheme}{host}");
    if id.is_empty() || host.is_empty() || link::check_host(&host).is_err() {
        return Err(bad());
    }
    Ok(Some((host, id.to_owned())))
}

/// The session an action on a session is for: `--session`, else the open
/// one.
fn target(state: &mut dyn State, given: &SessionArg) -> Result<(String, String), Failure> {
    match &given.session {
        Some(s) => Ok(match resolve(state, s)? {
            Given::Session { host, id } | Given::Link { host, id } => (host, id),
        }),
        None => open_session(state, true),
    }
}

/// The open session's host and id; an error when none is open.
fn open_session(state: &mut dyn State, takes_session: bool) -> Result<(String, String), Failure> {
    let s = state.at("$.session")?;
    if s["open"] != true {
        let hint = if takes_session {
            "open one (`babysit-app open`), or pass --session HOST/ID"
        } else {
            "open one with `babysit-app open`"
        };
        return Err(Failure::new(REFUSED, format!("no session is open: {hint}")));
    }
    Ok((text_of(&s["host"]), text_of(&s["id"])))
}

/// `model` or `thinking`.
#[derive(Clone, Copy)]
enum Choice {
    Model,
    Thinking,
}

fn choice(state: &mut dyn State, a: ChoiceArgs, which: Choice) -> Result<Plan, Failure> {
    let (name, current, options, what) = match which {
        Choice::Model => ("set_model", "model", "models", "the models"),
        Choice::Thinking => (
            "set_thinking",
            "thinking",
            "thinking_levels",
            "the thinking levels",
        ),
    };
    let target = target(state, &a.session)?;
    if let Some(value) = a.value {
        return Ok(action(
            name,
            json!({"host": target.0, "id": target.1, "value": value}),
        ));
    }
    let settings = state.at_of("$.current.model_settings", &target)?;
    let json = json!({current: settings[current], options: settings[options]});
    let mut text = format!("{current}: {}\n", choice_text(&settings[current]));
    let list = settings[options].as_array().cloned().unwrap_or_default();
    if list.is_empty() {
        text.push_str(&format!("({what}: none offered now)\n"));
    }
    let width = list
        .iter()
        .filter_map(|o| o["value"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(0);
    for o in &list {
        let mark = if o["checked"] == true { '*' } else { ' ' };
        let value = o["value"].as_str().unwrap_or_default();
        text.push_str(&format!(
            "{mark} {value:width$}  {}\n",
            text_of(&o["label"])
        ));
    }
    Ok(Plan::Show { json, text })
}

/// `label (value)` of the current model or thinking level.
fn choice_text(c: &Value) -> String {
    match (c["label"].as_str(), c["value"].as_str()) {
        (Some(l), Some(v)) if l != v => format!("{l} ({v})"),
        (_, Some(v)) => v.to_owned(),
        _ => "unknown".to_owned(),
    }
}

fn dialog(state: &mut dyn State, a: DialogArgs) -> Result<Plan, Failure> {
    let target = target(state, &a.session)?;
    let answer = match (a.value, a.confirmed, a.cancelled) {
        (Some(v), _, _) => Some(json!({"value": v})),
        (_, Some(c), _) => Some(json!({"confirmed": c})),
        (_, _, true) => Some(json!("cancelled")),
        _ => None,
    };
    let pending = |state: &mut dyn State| -> Result<Vec<Value>, Failure> {
        let items = state.at_of("$.current.items", &target)?;
        Ok(items
            .as_array()
            .into_iter()
            .flatten()
            .filter(|i| i["kind"] == "request" && i["pending"] == true)
            .cloned()
            .collect())
    };
    let Some(answer) = answer else {
        let pending = pending(state)?;
        let text = pending.iter().map(record_text).collect();
        return Ok(Plan::Show {
            json: Value::Array(pending),
            text,
        });
    };
    let request_id = match a.request_id {
        Some(r) => r,
        None => {
            let pending = pending(state)?;
            match pending.as_slice() {
                [] => {
                    return Err(Failure::new(
                        REFUSED,
                        "no dialog is waiting for an answer".to_owned(),
                    ));
                }
                [one] => text_of(&one["request_id"]),
                several => {
                    let ids: Vec<String> =
                        several.iter().map(|d| text_of(&d["request_id"])).collect();
                    return Err(Failure::new(
                        USAGE,
                        format!(
                            "several dialogs wait ({}): pass --request-id",
                            ids.join(", ")
                        ),
                    ));
                }
            }
        }
    };
    Ok(action(
        "answer_dialog",
        json!({"host": target.0, "id": target.1, "request_id": request_id, "answer": answer}),
    ))
}

/// `group-by` and `sort-by`: the value at `path`, or set it.
fn setting(
    state: &mut dyn State,
    value: Option<String>,
    path: &str,
    name: &str,
) -> Result<Plan, Failure> {
    if let Some(value) = value {
        return Ok(action(name, json!({"value": value})));
    }
    let now = state.at(path)?;
    let text = text_of(&now);
    Ok(Plan::Show { json: now, text })
}

/// A value for people: a string as it is, null as `-`, anything else as
/// JSON.
fn text_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Null => "-".to_owned(),
        v => v.to_string(),
    }
}

/// `text` on one line.
fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The id of the user section named `given` (its id, else its name) in
/// `$.sessions`, if there is one; an error when several have that name.
fn find_user_section(state: &mut dyn State, given: &str) -> Result<Option<String>, Failure> {
    let rows = state.at("$.sessions")?;
    let sections: Vec<&Value> = rows
        .as_array()
        .map_or(&[][..], Vec::as_slice)
        .iter()
        .filter(|r| r["kind"] == "section")
        .collect();
    let id = |r: &&Value| r["section"].as_str().map(str::to_owned);
    if let Some(r) = sections.iter().find(|r| r["section"] == given) {
        return Ok(id(r));
    }
    let named: Vec<_> = sections.iter().filter(|r| r["label"] == given).collect();
    match named.as_slice() {
        [] => Ok(None),
        [r] => Ok(id(r)),
        _ => Err(Failure::new(
            USAGE,
            format!("several sections are named `{given}`: give its id (see `sections`)"),
        )),
    }
}

/// The id of the user section `given` (its id or name).
fn user_section(state: &mut dyn State, given: &str) -> Result<String, Failure> {
    find_user_section(state, given)?
        .ok_or_else(|| Failure::new(USAGE, format!("no section `{given}` (see `sections`)")))
}

/// The sidebar's rows for people: a line a section and a session,
/// sessions indented under their section and parent; `*` marks the open
/// session.
fn sessions_text(rows: &[Value]) -> String {
    let sessions = || rows.iter().filter(|r| r["kind"] == "session");
    let name = |r: &Value| format!("{}/{}", text_of(&r["host"]), text_of(&r["id"]));
    let name_width = sessions()
        .map(|r| name(r).len() + 2 * depth(r))
        .max()
        .unwrap_or(0);
    let kind_width = sessions()
        .map(|r| text_of(&r["session_kind"]).len())
        .max()
        .unwrap_or(0);
    let state_width = sessions()
        .map(|r| text_of(&r["state"]).len())
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for r in rows {
        let closed = if r["collapsed"] == true {
            " (closed)"
        } else {
            ""
        };
        match r["kind"].as_str() {
            Some("host") => {
                let label = text_of(&r["label"]);
                let host = text_of(&r["host"]);
                let mut line = if label == host {
                    host
                } else {
                    format!("{label} ({host})")
                };
                if r["offline"] == true {
                    line.push_str(" (offline)");
                }
                if let Some(e) = r["error"].as_str() {
                    line.push_str(&format!(" (error: {})", one_line(e)));
                }
                out.push_str(&format!("{line}{closed}\n"));
            }
            Some("group") => out.push_str(&format!("{}{closed}\n", text_of(&r["label"]))),
            Some("section") => out.push_str(&format!(
                "{} [{}]{closed}\n",
                text_of(&r["label"]),
                text_of(&r["section"])
            )),
            Some("section_parent") => out.push_str(&format!(
                "  {}{}  (in {})\n",
                "  ".repeat(depth(r)),
                name(r),
                text_of(&r["section_label"])
            )),
            Some("session") => {
                let mark = if r["selected"] == true { '*' } else { ' ' };
                let indent = "  ".repeat(depth(r));
                let title = r["title"].as_str().map(one_line).unwrap_or_default();
                let line = format!(
                    "{mark} {:name_width$}  {:kind_width$}  {:state_width$}  {title}",
                    format!("{indent}{}", name(r)),
                    text_of(&r["session_kind"]),
                    text_of(&r["state"]),
                );
                out.push_str(line.trim_end());
                out.push('\n');
            }
            _ => out.push_str(&format!("{r}\n")),
        }
    }
    out
}

fn depth(row: &Value) -> usize {
    row["depth"]
        .as_u64()
        .map_or(0, |d| usize::try_from(d).unwrap_or(0))
}

/// A transcript record for people: `role: text`, the text's other lines
/// indented.
fn record_text(item: &Value) -> String {
    let s = |k: &str| item[k].as_str().unwrap_or_default().to_owned();
    let kind = s("kind");
    let mut lines: Vec<(String, String)> = Vec::new();
    match kind.as_str() {
        "user" | "text" => lines.push((kind.clone(), s("text"))),
        "assistant" => {
            if !s("thinking").is_empty() {
                lines.push(("thinking".into(), s("thinking")));
            }
            if !s("text").is_empty() || s("thinking").is_empty() {
                lines.push(("assistant".into(), s("text")));
            }
            if let Some(e) = item["error"].as_str() {
                lines.push(("error".into(), e.to_owned()));
            }
        }
        "message" => {
            let role = Some(s("role")).filter(|r| !r.is_empty());
            lines.push((role.unwrap_or(kind.clone()), s("text")));
        }
        "tool" => {
            let mut body = Some(s("summary"))
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| one_line(&s("args_text")));
            let status = match (s("status"), s("duration")) {
                (status, took) if took.is_empty() => status,
                (status, took) if status == "done" => took,
                (status, took) => format!("{status}, {took}"),
            };
            if !status.is_empty() {
                body.push_str(&format!(" ({status})"));
            }
            lines.push((format!("tool {}", s("tool_name")), body));
        }
        "request" => {
            let mut body = format!("{} {}", s("request_id"), s("title"));
            if !s("message").is_empty() {
                body.push_str(&format!(": {}", s("message")));
            }
            if !s("options_text").is_empty() {
                body.push_str(&format!(" [{}]", s("options_text")));
            }
            if item["pending"] == true {
                body.push_str(" (waiting for an answer)");
            } else if let Some(r) = item["response"].as_str() {
                body.push_str(&format!(" -> {r}"));
            }
            lines.push((format!("dialog {}", s("method")), body));
        }
        "notice" => lines.push((format!("notice {}", s("level")), s("text"))),
        "raw" => lines.push(("raw".into(), item["record"].to_string())),
        "earlier" => lines.push(("earlier".into(), "(earlier output, not loaded)".into())),
        _ => lines.push((kind.clone(), item.to_string())),
    }
    let mut out = String::new();
    for (role, text) in lines {
        let mut text_lines = text.trim_end().lines();
        out.push_str(&format!(
            "{role}: {}",
            text_lines.next().unwrap_or_default()
        ));
        out = out.trim_end().to_owned();
        out.push('\n');
        for l in text_lines {
            out.push_str(format!("  {l}").trim_end());
            out.push('\n');
        }
    }
    out
}

/// Whether a transcript record is complete: not streaming or running.
fn settled(item: &Value) -> bool {
    item["streaming"] != true && item["running"] != true
}

/// `transcript --follow`: a session's records (the open session's, or
/// `session`'s) from the last `last` ones, then each one that is new or
/// changed once it settled, as JSON Lines; the open session's until
/// another session is opened.
fn follow_transcript(
    mut client: Client,
    last: Option<usize>,
    session: Option<(String, String)>,
) -> Result<(), Failure> {
    let session = session.map(|(host, id)| SessionRef::new(host, id));
    request(
        &mut client,
        Call::Subscribe {
            uses: None,
            session,
        },
    )?;
    let mut follower = Follower::default();
    let mut open: Option<Value> = None;
    // What was printed (or skipped) of each record, by key.
    let mut printed: HashMap<String, Value> = HashMap::new();
    loop {
        let Some(event) = next_event(&mut client)? else {
            continue;
        };
        follower.take(event)?;
        let session = follower.at("$.session")?;
        let now = json!([session["host"], session["id"]]);
        let items = follower.at("$.current.items")?;
        let items = items.as_array().map_or(&[][..], Vec::as_slice);
        match &open {
            None => {
                if session["open"] != true {
                    return Err(Failure::new(
                        REFUSED,
                        "no session is open: open one with `babysit-app open`".to_owned(),
                    ));
                }
                open = Some(now);
                let skip = items.len().saturating_sub(last.unwrap_or(usize::MAX));
                for item in &items[..skip] {
                    printed.insert(item["key"].to_string(), item.clone());
                }
            }
            Some(open) if *open != now || session["open"] != true => {
                return Err(Failure::new(
                    0,
                    format!("another session is open now ({}): the transcript ends", now),
                ));
            }
            Some(_) => {}
        }
        for item in items {
            let key = item["key"].to_string();
            if settled(item) && printed.get(&key) != Some(item) {
                emit(&item.to_string())?;
                printed.insert(key, item.clone());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use babysit_app_core::control;
    use babysit_app_core::engine::Action;
    use clap::Parser;

    #[derive(Parser)]
    struct Cli {
        #[command(subcommand)]
        s: Shortcut,
    }

    /// A `$` for the tests.
    struct Fake(Value);

    impl State for Fake {
        fn at(&mut self, path: &str) -> Result<Value, Failure> {
            control::select(&self.0, path).map_err(|e| Failure::new(REFUSED, e))
        }
        // One `$` for every session: it is that session's.
        fn at_of(&mut self, path: &str, _: &(String, String)) -> Result<Value, Failure> {
            self.at(path)
        }
    }

    fn data(open: bool) -> Value {
        json!({
            "session": {"open": open, "host": if open { "local" } else { "" },
                "id": if open { "s1" } else { "" }, "title": "First",
                "status": "live", "kind": "agent", "outbox": []},
            "outbox": [
                {"host": "ts://box", "id": "only", "key": "k1", "kind": "prompt",
                 "state_text": "waiting to send", "text": "to only"},
                {"host": "local", "id": "dup", "key": "k2", "kind": "prompt",
                 "state_text": "sent", "text": "to dup"},
            ],
            "sessions": [
                {"kind": "host", "host": "local", "label": "This Mac", "collapsed": false},
                {"kind": "session", "host": "local", "id": "s1", "depth": 0,
                 "session_kind": "agent", "state": "running", "title": "First",
                 "selected": open},
                {"kind": "session", "host": "local", "id": "dup", "depth": 1,
                 "session_kind": "subagent", "state": "running", "title": null},
                {"kind": "host", "host": "ts://box", "label": "box", "collapsed": true},
                {"kind": "session", "host": "ts://box", "id": "dup", "depth": 0,
                 "session_kind": "process", "state": "exited", "title": null},
                {"kind": "session", "host": "ts://box", "id": "only", "depth": 0,
                 "session_kind": "agent", "state": "running", "title": null},
            ],
            "current": {
                "quiet_shown": false,
                "items": [
                    {"key": 1, "kind": "user", "text": "hi"},
                    {"key": 2, "kind": "assistant", "text": "Hello\nthere", "thinking": ""},
                    {"key": 3, "kind": "request", "request_id": "d1", "method": "select",
                     "title": "Pick", "options_text": "a · b", "pending": true},
                ],
                "model_settings": {
                    "model": {"value": "anthropic/m1", "label": "M1"},
                    "thinking": {"value": "low", "label": "low"},
                    "models": [{"value": "anthropic/m1", "label": "M1", "checked": true},
                               {"value": "anthropic/m2", "label": "M2", "checked": false}],
                    "thinking_levels": [{"value": "low", "label": "low", "checked": true}],
                },
            },
            "filter": {"query": "", "hosts": [], "kinds": ["agent"], "running_only": true,
                "online_only": false, "active_only": false, "shown": 3, "total": 9},
            "group_by": "host",
            "sort_by": "recent",
            "app": {"settings": {"text_size": 13, "text_scale": 100, "ui_font": null,
                "mono_font": null}},
            "deck": {"notices": [{"id": 4, "level": "info", "text": "cli: opened s1"}]},
        })
    }

    fn plan_of(args: &[&str], open: bool) -> Result<Plan, Failure> {
        let cli = Cli::try_parse_from(std::iter::once("babysit-app").chain(args.iter().copied()))
            .unwrap_or_else(|e| panic!("{args:?}: {e}"));
        plan(cli.s, &mut Fake(data(open)), &mut || {
            Ok("from stdin\n".to_owned())
        })
    }

    /// The action `args` runs (the open session is local/s1), which the
    /// engine takes.
    fn action_of(args: &[&str]) -> Value {
        match plan_of(args, true) {
            Ok(Plan::Act { action, .. }) => {
                if let Err(e) = serde_json::from_value::<Action>(action.clone()) {
                    panic!("{args:?}: {action} is no engine action: {e}");
                }
                action
            }
            other => panic!("{args:?}: {other:?}"),
        }
    }

    fn shown_of(args: &[&str]) -> (Value, String) {
        match plan_of(args, true) {
            Ok(Plan::Show { json, text }) => (json, text),
            other => panic!("{args:?}: {other:?}"),
        }
    }

    fn code_of(args: &[&str], open: bool) -> u8 {
        match plan_of(args, open) {
            Err(f) => f.code,
            Ok(p) => panic!("{args:?}: {p:?}"),
        }
    }

    #[test]
    fn shortcuts_build_engine_actions() {
        let cases: Vec<(&[&str], Value)> = vec![
            (
                &["open", "ts://box/4f39"],
                json!({"name": "open_session", "host": "ts://box", "id": "4f39"}),
            ),
            (
                &["next"],
                json!({"name": "open_adjacent_session", "direction": "next"}),
            ),
            (
                &["prev"],
                json!({"name": "open_adjacent_session", "direction": "previous"}),
            ),
            (
                &["back"],
                json!({"name": "go_back", "host": "local", "id": "s1"}),
            ),
            (
                &["forward"],
                json!({"name": "go_forward", "host": "local", "id": "s1"}),
            ),
            (
                &["new", "local"],
                json!({"name": "new_session", "host": "local"}),
            ),
            (
                &["rename", "New title"],
                json!({"name": "rename_session", "host": "local", "id": "s1", "title": "New title"}),
            ),
            (
                &["rename", "--clear", "--session", "only"],
                json!({"name": "rename_session", "host": "ts://box", "id": "only"}),
            ),
            (
                &["sections", "new", "Work"],
                json!({"name": "create_section", "label": "Work"}),
            ),
            (
                &["sections", "new", "Work", "--session", "local/s2"],
                json!({"name": "create_section", "label": "Work", "host": "local", "id": "s2"}),
            ),
            (
                &["sections", "remove", "--session", "local/s2"],
                json!({"name": "move_to_section", "host": "local", "id": "s2"}),
            ),
            (
                &["stop"],
                json!({"name": "stop_session", "host": "local", "id": "s1"}),
            ),
            (
                &["stop", "--yes", "--session", "local/s2"],
                json!({"name": "stop_session", "host": "local", "id": "s2", "confirmed": true}),
            ),
            (
                &["prompt", "do it"],
                json!({"name": "send_prompt", "host": "local", "id": "s1", "text": "do it"}),
            ),
            (
                &["prompt", "-"],
                json!({"name": "send_prompt", "host": "local", "id": "s1", "text": "from stdin"}),
            ),
            (
                &["abort"],
                json!({"name": "abort", "host": "local", "id": "s1"}),
            ),
            (
                &["dequeue", "--session", "local/s2"],
                json!({"name": "dequeue", "host": "local", "id": "s2"}),
            ),
            (
                &["model", "anthropic/m2"],
                json!({"name": "set_model", "host": "local", "id": "s1", "value": "anthropic/m2"}),
            ),
            (
                &["thinking", "high"],
                json!({"name": "set_thinking", "host": "local", "id": "s1", "value": "high"}),
            ),
            (
                &["dialog", "--value", "a"],
                json!({"name": "answer_dialog", "host": "local", "id": "s1",
                       "request_id": "d1", "answer": {"value": "a"}}),
            ),
            (
                &["dialog", "--confirmed", "false", "--request-id", "d9"],
                json!({"name": "answer_dialog", "host": "local", "id": "s1",
                       "request_id": "d9", "answer": {"confirmed": false}}),
            ),
            (
                &["dialog", "--cancelled"],
                json!({"name": "answer_dialog", "host": "local", "id": "s1",
                       "request_id": "d1", "answer": "cancelled"}),
            ),
            (
                &["outbox", "cancel", "k1"],
                json!({"name": "cancel_outbox", "host": "local", "id": "s1", "key": "k1"}),
            ),
            (
                &["outbox", "cancel", "k1", "--session", "local/s2"],
                json!({"name": "cancel_outbox", "host": "local", "id": "s2", "key": "k1"}),
            ),
            (
                &["filter", "set", "kinds", "agent,process"],
                json!({"name": "set_filter", "field": "kinds", "value": "agent,process"}),
            ),
            (
                &["filter", "toggle", "running_only"],
                json!({"name": "toggle_filter", "field": "running_only"}),
            ),
            (
                &["filter", "toggle", "hosts", "local"],
                json!({"name": "toggle_filter", "field": "hosts", "value": "local"}),
            ),
            (&["filter", "reset"], json!({"name": "reset_filter"})),
            (
                &["group-by", "kind"],
                json!({"name": "set_group_by", "value": "kind"}),
            ),
            (
                &["sort-by", "label"],
                json!({"name": "set_sort_by", "value": "label"}),
            ),
            (
                &["section", "local"],
                json!({"name": "toggle_host", "host": "local"}),
            ),
            (
                &["section", "subagents"],
                json!({"name": "toggle_group", "group": "subagents"}),
            ),
            (
                &["host", "add", "ts://box"],
                json!({"name": "add_host", "host": "ts://box"}),
            ),
            (
                &["host", "rename", "ts://box", "Box"],
                json!({"name": "rename_host", "host": "ts://box", "label": "Box"}),
            ),
            (
                &["host", "rename", "ts://box", "--clear"],
                json!({"name": "rename_host", "host": "ts://box"}),
            ),
            (
                &["host", "hide", "ts://box"],
                json!({"name": "hide_host", "host": "ts://box"}),
            ),
            (
                &["host", "show", "ts://box"],
                json!({"name": "show_host", "host": "ts://box"}),
            ),
            (
                &["settings", "text-size", "bigger"],
                json!({"name": "make_text_bigger"}),
            ),
            (
                &["settings", "text-size", "smaller"],
                json!({"name": "make_text_smaller"}),
            ),
            (
                &["settings", "text-size", "normal"],
                json!({"name": "make_text_normal_size"}),
            ),
            (
                &["settings", "text-size", "125"],
                json!({"name": "set_text_scale", "scale": 125}),
            ),
            (
                &["settings", "font", "mono", "Menlo"],
                json!({"name": "set_font", "role": "mono", "family": "Menlo"}),
            ),
            (
                &["settings", "font", "ui"],
                json!({"name": "set_font", "role": "ui"}),
            ),
            (
                &["settings", "quiet-records", "show"],
                json!({"name": "show_quiet_records", "shown": true}),
            ),
            (
                &["notices", "dismiss", "4"],
                json!({"name": "dismiss_notice", "id": 4}),
            ),
        ];
        for (args, expected) in cases {
            assert_eq!(action_of(args), expected, "{args:?}");
        }
        // Each value a choice offers is the engine's.
        for field in FILTER_FIELDS {
            let a = action_of(&["filter", "set", field, "x"]);
            assert_eq!(a["field"], field);
        }
        for value in GROUP_BY {
            action_of(&["group-by", value]);
        }
        for value in SORT_BY {
            action_of(&["sort-by", value]);
        }
        for group in SESSION_GROUPS {
            assert_eq!(action_of(&["section", group])["name"], "toggle_group");
        }
        for role in FONT_ROLES {
            action_of(&["settings", "font", role]);
        }
    }

    /// The lists of the engine's choices are complete: a new variant fails
    /// to compile here until it is listed.
    #[test]
    fn the_choices_are_the_engines() {
        use babysit_app_core::filter::FilterField as F;
        use babysit_app_core::sessions::{GroupBy as G, SessionGroup as S, SortBy as O};
        use babysit_app_core::ui::action::FontRole as R;
        let count_f = |f: F| match f {
            F::Query | F::Hosts | F::Kinds | F::RunningOnly | F::OnlineOnly | F::ActiveOnly => 6,
        };
        let count_g = |g: G| match g {
            G::Host | G::Kind | G::Parent => 3,
        };
        let count_o = |o: O| match o {
            O::Recent | O::Label => 2,
        };
        let count_r = |r: R| match r {
            R::Ui | R::Mono => 2,
        };
        assert_eq!(FILTER_FIELDS.len(), count_f(F::Query));
        assert_eq!(GROUP_BY.len(), count_g(G::Host));
        assert_eq!(SORT_BY.len(), count_o(O::Recent));
        assert_eq!(FONT_ROLES.len(), count_r(R::Ui));
        let all: Vec<&str> = S::KINDS.into_iter().map(S::as_str).collect();
        assert_eq!(SESSION_GROUPS[..], all[..]);
        for (name, values) in [
            ("filter field", &FILTER_FIELDS[..]),
            ("group_by", &GROUP_BY[..]),
            ("sort_by", &SORT_BY[..]),
            ("font role", &FONT_ROLES[..]),
        ] {
            for v in values {
                let ok = match name {
                    "filter field" => serde_json::from_value::<F>(json!(v)).is_ok(),
                    "group_by" => serde_json::from_value::<G>(json!(v)).is_ok(),
                    "sort_by" => serde_json::from_value::<O>(json!(v)).is_ok(),
                    _ => serde_json::from_value::<R>(json!(v)).is_ok(),
                };
                assert!(ok, "{name} {v}");
            }
        }
    }

    #[test]
    fn sessions_are_given_as_host_and_id_an_id_or_a_link() {
        let mut fake = Fake(data(true));
        let session = |host: &str, id: &str| Given::Session {
            host: host.into(),
            id: id.into(),
        };
        let ok = |fake: &mut Fake, s: &str| {
            resolve(fake, s).unwrap_or_else(|f| panic!("{s}: {}", f.message))
        };
        assert_eq!(ok(&mut fake, "local/4f39"), session("local", "4f39"));
        assert_eq!(ok(&mut fake, "ts://box/4f39"), session("ts://box", "4f39"));
        assert_eq!(ok(&mut fake, "me@dev/4f39"), session("me@dev", "4f39"));
        // An id the sidebar lists once: its host.
        assert_eq!(ok(&mut fake, "only"), session("ts://box", "only"));
        // Not listed: local.
        assert_eq!(ok(&mut fake, "nowhere"), session("local", "nowhere"));
        // A link.
        assert_eq!(
            ok(&mut fake, "babysit://open?host=ts://box&session=4f39"),
            Given::Link {
                host: "ts://box".into(),
                id: "4f39".into()
            }
        );
        // Listed on two hosts, or not a session: usage errors.
        for bad in [
            "dup",
            "ts://box",
            "local/",
            "/4f39",
            "ts:///4f39",
            "",
            "babysit://open",
            "babysit://nope?session=x",
        ] {
            match resolve(&mut fake, bad) {
                Err(f) => assert_eq!(f.code, USAGE, "{bad}: {}", f.message),
                Ok(g) => panic!("{bad}: {g:?}"),
            }
        }
        // `open` of a link opens it as a link.
        assert_eq!(
            action_of(&["open", "babysit://open?session=4f39"]),
            json!({"name": "open_link", "host": "local", "id": "4f39"})
        );
        assert_eq!(
            action_of(&["open", "only"]),
            json!({"name": "open_session", "host": "ts://box", "id": "only"})
        );
    }

    #[test]
    fn actions_on_a_session_need_an_open_one_or_session() {
        for args in [
            &["prompt", "hi"][..],
            &["abort"],
            &["dequeue"],
            &["stop"],
            &["rename", "x"],
            &["model", "m"],
            &["thinking", "low"],
            &["dialog", "--cancelled"],
            &["outbox", "cancel", "k"],
            &["back"],
            &["forward"],
            &["current"],
            &["transcript"],
            &["outbox"],
            &["model"],
        ] {
            assert_eq!(code_of(args, false), REFUSED, "{args:?}");
        }
        // With --session the engine decides.
        assert!(matches!(
            plan_of(&["prompt", "--session", "local/s2", "hi"], false),
            Ok(Plan::Act { .. })
        ));
        // Reads of a session that is not open read that session's (the
        // app connects to it), not the open one's.
        assert!(matches!(
            plan_of(&["model", "--session", "local/s2"], false),
            Ok(Plan::Show { .. })
        ));
        assert!(matches!(
            plan_of(&["transcript", "--session", "local/s2"], false),
            Ok(Plan::Show { .. })
        ));
        // An empty prompt.
        assert_eq!(code_of(&["prompt", " "], true), USAGE);
        // A text size that is none.
        assert_eq!(code_of(&["settings", "text-size", "huge"], true), USAGE);
    }

    #[test]
    fn stop_without_yes_waits_for_the_window() {
        let Ok(Plan::Act { note, .. }) = plan_of(&["stop"], true) else {
            panic!()
        };
        assert!(note.unwrap().contains("confirm"));
        let Ok(Plan::Act { note, .. }) = plan_of(&["stop", "--yes"], true) else {
            panic!()
        };
        assert_eq!(note, None);
    }

    #[test]
    fn reads_show_the_state() {
        let (json, text) = shown_of(&["current"]);
        assert_eq!(
            json,
            json!({"host": "local", "id": "s1", "title": "First", "status": "live", "kind": "agent"})
        );
        assert_eq!(
            text,
            "host: local\nid: s1\ntitle: First\nstatus: live\nkind: agent"
        );
        let (json, text) = shown_of(&["sessions"]);
        assert_eq!(json, data(true)["sessions"]);
        assert_eq!(
            text,
            "This Mac (local)\n\
             * local/s1       agent     running  First\n\
             \x20   local/dup    subagent  running\n\
             box (ts://box) (closed)\n\
             \x20 ts://box/dup   process   exited\n\
             \x20 ts://box/only  agent     running\n"
        );
        let (json, text) = shown_of(&["transcript", "--last", "2"]);
        assert_eq!(json.as_array().unwrap().len(), 2);
        assert_eq!(
            text,
            "assistant: Hello\n  there\ndialog select: d1 Pick [a · b] (waiting for an answer)\n"
        );
        let (_, text) = shown_of(&["transcript"]);
        assert!(text.starts_with("user: hi\n"), "{text}");
        let (json, text) = shown_of(&["model"]);
        assert_eq!(json["model"]["value"], "anthropic/m1");
        assert_eq!(
            text,
            "model: M1 (anthropic/m1)\n* anthropic/m1  M1\n  anthropic/m2  M2\n"
        );
        let (json, _) = shown_of(&["thinking"]);
        assert_eq!(json["thinking_levels"][0]["value"], "low");
        let (json, _) = shown_of(&["dialog"]);
        assert_eq!(json[0]["request_id"], "d1");
        let (json, text) = shown_of(&["group-by"]);
        assert_eq!((json, text.as_str()), (json!("host"), "host"));
        let (_, text) = shown_of(&["filter"]);
        assert!(text.contains("kinds: [\"agent\"]\n"), "{text}");
        assert!(text.ends_with("shown: 3 of 9\n"), "{text}");
        let (json, _) = shown_of(&["settings"]);
        assert_eq!(json["quiet_records"], "hide");
        assert_eq!(json["text_scale"], 100);
        let (_, text) = shown_of(&["notices"]);
        assert_eq!(text, "4  info  cli: opened s1\n");
        let (json, text) = shown_of(&["outbox"]);
        assert_eq!((json, text.as_str()), (json!([]), ""));
        // Another session's (open or not), or every session's.
        let (json, text) = shown_of(&["outbox", "ls", "--session", "ts://box/only"]);
        assert_eq!(json.as_array().unwrap().len(), 1);
        assert_eq!(text, "k1  prompt  waiting to send  to only\n");
        let (_, text) = shown_of(&["outbox", "ls", "--all"]);
        assert_eq!(
            text,
            "ts://box/only  k1  prompt  waiting to send  to only\n\
             local/dup  k2  prompt  sent  to dup\n"
        );
        assert!(matches!(
            plan_of(&["transcript", "--follow", "--last", "0"], false),
            Ok(Plan::Follow {
                last: Some(0),
                session: None
            })
        ));
    }

    #[test]
    fn records_read_as_role_and_text() {
        let line = |v: Value| record_text(&v);
        assert_eq!(
            line(
                json!({"kind": "tool", "tool_name": "read", "summary": "a.rs", "status": "done", "duration": "1 s"})
            ),
            "tool read: a.rs (1 s)\n"
        );
        assert_eq!(
            line(json!({"kind": "assistant", "text": "", "thinking": "hmm"})),
            "thinking: hmm\n"
        );
        assert_eq!(
            line(json!({"kind": "message", "role": "system", "text": ""})),
            "system:\n"
        );
        assert_eq!(
            line(json!({"kind": "notice", "level": "info", "text": "aborted"})),
            "notice info: aborted\n"
        );
        assert_eq!(
            line(json!({"kind": "raw", "label": "x", "record": {"type": "x"}})),
            "raw: {\"type\":\"x\"}\n"
        );
        assert_eq!(
            line(json!({"kind": "new_kind", "key": 1})),
            "new_kind: {\"kind\":\"new_kind\",\"key\":1}\n"
        );
    }
}
