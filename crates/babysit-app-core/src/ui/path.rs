//! Paths into the app data model: `$.current.items` (or `item.x`, in the
//! list item a component draws), as nodes keep them for data they show
//! live ([`super::model::Bound`]). Missing values are `null`.
//!
//! ```text
//! path    := root segment*
//! root    := "$" | "item"
//! segment := "." name | "[" digits "]"
//! ```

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
}

impl<'a> Scope<'a> {
    pub fn new(data: &'a Value) -> Self {
        Self {
            data,
            item: None,
            input: None,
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
            Root::Data => match (scope.input, segments.first()) {
                (Some(input), Some(Segment::Key(k))) if k == "input" => {
                    segments = &segments[1..];
                    input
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
    }
}
