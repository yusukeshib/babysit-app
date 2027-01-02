//! Finds the words and icons Rust puts on the screen, in its syntax.
//!
//! It starts at the places that show something ([`Place`]: an element's
//! child, a tooltip, a menu item, a notice, an icon, a text field of `$`) and
//! follows what is given to them back to string literals: through variables,
//! `if` and `match`, `format!`, constants, the values functions return, and
//! the parameters of functions (so `label("Close")` is found when `label`
//! draws its parameter). A string that reaches no such place (an id, a key,
//! a log line, an error) is not looked at.
//!
//! It knows no types: a field is known by its name when only one struct has
//! it (or by `self`), and a method when only one type does. What goes
//! through others is not followed.

use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use proc_macro2::Span;
use syn::parse::Parser as _;
use syn::punctuated::Punctuated;
use syn::spanned::Spanned as _;
use syn::visit::{self, Visit};
use syn::visit_mut::{self, VisitMut};
use syn::{Expr, ExprCall, ExprMethodCall, ExprPath, ExprStruct, Pat, Token};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Place {
    /// Text drawn: an element's child, a tooltip, a placeholder.
    Drawn,
    /// An item or title of the menu bar, a window's title, a system dialog.
    System,
    Icon,
    Notice,
    /// A text field of the data model `$`.
    Data,
}

/// Text or an icon that Rust shows.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Found {
    pub file: String,
    pub line: usize,
    /// The function it is in (`Type::name`, or `name`).
    pub function: String,
    pub place: Place,
    pub text: String,
}

/// Methods that show an argument: name, number of arguments, which one.
const METHODS: &[(&str, usize, usize, Place)] = &[
    ("child", 1, 0, Place::Drawn),
    ("children", 1, 0, Place::Drawn),
    ("label", 1, 0, Place::Drawn),
    ("aria_label", 1, 0, Place::Drawn),
    ("placeholder", 1, 0, Place::Drawn),
    ("shape_line", 4, 0, Place::Drawn),
    ("shape_text", 5, 0, Place::Drawn),
    ("set_window_title", 1, 0, Place::System),
    ("prompt", 5, 1, Place::System),
    ("prompt", 5, 2, Place::System),
    ("prompt", 5, 3, Place::System),
    ("notify", 2, 1, Place::Notice),
];

/// Functions that show an argument (`*`: of any type).
const CALLS: &[(&str, usize, Place)] = &[
    ("Tooltip::new", 0, Place::Drawn),
    ("StyledText::new", 0, Place::Drawn),
    ("Label::new", 0, Place::Drawn),
    ("MenuItem::action", 0, Place::System),
    ("MenuItem::os_action", 0, Place::System),
    ("MenuItem::os_submenu", 0, Place::System),
    ("Menu::new", 0, Place::System),
    ("NSString::from_str", 0, Place::System),
    ("Notice::message", 1, Place::Notice),
    ("ViewNotice::error", 0, Place::Notice),
];

/// Fields that are shown, of types that are not of `$`.
const FIELDS: &[(&str, &str, Place)] = &[
    ("Menu", "name", Place::System),
    ("TitlebarOptions", "title", Place::System),
    ("EngineNotice", "text", Place::Notice),
    ("Update::Notice", "text", Place::Data),
];

/// Types of `$` whose text is a notice's.
const NOTICES: &[&str] = &["Notice", "NoticeData", "ToastData"];

/// Fields of `$` for the details of an error, and the functions that fail an
/// action (the CLI prints the same): errors are Rust's.
const ERRORS: &[&str] = &["error", "reason", "problem"];
const FAILS: &[&str] = &["Engine::fail", "Engine::fail_reply"];

/// Gives a notice its words for the CLI; those of the screen are
/// `ToastText`'s (a test build compares them).
const NOTIFY_ABOUT: &str = "Engine::notify_about";

/// What an expression's value is the argument of, when that is the text of
/// the result too.
const WRAPPERS: &[&str] = &[
    "Some",
    "Ok",
    "String::from",
    "SharedString::from",
    "SharedString::new",
    "SharedString::new_static",
    "Cow::Borrowed",
    "Cow::Owned",
    "Cow::from",
    "Box::new",
    "Rc::new",
    "Rc::from",
    "Arc::new",
    "Arc::from",
    "format!",
    "vec!",
    "concat!",
];

/// Methods whose result can be an argument (or what a closure given
/// returns); the receiver's text too, but for those that map it.
const PASSES: &[&str] = &[
    "unwrap_or",
    "unwrap_or_else",
    "or",
    "or_else",
    "chain",
    "map_or",
    "map_or_else",
];
const MAPS: &[&str] = &[
    "map",
    "and_then",
    "filter_map",
    "flat_map",
    "then",
    "then_some",
];

struct File {
    name: String,
    ast: syn::File,
}

/// A parsed set of sources, whose functions are known to each other.
pub struct Sources(Vec<File>);

