//! What a collapsed tool block shows below its header, per tool, mostly as
//! pi's terminal interface (1.9.0) renders a tool that is not expanded:
//!
//! - `edit`: nothing (pi has no collapsed edit: its diff is always shown).
//!   The default definition opens an edit block until the user collapses
//!   it, so the diff shows as in pi and collapsed is the header alone. An
//!   error shows like the fallback.
//! - `write`: the first 10 lines of the content written.
//! - `bash`: the last 5 lines of the output, also while it runs.
//! - `find` and `ls`: the first 20 lines of the result.
//! - `read`: nothing (images show anyway); an error shows like the fallback.
//! - `grep`: nothing, unlike pi (which shows the first 15 lines): a search
//!   result is often that short, so its preview was the whole result and
//!   collapsing the block hid only the arguments. An error shows like the
//!   fallback.
//! - `tool_search`: nothing, for the same reason as `grep`: its result
//!   (one line per tool it loaded, with that tool's description) is
//!   rarely more than ten lines, but its lines are long, so a preview
//!   was the whole result. Its header carries the query. An error shows
//!   like the fallback.
//! - any other tool: the first 10 lines of the result
//!   (`FALLBACK_PREVIEW_LINES`).
//!
//! A call that states its purpose in a `description` argument, whatever
//! the tool, shows nothing: its header carries the description, and its
//! arguments and result are in the body.
//!
//! The lines left out are named by pi's hint, `... (N more lines)` or, for
//! the tail of `bash`, `... (N earlier lines)` above the lines.

use serde_json::Value;

/// Lines of `bash` output pi shows collapsed (`BASH_PREVIEW_LINES`).
pub const BASH_LINES: usize = 5;
/// Lines of `write` content (write.js).
pub const WRITE_LINES: usize = 10;
/// Lines of a `find` / `ls` result (find.js, ls.js).
pub const LIST_LINES: usize = 20;
/// Lines of any other tool's result (`FALLBACK_PREVIEW_LINES`).
pub const FALLBACK_LINES: usize = 10;
/// A preview line longer than this is cut (the block stays bounded).
const MAX_LINE_CHARS: usize = 400;

/// The preview of a collapsed tool block.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Preview {
    /// The lines shown (empty: none).
    pub text: String,
    /// `... (N more lines)` / `... (N earlier lines)`, empty when nothing
    /// was left out.
    pub hint: String,
    /// The lines are the end of the text: the hint goes above them.
    pub tail: bool,
    /// The lines are the content of the file the call names (`write`'s),
    /// not a result: they are code of that file's language.
    pub of_file: bool,
}

/// Which lines a tool shows collapsed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pick {
    None,
    Head(usize),
    Tail(usize),
}

/// The preview of tool `name` with arguments `args` and result (or partial
/// result) text `result`.
pub fn tool_preview(name: &str, args: &Value, result: &str, is_error: bool) -> Preview {
    if super::tool_description(args).is_some() {
        return Preview::default();
    }
    let (source, pick): (&str, Pick) = match name {
        "edit" | "read" | "grep" | "tool_search" if !is_error => ("", Pick::None),
        "write" if !is_error => (
            args.get("content").and_then(Value::as_str).unwrap_or(""),
            Pick::Head(WRITE_LINES),
        ),
        "bash" => (result, Pick::Tail(BASH_LINES)),
        "find" | "ls" if !is_error => (result, Pick::Head(LIST_LINES)),
        _ => (result, Pick::Head(FALLBACK_LINES)),
    };
    let lines: Vec<&str> = source.trim_end_matches(['\n', '\r']).lines().collect();
    let total = lines.len();
    let (shown, hidden, tail) = match pick {
        Pick::None => return Preview::default(),
        Pick::Head(n) => (&lines[..total.min(n)], total.saturating_sub(n), false),
        Pick::Tail(n) => (
            &lines[total.saturating_sub(n)..],
            total.saturating_sub(n),
            true,
        ),
    };
    let text = shown.iter().map(|l| cut(l)).collect::<Vec<_>>().join("\n");
    let hint = match (hidden, tail, name) {
        (0, _, _) => String::new(),
        (n, true, _) => format!("... ({n} earlier lines)"),
        (n, false, "write") if !is_error => format!("... ({n} more lines, {total} total)"),
        (n, false, _) => format!("... ({n} more lines)"),
    };
    // Blank lines only: nothing to show.
    if text.trim().is_empty() && hint.is_empty() {
        return Preview::default();
    }
    let of_file = name == "write" && !is_error;
    Preview {
        text,
        hint,
        tail,
        of_file,
    }
}

