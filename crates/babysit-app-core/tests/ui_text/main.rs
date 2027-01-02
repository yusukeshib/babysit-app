//! Words, icons and layout are Luau's (docs/architecture.md): this fails
//! when Rust gains text or an icon that the user sees (`scan` finds them),
//! or decides something by the device or a width (`choices`). `allowed`
//! lists the exceptions.

mod allowed;
mod choices;
mod scan;

use std::path::{Path, PathBuf};

use allowed::{ALLOWED, ANY, Allowed, CHOICES};
use choices::{By, Choices};
use scan::{Found, Place, Sources};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        // `tests.rs` and `tests/` are only built for tests.
        if path.file_stem().is_some_and(|n| n == "tests") {
            continue;
        }
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

/// The Rust code of both crates.
fn rust() -> Sources {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let mut files = Vec::new();
    for name in ["babysit-app", "babysit-app-core"] {
        rust_files(&crates.join(name).join("src"), &mut files);
    }
    files.sort();
    let read = |f: &PathBuf| {
        let name = f.strip_prefix(crates).unwrap().to_str().unwrap();
        (name.to_owned(), std::fs::read_to_string(f).unwrap())
    };
    let files: Vec<(String, String)> = files.iter().map(read).collect();
    Sources::parse(files.iter().map(|(n, s)| (n.as_str(), s.as_str())))
}

/// What it shows.
fn shown() -> Vec<Found> {
    rust().find()
}

/// Whether `a` allows `f` by its entry `shows`.
fn allows(a: &Allowed, shows: &str, f: &Found) -> bool {
    a.file == f.file
        && (a.function == ANY || a.function == f.function)
        && (shows == ANY || shows == f.text)
}

const PLACES: [(Place, &str); 5] = [
    (
        Place::Drawn,
        "Text on the screen: say it in the component that draws this part; give Rust's part \
         as a prop of the node, or as a fact in `$`.",
    ),
    (
        Place::Icon,
        "Icons: name them in the component that draws this part (`icon { symbol = … }`, or \
         a prop of the node).",
    ),
    (
        Place::System,
        "Menu items and titles: register a `command` with its `title` and `menu`.",
    ),
    (
        Place::Notice,
        "Notices: add a `NoticeKind` and say it in the component `ToastText` (the error of \
         an action: `self.fail`).",
    ),
    (
        Place::Data,
        "Text in the data model `$`: give the fact (a state, a number) and say it in the \
         component that shows it (the details of an error: a field named `error`).",
    ),
];

#[test]
fn rust_shows_no_text_or_icons_of_its_own() {
    let shown = shown();
    let allowed = |f: &Found| {
        let by = |a: &Allowed| a.shows.iter().any(|s| allows(a, s, f));
        ALLOWED.iter().any(by)
    };
    let new: Vec<&Found> = shown.iter().filter(|f| !allowed(f)).collect();
    let mut problems = String::new();
    if !new.is_empty() {
        problems += "\nRust shows text or icons of its own. They belong in Luau, in \
             crates/babysit-app-core/src/ui/default.luau, so that plugins can change them \
             (docs/architecture.md):\n";
        for (place, belongs) in PLACES {
            let here: Vec<_> = new.iter().filter(|f| f.place == place).collect();
            if !here.is_empty() {
                problems += &format!("\n{belongs}\n");
            }
            for f in here {
                let (file, line, function) = (&f.file, f.line, &f.function);
                problems += &format!("  crates/{file}:{line} {:?} in `{function}`\n", f.text);
            }
        }
        problems += "\nIf it must stay in Rust, allow it, with the reason, in \
             crates/babysit-app-core/tests/ui_text/allowed.rs.\n";
    }
    for a in ALLOWED {
        for text in a.shows {
            if !shown.iter().any(|f| allows(a, text, f)) {
                problems += &format!(
                    "\nRemove from tests/ui_text/allowed.rs: {} `{}` no longer shows {text:?} ({}).\n",
                    a.file, a.function, a.why
                );
            }
        }
    }
    assert!(problems.is_empty(), "{problems}");
}

/// What a source shows, as place and text.
fn of(source: &str) -> Vec<(Place, String)> {
    let found = Sources::parse([("a.rs", source)]).find();
    found.into_iter().map(|f| (f.place, f.text)).collect()
}

fn one(place: Place, text: &str) -> Vec<(Place, String)> {
    vec![(place, text.to_owned())]
}

