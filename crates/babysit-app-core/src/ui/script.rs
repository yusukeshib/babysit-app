//! The UI in Luau: components, and the plugins that replace them.
//!
//! A component is a function of its data to a node tree. It reads the data
//! through read-only proxies that record each value read, so its result is
//! kept until one of those values changes. The tree is checked before
//! it is drawn. `plugins.luau` keeps who registered what; the built-in
//! components are a plugin too, loaded first. A component that fails gives
//! way to the one it replaced.

#[cfg(any(target_os = "ios", all(test, target_os = "macos")))]
mod fetch_apple;
mod jobs;
mod plugin;
mod saved;

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use mlua::{
    Function, IntoLuaMulti, Lua, MetaMethod, MultiValue, Table, Thread, UserData, UserDataFields,
    UserDataMethods, Value as LuaValue, VmState,
};
use serde_json::{Map, Value};

pub use self::jobs::{Reply, Request};
pub use self::plugin::{Plugin, Stamp, plugin_files, read_plugins, stamp};
pub use self::saved::SavedFiles;
use super::action::{ActionProp, HANDLER};
use super::data::Notice;
use super::{COMPONENT, MenuEntry, Node, NodeKind, Picture, path, shortcut};
use crate::engine::Op;
use crate::sessions::{ListGroup, ListRules, RuleGroup, SessionRule};
use crate::transport::SessionRef;
use saved::Saved;
use std::cmp::Ordering;

/// The built-in components.
pub const DEFAULT_SCRIPT: &str = include_str!("default.luau");

const REGISTRY: &str = include_str!("plugins.luau");
/// The built-in plugin's name; no file's name has a slash.
const BUILTIN: &str = "babysit/default";

/// The field of `$` with every session, which is only there for a plugin
/// that reads it ([`Script::needs_all_sessions`]).
const ALL_SESSIONS: &str = "all_sessions";

/// Longest one component may run.
const BUDGET: Duration = Duration::from_millis(20);
/// Longest loading a plugin may take.
const LOAD_BUDGET: Duration = Duration::from_millis(500);
const MEMORY_LIMIT: usize = 64 << 20;
/// Results kept in each of two generations; the older one is dropped when
/// the newer one is full, so what is on the screen stays.
const CACHE_LIMIT: usize = 2000;
const MAX_DEPTH: usize = 40;
/// What is left, after a component took too long, to give way to the one
/// before it.
const GRACE: Duration = Duration::from_millis(2);
/// How often in one budget it may use that; a plugin that catches the error
/// and goes on is stopped for good then.
const GRACES: u32 = 10;
/// A plugin that takes too long this many times in a row is taken out until
/// its files change.
const SLOW_LIMIT: u32 = 3;
const TOO_LONG: &str = "took too long";

/// Node constructors a script calls (`text { ... }`).
const NODES: &[&str] = &[
    "session_view",
    "scroll",
    "sheet",
    "toast",
    "toast_stack",
    "progress",
    "virtual_list",
    "menu_button",
    "select",
    "row",
    "column",
    "text",
    "icon",
    "spans",
    "markdown",
    "images",
    "button",
    "pressable",
    "collapsible",
    "raw_json",
    "textarea",
    "image_viewer",
    "layer",
];

/// Props that show data: the node type and the prop. What a proxy given to
/// one is in the model stays live; anything else is shown as it is.
const BOUND: &[(&str, &str)] = &[
    ("spans", "value"),
    ("images", "value"),
    ("raw_json", "value"),
    ("select", "options"),
];

thread_local! {
    static CURRENT: RefCell<Rc<Script>> = RefCell::new(Rc::new(Script::builtin()));
}

/// Draws with `script`'s components on this thread (the UI's) from now on.
pub fn install(script: Rc<Script>) {
    CURRENT.with(|c| *c.borrow_mut() = script);
}

/// The script [`install`]ed on this thread; before that, the built-in one.
pub fn current() -> Rc<Script> {
    CURRENT.with(|c| c.borrow().clone())
}

/// Data that proxies read. It is replaced at each draw, so a proxy that a
/// component kept (in a handler, in another's props) reads what is current.
struct Source {
    value: RefCell<Rc<Value>>,
    /// Its path as live data.
    root: &'static str,
    /// `all_sessions` was read from it.
    all_read: Cell<bool>,
    /// It was, and it was not there.
    all_missing: Cell<bool>,
}

impl Source {
    fn new(root: &'static str, v: Rc<Value>) -> Rc<Self> {
        Rc::new(Self {
            value: RefCell::new(v),
            root,
            all_read: Cell::new(false),
            all_missing: Cell::new(false),
        })
    }
    fn set(&self, v: &Rc<Value>) {
        if !Rc::ptr_eq(&self.value.borrow(), v) {
            *self.value.borrow_mut() = v.clone();
        }
    }
    fn get(&self) -> Rc<Value> {
        self.value.borrow().clone()
    }
}

/// A value of `ctx.state`.
struct StateCell {
    value: RefCell<LuaValue>,
    version: Cell<u64>,
}

#[derive(Clone, PartialEq, Eq, Hash, Debug)]
enum Seg {
    Key(Rc<str>),
    Index(usize),
}

/// What reading a path gave.
#[derive(Clone, PartialEq, Debug)]
enum Seen {
    /// A scalar (`Null` also when there is none).
    Scalar(Value),
    /// An array or object, whose own values are read apart.
    Nested,
    Len(usize),
    /// All of it.
    Whole(Value),
}

enum Read {
    Data {
        source: Rc<Source>,
        path: Vec<Seg>,
        seen: Seen,
    },
    State(Rc<StateCell>, u64),
    /// Whether the session column is at least so wide.
    Width {
        source: Rc<Source>,
        least: f64,
        seen: bool,
    },
}

/// Whether `$.view.width` is at least `least` (yes while it is not known).
fn wide(data: &Value, least: f64) -> bool {
    data["view"]["width"].as_f64().is_none_or(|w| w >= least)
}

/// What the component that runs read.
#[derive(Default)]
struct Recorder {
    /// The key of the component that runs; `None` when none does.
    key: RefCell<Option<String>>,
    reads: RefCell<Vec<Read>>,
    states: RefCell<HashMap<(String, String), Rc<StateCell>>>,
}

impl Recorder {
    fn push(&self, r: impl FnOnce() -> Read) {
        if self.key.borrow().is_some() {
            self.reads.borrow_mut().push(r());
        }
    }
}

fn walk<'a>(root: &'a Value, path: &[Seg]) -> &'a Value {
    let mut v = root;
    for s in path {
        let next = match s {
            Seg::Key(k) => v.get(&**k),
            Seg::Index(i) => v.get(*i),
        };
        match next {
            Some(n) => v = n,
            None => return &Value::Null,
        }
    }
    v
}

fn len(v: &Value) -> usize {
    match v {
        Value::Array(a) => a.len(),
        Value::Object(o) => o.len(),
        _ => 0,
    }
}

impl Read {
    fn unchanged(&self) -> bool {
        match self {
            Read::State(cell, version) => cell.version.get() == *version,
            Read::Width {
                source,
                least,
                seen,
            } => wide(&source.value.borrow(), *least) == *seen,
            Read::Data { source, path, seen } => {
                let data = source.value.borrow();
                let v = walk(&data, path);
                match seen {
                    Seen::Scalar(s) => s == v,
                    Seen::Nested => v.is_array() || v.is_object(),
                    Seen::Len(n) => len(v) == *n,
                    Seen::Whole(s) => s == v,
                }
            }
        }
    }
}

/// An array or object of the data, read-only.
struct Proxy {
    source: Rc<Source>,
    path: Vec<Seg>,
    recorder: Rc<Recorder>,
}

impl Proxy {
    fn read(&self, lua: &Lua, seg: Seg) -> mlua::Result<LuaValue> {
        let mut path = self.path.clone();
        path.push(seg);
        let data = self.source.get();
        let v = walk(&data, &path);
        if matches!(&*path, [Seg::Key(k)] if &**k == ALL_SESSIONS) {
            self.source.all_read.set(true);
            if v.is_null() {
                self.source.all_missing.set(true);
            }
        }
        let (seen, out) = match v {
            Value::Null => (Seen::Scalar(Value::Null), LuaValue::Nil),
            Value::Bool(b) => (Seen::Scalar(v.clone()), LuaValue::Boolean(*b)),
            Value::Number(n) => (
                Seen::Scalar(v.clone()),
                LuaValue::Number(n.as_f64().unwrap_or(f64::NAN)),
            ),
            Value::String(s) => (
                Seen::Scalar(v.clone()),
                LuaValue::String(lua.create_string(s)?),
            ),
            Value::Array(_) | Value::Object(_) => (
                Seen::Nested,
                LuaValue::UserData(lua.create_userdata(Proxy {
                    source: self.source.clone(),
                    path: path.clone(),
                    recorder: self.recorder.clone(),
                })?),
            ),
        };
        self.recorder.push(|| Read::Data {
            source: self.source.clone(),
            path,
            seen,
        });
        Ok(out)
    }

    /// A copy of all of it.
    fn whole(&self) -> Value {
        if self.path.is_empty() {
            self.source.all_read.set(true);
        }
        let v = walk(&self.source.value.borrow(), &self.path).clone();
        self.recorder.push(|| Read::Data {
            source: self.source.clone(),
            path: self.path.clone(),
            seen: Seen::Whole(v.clone()),
        });
        v
    }

    /// It is `ctx.view`.
    fn is_view(&self) -> bool {
        self.source.root == "$" && matches!(&*self.path, [Seg::Key(k)] if &**k == "view")
    }

    /// Its path in the data, when it has one.
    fn binding(&self) -> Option<String> {
        let mut out = self.source.root.to_owned();
        for s in &self.path {
            match s {
                Seg::Key(k) => out.extend([".", k]),
                Seg::Index(i) => out.push_str(&format!("[{i}]")),
            }
        }
        path::Path::parse(&out).ok()?;
        Some(out)
    }

    fn read_len(&self) -> usize {
        let n = len(walk(&self.source.value.borrow(), &self.path));
        self.recorder.push(|| Read::Data {
            source: self.source.clone(),
            path: self.path.clone(),
            seen: Seen::Len(n),
        });
        n
    }
}

impl UserData for Proxy {
    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_meta_method(MetaMethod::Index, |lua, this, key: LuaValue| {
            let seg = match key {
                LuaValue::String(s) => Seg::Key(s.to_str()?.as_ref().into()),
                LuaValue::Integer(i) if i >= 1 => Seg::Index(i as usize - 1),
                LuaValue::Number(n) if n >= 1. => Seg::Index(n as usize - 1),
                _ => return Ok(LuaValue::Nil),
            };
            if matches!(&seg, Seg::Key(k) if &**k == "at_least") && this.is_view() {
                let (source, recorder) = (this.source.clone(), this.recorder.clone());
                let ask = lua.create_function(move |_, least: f64| {
                    let seen = wide(&source.value.borrow(), least);
                    recorder.push(|| Read::Width {
                        source: source.clone(),
                        least,
                        seen,
                    });
                    Ok(seen)
                })?;
                return Ok(LuaValue::Function(ask));
            }
            this.read(lua, seg)
        });
        methods.add_meta_method(MetaMethod::Len, |_, this, ()| Ok(this.read_len()));
        // `for i, v in list do`, arrays only.
        methods.add_meta_function(MetaMethod::Iter, |lua, ud: mlua::AnyUserData| {
            let next = lua.create_function(|lua, (ud, i): (mlua::AnyUserData, usize)| {
                let this = ud.borrow::<Proxy>()?;
                if i >= this.read_len() {
                    return Ok((LuaValue::Nil, LuaValue::Nil));
                }
                let v = this.read(lua, Seg::Index(i))?;
                Ok((LuaValue::Number((i + 1) as f64), v))
            })?;
            Ok((next, ud, 0))
        });
    }
}

