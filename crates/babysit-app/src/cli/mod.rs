//! The command line's control of the running app: `action`, `actions`,
//! `schema`, `state`, `watch`, `wait`, `view` and `screenshot`, thin
//! clients of its control socket (`docs/control.md`,
//! [`babysit_app_core::control`]), and the shortcuts for what people do
//! most (`open`, `prompt`, `stop`, ..., see [`shortcuts`]). Every action
//! goes through the socket's `action`, as the window's do; nothing here
//! acts on its own. GPUI is not started.

mod args;
mod connect;
mod doc;
mod follow;
mod help;
mod shortcuts;

pub use help::with_grouped_help;

use std::io::{IsTerminal as _, Write as _};
use std::path::PathBuf;
use std::process::ExitCode;

use babysit_app_core::control::protocol::{Call, SchemaKind};
use babysit_app_core::control::{self, Client};
use babysit_app_core::transport::SessionRef;
use babysit_app_core::ui;
use clap::{Args, Subcommand};
use serde_json::{Map, Value, json};

use connect::{connect, request, request_json};

/// Exit status: the app refused the request (a guard, a bad argument).
pub const REFUSED: u8 = 1;
/// Exit status: a usage error (as clap's).
pub const USAGE: u8 = 2;
/// Exit status: the app is not running, or the connection broke.
pub const NO_APP: u8 = 3;
/// Exit status: `wait` timed out.
pub const TIMEOUT: u8 = 4;

/// The top-level help's examples.
pub const HELP: &str = "\
Controlling the running app (each command is a client of its control socket):
  # Act, then read the state that shows the action (no race: --min-rev
  # waits for the action's revision):
  rev=$(babysit-app action open_session host=local id=4f39 | jq .rev)
  babysit-app state --path '$.session.status' --min-rev \"$rev\"

  # Wait until a value holds (exit status 4 on timeout):
  babysit-app wait --path '$.session.status' --equals '\"live\"' --timeout 1m

  babysit-app actions --available        # what can run now, and why not
  babysit-app watch --path '$.session.id'  # one JSON line per change

  # An agent opens a session, prompts it and waits for its run to end
  # (the shortcuts print the action's result too):
  babysit-app open local/4f39
  babysit-app prompt 'Summarize the diff'
  babysit-app wait --path '$.current.streaming' --equals true --timeout 1m
  babysit-app wait --path '$.current.streaming' --equals false --timeout 10m
  babysit-app transcript --last 1

  Arguments: key=value (a string) or key:=json (any JSON value).
  Exit status: 0 done, 1 refused by the app, 2 usage error, 3 the app is
  not running (pass --launch to start it), 4 timed out.";

/// The options of every command, before or after its name: who acts,
/// how to reach the app, and the output.
#[derive(Args, Debug, Clone, Default)]
pub struct Global {
    /// Who the actions are, as the app shows them (default: `babysit <id>`
    /// in a babysit session, from $BABYSIT_SESSION_ID, else `cli`).
    #[arg(long = "as", value_name = "NAME", global = true)]
    pub actor: Option<String>,
    /// Start the app when it is not running, and wait until it answers
    /// (up to 15 s).
    #[arg(long, global = true)]
    pub launch: bool,
    /// The control socket (default: ~/.config/babysit-app/control.sock).
    #[arg(long, hide = true, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Print JSON (with `state` and `wait`: on one line, also on a
    /// terminal).
    #[arg(long, global = true)]
    pub json: bool,
}

/// The commands of this module.
#[derive(Subcommand, Debug)]
pub enum Control {
    /// Run an action in the running app, as the window does (the same
    /// guards). Prints the app's result, `{"rev": n, ...}`: revision n
    /// shows the action's effect.
    Action(ActionArgs),
    /// List the app's actions, or show one with its arguments.
    Actions(ActionsArgs),
    /// Print a JSON Schema: of UI definition files (the default), of the
    /// data model `$` (--data) or of the actions (--actions).
    Schema(SchemaArgs),
    /// Print the running app's state `$`, or the value at --path, as JSON.
    State(StateArgs),
    /// Follow the running app's state: its events as JSON Lines, or with
    /// --path `{rev, actors, value}` each time the value there changes.
    Watch(WatchArgs),
    /// Wait until the value at --path holds; print `{rev, value}`. Exit
    /// status 4 on timeout.
    Wait(WaitArgs),
    /// Print what the window shows now: the UI definition as drawn, one
    /// node a line (`type#id "text" [disabled] -> action(args)`).
    View(ViewArgs),
    /// Save what the window shows now as a PNG, drawn offscreen (not a
    /// capture of the screen), and print its path (with --json: `{path,
    /// rev, width, height, scale, screen_hash}`).
    Screenshot(ScreenshotArgs),
    #[command(flatten)]
    Shortcut(shortcuts::Shortcut),
}