#[test]
fn finds_text_given_to_an_element() {
    use Place::Drawn;
    let close = one(Drawn, "Close");
    assert_eq!(of(r#"fn f() { div().child("Close"); }"#), close);
    assert_eq!(
        of(r#"fn f() { b.tooltip(|w, cx| Tooltip::new("Close").build(w, cx)); }"#),
        close
    );
    // Through a variable, a tuple, `if` and a shadowed name.
    assert_eq!(
        of(r#"fn f(t: &str) {
            let (text, c) = if t.is_empty() { ("Close".to_owned(), 1) } else { (t.into(), 2) };
            let text = text.into();
            div().id("an-id").child(div().child(text));
        }"#),
        close
    );
    // Through a constant, and a function that returns it.
    assert_eq!(
        of(r#"const T: &str = "Close"; fn t() -> &'static str { T }
            fn f() { div().children(Some(t())); }"#),
        close
    );
    // Through the parameter of a function that draws it.
    assert_eq!(
        of(
            r#"fn b(id: &str, t: Option<String>) { div().id(id).children(t.map(|t| div().child(t))); }
            fn f() { b("an-id", Some("Close".into())); }"#
        ),
        close
    );
    // Through a field, and a function given by its name.
    assert_eq!(
        of(r#"struct S { hint: String } struct O { id: String }
            fn f(s: &S) { div().id(s.id).child(s.hint.clone()); }
            fn g() -> S { S { hint: "Close".into(), id: "An id".into() } }"#),
        close
    );
    assert_eq!(
        of(r#"fn t(n: u64) -> String { "Close".into() }
            fn f(n: Option<u64>) { div().children(n.map(t)); }"#),
        close
    );
    // Through a row of a menu.
    assert_eq!(
        of(r#"fn g() -> Row { Row::Header("Close".into()) }
            fn f(r: Row) { match r { Row::Header(t) => div().child(t) }; }"#),
        close
    );
    assert_eq!(
        of(r#"fn f(n: usize) { let n = format!("{n} more"); div().child(format!("… {n}")); }"#),
        [(Drawn, "{n} more".into()), (Drawn, "… {n}".into())]
    );
}

#[test]
fn finds_icons_menus_notices_and_text_of_the_data_model() {
    assert_eq!(
        of("fn f() { div().child(Icon::new(IconName::Close)); }"),
        one(Place::Icon, "IconName::Close")
    );
    assert_eq!(
        of("fn f() { Icon::default().data(CLOSE_SVG).with_size(1); }"),
        one(Place::Icon, "data(CLOSE_SVG)")
    );
    assert_eq!(
        of(r#"fn f() { vec![MenuItem::action("New Session", New)]; }"#),
        one(Place::System, "New Session")
    );
    assert_eq!(
        of(r#"impl E { fn f(&mut self) { self.notify(Level::Info, "Copied it"); } }"#),
        one(Place::Notice, "Copied it")
    );
    assert_eq!(
        of(
            r#"#[derive(Serialize, JsonSchema)] struct D { kind: String, stop: String, error: String }
            fn f() { D { kind: "agent".into(), stop: "Stop".into(), error: "it broke".into() }; }"#
        ),
        one(Place::Data, "Stop")
    );
}

#[test]
fn leaves_what_is_not_shown() {
    let none: &[(Place, String)] = &[];
    assert_eq!(
        of(r#"fn f(item: &Item, s: Symbol) -> Result<(), String> {
            eprintln!("Something happened: {item:?}");
            div().id("Some id").key_context("Window").child(item.name.clone()).child("3 / 4");
            if s == Symbol::Close { return Err("It cannot run".into()); }
            match s { Symbol::Dot => {} _ => {} }
            bail!("No such file")
        }
        impl Engine {
            fn notify(&mut self, l: Level, t: impl Into<String>) { self.add(l, t.into()) }
            fn fail(&mut self, t: impl Into<String>) { let t = t.into(); self.notify(Level::Error, t); }
            fn g(&mut self) { self.fail("No session is open"); cx.notify(); }
        }
        #[cfg(test)] mod tests { fn f() { div().child("Close"); } }"#),
        none
    );
}

/// How the UI looks by device and width is Luau's to decide
/// (`ctx.view.touch`, `compact`, `narrow`), so that plugins can change it.
#[test]
fn rust_decides_nothing_by_width_or_device() {
    let found = choices::find(&rust());
    let allowed = |file: &str, function: &str, by: By| {
        CHOICES
            .iter()
            .any(|c| (c.file, c.function) == (file, function) && c.by.contains(&by))
    };
    let mut problems = String::new();
    for ((file, function, by), line) in &found {
        if !allowed(file, function, *by) {
            problems += &format!("  crates/{file}:{line} {by:?} in `{function}`\n");
        }
    }
    if !problems.is_empty() {
        problems = format!(
            "\nRust decides by the device or a width. What shows, and how it is laid out, is \
             decided in Luau (crates/babysit-app-core/src/ui/default.luau) by `ctx.view`:\n\
             {problems}\nIf it is about input, drawing or the system, allow it, with the reason, \
             in `CHOICES` of crates/babysit-app-core/tests/ui_text/allowed.rs.\n"
        );
    }
    for c in CHOICES {
        for by in c.by {
            let key = (c.file.to_owned(), c.function.to_owned(), *by);
            if !found.contains_key(&key) {
                problems += &format!(
                    "\nRemove from `CHOICES` of tests/ui_text/allowed.rs: {} `{}` no longer \
                     decides by {by:?} ({}).\n",
                    c.file, c.function, c.why
                );
            }
        }
    }
    assert!(problems.is_empty(), "{problems}");
}

#[test]
fn finds_what_is_decided_by_width_or_device() {
    let by = |source: &str| -> Vec<By> {
        let found: Choices = choices::find(&Sources::parse([("a.rs", source)]));
        found.into_keys().map(|(_, _, by)| by).collect()
    };
    for (body, want) in [
        ("if self.touch { a() }", vec![By::Touch]),
        ("let b = !(env.touch && open);", vec![By::Touch]),
        ("match (touch, x) { _ => {} }", vec![By::Touch]),
        (
            "match a { Some(_) if self.touch => {} _ => {} }",
            vec![By::Touch],
        ),
        ("d.when(!env.touch, f)", vec![By::Touch]),
        ("env.compact.then(f)", vec![By::Shape]),
        (
            "let c = window.viewport_size().width < px(700.);",
            vec![By::Width],
        ),
        ("let c = w < NARROW_WIDTH;", vec![By::Width]),
        (
            "let s = if cfg!(target_os = \"ios\") { 1 } else { 2 };",
            vec![By::Ios],
        ),
        ("vec![cfg!(not(target_os = \"ios\"))]", vec![By::Ios]),
        // Passed on.
        (
            "let touch = env.touch; draw(d, touch, Env { touch })",
            vec![],
        ),
        ("if touches(v) { a() }", vec![]),
    ] {
        assert_eq!(by(&format!("fn f() {{ {body} }}")), want, "{body}");
    }
}
