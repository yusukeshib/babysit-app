//! Syntax highlighting for code the transcript shows (an edit's diff, a
//! file's content), from syntect and bat's syntax collection.
//!
//! The language comes from a file's name (its extension, or names such as
//! `Makefile`). syntect names what it matched with TextMate scopes; they
//! map onto a few roles ([`Role`]) that take Xcode's colors for the
//! appearance (see `Palette::syntax`), so code looks as it does in Xcode.
//!
//! Highlighting runs as the transcript draws, so results are kept per text
//! (a bounded cache): a transcript drawn again does not parse again. Text
//! too large to parse while a frame waits ([`too_large`]: over
//! [`MAX_TEXT`] in all, or a line over [`MAX_LINE`], as minified code
//! has) is not highlighted, nor are its changed words compared: it shows
//! plain. The syntax set loads on a thread of its own at startup
//! ([`preload`]), not on the main thread at the first highlight.

use std::collections::HashMap;
use std::hash::{Hash as _, Hasher as _};
use std::ops::Range;
use std::sync::{Arc, LazyLock, Mutex};

use syntect::parsing::{ParseState, Scope, ScopeStack, SyntaxReference, SyntaxSet};

/// Deserializing the syntax set takes tens of milliseconds: once, by
/// [`preload`] (or by the first highlight, which waits for a load under
/// way).
static SYNTAXES: LazyLock<SyntaxSet> = LazyLock::new(two_face::syntax::extra_newlines);

/// Loads the syntax set on a thread of its own, so the first transcript
/// with code does not wait for it on the main thread. Called once at
/// startup.
pub fn preload() {
    let spawned = std::thread::Builder::new()
        .name("syntaxes".into())
        .spawn(|| {
            LazyLock::force(&SYNTAXES);
        });
    if let Err(e) = spawned {
        eprintln!("babysit-app: syntaxes load at the first highlight: {e}");
    }
}

/// Text longer than this (bytes) is not highlighted: syntect parses on
/// the main thread as the transcript draws.
const MAX_TEXT: usize = 256 * 1024;

/// Text with a line longer than this (bytes) is not highlighted: a long
/// line (minified code, a data blob) is where syntect's regexes are
/// slowest.
const MAX_LINE: usize = 4096;

/// Whether `text` is too large to highlight (see [`MAX_TEXT`] and
/// [`MAX_LINE`]).
fn too_large(text: &str) -> bool {
    text.len() > MAX_TEXT || text.split('\n').any(|l| l.len() > MAX_LINE)
}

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
    /// URLs (a Markdown link's target).
    Link,
}

/// The roles of one line's runs: byte ranges of the line, in order.
pub type LineRoles = Vec<(Range<usize>, Role)>;

/// Byte ranges of each line of a text.
pub type LineRanges = Vec<Vec<Range<usize>>>;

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
            // Markdown: headings as keywords, code as strings, quotes as
            // comments, link targets as URLs.
            ("markup.heading", Role::Keyword),
            ("markup.raw", Role::String),
            ("markup.quote", Role::Comment),
            ("markup.underline.link", Role::Link),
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
/// know or text [`too_large`] to highlight. Kept, so the same text is
/// parsed once.
pub fn code(path: &str, code: &str) -> Option<Arc<Vec<LineRoles>>> {
    if too_large(code) {
        return None;
    }
    find(path)?;
    cached(key(&["code", path, code]), || {
        let mut h = Highlighter::for_file(path)?;
        Some(code.lines().map(|l| h.line(l)).collect())
    })
}

