//! The Luau definitions of the plugin API (`babysit-app ui types`), for
//! editors (`luau-lsp`): the nodes and their props ([`super::model`]), the
//! data ([`DataModel`]) and the actions ([`action::ActionSpec`]), from their
//! JSON Schemas, and the functions, written in `api.luau`.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use schemars::{JsonSchema, SchemaGenerator, generate::SchemaSettings};
use serde_json::{Map, Value};

use super::action::{self, ActionProp};
use super::check::CONTAINERS;
use super::data::Notice;
use super::model::*;
use super::{Bound, DataModel};

/// What is not generated.
const API: &str = include_str!("api.luau");

/// Other names of the props that take an action.
const ALIASES: &[(&str, &str)] = &[
    ("action", "on_press"),
    ("dismiss", "on_dismiss"),
    ("submit", "on_submit"),
    ("change", "on_change"),
];

/// Words of Luau, which are no field names without quotes.
const KEYWORDS: &[&str] = &[
    "and", "break", "do", "else", "elseif", "end", "false", "for", "function", "if", "in", "local",
    "nil", "not", "or", "repeat", "return", "then", "true", "until", "while",
];

struct NodeType {
    name: &'static str,
    about: &'static str,
    props: Value,
}

fn node_types(g: &mut SchemaGenerator) -> Vec<NodeType> {
    let node = |name, about, props: schemars::Schema| NodeType {
        name,
        about,
        props: props.to_value(),
    };
    vec![
        node(
            "row",
            "Horizontal flex container.",
            ContainerProps::json_schema(g),
        ),
        node(
            "column",
            "Vertical flex container.",
            ContainerProps::json_schema(g),
        ),
        node(
            "scroll",
            "Vertical container that scrolls its overflow.",
            ContainerProps::json_schema(g),
        ),
        node(
            "sheet",
            "Modal sheet over the window, shown while `visible` holds.",
            SheetProps::json_schema(g),
        ),
        node(
            "toast",
            "A pill-shaped notice floating at the top center of its parent over the content, with a close button for `dismiss`.",
            ToastProps::json_schema(g),
        ),
        node(
            "toast_stack",
            "Toasts stacked at the top center of its parent over the content.",
            ToastStackProps::json_schema(g),
        ),
        node(
            "progress",
            "A progress bar (determinate, or indeterminate without a number).",
            ProgressProps::json_schema(g),
        ),
        node(
            "text",
            "Text in a design-system role.",
            TextProps::json_schema(g),
        ),
        node("icon", "A symbol.", IconProps::json_schema(g)),
        node(
            "spans",
            "One line of runs, some of them links (`{text, url, tint, quiet}`).",
            SpansProps::json_schema(g),
        ),
        node(
            "menu_button",
            "A borderless button opening a menu.",
            MenuButtonProps::json_schema(g),
        ),
        node(
            "markdown",
            "Rendered Markdown.",
            MarkdownProps::json_schema(g),
        ),
        node(
            "virtual_list",
            "A long list; each item is drawn by the component of its kind.",
            VirtualListProps::json_schema(g),
        ),
        node(
            "textarea",
            "Multi-line text input. Its text is `ctx.input[id]`, and `app.input(id)` in a handler.",
            TextareaProps::json_schema(g),
        ),
        node(
            "button",
            "A button with a label, an icon or both.",
            ButtonProps::json_schema(g),
        ),
        node(
            "session_view",
            "A component drawn for another session.",
            SessionViewProps::json_schema(g),
        ),
        node(
            "raw_json",
            "Pretty-printed JSON of a value.",
            RawJsonProps::json_schema(g),
        ),
        node(
            "images",
            "The images among an array of pi content blocks (base64 `data` with `mimeType`), scaled down to the available width and `max_height`.",
            ImagesProps::json_schema(g),
        ),
        node(
            "select",
            "Drop-down choice. Its value is `ctx.input[id]`, and `app.input(id)` in a handler.",
            SelectProps::json_schema(g),
        ),
        node(
            "pressable",
            "Clickable container.",
            PressableProps::json_schema(g),
        ),
        node(
            "collapsible",
            "Expandable block: the first child is the header (a click on the chevron or on the `toggle` target toggles), the others are the body.",
            CollapsibleProps::json_schema(g),
        ),
        node(
            "image_viewer",
            "An image the user zooms and moves.",
            ImageViewerProps::json_schema(g),
        ),
        node(
            "layer",
            "Covers the whole window with its `background` and, over it, its children.",
            LayerProps::json_schema(g),
        ),
    ]
}

/// Writes types, given the schemas they stand for.
struct Writer {
    /// The schema of an action prop, and of a prop that shows data.
    action: Value,
    bound: Value,
}

