//! Typed props of every primitive and templates (actions are in
//! [`super::action`]).
//!
//! These types are the source of the JSON Schema printed by `babysit-app schema`
//! (doc comments become descriptions), and validation deserializes node props
//! into them.
//!
//! Styling is semantic: a definition names a role (a text style, a surface,
//! a button variant), and the app's design system decides the font, color,
//! size and shape for it, following macOS (system fonts, system colors,
//! light and dark appearance). There are no free colors or font sizes.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::action::ActionProp;
use super::path::{self, Scope};

/// `cond` holds in `scope` (none: false).
fn holds(cond: &Option<String>, scope: Scope<'_>) -> bool {
    cond.as_ref().is_some_and(|c| path::condition(c, scope))
}

/// The engine refuses `action` now (`$.actions`, see
/// [`ActionProp::refusal`]).
fn refused(action: Option<&ActionProp>, scope: Scope<'_>) -> bool {
    action.is_some_and(|a| a.refusal(scope.data).is_some())
}

impl TextareaProps {
    /// The textarea is disabled in `scope`: its `disabled` holds, or the
    /// engine refuses its `submit` now. The one rule the window and
    /// `view` follow.
    pub fn is_disabled(&self, scope: Scope<'_>) -> bool {
        holds(&self.disabled, scope) || refused(self.submit.as_ref(), scope)
    }
}

impl ButtonProps {
    /// The button is disabled in `scope`: its `disabled` holds, or the
    /// engine refuses its `action` now.
    pub fn is_disabled(&self, scope: Scope<'_>) -> bool {
        holds(&self.disabled, scope) || refused(Some(&self.action), scope)
    }
}

impl Shortcut {
    /// The key runs its action in `scope`: its `when` holds (or it has
    /// none), and the engine does not refuse the action now.
    pub fn is_active(&self, scope: Scope<'_>) -> bool {
        self.when.as_ref().is_none_or(|c| path::condition(c, scope))
            && !refused(Some(&self.action), scope)
    }
}

impl MenuEntry {
    /// The entry's item is disabled in `scope` (shown, but it runs
    /// nothing): the engine refuses its action now.
    pub fn is_disabled(&self, scope: Scope<'_>) -> bool {
        refused(self.action.as_ref(), scope)
    }
}

/// Data a node shows: where it is in the model, or itself.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
pub enum Bound {
    Path(String),
    Value { value: serde_json::Value },
}

impl Default for Bound {
    fn default() -> Self {
        Self::Value {
            value: serde_json::Value::Null,
        }
    }
}

impl Bound {
    pub fn eval<'a>(&'a self, scope: Scope<'a>) -> &'a serde_json::Value {
        match self {
            Self::Path(p) => path::eval(p, scope),
            Self::Value { value } => value,
        }
    }
}

impl SelectProps {
    /// The value and the label of option `v`: by the props' templates, or
    /// else its own `value` and `label`, or itself.
    pub fn option(&self, v: &serde_json::Value, scope: Scope<'_>) -> (String, String) {
        let text = |v: &serde_json::Value| match v {
            serde_json::Value::String(s) => s.clone(),
            other => other.to_string(),
        };
        let item = scope.with_item(v);
        let value = match &self.option_value {
            Some(t) => path::interpolate(t, item),
            None => text(v.get("value").unwrap_or(v)),
        };
        let label = match &self.option_label {
            Some(t) => path::interpolate(t, item),
            None => v.get("label").map_or_else(|| value.clone(), text),
        };
        (value, label)
    }
}

/// Spacing in logical pixels.
pub type Px = f32;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Align {
    Start,
    Center,
    End,
    Stretch,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Justify {
    Start,
    Center,
    End,
    Between,
}

/// Text roles of the design system (macOS text styles and label colors).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextStyle {
    /// A page's large title (iOS Large Title, 34 pt bold; 26 pt bold on
    /// the Mac), primary label.
    LargeTitle,
    /// Window or pane title: 13 pt semibold, primary label.
    Title,
    /// Section header: 11 pt semibold, secondary label.
    Headline,
    /// Regular text: 13 pt, primary label.
    Body,
    /// Supporting text: 13 pt, secondary label.
    Secondary,
    /// Small supporting text: 11 pt, secondary label.
    Caption,
    /// Least important text (times, counts): 11 pt, tertiary label.
    Tertiary,
    /// Small figures that change while shown (a status line): 11 pt,
    /// secondary label, monospaced digits so the text does not jitter.
    Numeric,
    /// Monospaced text (transcripts, commands): 12 pt, primary label.
    Code,
    /// Monospaced and emphasized without a color (a tool call's name):
    /// 12 pt semibold, primary label.
    CodeStrong,
    /// Monospaced, secondary label.
    CodeSecondary,
    /// Monospaced, tertiary label.
    CodeTertiary,
    /// An error: 13 pt, system red.
    Error,
    /// Monospaced error output: 12 pt, system red.
    CodeError,
    /// A diff: monospaced lines; `+ ` lines green, `- ` lines red.
    Diff,
}