impl UserData for Picture {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("width", |_, p| Ok(p.size().map(|s| s.0)));
        fields.add_field_method_get("height", |_, p| Ok(p.size().map(|s| s.1)));
        fields.add_field_method_get("type", |_, p| Ok(p.mime().to_owned()));
    }
}

/// What a handler (its second argument) or a menu is about.
#[derive(Clone, Copy)]
pub enum Given<'a> {
    Data(&'a Value),
    Picture(&'a Picture),
}

impl<'a> From<&'a Picture> for Given<'a> {
    fn from(p: &'a Picture) -> Self {
        Self::Picture(p)
    }
}

impl<'a> From<&'a Value> for Given<'a> {
    fn from(v: &'a Value) -> Self {
        Self::Data(v)
    }
}

/// The colors plugins chose over the system's, by name (one of
/// [`COLORS`]), as `0xrrggbbaa`.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Theme {
    pub light: BTreeMap<String, u32>,
    pub dark: BTreeMap<String, u32>,
}

/// The names of the app's colors, for `ui.theme`.
pub const COLORS: &[&str] = &[
    "label",
    "secondary",
    "tertiary",
    "quaternary",
    "separator",
    "accent",
    "on_accent",
    "red",
    "orange",
    "green",
    "blue",
    "purple",
    "menu",
    "menu_border",
    "menu_separator",
    "window",
    "content",
    "sidebar",
    "band",
    "card",
    "sheet",
    "sheet_row",
    "code",
    "hover",
    "inactive_selection",
    "control",
    "control_border",
    "backdrop",
    "toast",
    "toast_border",
    "syntax_keyword",
    "syntax_string",
    "syntax_comment",
    "syntax_number",
    "syntax_type",
    "syntax_function",
    "syntax_link",
];

/// A component in a tree, drawn on its own: when what it reads changes, only
/// it runs again.
#[derive(Debug)]
struct Slot {
    /// Tells it from the others in the same component: its key or name.
    key: String,
    name: String,
    props: LuaValue,
}

/// What a component is drawn with.
enum Props<'a> {
    Item(&'a Rc<Value>),
    Slot(&'a Slot),
}

/// What a component returns.
#[derive(Clone, Copy)]
enum Gives {
    Node,
    /// The entries of a menu, kept as a `menu_button` with them.
    Entries,
}

/// Whether two props are the same: scalars, functions and proxies, and one
/// level of a table.
fn same_props(a: &LuaValue, b: &LuaValue) -> bool {
    let (LuaValue::Table(x), LuaValue::Table(y)) = (a, b) else {
        return same_value(a, b);
    };
    let count = |t: &Table| t.pairs::<LuaValue, LuaValue>().count();
    x == y
        || (count(x) == count(y)
            && x.pairs::<LuaValue, LuaValue>()
                .flatten()
                .all(|(k, v)| y.raw_get::<LuaValue>(k).is_ok_and(|w| same_value(&v, &w))))
}

fn same_value(a: &LuaValue, b: &LuaValue) -> bool {
    if let (LuaValue::UserData(x), LuaValue::UserData(y)) = (a, b)
        && let (Ok(x), Ok(y)) = (x.borrow::<Proxy>(), y.borrow::<Proxy>())
    {
        return Rc::ptr_eq(&x.source, &y.source) && x.path == y.path;
    }
    a == b
}

struct Cached {
    reads: Vec<Read>,
    /// `None`: the component failed on these values.
    node: Option<Rc<Node>>,
    /// `node` with the trees of its components in their places, and those
    /// trees; made again when one of them changes.
    whole: Option<(Rc<Node>, Vec<Rc<Node>>)>,
    slots: Rc<Vec<Slot>>,
    /// The item it was given, or the props.
    source: Option<Rc<Source>>,
    props: LuaValue,
    handlers: Vec<u64>,
}

/// What a component returned, as a plugin's node.
#[derive(Default)]
struct Built {
    slots: Vec<Slot>,
    handlers: Vec<Function>,
    first_handler: u64,
}

/// How often components ran, and how long they took.
#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    pub hits: u64,
    pub runs: u64,
    pub failures: u64,
    /// How often the plugins were asked about a session of the list.
    pub judged: u64,
    pub run_time: Duration,
}

/// What went wrong in a plugin.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, schemars::JsonSchema)]
pub struct Problem {
    pub plugin: String,
    /// The component, tool field or place that failed; `None`: the plugin
    /// did not load.
    pub what: Option<String>,
    pub message: String,
}

impl std::fmt::Display for Problem {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: ", self.plugin)?;
        if let Some(what) = &self.what {
            write!(f, "{what}: ")?;
        }
        write!(f, "{}", self.message)
    }
}

/// What the Lua side reports to.
struct Watch {
    deadline: Cell<Instant>,
    /// Longest one component may run, and a plugin may load or a handler
    /// run at a time ([`BUDGET`], [`LOAD_BUDGET`] or what `ui.limits` says).
    budget: Cell<Duration>,
    load_budget: Cell<Duration>,
    graces: Cell<u32>,
    problems: RefCell<Vec<Problem>>,
    /// How often in a row each plugin took too long.
    slow: RefCell<HashMap<String, u32>>,
    failures: Cell<u64>,
}

impl Watch {
    fn allow(&self, time: Duration) {
        self.deadline.set(Instant::now() + time);
        self.graces.set(GRACES);
    }

    fn failed(&self, plugin: &str, what: &str, message: &str) {
        self.failures.set(self.failures.get() + 1);
        if message.contains(TOO_LONG) {
            *self.slow.borrow_mut().entry(plugin.into()).or_default() += 1;
        }
        self.report(Problem {
            plugin: plugin.into(),
            what: Some(what.into()),
            message: message.into(),
        });
    }

    /// Keeps the latest problem of each part of a plugin.
    fn report(&self, p: Problem) {
        let mut all = self.problems.borrow_mut();
        let same = all
            .iter_mut()
            .find(|o| o.plugin == p.plugin && o.what == p.what);
        match same {
            Some(old) if *old == p => {}
            Some(old) => {
                eprintln!("plugin {p}");
                *old = p;
            }
            None => {
                eprintln!("plugin {p}");
                all.push(p);
            }
        }
    }
}

pub struct Script {
    lua: Lua,
    registry: Table,
    draw: Function,
    watch: Rc<Watch>,
    /// The version of each plugin that runs.
    plugins: RefCell<Vec<Plugin>>,
    cache: RefCell<[HashMap<String, Cached>; 2]>,
    stats: Cell<Stats>,
    recorder: Rc<Recorder>,
    /// `$`.
    data: Rc<Source>,
    /// `$.input`.
    fields: Rc<Source>,
    ctx: Table,
    app: Table,
    /// The functions in the trees kept, by the id their nodes have.
    handlers: RefCell<HashMap<u64, Function>>,
    next_handler: Cell<u64>,
    /// The actions a handler asked for.
    acts: Rc<RefCell<Acts>>,
    /// `$.input` for the handler that runs.
    input: Rc<RefCell<Value>>,
    /// No data.
    none: Rc<Value>,
    saved: Rc<Saved>,
    commands: Rc<Vec<Command>>,
    /// The menus the built-in commands are in, in order.
    menus: Vec<String>,
    theme: Rc<Theme>,
    watchers: RefCell<Vec<Watcher>>,
    timers: RefCell<Vec<Timer>>,
    /// Handlers that wait for a [`Job`], by its id.
    waiting: RefCell<HashMap<u64, (Thread, String)>>,
    /// What was said of each session (see [`Self::judge`]).
    judged: RefCell<Judging>,
    /// The groups named, and what was read for them (see
    /// [`Self::session_groups`]).
    groups: RefCell<Option<Named>>,
    next_job: Cell<u64>,
    /// What the handler that runs asked for as it stopped.
    asked: Rc<RefCell<Option<Request>>>,
}

/// What a handler asked for: actions to run, in order, and what it waits
/// for ([`Script::finish`] goes on with it).
#[derive(Default, Debug)]
pub struct Acts {
    pub actions: Vec<ActionProp>,
    pub job: Option<Job>,
}

#[derive(Debug)]
pub struct Job {
    pub id: u64,
    pub request: Request,
}

/// A command of `ui.command`.
#[derive(Debug)]
pub struct Command {
    pub id: String,
    /// It has a title ([`Script::title`]).
    pub titled: bool,
    /// The menu it is in.
    pub menu: Option<String>,
    /// Its keys, in canonical form.
    pub keys: Vec<String>,
    pub run: ActionProp,
    /// Its menu has a line above it.
    pub line_above: bool,
    enabled: Option<Function>,
    checked: Option<Function>,
    plugin: String,
}

impl Command {
    /// It says itself whether it can run now.
    pub fn is_conditional(&self) -> bool {
        self.enabled.is_some()
    }

    /// The menu it is in: one with a title is in "Commands" when it does
    /// not say.
    pub fn menu(&self) -> Option<&str> {
        let default = self.titled.then_some("Commands");
        self.menu.as_deref().or(default)
    }
}

/// How the rows of `$.all_sessions` changed since [`Script::judge`] was
/// last asked about them.
#[derive(Debug, Clone, Default)]
pub enum RowChanges {
    /// In any way.
    #[default]
    Any,
    /// By these splices, in order: where, how many rows went and came.
    Splices(Vec<(usize, usize, usize)>),
}

impl RowChanges {
    /// Notes what `op`, a patch of `$`, changes.
    pub fn note(&mut self, op: &Op) {
        let list = "/all_sessions";
        match op {
            Op::Splice {
                path,
                start,
                delete,
                insert,
            } if path == list => {
                if let Self::Splices(all) = self {
                    all.push((*start, *delete, insert.len()));
                }
            }
            Op::Set { path, .. } | Op::Remove { path } | Op::Splice { path, .. } => {
                if path.is_empty() || path.starts_with(list) {
                    *self = Self::Any;
                }
            }
        }
    }

    /// What was noted; nothing is from now on.
    pub fn take(&mut self) -> Self {
        std::mem::replace(self, Self::Splices(Vec::new()))
    }
}

/// What was read for the groups `SessionGroups` named, and the groups.
type Named = (Vec<Read>, Rc<Vec<ListGroup>>);

/// What the plugins said of the sessions.
#[derive(Default)]
struct Judging {
    /// By row of `$.all_sessions`.
    rows: Vec<Row>,
    /// What they read that is not of the session itself, which is mostly
    /// the same for all.
    shared: HashMap<ReadKey, Rc<Shared>>,
    /// `None` before the first time.
    rules: Option<Rc<ListRules>>,
}

enum Row {
    /// It came since.
    New,
    /// It is no session.
    Other,
    Judged(Box<Judged>),
}

/// What the plugins said of a session.
struct Judged {
    host: String,
    id: String,
    source: Rc<Source>,
    /// What they read of the session.
    reads: Vec<Read>,
    shared: Vec<Rc<Shared>>,
    verdict: Verdict,
}

impl Judged {
    fn unchanged(&self) -> bool {
        self.reads.iter().all(Read::unchanged) && !self.shared.iter().any(|s| s.changed.get())
    }
}

/// Something read for one session or more.
struct Shared {
    read: Read,
    changed: Cell<bool>,
}