struct Function<'a> {
    file: &'a str,
    name: String,
    owner: Option<String>,
    sig: &'a syn::Signature,
    block: &'a syn::Block,
    /// Each name bound in it, in order of its place in the source.
    bound: HashMap<String, Vec<(Pos, Origin<'a>)>>,
}

type Pos = (usize, usize);

#[derive(Clone)]
enum Origin<'a> {
    /// The value of an expression; of a tuple, this element.
    Value(&'a Expr, Option<usize>),
    /// Something added to it later (`push_str`, an assignment).
    More(&'a Expr),
    Param(usize),
    /// A field of a struct or a variant, taken apart by a pattern.
    Field(String, String),
    Unknown,
}

/// The functions and fields found to lead to a place.
#[derive(Default, PartialEq, Clone)]
struct Leads {
    params: BTreeMap<(String, usize), Place>,
    fields: BTreeMap<(String, String), Place>,
}

struct Index<'a> {
    functions: Vec<Function<'a>>,
    by_name: HashMap<String, Vec<usize>>,
    constants: HashMap<String, Vec<(&'a str, &'a Expr)>>,
    /// The structs that have a field of a name.
    structs: HashMap<String, Vec<String>>,
    leads: Leads,
}

impl Sources {
    /// `files`: names and sources. Code only for tests is left out.
    pub fn parse<'s>(files: impl IntoIterator<Item = (&'s str, &'s str)>) -> Self {
        let parse = |(name, source): (&str, &str)| {
            let mut ast = syn::parse_file(source).unwrap_or_else(|e| panic!("{name}: {e}"));
            MacrosAsCalls.visit_file_mut(&mut ast);
            File {
                name: name.to_owned(),
                ast,
            }
        };
        Sources(files.into_iter().map(parse).collect())
    }

    /// Their names and syntax trees.
    pub fn files(&self) -> impl Iterator<Item = (&str, &syn::File)> {
        self.0.iter().map(|f| (f.name.as_str(), &f.ast))
    }

    pub fn find(&self) -> Vec<Found> {
        let mut index = Index {
            functions: Vec::new(),
            by_name: HashMap::new(),
            constants: HashMap::new(),
            structs: HashMap::new(),
            leads: Leads::default(),
        };
        for (ty, field, place) in FIELDS {
            let key = (ty.to_string(), field.to_string());
            index.leads.fields.insert(key, *place);
        }
        for file in &self.0 {
            let mut collect = Collect {
                file: &file.name,
                owner: None,
                index: &mut index,
            };
            collect.visit_file(&file.ast);
        }
        for (i, f) in index.functions.iter().enumerate() {
            let short = f.name.rsplit("::").next().unwrap().to_owned();
            index.by_name.entry(short).or_default().push(i);
        }
        // A function that shows its parameter makes its callers places that
        // show something, which can be parameters again.
        loop {
            let pass = Pass {
                index: &index,
                found: RefCell::default(),
                leads: RefCell::new(index.leads.clone()),
                followed: RefCell::default(),
            };
            for function in &index.functions {
                let mut shows = Shows {
                    pass: &pass,
                    function,
                };
                shows.visit_block(function.block);
            }
            let (found, leads) = (pass.found.into_inner(), pass.leads.into_inner());
            if leads == index.leads {
                return found.into_iter().collect();
            }
            index.leads = leads;
        }
    }
}

/// Makes `name!(a, b)` a call of `name!`, so its arguments are seen.
struct MacrosAsCalls;

