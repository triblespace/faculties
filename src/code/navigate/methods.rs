//! Syntactic Rust method-call resolution via six weakly-acyclic positive
//! Avalanche rules (`triblespace::core::reactive`) over already-parsed
//! `syn::File` ASTs (`RESOLVER_RUST_NAV_V2`).
//!
//! Pure over parsed syntax: names no `Pile`, `Storage`, or `Collection` in any
//! signature. Consumes the exact [`Parsed`] trees already memoised by
//! [`super::resolve::Resolver`] during ingest, avoiding a second parse pass.
//!
//! Six positive rules (1 stratum, `max_construct_rank = 0`, verified
//! `TerminationVerdict::WeaklyAcyclic` via `reactive::analysis::analyze`):
//! 1. `local_type` — local binding copy propagation (`let y = x;`),
//! 2. `field_type` — struct field access type propagation (`base.field`),
//! 3. `unwrap` — `Option`/`Result` inner type propagation (`?`, `.unwrap()`, `.expect()`, `.context()`, `if let Some/Ok`),
//! 4. `iter_elem` — iterator element type propagation (`for x in coll`, `.iter()`, `.into_iter()`),
//! 5. `method_resolve` — `(recv_type, method_name)` -> in-revision `impl` method declaration,
//! 6. `method_ret` — return-type propagation across chained method calls (`a.b().c()`).
//!
//! Epistemic boundary: a unique in-revision candidate (`k == 1`) is a syntactic
//! candidate within this resolver's scope, NOT compiler-checked `rustc`
//! dispatch (`cfg`, macro expansion, trait-bound generic inference, and external
//! impls are outside the model). Competing candidates (`k >= 2`) yield
//! [`MethodOutcome::Ambiguous`]; `k == 0` stays [`MethodOutcome::Unresolved`].

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use syn::visit::{self, Visit};
use syn::{
    Expr, ExprCall, ExprField, ExprIf, ExprLet, ExprMethodCall, ExprPath, ExprStruct, ExprTry,
    Fields, FnArg, GenericArgument, ImplItem, ItemEnum, ItemFn, ItemImpl, ItemMod, ItemStruct,
    ItemType, Local, Pat, PathArguments, ReturnType, Stmt, Type,
};
use triblespace::core::id::{ufoid, Id};
use triblespace::core::reactive::analysis::{analyze, TerminationVerdict};
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::{text, Environment, Progress};
use triblespace::core::trible::{Trible, TribleSet};
use triblespace::macros::id_hex;
use triblespace::prelude::*;

use super::resolve::{site_of, Parsed, Site};

/// Ephemeral Avalanche attribute IDs for intra-ingest method-call resolution.
/// All 17 minted with `trible genid` on 2026-12-15.
const ATTR_EXPR_TYPE: Id = id_hex!("322A5A13402C5059825A37F1C46C7BC1");
const ATTR_ASSIGNED_FROM: Id = id_hex!("7EF2D904E927EC6CFB44824197B302EA");
const ATTR_FIELD_OF: Id = id_hex!("312996F02ADB0C05FE33C04BE1D5C13C");
const ATTR_ACCESS_NAME: Id = id_hex!("6811D6345207BE58D5C7898F75ACF844");
const ATTR_HAS_FIELD: Id = id_hex!("B9C0F423D29A02F7609E51AD68C2ACC1");
const ATTR_FIELD_NAME: Id = id_hex!("248977EBC0D8A78861B9D31B146D76C6");
const ATTR_FIELD_TYPE: Id = id_hex!("43C4CE9F9383398ABDDBD93B364EE50A");
const ATTR_UNWRAP_OF: Id = id_hex!("75EC94644B0B9F408EC99BAAB22F8803");
const ATTR_INNER_OK_TYPE: Id = id_hex!("8C4961E640BA6E9938D067B88C0E9306");
const ATTR_ITER_OF: Id = id_hex!("77E62A3EF02F45F984443FAEAFB4AC48");
const ATTR_INNER_ELEM_TYPE: Id = id_hex!("32513D66C607E1ED1EA7872295E75BEA");
const ATTR_CALL_RECV: Id = id_hex!("4AEC182EFF663B6DC1289C9EFDD0225A");
const ATTR_CALL_METHOD: Id = id_hex!("BEB650F49DC3ED66C3FAD20014E145FD");
const ATTR_METHOD_ON: Id = id_hex!("26A2BCE695255E74ED5B9A8679082A98");
const ATTR_METHOD_NAME: Id = id_hex!("9930FC47B9347B9621D308F03838FE97");
const ATTR_METHOD_RET: Id = id_hex!("9FBD3E044CCE5237D99F820E46640D90");
const ATTR_RESOLVES_TO: Id = id_hex!("38BF990A00AC3851DDAEC09C15B39D61");

/// One inherent or trait `impl` method definition discovered in a scan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodDef {
    /// Ephemeral Avalanche node ID for this run.
    pub(crate) eval_id: Id,
    pub path: String,
    pub module: String,
    pub type_name: String,
    pub trait_name: Option<String>,
    pub method_name: String,
    /// Stable declaration spelling within `KIND_DECLARATION`:
    /// `"Type::method"` for inherent impls, `"<Type as Trait>::method"` for trait impls.
    pub declared: String,
    pub site: Site,
    pub arg_arity: usize,
    pub(crate) ret_type: Option<TypeRef>,
}