/// Which value a [`Read`] is of, and what of it. The value itself is held
/// by the read, so its address is no other's.
#[derive(PartialEq, Eq, Hash)]
enum ReadKey {
    Data(*const Source, Vec<Seg>, std::mem::Discriminant<Seen>),
    State(*const StateCell),
    Width(*const Source, u64),
}

impl Read {
    fn key(&self) -> ReadKey {
        match self {
            Read::Data { source, path, seen } => ReadKey::Data(
                Rc::as_ptr(source),
                path.clone(),
                std::mem::discriminant(seen),
            ),
            Read::State(cell, _) => ReadKey::State(Rc::as_ptr(cell)),
            Read::Width { source, least, .. } => {
                ReadKey::Width(Rc::as_ptr(source), least.to_bits())
            }
        }
    }

    fn is_of(&self, of: &Rc<Source>) -> bool {
        matches!(self, Read::Data { source, .. } if Rc::ptr_eq(source, of))
    }
}

#[derive(Clone, Default, PartialEq)]
struct Verdict {
    shown: bool,
    order: Value,
    /// Its id, title and order.
    group: Option<(String, String, Value)>,
}

/// The order of what `SessionOrder` returns: nothing last, numbers before
/// strings before lists.
fn compare(a: &Value, b: &Value) -> Ordering {
    fn rank(v: &Value) -> u8 {
        match v {
            Value::Bool(_) => 0,
            Value::Number(_) => 1,
            Value::String(_) => 2,
            Value::Array(_) => 3,
            _ => 4,
        }
    }
    match (a, b) {
        (Value::Bool(a), Value::Bool(b)) => a.cmp(b),
        (Value::Number(a), Value::Number(b)) => {
            let of = |n: &serde_json::Number| n.as_f64().unwrap_or(f64::MAX);
            of(a).total_cmp(&of(b))
        }
        (Value::String(a), Value::String(b)) => a.cmp(b),
        (Value::Array(a), Value::Array(b)) => {
            let first = a.iter().zip(b).map(|(a, b)| compare(a, b));
            let differs = first.into_iter().find(|o| o.is_ne());
            differs.unwrap_or_else(|| a.len().cmp(&b.len()))
        }
        _ => rank(a).cmp(&rank(b)),
    }
}

/// The rules for the sessions `all` (host, id and what was said).
fn list_rules(all: Vec<(String, String, Verdict)>) -> ListRules {
    let mut order: Vec<usize> = (0..all.len())
        .filter(|&i| !all[i].2.order.is_null())
        .collect();
    order.sort_by(|&a, &b| compare(&all[a].2.order, &all[b].2.order));
    let mut ranks: Vec<Option<u32>> = vec![None; all.len()];
    let mut rank = 0;
    for (n, &i) in order.iter().enumerate() {
        // The same place: in the order chosen.
        if n > 0 && compare(&all[order[n - 1]].2.order, &all[i].2.order).is_ne() {
            rank += 1;
        }
        ranks[i] = Some(rank);
    }
    let mut groups: Vec<(String, String, Value)> = Vec::new();
    for g in all.iter().filter_map(|(_, _, v)| v.group.as_ref()) {
        if !groups.iter().any(|o| o.0 == g.0) {
            groups.push(g.clone());
        }
    }
    groups.sort_by(|a, b| compare(&a.2, &b.2).then_with(|| a.1.cmp(&b.1)));
    let rules = all
        .into_iter()
        .zip(ranks)
        .map(|((host, id, v), order)| SessionRule {
            host,
            id,
            shown: v.shown,
            order,
            group: v.group.map(|g| g.0),
        });
    let groups = groups
        .into_iter()
        .map(|(id, title, _)| RuleGroup { id, title });
    ListRules::new(rules.collect(), groups.collect())
}

/// One of `ui.watch`.
struct Watcher {
    plugin: String,
    read: Function,
    run: Function,
    /// What `read` read, and what it returned; `None` before the first time.
    last: Option<(Vec<Read>, LuaValue)>,
}

/// One of `ui.every`.
struct Timer {
    plugin: String,
    every: Duration,
    due: Instant,
    run: Function,
}

/// Shortest time between two runs of a timer.
const SHORTEST_TIMER: Duration = Duration::from_millis(100);

impl Script {
    /// The built-in components alone.
    pub fn builtin() -> Self {
        Self::load(&[], None)
    }

    /// Loads the built-in components and, over them, `plugins` in order. One
    /// that does not load is reported ([`Self::problems`]) and leaves the
    /// others running; the version of it in `previous` runs instead.
    pub fn load(plugins: &[Plugin], previous: Option<&Script>) -> Self {
        let saved = previous.map(|s| s.saved.clone()).unwrap_or_default();
        Self::load_with(plugins, previous, saved)
    }

    /// [`Self::load`] with the values of `ui.saved` in `files`.
    pub fn load_saved(plugins: &[Plugin], previous: Option<&Script>, files: SavedFiles) -> Self {
        let this = Self::load_with(plugins, previous, Rc::new(Saved::at(files)));
        // What loading changed (the built-in UI takes over what earlier
        // versions kept).
        this.save();
        this
    }

    fn load_with(plugins: &[Plugin], previous: Option<&Script>, saved: Rc<Saved>) -> Self {
        let mut this = Self::start(saved).expect("the built-in UI loads");
        if let Some(previous) = previous {
            this.keep_states(previous);
        }
        this.load_plugin(&Plugin::new(BUILTIN, DEFAULT_SCRIPT))
            .expect("the built-in UI loads");
        for p in plugins {
            let mut runs = Some(p.clone());
            if let Err(message) = this.load_plugin(p) {
                this.watch.report(Problem {
                    plugin: p.name.clone(),
                    what: None,
                    message,
                });
                runs = previous
                    .and_then(|s| {
                        s.plugins
                            .borrow()
                            .iter()
                            .find(|o| o.name == p.name)
                            .cloned()
                    })
                    .filter(|old| this.load_plugin(old).is_ok());
            }
            this.plugins.borrow_mut().extend(runs);
        }
        this.commands = Rc::new(this.read_commands());
        this.menus = this
            .registry
            .get::<Function>("menus")
            .and_then(|f| f.call(BUILTIN))
            .expect("the registry's menus");
        this.read_background().expect("the registry's lists");
        this.theme = Rc::new(this.read_theme());
        this
    }

    /// Takes over the values of `ui.state` of the script before this one.
    /// What only it can hold (a function, an image) starts again.
    fn keep_states(&self, previous: &Script) {
        for (id, cell) in &*previous.recorder.states.borrow() {
            // Not those of `ctx.state`, nor of `ui.saved`, which are read
            // again.
            if !(id.0.starts_with("plugin ") && id.0.ends_with(" false")) {
                continue;
            }
            let value = plain(&cell.value.borrow(), 0)
                .ok()
                .and_then(|v| to_lua(&self.lua, &v).ok());
            if let Some(value) = value {
                let cell = StateCell {
                    value: RefCell::new(value),
                    version: Cell::new(0),
                };
                self.recorder
                    .states
                    .borrow_mut()
                    .insert(id.clone(), Rc::new(cell));
            }
        }
    }

    /// The colors the plugins chose.
    pub fn theme(&self) -> Rc<Theme> {
        self.theme.clone()
    }

    /// The colors of every plugin in order; one that is not a color is
    /// reported.
    fn read_theme(&self) -> Theme {
        let all = self
            .registry
            .get::<Function>("themes")
            .and_then(|f| f.call::<Vec<Table>>(()))
            .expect("the registry's themes");
        let mut out = Theme::default();
        for t in all {
            let plugin: String = t.get("plugin").unwrap_or_default();
            for (look, colors) in [("light", &mut out.light), ("dark", &mut out.dark)] {
                let Ok(Some(chosen)) = t.get::<Option<Table>>(look) else {
                    continue;
                };
                for pair in chosen.pairs::<String, String>() {
                    let of = pair.as_ref().map_or("", |(n, _)| n).to_owned();
                    let said = pair.map_err(|e| e.to_string()).and_then(|(name, color)| {
                        if !COLORS.contains(&name.as_str()) {
                            return Err(format!("no color `{name}` (use {})", COLORS.join(", ")));
                        }
                        let c = super::model::parse_color(&color)
                            .ok_or(format!("{name}: `{color}` is not #rrggbb or #rrggbbaa"))?;
                        colors.insert(name, c);
                        Ok(())
                    });
                    if let Err(message) = said {
                        self.watch.report(Problem {
                            plugin: plugin.clone(),
                            what: Some(format!("ui.theme {look} {of}")),
                            message,
                        });
                    }
                }
            }
        }
        out
    }

    fn read_commands(&self) -> Vec<Command> {
        let all = self
            .registry
            .get::<Function>("commands")
            .and_then(|f| f.call::<Vec<Table>>(()))
            .expect("the registry's commands");
        all.iter().filter_map(|t| self.read_command(t)).collect()
    }

    /// One that is wrong is as the plugins before it left it.
    fn read_command(&self, t: &Table) -> Option<Command> {
        self.command_of(t).or_else(|| {
            let before: Option<Table> = t.get("before").ok()?;
            self.read_command(&before?)
        })
    }

    fn command_of(&self, t: &Table) -> Option<Command> {
        let id: String = t.get("id").ok()?;
        let plugin: String = t.get("plugin").ok()?;
        let wrong = |message: String| {
            self.watch.report(Problem {
                plugin: plugin.clone(),
                what: Some(format!("command {id}")),
                message,
            });
        };
        let read = || -> Result<Command, String> {
            let e = |e: mlua::Error| e.to_string();
            let shortcuts: Vec<String> = match t.get::<LuaValue>("shortcut").map_err(e)? {
                LuaValue::Table(list) => list
                    .sequence_values()
                    .collect::<Result<_, _>>()
                    .map_err(e)?,
                LuaValue::String(s) => vec![text_of(&s)],
                _ => Vec::new(),
            };
            let mut keys = Vec::new();
            for k in &shortcuts {
                match shortcut::parse(k) {
                    Ok(k) => keys.push(k),
                    // The command still runs from its menu.
                    Err(why) => wrong(format!("shortcut `{k}`: {why}")),
                }
            }
            let run = match t.get::<LuaValue>("run").map_err(e)? {
                LuaValue::Function(f) => {
                    // Kept as long as the script: no draw made it.
                    let id = self.next_handler.get();
                    self.next_handler.set(id + 1);
                    self.handlers.borrow_mut().insert(id, f);
                    ActionProp::Handler(id)
                }
                v => {
                    let raw = plain(&v, 0)?;
                    let prop = ActionProp::parse(raw);
                    if let Some(why) = prop.invalid_reason() {
                        return Err(why.to_string());
                    }
                    prop
                }
            };
            Ok(Command {
                id: id.clone(),
                titled: matches!(
                    t.get("title"),
                    Ok(LuaValue::String(_) | LuaValue::Function(_))
                ),
                menu: match t.get("menu") {
                    Ok(LuaValue::String(s)) => Some(text_of(&s)),
                    _ => None,
                },
                keys,
                run,
                line_above: t.get::<Option<bool>>("line_above").map_err(e)? == Some(true),
                enabled: t.get("enabled").map_err(e)?,
                checked: t.get("checked").map_err(e)?,
                plugin: plugin.clone(),
            })
        };
        read().map_err(wrong).ok()
    }