impl MacrosAsCalls {
    fn call(mac: &syn::Macro) -> Option<Expr> {
        let parser = Punctuated::<Expr, Token![,]>::parse_terminated;
        let args = parser.parse2(mac.tokens.clone()).ok()?;
        let name = mac.path.segments.last()?;
        let ident = syn::Ident::new(&format!("macro_{}", name.ident), name.ident.span());
        Some(Expr::Call(ExprCall {
            attrs: Vec::new(),
            func: Box::new(syn::parse_quote!(#ident)),
            paren_token: Default::default(),
            args,
        }))
    }
}

impl VisitMut for MacrosAsCalls {
    fn visit_expr_mut(&mut self, e: &mut Expr) {
        if let Expr::Macro(m) = e
            && let Some(call) = Self::call(&m.mac)
        {
            *e = call;
        }
        visit_mut::visit_expr_mut(self, e);
    }

    fn visit_stmt_mut(&mut self, s: &mut syn::Stmt) {
        if let syn::Stmt::Macro(m) = s
            && let Some(call) = Self::call(&m.mac)
        {
            *s = syn::Stmt::Expr(call, m.semi_token);
        }
        visit_mut::visit_stmt_mut(self, s);
    }
}

fn position(span: Span) -> Pos {
    (span.start().line, span.start().column)
}

pub fn is_test(attrs: &[syn::Attribute]) -> bool {
    attrs.iter().any(|a| {
        let last = a.path().segments.last().map(|s| s.ident.to_string());
        last.as_deref() == Some("test")
            || a.path().is_ident("cfg")
                && a.parse_args::<syn::Path>()
                    .is_ok_and(|p| p.is_ident("test"))
    })
}

fn derives(attrs: &[syn::Attribute], what: &str) -> bool {
    attrs.iter().any(|a| {
        let mut found = false;
        if a.path().is_ident("derive") {
            let _ = a.parse_nested_meta(|m| {
                found |= m.path.segments.last().is_some_and(|s| s.ident == what);
                Ok(())
            });
        }
        found
    })
}

/// The last two names of a path, `Self` being `owner`; macros made calls
/// have their `!` back.
pub fn path_name(path: &syn::Path, owner: Option<&str>) -> String {
    let names: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
    let name = |s: &String| match (s.as_str(), owner) {
        ("Self", Some(owner)) => owner.to_owned(),
        _ => s.clone(),
    };
    match names.as_slice() {
        [one] => match one.strip_prefix("macro_") {
            Some(mac) => format!("{mac}!"),
            None => name(one),
        },
        [.., a, b] => format!("{}::{}", name(a), name(b)),
        [] => String::new(),
    }
}

pub fn type_name(ty: &syn::Type) -> Option<String> {
    match ty {
        syn::Type::Path(p) => p.path.segments.last().map(|s| s.ident.to_string()),
        _ => None,
    }
}

/// Collects functions, constants and the fields of `$`.
struct Collect<'i, 'a> {
    file: &'a str,
    owner: Option<String>,
    index: &'i mut Index<'a>,
}

impl<'a> Collect<'_, 'a> {
    fn function(&mut self, sig: &'a syn::Signature, block: &'a syn::Block) {
        let name = match &self.owner {
            Some(owner) => format!("{owner}::{}", sig.ident),
            None => sig.ident.to_string(),
        };
        let mut bind = Bind {
            owner: self.owner.clone(),
            from: None,
            bound: HashMap::new(),
        };
        let typed = sig.inputs.iter().filter_map(|i| match i {
            syn::FnArg::Typed(t) => Some(&*t.pat),
            syn::FnArg::Receiver(_) => None,
        });
        for (i, pat) in typed.enumerate() {
            bind.pattern(pat, Origin::Param(i));
        }
        bind.visit_block(block);
        for of_name in bind.bound.values_mut() {
            of_name.sort_by_key(|(at, _)| *at);
        }
        self.index.functions.push(Function {
            file: self.file,
            name,
            owner: self.owner.clone(),
            sig,
            block,
            bound: bind.bound,
        });
    }

    fn data_fields(&mut self, name: String, fields: &syn::Fields) {
        for (i, field) in fields.iter().enumerate() {
            let ty = &field.ty;
            let ty = quote::quote!(#ty).to_string();
            if !["String", "str", "Text"].iter().any(|t| {
                ty.split(|c: char| !c.is_alphanumeric())
                    .any(|word| word == *t)
            }) {
                continue;
            }
            let field = field.ident.as_ref().map(|i| i.to_string());
            if field.as_deref().is_some_and(|f| ERRORS.contains(&f)) {
                continue;
            }
            let place = match NOTICES.contains(&name.as_str()) {
                true => Place::Notice,
                false => Place::Data,
            };
            let key = (name.clone(), field.unwrap_or_else(|| i.to_string()));
            self.index.leads.fields.insert(key, place);
        }
    }
}

impl<'a> Visit<'a> for Collect<'_, 'a> {
    fn visit_item_mod(&mut self, m: &'a syn::ItemMod) {
        if !is_test(&m.attrs) {
            visit::visit_item_mod(self, m);
        }
    }

    fn visit_item_impl(&mut self, i: &'a syn::ItemImpl) {
        if is_test(&i.attrs) {
            return;
        }
        let before = std::mem::replace(&mut self.owner, type_name(&i.self_ty));
        visit::visit_item_impl(self, i);
        self.owner = before;
    }

    fn visit_item_trait(&mut self, t: &'a syn::ItemTrait) {
        let before = self.owner.replace(t.ident.to_string());
        visit::visit_item_trait(self, t);
        self.owner = before;
    }

    fn visit_item_fn(&mut self, f: &'a syn::ItemFn) {
        if !is_test(&f.attrs) {
            let before = self.owner.take();
            self.function(&f.sig, &f.block);
            visit::visit_item_fn(self, f);
            self.owner = before;
        }
    }

    fn visit_impl_item_fn(&mut self, f: &'a syn::ImplItemFn) {
        if !is_test(&f.attrs) {
            self.function(&f.sig, &f.block);
            visit::visit_impl_item_fn(self, f);
        }
    }

    fn visit_trait_item_fn(&mut self, f: &'a syn::TraitItemFn) {
        if let Some(block) = &f.default {
            self.function(&f.sig, block);
        }
        visit::visit_trait_item_fn(self, f);
    }

    fn visit_item_const(&mut self, c: &'a syn::ItemConst) {
        let of_name = self.index.constants.entry(c.ident.to_string());
        of_name.or_default().push((self.file, &c.expr));
    }

    fn visit_item_static(&mut self, c: &'a syn::ItemStatic) {
        let of_name = self.index.constants.entry(c.ident.to_string());
        of_name.or_default().push((self.file, &c.expr));
    }

    fn visit_item_struct(&mut self, s: &'a syn::ItemStruct) {
        for name in s.fields.iter().filter_map(|f| f.ident.as_ref()) {
            let with = self.index.structs.entry(name.to_string());
            with.or_default().push(s.ident.to_string());
        }
        if derives(&s.attrs, "JsonSchema") && derives(&s.attrs, "Serialize") {
            self.data_fields(s.ident.to_string(), &s.fields);
        }
    }

    fn visit_item_enum(&mut self, e: &'a syn::ItemEnum) {
        if derives(&e.attrs, "JsonSchema") && derives(&e.attrs, "Serialize") {
            for v in &e.variants {
                self.data_fields(format!("{}::{}", e.ident, v.ident), &v.fields);
            }
        }
    }
}

/// Collects where the names of a function come from.
struct Bind<'a> {
    owner: Option<String>,
    /// Where the names of the pattern looked at start to count: after the
    /// value they are given (`let text = text.into()`).
    from: Option<Pos>,
    bound: HashMap<String, Vec<(Pos, Origin<'a>)>>,
}

impl<'a> Bind<'a> {
    fn add(&mut self, name: &syn::Ident, at: Pos, origin: Origin<'a>) {
        let of_name = self.bound.entry(name.to_string());
        of_name.or_default().push((at, origin));
    }

    /// The names of `pat`, which `value` is given to.
    fn given(&mut self, pat: &Pat, value: &'a Expr) {
        let end = value.span().end();
        self.from = Some((end.line, end.column));
        self.pattern(pat, Origin::Value(value, None));
        self.from = None;
    }

    fn pattern(&mut self, pat: &Pat, origin: Origin<'a>) {
        match pat {
            Pat::Ident(p) => {
                let at = position(p.ident.span());
                self.add(
                    &p.ident,
                    self.from.map_or(at, |f| f.max(at)),
                    origin.clone(),
                );
                if let Some((_, sub)) = &p.subpat {
                    self.pattern(sub, origin);
                }
            }
            Pat::Reference(p) => self.pattern(&p.pat, origin),
            Pat::Paren(p) => self.pattern(&p.pat, origin),
            Pat::Type(p) => self.pattern(&p.pat, origin),
            Pat::Or(p) => p.cases.iter().for_each(|c| self.pattern(c, origin.clone())),
            Pat::Slice(p) => p.elems.iter().for_each(|c| self.pattern(c, origin.clone())),
            Pat::Tuple(p) => {
                for (i, elem) in p.elems.iter().enumerate() {
                    self.pattern(
                        elem,
                        match &origin {
                            Origin::Value(e, None) => Origin::Value(e, Some(i)),
                            _ => Origin::Unknown,
                        },
                    );
                }
            }
            Pat::TupleStruct(p) => {
                let name = path_name(&p.path, self.owner.as_deref());
                for (i, elem) in p.elems.iter().enumerate() {
                    self.pattern(
                        elem,
                        match name.as_str() {
                            "Some" | "Ok" => origin.clone(),
                            "Err" => Origin::Unknown,
                            _ => Origin::Field(name.clone(), i.to_string()),
                        },
                    );
                }
            }
            Pat::Struct(p) => {
                let name = path_name(&p.path, self.owner.as_deref());
                for f in &p.fields {
                    let member = member_name(&f.member);
                    self.pattern(&f.pat, Origin::Field(name.clone(), member));
                }
            }
            _ => {}
        }
    }
}

fn member_name(m: &syn::Member) -> String {
    match m {
        syn::Member::Named(i) => i.to_string(),
        syn::Member::Unnamed(i) => i.index.to_string(),
    }
}

fn plain_name(e: &Expr) -> Option<&syn::Ident> {
    match e {
        Expr::Path(p) => p.path.get_ident(),
        Expr::Reference(r) => plain_name(&r.expr),
        Expr::Unary(u) => plain_name(&u.expr),
        _ => None,
    }
}

impl<'a> Visit<'a> for Bind<'a> {
    // A function inside is one of its own.
    fn visit_item(&mut self, _: &'a syn::Item) {}

    fn visit_local(&mut self, l: &'a syn::Local) {
        match &l.init {
            Some(init) => self.given(&l.pat, &init.expr),
            None => self.pattern(&l.pat, Origin::Unknown),
        }
        visit::visit_local(self, l);
    }

    fn visit_expr_let(&mut self, l: &'a syn::ExprLet) {
        self.given(&l.pat, &l.expr);
        visit::visit_expr_let(self, l);
    }

    fn visit_expr_for_loop(&mut self, l: &'a syn::ExprForLoop) {
        self.given(&l.pat, &l.expr);
        visit::visit_expr_for_loop(self, l);
    }

    fn visit_expr_match(&mut self, m: &'a syn::ExprMatch) {
        for arm in &m.arms {
            self.given(&arm.pat, &m.expr);
        }
        visit::visit_expr_match(self, m);
    }

    fn visit_expr_closure(&mut self, c: &'a syn::ExprClosure) {
        // Those of a method's closure are bound to its receiver below.
        for pat in &c.inputs {
            self.pattern(pat, Origin::Unknown);
        }
        visit::visit_expr_closure(self, c);
    }

    fn visit_expr_method_call(&mut self, m: &'a ExprMethodCall) {
        visit::visit_expr_method_call(self, m);
        let method = m.method.to_string();
        if MAPS.contains(&method.as_str()) || method.starts_with("map_or") {
            for arg in &m.args {
                if let Expr::Closure(c) = arg
                    && let [pat] = c.inputs.iter().collect::<Vec<_>>()[..]
                {
                    self.given(pat, &m.receiver);
                }
            }
        }
        if matches!(method.as_str(), "push_str" | "push" | "insert_str")
            && let (Some(name), Some(text)) = (plain_name(&m.receiver), m.args.last())
        {
            self.add(name, position(m.method.span()), Origin::More(text));
        }
    }

    fn visit_expr_assign(&mut self, a: &'a syn::ExprAssign) {
        visit::visit_expr_assign(self, a);
        if let Some(name) = plain_name(&a.left) {
            self.add(name, position(a.left.span()), Origin::More(&a.right));
        }
    }

    fn visit_expr_binary(&mut self, b: &'a syn::ExprBinary) {
        visit::visit_expr_binary(self, b);
        if let (syn::BinOp::AddAssign(_), Some(name)) = (&b.op, plain_name(&b.left)) {
            self.add(name, position(b.left.span()), Origin::More(&b.right));
        }
    }

    fn visit_expr_call(&mut self, c: &'a ExprCall) {
        visit::visit_expr_call(self, c);
        if let Expr::Path(p) = &*c.func
            && matches!(path_name(&p.path, None).as_str(), "write!" | "writeln!")
            && let Some(name) = c.args.first().and_then(plain_name)
        {
            for arg in c.args.iter().skip(1) {
                self.add(name, position(c.func.span()), Origin::More(arg));
            }
        }
    }
}

struct Pass<'i, 'a> {
    index: &'i Index<'a>,
    found: RefCell<BTreeSet<Found>>,
    leads: RefCell<Leads>,
    /// What was followed from the place looked at: the address of a value,
    /// which element of it, and the address of the call it is in.
    followed: RefCell<HashSet<(usize, Option<usize>, usize)>>,
}

/// A function being followed, and the call that led into it.
struct Frame<'f, 'a> {
    function: &'f Function<'a>,
    called: Option<(&'f [&'a Expr], &'f Frame<'f, 'a>)>,
    /// The address of that call, 0 without one.
    call: usize,
    depth: usize,
}

/// How many calls deep a value is followed.
const DEEP: usize = 6;

impl<'a> Pass<'_, 'a> {
    /// The function a path or a method names, when only one has the name.
    fn function(&self, name: &str, method: bool) -> Option<&Function<'a>> {
        let short = name.rsplit("::").next()?;
        let of_name = self.index.by_name.get(short)?;
        let functions = || of_name.iter().map(|&i| &self.index.functions[i]);
        if name.contains("::")
            && let Some(f) = functions().find(|f| f.name == name)
        {
            return Some(f);
        }
        let mut fitting = functions().filter(|f| match method {
            true => f.sig.receiver().is_some(),
            // `module::function`, or one of the same file.
            false => f.owner.is_none(),
        });
        let first = fitting.next()?;
        fitting.next().is_none().then_some(first)
    }