/// System colors for text and symbols that carry meaning (they adapt to
/// light and dark). Use them for state and kind, not decoration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum Tint {
    /// The user's accent color (in progress, links, the user).
    Accent,
    /// Errors and failures.
    Red,
    /// Needs attention, warnings.
    Orange,
    Green,
    Blue,
    Purple,
    /// Any color: `#rrggbb` or `#rrggbbaa` (kept as `0xrrggbbaa`).
    #[serde(skip)]
    Color(u32),
}

/// `#rrggbb` or `#rrggbbaa` as `0xrrggbbaa`.
pub fn parse_color(s: &str) -> Option<u32> {
    let hex = s.strip_prefix('#')?;
    if !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let n = u32::from_str_radix(hex, 16).ok()?;
    match hex.len() {
        6 => Some(n << 8 | 0xff),
        8 => Some(n),
        _ => None,
    }
}

impl<'de> Deserialize<'de> for Tint {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error as _, IntoDeserializer as _};
        let s = String::deserialize(d)?;
        if s.starts_with('#') {
            return parse_color(&s)
                .map(Tint::Color)
                .ok_or_else(|| D::Error::custom(format!("`{s}` is not #rrggbb or #rrggbbaa")));
        }
        Tint::deserialize(s.into_deserializer())
    }
}

impl Serialize for Tint {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Tint::Color(c) => s.serialize_str(&format!("#{c:08x}")),
            _ => Tint::serialize(self, s),
        }
    }
}

/// Backgrounds of the design system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Surface {
    /// Source-list sidebar: translucent window material.
    Sidebar,
    /// The content area (text background).
    Content,
    /// A bar at the edge of the sidebar or content (bottom bar, toolbar).
    Bar,
    /// A subtle full-width band (e.g. a user message).
    Band,
    /// A grouped box with a hairline border (e.g. a dialog request).
    Card,
    /// A card that needs the user's attention (orange border).
    Attention,
    /// A band tinted with the accent color (the user's messages).
    AccentBand,
    /// A code or output block.
    Code,
}

/// A side of a container.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Edge {
    Top,
    Bottom,
    Left,
    Right,
}

/// Symbols of the design system.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case", remote = "Self")]
pub enum Symbol {
    /// A top-level pi agent session, the app controls it (deck).
    Agent,
    /// A pi agent the app only reads (a pi_rpc session, e.g. a
    /// subagent its parent session drives): two linked nodes, a parent and
    /// its child.
    Subagent,
    /// A process (terminal) session.
    Terminal,
    /// This Mac.
    Laptop,
    /// A remote host.
    Globe,
    Plus,
    /// A minus sign (less, smaller).
    Minus,
    Filter,
    Search,
    /// Back (e.g. to the parent session).
    ChevronLeft,
    /// Forward, or a closed section.
    ChevronRight,
    ChevronDown,
    Stop,
    Warning,
    Ellipsis,
    /// A small filled circle (a status mark).
    Dot,
    /// Rename / edit.
    Pencil,
    /// A filled circle with a checkmark (done, ready).
    CheckCircle,
    /// A filled circle with a downward arrow (downloading, installing).
    DownloadCircle,
    /// An upward arrow (send).
    ArrowUp,
    /// A window with a sidebar (kept for definitions that use it; the
    /// default definition's session list buttons use `list`).
    Sidebar,
    /// A bulleted list: three dots, each with a line to its right (show
    /// the session list).
    List,
    /// A gear (settings).
    Settings,
    /// A filled circle with an `i` (information).
    Info,
    /// A spinning activity indicator (something is in progress).
    Spinner,
    /// Working: one, two, then three dots (`.`, `..`, `...`), about
    /// three steps a second, in a box as wide in every step (the default
    /// sidebar's busy sessions).
    Busy,
    /// A page with lines of text (a file read).
    FileText,
    /// A page with a pen (a file edited).
    FilePen,
    /// A page with a plus (a file written).
    FilePlus,
    /// A folder (a directory listed).
    Folder,
    /// A wrench (any other tool).
    Tool,
    /// A speech bubble (a message of another role).
    Message,
    /// A puzzle piece (a message an extension added: `custom`).
    Extension,
    /// A page with lines of text rolled up (a summary of earlier
    /// messages: `compactionSummary`, `branchSummary`).
    Summary,
    /// A paperclip (attach files).
    Paperclip,
    /// An SVG document (`<svg ...>`), drawn in the icon's color.
    #[serde(skip)]
    Svg(&'static str),
}

/// `svg` for as long as the app runs, each kept once.
fn kept_svg(svg: &str) -> &'static str {
    static KEPT: std::sync::Mutex<std::collections::BTreeSet<&'static str>> =
        std::sync::Mutex::new(std::collections::BTreeSet::new());
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(s) = kept.get(svg) {
        return s;
    }
    let s: &'static str = Box::leak(svg.to_owned().into_boxed_str());
    kept.insert(s);
    s
}

