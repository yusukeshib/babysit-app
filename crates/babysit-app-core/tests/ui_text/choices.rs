//! Finds where Rust decides something by the device or by how wide
//! something is: a condition on `touch`, `compact` or `narrow`, a
//! `cfg!(target_os = "ios")`, a width compared.
//!
//! Not seen: a width that a local name without "width" in it stands for,
//! and `#[cfg(target_os = "ios")]`, which takes in code that only builds
//! there.

use std::collections::BTreeMap;

use quote::ToTokens as _;
use syn::visit::{self, Visit};
use syn::{BinOp, Expr, UnOp};

use super::scan::{Sources, is_test, path_name, type_name};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum By {
    /// `$.view.touch`.
    Touch,
    /// `$.view.compact` or `$.view.narrow`.
    Shape,
    /// `cfg!(target_os = "ios")`.
    Ios,
    /// A width compared with another.
    Width,
}

/// Where a function decides: by its file, its name (`Type::name`, or `name`)
/// and by what; the first line of each.
pub type Choices = BTreeMap<(String, String, By), usize>;

pub fn find(sources: &Sources) -> Choices {
    let mut found = Choices::new();
    for (name, ast) in sources.files() {
        Find {
            file: name,
            owner: None,
            function: None,
            found: &mut found,
        }
        .visit_file(ast);
    }
    found
}

struct Find<'f> {
    file: &'f str,
    owner: Option<String>,
    function: Option<String>,
    found: &'f mut Choices,
}

impl Find<'_> {
    fn add(&mut self, by: By, at: &impl syn::spanned::Spanned) {
        let function = self.function.clone().unwrap_or_else(|| "(none)".into());
        let key = (self.file.to_owned(), function, by);
        let line = at.span().start().line;
        self.found.entry(key).or_insert(line);
    }

    /// `e` is what something is decided by.
    fn condition(&mut self, e: &Expr) {
        match e {
            Expr::Paren(p) => self.condition(&p.expr),
            Expr::Group(g) => self.condition(&g.expr),
            Expr::Reference(r) => self.condition(&r.expr),
            Expr::Unary(u) => self.condition(&u.expr),
            Expr::Tuple(t) => t.elems.iter().for_each(|e| self.condition(e)),
            Expr::Binary(b) => {
                self.condition(&b.left);
                self.condition(&b.right);
            }
            Expr::Field(f) => {
                if let syn::Member::Named(name) = &f.member {
                    self.name(name);
                }
            }
            Expr::Path(p) => {
                if let Some(name) = p.path.get_ident() {
                    self.name(name);
                }
            }
            Expr::MethodCall(m) if m.args.is_empty() => self.name(&m.method),
            _ => {}
        }
    }

    fn name(&mut self, name: &syn::Ident) {
        if name == "touch" {
            self.add(By::Touch, name);
        } else if name == "compact" || name == "narrow" {
            self.add(By::Shape, name);
        }
    }

    fn function(&mut self, sig: &syn::Signature, inner: impl FnOnce(&mut Self)) {
        let name = match &self.owner {
            Some(owner) => format!("{owner}::{}", sig.ident),
            None => sig.ident.to_string(),
        };
        let before = self.function.replace(name);
        inner(self);
        self.function = before;
    }
}

/// Whether `e` is a width: a name, field, constant or call says so.
fn is_width(e: &Expr) -> bool {
    struct Names(bool);
    impl<'a> Visit<'a> for Names {
        fn visit_ident(&mut self, name: &'a proc_macro2::Ident) {
            self.0 |= name.to_string().to_lowercase().contains("width");
        }
        fn visit_expr_closure(&mut self, _: &'a syn::ExprClosure) {}
    }
    let mut names = Names(false);
    names.visit_expr(e);
    names.0
}

impl<'a> Visit<'a> for Find<'_> {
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

    fn visit_item_fn(&mut self, f: &'a syn::ItemFn) {
        if !is_test(&f.attrs) {
            let owner = self.owner.take();
            self.function(&f.sig, |v| visit::visit_item_fn(v, f));
            self.owner = owner;
        }
    }

    fn visit_impl_item_fn(&mut self, f: &'a syn::ImplItemFn) {
        if !is_test(&f.attrs) {
            self.function(&f.sig, |v| visit::visit_impl_item_fn(v, f));
        }
    }

    fn visit_expr_if(&mut self, e: &'a syn::ExprIf) {
        self.condition(&e.cond);
        visit::visit_expr_if(self, e);
    }

    fn visit_expr_match(&mut self, e: &'a syn::ExprMatch) {
        self.condition(&e.expr);
        visit::visit_expr_match(self, e);
    }

    fn visit_pat_guard(&mut self, p: &'a syn::PatGuard) {
        self.condition(&p.guard);
        visit::visit_pat_guard(self, p);
    }

    fn visit_expr_unary(&mut self, e: &'a syn::ExprUnary) {
        if matches!(e.op, UnOp::Not(_)) {
            self.condition(&e.expr);
        }
        visit::visit_expr_unary(self, e);
    }

    fn visit_expr_binary(&mut self, e: &'a syn::ExprBinary) {
        match e.op {
            BinOp::And(_) | BinOp::Or(_) | BinOp::Eq(_) | BinOp::Ne(_) => {
                self.condition(&e.left);
                self.condition(&e.right);
            }
            BinOp::Lt(_) | BinOp::Le(_) | BinOp::Gt(_) | BinOp::Ge(_)
                if is_width(&e.left) || is_width(&e.right) =>
            {
                self.add(By::Width, e);
            }
            _ => {}
        }
        visit::visit_expr_binary(self, e);
    }

    fn visit_expr_method_call(&mut self, e: &'a syn::ExprMethodCall) {
        if e.method == "then" || e.method == "then_some" {
            self.condition(&e.receiver);
        } else if (e.method == "when" || e.method == "when_else")
            && let Some(on) = e.args.first()
        {
            self.condition(on);
        }
        visit::visit_expr_method_call(self, e);
    }

    fn visit_expr_call(&mut self, e: &'a syn::ExprCall) {
        if let Expr::Path(p) = &*e.func
            && path_name(&p.path, None) == "cfg!"
            && e.args.to_token_stream().to_string().contains("\"ios\"")
        {
            self.add(By::Ios, e);
        }
        visit::visit_expr_call(self, e);
    }
}