#[derive(Args, Debug)]
pub struct ViewArgs {
    /// Only the subtree of this node (an id, or an element id).
    #[arg(long, value_name = "ID")]
    node: Option<String>,
    /// Nodes whose `visible` is false too.
    #[arg(long)]
    all: bool,
}

#[derive(Args, Debug)]
pub struct ScreenshotArgs {
    /// The PNG to write (default: a new file in the temporary folder).
    #[arg(short, long, value_name = "PNG")]
    out: Option<PathBuf>,
    /// Only this node's part of the window (an id, or an element id).
    #[arg(long, value_name = "ID")]
    node: Option<String>,
    /// Pixels per point (default: the window's, 2 on a Retina display).
    #[arg(long, value_name = "N")]
    scale: Option<f32>,
}

#[derive(Args, Debug)]
pub struct ActionArgs {
    /// The action's name (see `babysit-app actions`), or the whole action
    /// as a JSON object, `{"name": ..., ...}`.
    #[arg(value_name = "NAME|ACTION")]
    name: String,
    /// Its arguments: `key=value` (a string) or `key:=json` (any JSON
    /// value).
    #[arg(value_parser = args::parse_pair, value_name = "ARG")]
    args: Vec<(String, Value)>,
}

#[derive(Args, Debug)]
pub struct ActionsArgs {
    /// Show this action: its description, arguments and their JSON Schema.
    name: Option<String>,
    /// Say whether each action can run now, and why not (`$.actions`).
    #[arg(long, conflicts_with = "offline")]
    available: bool,
    /// Do not ask the app: the actions of this executable. (With --json,
    /// the list is the control socket's `schema actions`.)
    #[arg(long)]
    offline: bool,
    /// With --available: speak of this session, shown or not (HOST/ID, ID or a `babysit://`
    /// link): `$.session`, `$.current`, `$.actions`, `$.log` and
    /// `$.screen` are its; the app connects to it in the background if
    /// need be, and nothing the human sees changes. Agents: always pass it.
    #[arg(long, value_name = "SESSION")]
    session: Option<String>,
}

#[derive(Args, Debug)]
pub struct SchemaArgs {
    /// The UI definition files' schema (the default).
    #[arg(long, conflicts_with_all = ["data", "actions"])]
    ui: bool,
    /// The data model `$`, from the running app.
    #[arg(long, conflicts_with = "actions")]
    data: bool,
    /// The actions, from the running app.
    #[arg(long)]
    actions: bool,
    /// With --data or --actions: those of this executable, without asking
    /// the app.
    #[arg(long)]
    offline: bool,
}

#[derive(Args, Debug)]
pub struct StateArgs {
    /// The value at this path (`$`, then `.key` and `[index]`), not all
    /// of `$`.
    #[arg(long)]
    path: Option<String>,
    /// Wait until the app has published this revision (an action's
    /// `rev`).
    #[arg(long, value_name = "N")]
    min_rev: Option<u64>,
    /// Print `{rev, value}`: the value and the revision it shows.
    #[arg(long)]
    rev: bool,
    /// Speak of this session, shown or not (HOST/ID, ID or a `babysit://`
    /// link): `$.session`, `$.current`, `$.actions`, `$.log` and
    /// `$.screen` are its; the app connects to it in the background if
    /// need be, and nothing the human sees changes. Agents: always pass it.
    #[arg(long, value_name = "SESSION")]
    session: Option<String>,
}