impl<'de> Deserialize<'de> for Symbol {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::IntoDeserializer as _;
        let s = String::deserialize(d)?;
        if s.trim_start().starts_with("<svg") {
            return Ok(Symbol::Svg(kept_svg(s.trim())));
        }
        Symbol::deserialize(s.into_deserializer())
    }
}

impl Serialize for Symbol {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            Symbol::Svg(svg) => s.serialize_str(svg),
            _ => Symbol::serialize(self, s),
        }
    }
}

impl Symbol {
    /// The symbol named `name` (its snake_case name, as in a definition).
    pub fn from_name(name: &str) -> Option<Symbol> {
        serde_json::from_value(serde_json::Value::String(name.into())).ok()
    }
}

/// Layout props shared by `row`, `column`, `scroll` and `sheet`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ContainerProps {
    /// Space between children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    /// Inner padding on all sides.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    /// Horizontal inner padding (overrides `padding` left and right).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<Px>,
    /// Vertical inner padding (overrides `padding` top and bottom).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_y: Option<Px>,
    /// Take the remaining space of the parent along its main axis.
    #[serde(default)]
    pub grow: bool,
    /// `row`: children that do not fit go on to the next line, as inline
    /// blocks in text do (`gap` spaces both ways).
    #[serde(default)]
    pub wrap: bool,
    /// Cross-axis alignment of children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<Align>,
    /// Main-axis distribution of children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justify: Option<Justify>,
    /// Background.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<Surface>,
    /// Hairline separators on these sides.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub separator: Vec<Edge>,
    /// Fixed width in logical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<Px>,
    /// The least width in logical pixels: a container that grows (or
    /// shrinks to make room for its siblings) never gets narrower. `0` lets
    /// a container that does not grow shrink below its content (which is
    /// then cut, e.g. truncated text) when its row has no room for it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_width: Option<Px>,
    /// A condition (`path` / `!path`). While it holds, the container takes
    /// the remaining space of its parent as `grow` does, instead of its
    /// `width` (and cannot be resized): e.g. a sidebar that fills a narrow
    /// window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fill: Option<String>,
    /// Fixed height in logical pixels.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<Px>,
    /// Dragging this area moves the window (title bar areas).
    #[serde(default)]
    pub drag: bool,
    /// Monospaced text inside (transcripts).
    #[serde(default)]
    pub mono: bool,
    /// `row` and `column` with a fixed `width` only: the user can resize the
    /// container by dragging its right edge (like a Mac sidebar). The width
    /// stays within `min` and `max`, and the app remembers it by node `id`
    /// across restarts. `width` is the default and must lie within them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resizable: Option<Resizable>,
    /// Id of a textarea in `layout`: files dropped onto this container
    /// (e.g. from Finder) are inserted into it at the cursor as absolute
    /// paths, separated by spaces and shell-quoted where needed, while it is
    /// shown and enabled. The container is highlighted while files are
    /// dragged over it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_files: Option<String>,
    /// In a compact window (`ctx.view.compact`), this container is the page
    /// under the session: it is drawn there whatever its `visible` says,
    /// and a swipe shows it. Only the first one counts.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub drawer: bool,
    /// The width this container is drawn with decides `ctx.view.narrow`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub measured: bool,
    /// `row` and `column`: a condition (`path` / `!path`). While it holds,
    /// the container keeps its place and size but is not drawn, and
    /// nothing in it takes clicks, keys or focus (unlike `visible`, which
    /// removes it from the layout). With an `overlay` sibling it lets
    /// something else take exactly its room.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hidden: Option<String>,
    /// `row` and `column`: drawn over its parent container, filling it,
    /// outside the parent's flow (it takes no room and no gap of its own).
    #[serde(default)]
    pub overlay: bool,
}

