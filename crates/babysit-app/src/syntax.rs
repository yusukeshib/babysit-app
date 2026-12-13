//! Syntax highlighting for code the transcript shows (an edit's diff, a
//! file's content), from syntect and bat's syntax collection.
//!
//! The language comes from a file's name (its extension, or names such as
//! `Makefile`). syntect names what it matched with TextMate scopes; they
//! map onto a few roles ([`Role`]) that take Xcode's colors for the
//! appearance (see `Palette::syntax`), so code looks as it does in Xcode.
//!
//! Highlighting runs as the transcript draws, so results are kept per text
//! (a bounded cache): a transcript drawn again does not parse again.

use std::collections::HashMap;
use std::hash::{Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

/// Deserializing the syntax set takes tens of milliseconds: once, on the
/// first highlight.
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// What a run of code is, for its color.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Role {
    Keyword,
    String,
    Comment,
    /// Numbers and other literal constants (`true`, `nil`, characters).
    Number,
    /// Type and class names.
    Type,
    /// Function and method names.
    Function,
}

/// The roles of one line's runs: byte ranges of the line, in order.
pub type LineRoles = Vec<(Range<usize>, Role)>;

/// The syntax for the file named `path` (its extension, else its name),
/// if syntect knows it.
fn find(path: &str) -> Option<&'static SyntaxReference> {
    let name = path.trim().rsplit(['/', '\\']).next()?;
    if name.is_empty() {
        return None;
    }
    let syntaxes = &*SYNTAXES;
    let by_ext = name
        .rsplit_once('.')
        .and_then(|(_, ext)| syntaxes.find_syntax_by_extension(ext));
    // `Makefile`, `Dockerfile`, ... are listed as extensions too.
    by_ext.or_else(|| syntaxes.find_syntax_by_extension(name))
}

/// The role of the innermost scope that has one.
fn role(stack: &ScopeStack) -> Option<Role> {
    static PREFIXES: LazyLock<Vec<(Scope, Role)>> = LazyLock::new(|| {
        [
            ("comment", Role::Comment),
            ("string", Role::String),
            ("constant.numeric", Role::Number),
            ("constant.language", Role::Number),
            ("constant.character", Role::Number),
            ("entity.name.function", Role::Function),
            ("support.function", Role::Function),
            ("entity.name.type", Role::Type),
            ("entity.name.class", Role::Type),
            ("entity.name.struct", Role::Type),
            ("entity.name.enum", Role::Type),
            ("support.type", Role::Type),
            ("support.class", Role::Type),
            ("storage.type", Role::Keyword),
            ("storage.modifier", Role::Keyword),
            ("keyword", Role::Keyword),
        ]
        .into_iter()
        .filter_map(|(s, r)| Scope::new(s).ok().map(|s| (s, r)))
        .collect()
    });
    stack.as_slice().iter().rev().find_map(|scope| {
        PREFIXES
            .iter()
            .find(|(prefix, _)| prefix.is_prefix_of(*scope))
            .map(|(_, r)| *r)
    })
}

/// Highlights consecutive lines of one piece of code: a construct that
/// spans lines (a block comment, a string) carries on to the next.
pub struct Highlighter {
    state: ParseState,
    stack: ScopeStack,
}

impl Highlighter {
    /// A highlighter for the file named `path`; `None` for a language
    /// syntect does not know.
    pub fn for_file(path: &str) -> Option<Self> {
        find(path).map(|syntax| Self {
            state: ParseState::new(syntax),
            stack: ScopeStack::new(),
        })
    }

    /// The roles of `line` (without its newline), continuing from the
    /// lines before it.
    pub fn line(&mut self, line: &str) -> LineRoles {
        let text = format!("{line}\n");
        let Ok(ops) = self.state.parse_line(&text, &SYNTAXES) else {
            return Vec::new();
        };
        let mut out: LineRoles = Vec::new();
        let mut at = 0;
        let mut push = |range: Range<usize>, role: Option<Role>| {
            let range = range.start.min(line.len())..range.end.min(line.len());
            let Some(role) = role.filter(|_| !range.is_empty()) else {
                return;
            };
            match out.last_mut() {
                Some((last, r)) if *r == role && last.end == range.start => last.end = range.end,
                _ => out.push((range, role)),
            }
        };
        for (offset, op) in ops {
            push(at..offset, role(&self.stack));
            if self.stack.apply(&op).is_err() {
                return out;
            }
            at = offset;
        }
        push(at..text.len(), role(&self.stack));
        out
    }
}

/// Results kept: beyond this many texts the cache starts again.
const CACHE_TEXTS: usize = 512;

