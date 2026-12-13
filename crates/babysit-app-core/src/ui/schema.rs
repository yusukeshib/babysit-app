//! The JSON Schema of definition files (`babysit-app schema`): the node
//! and template types below, with the data model ([`DataModel`]) under
//! `x-data-model`, the action descriptions under `x-actions` (from
//! [`action::ActionSpec`]) and the path language
//! under `x-path-language`. The node types exist only for the schema; the
//! checker ([`super::check()`]) reads the props types of [`super::model`].

use schemars::{JsonSchema, schema_for};
use serde_json::{Value, json};

use super::DataModel;
use super::action;
use super::model::*;

#[allow(dead_code)]
#[derive(JsonSchema)]
struct Common {
    /// Stable id, unique within the layout or template. Keeps focus, input
    /// text and scroll position across reloads.
    id: String,
    /// Render only while this condition (`path` or `!path`) holds.
    #[serde(default)]
    visible: Option<String>,
}

/// A layout node. `type` selects the primitive.
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
enum NodeSchema {
    /// Horizontal flex container.
    Row {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ContainerProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Vertical flex container.
    Column {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ContainerProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Vertical container that scrolls its overflow.
    Scroll {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ContainerProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Modal sheet over the window, shown while `visible` holds (only in
    /// `layout`).
    Sheet {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: SheetProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// A pill-shaped notice floating at the top center of its parent over
    /// the content, with a close button for `dismiss` (only in `layout`,
    /// or in a `for_each` of a `toast_stack`).
    Toast {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ToastProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Toasts stacked at the top center of its parent over the content
    /// (only in `layout`).
    ToastStack {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ToastStackProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// A progress bar (determinate, or indeterminate without a number).
    Progress {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ProgressProps,
    },
    /// Text in a design-system role.
    Text {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: TextProps,
    },
    /// A symbol.
    Icon {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: IconProps,
    },
    /// A color tag as a small colored dot (Finder's tag after a file name).
    Tag {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: TagProps,
    },
    /// One line of runs, some of them links (`{text, url, tint, quiet}`).
    Spans {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: SpansProps,
    },
    /// A borderless button opening a menu.
    MenuButton {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: MenuButtonProps,
    },
    /// Rendered Markdown.
    Markdown {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: MarkdownProps,
    },
    /// Long list of items rendered with templates (only in `layout`).
    VirtualList {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: VirtualListProps,
    },
    /// Multi-line text input. Its text is `$.input.<id>` (inside a
    /// template: one per item, read by that item's actions).
    Textarea {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: TextareaProps,
    },
    Button {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ButtonProps,
    },
    /// Pretty-printed JSON of a bound value.
    RawJson {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: RawJsonProps,
    },
    /// The images among a bound array of pi content blocks (base64 `data`
    /// with `mimeType`), scaled down to the available width and
    /// `max_height`.
    Images {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ImagesProps,
    },
    /// Drop-down choice (only in `layout`). Its value is `$.input.<id>`.
    Select {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: SelectProps,
    },
    /// Clickable container, e.g. a session row in a template.
    Pressable {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: PressableProps,
        #[serde(default)]
        children: Vec<NodeSchema>,
    },
    /// Expandable block: the first child is the header (a click on the
    /// chevron or on the `toggle` target toggles), the others are the body.
    Collapsible {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: CollapsibleProps,
        children: Vec<NodeSchema>,
    },
    /// Its children once per element of `items`, in place in its parent;
    /// inside, `item` is the element.
    ForEach {
        #[serde(flatten)]
        common: Common,
        #[serde(flatten)]
        props: ForEachProps,
        children: Vec<NodeSchema>,
    },
}

#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct TemplateSchema {
    /// Name for diagnostics.
    name: String,
    /// Which items use this template. The first match wins.
    #[serde(rename = "match")]
    matcher: TemplateMatch,
    /// Rendered once per matching item; `item` is bound to it.
    layout: NodeSchema,
}

/// A babysit UI definition file (`~/.config/babysit-app/ui.json`).
#[allow(dead_code)]
#[derive(JsonSchema)]
#[serde(deny_unknown_fields)]
struct DefinitionSchema {
    #[serde(default, rename = "$schema")]
    schema: Option<String>,
    /// Must be 1.
    version: u32,
    /// The window layout.
    layout: NodeSchema,
    /// Transcript item templates, tried in order.
    #[serde(default)]
    templates: Vec<TemplateSchema>,
    /// Keys bound to actions that no button shows (buttons and textareas
    /// take their own `shortcut`).
    #[serde(default)]
    shortcuts: Vec<Shortcut>,
}

/// The JSON Schema for definition files, with the data model under
/// `x-data-model` and the known actions under `x-actions`.
pub fn json_schema() -> Value {
    let mut s = serde_json::to_value(schema_for!(DefinitionSchema)).expect("schema");
    s["x-data-model"] = serde_json::to_value(schema_for!(DataModel)).expect("schema");
    // Every action's description, from `ActionSpec`; its arguments are in
    // the `Action` schema of every action prop.
    s["x-actions"] = action::catalog()
        .iter()
        .map(|a| (a.name.clone(), Value::String(a.description.clone())))
        .collect::<serde_json::Map<_, _>>()
        .into();
    s["x-path-language"] = json!(
        "`$` (data model) or `item` (template item), then `.key` / `[index]` segments. Conditions: `path` or `!path`. Strings interpolate `{{ path }}`. `babysit-app ui check` warns about paths that are not in `x-data-model` (for `item`, in the items of the template's `match.kind`)."
    );
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::PRIMITIVES;
    use crate::ui::check::CONTAINERS;

    #[test]
    fn schema_lists_primitives_and_data_model() {
        let s = json_schema();
        // The node types of the schema are the primitives, and those with
        // `children` the containers the checker knows.
        let variants = s["$defs"]["NodeSchema"]["oneOf"]
            .as_array()
            .expect("NodeSchema is a tagged enum");
        let ty = |v: &Value| {
            v["properties"]["type"]["const"]
                .as_str()
                .unwrap_or_else(|| panic!("a node type without a constant `type`: {v}"))
                .to_owned()
        };
        let mut types: Vec<String> = variants.iter().map(ty).collect();
        let mut primitives: Vec<String> = PRIMITIVES.iter().map(|p| p.to_string()).collect();
        types.sort();
        primitives.sort();
        assert_eq!(types, primitives);
        let mut containers: Vec<String> = variants
            .iter()
            .filter(|v| v["properties"].get("children").is_some())
            .map(ty)
            .collect();
        let mut expected: Vec<String> = CONTAINERS.iter().map(|c| c.to_string()).collect();
        containers.sort();
        expected.sort();
        assert_eq!(containers, expected);
        assert!(s.get("x-data-model").is_some());
        assert!(s.to_string().contains("follow_tail"));
    }

    /// Every action is in `x-actions` and in the schema of action props,
    /// with its typed arguments.
    #[test]
    fn schema_has_every_action_and_its_arguments() {
        let s = json_schema();
        let actions = s["x-actions"].as_object().unwrap();
        let mut keys: Vec<&str> = actions.keys().map(String::as_str).collect();
        let mut names = action::names();
        keys.sort();
        names.sort();
        assert_eq!(keys, names);
        let text = s.to_string();
        for a in action::catalog() {
            assert!(
                text.contains(&format!("\"const\":\"{}\"", a.name)),
                "{}",
                a.name
            );
        }
        // A typed argument lists its values.
        assert!(text.contains("running_only"));
        assert!(text.contains("\"screen\""));
    }
}