/// Resolution outcome for one `.method(...)` call site in this revision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MethodOutcome {
    /// Exactly one in-revision `MethodDef` matched (index into [`MethodResolution::defs`]).
    Unique(usize),
    /// Two or more competing in-revision `MethodDef`s matched.
    Ambiguous,
    /// Zero in-revision candidates matched (receiver type unknown, external type,
    /// or no matching method definition).
    Unresolved,
}

/// One `.method(...)` call site evaluated by the v2 Avalanche pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodCallResolution {
    pub path: String,
    pub method_name: String,
    pub site: Site,
    pub outcome: MethodOutcome,
}

/// Complete output of running the 6 deterministic Avalanche method rules over
/// one revision's already-parsed files.
#[derive(Clone, Debug)]
pub struct MethodResolution {
    pub defs: Vec<MethodDef>,
    pub calls: Vec<MethodCallResolution>,
    pub verdict: TerminationVerdict,
    pub firings: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct TypeRef {
    head: String,
    inner_ok: Option<String>,
    inner_elem: Option<String>,
}

#[derive(Default)]
struct Interner {
    by_str: HashMap<String, Id>,
}

impl Interner {
    fn intern(&mut self, s: &str) -> Id {
        if let Some(&id) = self.by_str.get(s) {
            return id;
        }
        let id = *ufoid();
        self.by_str.insert(s.to_owned(), id);
        id
    }
}

fn insert_edge(out: &mut TribleSet, s: Id, a: Id, o: Id) {
    let v: Inline<inlineencodings::GenId> = o.to_inline();
    out.insert(&Trible::force(&s, &a, &v));
}

fn last_segment_ident(path: &syn::Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
}

fn unwrap_type(
    ty: &Type,
    self_ty: Option<&str>,
    aliases: &HashMap<String, String>,
) -> Option<TypeRef> {
    match ty {
        Type::Reference(r) => unwrap_type(&r.elem, self_ty, aliases),
        Type::Group(g) => unwrap_type(&g.elem, self_ty, aliases),
        Type::Paren(p) => unwrap_type(&p.elem, self_ty, aliases),
        Type::Ptr(p) => unwrap_type(&p.elem, self_ty, aliases),
        Type::Slice(s) => {
            let elem = unwrap_type(&s.elem, self_ty, aliases).map(|t| t.head);
            Some(TypeRef {
                head: "Slice".to_owned(),
                inner_ok: None,
                inner_elem: elem,
            })
        }
        Type::Array(a) => {
            let elem = unwrap_type(&a.elem, self_ty, aliases).map(|t| t.head);
            Some(TypeRef {
                head: "Array".to_owned(),
                inner_ok: None,
                inner_elem: elem,
            })
        }
        Type::Path(tp) => {
            let seg = tp.path.segments.last()?;
            let raw = seg.ident.to_string();
            let head = if raw == "Self" {
                self_ty?.to_owned()
            } else {
                aliases.get(&raw).cloned().unwrap_or(raw)
            };
            // Transparent smart-pointer / guard wrappers unwrap straight to their inner type.
            if matches!(
                head.as_str(),
                "Box"
                    | "Arc"
                    | "Rc"
                    | "Pin"
                    | "Ref"
                    | "RefMut"
                    | "MutexGuard"
                    | "RwLockReadGuard"
                    | "RwLockWriteGuard"
                    | "Cow"
                    | "ManuallyDrop"
            ) {
                if let PathArguments::AngleBracketed(ab) = &seg.arguments {
                    for arg in &ab.args {
                        if let GenericArgument::Type(inner) = arg {
                            if let Some(res) = unwrap_type(inner, self_ty, aliases) {
                                return Some(res);
                            }
                        }
                    }
                }
            }
            let mut inner_ok = None;
            let mut inner_elem = None;
            if let PathArguments::AngleBracketed(ab) = &seg.arguments {
                let first_ty = ab.args.iter().find_map(|a| match a {
                    GenericArgument::Type(t) => unwrap_type(t, self_ty, aliases).map(|tr| tr.head),
                    _ => None,
                });
                if matches!(head.as_str(), "Result" | "Option") {
                    inner_ok = first_ty;
                } else if matches!(
                    head.as_str(),
                    "Vec"
                        | "VecDeque"
                        | "BTreeSet"
                        | "HashSet"
                        | "IndexSet"
                        | "SmallVec"
                        | "IntoIter"
                        | "Iter"
                        | "IterMut"
                        | "Drain"
                ) {
                    inner_elem = first_ty;
                }
            }
            Some(TypeRef {
                head,
                inner_ok,
                inner_elem,
            })
        }
        _ => None,
    }
}

fn register_type_ref(facts: &mut TribleSet, type_intern: &mut Interner, tr: &TypeRef) -> Id {
    if let Some(inner) = &tr.inner_ok {
        let wid = type_intern.intern(&format!("{}<{}>", tr.head, inner));
        let iid = type_intern.intern(inner);
        insert_edge(facts, wid, ATTR_INNER_OK_TYPE, iid);
        wid
    } else if let Some(elem) = &tr.inner_elem {
        let wid = type_intern.intern(&format!("{}[{}]", tr.head, elem));
        let eid = type_intern.intern(elem);
        insert_edge(facts, wid, ATTR_INNER_ELEM_TYPE, eid);
        wid
    } else {
        type_intern.intern(&tr.head)
    }
}

struct DeclCollector<'a> {
    path: &'a str,
    offset: u64,
    module: Vec<String>,
    aliases: HashMap<String, String>,
    fields: HashMap<(String, String), Vec<TypeRef>>,
    methods: Vec<MethodDef>,
    fn_rets: HashMap<String, Vec<TypeRef>>,
}