type Cache = HashMap<u64, Arc<Vec<LineRoles>>>;

static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(Mutex::default);

fn key(parts: &[&str]) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    parts.hash(&mut h);
    h.finish()
}

/// The roles of each line of `code` (the content of the file named
/// `path`, or a part of it), or `None` for a language syntect does not
/// know. Kept, so the same text is parsed once.
pub fn code(path: &str, code: &str) -> Option<Arc<Vec<LineRoles>>> {
    find(path)?;
    cached(key(&["code", path, code]), || {
        let mut h = Highlighter::for_file(path)?;
        Some(code.lines().map(|l| h.line(l)).collect())
    })
}

/// The roles of each line of `diff` (lines `- old` / `+ new` / other, in
/// groups of removed and added lines, see `edit_diff`), for the code after
/// each line's two-character marker, or `None` for a language syntect does
/// not know. The removed and the added lines of an edit are each one piece
/// of code; a line of neither starts both again.
pub fn diff(path: &str, diff: &str) -> Option<Arc<Vec<LineRoles>>> {
    find(path)?;
    cached(key(&["diff", path, diff]), || {
        let mut old = Highlighter::for_file(path)?;
        let mut new = Highlighter::for_file(path)?;
        let lines = diff
            .lines()
            .map(|l| {
                let (h, code) = match l.split_at_checked(2) {
                    Some(("- ", code)) => (&mut old, code),
                    Some(("+ ", code)) => (&mut new, code),
                    _ => {
                        old = Highlighter::for_file(path).expect("found above");
                        new = Highlighter::for_file(path).expect("found above");
                        return Vec::new();
                    }
                };
                h.line(code)
                    .into_iter()
                    .map(|(r, role)| (r.start + 2..r.end + 2, role))
                    .collect()
            })
            .collect();
        Some(lines)
    })
}

fn cached(key: u64, make: impl FnOnce() -> Option<Vec<LineRoles>>) -> Option<Arc<Vec<LineRoles>>> {
    if let Some(hit) = CACHE.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return Some(hit);
    }
    let made = Arc::new(make()?);
    if let Ok(mut c) = CACHE.lock() {
        if c.len() >= CACHE_TEXTS {
            c.clear();
        }
        c.insert(key, made.clone());
    }
    Some(made)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn roles_of<'a>(line: &'a str, roles: &LineRoles) -> Vec<(&'a str, Role)> {
        roles
            .iter()
            .map(|(r, role)| (&line[r.clone()], *role))
            .collect()
    }

    #[test]
    fn rust_lines_get_keyword_string_and_comment_roles() {
        let mut h = Highlighter::for_file("src/main.rs").expect("rust");
        let line = r#"let s = "hi"; // note"#;
        let got = roles_of(line, &h.line(line));
        assert!(got.contains(&("let", Role::Keyword)), "{got:?}");
        assert!(
            got.iter()
                .any(|(t, r)| t.contains("hi") && *r == Role::String),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(t, r)| t.contains("note") && *r == Role::Comment),
            "{got:?}"
        );
    }

    #[test]
    fn a_block_comment_carries_on_to_the_next_line() {
        let mut h = Highlighter::for_file("a.c").expect("c");
        h.line("/* start");
        let line = "still comment */ int x;";
        let got = roles_of(line, &h.line(line));
        assert_eq!(
            got.first(),
            Some(&("still comment */", Role::Comment)),
            "{got:?}"
        );
        assert!(got.contains(&("int", Role::Keyword)), "{got:?}");
    }

    #[test]
    fn languages_come_from_the_extension_or_the_name() {
        assert!(Highlighter::for_file("x/y.py").is_some());
        assert!(Highlighter::for_file("Makefile").is_some());
        assert!(Highlighter::for_file("notes.unknown-ext").is_none());
        assert!(Highlighter::for_file("").is_none());
        assert!(code("a.unknown-ext", "x").is_none());
    }

    #[test]
    fn diff_lines_are_highlighted_after_their_marker() {
        let d = "- let a = 1;\n+ let b = 2;\n\n- fn f() {}";
        let lines = diff("lib.rs", d).expect("rust");
        assert_eq!(lines.len(), 4);
        let first = d.lines().next().unwrap();
        assert!(roles_of(first, &lines[0]).contains(&("let", Role::Keyword)));
        assert!(lines[2].is_empty(), "the gap between edits");
        // Kept: the same text is the same result.
        assert!(Arc::ptr_eq(&lines, &diff("lib.rs", d).unwrap()));
    }
}