fn cut(line: &str) -> String {
    match line.char_indices().nth(MAX_LINE_CHARS) {
        Some((i, _)) => format!("{}…", &line[..i]),
        None => line.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn numbered(n: usize) -> String {
        (1..=n).map(|i| format!("line {i}\n")).collect()
    }

    #[test]
    fn bash_shows_the_last_five_lines_with_the_earlier_count() {
        let p = tool_preview("bash", &json!({"command": "x"}), &numbered(12), false);
        assert_eq!(p.text, "line 8\nline 9\nline 10\nline 11\nline 12");
        assert_eq!(p.hint, "... (7 earlier lines)");
        assert!(p.tail);
        // Short output: all of it, no hint.
        let p = tool_preview("bash", &json!({}), "a\nb\n", false);
        assert_eq!((p.text.as_str(), p.hint.as_str()), ("a\nb", ""));
        // Errors keep the tail too (pi's bash renderer).
        let p = tool_preview("bash", &json!({}), &numbered(6), true);
        assert_eq!(p.hint, "... (1 earlier lines)");
    }

    #[test]
    fn write_shows_the_first_ten_lines_of_the_content() {
        let args = json!({"path": "a.txt", "content": numbered(25)});
        let p = tool_preview("write", &args, "Successfully wrote", false);
        assert_eq!(p.text.lines().count(), 10);
        assert!(p.text.starts_with("line 1\n") && p.text.ends_with("line 10"));
        assert_eq!(p.hint, "... (15 more lines, 25 total)");
        assert!(!p.tail);
    }

    #[test]
    fn listing_tools_show_their_first_lines() {
        for tool in ["find", "ls"] {
            let p = tool_preview(tool, &json!({}), &numbered(40), false);
            assert_eq!(p.text.lines().count(), 20, "{tool}");
            assert_eq!(p.hint, "... (20 more lines)", "{tool}");
        }
    }

    #[test]
    fn read_edit_grep_and_tool_search_show_only_the_header_unless_they_fail() {
        for tool in ["read", "edit", "grep", "tool_search"] {
            assert_eq!(
                tool_preview(tool, &json!({}), &numbered(30), false),
                Preview::default(),
                "{tool}"
            );
            let p = tool_preview(tool, &json!({}), &numbered(30), true);
            assert_eq!(p.text.lines().count(), 10, "{tool}");
            assert_eq!(p.hint, "... (20 more lines)", "{tool}");
        }
    }

    #[test]
    fn other_tools_show_the_first_ten_lines() {
        let p = tool_preview("my_tool", &json!({}), &numbered(11), false);
        assert_eq!(p.text.lines().count(), 10);
        assert_eq!(p.hint, "... (1 more lines)");
        // Exactly ten: no hint. Nothing or blank lines: no preview.
        assert_eq!(tool_preview("x", &json!({}), &numbered(10), false).hint, "");
        assert_eq!(tool_preview("x", &json!({}), "", false), Preview::default());
        assert_eq!(
            tool_preview("x", &json!({}), "\n\n", false),
            Preview::default()
        );
    }

    #[test]
    fn a_described_call_shows_only_the_header() {
        let described = json!({"command": "make", "description": "Build it"});
        for is_error in [false, true] {
            assert_eq!(
                tool_preview("run", &described, &numbered(30), is_error),
                Preview::default()
            );
        }
        // The same call without a description keeps the fallback preview,
        // and so does one whose description is blank.
        for args in [
            json!({"command": "make"}),
            json!({"command": "make", "description": "  \n "}),
        ] {
            let p = tool_preview("run", &args, &numbered(30), false);
            assert_eq!(p.text.lines().count(), 10, "{args}");
            assert_eq!(p.hint, "... (20 more lines)", "{args}");
        }
    }

    #[test]
    fn long_lines_are_cut() {
        let long = "x".repeat(1000);
        let p = tool_preview("x", &json!({}), &long, false);
        assert_eq!(p.text.chars().count(), MAX_LINE_CHARS + 1);
        assert!(p.text.ends_with('…'));
    }
}