/// Width limits of a `resizable` container, in logical pixels.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Resizable {
    /// Narrowest width.
    pub min: Px,
    /// Widest width (none: as wide as `leave` allows).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max: Option<Px>,
    /// Width kept for the rest of the window: the container is never
    /// wider than the window less this (but never under `min`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leave: Option<Px>,
    /// The edge that is dragged: the one towards the rest of the window
    /// (`left` for a container on the right).
    #[serde(default, skip_serializing_if = "ResizeEdge::is_right")]
    pub edge: ResizeEdge,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResizeEdge {
    Left,
    #[default]
    Right,
}

impl ResizeEdge {
    fn is_right(&self) -> bool {
        *self == Self::Right
    }
}

impl Resizable {
    /// The widest width in a window `window` wide.
    pub fn widest(&self, window: Px) -> Px {
        let max = self.max.unwrap_or(Px::INFINITY);
        let room = self.leave.map_or(Px::INFINITY, |l| window - l);
        max.min(room).max(self.min)
    }

    /// `width` limited to `min` and [`Self::widest`] in a window `window`
    /// wide.
    pub fn clamp(&self, width: Px, window: Px) -> Px {
        width.max(self.min).min(self.widest(window))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    Row,
    Column,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum PressStyle {
    /// A source-list row: fixed row height, rounded selection in the
    /// accent color with white text.
    Row,
    /// No highlight of its own (e.g. a section header).
    Plain,
}

/// A container that runs an action when clicked (e.g. a list row). Inside a
/// template the action sees the template's `item`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct PressableProps {
    /// Run on a click (the first click of a double click only). Without
    /// one, a click runs nothing (a row that only shows something).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionProp>,
    /// Look (default `row`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<PressStyle>,
    /// Condition (`path` or `!path`); highlighted as selected while it holds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub selected: Option<String>,
    /// Condition; the contents are drawn in the tertiary label color while
    /// it holds (e.g. a finished session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dimmed: Option<String>,
    /// Layout direction of the children (default `row`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<Direction>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding_x: Option<Px>,
    /// Extra space before the contents (a nested row); the selection still
    /// spans the full width.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indent: Option<Px>,
    /// Path to a whole number of levels the row is nested further (e.g.
    /// `item.depth`): the contents start `indent` further in for each.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub level: Option<Bound>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub align: Option<Align>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub justify: Option<Justify>,
    /// A context menu, opened by a right click (or a Control-click) on the
    /// container, as Finder's on a file. Entries as a `menu_button`'s;
    /// inside a template they see the template's `item`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_menu: Option<Vec<MenuEntry>>,
    /// Inside a template: the container can be dragged (with the mouse;
    /// not on a touch screen, where a press scrolls the list) onto a
    /// `drop` target that accepts this type name (e.g. `session`). What is
    /// dragged is the template's `item`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drag: Option<String>,
    /// What dropping a dragged container (see `drag`) on this one does,
    /// one entry per type it accepts: the entry's action runs with this
    /// container's `item`, and `$.drag` is the dragged one's item. The
    /// container is highlighted while one it accepts is dragged over it.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub drop: Vec<DropTarget>,
    /// On a touch screen too, a row as tall as on the desktop, with the
    /// children's own text size (not a 44 pt Body-text list row): for
    /// short secondary lists (default false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact: Option<bool>,
}

/// What a `pressable` does with a dragged one dropped on it (see
/// [`PressableProps::drop`]).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct DropTarget {
    /// The `drag` type name it takes.
    pub accepts: String,
    /// Run on a drop: `item` is this container's, `$.drag` the dropped
    /// container's item.
    pub action: ActionProp,
}

/// One line of text made of runs: a list of `{text, url, tint, quiet}`
/// (e.g. `$.current.footer.spans`, or a tool item's `item.links`). A run
/// with a `url` is a link in the accent color: a click opens it
/// (`babysit://open` URLs in this window, others with the system) and does
/// nothing else (inside a collapsible's toggle target it does not toggle). `tint`
/// colors a run, `quiet` makes it tertiary. The line is cut at the end.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SpansProps {
    /// Path to the list of runs.
    pub value: Bound,
    /// Text role of the runs (default `caption`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<TextStyle>,
    /// Plain text drawn between runs in the tertiary color (e.g. ` · `).
    /// Not interpolated.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub separator: Option<String>,
    /// Fill the remaining width.
    #[serde(default)]
    pub grow: bool,
}

