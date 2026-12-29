//! Markdown source preprocessing for the `markdown` primitive.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

use markdown::ParseOptions;
use markdown::mdast::Node;

/// The fence a line opens or closes: its character and length.
fn fence(line: &str) -> Option<(char, usize)> {
    let indent = line.len() - line.trim_start_matches(' ').len();
    if indent > 3 {
        return None;
    }
    let rest = &line[indent..];
    let c = rest.chars().next().filter(|c| *c == '`' || *c == '~')?;
    let n = rest.chars().take_while(|x| *x == c).count();
    (n >= 3).then_some((c, n))
}

/// Turns single newlines into hard line breaks (two trailing spaces), so
/// text written with line breaks keeps them. Fenced code blocks, lines
/// indented as code (four spaces or a tab, not right after a line of text,
/// which they would continue), blank lines and lines that already end in a
/// hard break are left alone.
pub fn hard_breaks(src: &str) -> String {
    let lines: Vec<&str> = src.split('\n').collect();
    let mut out = String::with_capacity(src.len() + lines.len() * 2);
    let mut open: Option<(char, usize)> = None;
    // Whether an indented line here would be code: it cannot interrupt a
    // paragraph.
    let mut code_may_start = true;
    for (i, raw) in lines.iter().enumerate() {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        let cr = line.len() != raw.len();
        let mut add = false;
        match (open, fence(line)) {
            (Some((c, n)), Some((c2, n2)))
                if c == c2 && n2 >= n && line.trim().chars().all(|x| x == c) =>
            {
                open = None;
            }
            (Some(_), _) => {}
            (None, Some(f)) => open = Some(f),
            (None, None) => {
                let next = lines.get(i + 1).map(|l| l.trim_end_matches('\r'));
                let blank = line.trim().is_empty();
                let code = code_may_start && (line.starts_with("    ") || line.starts_with('\t'));
                code_may_start = blank || code;
                add = !code
                    && !blank
                    && !line.ends_with("  ")
                    && !line.ends_with('\\')
                    && next.is_some_and(|n| !n.trim().is_empty() && fence(n).is_none());
            }
        }
        out.push_str(line);
        if add {
            out.push_str("  ");
        }
        if cr {
            out.push('\r');
        }
        if i + 1 < lines.len() {
            out.push('\n');
        }
    }
    out
}

/// Passes of [`literal_markup`] before it escapes all it still finds at once.
const LITERAL_PASSES: usize = 8;

/// Escapes what a Markdown view would leave out, so it shows as written: HTML
/// tags and comments (`Vec<String>`, `<system>`), and link and footnote
/// definitions nothing refers to. Code is left alone, and so is `<br>`, which
/// shows as the line break it is. The view's own parser finds them, so both
/// agree on what is code.
pub fn literal_markup(src: &str) -> Cow<'_, str> {
    let mut out = Cow::Borrowed(src);
    // Escaped markup is parsed as Markdown in turn, which can hold more of
    // it: a tag's block takes in the tags on its later lines.
    for pass in 0.. {
        if !may_hide(&out) {
            break;
        }
        let Some(root) = parse(&out) else { break };
        let mut at = Vec::new();
        html_escapes(&root, &out, pass >= LITERAL_PASSES, &mut at);
        definition_escapes(&root, &out, &mut at);
        at.sort_unstable();
        at.dedup();
        if at.is_empty() {
            break;
        }
        let mut next = String::with_capacity(out.len() + at.len());
        let mut from = 0;
        for i in at {
            next.push_str(&out[from..i]);
            next.push('\\');
            from = i;
        }
        next.push_str(&out[from..]);
        out = Cow::Owned(next);
    }
    out
}

/// A cheap test that spares most texts the parse.
fn may_hide(src: &str) -> bool {
    src.contains("]:")
        || src.as_bytes().windows(2).any(|w| {
            w[0] == b'<' && (w[1].is_ascii_alphabetic() || matches!(w[1], b'/' | b'!' | b'?'))
        })
}

/// Parses as GPUI Kit's text view does. It takes `$...$` for text (no plugin
/// claims math) but shows a `$$` block as code. `None` when the parser fails
/// or panics (wooorm/markdown-rs#275): the view then shows the source as is.
fn parse(src: &str) -> Option<Node> {
    let mut options = ParseOptions::gfm();
    options.constructs.math_flow = true;
    let parse = || markdown::to_mdast(src, &options).ok();
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(parse)).ok()?
}