impl<'ast> Visit<'ast> for DeclCollector<'_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if let Some((_, items)) = &node.content {
            self.module.push(node.ident.to_string());
            for item in items {
                self.visit_item(item);
            }
            self.module.pop();
        }
    }

    fn visit_item_type(&mut self, node: &'ast ItemType) {
        if let Some(tr) = unwrap_type(&node.ty, None, &self.aliases) {
            self.aliases.insert(node.ident.to_string(), tr.head);
        }
    }

    fn visit_item_struct(&mut self, node: &'ast ItemStruct) {
        let sname = node.ident.to_string();
        if let Fields::Named(named) = &node.fields {
            for f in &named.named {
                if let Some(ident) = &f.ident {
                    if let Some(tr) = unwrap_type(&f.ty, Some(&sname), &self.aliases) {
                        self.fields
                            .entry((sname.clone(), ident.to_string()))
                            .or_default()
                            .push(tr);
                    }
                }
            }
        }
    }

    fn visit_item_enum(&mut self, node: &'ast ItemEnum) {
        let _ = node;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        if let ReturnType::Type(_, ty) = &node.sig.output {
            if let Some(tr) = unwrap_type(ty, None, &self.aliases) {
                self.fn_rets
                    .entry(node.sig.ident.to_string())
                    .or_default()
                    .push(tr);
            }
        }
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        let Some(self_tr) = unwrap_type(&node.self_ty, None, &self.aliases) else {
            return;
        };
        let type_name = self_tr.head;
        let trait_name = node
            .trait_
            .as_ref()
            .and_then(|(_, p, _)| last_segment_ident(p));
        let module = self.module.join("::");
        for item in &node.items {
            if let ImplItem::Fn(m) = item {
                let method_name = m.sig.ident.to_string();
                let arg_arity = m
                    .sig
                    .inputs
                    .iter()
                    .filter(|a| matches!(a, FnArg::Typed(_)))
                    .count();
                let ret_type = match &m.sig.output {
                    ReturnType::Default => None,
                    ReturnType::Type(_, ty) => unwrap_type(ty, Some(&type_name), &self.aliases),
                };
                let declared = match &trait_name {
                    Some(tr) => format!("<{type_name} as {tr}>::{method_name}"),
                    None => format!("{type_name}::{method_name}"),
                };
                self.methods.push(MethodDef {
                    eval_id: *ufoid(),
                    path: self.path.to_owned(),
                    module: module.clone(),
                    type_name: type_name.clone(),
                    trait_name: trait_name.clone(),
                    method_name,
                    declared,
                    site: site_of(self.path, m.sig.ident.span(), self.offset),
                    arg_arity,
                    ret_type,
                });
            }
        }
    }
}

struct CallSiteRecord {
    call_id: Id,
    path: String,
    method_name: String,
    site: Site,
    arg_arity: usize,
}

struct BodyExtractor<'a> {
    path: &'a str,
    offset: u64,
    aliases: &'a HashMap<String, String>,
    fn_rets: &'a HashMap<String, TypeRef>,
    method_names: &'a HashSet<String>,
    type_intern: &'a mut Interner,
    name_intern: &'a mut Interner,
    facts: &'a mut TribleSet,
    calls: &'a mut Vec<CallSiteRecord>,
    scopes: Vec<HashMap<String, Id>>,
    enclosing_impl_type: Option<String>,
}