/// A drop-down choice. Its selected value is `$.input.<id>` (`""` while
/// nothing is selected).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SelectProps {
    /// Path to an array of options (normally `$.hosts`). Strings are used as
    /// is; other values as their JSON text, unless `option_value` names
    /// their value.
    pub options: Bound,
    /// An option's value, with `item` the option (`{{ item.host }}`);
    /// default: the option itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_value: Option<String>,
    /// An option's label in the menu, with `item` the option
    /// (`{{ item.label }}`); default: its value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_label: Option<String>,
    /// Value selected while nothing has been chosen, if it is an option
    /// (`{{ path }}` interpolation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default: Option<String>,
    /// Hint shown while empty. Plain text (not interpolated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    #[serde(default)]
    pub grow: bool,
    /// The menu has a search field that filters the options (for long
    /// lists, such as fonts). Ignored on a touch screen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub searchable: bool,
    /// Action run when the user picks a value (the new value is
    /// `$.input.<id>`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<ActionProp>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextProps {
    /// Text with `{{ path }}` interpolation.
    pub text: String,
    /// Role (default `body`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<TextStyle>,
    /// A system color instead of the role's label color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<Tint>,
    #[serde(default)]
    pub italic: bool,
    /// One line, cut with an ellipsis when it does not fit.
    #[serde(default)]
    pub truncate: bool,
    /// Take the remaining space of the parent along its main axis.
    #[serde(default)]
    pub grow: bool,
    /// A URL with `{{ path }}` interpolation (e.g. `{{ item.summary_url
    /// }}`). When it is not empty, the text is a link: in the accent
    /// color, with the URL as its tooltip; a click opens it as a `spans`
    /// link does (`babysit://open` URLs in this window, others with the
    /// system) and does nothing else (inside a collapsible's toggle target
    /// it does not toggle). Only the text is the link: the room `grow` adds is not.
    /// Empty: plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Run on a click, as a link (without a `url`, or with an empty one):
    /// the text is in the accent color and a click runs the action and
    /// does nothing else, as a `url` link's does. Inside a template the
    /// action sees the template's `item` (e.g. `open_session` opens the
    /// item's `host`/`id` as the list keys them, where a `babysit://open`
    /// URL's `local` would mean the open session's host).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionProp>,
    /// The path of a file on the open session's host, with `{{ path }}`
    /// interpolation (e.g. `{{ item.file }}`). When it is not empty, the Mac
    /// app downloads the file when the text is dragged out of the window
    /// (to the Finder) or from its context menu (Download, to ~/Downloads).
    /// A relative path starts at the session's working directory. The text
    /// is then not selectable, underlined under the pointer, and a click
    /// downloads the file and opens it with its default app.
    /// Empty: plain text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file: Option<String>,
    /// The name of the file the text is code of, with `{{ path }}`
    /// interpolation (e.g. `{{ item.file }}`): its language (from the
    /// extension, or names such as `Makefile`) highlights the code in
    /// Xcode's colors. For a `diff` text, the code after each line's
    /// two-character marker (`- ` / `+ `). Empty, or a language not known:
    /// no highlighting.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    /// Ranges of the text with looks of their own, over the language's
    /// colors; of two on the same text the later one counts.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub marks: Vec<Mark>,
}

