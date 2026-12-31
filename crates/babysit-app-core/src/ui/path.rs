//! Bindings: a small path language over the app data model and `{{ path }}`
//! string interpolation. No general expressions.
//!
//! ```text
//! path      := root segment*
//! root      := "$" | "item"
//! segment   := "." name | "[" digits "]"
//! condition := "!"? path
//! ```
//!
//! `$` is the app data model (see [`super::DataModel`]); `item` is the
//! transcript item a template is rendering. Missing values evaluate to
//! `null`.

use serde_json::Value;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Root {
    Data,
    Item,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Key(String),
    Index(usize),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Path {
    pub root: Root,
    pub segments: Vec<Segment>,
}

/// The data a binding is evaluated against.
#[derive(Debug, Clone, Copy)]
pub struct Scope<'a> {
    pub data: &'a Value,
    pub item: Option<&'a Value>,
    /// Overrides `$.input` (the live input values), so callers need not
    /// copy the whole data model to add them.
    pub input: Option<&'a Value>,
    /// `$.drag`: the item dropped, while a `drop` action runs.
    pub drag: Option<&'a Value>,
}

impl<'a> Scope<'a> {
    pub fn new(data: &'a Value) -> Self {
        Self {
            data,
            item: None,
            input: None,
            drag: None,
        }
    }
    pub fn with_drag(self, drag: &'a Value) -> Self {
        Self {
            drag: Some(drag),
            ..self
        }
    }
    pub fn with_input(self, input: &'a Value) -> Self {
        Self {
            input: Some(input),
            ..self
        }
    }
    pub fn with_item(self, item: &'a Value) -> Self {
        Self {
            item: Some(item),
            ..self
        }
    }
}

static NULL: Value = Value::Null;

impl Path {
    pub fn parse(s: &str) -> Result<Path, String> {
        let s = s.trim();
        let (root, mut rest) = if let Some(r) = s.strip_prefix('$') {
            (Root::Data, r)
        } else if let Some(r) = s.strip_prefix("item") {
            (Root::Item, r)
        } else {
            return Err(format!("path `{s}` must start with `$` or `item`"));
        };
        let mut segments = Vec::new();
        while !rest.is_empty() {
            if let Some(r) = rest.strip_prefix('.') {
                let end = r
                    .find(|c: char| !(c.is_ascii_alphanumeric() || c == '_' || c == '-'))
                    .unwrap_or(r.len());
                if end == 0 {
                    return Err(format!("empty key in path `{s}`"));
                }
                segments.push(Segment::Key(r[..end].to_owned()));
                rest = &r[end..];
            } else if let Some(r) = rest.strip_prefix('[') {
                let end = r
                    .find(']')
                    .ok_or_else(|| format!("unclosed `[` in path `{s}`"))?;
                let n = r[..end]
                    .parse::<usize>()
                    .map_err(|_| format!("index `{}` in path `{s}` is not a number", &r[..end]))?;
                segments.push(Segment::Index(n));
                rest = &r[end + 1..];
            } else {
                return Err(format!("unexpected `{rest}` in path `{s}`"));
            }
        }
        Ok(Path { root, segments })
    }

    pub fn first_key(&self) -> Option<&str> {
        match self.segments.first() {
            Some(Segment::Key(k)) => Some(k),
            _ => None,
        }
    }

    pub fn eval<'a>(&self, scope: Scope<'a>) -> &'a Value {
        let mut segments = self.segments.as_slice();
        let mut v = match self.root {
            Root::Data => match (scope.input, scope.drag, segments.first()) {
                (Some(input), _, Some(Segment::Key(k))) if k == "input" => {
                    segments = &segments[1..];
                    input
                }
                (_, Some(drag), Some(Segment::Key(k))) if k == "drag" => {
                    segments = &segments[1..];
                    drag
                }
                _ => scope.data,
            },
            Root::Item => match scope.item {
                Some(i) => i,
                None => return &NULL,
            },
        };
        for seg in segments {
            v = match seg {
                Segment::Key(k) => v.get(k.as_str()).unwrap_or(&NULL),
                Segment::Index(i) => v.get(*i).unwrap_or(&NULL),
            };
        }
        v
    }
}

/// Evaluates a path string; invalid paths evaluate to `null`.
pub fn eval<'a>(path: &str, scope: Scope<'a>) -> &'a Value {
    match Path::parse(path) {
        Ok(p) => p.eval(scope),
        Err(_) => &NULL,
    }
}

pub fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(_) => true,
    }
}

/// Starts a string that is shown as it is, whatever is in it: what a script
/// made (a definition's strings are templates).
pub const LITERAL: char = '\u{1}';