impl BodyExtractor<'_> {
    fn push_scope(&mut self) {
        self.scopes.push(HashMap::new());
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn bind_var(&mut self, name: &str, id: Id) {
        if let Some(top) = self.scopes.last_mut() {
            top.insert(name.to_owned(), id);
        }
    }

    fn lookup_var(&self, name: &str) -> Option<Id> {
        for sc in self.scopes.iter().rev() {
            if let Some(&id) = sc.get(name) {
                return Some(id);
            }
        }
        None
    }

    fn bind_pat_typed(&mut self, pat: &Pat, ty: Option<&Type>, src_expr: Option<Id>) {
        match pat {
            Pat::Ident(pi) => {
                let vid = *ufoid();
                let name = pi.ident.to_string();
                if let Some(t) = ty {
                    if let Some(tr) =
                        unwrap_type(t, self.enclosing_impl_type.as_deref(), self.aliases)
                    {
                        let tid = register_type_ref(self.facts, self.type_intern, &tr);
                        insert_edge(self.facts, vid, ATTR_EXPR_TYPE, tid);
                    }
                }
                if let Some(src) = src_expr {
                    insert_edge(self.facts, vid, ATTR_ASSIGNED_FROM, src);
                }
                self.bind_var(&name, vid);
            }
            Pat::Type(pt) => self.bind_pat_typed(&pt.pat, Some(&pt.ty), src_expr),
            Pat::Reference(pr) => self.bind_pat_typed(&pr.pat, ty, src_expr),
            Pat::TupleStruct(pts) => {
                // `Some(x)` / `Ok(x)`: unwrap inner type of `src_expr` when present.
                let last = last_segment_ident(&pts.path);
                let is_wrap = matches!(last.as_deref(), Some("Some" | "Ok"));
                let inner_src = if is_wrap {
                    src_expr.map(|s| {
                        let u = *ufoid();
                        insert_edge(self.facts, u, ATTR_UNWRAP_OF, s);
                        u
                    })
                } else {
                    None
                };
                for elem in &pts.elems {
                    self.bind_pat_typed(elem, None, inner_src);
                }
            }
            _ => {}
        }
    }

    fn eval_expr(&mut self, expr: &Expr) -> Id {
        match expr {
            Expr::Reference(r) => self.eval_expr(&r.expr),
            Expr::Paren(p) => self.eval_expr(&p.expr),
            Expr::Group(g) => self.eval_expr(&g.expr),
            Expr::Unary(u) => self.eval_expr(&u.expr),
            Expr::Await(a) => self.eval_expr(&a.base),
            Expr::Path(ep) => self.eval_path(ep),
            Expr::Struct(es) => self.eval_struct(es),
            Expr::Call(ec) => self.eval_call(ec),
            Expr::Field(ef) => self.eval_field(ef),
            Expr::Try(et) => self.eval_try(et),
            Expr::MethodCall(mc) => self.eval_method_call(mc),
            Expr::Block(eb) => {
                self.push_scope();
                let mut last = *ufoid();
                for stmt in &eb.block.stmts {
                    if let Some(id) = self.eval_stmt(stmt) {
                        last = id;
                    }
                }
                self.pop_scope();
                last
            }
            Expr::If(ei) => self.eval_if(ei),
            Expr::Let(el) => self.eval_let(el),
            Expr::ForLoop(fl) => {
                let iter_id = self.eval_expr(&fl.expr);
                let elem_id = *ufoid();
                insert_edge(self.facts, elem_id, ATTR_ITER_OF, iter_id);
                self.push_scope();
                self.bind_pat_typed(&fl.pat, None, Some(elem_id));
                for stmt in &fl.body.stmts {
                    self.eval_stmt(stmt);
                }
                self.pop_scope();
                *ufoid()
            }
            Expr::While(wl) => {
                self.push_scope();
                self.eval_expr(&wl.cond);
                for stmt in &wl.body.stmts {
                    self.eval_stmt(stmt);
                }
                self.pop_scope();
                *ufoid()
            }
            Expr::Loop(lp) => {
                self.push_scope();
                for stmt in &lp.body.stmts {
                    self.eval_stmt(stmt);
                }
                self.pop_scope();
                *ufoid()
            }
            Expr::Match(em) => {
                let scrut = self.eval_expr(&em.expr);
                let out = *ufoid();
                for arm in &em.arms {
                    self.push_scope();
                    self.bind_pat_typed(&arm.pat, None, Some(scrut));
                    if let Some((_, guard)) = &arm.guard {
                        self.eval_expr(guard);
                    }
                    let body_id = self.eval_expr(&arm.body);
                    insert_edge(self.facts, out, ATTR_ASSIGNED_FROM, body_id);
                    self.pop_scope();
                }
                out
            }
            Expr::Closure(cl) => {
                self.push_scope();
                for inp in &cl.inputs {
                    self.bind_pat_typed(inp, None, None);
                }
                self.eval_expr(&cl.body);
                self.pop_scope();
                *ufoid()
            }
            Expr::Assign(ea) => {
                self.eval_expr(&ea.left);
                self.eval_expr(&ea.right);
                *ufoid()
            }
            Expr::Binary(eb) => {
                self.eval_expr(&eb.left);
                self.eval_expr(&eb.right);
                *ufoid()
            }
            Expr::Return(er) => {
                if let Some(e) = &er.expr {
                    self.eval_expr(e);
                }
                *ufoid()
            }
            Expr::Tuple(et) => {
                for e in &et.elems {
                    self.eval_expr(e);
                }
                *ufoid()
            }
            Expr::Array(ea) => {
                for e in &ea.elems {
                    self.eval_expr(e);
                }
                *ufoid()
            }
            Expr::Index(ei) => {
                let base = self.eval_expr(&ei.expr);
                self.eval_expr(&ei.index);
                let elem = *ufoid();
                insert_edge(self.facts, elem, ATTR_ITER_OF, base);
                elem
            }
            _ => {
                visit::visit_expr(self, expr);
                *ufoid()
            }
        }
    }

    fn eval_path(&mut self, ep: &ExprPath) -> Id {
        if ep.qself.is_none() && ep.path.segments.len() == 1 {
            let ident = ep.path.segments[0].ident.to_string();
            if ident == "self" {
                if let Some(id) = self.lookup_var("self") {
                    return id;
                }
                if let Some(st) = &self.enclosing_impl_type {
                    let id = *ufoid();
                    let tid = self.type_intern.intern(st);
                    insert_edge(self.facts, id, ATTR_EXPR_TYPE, tid);
                    return id;
                }
            }
            if let Some(id) = self.lookup_var(&ident) {
                return id;
            }
        }
        *ufoid()
    }

    fn eval_struct(&mut self, es: &ExprStruct) -> Id {
        for f in &es.fields {
            self.eval_expr(&f.expr);
        }
        if let Some(rest) = &es.rest {
            self.eval_expr(rest);
        }
        let id = *ufoid();
        if let Some(raw) = last_segment_ident(&es.path) {
            let tname = if raw == "Self" {
                self.enclosing_impl_type.clone()
            } else {
                Some(self.aliases.get(&raw).cloned().unwrap_or(raw))
            };
            if let Some(tname) = tname {
                let tid = self.type_intern.intern(&tname);
                insert_edge(self.facts, id, ATTR_EXPR_TYPE, tid);
            }
        }
        id
    }

    fn eval_call(&mut self, ec: &ExprCall) -> Id {
        for arg in &ec.args {
            self.eval_expr(arg);
        }
        let id = *ufoid();
        if let Expr::Path(ep) = &*ec.func {
            let segs: Vec<String> = ep
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            if segs.len() >= 2 {
                let type_seg = &segs[segs.len() - 2];
                let fn_seg = &segs[segs.len() - 1];
                let resolved_type = if type_seg == "Self" {
                    self.enclosing_impl_type.clone()
                } else if type_seg.chars().next().is_some_and(|c| c.is_uppercase()) {
                    Some(
                        self.aliases
                            .get(type_seg)
                            .cloned()
                            .unwrap_or_else(|| type_seg.clone()),
                    )
                } else {
                    None
                };
                if let Some(tname) = resolved_type {
                    // Constructor heuristic only for canonical constructors (`new`/`default`/`empty`/`from_*`/`open`/`with_*`)
                    // OR an actual method call in the Avalanche graph (`Type::fn_seg`).
                    let tid = self.type_intern.intern(&tname);
                    let mn_id = self.name_intern.intern(fn_seg);
                    let fake_recv = *ufoid();
                    insert_edge(self.facts, fake_recv, ATTR_EXPR_TYPE, tid);
                    insert_edge(self.facts, id, ATTR_CALL_RECV, fake_recv);
                    insert_edge(self.facts, id, ATTR_CALL_METHOD, mn_id);
                    if matches!(fn_seg.as_str(), "new" | "default" | "empty") {
                        insert_edge(self.facts, id, ATTR_EXPR_TYPE, tid);
                    }
                }
            } else if segs.len() == 1 {
                if let Some(tr) = self.fn_rets.get(&segs[0]) {
                    let tid = register_type_ref(self.facts, self.type_intern, tr);
                    insert_edge(self.facts, id, ATTR_EXPR_TYPE, tid);
                }
            }
        } else {
            self.eval_expr(&ec.func);
        }
        id
    }

    fn eval_field(&mut self, ef: &ExprField) -> Id {
        let base = self.eval_expr(&ef.base);
        let id = *ufoid();
        if let syn::Member::Named(ident) = &ef.member {
            let fn_id = self.name_intern.intern(&ident.to_string());
            insert_edge(self.facts, id, ATTR_FIELD_OF, base);
            insert_edge(self.facts, id, ATTR_ACCESS_NAME, fn_id);
        }
        id
    }

    fn eval_try(&mut self, et: &ExprTry) -> Id {
        let inner = self.eval_expr(&et.expr);
        let id = *ufoid();
        insert_edge(self.facts, id, ATTR_UNWRAP_OF, inner);
        id
    }

    fn eval_method_call(&mut self, mc: &ExprMethodCall) -> Id {
        let recv_id = self.eval_expr(&mc.receiver);
        for arg in &mc.args {
            self.eval_expr(arg);
        }
        let call_id = *ufoid();
        let method_name = mc.method.to_string();
        let mn_id = self.name_intern.intern(&method_name);
        insert_edge(self.facts, call_id, ATTR_CALL_RECV, recv_id);
        insert_edge(self.facts, call_id, ATTR_CALL_METHOD, mn_id);

        // Built-in wrapper / identity / iterator propagators (no type guess invented).
        match method_name.as_str() {
            "unwrap" | "expect" | "unwrap_or_default" | "unwrap_unchecked" => {
                insert_edge(self.facts, call_id, ATTR_UNWRAP_OF, recv_id);
            }
            "clone" | "to_owned" | "as_ref" | "as_mut" | "deref" | "borrow" | "context"
            | "with_context" | "ok" | "iter" | "iter_mut" | "into_iter" => {
                insert_edge(self.facts, call_id, ATTR_ASSIGNED_FROM, recv_id);
            }
            "next" | "first" | "last" | "pop" | "get" => {
                insert_edge(self.facts, call_id, ATTR_ITER_OF, recv_id);
            }
            _ => {}
        }

        if self.method_names.contains(&method_name) {
            self.calls.push(CallSiteRecord {
                call_id,
                path: self.path.to_owned(),
                method_name,
                site: site_of(self.path, mc.method.span(), self.offset),
                arg_arity: mc.args.len(),
            });
        }
        call_id
    }

    fn eval_if(&mut self, ei: &ExprIf) -> Id {
        self.push_scope();
        self.eval_expr(&ei.cond);
        let out = *ufoid();
        let mut last = None;
        for stmt in &ei.then_branch.stmts {
            last = self.eval_stmt(stmt);
        }
        if let Some(l) = last {
            insert_edge(self.facts, out, ATTR_ASSIGNED_FROM, l);
        }
        self.pop_scope();
        if let Some((_, else_expr)) = &ei.else_branch {
            let e_id = self.eval_expr(else_expr);
            insert_edge(self.facts, out, ATTR_ASSIGNED_FROM, e_id);
        }
        out
    }

    fn eval_let(&mut self, el: &ExprLet) -> Id {
        let src = self.eval_expr(&el.expr);
        self.bind_pat_typed(&el.pat, None, Some(src));
        *ufoid()
    }

    fn eval_stmt(&mut self, stmt: &Stmt) -> Option<Id> {
        match stmt {
            Stmt::Local(Local { pat, init, .. }) => {
                let src = init.as_ref().map(|i| {
                    let e = self.eval_expr(&i.expr);
                    if let Some((_, div)) = &i.diverge {
                        self.eval_expr(div);
                    }
                    e
                });
                self.bind_pat_typed(pat, None, src);
                None
            }
            Stmt::Expr(e, semi) => {
                let id = self.eval_expr(e);
                if semi.is_none() {
                    Some(id)
                } else {
                    None
                }
            }
            Stmt::Item(item) => {
                self.visit_item(item);
                None
            }
            Stmt::Macro(_) => None,
        }
    }

    fn visit_fn_sig_and_body(&mut self, sig: &syn::Signature, block: &syn::Block) {
        self.push_scope();
        for inp in &sig.inputs {
            match inp {
                FnArg::Receiver(_) => {
                    if let Some(st) = &self.enclosing_impl_type {
                        let vid = *ufoid();
                        let tid = self.type_intern.intern(st);
                        insert_edge(self.facts, vid, ATTR_EXPR_TYPE, tid);
                        self.bind_var("self", vid);
                    }
                }
                FnArg::Typed(pt) => {
                    self.bind_pat_typed(&pt.pat, Some(&pt.ty), None);
                }
            }
        }
        for stmt in &block.stmts {
            self.eval_stmt(stmt);
        }
        self.pop_scope();
    }
}