    /// The watches and timers registered.
    fn read_background(&self) -> mlua::Result<()> {
        let mut watchers = self.watchers.borrow_mut();
        for t in self.registry.get::<Vec<Table>>("watches")? {
            watchers.push(Watcher {
                plugin: t.get("plugin")?,
                read: t.get("read")?,
                run: t.get("run")?,
                last: None,
            });
        }
        let mut timers = self.timers.borrow_mut();
        for t in self.registry.get::<Vec<Table>>("timers")? {
            let every = jobs::duration(t.get("seconds")?)
                .unwrap_or(SHORTEST_TIMER)
                .max(SHORTEST_TIMER);
            timers.push(Timer {
                plugin: t.get("plugin")?,
                every,
                due: Instant::now() + every,
                run: t.get("run")?,
            });
        }
        Ok(())
    }

    /// The commands; of two with the same key, the later one goes first.
    pub fn commands(&self) -> Rc<Vec<Command>> {
        self.commands.clone()
    }

    /// Whether `command` can run now.
    pub fn enabled(&self, command: &Command, data: &Rc<Value>) -> bool {
        let f = command.enabled.as_ref();
        f.is_none_or(|f| self.ask(command, f, data))
    }

    /// The menus the built-in commands are in, in order: where they stay
    /// when a plugin moves the commands.
    pub fn menus(&self) -> &[String] {
        &self.menus
    }

    /// What `command` is called in its menu now: its id when nothing says
    /// it, `None` when its title says it is not in the menu now. A title
    /// that fails gives way to the one said before it. Without `data` yet,
    /// one that is a function is not there.
    pub fn title(&self, command: &Command, data: Option<&Rc<Value>>) -> Option<String> {
        if let Some(data) = data {
            self.data.set(data);
        }
        self.watch.allow(self.watch.budget.get());
        let ctx = data.map(|_| &self.ctx);
        let said = self
            .registry
            .get::<Function>("title")
            .and_then(|f| f.call::<(bool, Option<String>)>((command.id.as_str(), ctx)));
        match said {
            Ok((true, title)) => title,
            Ok((false, _)) => Some(command.id.clone()),
            Err(e) => {
                let what = format!("command {}", command.id);
                self.watch.failed(&command.plugin, &what, &e.to_string());
                Some(command.id.clone())
            }
        }
    }

    /// What the toast of `notice` says: its title and its detail (`""`:
    /// none), from `ToastText`. An implementation that fails, or gives no
    /// title, gives way to the one before it; `None` when also the built-in
    /// one failed.
    pub fn toast_text(&self, notice: &Notice, data: &Rc<Value>) -> Option<(String, String)> {
        let about = serde_json::to_value(notice).expect("a notice serializes");
        self.words("ToastText", &about, data)
    }

    /// The window's title, from `WindowTitle`, as [`Self::toast_text`].
    pub fn window_title(&self, data: &Rc<Value>) -> Option<String> {
        self.words("WindowTitle", &Value::Null, data)
            .map(|(title, _)| title)
    }

    /// Whether the session list has no room beside the session in a window
    /// `width` points wide, from `Compact` (`$.view.compact`).
    pub fn compact(&self, width: f32, data: &Rc<Value>) -> bool {
        self.decides("Compact", width, data)
    }

    /// Whether a session column `width` points wide (at the default text
    /// size) is narrow, from `Narrow` (`$.view.narrow`).
    pub fn narrow(&self, width: f32, data: &Rc<Value>) -> bool {
        self.decides("Narrow", width, data)
    }

    /// What `component`, one that returns a boolean, decides for `width`.
    /// One that fails gives way to the one before it; false when also the
    /// built-in one failed.
    fn decides(&self, component: &str, width: f32, data: &Rc<Value>) -> bool {
        self.data.set(data);
        self.watch.allow(self.watch.budget.get());
        let said = self
            .given(Given::Data(&Value::from(width)))
            .and_then(|width| {
                let decide = self.registry.get::<Function>("decides")?;
                decide.call::<bool>((component, width, &self.ctx))
            });
        said.unwrap_or_else(|e| {
            self.watch.failed(BUILTIN, component, &e.to_string());
            false
        })
    }

    /// What `component`, one that returns a text, says of `about`, and the
    /// detail (`""`: none).
    pub fn words(
        &self,
        component: &str,
        about: &Value,
        data: &Rc<Value>,
    ) -> Option<(String, String)> {
        self.data.set(data);
        self.watch.allow(self.watch.budget.get());
        let said = self.given(Given::Data(about)).and_then(|about| {
            let say = self.registry.get::<Function>("words")?;
            say.call::<(Option<String>, Option<String>)>((component, about, &self.ctx))
        });
        match said {
            Ok((text, detail)) => Some((text?, detail.unwrap_or_default())),
            Err(e) => {
                self.watch.failed(BUILTIN, component, &e.to_string());
                None
            }
        }
    }

    /// The ids of the commands with a check mark in their menu.
    pub fn checked(&self, data: &Rc<Value>) -> Vec<String> {
        self.commands
            .iter()
            .filter(|c| c.checked.as_ref().is_some_and(|f| self.ask(c, f, data)))
            .map(|c| c.id.clone())
            .collect()
    }

    /// Lets go of the data until the next draw.
    pub fn release_data(&self) {
        self.data.set(&self.none);
    }

    fn ask(&self, command: &Command, f: &Function, data: &Rc<Value>) -> bool {
        self.data.set(data);
        self.watch.allow(self.watch.budget.get());
        match f.call::<LuaValue>(&self.ctx) {
            Ok(v) => !matches!(v, LuaValue::Nil | LuaValue::Boolean(false)),
            Err(e) => {
                self.watch.failed(
                    &command.plugin,
                    &format!("command {}", command.id),
                    &e.to_string(),
                );
                false
            }
        }
    }

    /// Whether a plugin that runs may read `$.all_sessions`: it names it, it
    /// did, or it says which sessions the list shows.
    pub fn needs_all_sessions(&self) -> bool {
        self.data.all_read.get()
            || self.plugins.borrow().iter().any(|p| p.names(ALL_SESSIONS))
            || self.judges()
    }

    /// Whether a plugin needs the sessions that ended lately in
    /// `$.all_sessions` now (`ui.keep_ended`), whatever the filter shows.
    pub fn needs_ended_sessions(&self, data: &Rc<Value>) -> bool {
        self.data.set(data);
        self.watch.allow(self.watch.budget.get());
        self.registry
            .get::<Function>("keeps_ended")
            .and_then(|f| f.call::<bool>(&self.ctx))
            .unwrap_or(false)
    }

    /// Whether a plugin says which sessions the list shows, and how.
    pub fn judges(&self) -> bool {
        // The time of what ran last may be over.
        self.watch.allow(self.watch.budget.get());
        self.registry
            .get::<Function>("judges")
            .and_then(|f| f.call::<bool>(()))
            .unwrap_or(false)
    }

    /// What the plugins say of the sessions of the list; `None` when none
    /// says anything. Only sessions of which something read has changed are
    /// judged again, and only the rows that `changes` names are looked at,
    /// unless something else the plugins read changed. The same `Rc` as
    /// before when they say the same.
    pub fn judge(&self, data: &Rc<Value>, changes: RowChanges) -> Option<Rc<ListRules>> {
        let mut judging = self.judged.borrow_mut();
        if !self.judges() {
            *judging = Judging::default();
            return None;
        }
        self.data.set(data);
        let judge = self.registry.get::<Function>("judge").ok()?;
        let list = data[ALL_SESSIONS].as_array().map_or(&[][..], Vec::as_slice);
        let Judging {
            rows,
            shared,
            rules,
        } = &mut *judging;
        // The rows that went, and where they were.
        let mut old: HashMap<(String, String), (usize, Box<Judged>)> = HashMap::new();
        let mut keep = |at: usize, row: Row| {
            if let Row::Judged(j) = row {
                old.insert((j.host.clone(), j.id.clone()), (at, j));
            }
        };
        let mut new_rows = false;
        // Every row that stays is where it was.
        let mut in_place = rules.is_some();
        let splices = match changes {
            RowChanges::Splices(all) if rules.is_some() => Some(all),
            _ => None,
        };
        let followed = splices.is_some_and(|all| {
            for (start, went, came) in all {
                if start + went > rows.len() {
                    return false;
                }
                new_rows |= came > 0;
                in_place &= went == came;
                let new = std::iter::repeat_with(|| Row::New).take(came);
                for (i, row) in rows.splice(start..start + went, new).enumerate() {
                    keep(start + i, row);
                }
            }
            rows.len() == list.len()
        });
        if !followed {
            (new_rows, in_place) = (true, false);
            for (i, row) in rows.drain(..).enumerate() {
                keep(i, row);
            }
            rows.extend(list.iter().map(|_| Row::New));
        }
        let mut same = in_place;
        // The sessions known take their new rows first: others may have
        // read them.
        if new_rows {
            for (i, (row, s)) in rows.iter_mut().zip(list).enumerate() {
                if !matches!(row, Row::New) {
                    continue;
                }
                let (Some(host), Some(id)) = (s["host"].as_str(), s["id"].as_str()) else {
                    *row = Row::Other;
                    continue;
                };
                match old.remove(&(host.to_owned(), id.to_owned())) {
                    Some((at, j)) => {
                        same &= at == i;
                        if *j.source.value.borrow().as_ref() != *s {
                            j.source.set(&Rc::new(s.clone()));
                        }
                        *row = Row::Judged(j);
                    }
                    None => same = false,
                }
            }
        }
        let mut stale = false;
        shared.retain(|_, s| {
            if Rc::strong_count(s) == 1 {
                return false;
            }
            let unchanged = s.read.unchanged();
            s.changed.set(!unchanged);
            stale |= !unchanged;
            unchanged
        });
        if new_rows || stale {
            for (row, s) in rows.iter_mut().zip(list) {
                let known = match row {
                    Row::Other => continue,
                    Row::Judged(j) if j.unchanged() => continue,
                    Row::Judged(j) => Some((j.source.clone(), &j.verdict)),
                    Row::New => None,
                };
                let text = |k: &str| s[k].as_str().unwrap_or_default().to_owned();
                let (host, id) = (text("host"), text("id"));
                let source = match &known {
                    Some((source, _)) => source.clone(),
                    None => Source::new("item", Rc::new(s.clone())),
                };
                let (verdict, reads) = self.judge_one(&judge, &source, &format!("{host}/{id}"));
                same &= known.is_some_and(|(_, before)| *before == verdict);
                let (reads, others): (Vec<_>, Vec<_>) =
                    reads.into_iter().partition(|r| r.is_of(&source));
                let mut of: Vec<Rc<Shared>> = Vec::new();
                for read in others {
                    // The first one read stays: when it changed since, those
                    // judged before are judged again.
                    let one = shared.entry(read.key()).or_insert_with(|| {
                        Rc::new(Shared {
                            read,
                            changed: Cell::new(false),
                        })
                    });
                    if !of.iter().any(|o| Rc::ptr_eq(o, one)) {
                        of.push(one.clone());
                    }
                }
                *row = Row::Judged(Box::new(Judged {
                    host,
                    id,
                    source,
                    reads,
                    shared: of,
                    verdict,
                }));
            }
        }
        if same && let Some(rules) = rules {
            return Some(rules.clone());
        }
        let all: Vec<(String, String, Verdict)> = rows
            .iter()
            .filter_map(|row| match row {
                Row::Judged(j) => Some((j.host.clone(), j.id.clone(), j.verdict.clone())),
                _ => None,
            })
            .collect();
        let new = list_rules(all);
        if let Some(rules) = rules.as_ref().filter(|r| ***r == new) {
            return Some(rules.clone());
        }
        let new = Rc::new(new);
        *rules = Some(new.clone());
        Some(new)
    }