/// A range of a text with its own look. Positions are bytes from 1, both
/// ends in it, as `string.find` gives them.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Mark {
    pub from: usize,
    pub to: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<Tint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub background: Option<Tint>,
    #[serde(default)]
    pub bold: bool,
    #[serde(default)]
    pub italic: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct IconProps {
    pub symbol: Symbol,
    /// A symbol's name chosen by the data (`{{ path }}` interpolation,
    /// e.g. `{{ item.tool_symbol }}`): drawn instead of `symbol` when it
    /// names one; `symbol` otherwise (e.g. empty).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Color role (default: the surrounding text color).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<TextStyle>,
    /// A system color instead of the role's color.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tint: Option<Tint>,
    /// Fades out and back in, again and again: something is under way
    /// (e.g. a connection being made).
    #[serde(default)]
    pub pulse: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MarkdownProps {
    /// Markdown source with `{{ path }}` interpolation. HTML (except
    /// `<br>`) and definitions nothing refers to show as written.
    pub text: String,
    /// Render single newlines as line breaks (outside code blocks), as chat
    /// replies usually mean them. Default: Markdown rules (soft breaks join
    /// lines).
    #[serde(default)]
    pub breaks: bool,
}

/// A container whose first child is the header (always shown) and whose
/// other children are the body, shown while open. A chevron before the
/// header and the header's toggle target (`toggle`, else its leading
/// element) toggle it; the rest of the header does not. The open state is
/// kept per node id (per list item inside templates).
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct CollapsibleProps {
    /// Condition (`path` or `!path`) for being open until the user toggles
    /// it. Default: closed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open: Option<String>,
    /// The first this many children after the header are a preview: shown
    /// while closed, instead of the other (body) children. Default: 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<u32>,
    /// The id of the node in the header that toggles the collapsible, with
    /// the chevron (a button-like label such as a tool's name; not inside a
    /// `for_each`). Default: the header's leading element (the header, or
    /// for a `row` or `column` the leading element of its first shown
    /// child; none when that is a `for_each`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub toggle: Option<String>,
    /// The user's toggle is kept per session (by the node's id) in the
    /// app's state file, so the session's page shows it so again, after a
    /// restart too (`$.session.collapsibles`). Only for one in the
    /// layout, not in a list item. Default: false (kept while the session
    /// is shown).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub remember: bool,
    /// Space between the header and the body children.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub surface: Option<Surface>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct VirtualListProps {
    /// Path to an array (normally `$.current.items`). Each element is rendered
    /// with the first matching template; elements without one render as raw
    /// JSON.
    #[serde(default)]
    pub items: String,
    /// Keep the view scrolled to the end while new items arrive.
    #[serde(default = "yes")]
    pub follow_tail: bool,
    /// Space between items.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    /// Inner padding.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub padding: Option<Px>,
    #[serde(default = "yes")]
    pub grow: bool,
    /// Action run when the list's first item is drawn (scrolled into
    /// view), e.g. `load_earlier` on the transcript. It runs again while
    /// the first item is in view, but never while the engine has not
    /// answered the one before and the view does not show its result yet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_reach_start: Option<ActionProp>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum TextareaVariant {
    /// A standard text field.
    Field,
    /// A rounded search field with a magnifying glass.
    Search,
}

/// A text field. Its text is `$.input.<id>`. Inside a template, each list
/// item has its own field (its `value` sees the `item`), and `$.input.<id>`
/// in the item's actions (its buttons', its `submit`) is that item's text;
/// such a textarea takes no `autofocus`, `keys`, `change` or `shortcut`,
/// and none goes inside a `for_each`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TextareaProps {
    /// Hint shown while empty. Plain text (not interpolated).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placeholder: Option<String>,
    /// Look (default `field`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<TextareaVariant>,
    /// Action run on Enter (Shift+Enter inserts a newline). Its `input` defaults
    /// to this textarea.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub submit: Option<ActionProp>,
    /// Grow with content up to this many rows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rows: Option<u32>,
    #[serde(default)]
    pub grow: bool,
    /// The window's main text field (the composer): it has keyboard focus
    /// whenever it is shown and enabled, no sheet is open and no other
    /// textarea has focus — when the window opens, when a session is
    /// opened, after a sheet closes and after a click outside text fields.
    /// Printable keys typed while focus is elsewhere in the window go to it.
    /// The first one in layout order wins.
    #[serde(default)]
    pub autofocus: bool,
    /// Condition (`path` or `!path`); the textarea is disabled (and its
    /// `submit` does not run) while it holds. It is disabled besides while
    /// the engine refuses its `submit` (`$.actions.<name>.enabled` false):
    /// a definition narrows what the engine allows, never widens it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<String>,
    /// Initial text (`{{ path }}` interpolation), set when the textarea is
    /// created, e.g. `{{ $.filter.query }}`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
    /// Action run after every edit by the user (the text is
    /// `$.input.<id>`), e.g. `set_filter`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub change: Option<ActionProp>,
    /// A key that focuses the textarea while it is shown and enabled
    /// (e.g. `cmd-f`; see `shortcuts` for the syntax).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
    /// Keys that run actions while this textarea has focus and is enabled,
    /// and no menu, image preview or sheet is open (e.g. the composer's
    /// `escape` → `abort`, `alt-up` → `dequeue`). Besides the keys
    /// `shortcuts` takes, these can be `escape` and `alt` with a named key
    /// (`alt-up`). The action's textarea is this one (e.g. where `abort`
    /// puts the queued messages back).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<Shortcut>,
}