fn is_line_break(html: &str) -> bool {
    html.trim()
        .strip_prefix('<')
        .and_then(|s| s.strip_suffix('>'))
        .is_some_and(|s| {
            s.trim_end_matches('/')
                .trim_end()
                .eq_ignore_ascii_case("br")
        })
}

/// The `<` to escape in each HTML node: its first, and in a block also the
/// ones that start its later lines (outside fenced code, where the backslash
/// would show). With `all`, every one.
fn html_escapes(node: &Node, src: &str, all: bool, at: &mut Vec<usize>) {
    if let (Node::Html(html), Some(pos)) = (node, node.position()) {
        if is_line_break(&html.value) {
            return;
        }
        let (start, end) = (pos.start.offset, pos.end.offset);
        let Some(text) = src.get(start..end) else {
            return;
        };
        if all {
            at.extend(
                text.match_indices('<')
                    .map(|(i, _)| start + i)
                    .filter(|&i| !escaped(src, i)),
            );
            return;
        }
        let mut open: Option<(char, usize)> = None;
        let mut offset = start;
        for (n, line) in text.split_inclusive('\n').enumerate() {
            let body = line.trim_start_matches(' ');
            let indent = line.len() - body.len();
            match (open, fence(line)) {
                (Some((c, n)), Some((c2, n2))) if c == c2 && n2 >= n => open = None,
                (None, Some(f)) => open = Some(f),
                (None, None) if body.starts_with('<') && (n == 0 || indent < 4) => {
                    if !is_line_break(body) {
                        at.push(offset + indent);
                    }
                }
                _ => {}
            }
            offset += line.len();
        }
        return;
    }
    for child in node.children().into_iter().flatten() {
        html_escapes(child, src, all, at);
    }
}

/// Whether the byte at `i` follows an odd run of backslashes.
fn escaped(src: &str, i: usize) -> bool {
    let run = src.as_bytes()[..i]
        .iter()
        .rev()
        .take_while(|b| **b == b'\\')
        .count();
    run % 2 == 1
}

/// The links, images and footnotes a tree refers to, and its definitions.
#[derive(Default)]
struct References {
    links: HashSet<String>,
    notes: HashSet<String>,
    /// Identifier and offset, in order.
    link_defs: Vec<(String, usize)>,
    /// Also the footnotes the note's own text refers to.
    note_defs: Vec<(String, usize, HashSet<String>)>,
}

impl References {
    /// `note` is the footnote definition (its index) `node` is in.
    fn collect(&mut self, node: &Node, note: Option<usize>) {
        let offset = node.position().map_or(0, |p| p.start.offset);
        let mut note = note;
        match node {
            Node::LinkReference(r) => {
                self.links.insert(r.identifier.clone());
            }
            Node::ImageReference(r) => {
                self.links.insert(r.identifier.clone());
            }
            Node::FootnoteReference(r) => {
                match note {
                    Some(i) => self.note_defs[i].2.insert(r.identifier.clone()),
                    None => self.notes.insert(r.identifier.clone()),
                };
            }
            Node::Definition(d) => self.link_defs.push((d.identifier.clone(), offset)),
            Node::FootnoteDefinition(d) => {
                note = Some(self.note_defs.len());
                self.note_defs
                    .push((d.identifier.clone(), offset, HashSet::new()));
            }
            _ => {}
        }
        for child in node.children().into_iter().flatten() {
            self.collect(child, note);
        }
    }
}