    fn add(&self, f: &Function, span: Span, place: Place, text: String) {
        self.found.borrow_mut().insert(Found {
            file: f.file.to_owned(),
            line: span.start().line,
            function: f.name.clone(),
            place,
            text,
        });
    }

    fn text(&self, f: &Function, span: Span, place: Place, text: String) {
        let shown = match place {
            Place::Drawn => has_words(&text),
            // Keys and identifiers go these ways too (`public.movie`).
            _ => is_prose(&text),
        };
        if shown {
            self.add(f, span, place, text);
        }
    }

    /// Follows the value of `e` to its text. `element`: which of a tuple.
    fn follow(&self, e: &'a Expr, element: Option<usize>, place: Place, frame: &Frame<'_, 'a>) {
        let go = |e: &'a Expr| self.follow(e, element, place, frame);
        match e {
            Expr::Lit(l) => {
                if let syn::Lit::Str(s) = &l.lit {
                    self.text(frame.function, s.span(), place, s.value());
                } else if let syn::Lit::Char(c) = &l.lit {
                    self.text(frame.function, c.span(), place, c.value().to_string());
                }
            }
            Expr::Path(p) => match p.path.get_ident() {
                Some(name) => self.name(name, element, place, frame),
                None => {
                    let name = p.path.segments.last().unwrap().ident.to_string();
                    self.constant(&name, place, frame);
                }
            },
            Expr::Paren(e) => go(&e.expr),
            Expr::Group(e) => go(&e.expr),
            Expr::Reference(e) => go(&e.expr),
            Expr::Unary(e) => go(&e.expr),
            Expr::Try(e) => go(&e.expr),
            Expr::Await(e) => go(&e.base),
            Expr::Index(e) => go(&e.expr),
            Expr::Field(f) => self.field(f, place, frame),
            Expr::Closure(c) => go(&c.body),
            Expr::Block(b) => self.block(&b.block, element, place, frame),
            Expr::Unsafe(b) => self.block(&b.block, element, place, frame),
            Expr::If(i) => {
                self.block(&i.then_branch, element, place, frame);
                if let Some((_, other)) = &i.else_branch {
                    go(other);
                }
            }
            Expr::Match(m) => m.arms.iter().for_each(|a| go(&a.body)),
            Expr::Binary(b) if matches!(b.op, syn::BinOp::Add(_)) => {
                go(&b.left);
                go(&b.right);
            }
            Expr::Array(a) => a.elems.iter().for_each(go),
            Expr::Tuple(t) => match element {
                Some(i) => {
                    if let Some(e) = t.elems.get(i) {
                        self.follow(e, None, place, frame);
                    }
                }
                None => t.elems.iter().for_each(go),
            },
            Expr::Call(c) => {
                let Expr::Path(p) = &*c.func else { return };
                let name = path_name(&p.path, frame.function.owner.as_deref());
                if WRAPPERS.contains(&name.as_str()) {
                    if name == "format!"
                        && let Some(Expr::Lit(l)) = c.args.first()
                        && let syn::Lit::Str(s) = &l.lit
                    {
                        for name in captured(&s.value()) {
                            self.name(&syn::Ident::new(&name, s.span()), None, place, frame);
                        }
                    }
                    for arg in &c.args {
                        // `format!("{x}", x = value)`
                        match arg {
                            Expr::Assign(a) => go(&a.right),
                            _ => go(arg),
                        }
                    }
                } else if let Some(f) = self.function(&name, false) {
                    self.returned(f, e, c.args.iter().collect(), element, place, frame);
                }
            }
            Expr::MethodCall(m) => {
                let method = m.method.to_string();
                let passes = PASSES.contains(&method.as_str());
                let maps = MAPS.contains(&method.as_str());
                if passes || maps {
                    for arg in &m.args {
                        // `secs.map(duration_text)`
                        match arg {
                            Expr::Path(p) if maps && self.named(&p.path, frame).is_some() => {
                                let f = self.named(&p.path, frame).unwrap();
                                self.returned(f, e, vec![&m.receiver], element, place, frame);
                            }
                            _ => go(arg),
                        }
                    }
                }
                if let Some(f) = self.function(&method, true)
                    && f.sig.inputs.len() == m.args.len() + 1
                {
                    self.returned(f, e, m.args.iter().collect(), element, place, frame);
                } else if !maps {
                    go(&m.receiver);
                }
            }
            _ => {}
        }
    }