/// Conditions that always or never hold.
pub const ALWAYS: &str = "\u{1}1";
pub const NEVER: &str = "\u{1}0";

/// `s` as a string that is shown as it is.
pub fn literal(s: &str) -> String {
    format!("{LITERAL}{s}")
}

/// A condition: a path, optionally negated with a leading `!`.
pub fn parse_condition(s: &str) -> Result<(bool, Path), String> {
    let s = s.trim();
    match s.strip_prefix('!') {
        Some(rest) => Ok((true, Path::parse(rest)?)),
        None => Ok((false, Path::parse(s)?)),
    }
}

pub fn condition(s: &str, scope: Scope<'_>) -> bool {
    if s.starts_with(LITERAL) {
        return s == ALWAYS;
    }
    match parse_condition(s) {
        Ok((neg, p)) => truthy(p.eval(scope)) != neg,
        Err(_) => false,
    }
}

/// A piece of an interpolated string.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Piece {
    Lit(String),
    Path(Path),
}

/// Parses `"text {{ path }} more"`. `{{` without a closing `}}` is an error.
pub fn parse_template(s: &str) -> Result<Vec<Piece>, String> {
    if let Some(s) = s.strip_prefix(LITERAL) {
        return Ok(vec![Piece::Lit(s.to_owned())]);
    }
    let mut out = Vec::new();
    let mut rest = s;
    while let Some(start) = rest.find("{{") {
        if start > 0 {
            out.push(Piece::Lit(rest[..start].to_owned()));
        }
        let after = &rest[start + 2..];
        let end = after
            .find("}}")
            .ok_or_else(|| format!("unclosed `{{{{` in `{s}`"))?;
        out.push(Piece::Path(Path::parse(&after[..end])?));
        rest = &after[end + 2..];
    }
    if !rest.is_empty() {
        out.push(Piece::Lit(rest.to_owned()));
    }
    Ok(out)
}

fn display(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Interpolates `{{ path }}` placeholders. On a syntax error the template is
/// returned unchanged (validation reports it).
pub fn interpolate(s: &str, scope: Scope<'_>) -> String {
    match parse_template(s) {
        Ok(pieces) => pieces
            .iter()
            .map(|p| match p {
                Piece::Lit(l) => l.clone(),
                Piece::Path(p) => display(p.eval(scope)),
            })
            .collect(),
        Err(_) => s.to_owned(),
    }
}

/// Interpolates every string inside a JSON template. A string that is
/// exactly one `{{ path }}` takes the bound value with its JSON type.
pub fn interpolate_value(v: &Value, scope: Scope<'_>) -> Value {
    match v {
        Value::String(s) => match parse_template(s) {
            Ok(pieces) if pieces.len() == 1 && matches!(pieces[0], Piece::Path(_)) => {
                let Piece::Path(p) = &pieces[0] else {
                    unreachable!()
                };
                p.eval(scope).clone()
            }
            _ => Value::String(interpolate(s, scope)),
        },
        Value::Array(a) => Value::Array(a.iter().map(|x| interpolate_value(x, scope)).collect()),
        Value::Object(o) => Value::Object(
            o.iter()
                .map(|(k, x)| (k.clone(), interpolate_value(x, scope)))
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn paths() {
        let data = json!({"current": {"items": [{"text": "a"}, {"text": "b"}], "streaming": true}});
        let item = json!({"kind": "user", "text": "hello"});
        let s = Scope::new(&data).with_item(&item);
        assert_eq!(eval("$.current.items[1].text", s), "b");
        assert_eq!(eval("$.current.nope.deeper", s), &Value::Null);
        assert_eq!(eval("item.text", s), "hello");
        assert!(Path::parse("current.x").is_err());
        assert!(Path::parse("$.a[x]").is_err());
        assert!(Path::parse("$.").is_err());
        assert!(condition("$.current.streaming", s));
        assert!(!condition("!$.current.streaming", s));
        assert!(!condition("$.current.missing", s));
    }

    #[test]
    fn interpolation() {
        let data = json!({"session": {"id": "abc", "host": "ts://h"}, "n": 3});
        let s = Scope::new(&data);
        assert_eq!(
            interpolate("{{ $.session.id }} on {{$.session.host}} ({{ $.n }})", s),
            "abc on ts://h (3)"
        );
        assert_eq!(interpolate("no placeholders", s), "no placeholders");
        assert!(parse_template("{{ $.x ").is_err());
        assert_eq!(
            interpolate_value(
                &json!({"type": "x", "n": "{{ $.n }}", "s": "id={{ $.session.id }}"}),
                s
            ),
            json!({"type": "x", "n": 3, "s": "id=abc"})
        );
    }
}