/// JSON Lines is `watch`'s only output (`--json` is accepted).
#[derive(Args, Debug)]
pub struct WatchArgs {
    /// Print `{rev, actors, value}` when the value at this path changes
    /// (and its first value), instead of every event.
    #[arg(long)]
    path: Option<String>,
    /// Speak of this session, shown or not (HOST/ID, ID or a `babysit://`
    /// link): `$.session`, `$.current`, `$.actions`, `$.log` and
    /// `$.screen` are its; the app connects to it in the background if
    /// need be, and nothing the human sees changes. Agents: always pass it.
    #[arg(long, value_name = "SESSION")]
    session: Option<String>,
}

#[derive(Args, Debug)]
#[command(group(
    clap::ArgGroup::new("condition")
        .required(true)
        .args(["equals", "changed", "truthy"])
))]
pub struct WaitArgs {
    /// The value to wait on.
    #[arg(long)]
    path: String,
    /// Until it equals this JSON value.
    #[arg(
        long,
        value_name = "JSON",
        value_parser = args::parse_json
    )]
    equals: Option<Value>,
    /// Until it differs from its value now.
    #[arg(long)]
    changed: bool,
    /// Until it is truthy (not null, false, 0, "" or []).
    #[arg(long)]
    truthy: bool,
    /// Give up after this long (exit status 4): e.g. 30s, 500ms, 2m; 0
    /// waits for ever.
    #[arg(long, default_value = "30s", value_name = "DURATION", value_parser = args::parse_timeout)]
    timeout: args::Timeout,
    /// Speak of this session, shown or not (HOST/ID, ID or a `babysit://`
    /// link): `$.session`, `$.current`, `$.actions`, `$.log` and
    /// `$.screen` are its; the app connects to it in the background if
    /// need be, and nothing the human sees changes. Agents: always pass it.
    #[arg(long, value_name = "SESSION")]
    session: Option<String>,
}

/// Why a command failed: its exit status, and what it says on stderr
/// (nothing when empty).
#[derive(Debug)]
pub struct Failure {
    code: u8,
    message: String,
}

impl Failure {
    fn new(code: u8, message: String) -> Self {
        Self { code, message }
    }
}

/// Runs `command`.
pub fn run(command: Control, g: &Global) -> ExitCode {
    let result = match command {
        Control::Action(a) => action(a, g),
        Control::Actions(a) => actions(a, g),
        Control::Schema(a) => schema(a, g),
        Control::State(a) => state(a, g),
        Control::Watch(a) => follow::watch(a, g),
        Control::Wait(a) => follow::wait(a, g),
        Control::View(a) => view(a, g),
        Control::Screenshot(a) => screenshot(a, g),
        Control::Shortcut(s) => shortcuts::run(s, g),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            if !f.message.is_empty() {
                eprintln!("babysit-app: {}", f.message);
            }
            ExitCode::from(f.code)
        }
    }
}

/// Writes `line` to stdout. A reader that went away (`| head`) ends the
/// command quietly.
fn emit(line: &str) -> Result<(), Failure> {
    let mut out = std::io::stdout().lock();
    match writeln!(out, "{line}").and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Err(Failure::new(0, String::new())),
        Err(e) => Err(Failure::new(1, format!("stdout: {e}"))),
    }
}

/// Prints `value`: indented on a terminal, one line in a pipe or with
/// `compact`.
fn print_json(value: &Value, compact: bool) -> Result<(), Failure> {
    let text = if compact || !std::io::stdout().is_terminal() {
        serde_json::to_string(value)
    } else {
        serde_json::to_string_pretty(value)
    };
    emit(&text.expect("JSON"))
}

fn action(a: ActionArgs, g: &Global) -> Result<(), Failure> {
    let action = action_of(a.name, a.args)?;
    let mut client = connect(g)?;
    let result = act(&mut client, action)?;
    print_json(&result, false)
}