impl Writer {
    fn ty(&self, s: &Value, depth: usize) -> String {
        if *s == self.action {
            return "Action".into();
        }
        if *s == self.bound {
            return "any".into();
        }
        if let Some(r) = s["$ref"].as_str() {
            return r.rsplit('/').next().unwrap_or("any").to_owned();
        }
        if let Some(c) = s["const"].as_str() {
            return format!("{c:?}");
        }
        if let Some(values) = s["enum"].as_array() {
            let names: Vec<String> = values
                .iter()
                .filter_map(Value::as_str)
                .map(|v| format!("{v:?}"))
                .collect();
            return union(names);
        }
        for key in ["anyOf", "oneOf"] {
            if let Some(of) = s[key].as_array() {
                let optional = of.iter().any(|v| v["type"] == "null");
                let of = of
                    .iter()
                    .filter(|v| v["type"] != "null")
                    .map(|v| self.ty(v, depth))
                    .collect();
                return optional_if(optional, union(of));
            }
        }
        if let Some(props) = s["properties"].as_object() {
            return self.table(props, &s["required"], None, depth);
        }
        let (name, optional) = match &s["type"] {
            Value::Array(of) => (
                of.iter()
                    .filter_map(Value::as_str)
                    .find(|t| *t != "null")
                    .unwrap_or("any"),
                of.iter().any(|t| t == "null"),
            ),
            t => (t.as_str().unwrap_or("any"), false),
        };
        let name = match name {
            "string" => "string".into(),
            "boolean" => "boolean".into(),
            "integer" | "number" => "number".into(),
            "array" if s["items"].is_object() => format!("{{ {} }}", self.ty(&s["items"], depth)),
            "object" if s["additionalProperties"].is_object() => {
                format!(
                    "{{ [string]: {} }}",
                    self.ty(&s["additionalProperties"], depth)
                )
            }
            _ => return "any".into(),
        };
        optional_if(optional, name)
    }

    fn table(
        &self,
        props: &Map<String, Value>,
        required: &Value,
        first: Option<&str>,
        depth: usize,
    ) -> String {
        let pad = "  ".repeat(depth + 1);
        let mut out = String::from("{\n");
        if let Some(first) = first {
            out.push_str(first);
        }
        let needs = |k: &str| {
            required
                .as_array()
                .is_some_and(|r| r.iter().any(|x| x == k))
        };
        for (name, s) in props {
            comment(&mut out, &pad, s["description"].as_str().unwrap_or(""));
            let ty = self.ty(s, depth + 1);
            let alias = ALIASES
                .iter()
                .find(|(n, _)| ty.trim_end_matches('?') == "Action" && n == name);
            let ty = optional_if(!needs(name) || alias.is_some(), ty);
            let plain = name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_');
            let key = match plain && !KEYWORDS.contains(&&**name) {
                true => name.clone(),
                false => format!("[{name:?}]"),
            };
            let _ = writeln!(out, "{pad}{key}: {ty},");
            if let Some((_, alias)) = alias {
                // What takes a drop says what it `accepts`.
                let alias = match props.contains_key("accepts") {
                    true => "on_drop",
                    false => alias,
                };
                let _ = writeln!(out, "{pad}{alias}: Action?,");
            }
        }
        out.push_str(&"  ".repeat(depth));
        out.push('}');
        out
    }
}

fn union(mut of: Vec<String>) -> String {
    of.dedup();
    if of.is_empty() || of.iter().any(|t| t == "any") {
        return "any".into();
    }
    match of.len() {
        1 => of.remove(0),
        _ => format!("({})", of.join(" | ")),
    }
}

fn optional_if(optional: bool, ty: String) -> String {
    match optional && ty != "any" && !ty.ends_with('?') {
        true => ty + "?",
        false => ty,
    }
}

fn comment(out: &mut String, pad: &str, text: &str) {
    for line in text.lines() {
        let _ = writeln!(out, "{}", format!("{pad}-- {line}").trim_end());
    }
}