    /// The function `path` names where a value is expected.
    fn named(&self, path: &syn::Path, frame: &Frame<'_, 'a>) -> Option<&Function<'a>> {
        let name = path_name(path, frame.function.owner.as_deref());
        match frame.function.bound.contains_key(&name) {
            true => None,
            false => self.function(&name, false),
        }
    }

    /// The struct and the name of a field, when they are known.
    fn field_of(&self, f: &syn::ExprField, function: &Function) -> Option<(String, String)> {
        let field = member_name(&f.member);
        let of_self = plain_name(&f.base).is_some_and(|n| n == "self");
        let owner = match (of_self, &function.owner) {
            (true, Some(owner)) => owner,
            _ => match self.index.structs.get(&field)?.as_slice() {
                [one] => one,
                _ => return None,
            },
        };
        Some((owner.clone(), field))
    }

    /// A field that is shown makes what its struct is given shown.
    fn field(&self, f: &syn::ExprField, place: Place, frame: &Frame<'_, 'a>) {
        if let Some(key) = self.field_of(f, frame.function) {
            self.leads.borrow_mut().fields.entry(key).or_insert(place);
        }
    }

    fn block(
        &self,
        b: &'a syn::Block,
        element: Option<usize>,
        place: Place,
        frame: &Frame<'_, 'a>,
    ) {
        if let Some(syn::Stmt::Expr(e, None)) = b.stmts.last() {
            self.follow(e, element, place, frame);
        }
    }

    /// Follows what `f`, called with `args`, returns.
    fn returned(
        &self,
        f: &Function<'a>,
        call: &Expr,
        args: Vec<&'a Expr>,
        element: Option<usize>,
        place: Place,
        frame: &Frame<'_, 'a>,
    ) {
        let call = std::ptr::from_ref(call) as usize;
        if frame.depth == DEEP || !self.first(f.block, element, call) {
            return;
        }
        let inner = Frame {
            function: f,
            called: Some((&args, frame)),
            call,
            depth: frame.depth + 1,
        };
        self.block(f.block, element, place, &inner);
        let mut returns = Returns(Vec::new());
        returns.visit_block(f.block);
        for e in returns.0 {
            self.follow(e, element, place, &inner);
        }
    }

    fn name(&self, name: &syn::Ident, element: Option<usize>, place: Place, frame: &Frame<'_, 'a>) {
        let at = position(name.span());
        let text = name.to_string();
        let Some(bound) = frame.function.bound.get(&text) else {
            return self.constant(&text, place, frame);
        };
        // The last binding before its use, and what was added to it since.
        let before: Vec<_> = bound.iter().filter(|(p, _)| *p < at).collect();
        let start = before
            .iter()
            .rposition(|(_, o)| !matches!(o, Origin::More(_)))
            .map(|last| {
                // A closure's parameter is bound twice: unknown, and to the
                // receiver.
                let p = before[last].0;
                before.iter().position(|(q, _)| *q == p).unwrap()
            });
        for (_, origin) in &before[start.unwrap_or(0)..] {
            match origin {
                Origin::Value(e, None) => self.earlier(e, element, place, frame),
                Origin::Value(e, of) => self.earlier(e, *of, place, frame),
                Origin::More(e) => self.earlier(e, None, place, frame),
                Origin::Param(i) => match frame.called {
                    Some((args, caller)) => {
                        if let Some(arg) = args.get(*i) {
                            self.follow(arg, element, place, caller);
                        }
                    }
                    None if FAILS.contains(&frame.function.name.as_str())
                        || frame.function.name == NOTIFY_ABOUT => {}
                    None => {
                        let key = (frame.function.name.clone(), *i);
                        self.leads.borrow_mut().params.entry(key).or_insert(place);
                    }
                },
                Origin::Field(ty, field) => {
                    let key = (ty.clone(), field.clone());
                    self.leads.borrow_mut().fields.entry(key).or_insert(place);
                }
                Origin::Unknown => {}
            }
        }
    }

    /// Follows a name's value (which can name itself: `text = text + "s"`).
    fn earlier(&self, e: &'a Expr, element: Option<usize>, place: Place, frame: &Frame<'_, 'a>) {
        if self.first(e, element, frame.call) {
            self.follow(e, element, place, frame);
        }
    }

    /// Whether this is not followed yet, for the place looked at.
    fn first<T>(&self, e: &T, element: Option<usize>, call: usize) -> bool {
        let e = std::ptr::from_ref(e) as usize;
        self.followed.borrow_mut().insert((e, element, call))
    }

    fn constant(&self, name: &str, place: Place, frame: &Frame<'_, 'a>) {
        let Some(of_name) = self.index.constants.get(name) else {
            return;
        };
        let here = of_name.iter().find(|(f, _)| *f == frame.function.file);
        if let Some((_, e)) = here.or(of_name.first()) {
            self.follow(e, None, place, frame);
        }
    }
}