/// macOS button kinds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ButtonVariant {
    /// The default button of a dialog (accent color; Return). On a touch
    /// screen a capsule filled with the accent color: an iOS sheet's
    /// confirming button.
    Default,
    /// A standard push button.
    Bordered,
    /// No bezel until hovered (toolbar and inline buttons).
    Borderless,
    /// A push button for an action that destroys something.
    Destructive,
    /// Text or a symbol in the accent color without a bezel: an iOS bar
    /// button (Back, Cancel, Done, `⋯`).
    Tinted,
    /// Text in the label color without a bezel: an iOS sheet's Cancel
    /// (beside its confirming `default` button).
    Plain,
    /// A round button filled with the accent color holding a symbol: the
    /// send button of an iOS composer.
    Round,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ButtonProps {
    /// Label with `{{ path }}` interpolation. Icon-only buttons omit it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<Symbol>,
    /// Help tag shown on hover (`{{ path }}` interpolation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
    pub action: ActionProp,
    /// Look (default `bordered`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub variant: Option<ButtonVariant>,
    /// Condition (`path` or `!path`); the button is disabled while it holds,
    /// and besides while the engine refuses its action
    /// (`$.actions.<name>.enabled` false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disabled: Option<String>,
    /// Shown only while the pointer is over the enclosing pressable.
    #[serde(default)]
    pub hover_only: bool,
    /// A key that presses the button while it is shown and enabled (e.g.
    /// `cmd-.`; see `shortcuts` for the syntax). Not inside templates.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shortcut: Option<String>,
}

/// One entry of a `menu_button` menu.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MenuEntry {
    /// Item title (`{{ path }}` interpolation; inside `for_each`, `item` is
    /// the element).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// A section title instead of an item.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    /// A separator line instead of an item.
    #[serde(default)]
    pub separator: bool,
    /// Condition for the checkmark.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checked: Option<String>,
    /// Condition; the entry is left out of the menu unless it holds (e.g.
    /// Stop only for a session that can be stopped).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visible: Option<String>,
    /// The action the item runs; the item is disabled while the engine
    /// refuses it (`$.actions.<name>.enabled` false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<ActionProp>,
    /// Path to an array: one item per element, with the element as `item`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_each: Option<String>,
    /// With `for_each` on a `label` entry: path to an element's group
    /// (e.g. `item.group`). Each run of elements of one group is headed by
    /// a header with the group's name (none for an empty one).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<Bound>,
}

/// A borderless button that opens a menu. It shows an `icon`, or a `text`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct MenuButtonProps {
    /// The button's symbol (one of `icon` and `text`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<Symbol>,
    /// The button's text instead of a symbol (`{{ path }}` interpolation):
    /// one line, cut with an ellipsis when it does not fit, in `style`, a
    /// fill on hover (e.g. the status line's model).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Text role of `text` (default `caption`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub style: Option<TextStyle>,
    /// The menu has a search field: typing filters its items by label (for
    /// long lists, such as models). Ignored on a touch screen.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub searchable: bool,
    /// Help tag shown on hover (`{{ path }}` interpolation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tooltip: Option<String>,
    /// Open the menu above the button (for buttons in a bottom bar).
    #[serde(default)]
    pub upward: bool,
    /// Condition; the icon is drawn in the accent color while it holds
    /// (e.g. a filter is active).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active: Option<String>,
    pub items: Vec<MenuEntry>,
}

/// Repeats its children once per element of a list, in place: they become
/// children of the `for_each`'s parent container (e.g. a `row` with a
/// `for_each` of buttons and a Cancel button after it). Inside, `item` is
/// the element (as in a menu entry's `for_each`), so elements carry what
/// their actions need (e.g. `item.choices` of a select dialog: its
/// options, each with the dialog's `request_id`). Element ids get the
/// element's index, so they stay unique. No textareas, selects or lists
/// inside.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ForEachProps {
    /// Path to an array (e.g. `item.choices`); nothing is shown for an
    /// empty or missing one.
    pub items: String,
}

/// A modal sheet over the window (shown while `visible` holds).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SheetProps {
    /// Action run on Escape or a click outside the sheet.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismiss: Option<ActionProp>,
    /// Id of the textarea of the sheet that gets keyboard focus when the
    /// sheet is shown: its text is set to its `value` (empty without one)
    /// and selected, so typing replaces it. Default: the sheet's first
    /// textarea.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<Px>,
}