/// The action `action NAME ARG...` names: a name and its arguments, or a
/// whole action given as a JSON object (then without arguments).
fn action_of(name: String, args: Vec<(String, Value)>) -> Result<Map<String, Value>, Failure> {
    if name.trim_start().starts_with('{') {
        let Value::Object(action) =
            args::parse_json(&name).map_err(|e| Failure::new(USAGE, format!("the action: {e}")))?
        else {
            unreachable!("a JSON text that starts with {{ is an object");
        };
        if !args.is_empty() {
            return Err(Failure::new(
                USAGE,
                "an action given as JSON takes no other arguments".to_owned(),
            ));
        }
        return Ok(action);
    }
    let mut action = Map::new();
    action.insert("name".to_owned(), Value::String(name));
    for (key, value) in args {
        if action.insert(key.clone(), value).is_some() {
            return Err(Failure::new(USAGE, format!("`{key}` is given twice")));
        }
    }
    Ok(action)
}

/// Runs `action` in the app (the socket's `action`): its result,
/// `{"rev": n, ...}`.
fn act(client: &mut Client, action: Map<String, Value>) -> Result<Value, Failure> {
    let mut call = Map::new();
    call.insert("method".to_owned(), "action".into());
    call.insert("action".to_owned(), Value::Object(action));
    request_json(client, call)
}

fn actions(a: ActionsArgs, g: &Global) -> Result<(), Failure> {
    let (schema, available) = if a.offline {
        (control::schema(SchemaKind::Actions), None)
    } else {
        let mut client = connect(g)?;
        let schema = request(
            &mut client,
            Call::Schema {
                which: SchemaKind::Actions,
            },
        )?;
        let session = shortcuts::given_session(&mut client, a.session.as_deref())?;
        let available = a
            .available
            .then(|| state_of(&mut client, "$.actions", session))
            .transpose()?;
        (schema, available)
    };
    let availability = |name: &str| available.as_ref().map(|a| &a[name]);
    let list = schema["actions"].as_array().cloned().unwrap_or_default();
    let Some(name) = a.name else {
        if g.json {
            let mut schema = schema;
            if let Some(list) = schema["actions"].as_array_mut() {
                for entry in list {
                    let name = entry["name"].as_str().unwrap_or_default().to_owned();
                    add_availability(entry, availability(&name));
                }
            }
            return print_json(&schema, false);
        }
        return emit(list_text(&list, available.as_ref()).trim_end());
    };
    let Some(info) = list.iter().find(|i| i["name"] == name.as_str()) else {
        return Err(Failure::new(
            REFUSED,
            format!("no action `{name}` (see `babysit-app actions`)"),
        ));
    };
    let variant = action_schema(&schema["schema"], &name);
    if g.json {
        let mut out = info.clone();
        out["schema"] = variant;
        add_availability(&mut out, availability(&name));
        return print_json(&out, false);
    }
    emit(action_text(info, &variant, availability(&name)).trim_end())
}

/// The value at `path` in the app's state now.
fn state_at(client: &mut Client, path: &str) -> Result<Value, Failure> {
    state_of(client, path, None)
}

/// The value at `path` in the app's state now, speaking of `session`
/// (the shown one without it; see `Call::State`).
fn state_of(
    client: &mut Client,
    path: &str,
    session: Option<SessionRef>,
) -> Result<Value, Failure> {
    let r = request(
        client,
        Call::State {
            path: Some(path.to_owned()),
            min_rev: None,
            session,
        },
    )?;
    Ok(r["value"].clone())
}

/// Adds `enabled` and `reason` of `availability` (`$.actions.<name>`) to
/// an action's entry.
fn add_availability(entry: &mut Value, availability: Option<&Value>) {
    if let Some(a) = availability {
        entry["enabled"] = a["enabled"].clone();
        entry["reason"] = a["reason"].clone();
    }
}

/// The human list of actions: name and description, with `available`
/// whether each can run now.
fn list_text(list: &[Value], available: Option<&Value>) -> String {
    let width = list
        .iter()
        .filter_map(|i| i["name"].as_str())
        .map(str::len)
        .max()
        .unwrap_or(0);
    let mut out = String::new();
    for info in list {
        let name = info["name"].as_str().unwrap_or_default();
        let description = doc::first_sentence(&doc::plain(
            info["description"].as_str().unwrap_or_default(),
        ));
        let Some(available) = available else {
            out.push_str(&format!("{name:width$}  {description}\n"));
            continue;
        };
        let a = &available[name];
        let mark = match a["enabled"].as_bool() {
            Some(true) => "yes",
            Some(false) => "no ",
            None => "?  ",
        };
        out.push_str(&format!("{name:width$}  {mark}  {description}\n"));
        if let Some(reason) = a["reason"].as_str() {
            out.push_str(&format!("{:width$}       ({reason})\n", ""));
        }
    }
    out
}