impl<'ast> Visit<'ast> for BodyExtractor<'_> {
    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        let prev = self.enclosing_impl_type.take();
        self.enclosing_impl_type = unwrap_type(&node.self_ty, None, self.aliases).map(|tr| tr.head);
        for item in &node.items {
            if let ImplItem::Fn(m) = item {
                self.visit_fn_sig_and_body(&m.sig, &m.block);
            }
        }
        self.enclosing_impl_type = prev;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        self.visit_fn_sig_and_body(&node.sig, &node.block);
    }

    fn visit_trait_item_fn(&mut self, node: &'ast syn::TraitItemFn) {
        if let Some(block) = &node.default {
            self.visit_fn_sig_and_body(&node.sig, block);
        }
    }
}

fn build_avalanche_rules() -> Result<(TribleSet, Vec<Id>)> {
    let mut aliases: Vec<(&str, Id)> = vec![
        ("expr_type", ATTR_EXPR_TYPE),
        ("assigned_from", ATTR_ASSIGNED_FROM),
        ("field_of", ATTR_FIELD_OF),
        ("access_name", ATTR_ACCESS_NAME),
        ("has_field", ATTR_HAS_FIELD),
        ("field_name", ATTR_FIELD_NAME),
        ("field_type", ATTR_FIELD_TYPE),
        ("unwrap_of", ATTR_UNWRAP_OF),
        ("inner_ok_type", ATTR_INNER_OK_TYPE),
        ("iter_of", ATTR_ITER_OF),
        ("inner_elem_type", ATTR_INNER_ELEM_TYPE),
        ("call_recv", ATTR_CALL_RECV),
        ("call_method", ATTR_CALL_METHOD),
        ("method_on", ATTR_METHOD_ON),
        ("method_name", ATTR_METHOD_NAME),
        ("method_ret", ATTR_METHOD_RET),
        ("resolves_to", ATTR_RESOLVES_TO),
    ];
    for var in [
        "v", "e", "t", "fe", "base", "fn_nm", "fld", "ft", "u", "wt", "it", "call", "recv", "m",
        "im", "rt",
    ] {
        aliases.push((var, *ufoid()));
    }

    let mut rule_src = String::new();
    for (name, id) in &aliases {
        rule_src.push_str(&format!("alias {name} = id\"{id:x}\";\n"));
    }
    let mut emit_rule = |matches: &[&str], emits: &[&str]| {
        let rid = *ufoid();
        rule_src.push_str(&format!("rule id\"{rid:x}\" {{\n  operation POSITIVE;\n"));
        for m in matches {
            let cid = *ufoid();
            rule_src.push_str(&format!("  matches id\"{cid:x}\" {m};\n"));
        }
        for e in emits {
            let cid = *ufoid();
            rule_src.push_str(&format!("  emits id\"{cid:x}\" {e};\n"));
        }
        rule_src.push_str("}\n");
    };

    // R1: Local binding copy propagation
    emit_rule(
        &["(?v @assigned_from ?e)", "(?e @expr_type ?t)"],
        &["(?v @expr_type ?t)"],
    );
    // R2: Struct field-access type propagation
    emit_rule(
        &[
            "(?fe @field_of ?base)",
            "(?fe @access_name ?fn_nm)",
            "(?base @expr_type ?t)",
            "(?t @has_field ?fld)",
            "(?fld @field_name ?fn_nm)",
            "(?fld @field_type ?ft)",
        ],
        &["(?fe @expr_type ?ft)"],
    );
    // R3: Unwrap / `?` inner type propagation
    emit_rule(
        &[
            "(?u @unwrap_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @inner_ok_type ?it)",
        ],
        &["(?u @expr_type ?it)"],
    );
    // R4: Iterator element type propagation
    emit_rule(
        &[
            "(?u @iter_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @inner_elem_type ?it)",
        ],
        &["(?u @expr_type ?it)"],
    );
    // R5: Method-call resolution to in-revision impl method
    emit_rule(
        &[
            "(?call @call_recv ?recv)",
            "(?call @call_method ?m)",
            "(?recv @expr_type ?t)",
            "(?im @method_on ?t)",
            "(?im @method_name ?m)",
        ],
        &["(?call @resolves_to ?im)"],
    );
    // R6: Method return-type propagation across chained calls
    emit_rule(
        &["(?call @resolves_to ?im)", "(?im @method_ret ?rt)"],
        &["(?call @expr_type ?rt)"],
    );

    let fragment = text::parse(rule_src.into_bytes().into())
        .map_err(|e| anyhow!("parse rust-nav-v2 avalanche rules: {e:?}"))?;
    let (_, facts, _, _) = fragment.into_parts();
    let revs: Vec<Id> = find!(
        rev: Id,
        pattern!(&facts, [{ ?rev @ r::operation: r::POSITIVE }])
    )
    .collect();
    Ok((facts, revs))
}