    /// The groups of sessions that the component `SessionGroups` names;
    /// asked again when something it read changed. The same `Rc` as before
    /// when it says the same.
    pub fn session_groups(&self, data: &Rc<Value>) -> Rc<Vec<ListGroup>> {
        self.data.set(data);
        let before = self.groups.borrow_mut().take();
        if let Some((reads, groups)) = &before
            && reads.iter().all(Read::unchanged)
        {
            let groups = groups.clone();
            *self.groups.borrow_mut() = before;
            return groups;
        }
        let name = "SessionGroups";
        let ask = |level: Option<usize>| -> Result<Vec<ListGroup>, String> {
            self.watch.allow(self.watch.budget.get());
            let (_, plugin, value) = self
                .draw
                .call::<(usize, String, LuaValue)>((name, level, LuaValue::Nil, &self.ctx))
                .map_err(|e| e.to_string())?;
            plain(&value, 0)
                .and_then(|v| session_groups(&v))
                .inspect_err(|e| self.watch.failed(&plugin, name, e))
        };
        *self.recorder.key.borrow_mut() = Some(name.to_owned());
        // A wrong value gives way to the built-in one, as an error does.
        let said = ask(None).or_else(|_| ask(Some(0)));
        *self.recorder.key.borrow_mut() = None;
        let reads = std::mem::take(&mut *self.recorder.reads.borrow_mut());
        let before = before.map(|(_, groups)| groups);
        let groups = match (said, before) {
            (Ok(new), Some(old)) if *old == new => old,
            (Ok(new), _) => Rc::new(new),
            (Err(_), old) => old.unwrap_or_default(),
        };
        *self.groups.borrow_mut() = Some((reads, groups.clone()));
        groups
    }

    fn judge_one(&self, judge: &Function, source: &Rc<Source>, key: &str) -> (Verdict, Vec<Read>) {
        let mut stats = self.stats.get();
        stats.judged += 1;
        self.stats.set(stats);
        type Said = (LuaValue, LuaValue, Option<String>, Option<String>, LuaValue);
        self.watch.allow(self.watch.budget.get());
        *self.recorder.key.borrow_mut() = Some(format!("session {key}"));
        let said = self
            .lua
            .create_userdata(Proxy {
                source: source.clone(),
                path: Vec::new(),
                recorder: self.recorder.clone(),
            })
            .and_then(|s| judge.call::<Said>((s, &self.ctx)));
        *self.recorder.key.borrow_mut() = None;
        let reads = std::mem::take(&mut *self.recorder.reads.borrow_mut());
        let verdict = said
            .map_err(|e| e.to_string())
            .and_then(|(shown, order, id, title, at)| {
                Ok(Verdict {
                    shown: !matches!(shown, LuaValue::Nil | LuaValue::Boolean(false)),
                    order: plain(&order, 0)?,
                    group: match (id, title) {
                        (Some(id), Some(title)) => Some((id, title, plain(&at, 0)?)),
                        _ => None,
                    },
                })
            })
            .unwrap_or_else(|e| {
                self.watch.failed("the session list", key, &e);
                // Not hidden by a mistake.
                Verdict {
                    shown: true,
                    ..Verdict::default()
                }
            });
        (verdict, reads)
    }

    /// When [`Self::tick`] has a timer to run next.
    pub fn next_timer(&self) -> Option<Instant> {
        self.timers.borrow().iter().map(|t| t.due).min()
    }

    /// Runs the timers that are due, and the watches of what changed in
    /// `data`.
    pub fn tick(&self, now: Instant, data: &Rc<Value>, input: &Value) -> Vec<Acts> {
        let mut out = Vec::new();
        if data.is_null() {
            return out;
        }
        self.data.set(data);
        let due: Vec<(Function, String)> = self
            .timers
            .borrow_mut()
            .iter_mut()
            .filter(|t| t.due <= now)
            .map(|t| {
                t.due = now + t.every;
                (t.run.clone(), t.plugin.clone())
            })
            .collect();
        for (f, plugin) in due {
            out.push(self.start_handler(&f, plugin, input.clone(), ()));
        }
        let count = self.watchers.borrow().len();
        for i in 0..count {
            let (plugin, read, run) = {
                let all = self.watchers.borrow();
                let w = &all[i];
                if matches!(&w.last, Some((reads, _)) if reads.iter().all(Read::unchanged)) {
                    continue;
                }
                (w.plugin.clone(), w.read.clone(), w.run.clone())
            };
            self.watch.allow(self.watch.budget.get());
            *self.recorder.key.borrow_mut() = Some(format!("watch {i}"));
            self.data.all_missing.set(false);
            let value = read.call::<LuaValue>(&self.ctx);
            *self.recorder.key.borrow_mut() = None;
            let reads = std::mem::take(&mut *self.recorder.reads.borrow_mut());
            // What it says without them is no value to compare with: it is
            // asked again once they are there.
            if self.data.all_missing.get() {
                continue;
            }
            let value = value.unwrap_or_else(|e| {
                self.watch.failed(&plugin, "watch", &e.to_string());
                LuaValue::Nil
            });
            let before = self.watchers.borrow_mut()[i]
                .last
                .replace((reads, value.clone()));
            if let Some((_, before)) = before
                && !same_props(&before, &value)
            {
                out.push(self.start_handler(&run, plugin, input.clone(), (value, before)));
            }
        }
        out
    }

    /// Goes on with the handler that waited for job `id`.
    pub fn finish(
        &self,
        id: u64,
        reply: Result<Reply, String>,
        data: &Rc<Value>,
        input: Value,
    ) -> Acts {
        let Some((thread, plugin)) = self.waiting.borrow_mut().remove(&id) else {
            return Acts::default();
        };
        self.data.set(data);
        let args = match reply {
            Ok(r) => r.into_lua(&self.lua).map(|v| (true, v)),
            Err(e) => self
                .lua
                .create_string(e)
                .map(|e| (false, LuaValue::String(e))),
        };
        match args.and_then(|a| a.into_lua_multi(&self.lua)) {
            Ok(args) => self.resume(thread, plugin, input, args),
            Err(e) => {
                self.handler_failed(plugin, &e);
                Acts::default()
            }
        }
    }

    /// Writes the values of `ui.saved` that changed.
    pub fn save(&self) {
        for (plugin, message) in self.saved.write() {
            self.watch.report(Problem {
                plugin,
                what: Some("ui.saved".into()),
                message,
            });
        }
    }

    fn handler_failed(&self, plugin: String, e: &mlua::Error) {
        self.watch.report(Problem {
            plugin,
            what: Some("handler".into()),
            message: e.to_string(),
        });
    }

    /// Calls `f(app, ...)` as a coroutine, up to where it waits.
    fn start_handler(
        &self,
        f: &Function,
        plugin: String,
        input: Value,
        args: impl IntoLuaMulti,
    ) -> Acts {
        let start = || -> mlua::Result<(Thread, MultiValue)> {
            let mut all = args.into_lua_multi(&self.lua)?;
            all.push_front(LuaValue::Table(self.app.clone()));
            Ok((self.lua.create_thread(f.clone())?, all))
        };
        match start() {
            Ok((thread, args)) => self.resume(thread, plugin, input, args),
            Err(e) => {
                self.handler_failed(plugin, &e);
                Acts::default()
            }
        }
    }

    fn resume(&self, thread: Thread, plugin: String, input: Value, args: MultiValue) -> Acts {
        self.watch.allow(self.watch.load_budget.get());
        *self.input.borrow_mut() = input;
        *self.asked.borrow_mut() = None;
        let result = thread.resume::<MultiValue>(args);
        let mut acts = std::mem::take(&mut *self.acts.borrow_mut());
        let asked = self.asked.borrow_mut().take();
        if let Err(e) = result {
            self.handler_failed(plugin, &e);
            return Acts::default();
        }
        if thread.is_resumable() {
            let Some(request) = asked else {
                let e =
                    mlua::Error::runtime("a handler can only wait with app.exec, app.sleep, ...");
                self.handler_failed(plugin, &e);
                return acts;
            };
            let id = self.next_job.get();
            self.next_job.set(id + 1);
            self.waiting.borrow_mut().insert(id, (thread, plugin));
            acts.job = Some(Job { id, request });
        }
        acts
    }

    fn load_plugin(&self, p: &Plugin) -> Result<(), String> {
        self.watch.allow(self.watch.load_budget.get());
        let load = || -> mlua::Result<Option<String>> {
            let own = p.clone();
            let main = self
                .lua
                .create_function(move |lua, api: Table| own.run(lua, api))?;
            self.registry
                .get::<Function>("load")?
                .call((p.name.as_str(), main))
        };
        match load() {
            Ok(None) => Ok(()),
            Ok(Some(e)) => Err(e),
            Err(e) => Err(e.to_string()),
        }
    }