/// The human view of one action.
fn action_text(info: &Value, schema: &Value, availability: Option<&Value>) -> String {
    let name = info["name"].as_str().unwrap_or_default();
    let mut out = format!(
        "{name}: {}\n",
        doc::plain(info["description"].as_str().unwrap_or(""))
    );
    if let Some(a) = availability {
        match (a["enabled"].as_bool(), a["reason"].as_str()) {
            (Some(true), _) => out.push_str("\nAvailable now.\n"),
            (_, Some(reason)) => out.push_str(&format!("\nNot available now: {reason}\n")),
            _ => out.push_str("\nNot available now.\n"),
        }
    }
    let args = info["args"].as_array().cloned().unwrap_or_default();
    if args.is_empty() {
        out.push_str("\nNo arguments.\n");
        return out;
    }
    out.push_str("\nArguments:\n");
    for arg in &args {
        let arg_name = arg["name"].as_str().unwrap_or_default();
        let required = if arg["required"] == true {
            "required"
        } else {
            "optional"
        };
        out.push_str(&format!("  {arg_name} ({required})"));
        match arg["description"].as_str() {
            Some(d) if !d.is_empty() => out.push_str(&format!(": {}\n", doc::plain(d))),
            _ => out.push('\n'),
        }
        let property = &schema["properties"][arg_name];
        if !property.is_null() {
            let mut property = property.clone();
            if let Some(p) = property.as_object_mut() {
                // Said above.
                p.remove("description");
            }
            out.push_str(&format!(
                "    schema: {}\n",
                serde_json::to_string(&property).expect("JSON")
            ));
        }
    }
    out
}

/// The JSON Schema of action `name` in `schema` (the JSON Schema of an
/// action, a tagged `oneOf`), with its references to `$defs` inlined.
fn action_schema(schema: &Value, name: &str) -> Value {
    let defs = schema["$defs"].as_object().cloned().unwrap_or_default();
    let variant = schema["oneOf"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|v| {
            let tag = &v["properties"]["name"];
            tag["const"] == name || tag["enum"][0] == name
        })
        .cloned()
        .unwrap_or(Value::Null);
    inline_refs(variant, &defs, 0)
}

fn inline_refs(value: Value, defs: &Map<String, Value>, depth: usize) -> Value {
    match value {
        Value::Object(mut map) => {
            if depth < 8
                && let Some(Value::String(r)) = map.get("$ref")
                && let Some(def) = r.strip_prefix("#/$defs/").and_then(|d| defs.get(d))
            {
                let def = def.clone();
                map.remove("$ref");
                if let Value::Object(def) = inline_refs(def, defs, depth + 1) {
                    for (k, v) in def {
                        map.entry(k).or_insert(v);
                    }
                }
                return Value::Object(map);
            }
            Value::Object(
                map.into_iter()
                    .map(|(k, v)| (k, inline_refs(v, defs, depth)))
                    .collect(),
            )
        }
        Value::Array(a) => {
            Value::Array(a.into_iter().map(|v| inline_refs(v, defs, depth)).collect())
        }
        v => v,
    }
}

fn schema(a: SchemaArgs, g: &Global) -> Result<(), Failure> {
    let which = if a.data {
        SchemaKind::Data
    } else if a.actions {
        SchemaKind::Actions
    } else {
        // `--ui`, and the default: as `babysit-app schema` always printed.
        let schema = serde_json::to_string_pretty(&ui::json_schema()).expect("schema");
        return emit(&schema);
    };
    let schema = if a.offline {
        control::schema(which)
    } else {
        request(&mut connect(g)?, Call::Schema { which })?
    };
    emit(&serde_json::to_string_pretty(&schema).expect("schema"))
}

