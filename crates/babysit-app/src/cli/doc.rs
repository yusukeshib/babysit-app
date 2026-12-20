//! The actions' descriptions for people: their rustdoc (the schema's
//! `description`) without the link syntax, and its first sentence.

/// `doc` without rustdoc's link syntax: ``[`Action::OpenSession`]`` is
/// `open_session` (the action's name), ``[`foo`]`` is `` `foo` `` and
/// `[text](target)` is `text`. Anything else is kept as it is.
pub fn plain(doc: &str) -> String {
    let mut out = String::with_capacity(doc.len());
    let mut rest = doc;
    while let Some(at) = rest.find('[') {
        out.push_str(&rest[..at]);
        let tail = &rest[at..];
        match link(tail) {
            Some((text, len)) => {
                out.push_str(&text);
                rest = &tail[len..];
            }
            None => {
                out.push('[');
                rest = &tail[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// The link at the start of `s` (which starts with `[`): its plain text
/// and its length in `s`.
fn link(s: &str) -> Option<(String, usize)> {
    let inner_start = 1;
    // ``[`code`]``, perhaps with a target: the code may hold `]`.
    let inner_end = if s[inner_start..].starts_with('`') {
        let close = s[inner_start + 1..].find('`')? + inner_start + 1;
        (s[close + 1..].starts_with(']')).then_some(close + 1)?
    } else {
        let end = s[inner_start..].find([']', '\n', '['])? + inner_start;
        (s[end..].starts_with(']')).then_some(end)?
    };
    let inner = &s[inner_start..inner_end];
    if inner.is_empty() {
        return None;
    }
    let after = inner_end + 1;
    // `[text](target)`.
    if s[after..].starts_with('(') {
        let close = s[after..].find([')', '\n'])? + after;
        if !s[close..].starts_with(')') {
            return None;
        }
        return Some((
            code_ref(inner).unwrap_or_else(|| inner.to_owned()),
            close + 1,
        ));
    }
    // ``[`path`]``, an intra-doc link.
    Some((code_ref(inner)?, after))
}

/// A link's text that is code, `` `path` ``: the action's name when it
/// names an action (`Action::OpenSession`), else the code.
fn code_ref(text: &str) -> Option<String> {
    let path = text.strip_prefix('`')?.strip_suffix('`')?;
    if path.is_empty() || path.contains('`') {
        return None;
    }
    let mut segments = path.rsplit("::");
    let last = segments.next().unwrap_or_default();
    if segments.next() == Some("Action") && last.starts_with(|c: char| c.is_ascii_uppercase()) {
        return Some(snake_case(last));
    }
    Some(format!("`{path}`"))
}

/// `OpenSession` is `open_session`.
fn snake_case(name: &str) -> String {
    let mut out = String::with_capacity(name.len() + 4);
    for (i, c) in name.chars().enumerate() {
        if c.is_ascii_uppercase() {
            if i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// The first sentence of `text`, on one line: up to the first `.`, `!`
/// or `?` outside code that ends the text or is followed by a space and
/// not by a lowercase word (`e.g. the`), and not that of `e.g.` or `i.e.`.
pub fn first_sentence(text: &str) -> String {
    let one = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let chars: Vec<(usize, char)> = one.char_indices().collect();
    let mut in_code = false;
    for (k, &(i, c)) in chars.iter().enumerate() {
        match c {
            '`' => in_code = !in_code,
            '.' | '!' | '?' if !in_code => {
                let end = i + c.len_utf8();
                let Some(&(_, next)) = chars.get(k + 1) else {
                    return one;
                };
                if next != ' ' {
                    continue;
                }
                let before = one[..i].to_ascii_lowercase();
                if c == '.' && (before.ends_with("e.g") || before.ends_with("i.e")) {
                    continue;
                }
                let starts_lowercase = chars.get(k + 2).is_some_and(|&(_, w)| w.is_lowercase());
                if !starts_lowercase {
                    return one[..end].to_owned();
                }
            }
            _ => {}
        }
    }
    one
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_lose_their_syntax() {
        assert_eq!(
            plain("as [`Action::OpenSession`] does"),
            "as open_session does"
        );
        assert_eq!(
            plain("see [`crate::link::resolve`] and [`super::CONFIRM_DELAY`]"),
            "see `crate::link::resolve` and `super::CONFIRM_DELAY`"
        );
        assert_eq!(
            plain("read [the docs](https://x.y/z) and [`a`](crate::a)"),
            "read the docs and `a`"
        );
        assert_eq!(
            plain("[`Action::MakeTextNormalSize`](super::Action)"),
            "make_text_normal_size"
        );
        assert_eq!(
            plain("a method: [`Action::kind`]"),
            "a method: `Action::kind`"
        );
        // What is no link stays.
        for kept in [
            "`$.sessions[0]` and a[1]",
            "[not a link] here",
            "an [unclosed `bracket",
            "[](empty)",
            "`[`",
        ] {
            assert_eq!(plain(kept), kept);
        }
        // Line breaks stay.
        assert_eq!(plain("a\n\nb [`c`]"), "a\n\nb `c`");
    }

    #[test]
    fn the_first_sentence_ends_at_its_full_stop() {
        assert_eq!(
            first_sentence("Kill a session. Every session needs a second call."),
            "Kill a session."
        );
        assert_eq!(
            first_sentence(
                "Open it (`None` for a link from outside, e.g. the system URL handler): there. More."
            ),
            "Open it (`None` for a link from outside, e.g. the system URL handler): there."
        );
        assert_eq!(
            first_sentence(
                "Set the label (`babysit host-label`, babysit\n0.40.0): the name. More."
            ),
            "Set the label (`babysit host-label`, babysit 0.40.0): the name."
        );
        assert_eq!(first_sentence("Run `a. B` now. Then"), "Run `a. B` now.");
        assert_eq!(first_sentence("No full stop"), "No full stop");
        assert_eq!(first_sentence("One."), "One.");
        assert_eq!(first_sentence(""), "");
        assert_eq!(first_sentence("Ask? Yes."), "Ask?");
    }
}