    fn start(saved: Rc<Saved>) -> mlua::Result<Self> {
        let lua = Lua::new();
        lua.set_memory_limit(MEMORY_LIMIT)?;
        let watch = Rc::new(Watch {
            deadline: Cell::new(Instant::now() + LOAD_BUDGET),
            budget: Cell::new(BUDGET),
            load_budget: Cell::new(LOAD_BUDGET),
            graces: Cell::new(GRACES),
            problems: RefCell::default(),
            slow: RefCell::default(),
            failures: Cell::default(),
        });
        let globals = lua.globals();
        for name in NODES {
            globals.set(
                *name,
                lua.create_function(move |_, t: Table| {
                    t.raw_set("type", *name)?;
                    Ok(t)
                })?,
            )?;
        }
        // `lines(s, max, tail)`: the first (last) `max` lines of `s`, without
        // its final line breaks, and how many it has.
        globals.set(
            "lines",
            lua.create_function(|lua, (s, max, tail): (mlua::LuaString, usize, bool)| {
                let bytes = s.as_bytes();
                let end = bytes
                    .iter()
                    .rposition(|b| !matches!(b, b'\n' | b'\r'))
                    .map_or(0, |i| i + 1);
                let body = &bytes[..end];
                let out = lua.create_table()?;
                if end == 0 {
                    return Ok((out, 0));
                }
                let total = body.iter().filter(|b| **b == b'\n').count() + 1;
                let skip = if tail { total.saturating_sub(max) } else { 0 };
                for l in body.split(|b| *b == b'\n').skip(skip).take(max) {
                    out.raw_push(lua.create_string(l.strip_suffix(b"\r").unwrap_or(l))?)?;
                }
                Ok((out, total))
            })?,
        )?;
        // `px(n)`: a length that does not follow the text size.
        globals.set(
            "px",
            lua.create_function(|lua, n: f32| {
                let t = lua.create_table()?;
                t.raw_set("px", n)?;
                Ok(t)
            })?,
        )?;
        let until = watch.clone();
        lua.set_interrupt(move |_| {
            let now = Instant::now();
            if now > until.deadline.get() {
                if let Some(left) = until.graces.get().checked_sub(1) {
                    until.graces.set(left);
                    until.deadline.set(now + GRACE);
                }
                return Err(mlua::Error::runtime(format!("it {TOO_LONG}")));
            }
            Ok(VmState::Continue)
        });
        let host = lua.create_table()?;
        let failed = watch.clone();
        host.set(
            "failed",
            lua.create_function(
                move |lua, (plugin, what, message): (String, String, String)| {
                    // Luau does not collect by itself when memory runs out.
                    if message.contains("not enough memory") {
                        lua.gc_collect()?;
                    }
                    failed.failed(&plugin, &what, &message);
                    failed.allow(failed.budget.get());
                    Ok(())
                },
            )?,
        )?;
        let acts: Rc<RefCell<Acts>> = Rc::default();
        let queue = acts.clone();
        host.set(
            "act",
            lua.create_function(move |_, (name, args): (String, Option<Table>)| {
                let mut raw = match args {
                    Some(t) if name == DOWNLOAD => {
                        let mut raw = Map::new();
                        for p in t.pairs::<String, LuaValue>() {
                            let (k, v) = p?;
                            let json = match image_arg(&k, &v) {
                                Some(json) => json,
                                None => plain(&v, 0).map_err(mlua::Error::runtime)?,
                            };
                            raw.insert(k, json);
                        }
                        Value::Object(raw)
                    }
                    Some(t) => plain(&LuaValue::Table(t), 0).map_err(mlua::Error::runtime)?,
                    None => Value::Null,
                };
                if !raw.is_object() {
                    raw = Value::Object(Map::new());
                }
                raw["name"] = Value::String(name);
                let mut queue = queue.borrow_mut();
                let prop = ActionProp::parse(raw);
                if let Some(why) = prop.invalid_reason() {
                    return Err(mlua::Error::runtime(why));
                }
                queue.actions.push(prop);
                Ok(())
            })?,
        )?;
        // `ui.has` of data: a condition of a plugin.
        host.set(
            "truthy",
            lua.create_function(|_, v: mlua::AnyUserData| {
                let p = v.borrow::<Proxy>()?;
                let list = walk(&p.source.value.borrow(), &p.path).is_array();
                Ok(!list || p.read_len() > 0)
            })?,
        )?;
        // `image(v, shown)`: `v` to show in the place of `shown`, a value of
        // its own for each time it opens; `shown` when it is that image.
        host.set(
            "image",
            lua.create_function(|lua, (v, shown): (LuaValue, LuaValue)| {
                let picture = |v: &LuaValue| match v {
                    LuaValue::UserData(u) => u.borrow::<Picture>().ok().map(|p| p.clone()),
                    _ => None,
                };
                let Some(new) = picture(&v) else {
                    return Err(mlua::Error::runtime(format!(
                        "open_image takes an image that `images` gave, not {}",
                        v.type_name()
                    )));
                };
                if picture(&shown).as_ref() == Some(&new) {
                    return Ok(shown);
                }
                Ok(LuaValue::UserData(lua.create_userdata(new)?))
            })?,
        )?;
        let input: Rc<RefCell<Value>> = Rc::default();
        let fields = input.clone();
        host.set(
            "input",
            lua.create_function(move |_, id: String| {
                Ok(fields.borrow()[&id].as_str().map(str::to_owned))
            })?,
        )?;
        let recorder: Rc<Recorder> = Rc::default();
        let data = Source::new("$", Rc::new(Value::Null));
        let fields = Source::new("$.input", Rc::new(Value::Null));
        let ctx = lua.create_table()?;
        for (name, source, path) in [
            ("data", &data, None),
            ("view", &data, Some("view")),
            ("actions", &data, Some("actions")),
            ("input", &fields, None),
        ] {
            ctx.set(
                name,
                Proxy {
                    source: source.clone(),
                    path: path.map(|k| Seg::Key(k.into())).into_iter().collect(),
                    recorder: recorder.clone(),
                },
            )?;
        }
        for name in ["data", "view", "actions"] {
            host.set(name, ctx.get::<LuaValue>(name)?)?;
        }
        let asked: Rc<RefCell<Option<Request>>> = Rc::default();
        let (ask, drawing) = (asked.clone(), recorder.clone());
        host.set(
            "ask",
            lua.create_function(move |_, (kind, args): (String, Table)| {
                if drawing.key.borrow().is_some() {
                    return Err(mlua::Error::runtime("wait in a handler, not while drawing"));
                }
                *ask.borrow_mut() = Some(Request::parse(&kind, &args)?);
                Ok(())
            })?,
        )?;
        host.set(
            "encode",
            lua.create_function(|lua, v: LuaValue| {
                let v = plain(&v, 0).map_err(mlua::Error::runtime)?;
                lua.create_string(v.to_string())
            })?,
        )?;
        host.set(
            "decode",
            lua.create_function(|lua, s: mlua::LuaString| {
                let v: Value =
                    serde_json::from_slice(&s.as_bytes()).map_err(mlua::Error::external)?;
                to_lua(lua, &v)
            })?,
        )?;
        let limits = watch.clone();
        host.set(
            "limits",
            lua.create_function(move |lua, t: Table| {
                let time = |k: &str| -> mlua::Result<Option<Duration>> {
                    t.get::<Option<f64>>(k)?
                        .map(|ms| jobs::duration(ms / 1000.))
                        .transpose()
                };
                if let Some(d) = time("draw")? {
                    limits.budget.set(limits.budget.get().max(d));
                }
                if let Some(d) = time("load")? {
                    limits.load_budget.set(limits.load_budget.get().max(d));
                    limits.allow(limits.load_budget.get());
                }
                if let Some(mb) = t.get::<Option<usize>>("memory")? {
                    lua.set_memory_limit(mb.saturating_mul(1 << 20).max(MEMORY_LIMIT))?;
                }
                Ok(())
            })?,
        )?;
        let (states, store) = (recorder.clone(), saved.clone());
        host.set(
            "cell",
            lua.create_function(
                move |lua, (plugin, name, first, keep): (String, String, LuaValue, bool)| {
                    let kept = if keep {
                        store.get(&plugin, &name)
                    } else {
                        None
                    };
                    let first = match kept {
                        Some(v) => to_lua(lua, &v)?,
                        None => first,
                    };
                    let id = (format!("plugin {plugin} {keep}"), name.clone());
                    let mut all = states.states.borrow_mut();
                    let cell = all.entry(id).or_insert_with(|| {
                        Rc::new(StateCell {
                            value: RefCell::new(first),
                            version: Cell::new(0),
                        })
                    });
                    let out = lua.create_table()?;
                    let (read, from) = (states.clone(), cell.clone());
                    out.set(
                        "get",
                        lua.create_function(move |_, ()| {
                            read.push(|| Read::State(from.clone(), from.version.get()));
                            Ok(from.value.borrow().clone())
                        })?,
                    )?;
                    let (to, drawing, store) = (cell.clone(), states.clone(), store.clone());
                    out.set(
                        "set",
                        lua.create_function(move |_, v: LuaValue| {
                            if keep {
                                let json = plain(&v, 0).map_err(mlua::Error::runtime)?;
                                if drawing.key.borrow().is_none() {
                                    store
                                        .set(&plugin, &name, json)
                                        .map_err(mlua::Error::runtime)?;
                                }
                            }
                            set_cell(&drawing, &to, v)
                        })?,
                    )?;
                    Ok(out)
                },
            )?,
        )?;
        let states = recorder.clone();
        ctx.set(
            "state",
            lua.create_function(move |lua, (name, first): (String, LuaValue)| {
                let Some(key) = states.key.borrow().clone() else {
                    return Err(mlua::Error::runtime("ctx.state is for drawing"));
                };
                let cell = states
                    .states
                    .borrow_mut()
                    .entry((key, name))
                    .or_insert_with(|| {
                        Rc::new(StateCell {
                            value: RefCell::new(first),
                            version: Cell::new(0),
                        })
                    })
                    .clone();
                let value = cell.value.borrow().clone();
                states.push(|| Read::State(cell.clone(), cell.version.get()));
                let drawing = states.clone();
                let set =
                    lua.create_function(move |_, v: LuaValue| set_cell(&drawing, &cell, v))?;
                Ok((value, set))
            })?,
        )?;
        ctx.set_readonly(true);
        // `component("Name", props, key)`
        globals.set(
            COMPONENT,
            lua.create_function(
                |lua, (name, props, key): (String, LuaValue, Option<String>)| {
                    let t = lua.create_table()?;
                    t.raw_set("type", COMPONENT)?;
                    t.raw_set("key", key)?;
                    t.raw_set("name", name)?;
                    t.raw_set("props", props)?;
                    Ok(t)
                },
            )?,
        )?;
        lua.sandbox(true)?;
        let registry: Table = lua
            .load(REGISTRY)
            .set_name("=plugins.luau")
            .eval::<Function>()?
            .call(host)?;
        let app = registry.get("app")?;
        Ok(Self {
            draw: registry.get("draw")?,
            registry,
            lua,
            watch,
            plugins: RefCell::default(),
            cache: RefCell::default(),
            stats: Cell::default(),
            recorder,
            data,
            fields,
            ctx,
            app,
            handlers: RefCell::default(),
            next_handler: Cell::new(0),
            acts,
            input,
            none: Rc::default(),
            saved,
            commands: Rc::default(),
            menus: Vec::new(),
            theme: Rc::default(),
            watchers: RefCell::default(),
            timers: RefCell::default(),
            waiting: RefCell::default(),
            judged: RefCell::default(),
            groups: RefCell::default(),
            next_job: Cell::new(0),
            asked,
        })
    }

    pub fn stats(&self) -> Stats {
        self.stats.get()
    }

    /// What is wrong now: plugins that did not load, and the latest
    /// failure of each part.
    pub fn problems(&self) -> Vec<Problem> {
        self.watch.problems.borrow().clone()
    }

    /// The names of the plugins that run.
    pub fn running(&self) -> Vec<String> {
        self.plugins
            .borrow()
            .iter()
            .map(|p| p.name.clone())
            .collect()
    }

    /// Takes out the plugins that took too long [`SLOW_LIMIT`] times in a
    /// row. `slow`: one did in the draw that ended.
    fn take_out_slow(&self, slow: bool) {
        let mut counts = self.watch.slow.borrow_mut();
        if !slow {
            counts.clear();
            return;
        }
        let out: HashSet<String> = counts
            .iter()
            .filter(|(p, n)| **n >= SLOW_LIMIT && *p != BUILTIN)
            .map(|(p, _)| p.clone())
            .collect();
        for p in &out {
            counts.remove(p);
            let removed = self
                .registry
                .get::<Function>("remove")
                .and_then(|f| f.call::<()>(p.as_str()));
            self.watch.report(Problem {
                plugin: p.clone(),
                what: None,
                message: match removed {
                    Ok(()) => format!("off until it is saved again: it {TOO_LONG} too often"),
                    Err(e) => e.to_string(),
                },
            });
        }
        if !out.is_empty() {
            self.plugins.borrow_mut().retain(|p| !out.contains(&p.name));
            self.watchers
                .borrow_mut()
                .retain(|w| !out.contains(&w.plugin));
            self.timers
                .borrow_mut()
                .retain(|t| !out.contains(&t.plugin));
            let old = std::mem::take(&mut *self.cache.borrow_mut());
            old.into_iter().for_each(|g| self.forget(g));
        }
    }

    /// Drops the handlers of results no longer kept.
    fn forget(&self, old: impl IntoIterator<Item = (String, Cached)>) {
        let mut handlers = self.handlers.borrow_mut();
        for id in old.into_iter().flat_map(|(_, c)| c.handlers) {
            handlers.remove(&id);
        }
    }

    /// What the text fields say, for the draws that follow.
    pub fn set_input(&self, input: &Rc<Value>) {
        self.fields.set(input);
    }

    /// The tree of `component` for an item, with those of the components in
    /// it, kept under `key` until a value it read changes. `None` when there
    /// is no such component, or also the built-in one failed. `data` is `$`.
    pub fn draw(
        &self,
        component: &str,
        key: &str,
        item: &Rc<Value>,
        data: &Rc<Value>,
    ) -> Option<Rc<Node>> {
        self.data.set(data);
        self.tree(component, key, Props::Item(item), 0)
    }

