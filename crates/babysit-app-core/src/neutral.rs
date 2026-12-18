//! The common modules stay agent-neutral: outside the backends (`pi/`,
//! `claude/`) and their dispatch (`agent/`), no source of this crate names
//! pi's module, and the window crate (`babysit-app`, read from its sources
//! next to this crate's) does not either. Test code may (it uses pi's
//! fixtures).

use std::path::{Path, PathBuf};

/// `text` without its test code: every item after a `#[cfg(test)]` (a
/// `mod tests;` declaration, or a braced item to its closing brace;
/// string and char literals and line comments are skipped when counting
/// braces).
fn without_tests(text: &str) -> String {
    const MARK: &str = "#[cfg(test)]";
    let mut out = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(MARK) {
        out.push_str(&rest[..at]);
        let item = &rest[at + MARK.len()..];
        rest = &item[item_end(item)..];
    }
    out.push_str(rest);
    out
}

/// Where the item at the start of `s` ends: after its `;` when that comes
/// before any `{`, else after the brace closing its first `{`.
fn item_end(s: &str) -> usize {
    let b = s.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'r' if matches!(b.get(i + 1), Some(b'#' | b'"'))
                && (i == 0 || !(b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')) =>
            {
                // A raw string: r"..." or r#"..."#.
                let mut j = i + 1;
                let mut hashes = 0;
                while b.get(j) == Some(&b'#') {
                    hashes += 1;
                    j += 1;
                }
                if b.get(j) == Some(&b'"') {
                    let close = format!("\"{}", "#".repeat(hashes));
                    i = s[j + 1..]
                        .find(&close)
                        .map_or(b.len(), |e| j + 1 + e + close.len());
                    continue;
                }
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
            }
            // A char literal ('{', '\''), not a lifetime.
            b'\'' if b.get(i + 2) == Some(&b'\'') => i += 2,
            b'\'' if b.get(i + 1) == Some(&b'\\') && b.get(i + 3) == Some(&b'\'') => i += 3,
            b';' if depth == 0 => return i + 1,
            b'{' => depth += 1,
            b'}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return i + 1;
                }
            }
            _ => {}
        }
        i += 1;
    }
    b.len()
}

/// Every `.rs` file under `dir` but those under `skip` (paths relative to
/// `root`) and external test modules (`tests.rs`).
fn sources(root: &Path, dir: &Path, skip: &[&str], out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let rel = path
            .strip_prefix(root)
            .unwrap()
            .to_string_lossy()
            .replace('\\', "/");
        if skip
            .iter()
            .any(|s| rel == *s || rel.starts_with(&format!("{s}/")))
        {
            continue;
        }
        if path.is_dir() {
            sources(root, &path, skip, out);
        } else if path.extension().is_some_and(|e| e == "rs")
            && path.file_name().is_some_and(|n| n != "tests.rs")
        {
            out.push(path);
        }
    }
}

/// The lines of non-test code under `root` (but `skip`) that contain one
/// of `needles`.
fn offenders(root: &Path, skip: &[&str], needles: &[&str]) -> Vec<String> {
    let mut files = Vec::new();
    sources(root, root, skip, &mut files);
    assert!(!files.is_empty(), "no sources under {}", root.display());
    let mut found = Vec::new();
    for f in files {
        let text = without_tests(&std::fs::read_to_string(&f).unwrap());
        for line in text.lines() {
            if needles.iter().any(|needle| line.contains(needle)) {
                found.push(format!("{}: {line}", f.display()));
            }
        }
    }
    found
}

#[test]
fn common_modules_name_no_pi() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let found = offenders(
        &dir.join("src"),
        &["pi", "claude", "agent", "neutral.rs"],
        &[concat!("crate", "::pi"), concat!("super", "::pi")],
    );
    assert!(
        found.is_empty(),
        "common modules name pi:\n{}",
        found.join("\n")
    );
    let found = offenders(
        &dir.join("../babysit-app/src"),
        &[],
        &[concat!("babysit_app_core", "::pi")],
    );
    assert!(
        found.is_empty(),
        "the window crate names pi:\n{}",
        found.join("\n")
    );
}

/// What is left out is the test code, and only that.
#[test]
fn test_code_is_left_out() {
    let src = "a\n#[cfg(test)]\nmod tests;\nb\n#[cfg(test)]\nmod t {\n  fn f() { let s = \"}\"; \
               let c = '{'; let r = r#\"}}\"#; } // }\n}\nc\n#[cfg(test)]\nfn g<'a>() {}\nd";
    let left = without_tests(src);
    assert_eq!(
        left.split_whitespace().collect::<Vec<_>>(),
        ["a", "b", "c", "d"]
    );
    // A needle in test code only is not found; one outside is.
    assert!(!without_tests("#[cfg(test)]\nmod t { use x::y; }").contains("x::y"));
}