/// The `return`s of a function (not of its closures).
struct Returns<'a>(Vec<&'a Expr>);

impl<'a> Visit<'a> for Returns<'a> {
    fn visit_item(&mut self, _: &'a syn::Item) {}
    fn visit_expr_closure(&mut self, _: &'a syn::ExprClosure) {}
    fn visit_expr_return(&mut self, r: &'a syn::ExprReturn) {
        self.0.extend(r.expr.as_deref());
    }
}

/// Finds the places that show something in a function.
struct Shows<'p, 'i, 'a> {
    pass: &'p Pass<'i, 'a>,
    function: &'p Function<'a>,
}

impl<'a> Shows<'_, '_, 'a> {
    fn shown(&self, e: &'a Expr, place: Place) {
        let frame = Frame {
            function: self.function,
            called: None,
            call: 0,
            depth: 0,
        };
        self.pass.followed.borrow_mut().clear();
        self.pass.follow(e, None, place, &frame);
    }

    fn args(&self, f: &Function, args: &Punctuated<Expr, Token![,]>) -> Vec<(usize, Place)> {
        let params = &self.pass.index.leads.params;
        (0..args.len())
            .filter_map(|i| Some((i, *params.get(&(f.name.clone(), i))?)))
            .collect()
    }
}

impl<'a> Visit<'a> for Shows<'_, '_, 'a> {
    fn visit_item(&mut self, _: &'a syn::Item) {}

    fn visit_expr_method_call(&mut self, m: &'a ExprMethodCall) {
        visit::visit_expr_method_call(self, m);
        let method = m.method.to_string();
        for (name, count, i, place) in METHODS {
            if *name == method && m.args.len() == *count {
                self.shown(&m.args[*i], *place);
            }
        }
        // `Icon::default().data(SVG)`, `svg().path(…)`; others are found by
        // their name (`IconName::Close`).
        if let ("data" | "path", Expr::Call(c)) = (method.as_str(), &*m.receiver)
            && let Expr::Path(p) = &*c.func
            && matches!(
                path_name(&p.path, None).as_str(),
                "Icon::default" | "Icon::empty" | "svg"
            )
        {
            let drawing = quote::ToTokens::to_token_stream(&m.args).to_string();
            let text = format!("{method}({})", drawing.replace(' ', ""));
            self.pass
                .add(self.function, m.method.span(), Place::Icon, text);
        }
        if let Some(f) = self.pass.function(&method, true) {
            for (i, place) in self.args(f, &m.args) {
                self.shown(&m.args[i], place);
            }
        }
    }

    fn visit_expr_call(&mut self, c: &'a ExprCall) {
        visit::visit_expr_call(self, c);
        let Expr::Path(p) = &*c.func else { return };
        let name = path_name(&p.path, self.function.owner.as_deref());
        for (call, i, place) in CALLS {
            if *call == name
                && let Some(arg) = c.args.get(*i)
            {
                self.shown(arg, *place);
            }
        }
        for (i, arg) in c.args.iter().enumerate() {
            let key = (name.clone(), i.to_string());
            if let Some(place) = self.pass.index.leads.fields.get(&key) {
                self.shown(arg, *place);
            }
        }
        if let Some(f) = self.pass.function(&name, false) {
            for (i, place) in self.args(f, &c.args) {
                self.shown(&c.args[i], place);
            }
        }
    }

    fn visit_expr_struct(&mut self, s: &'a ExprStruct) {
        visit::visit_expr_struct(self, s);
        let name = path_name(&s.path, self.function.owner.as_deref());
        // `data::Notice` and `Notice` are the same type.
        let short = name.rsplit("::").next().unwrap();
        for f in &s.fields {
            let field = member_name(&f.member);
            let fields = &self.pass.index.leads.fields;
            let place = fields
                .get(&(name.clone(), field.clone()))
                .or_else(|| fields.get(&(short.to_owned(), field)));
            if let Some(place) = place {
                self.shown(&f.expr, *place);
            }
        }
    }

    fn visit_expr_assign(&mut self, a: &'a syn::ExprAssign) {
        visit::visit_expr_assign(self, a);
        if let Expr::Field(f) = &*a.left
            && let Some(key) = self.pass.field_of(f, self.function)
            && let Some(place) = self.pass.index.leads.fields.get(&key)
        {
            self.shown(&a.right, *place);
        }
    }

    // A pattern names an icon without showing it.
    fn visit_pat(&mut self, _: &'a Pat) {}

    // Nor does a comparison.
    fn visit_expr_binary(&mut self, b: &'a syn::ExprBinary) {
        let compares = matches!(b.op, syn::BinOp::Eq(_) | syn::BinOp::Ne(_));
        for side in [&b.left, &b.right] {
            if !(compares && matches!(**side, Expr::Path(_))) {
                self.visit_expr(side);
            }
        }
    }

    fn visit_expr_path(&mut self, p: &'a ExprPath) {
        let name = path_name(&p.path, None);
        if let Some(("IconName" | "Symbol", icon)) = name.split_once("::")
            && icon.starts_with(char::is_uppercase)
            // A component's own drawing.
            && icon != "Svg"
        {
            self.pass
                .add(self.function, p.path.span(), Place::Icon, name);
        }
    }
}

/// The names a format string takes from around it (`{name:>3}`).
fn captured(format: &str) -> Vec<String> {
    let plain = format.replace("{{", "").replace("}}", "");
    plain
        .split('{')
        .skip(1)
        .filter_map(|s| s.split(['}', ':']).next())
        .filter(|s| syn::parse_str::<syn::Ident>(s).is_ok())
        .map(str::to_owned)
        .collect()
}

/// `text` without the `{…}` of a format string.
fn said(text: &str) -> String {
    let mut depth = 0;
    let keep = |c: &char| {
        match c {
            '{' => depth += 1,
            '}' => depth -= 1,
            _ => return depth <= 0,
        }
        false
    };
    text.chars().filter(keep).collect()
}

/// Letters, or a sign that stands for something (`…`, `✓`).
fn has_words(text: &str) -> bool {
    // Not a space, whichever its width.
    let sign = |c: char| !c.is_ascii() && !c.is_whitespace() && c != '\u{200b}';
    said(text).chars().any(|c| c.is_alphabetic() || sign(c))
}

/// Words for people, not a key (`running`, `tool_call`): more than one, a
/// capital first, or a sign.
fn is_prose(text: &str) -> bool {
    let said = said(text);
    has_words(text)
        && (text.trim().contains(' ')
            || said.contains(|c: char| !c.is_ascii())
            || said.trim_start().starts_with(|c: char| c.is_uppercase()))
}