/// Run the six deterministic weakly-acyclic Avalanche method-resolution rules
/// once over a revision's already-parsed Rust ASTs.
pub(crate) fn resolve_methods(parsed_files: &[(&str, &Parsed)]) -> Result<MethodResolution> {
    let mut aliases: HashMap<String, String> = HashMap::new();
    let mut fields: HashMap<(String, String), Vec<TypeRef>> = HashMap::new();
    let mut methods: Vec<MethodDef> = Vec::new();
    let mut fn_rets_all: HashMap<String, Vec<TypeRef>> = HashMap::new();

    // Pass 1: declarations (type aliases, struct fields, free-fn return types, impl methods).
    for &(path, parsed) in parsed_files {
        let mut dc = DeclCollector {
            path,
            offset: parsed.line_offset,
            module: Vec::new(),
            aliases: HashMap::new(),
            fields: HashMap::new(),
            methods: Vec::new(),
            fn_rets: HashMap::new(),
        };
        dc.visit_file(&parsed.file);
        aliases.extend(dc.aliases);
        for (k, v) in dc.fields {
            fields.entry(k).or_default().extend(v);
        }
        methods.extend(dc.methods);
        for (k, v) in dc.fn_rets {
            fn_rets_all.entry(k).or_default().extend(v);
        }
    }

    // Keep unambiguous free-function return types only.
    let mut fn_rets: HashMap<String, TypeRef> = HashMap::new();
    for (fname, trs) in fn_rets_all {
        let mut heads: Vec<&str> = trs.iter().map(|t| t.head.as_str()).collect();
        heads.sort_unstable();
        heads.dedup();
        if heads.len() == 1 {
            fn_rets.insert(fname, trs.into_iter().next().expect("non-empty"));
        }
    }

    // Sort method definitions deterministically by (path, site, declared) for stable indexing.
    methods.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.site.start.line.cmp(&b.site.start.line))
            .then_with(|| a.site.start.column.cmp(&b.site.start.column))
            .then_with(|| a.declared.cmp(&b.declared))
    });

    let method_names: HashSet<String> = methods.iter().map(|m| m.method_name.clone()).collect();
    if methods.is_empty() {
        let (rule_facts, rule_revs) = build_avalanche_rules()?;
        let analysis = analyze(&rule_facts, rule_revs.iter().copied())
            .map_err(|e| anyhow!("avalanche analyze: {e:?}"))?;
        return Ok(MethodResolution {
            defs: Vec::new(),
            calls: Vec::new(),
            verdict: analysis.termination,
            firings: 0,
        });
    }

    let mut type_intern = Interner::default();
    let mut name_intern = Interner::default();
    let mut facts = TribleSet::new();

    // Seed unambiguous struct field types.
    for ((sname, fname), trs) in &fields {
        let mut heads: Vec<&str> = trs.iter().map(|t| t.head.as_str()).collect();
        heads.sort_unstable();
        heads.dedup();
        if heads.len() == 1 {
            let sid = type_intern.intern(sname);
            let fid = *ufoid();
            let fn_id = name_intern.intern(fname);
            let ft_id = register_type_ref(&mut facts, &mut type_intern, &trs[0]);
            insert_edge(&mut facts, sid, ATTR_HAS_FIELD, fid);
            insert_edge(&mut facts, fid, ATTR_FIELD_NAME, fn_id);
            insert_edge(&mut facts, fid, ATTR_FIELD_TYPE, ft_id);
        }
    }

    // Seed impl methods.
    let mut method_idx_by_eval: HashMap<Id, usize> = HashMap::with_capacity(methods.len());
    for (idx, m) in methods.iter().enumerate() {
        method_idx_by_eval.insert(m.eval_id, idx);
        let tid = type_intern.intern(&m.type_name);
        let mn_id = name_intern.intern(&m.method_name);
        insert_edge(&mut facts, m.eval_id, ATTR_METHOD_ON, tid);
        insert_edge(&mut facts, m.eval_id, ATTR_METHOD_NAME, mn_id);
        if let Some(tr) = &m.ret_type {
            let rt_id = register_type_ref(&mut facts, &mut type_intern, tr);
            insert_edge(&mut facts, m.eval_id, ATTR_METHOD_RET, rt_id);
        }
    }

    // Pass 2: walk bodies once on the already-parsed ASTs.
    let mut call_records: Vec<CallSiteRecord> = Vec::new();
    for &(path, parsed) in parsed_files {
        let mut be = BodyExtractor {
            path,
            offset: parsed.line_offset,
            aliases: &aliases,
            fn_rets: &fn_rets,
            method_names: &method_names,
            type_intern: &mut type_intern,
            name_intern: &mut name_intern,
            facts: &mut facts,
            calls: &mut call_records,
            scopes: vec![HashMap::new()],
            enclosing_impl_type: None,
        };
        be.visit_file(&parsed.file);
    }

    // Analyze & execute the 6 positive Avalanche rules to quiescence.
    let (rule_facts, rule_revs) = build_avalanche_rules()?;
    let analysis = analyze(&rule_facts, rule_revs.iter().copied())
        .map_err(|e| anyhow!("rust-nav-v2 avalanche analyze failed: {e:?}"))?;
    if !matches!(
        analysis.termination,
        TerminationVerdict::WeaklyAcyclic { .. }
    ) {
        bail!(
            "rust-nav-v2 avalanche rules must be weakly acyclic, got {:?}",
            analysis.termination
        );
    }

    let mut env = Environment::new();
    env.extend(&facts);
    env.extend(&rule_facts);
    env.select(rule_revs.iter().copied());
    let advance = env
        .advance(50_000_000)
        .map_err(|e| anyhow!("rust-nav-v2 avalanche advance failed: {e:?}"))?;
    if advance.progress != Progress::Quiescent {
        bail!(
            "rust-nav-v2 avalanche did not reach quiescence ({:?})",
            advance.progress
        );
    }
    let derived = env.facts();

    // Collect derived `call_id -> {method_idx}` bindings.
    let mut resolved_map: BTreeMap<Id, BTreeSet<usize>> = BTreeMap::new();
    for trible in derived.iter() {
        if *trible.a() == ATTR_RESOLVES_TO {
            if let Ok(m_id) = trible.v::<inlineencodings::GenId>().try_from_inline::<Id>() {
                if let Some(&m_idx) = method_idx_by_eval.get(&m_id) {
                    resolved_map.entry(*trible.e()).or_default().insert(m_idx);
                }
            }
        }
    }

    // Decide unique syntactic candidate vs competing candidates vs unresolved per call site.
    let mut calls = Vec::with_capacity(call_records.len());
    for rec in call_records {
        let outcome = match resolved_map.get(&rec.call_id) {
            None => MethodOutcome::Unresolved,
            Some(cands) if cands.is_empty() => MethodOutcome::Unresolved,
            Some(cands) => {
                // Filter by call argument arity when matching arity candidates exist.
                let arity_ok: Vec<usize> = cands
                    .iter()
                    .copied()
                    .filter(|&idx| methods[idx].arg_arity == rec.arg_arity)
                    .collect();
                let finalists: Vec<usize> = if !arity_ok.is_empty() {
                    arity_ok
                } else {
                    cands.iter().copied().collect()
                };
                match finalists.as_slice() {
                    [only] => MethodOutcome::Unique(*only),
                    [] => MethodOutcome::Unresolved,
                    _ => MethodOutcome::Ambiguous,
                }
            }
        };
        calls.push(MethodCallResolution {
            path: rec.path,
            method_name: rec.method_name,
            site: rec.site,
            outcome,
        });
    }

    Ok(MethodResolution {
        defs: methods,
        calls,
        verdict: analysis.termination,
        firings: advance.firings.len(),
    })
}