    /// The entries of the menu that `component` gives for `about`; none when
    /// it gives nothing, or also the built-in one failed. `about` is its
    /// props; an image is its `props.image`.
    pub fn menu<'a>(
        &self,
        component: &str,
        about: impl Into<Given<'a>>,
        data: &Rc<Value>,
    ) -> Vec<MenuEntry> {
        self.data.set(data);
        // Each thing its own: a handler may read what it is about later.
        let drawn = match about.into() {
            Given::Data(about) => {
                let key = format!("menu {component} {about}");
                let about = Rc::new(about.clone());
                self.draw_one(component, &key, Props::Item(&about), Gives::Entries)
            }
            Given::Picture(p) => {
                let props = || {
                    let t = self.lua.create_table()?;
                    t.set("image", self.image(p)?)?;
                    Ok::<_, mlua::Error>(LuaValue::Table(t))
                };
                let props = match props() {
                    Ok(props) => props,
                    Err(e) => {
                        self.watch.failed(BUILTIN, component, &e.to_string());
                        return Vec::new();
                    }
                };
                let slot = Slot {
                    key: format!("menu {component} {p:?}"),
                    name: component.to_owned(),
                    props,
                };
                self.draw_one(component, &slot.key, Props::Slot(&slot), Gives::Entries)
            }
        };
        match drawn.as_ref().map(|(node, _)| &node.kind) {
            Some(NodeKind::MenuButton(p)) => p.items.clone(),
            _ => Vec::new(),
        }
    }

    fn tree(&self, component: &str, key: &str, props: Props<'_>, depth: usize) -> Option<Rc<Node>> {
        let (node, slots) = self.draw_one(component, key, props, Gives::Node)?;
        if slots.is_empty() {
            return Some(node);
        }
        let parts: Vec<Rc<Node>> = slots
            .iter()
            .map(|slot| {
                let key = format!("{key}/{}", slot.key);
                let part = (depth < MAX_DEPTH)
                    .then(|| self.tree(&slot.name, &key, Props::Slot(slot), depth + 1));
                part.flatten().unwrap_or_else(|| {
                    Rc::new(Node {
                        kind: NodeKind::Failed(slot.name.clone()),
                        ..nothing()
                    })
                })
            })
            .collect();
        let mut cache = self.cache.borrow_mut();
        let cached = cache[0].get_mut(key);
        if let Some((whole, of)) = cached.as_ref().and_then(|c| c.whole.as_ref())
            && of.len() == parts.len()
            && of.iter().zip(&parts).all(|(a, b)| Rc::ptr_eq(a, b))
        {
            return Some(whole.clone());
        }
        let mut whole = (*node).clone();
        place(&mut whole, &parts);
        let whole = Rc::new(whole);
        if let Some(c) = cached {
            c.whole = Some((whole.clone(), parts));
        }
        Some(whole)
    }

    /// The tree of one component, and the components in it.
    fn draw_one(
        &self,
        component: &str,
        key: &str,
        props: Props<'_>,
        gives: Gives,
    ) -> Option<(Rc<Node>, Rc<Vec<Slot>>)> {
        let mut stats = self.stats.get();
        let old = {
            let mut cache = self.cache.borrow_mut();
            let [new, old] = &mut *cache;
            if !new.contains_key(key)
                && let Some(c) = old.remove(key)
            {
                new.insert(key.to_owned(), c);
            }
            if let Some(c) = new.get(key) {
                let same = match (&props, &c.source) {
                    (Props::Item(item), Some(source)) => {
                        source.set(item);
                        true
                    }
                    (Props::Slot(slot), None) => same_props(&slot.props, &c.props),
                    _ => false,
                };
                if same && c.reads.iter().all(Read::unchanged) {
                    stats.hits += 1;
                    self.stats.set(stats);
                    return c.node.clone().map(|node| (node, c.slots.clone()));
                }
            }
            new.get(key).and_then(|c| c.source.clone())
        };
        let start = Instant::now();
        let (source, given) = match props {
            Props::Slot(slot) => (None, slot.props.clone()),
            Props::Item(item) => {
                // The same source, so the props its components kept are the
                // same too.
                let source = old.unwrap_or_else(|| Source::new("item", item.clone()));
                let proxy = self.lua.create_userdata(Proxy {
                    source: source.clone(),
                    path: Vec::new(),
                    recorder: self.recorder.clone(),
                });
                (Some(source), LuaValue::UserData(proxy.ok()?))
            }
        };
        *self.recorder.key.borrow_mut() = Some(key.to_owned());
        let result = self.run(component, &given, gives);
        *self.recorder.key.borrow_mut() = None;
        let reads = std::mem::take(&mut *self.recorder.reads.borrow_mut());
        stats.runs += 1;
        stats.run_time += start.elapsed();
        let failures = self.watch.failures.replace(0);
        stats.failures += failures;
        self.stats.set(stats);
        let slow = !self.watch.slow.borrow().is_empty();
        if slow {
            self.take_out_slow(failures > 0);
        }
        let (node, built) = match result {
            Some((node, built)) => (Some(Rc::new(node)), built),
            None => (None, Built::default()),
        };
        let mut ids = Vec::new();
        for (i, f) in built.handlers.into_iter().enumerate() {
            let id = built.first_handler + i as u64;
            self.handlers.borrow_mut().insert(id, f);
            ids.push(id);
            self.next_handler.set(id + 1);
        }
        let kept = Cached {
            reads,
            node,
            whole: None,
            slots: Rc::new(built.slots),
            source,
            props: given,
            handlers: ids,
        };
        let drawn = kept.node.clone().map(|node| (node, kept.slots.clone()));
        let mut cache = self.cache.borrow_mut();
        if cache[0].len() >= CACHE_LIMIT {
            let new = std::mem::take(&mut cache[0]);
            self.forget(std::mem::replace(&mut cache[1], new));
        }
        let before = cache[0].insert(key.to_owned(), kept);
        self.forget(before.map(|c| (String::new(), c)));
        drawn
    }

    /// Runs the function of a plugin that a node has as its action. Returns
    /// the actions it asks for. Nothing runs when it fails, or its node is
    /// gone. `input` is `$.input`; `arg` is what it is about: the text of
    /// the field, the option chosen, the item dropped, the image clicked.
    pub fn press<'a>(
        &self,
        handler: u64,
        data: &Rc<Value>,
        input: Value,
        arg: impl Into<Given<'a>>,
    ) -> Acts {
        let Some(f) = self.handlers.borrow().get(&handler).cloned() else {
            return Acts::default();
        };
        self.data.set(data);
        let plugin = f.info().short_src.unwrap_or_default();
        match self.given(arg.into()) {
            Ok(arg) => self.start_handler(&f, plugin, input, arg),
            Err(e) => {
                self.handler_failed(plugin, &e);
                Acts::default()
            }
        }
    }

    /// Shows `picture` as `app.open_image` does.
    pub fn open_image(&self, picture: &Picture) {
        let open = || {
            let image = self.image(picture)?;
            let open: Function = self.app.get("open_image")?;
            open.call::<()>(image)
        };
        if let Err(e) = open() {
            self.handler_failed(BUILTIN.into(), &e);
        }
    }

    /// The value of `p`. Making it runs Lua code, which has time of its own:
    /// that of the call before may be over.
    fn image(&self, p: &Picture) -> mlua::Result<LuaValue> {
        self.watch.allow(self.watch.budget.get());
        Ok(LuaValue::UserData(self.lua.create_userdata(p.clone())?))
    }

    fn given(&self, v: Given<'_>) -> mlua::Result<LuaValue> {
        let v = match v {
            Given::Data(v) => v,
            Given::Picture(p) => {
                return self.image(p);
            }
        };
        let around = Proxy {
            source: Source::new("", Rc::new(Value::Array(vec![v.clone()]))),
            path: Vec::new(),
            recorder: self.recorder.clone(),
        };
        around.read(&self.lua, Seg::Index(0))
    }

    fn run(&self, component: &str, props: &LuaValue, gives: Gives) -> Option<(Node, Built)> {
        let call = |level: Option<usize>| -> mlua::Result<(usize, String, LuaValue)> {
            self.recorder.reads.borrow_mut().clear();
            self.watch.allow(self.watch.budget.get());
            self.draw.call((component, level, props, &self.ctx))
        };
        // Down the implementations while what they return is not a node, and
        // at last with nothing but the built-in ones.
        let mut level = None;
        loop {
            let (plugin, message) = match call(level) {
                Ok((used, plugin, out)) => {
                    let mut built = Built {
                        first_handler: self.next_handler.get(),
                        ..Built::default()
                    };
                    let tree = match gives {
                        Gives::Node => to_node(&out, &mut built, 0),
                        Gives::Entries => to_menu(&out, &mut built),
                    };
                    let node = tree.and_then(|tree| super::check::check_node(&tree));
                    match node {
                        Ok(node) => return Some((node, built)),
                        Err(e) => {
                            let next = if level == Some(0) {
                                None
                            } else {
                                Some(used - 1)
                            };
                            self.watch.failed(&plugin, component, &e);
                            level = Some(next?);
                            continue;
                        }
                    }
                }
                Err(e) => {
                    self.watch.allow(self.watch.budget.get());
                    let running = self
                        .registry
                        .get::<Function>("running")
                        .and_then(|f| f.call::<Option<String>>(()));
                    let plugin = running.ok().flatten();
                    (plugin.unwrap_or_else(|| BUILTIN.into()), e.to_string())
                }
            };
            let _ = self.lua.gc_collect();
            self.watch.failed(&plugin, component, &message);
            if level == Some(0) {
                return None;
            }
            level = Some(0);
        }
    }

    /// Bytes the Lua state uses.
    pub fn memory(&self) -> usize {
        self.lua.used_memory()
    }
}

/// A list; an empty table is also an empty object.
fn list(v: &Value) -> Option<&[Value]> {
    match v {
        Value::Null => Some(&[]),
        Value::Object(o) if o.is_empty() => Some(&[]),
        Value::Array(all) => Some(all),
        _ => None,
    }
}

/// What `SessionGroups` returned.
fn session_groups(v: &Value) -> Result<Vec<ListGroup>, String> {
    let all = list(v).ok_or("it returns a list of groups")?;
    let mut out: Vec<ListGroup> = Vec::with_capacity(all.len());
    for (i, g) in all.iter().enumerate() {
        let wrong = |what: &str| format!("group {}: {what}", i + 1);
        let id = g["id"].as_str().filter(|id| !id.is_empty());
        let id = id.ok_or_else(|| wrong("`id` is not a string"))?;
        if out.iter().any(|o| o.id == id) {
            return Err(wrong(&format!("there is one with the id `{id}` already")));
        }
        let flag = |k: &str| match &g[k] {
            Value::Null => Ok(None),
            Value::Bool(b) => Ok(Some(*b)),
            _ => Err(wrong(&format!("`{k}` is not true or false"))),
        };
        let sessions = list(&g["sessions"]).ok_or_else(|| wrong("`sessions` is not a list"))?;
        let sessions = sessions.iter().map(|s| {
            s.as_str()
                .and_then(|s| s.rsplit_once('/'))
                .filter(|(host, id)| !host.is_empty() && !id.is_empty())
                .map(|(host, id)| SessionRef::new(host, id))
                .ok_or_else(|| wrong(&format!("{s} is not a session's key, \"host/id\"")))
        });
        out.push(ListGroup {
            id: id.to_owned(),
            title: g["title"].as_str().unwrap_or(id).to_owned(),
            collapsed: flag("collapsed")?,
            sessions: sessions.collect::<Result<_, _>>()?,
            nested: flag("nested")?.unwrap_or_default(),
        });
    }
    Ok(out)
}