fn state(a: StateArgs, g: &Global) -> Result<(), Failure> {
    let mut client = connect(g)?;
    let session = shortcuts::given_session(&mut client, a.session.as_deref())?;
    let r = request(
        &mut client,
        Call::State {
            path: a.path,
            min_rev: a.min_rev,
            session,
        },
    )?;
    let out = if a.rev {
        json!({"rev": r["rev"], "value": r["value"]})
    } else {
        r["value"].clone()
    };
    print_json(&out, g.json)
}

fn view(a: ViewArgs, g: &Global) -> Result<(), Failure> {
    let mut client = connect(g)?;
    let r = request(
        &mut client,
        Call::View {
            node: a.node,
            all: a.all,
        },
    )?;
    if g.json {
        return print_json(&r, false);
    }
    emit(view_text(&r).trim_end())
}

/// The human view: one node a line, indented by depth.
fn view_text(r: &Value) -> String {
    let mut out = String::new();
    tree_text(&r["root"], 0, &mut out);
    for other in r["others"].as_array().into_iter().flatten() {
        tree_text(other, 0, &mut out);
    }
    for (key, title) in [("shortcuts", "keys"), ("context_menu", "context menu")] {
        let actions = match key {
            "shortcuts" => r[key].as_array(),
            _ => r[key]["actions"].as_array(),
        };
        let Some(actions) = actions else { continue };
        out.push_str(&format!("{title}:\n"));
        for a in actions {
            out.push_str(&format!("  {}\n", action_line(a)));
        }
    }
    out
}

fn tree_text(n: &Value, depth: usize, out: &mut String) {
    if n.is_null() {
        return;
    }
    let indent = "  ".repeat(depth);
    let mut line = format!("{indent}{}", n["type"].as_str().unwrap_or("?"));
    if let Some(id) = n["id"].as_str().filter(|i| !i.is_empty()) {
        line.push_str(&format!("#{id}"));
    }
    if let Some(ix) = n["index"].as_u64() {
        line.push_str(&format!("[{ix}]"));
    }
    for key in ["label", "text", "value", "tooltip"] {
        if let Some(t) = n[key].as_str().filter(|t| !t.is_empty()) {
            line.push_str(&format!(" {}", short(t)));
            break;
        }
    }
    if n["visible"] == false {
        line.push_str(" [hidden]");
    }
    if n["disabled"] == true {
        line.push_str(" [disabled]");
    }
    for flag in ["selected", "hidden_until_hover"] {
        if n[flag] == true {
            line.push_str(&format!(" [{flag}]"));
        }
    }
    if let Some(open) = n["open"].as_bool() {
        line.push_str(if open { " [open]" } else { " [closed]" });
    }
    if let Some(rows) = n.get("rows") {
        match (rows["first"].as_u64(), rows["last"].as_u64()) {
            (Some(f), Some(l)) => line.push_str(&format!(" (rows {f}-{l} of {})", rows["count"])),
            _ => line.push_str(&format!(" (no rows drawn of {})", rows["count"])),
        }
    }
    let actions = n["actions"].as_array().cloned().unwrap_or_default();
    if let [a] = actions.as_slice() {
        line.push_str(&format!(" {}", action_line(a)));
    }
    out.push_str(&line);
    out.push('\n');
    if actions.len() > 1 {
        for a in &actions {
            out.push_str(&format!("{indent}    {}\n", action_line(a)));
        }
    }
    for c in n["children"].as_array().into_iter().flatten() {
        tree_text(c, depth + 1, out);
    }
}

/// Text quoted on one line, cut at 60 characters.
fn short(t: &str) -> String {
    let one: String = t.split_whitespace().collect::<Vec<_>>().join(" ");
    let cut: String = one.chars().take(60).collect();
    let cut = if cut.len() < one.len() {
        format!("{cut}…")
    } else {
        cut
    };
    serde_json::to_string(&cut).expect("JSON")
}