/// The roles of each line of `diff` (lines `- old` / `+ new` / `  both`,
/// edits apart by a blank line, see `edit_diff`), for the code after each
/// line's two-character marker, or `None` for a language syntect does not
/// know or text [`too_large`] to highlight. The old text (removed and
/// context lines) and the new one (added and context lines) of an edit
/// are each one piece of code; a blank line starts both again.
pub fn diff(path: &str, diff: &str) -> Option<Arc<Vec<LineRoles>>> {
    if too_large(diff) {
        return None;
    }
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
                    // Context: a line both texts have, in both.
                    Some(("  ", code)) => {
                        old.line(code);
                        (&mut new, code)
                    }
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

/// The changed words of each line of `diff` (as for [`diff`]): byte
/// ranges of the line. In each run of removed lines followed by added
/// ones, the n-th removed line and the n-th added line are compared word
/// by word; what only one of them has is changed. Lines with little in
/// common (or without a partner) have none: the whole line is the change.
/// A diff [`too_large`] to highlight has none either.
pub fn word_changes(diff: &str) -> Arc<LineRanges> {
    static WORDS: LazyLock<Mutex<HashMap<u64, Arc<LineRanges>>>> = LazyLock::new(Mutex::default);
    if too_large(diff) {
        return Arc::default();
    }
    let key = key(&["words", diff]);
    if let Some(hit) = WORDS.lock().ok().and_then(|c| c.get(&key).cloned()) {
        return hit;
    }
    let lines: Vec<&str> = diff.lines().collect();
    let mut out = vec![Vec::new(); lines.len()];
    let marked = |i: usize, m: &str| lines.get(i).is_some_and(|l| l.starts_with(m));
    let mut i = 0;
    while i < lines.len() {
        if !marked(i, "- ") {
            i += 1;
            continue;
        }
        let removed = i;
        while marked(i, "- ") {
            i += 1;
        }
        let added = i;
        while marked(i, "+ ") {
            i += 1;
        }
        for k in 0..(added - removed).min(i - added) {
            let (o, n) = (removed + k, added + k);
            let (old, new) = word_diff(&lines[o][2..], &lines[n][2..]);
            out[o] = old.into_iter().map(|r| r.start + 2..r.end + 2).collect();
            out[n] = new.into_iter().map(|r| r.start + 2..r.end + 2).collect();
        }
    }
    let made = Arc::new(out);
    if let Ok(mut c) = WORDS.lock() {
        if c.len() >= CACHE_TEXTS {
            c.clear();
        }
        c.insert(key, made.clone());
    }
    made
}

/// `s` as the tokens a word diff compares: runs of letters, digits and
/// `_` (identifiers, numbers), runs of white space, and every other
/// character on its own (punctuation), so `item.file` and
/// `item.preview_file` differ in one token.
fn tokens(s: &str) -> Vec<&str> {
    #[derive(PartialEq)]
    enum Class {
        Word,
        Space,
        Other,
    }
    let class = |c: char| {
        if c.is_alphanumeric() || c == '_' {
            Class::Word
        } else if c.is_whitespace() {
            Class::Space
        } else {
            Class::Other
        }
    };
    let mut out = Vec::new();
    let mut start = 0;
    let mut prev: Option<Class> = None;
    for (i, c) in s.char_indices() {
        let k = class(c);
        let joins = prev.as_ref().is_some_and(|p| *p == k && k != Class::Other);
        if !joins && i > start {
            out.push(&s[start..i]);
            start = i;
        }
        prev = Some(k);
    }
    if start < s.len() {
        out.push(&s[start..]);
    }
    out
}

/// What only `old` and only `new` have, word by word (byte ranges of
/// each); none when they have too little in common for that to help.
fn word_diff(old: &str, new: &str) -> (Vec<Range<usize>>, Vec<Range<usize>>) {
    let (old_tokens, new_tokens) = (tokens(old), tokens(new));
    let d = similar::TextDiff::from_slices(&old_tokens, &new_tokens);
    if d.ratio() < 0.4 {
        return (Vec::new(), Vec::new());
    }
    let (mut o, mut n) = (0, 0);
    let (mut olds, mut news): (Vec<Range<usize>>, Vec<Range<usize>>) = (Vec::new(), Vec::new());
    let push = |v: &mut Vec<Range<usize>>, r: Range<usize>| match v.last_mut() {
        Some(last) if last.end == r.start => last.end = r.end,
        _ => v.push(r),
    };
    for c in d.iter_all_changes() {
        let len = c.value().len();
        match c.tag() {
            similar::ChangeTag::Equal => {
                o += len;
                n += len;
            }
            similar::ChangeTag::Delete => {
                push(&mut olds, o..o + len);
                o += len;
            }
            similar::ChangeTag::Insert => {
                push(&mut news, n..n + len);
                n += len;
            }
        }
    }
    (olds, news)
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
    fn markdown_lines_get_heading_code_and_link_roles() {
        let mut h = Highlighter::for_file("docs/design.md").expect("markdown");
        let line = "## Uses";
        let got = roles_of(line, &h.line(line));
        assert!(
            got.iter()
                .any(|(t, r)| t.contains("Uses") && *r == Role::Keyword),
            "{got:?}"
        );
        h.line("");
        let line = "Run `cargo test`, see [docs](https://example.com).";
        let got = roles_of(line, &h.line(line));
        assert!(
            got.iter()
                .any(|(t, r)| t.contains("cargo test") && *r == Role::String),
            "{got:?}"
        );
        assert!(
            got.iter()
                .any(|(t, r)| t.contains("example.com") && *r == Role::Link),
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
    fn changed_words_of_paired_lines() {
        let d = "  keep\n- \"language\": \"{{ item.file }}\",\n+ \"language\": \"{{ item.preview_file }}\",\n+ extra";
        let w = word_changes(d);
        let lines: Vec<&str> = d.lines().collect();
        let words = |i: usize| -> Vec<&str> { w[i].iter().map(|r| &lines[i][r.clone()]).collect() };
        assert!(words(0).is_empty(), "context");
        assert_eq!(words(1), ["file"]);
        assert_eq!(words(2), ["preview_file"]);
        assert!(words(3).is_empty(), "no partner: the whole line");
        // Nothing in common: no words.
        let w = word_changes("- alpha beta\n+ gamma delta");
        assert!(w[0].is_empty() && w[1].is_empty());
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

    #[test]
    fn large_text_is_not_highlighted() {
        // At the limits: highlighted.
        let line = "x".repeat(MAX_LINE);
        assert!(code("a.rs", &line).is_some());
        let lines = format!("{line}\n").repeat(MAX_TEXT / (MAX_LINE + 1));
        assert!(!too_large(&lines) && lines.len() + MAX_LINE > MAX_TEXT);
        // A line over the limit, or the text over it: plain.
        let long = format!("let a = 1;\n{line}x");
        assert!(code("a.rs", &long).is_none());
        let many = format!("{lines}{line}");
        assert!(code("a.rs", &many).is_none());
        let d = format!("- let a = 1;\n+ {line}x");
        assert!(diff("a.rs", &d).is_none());
        assert!(word_changes(&d).is_empty());
    }
}