/// Changes a state, which only handlers may.
fn set_cell(recorder: &Recorder, cell: &StateCell, v: LuaValue) -> mlua::Result<()> {
    if recorder.key.borrow().is_some() {
        return Err(mlua::Error::runtime(
            "set state in a handler, not while drawing",
        ));
    }
    if !same_value(&cell.value.borrow(), &v) || matches!(v, LuaValue::Table(_)) {
        *cell.value.borrow_mut() = v;
        cell.version.set(cell.version.get() + 1);
    }
    Ok(())
}

/// JSON as Lua's own values; `null` is `nil`.
fn to_lua(lua: &Lua, v: &Value) -> mlua::Result<LuaValue> {
    Ok(match v {
        Value::Null => LuaValue::Nil,
        Value::Bool(b) => LuaValue::Boolean(*b),
        Value::Number(n) => LuaValue::Number(n.as_f64().unwrap_or(f64::NAN)),
        Value::String(s) => LuaValue::String(lua.create_string(s)?),
        Value::Array(a) => {
            let t = lua.create_table()?;
            for (i, v) in a.iter().enumerate() {
                t.raw_set(i + 1, to_lua(lua, v)?)?;
            }
            LuaValue::Table(t)
        }
        Value::Object(o) => {
            let t = lua.create_table()?;
            for (k, v) in o {
                t.raw_set(k.as_str(), to_lua(lua, v)?)?;
            }
            LuaValue::Table(t)
        }
    })
}

fn text_of(s: &mlua::LuaString) -> String {
    s.to_string_lossy()
}

/// A node that is not shown.
fn nothing() -> Node {
    Node {
        id: "nothing".into(),
        pointer: String::new(),
        visible: true,
        kind: NodeKind::Row(Default::default()),
        children: Vec::new(),
    }
}

/// Puts the trees of components in their places in `node`.
fn place(node: &mut Node, parts: &[Rc<Node>]) {
    if let NodeKind::Component(p) = &node.kind {
        let Some(part) = parts.get(p.slot) else {
            return;
        };
        let key = p.key.clone();
        *node = (**part).clone();
        if let Some(key) = key {
            prefix(node, &key);
        }
        return;
    }
    for c in &mut node.children {
        place(c, parts);
    }
}

fn prefix(node: &mut Node, key: &str) {
    node.id = format!("{key}-{}", node.id);
    for c in &mut node.children {
        prefix(c, key);
    }
}

/// A script's node table as a plugin's JSON. Its strings are marked as
fn to_node(v: &LuaValue, built: &mut Built, depth: usize) -> Result<Value, String> {
    if depth == 0 && matches!(v, LuaValue::Nil | LuaValue::Boolean(false)) {
        return Ok(serde_json::json!({
            "id": "nothing", "type": "row", "visible": false
        }));
    }
    let LuaValue::Table(t) = v else {
        return Err(format!(
            "a component must return a node, not {}",
            v.type_name()
        ));
    };
    if depth > MAX_DEPTH {
        return Err("nodes are nested too deep".into());
    }
    let kind: String = t
        .raw_get("type")
        .map_err(|_| "a node needs a type: use text { ... }, row { ... }, ...".to_owned())?;
    let mut out = Map::new();
    if kind == COMPONENT {
        let get = |k: &str| t.raw_get::<String>(k).map_err(|e| e.to_string());
        out.insert("type".into(), COMPONENT.into());
        let key = t
            .raw_get::<Option<String>>("key")
            .map_err(|e| e.to_string())?;
        let name = get("name")?;
        out.insert("id".into(), key.as_ref().unwrap_or(&name).clone().into());
        if let Some(key) = &key {
            out.insert("key".into(), key.clone().into());
        }
        out.insert("slot".into(), built.slots.len().into());
        built.slots.push(Slot {
            key: key.unwrap_or_else(|| name.clone()),
            name,
            props: t.raw_get("props").map_err(|e| e.to_string())?,
        });
        return Ok(Value::Object(out));
    }
    for pair in t.pairs::<String, LuaValue>() {
        let (k, v) = pair.map_err(|e| format!("{kind}: {e}"))?;
        let json = match (&*k, &v) {
            ("children", LuaValue::Table(list)) => {
                let items = entries(list).map_err(|e| format!("{kind}: `children` {e}"))?;
                Value::Array(
                    items
                        .iter()
                        .map(|c| to_node(c, built, depth + 1))
                        .collect::<Result<_, _>>()?,
                )
            }
            ("background", v) if kind == "layer" => match v {
                LuaValue::Nil | LuaValue::Boolean(false) => continue,
                v => to_node(v, built, depth + 1)?,
            },
            ("image", v) if kind == "image_viewer" => match v {
                LuaValue::UserData(u) if u.is::<Picture>() => {
                    let p = u.borrow::<Picture>().map_err(|e| e.to_string())?;
                    serde_json::to_value(&*p).map_err(|e| e.to_string())?
                }
                _ => return Err("image_viewer: `image` must be an image that `images` gave".into()),
            },
            ("session", LuaValue::Table(_) | LuaValue::UserData(_)) if kind == "session_view" => {
                let row = plain(&v, 0)?;
                match (row["host"].as_str(), row["id"].as_str()) {
                    (Some(host), Some(id)) => format!("{host}/{id}").into(),
                    _ => return Err("session_view: `session` is not a session's row".into()),
                }
            }
            ("props", v) if kind == "session_view" => plain(v, 0)?,
            (k, v) if BOUND.contains(&(&*kind, k)) => bound(v)?,
            ("items", LuaValue::UserData(_)) if kind == "virtual_list" => match bound(&v)? {
                p @ Value::String(_) => p,
                _ => return Err("virtual_list: `items` must be data of the app".into()),
            },
            _ => built.prop(&v, 0)?,
        };
        out.insert(prop_name(k), json);
    }
    Ok(Value::Object(out))
}

/// The entries of a menu a component returned, as a node that has them.
fn to_menu(v: &LuaValue, built: &mut Built) -> Result<Value, String> {
    let items = match v {
        LuaValue::Nil | LuaValue::Boolean(false) => Value::Array(Vec::new()),
        LuaValue::Table(t) if t.is_empty() => Value::Array(Vec::new()),
        LuaValue::Table(t) if is_list(t) => built.prop(v, 0)?,
        _ => return Err("it must return a list of menu entries".into()),
    };
    Ok(serde_json::json!({
        "type": "menu_button", "id": "menu", "icon": "ellipsis", "items": items
    }))
}

/// The action that takes an image.
const DOWNLOAD: &str = "download";

/// Argument `k` of [`DOWNLOAD`] when it is an image.
fn image_arg(k: &str, v: &LuaValue) -> Option<Value> {
    match v {
        LuaValue::UserData(u) if k == "image" => {
            serde_json::to_value(&*u.borrow::<Picture>().ok()?).ok()
        }
        _ => None,
    }
}

/// What the UI calls prop `k`.
fn prop_name(k: String) -> String {
    match &*k {
        "on_press" | "on_drop" => "action".into(),
        "on_dismiss" => "dismiss".into(),
        "on_submit" => "submit".into(),
        "on_change" => "change".into(),
        _ => k,
    }
}

impl Built {
    /// A prop, or an entry of a menu.
    fn prop(&mut self, v: &LuaValue, depth: usize) -> Result<Value, String> {
        if depth > MAX_DEPTH {
            return Err("a prop is nested too deep".into());
        }
        Ok(match v {
            LuaValue::Function(f) => {
                self.handlers.push(f.clone());
                let id = self.first_handler + self.handlers.len() as u64 - 1;
                serde_json::json!({ "name": HANDLER, "id": id })
            }
            LuaValue::Table(t) if is_list(t) => Value::Array(
                entries(t)?
                    .iter()
                    .map(|v| self.prop(v, depth + 1))
                    .collect::<Result<_, _>>()?,
            ),
            LuaValue::Table(t) => {
                let mut out = Map::new();
                let download = t
                    .get::<Option<String>>("name")
                    .is_ok_and(|n| n.as_deref() == Some(DOWNLOAD));
                for p in t.pairs::<String, LuaValue>() {
                    let (k, v) = p.map_err(|e| e.to_string())?;
                    let v = match image_arg(&k, &v).filter(|_| download) {
                        Some(json) => json,
                        None => self.prop(&v, depth + 1)?,
                    };
                    out.insert(prop_name(k), v);
                }
                Value::Object(out)
            }
            v => plain(v, depth)?,
        })
    }
}

/// A prop that shows data ([`BOUND`]).
fn bound(v: &LuaValue) -> Result<Value, String> {
    if let LuaValue::UserData(u) = v
        && let Ok(p) = u.borrow::<Proxy>()
        && let Some(path) = p.binding()
    {
        return Ok(path.into());
    }
    Ok(serde_json::json!({ "value": plain(v, 0)? }))
}

fn is_list(t: &Table) -> bool {
    t.pairs::<LuaValue, LuaValue>()
        .next()
        .is_some_and(|p| matches!(p, Ok((LuaValue::Integer(_) | LuaValue::Number(_), _))))
}

/// The entries of a list, in order. `cond and entry` leaves `false` or a
/// hole: both are skipped.
fn entries(t: &Table) -> Result<Vec<LuaValue>, String> {
    let mut out: Vec<(i64, LuaValue)> = Vec::new();
    for p in t.pairs::<LuaValue, LuaValue>() {
        let (i, v) = p.map_err(|e| e.to_string())?;
        let i = match i {
            LuaValue::Integer(i) => i,
            LuaValue::Number(n) => n as i64,
            _ => return Err("must be a list".into()),
        };
        if !matches!(v, LuaValue::Boolean(false)) {
            out.push((i, v));
        }
    }
    out.sort_by_key(|(i, _)| *i);
    Ok(out.into_iter().map(|(_, v)| v).collect())
}

fn plain(v: &LuaValue, depth: usize) -> Result<Value, String> {
    if depth > MAX_DEPTH {
        return Err("a prop is nested too deep".into());
    }
    Ok(match v {
        LuaValue::Nil => Value::Null,
        LuaValue::Boolean(b) => Value::Bool(*b),
        LuaValue::Integer(i) => Value::from(*i),
        LuaValue::Number(n) if n.fract() == 0. && n.abs() < 1e15 => Value::from(*n as i64),
        LuaValue::Number(n) => Value::from(*n),
        LuaValue::String(s) => Value::String(text_of(s)),
        LuaValue::UserData(u) if u.is::<Picture>() => {
            return Err(
                "an image is only for `image_viewer`, `app.open_image` and `download`".into(),
            );
        }
        LuaValue::UserData(u) => match u.borrow::<Proxy>() {
            Ok(p) => p.whole(),
            Err(e) => return Err(e.to_string()),
        },
        LuaValue::Table(t) if is_list(t) => Value::Array(
            entries(t)?
                .iter()
                .map(|v| plain(v, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        LuaValue::Table(t) => Value::Object(
            t.pairs::<String, LuaValue>()
                .map(|p| {
                    let (k, v) = p.map_err(|e| e.to_string())?;
                    Ok::<_, String>((k, plain(&v, depth + 1)?))
                })
                .collect::<Result<_, _>>()?,
        ),
        // e.g. a function
        other => return Err(format!("a prop cannot be a {}", other.type_name())),
    })
}