/// A notice floating at the top center of its parent, over the content
/// (it takes no room in the layout), shown while `visible` holds: a
/// pill-shaped bar on the toast material (translucent, light or dark with
/// the appearance) with its children in a row, then a small round close
/// button when it has a `dismiss` action. Put it in the root to center it
/// in the window. Toasts on their own overlap; inside a `toast_stack`
/// (also in its `for_each`) they stack instead.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToastProps {
    /// Which toast of `$.view.toasts` it shows (its `key`): that toast
    /// stays while the pointer is on it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    /// Action run by the close button (✕); without one there is none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dismiss: Option<ActionProp>,
    /// Space between children (default 10).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
    /// Widest width in logical pixels (default 560); longer text should
    /// `truncate`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_width: Option<Px>,
}

/// Toasts stacked at the top center of its parent, over the content (it
/// takes no room in the layout): its children (`toast` nodes, or a
/// `for_each` of one, e.g. over `$.view.toasts`) one under the other, in
/// order. Only in `layout`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ToastStackProps {
    /// Space between the toasts (default 8).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gap: Option<Px>,
}

/// The component `view` drawn for the session `session`, shown or not: in
/// it `$` (`ctx.data`), the actions and the text fields are that session's.
/// It fills the room it is given.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SessionViewProps {
    /// The session: `host/id`, or a row of `$.sessions` or
    /// `$.all_sessions`.
    pub session: String,
    /// The component drawn (default `Main`: all the window shows of a
    /// session).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub view: Option<String>,
    /// Its props.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub props: Option<serde_json::Value>,
}

impl SessionViewProps {
    /// The session it names (`None`: neither a row nor `host/id`).
    pub fn target(&self) -> Option<crate::transport::SessionRef> {
        let (host, id) = self.session.rsplit_once('/')?;
        (!host.is_empty() && !id.is_empty()).then(|| crate::transport::SessionRef::new(host, id))
    }
}

/// A progress bar: `value` is the fraction done (0 to 1); a value that is
/// not a number (null) draws an indeterminate bar.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ProgressProps {
    /// The fraction done; without one, the bar says that something runs.
    #[serde(default)]
    pub value: Bound,
    /// Its width in logical pixels (default: it grows to fill the row).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<Px>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RawJsonProps {
    /// Path to the value to show as pretty-printed JSON.
    pub value: Bound,
    /// Show at most this many lines.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_lines: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ImagesProps {
    /// Path to an array of pi content blocks (e.g. `item.result.content`).
    /// Each `{"type": "image", "data": <base64>, "mimeType": ...}` block is
    /// shown; other blocks are skipped.
    pub value: Bound,
    /// Largest height of one image in logical pixels (default 300). Images
    /// are scaled down to fit, never up.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_height: Option<Px>,
}

/// A key of the window bound to an action (a definition's `shortcuts`),
/// for actions no button shows; a button or textarea takes its own
/// `shortcut` instead.
///
/// A key is written as GPUI writes keystrokes: modifiers (`cmd`, `ctrl`,
/// `alt`, `shift`), then the key, joined by `-`: `cmd-n`, `cmd-shift-k`,
/// `cmd-.`, `ctrl-enter`, `f5`. It needs `cmd` or `ctrl` unless it is an
/// F key, so typing is never taken. Keys the window keeps for itself (text
/// editing, text size, Esc, the context menu, ⌘Q) cannot be bound, and a
/// key is bound once per definition (`babysit-app ui check` reports both).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Shortcut {
    /// The key, e.g. `cmd-n`.
    pub key: String,
    /// The action it runs (bindings see `$`, no `item`).
    pub action: ActionProp,
    /// Condition (`path` or `!path`); the key does nothing unless it
    /// holds, nor while the engine refuses its action
    /// (`$.actions.<name>.enabled` false).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}

/// When a template applies to a transcript item.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct TemplateMatch {
    /// Item kind: user, assistant, message, tool, request, raw, text,
    /// notice (transcript items), session (`$.sessions` rows), or `*`.
    pub kind: String,
    /// For `raw` items: the record `type`. For `message` items: the role.
    /// For `tool` items: the tool name (e.g. `bash`).
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub record_type: Option<String>,
    /// Extra condition (`path` or `!path`, usually on `item`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub when: Option<String>,
}