/// `on: -> name(arg=value, ...)`, the action's kind and availability.
fn action_line(a: &Value) -> String {
    let mut s = String::new();
    if let Some(l) = a["label"].as_str() {
        s.push_str(&format!("{} ", short(l)));
    }
    let on = a["on"].as_str().unwrap_or("");
    if on != "click" {
        s.push_str(&format!("{on}: "));
    }
    let action = &a["action"];
    let name = action["name"]
        .as_str()
        .or(a["name"].as_str())
        .unwrap_or("?");
    let args: Vec<String> = action
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| k.as_str() != "name")
        .map(|(k, v)| match v {
            Value::String(s) => format!("{k}={s}"),
            v => format!("{k}:={v}"),
        })
        .collect();
    s.push_str(&format!("-> {name}({})", args.join(", ")));
    match a["kind"].as_str() {
        Some("local") => s.push_str(" [window]"),
        Some("none") => s.push_str(" [does nothing now]"),
        Some("error" | "invalid") => s.push_str(&format!(
            " [error: {}]",
            a["error"].as_str().unwrap_or_default()
        )),
        _ => {}
    }
    if a["enabled"] == false {
        match a["reason"].as_str() {
            Some(r) => s.push_str(&format!(" [not now: {r}]")),
            None => s.push_str(" [not now]"),
        }
    }
    if a["checked"] == true {
        s.push_str(" [checked]");
    }
    if a["when"] == false {
        s.push_str(" [off]");
    }
    s
}

fn screenshot(a: ScreenshotArgs, g: &Global) -> Result<(), Failure> {
    use base64::Engine as _;
    let mut client = connect(g)?;
    let r = request(
        &mut client,
        Call::Screenshot {
            node: a.node,
            scale: a.scale,
        },
    )?;
    let png = base64::engine::general_purpose::STANDARD
        .decode(r["png_base64"].as_str().unwrap_or_default())
        .map_err(|e| Failure::new(REFUSED, format!("the app's PNG: {e}")))?;
    let path = match a.out {
        Some(p) => p,
        None => std::env::temp_dir().join(format!(
            "babysit-app-screenshot-{}-{}.png",
            r["rev"],
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis())
        )),
    };
    std::fs::write(&path, png)
        .map_err(|e| Failure::new(REFUSED, format!("writing {}: {e}", path.display())))?;
    if g.json {
        return print_json(
            &json!({
                "path": path,
                "rev": r["rev"],
                "width": r["width"],
                "height": r["height"],
                "scale": r["scale"],
                "screen_hash": r["screen_hash"],
            }),
            false,
        );
    }
    emit(&path.display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn views_read_one_node_a_line() {
        let r = json!({"root": {"id": "root", "type": "column", "visible": true,
            "disabled": false, "children": [
            {"id": "go", "type": "button", "label": "Back", "visible": true,
             "disabled": true, "actions": [{"on": "click", "kind": "engine",
             "action": {"name": "go_back", "host": "local"},
             "enabled": false, "reason": "nothing to go back to"}]},
            {"id": "composer", "type": "textarea", "value": "hi", "visible": true,
             "disabled": false, "actions": [
                {"on": "submit", "kind": "local", "action": {"name": "send_prompt", "input": "composer"}},
                {"on": "key escape", "kind": "engine", "action": {"name": "abort"}, "when": false}]}
        ]}});
        assert_eq!(
            view_text(&r),
            "column#root\n  button#go \"Back\" [disabled] -> go_back(host=local) [not now: nothing to go back to]\n  textarea#composer \"hi\"\n      submit: -> send_prompt(input=composer) [window]\n      key escape: -> abort() [off]\n"
        );
    }

    #[test]
    fn an_actions_schema_comes_with_its_definitions() {
        let schema = control::schema(SchemaKind::Actions);
        for info in schema["actions"].as_array().unwrap() {
            let name = info["name"].as_str().unwrap();
            let variant = action_schema(&schema["schema"], name);
            assert!(variant["properties"].is_object(), "{name}: {variant}");
            assert!(
                !variant.to_string().contains("\"$ref\""),
                "{name}: {variant}"
            );
        }
    }

    #[test]
    fn lists_say_what_can_run() {
        let list = vec![
            json!({"name": "a", "description": "Does a."}),
            json!({"name": "bb", "description": "Does b."}),
        ];
        assert_eq!(list_text(&list, None), "a   Does a.\nbb  Does b.\n");
        let available = json!({
            "a": {"enabled": true, "reason": null},
            "bb": {"enabled": false, "reason": "no"},
        });
        assert_eq!(
            list_text(&list, Some(&available)),
            "a   yes  Does a.\nbb  no   Does b.\n         (no)\n"
        );
    }
}