/// The `[` of each definition the view does not use: nothing shown refers to
/// it, or an earlier one has its name.
fn definition_escapes(root: &Node, src: &str, at: &mut Vec<usize>) {
    let mut refs = References::default();
    refs.collect(root, None);

    let mut first: HashMap<&str, usize> = HashMap::new();
    for (i, (id, ..)) in refs.note_defs.iter().enumerate() {
        first.entry(id).or_insert(i);
    }
    // A footnote shows when the text refers to it, or a footnote that shows.
    let mut shown = HashSet::new();
    let mut todo: Vec<&str> = refs.notes.iter().map(String::as_str).collect();
    while let Some(id) = todo.pop() {
        if let Some(&i) = first.get(id)
            && shown.insert(i)
        {
            todo.extend(refs.note_defs[i].2.iter().map(String::as_str));
        }
    }
    let notes = refs.note_defs.iter().enumerate();
    let notes = notes.filter(|(i, _)| !shown.contains(i)).map(|(_, d)| d.1);

    let mut seen = HashSet::new();
    let links = refs.link_defs.iter();
    let links = links.filter(|(id, _)| !(seen.insert(id) && refs.links.contains(id)));

    for offset in notes.chain(links.map(|d| d.1)) {
        if let Some(i) = src.get(offset..).and_then(|s| s.find('[')) {
            at.push(offset + i);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn single_newlines_become_hard_breaks() {
        assert_eq!(hard_breaks("a\nb\n\nc"), "a  \nb\n\nc");
        assert_eq!(hard_breaks("a  \nb\\\nc"), "a  \nb\\\nc");
        assert_eq!(hard_breaks("- x\n- y\n"), "- x  \n- y\n");
        assert_eq!(hard_breaks("a\r\nb"), "a  \r\nb");
        assert_eq!(hard_breaks(""), "");
    }

    #[test]
    fn code_is_left_alone() {
        let src = "text\n```rust\nlet a = 1;\nlet b = 2;\n```\nafter\nmore";
        assert_eq!(
            hard_breaks(src),
            "text\n```rust\nlet a = 1;\nlet b = 2;\n```\nafter  \nmore"
        );
        // A longer fence is closed only by a fence at least as long.
        let src = "````\na\n```\nb\n````\nc\nd";
        assert_eq!(hard_breaks(src), "````\na\n```\nb\n````\nc  \nd");
        assert_eq!(
            hard_breaks("p\n\n    code\n    more"),
            "p\n\n    code\n    more"
        );
    }

    #[test]
    fn an_indented_line_after_text_keeps_its_break() {
        assert_eq!(hard_breaks("a:\n    b\n    c"), "a:  \n    b  \n    c");
    }

    #[test]
    fn html_shows_as_written() {
        for (src, want) in [
            (
                "use <foo> and Vec<String> </div> end",
                r"use \<foo> and Vec\<String> \</div> end",
            ),
            ("<system>\nx\n</system>\ny", "\\<system>\nx\n\\</system>\ny"),
            ("<!-- c --> after", r"\<!-- c --> after"),
            (
                "<details><summary>S</summary>t</details>",
                r"\<details>\<summary>S\</summary>t\</details>",
            ),
            ("- a\n\n  <b>x</b>", "- a\n\n  \\<b>x\\</b>"),
            ("| a |\n|---|\n| <T> |", "| a |\n|---|\n| \\<T> |"),
            ("costs $5 <b> $6", r"costs $5 \<b> $6"),
            (r"\\<foo>", r"\\\<foo>"),
        ] {
            assert_eq!(literal_markup(src), want, "{src}");
        }
    }

    #[test]
    fn code_links_and_line_breaks_are_not_escaped() {
        for src in [
            "`Vec<String>` and 1 < 2, a <3",
            "```\n<foo>\n[a]: b\n```",
            "x\n\n    <foo>",
            "$$\n<foo>\n$$",
            "<https://example.com>",
            "| a |\n|---|\n| b<br>c<br/>d<BR /> |",
            r"\<foo>",
            "[t][r] ![i][s]\n\n[r]: /a\n[s]: /b",
            "n[^1]\n\n[^1]: see[^2]\n\n[^2]: end",
        ] {
            assert_eq!(literal_markup(src), src);
        }
        // Code inside a tag's block.
        assert_eq!(
            literal_markup("<div>\n```\n<foo>\n```\n</div>"),
            "\\<div>\n```\n<foo>\n```\n\\</div>"
        );
    }

    #[test]
    fn unused_definitions_show_as_written() {
        for (src, want) in [
            ("a\n\n[r]: /x \"t\"\n\nb", "a\n\n\\[r]: /x \"t\"\n\nb"),
            ("a\n\n[^1]: note", "a\n\n\\[^1]: note"),
            // Only itself refers to it.
            ("a\n\n[^1]: see [^1]", "a\n\n\\[^1]: see [^1]"),
            ("[r]\n\n[r]: /x\n[r]: /y", "[r]\n\n[r]: /x\n\\[r]: /y"),
        ] {
            assert_eq!(literal_markup(src), want, "{src}");
        }
    }

    /// No HTML node is left however tags are nested, and escaping ends.
    #[test]
    fn nested_markup_is_all_escaped() {
        fn html(node: &Node) -> bool {
            matches!(node, Node::Html(_)) || node.children().is_some_and(|c| c.iter().any(html))
        }
        let quoted = "> <div>\n".repeat(40);
        let deep = (0..40).fold(String::new(), |s, i| {
            s + &" ".repeat(i % 7) + "<div>\n\n<p a='<b>'>\n"
        });
        for src in [quoted, deep, "<pre>\n\n    <a>\n\n<b>\n</pre>".into()] {
            let out = literal_markup(&src);
            assert!(!html(&parse(&out).unwrap()), "{out}");
            assert_eq!(out.replace('\\', ""), src);
        }
    }
}