/// A definitions file: the types, and the functions that make nodes, which
/// are globals.
pub fn luau_types() -> String {
    let mut g = SchemaSettings::draft2020_12().into_generator();
    let writer = Writer {
        action: g.subschema_for::<ActionProp>().to_value(),
        bound: g.subschema_for::<Bound>().to_value(),
    };
    let nodes = node_types(&mut g);
    let data = DataModel::json_schema(&mut g).to_value();
    // The props of `ToastText`.
    let notice = g.subschema_for::<Notice>().to_value();
    let defs = g.take_definitions(true);
    let mut out =
        String::from("-- The plugin API of babysit-app. Written by `babysit-app ui types`.\n\n");
    // Those the nodes and the data use.
    let mut used = BTreeSet::new();
    let mut todo: Vec<&Value> = nodes
        .iter()
        .map(|n| &n.props)
        .chain([&data, &notice])
        .collect();
    while let Some(v) = todo.pop() {
        if *v == writer.action || *v == writer.bound {
            continue;
        }
        if let Some(r) = v["$ref"].as_str()
            && let Some((name, schema)) = defs.get_key_value(r.rsplit('/').next().unwrap_or(""))
            && used.insert(name)
        {
            todo.push(schema);
        }
        match v {
            Value::Array(a) => todo.extend(a),
            Value::Object(o) => todo.extend(o.values()),
            _ => {}
        }
    }
    // An action's own type, with functions, is in `api.luau`.
    for (name, schema) in defs
        .iter()
        .filter(|(name, _)| used.contains(name) && *name != "Action")
    {
        comment(&mut out, "", schema["description"].as_str().unwrap_or(""));
        let ty = match &**name {
            // Also `#rrggbb`, and an SVG document.
            "Tint" | "Symbol" => format!("{} | string", writer.ty(schema, 0)),
            _ => writer.ty(schema, 0),
        };
        let _ = writeln!(out, "export type {name} = {ty}\n");
    }
    comment(&mut out, "", "What the app knows (`ctx.data`).");
    let _ = writeln!(out, "export type Data = {}\n", writer.ty(&data, 0));

    comment(
        &mut out,
        "",
        "What a handler gets: every action, and what waits.",
    );
    out.push_str("export type App = AppApi & {\n");
    for a in action::catalog() {
        comment(&mut out, "  ", &a.description);
        let mut args = String::new();
        for arg in &a.args {
            let ty = match &arg.kind {
                action::ArgKind::Text => "string".into(),
                action::ArgKind::Choice { values, .. } => {
                    union(values.iter().map(|v| format!("{v:?}")).collect())
                }
                action::ArgKind::Json => "any".into(),
            };
            let ty = optional_if(!arg.required, ty);
            let _ = write!(
                args,
                "{}{}: {ty}",
                if args.is_empty() { "" } else { ", " },
                arg.name
            );
        }
        let needed = a.args.iter().any(|x| x.required);
        let args = match a.args.is_empty() {
            true => String::new(),
            false => format!("args: {}", optional_if(!needed, format!("{{ {args} }}"))),
        };
        let _ = writeln!(out, "  {}: ({args}) -> (),", a.name);
    }
    out.push_str("}\n\n");
    for n in &nodes {
        comment(&mut out, "", n.about);
        let mut first = String::from(
            "  -- Unique in its component; keeps focus, text and scroll position.\n  id: string,\n  -- Drawn, and given room (default true).\n  visible: boolean?,\n",
        );
        if CONTAINERS.contains(&n.name) {
            first.push_str("  children: Children?,\n");
        }
        if n.name == "layer" {
            first.push_str("  -- Fills the window, also under the safe area.\n");
            first.push_str("  background: (Node | false)?,\n");
        }
        let empty = Map::new();
        let props = n.props["properties"].as_object().unwrap_or(&empty);
        let table = writer.table(props, &n.props["required"], Some(&first), 0);
        let _ = writeln!(out, "declare {}: (props: {table}) -> Node\n", n.name);
    }
    out.push_str(API);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::PRIMITIVES;

    #[test]
    fn every_node_and_action_has_its_type() {
        let mut g = SchemaSettings::draft2020_12().into_generator();
        let mut names: Vec<_> = node_types(&mut g).iter().map(|n| n.name).collect();
        let mut known = PRIMITIVES.to_vec();
        names.sort();
        known.sort();
        assert_eq!(names, known);
        let types = luau_types();
        for a in action::names() {
            assert!(types.contains(&format!("\n  {a}: (")), "{a}");
        }
        for has in [
            "field: (\"query\" | \"hosts\"",
            "on_press: Action?,",
            "declare text: (props: {",
            "all_sessions: ",
            "export type Image = {",
            "export type Length = (number | {",
            "  gap: Length?,",
            "declare px: (n: number) -> Length",
            "  image: Image,",
            "  on_zoom: Action?,",
        ] {
            assert!(types.contains(has), "{has}");
        }
    }

    /// It is Luau.
    #[test]
    fn the_types_parse() {
        let types = luau_types();
        let lua = mlua::Lua::new();
        // An editor takes no file that defines a type twice.
        let mut names = BTreeSet::new();
        for l in types.lines() {
            if let Some(name) = l.strip_prefix("export type ") {
                let name = name.split([' ', '<']).next().unwrap();
                assert!(names.insert(name), "{name} twice");
            }
        }
        // `declare` is of definitions files only.
        if let Err(e) = lua
            .load(types.replace("\ndeclare ", "\nlocal "))
            .into_function()
        {
            panic!("{e}");
        }
    }
}
