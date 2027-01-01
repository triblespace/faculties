//! Syntactic Rust method-call resolution via fourteen weakly-acyclic positive
//! Avalanche rules (`triblespace::core::reactive`) over already-parsed
//! `syn::File` ASTs (`RESOLVER_RUST_NAV_V2`).
//!
//! Pure over parsed syntax: names no `Pile`, `Storage`, or `Collection` in any
//! signature. Consumes the exact [`Parsed`] trees and [`Resolver`] path/scope
//! resolution already memoised during ingest — zero second `syn::parse_file`
//! pass and zero bare short-name type/alias collisions across modules.
//!
//! Fourteen positive rules (1 stratum, `max_construct_rank = 0`, verified
//! `TerminationVerdict::WeaklyAcyclic` via `reactive::analysis::analyze`):
//! 1. `local_type` — local binding copy propagation (`let y = x;`),
//! 2. `field_type` — struct, tuple-struct, and tuple field/element propagation (`base.field`, `base.0`, `let (a, b) = base;`, `let S { f, .. } = s;`, `let W(a, _) = w;`),
//! 3. `unwrap` — owned `Option`/`Result` inner type propagation (`?`, inherent by-value `.unwrap()`/`.expect(msg)`/`.unwrap_or_default()`/`.unwrap_unchecked()`),
//! 4. `iter_elem` — language-level `for x in coll` / `coll[i]` element type propagation,
//! 5. `method_resolve` — `(canonical_recv_type, call_kind:method/arity)` -> in-revision `impl` method declaration,
//! 6. `method_ret` — return-type propagation across chained method calls (`a.b().c()`),
//! 7. `branch_both` — pure Copy-only branch intersection across non-diverging `if`/`match` arms,
//! 8. `result_ok` — inherent by-value `Result::ok()` converts owned `@Result<T>` -> owned `@Option<T>`,
//! 9. `ref_of` — `&expr` demotes owned wrappers/collections/tuples structurally via `demote_borrowed` and never forwards `@Future`,
//! 10. `match_unwrap` — `Some(x)`/`Ok(x)` pattern matching unwraps both owned and borrowed `Option`/`Result`,
//! 11. `await_of` — `.await` unwraps `@Future<T>` produced by `async fn` / `async` impl methods, never exposing `T` before `.await` or passing through non-future `IntoFuture` types,
//! 12. `async_body_await` — `.await` unwraps a return/macro-free `async { ... }` block's body type without collapsing nested future layers,
//! 13. `async_body_copy` — local copy propagation of `async { ... }` block futures (`let g = f; g.await`),
//! 14. `synth_field_type` — populates synthetic tuple-literal slot field types from each element expression (`(a, b)`).
//!
//! Each derived positive candidate carries its exact causal [`Prov`] (every
//! participating AST file plus every cross-file [`Dep`] read through
//! [`Resolver`]), so storage can key `v2` bindings monotonically by what they
//! depend on rather than by scan. Readers count distinct satisfied target
//! declarations on a `v2`-covered scan (`1` = unique syntactic candidate,
//! `>= 2` = `method-ambiguous`, `0` = unresolved `method`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{Result, anyhow, bail};
use syn::punctuated::Punctuated;
use syn::token::Plus;
use syn::visit::{self, Visit};
use syn::{
    BinOp, Expr, ExprCall, ExprField, ExprIf, ExprLet, ExprMethodCall, ExprPath, ExprStruct,
    ExprTry, Fields, FnArg, GenericArgument, GenericParam, Generics, ImplItem, ItemFn, ItemImpl,
    ItemMod, ItemStruct, ItemTrait, ItemType, Lit, Local, Pat, PathArguments, ReturnType, Stmt,
    TraitBound, TraitBoundModifier, Type, TypeParamBound, WherePredicate,
};
use triblespace::core::id::{Id, ufoid};
use triblespace::core::reactive::analysis::{TerminationVerdict, analyze};
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::{Environment, Progress, text};
use triblespace::core::trible::{Trible, TribleSet};
use triblespace::macros::id_hex;
use triblespace::prelude::*;

use super::resolve::{Dep, Parsed, Resolver, Role, Site, Target, site_of};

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
/// Ephemeral Avalanche attribute IDs for pure Copy-only branch intersection (`R7`),
/// minted with `trible genid` on 2026-12-31.
const ATTR_BRANCH_BOTH_A: Id = id_hex!("A38BFE5491AFC2068C3B096716448F43");
const ATTR_BRANCH_BOTH_B: Id = id_hex!("C1A2E6F0B17259791D7FF77D897CDDBB");
/// Ephemeral Avalanche attribute IDs for owned-vs-borrowed `Option`/`Result`
/// handling and inherent `Result::ok()` (`R8`/`R9`/`R10`), minted with
/// `trible genid` on 2026-12-31.
const ATTR_MATCH_OK_TYPE: Id = id_hex!("4CE9DE394EEDD282ACD3FAAB77B8C0EF");
const ATTR_RESULT_TO_OPTION: Id = id_hex!("C5CEE87E7F3D1FFD0D6BB29862C3AFCC");
const ATTR_RESULT_OK_OF: Id = id_hex!("D5DE32C29081D06BEF9D159F0353E6D5");
const ATTR_MATCH_UNWRAP_OF: Id = id_hex!("58FCB3632D3534CE11A6E586FCE129DC");
const ATTR_REF_OF: Id = id_hex!("BCC43112410634C1A46098B772AE316F");
const ATTR_BORROWED_TYPE: Id = id_hex!("1ACAC242BB791208336AC58F97F39677");
/// Ephemeral Avalanche attribute IDs for `async`/`.await` future wrapping
/// (`R11`/`R12`/`R13`), minted with `trible genid` on 2026-12-31.
const ATTR_AWAIT_OF: Id = id_hex!("A4DEE81D81AF007C548629F242C244FE");
const ATTR_FUTURE_OUTPUT_TYPE: Id = id_hex!("CF5E63D4C6E541B1ACC78F0CD8707FDF");
const ATTR_ASYNC_BODY: Id = id_hex!("83DEA19FAE0B38C7F06ED2DA418262AE");
/// Ephemeral Avalanche attribute IDs for owned `Option`/`Result` inherent
/// combinators (`R15`–`R18`), minted with `trible genid` on 2026-12-31.
const ATTR_IS_OWNED_OPTION: Id = id_hex!("AC4A392EFE4E9CDFD36E2DF4708AC0F9");
const ATTR_IS_OWNED_RESULT: Id = id_hex!("45961CD541E4BDAB109EBA12C5F28DCB");
const ATTR_OPTION_TO_RESULT: Id = id_hex!("DFC68D7A3534F48617FB446CB793F5D4");
const ATTR_OPTION_OK_OR_OF: Id = id_hex!("7B3CABE5C48134366F91649CFA2A61EC");
const ATTR_OK_PRESERVE_OF: Id = id_hex!("B3D86A446BE486E953CD17D8065BEC08");
const ATTR_OPT_PRESERVE_OF: Id = id_hex!("6BD6FC5F5DAFC517FCF7C67B7A829F86");
const ATTR_RES_PRESERVE_OF: Id = id_hex!("EC56171FC15B8851A64060BFD83B1F9C");
const ATTR_OPT_UNWRAP_OF: Id = id_hex!("C400B2BC40F0A364974C43CC538BF24C");
const ATTR_MAP_OPT_RECV: Id = id_hex!("5E80B4EBA9A157EA06889238D26FD5D4");
const ATTR_MAP_OPT_SYNTH: Id = id_hex!("5706BC25C117DEE6A8345641C5E322F1");
const ATTR_MAP_RES_RECV: Id = id_hex!("36CD2A0AE0D5E6774B36F1FEA1F1D05F");
const ATTR_MAP_RES_SYNTH: Id = id_hex!("35490AB302F1A9B54D2A4ACE531DAF89");
const ATTR_SYNTH_OK_FROM: Id = id_hex!("446CA72DDDDDE0EB089AD165ED325E09");
const ATTR_AND_THEN_RECV: Id = id_hex!("A51CB63B778BB5B97AC0544728B740BF");
const ATTR_AND_THEN_BODY: Id = id_hex!("D54AA3BFCF350D977018A4676C7AE858");
const OWNED_MARKER_ID: Id = id_hex!("57652087756865DAC9928B9AF534926A");
/// Ephemeral Avalanche attribute IDs for positive-evidence scalar/range/map
/// `Expr::Index` resolution and `usize` binary arithmetic (`R19`–`R20`),
/// minted with `trible genid` on 2027-01-01.
const ATTR_IS_USIZE: Id = id_hex!("12CF5885A124F85486081960135F04F6");
const ATTR_IS_RANGE: Id = id_hex!("760F1A34E852B0BB5EAD445F2C66861A");
const ATTR_IS_STD_MAP_KEY: Id = id_hex!("E037EC46B38E0DCAEFA3187E6A89CEFA");
const ATTR_SCALAR_INDEX_ELEM: Id = id_hex!("20E4121E46C5165DED36BDC4A12FF22A");
const ATTR_SLICE_INDEX_TYPE: Id = id_hex!("54F69EDD96A26F3EBCE124605974F85B");
const ATTR_MAP_INDEX_VAL: Id = id_hex!("30EB3F9F19FEF30CE9908162439ABDBA");
const ATTR_INDEX_BASE: Id = id_hex!("71412510E2374F1F7F29D54E657C5691");
const ATTR_INDEX_KEY: Id = id_hex!("3B28E40B9424AC5FDE352D2391DB0BE2");
const ATTR_USIZE_BIN_A: Id = id_hex!("1610D714C483A2F88D69CB3C964BD4D2");
const ATTR_USIZE_BIN_B: Id = id_hex!("21E949FB3D7674D45DB88A825441BB4E");

/// Causal provenance of one positive `rust-nav-v2` derivation.
///
/// - `units`: repo-relative paths of other files whose AST declarations
///   (impl blocks, intermediate `method_ret` impls, struct fields, free-fn
///   returns, type aliases) participated in the derivation.
/// - `deps`: cross-file [`Dep`]s (`Name`, `Present`, `Absent`) read through
///   [`Resolver`] while resolving type/function paths along the derivation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Prov {
    pub units: BTreeSet<String>,
    pub deps: BTreeSet<Dep>,
}

impl Prov {
    fn merge(&mut self, other: &Prov) {
        self.units.extend(other.units.iter().cloned());
        self.deps.extend(other.deps.iter().cloned());
    }

    /// Normalize provenance relative to the caller's own file:
    /// - The caller's unit is already pinned by the occurrence entity's core.
    /// - Any `Dep::Name` or `Dep::Present` on a file already pinned by exact
    ///   unit bytes (`caller_path` or `self.units`) is redundant and dropped;
    ///   `Dep::Absent` is always retained.
    fn normalize_for_caller(&mut self, caller_path: &str) {
        self.units.remove(caller_path);
        let pinned_units = &self.units;
        self.deps.retain(|dep| match dep {
            Dep::Absent(_) => true,
            Dep::Name { path, .. } | Dep::Present(path) => {
                path != caller_path && !pinned_units.contains(path)
            }
        });
    }
}

/// One inherent or trait `impl` method definition discovered in a scan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodDef {
    /// Ephemeral Avalanche node ID for this run.
    pub(crate) eval_id: Id,
    pub path: String,
    pub module: String,
    /// Canonical in-revision receiver type identity (`"{file}::{module}::{declared}"`).
    pub owner_key: String,
    pub type_name: String,
    pub trait_name: Option<String>,
    pub method_name: String,
    /// Stable display spelling within the defining impl (`"Type::method"` or `"<Type as Trait>::method"`).
    pub declared: String,
    pub site: Site,
    pub has_self: bool,
    pub arg_arity: usize,
    pub(crate) ret_type: Option<TypeRef>,
    pub(crate) self_prov: Prov,
    pub(crate) ret_prov: Prov,
}

/// One positive in-revision candidate derived for a `.method(...)` call site.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodCandidate {
    /// Index into [`MethodResolution::defs`].
    pub def_idx: usize,
    /// Exact causal dependencies required for this candidate to hold in a scan.
    pub prov: Prov,
}

/// One `.method(...)` call site evaluated by the v2 Avalanche pass.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MethodCallResolution {
    pub path: String,
    pub method_name: String,
    pub site: Site,
    /// All derived positive candidates (0 = unresolved, 1 = unique syntactic
    /// candidate, >= 2 = competing / ambiguous).
    pub candidates: Vec<MethodCandidate>,
}

/// Complete output of running the 6 deterministic Avalanche method rules over
/// one revision's already-parsed files.
#[derive(Clone, Debug)]
pub struct MethodResolution {
    /// Syntactic impl sites are shared by every revision holding the file.
    /// Only the subset with a resolved receiver participates in the rules.
    pub sites: BTreeMap<Site, String>,
    pub defs: Vec<MethodDef>,
    pub calls: Vec<MethodCallResolution>,
    pub verdict: TerminationVerdict,
    pub firings: usize,
}

/// Recursive algebraic canonical type reference resolved through [`Resolver`].
///
/// Every [`TypeRef::Named`] key is a canonical in-revision target key
/// (`"{file}::{module}::{declared}"`), never a bare short type name.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) enum TypeRef {
    Named(String),
    Option(Box<TypeRef>),
    BorrowedOption(Box<TypeRef>),
    Result(Box<TypeRef>),
    BorrowedResult(Box<TypeRef>),
    Collection {
        kind: &'static str,
        elem: Box<TypeRef>,
    },
    Map {
        kind: &'static str,
        key: Option<Box<TypeRef>>,
        val: Box<TypeRef>,
    },
    Tuple {
        borrowed: bool,
        elems: Vec<Option<TypeRef>>,
    },
    Future(Box<TypeRef>),
    Usize,
    BorrowedUsize,
    Range,
    BorrowedRange,
    StdStr,
}

impl TypeRef {
    fn as_named(&self) -> Option<&str> {
        match self {
            TypeRef::Named(key) => Some(key.as_str()),
            _ => None,
        }
    }

    fn depth(&self) -> usize {
        match self {
            TypeRef::Named(_)
            | TypeRef::Usize
            | TypeRef::BorrowedUsize
            | TypeRef::Range
            | TypeRef::BorrowedRange
            | TypeRef::StdStr => 1,
            TypeRef::Map { key, val, .. } => {
                1 + key.as_deref().map_or(0, TypeRef::depth).max(val.depth())
            }
            TypeRef::Option(inner)
            | TypeRef::BorrowedOption(inner)
            | TypeRef::Result(inner)
            | TypeRef::BorrowedResult(inner)
            | TypeRef::Collection { elem: inner, .. }
            | TypeRef::Future(inner) => 1 + inner.depth(),
            TypeRef::Tuple { elems, .. } => {
                1 + elems
                    .iter()
                    .flatten()
                    .map(TypeRef::depth)
                    .max()
                    .unwrap_or(0)
            }
        }
    }

    fn canonical_key(&self) -> String {
        match self {
            TypeRef::Named(key) => key.clone(),
            TypeRef::Option(inner) => format!("@Option<{}>", inner.canonical_key()),
            TypeRef::BorrowedOption(inner) => format!("@&Option<{}>", inner.canonical_key()),
            TypeRef::Result(inner) => format!("@Result<{}>", inner.canonical_key()),
            TypeRef::BorrowedResult(inner) => format!("@&Result<{}>", inner.canonical_key()),
            TypeRef::Collection { kind, elem } => format!("@{kind}[{}]", elem.canonical_key()),
            TypeRef::Map { kind, key, val } => {
                let k = key
                    .as_deref()
                    .map_or("_".to_owned(), TypeRef::canonical_key);
                format!("@{kind}[{k},{}]", val.canonical_key())
            }
            TypeRef::Usize => "@usize".to_owned(),
            TypeRef::BorrowedUsize => "@&usize".to_owned(),
            TypeRef::Range => "@Range".to_owned(),
            TypeRef::BorrowedRange => "@&Range".to_owned(),
            TypeRef::StdStr => "@&str".to_owned(),
            TypeRef::Tuple { borrowed, elems } => {
                let prefix = if *borrowed { "@&Tuple" } else { "@Tuple" };
                let parts: Vec<String> = elems
                    .iter()
                    .map(|e| {
                        e.as_ref()
                            .map_or_else(|| "_".to_owned(), TypeRef::canonical_key)
                    })
                    .collect();
                format!("{prefix}<{}>", parts.join(","))
            }
            TypeRef::Future(inner) => format!("@Future<{}>", inner.canonical_key()),
        }
    }

    /// Structurally demote a type under `&T` / `ref` / borrowed iteration:
    /// - concrete `Named` types stay transparent for `&self` method dispatch,
    /// - `Option`/`Result` become borrowed and recursively demote their payload
    ///   (so `&Option<Option<A>>` yields `&Option<A>` under `if let Some(y)`),
    /// - collections demote their element type (so `&Vec<Option<A>>` and `&[Option<A>]`
    ///   yield `&Option<A>` in `for` loops),
    /// - tuples become borrowed and demote every element (match ergonomics on `&(Option<A>, B)`),
    /// - `Future` returns `None` (`&F` does not implement `Future` / `IntoFuture`).
    fn demote_borrowed(&self) -> Option<TypeRef> {
        match self {
            TypeRef::Named(key) => Some(TypeRef::Named(key.clone())),
            TypeRef::Option(inner) | TypeRef::BorrowedOption(inner) => {
                Some(TypeRef::BorrowedOption(Box::new(inner.demote_borrowed()?)))
            }
            TypeRef::Result(inner) | TypeRef::BorrowedResult(inner) => {
                Some(TypeRef::BorrowedResult(Box::new(inner.demote_borrowed()?)))
            }
            TypeRef::Collection { kind, elem } => Some(TypeRef::Collection {
                kind,
                elem: Box::new(elem.demote_borrowed()?),
            }),
            TypeRef::Map { kind, key, val } => Some(TypeRef::Map {
                kind,
                key: key
                    .as_deref()
                    .and_then(|k| k.demote_borrowed().map(Box::new)),
                val: Box::new(val.demote_borrowed()?),
            }),
            TypeRef::Usize | TypeRef::BorrowedUsize => Some(TypeRef::BorrowedUsize),
            TypeRef::Range | TypeRef::BorrowedRange => Some(TypeRef::BorrowedRange),
            TypeRef::StdStr => Some(TypeRef::StdStr),
            TypeRef::Tuple { elems, .. } => {
                let demoted: Vec<Option<TypeRef>> = elems
                    .iter()
                    .map(|e| e.as_ref().and_then(TypeRef::demote_borrowed))
                    .collect();
                if demoted.iter().any(Option::is_some) {
                    Some(TypeRef::Tuple {
                        borrowed: true,
                        elems: demoted,
                    })
                } else {
                    None
                }
            }
            TypeRef::Future(_) => None,
        }
    }
}

#[derive(Clone, Debug)]
struct AliasEntry {
    ty: TypeRef,
    prov: Prov,
}

#[derive(Default)]
struct Interner {
    by_str: HashMap<String, Id>,
    registered: HashSet<Id>,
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

fn canonical_key(target: &Target) -> String {
    format!("{}::{}::{}", target.file, target.module, target.declared)
}

fn canonical_local_key(file: &str, module: &[String], name: &str) -> String {
    format!("{file}::{}::{name}", module.join("::"))
}

fn last_segment_ident(path: &syn::Path) -> Option<String> {
    path.segments.last().map(|s| s.ident.to_string())
}

/// Canonical identity of a non-parameterized trait path in `(file, module)`.
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
enum TraitIdentity {
    /// Resolved by [`Resolver`] to an in-revision `trait` item (`"{file}::{module}::{name}"`).
    InRevision(String),
    /// External / std / unresolved trait path, keyed by exact leading-colon +
    /// segment idents so `alt::Layout` never conflates with bare `Layout`.
    External {
        leading_colon: bool,
        segments: Vec<String>,
    },
}

#[derive(Clone, Debug)]
enum BoundOutcome {
    Resolved(TypeRef, Prov),
    Ambiguous,
}

#[derive(Clone, Debug, Default)]
struct TypeScope {
    /// Enclosing concrete `Self` type key (struct or concrete `impl`).
    self_ty: Option<(String, Prov)>,
    /// Canonical trait identity of an enclosing positive, non-parameterized trait `impl`.
    impl_trait: Option<(TraitIdentity, Prov)>,
    /// Non-GAT `ImplItem::Type` declarations resolved in the enclosing trait `impl`.
    impl_assoc: HashMap<String, (TypeRef, Prov)>,
    /// In-scope generic type parameter names (always shadow module-level types).
    type_params: HashSet<String>,
    /// Block-local type/trait/module/`use` names that shadow outer module-level paths.
    local_type_shadows: HashSet<String>,
    /// Qualified associated-type equality bounds keyed by `(param_or_self, trait_id, assoc)`.
    assoc_by_trait: HashMap<(String, TraitIdentity, String), BoundOutcome>,
    /// Unqualified associated-type equality bounds keyed by `(param_or_self, assoc)`.
    assoc_unqualified: HashMap<(String, String), BoundOutcome>,
}

fn resolve_trait_identity(
    segments: &[String],
    leading_colon: bool,
    file: &str,
    module: &[String],
    local_type_shadows: &HashSet<String>,
    resolver: &mut Resolver<'_>,
) -> Option<(TraitIdentity, Prov)> {
    if segments.is_empty() {
        return None;
    }
    if !leading_colon && local_type_shadows.contains(&segments[0]) {
        return None;
    }
    let (target_opt, deps) =
        resolver.resolve_segments_target_scoped(file, module, segments, leading_colon, Role::Bound);
    let prov = Prov {
        units: BTreeSet::new(),
        deps,
    };
    match target_opt {
        Some(target) if target.kind == "trait" => {
            Some((TraitIdentity::InRevision(canonical_key(&target)), prov))
        }
        Some(_) => None,
        None => Some((
            TraitIdentity::External {
                leading_colon,
                segments: segments.to_vec(),
            },
            prov,
        )),
    }
}

fn peel_bare_type_ident(mut ty: &Type) -> Option<String> {
    loop {
        match ty {
            Type::Group(g) => ty = &g.elem,
            Type::Paren(p) => ty = &p.elem,
            Type::Path(tp) => {
                if tp.qself.is_some()
                    || tp.path.leading_colon.is_some()
                    || tp.path.segments.len() != 1
                {
                    return None;
                }
                let seg = tp.path.segments.first()?;
                if !matches!(seg.arguments, PathArguments::None) {
                    return None;
                }
                return Some(seg.ident.to_string());
            }
            _ => return None,
        }
    }
}

fn record_bound_outcome<K: Eq + std::hash::Hash>(
    map: &mut HashMap<K, BoundOutcome>,
    key: K,
    tr: TypeRef,
    prov: Prov,
) -> bool {
    match map.get_mut(&key) {
        None => {
            map.insert(key, BoundOutcome::Resolved(tr, prov));
            true
        }
        Some(BoundOutcome::Resolved(existing, existing_prov)) => {
            if *existing == tr {
                existing_prov.merge(&prov);
                false
            } else {
                map.insert(key, BoundOutcome::Ambiguous);
                true
            }
        }
        Some(BoundOutcome::Ambiguous) => false,
    }
}

fn poison_bound_outcome<K: Eq + std::hash::Hash>(map: &mut HashMap<K, BoundOutcome>, key: K) {
    map.insert(key, BoundOutcome::Ambiguous);
}

impl TypeScope {
    fn is_shadowed_type(&self, first_seg: &str) -> bool {
        self.type_params.contains(first_seg) || self.local_type_shadows.contains(first_seg)
    }

    fn from_generics(
        generics: &Generics,
        supertraits: Option<&Punctuated<TypeParamBound, Plus>>,
        file: &str,
        module: &[String],
        aliases: &HashMap<String, AliasEntry>,
        resolver: &mut Resolver<'_>,
        local_type_shadows: HashSet<String>,
    ) -> Self {
        let mut scope = Self {
            local_type_shadows,
            ..Self::default()
        };
        scope.extend_from_generics(generics, supertraits, file, module, aliases, resolver);
        scope
    }

    fn extend_from_generics(
        &mut self,
        generics: &Generics,
        supertraits: Option<&Punctuated<TypeParamBound, Plus>>,
        file: &str,
        module: &[String],
        aliases: &HashMap<String, AliasEntry>,
        resolver: &mut Resolver<'_>,
    ) {
        // Record every type parameter first so later bounds mentioning another
        // type param (e.g. `U: Layout<Out = T>`) never resolve `T` to a same-named
        // concrete struct in module scope.
        for param in &generics.params {
            if let GenericParam::Type(tp) = param {
                self.type_params.insert(tp.ident.to_string());
            }
        }

        let mut raw_bounds: Vec<(String, &TraitBound)> = Vec::new();
        for param in &generics.params {
            if let GenericParam::Type(tp) = param {
                let owner = tp.ident.to_string();
                for bound in &tp.bounds {
                    if let TypeParamBound::Trait(tb) = bound {
                        raw_bounds.push((owner.clone(), tb));
                    }
                }
            }
        }
        if let Some(wc) = &generics.where_clause {
            for pred in &wc.predicates {
                if let WherePredicate::Type(pt) = pred {
                    if pt.lifetimes.is_some() {
                        continue;
                    }
                    let Some(owner) = peel_bare_type_ident(&pt.bounded_ty) else {
                        continue;
                    };
                    if owner != "Self" && !self.type_params.contains(&owner) {
                        continue;
                    }
                    for bound in &pt.bounds {
                        if let TypeParamBound::Trait(tb) = bound {
                            raw_bounds.push((owner.clone(), tb));
                        }
                    }
                }
            }
        }
        if let Some(supers) = supertraits {
            for bound in supers {
                if let TypeParamBound::Trait(tb) = bound {
                    raw_bounds.push(("Self".to_owned(), tb));
                }
            }
        }

        let mut candidates: Vec<(String, TraitIdentity, Prov, String, &Type)> = Vec::new();
        for (owner, tb) in raw_bounds {
            if !matches!(tb.modifier, TraitBoundModifier::None) || tb.path.segments.is_empty() {
                continue;
            }
            let n_segs = tb.path.segments.len();
            let earlier_have_args = tb
                .path
                .segments
                .iter()
                .take(n_segs.saturating_sub(1))
                .any(|seg| !matches!(seg.arguments, PathArguments::None));
            let Some(last_seg) = tb.path.segments.last() else {
                continue;
            };
            let PathArguments::AngleBracketed(ab) = &last_seg.arguments else {
                continue;
            };
            let has_non_assoc_arg = ab
                .args
                .iter()
                .any(|a| !matches!(a, GenericArgument::AssocType(_)));
            let trait_invalid = tb.lifetimes.is_some() || earlier_have_args || has_non_assoc_arg;

            let trait_segs: Vec<String> = tb
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let trait_resolved = if trait_invalid {
                None
            } else {
                resolve_trait_identity(
                    &trait_segs,
                    tb.path.leading_colon.is_some(),
                    file,
                    module,
                    &self.local_type_shadows,
                    resolver,
                )
            };

            for arg in &ab.args {
                if let GenericArgument::AssocType(at) = arg {
                    let assoc = at.ident.to_string();
                    if trait_invalid || at.generics.is_some() {
                        poison_bound_outcome(&mut self.assoc_unqualified, (owner.clone(), assoc));
                        continue;
                    }
                    if let Some((trait_id, trait_prov)) = &trait_resolved {
                        candidates.push((
                            owner.clone(),
                            trait_id.clone(),
                            trait_prov.clone(),
                            assoc,
                            &at.ty,
                        ));
                    } else {
                        poison_bound_outcome(&mut self.assoc_unqualified, (owner.clone(), assoc));
                    }
                }
            }
        }

        if candidates.is_empty() {
            return;
        }

        // Bounded fixpoint so chained bounds (e.g. `U: Base<Out = A>, T: Wrap<Out = Option<U::Out>>`)
        // resolve without poisoning intermediate steps.
        let mut resolved_flags = vec![false; candidates.len()];
        for _ in 0..4 {
            let mut changed = false;
            for (idx, (owner, trait_id, trait_prov, assoc, rhs_ty)) in candidates.iter().enumerate()
            {
                if let Some((tr, mut prov)) =
                    resolve_type(rhs_ty, file, module, self, aliases, resolver)
                {
                    if tr.depth() <= 8 {
                        resolved_flags[idx] = true;
                        prov.units.insert(file.to_owned());
                        prov.merge(trait_prov);
                        if record_bound_outcome(
                            &mut self.assoc_by_trait,
                            (owner.clone(), trait_id.clone(), assoc.clone()),
                            tr.clone(),
                            prov.clone(),
                        ) {
                            changed = true;
                        }
                        if record_bound_outcome(
                            &mut self.assoc_unqualified,
                            (owner.clone(), assoc.clone()),
                            tr,
                            prov,
                        ) {
                            changed = true;
                        }
                    }
                }
            }
            if !changed {
                break;
            }
        }

        // Any equality whose RHS remained unresolved (opaque generic, primitive,
        // or deeper than depth 8) poisons both its qualified and unqualified slot
        // so a conflicting bound on another trait can never leak across it.
        for (idx, (owner, trait_id, _, assoc, _)) in candidates.into_iter().enumerate() {
            if !resolved_flags[idx] {
                poison_bound_outcome(
                    &mut self.assoc_by_trait,
                    (owner.clone(), trait_id, assoc.clone()),
                );
                poison_bound_outcome(&mut self.assoc_unqualified, (owner, assoc));
            }
        }
    }

    fn from_impl(
        node: &ItemImpl,
        file: &str,
        module: &[String],
        aliases: &HashMap<String, AliasEntry>,
        resolver: &mut Resolver<'_>,
        local_type_shadows: HashSet<String>,
    ) -> Self {
        let mut scope = Self::from_generics(
            &node.generics,
            None,
            file,
            module,
            aliases,
            resolver,
            local_type_shadows,
        );
        if let Some((self_tr, mut self_prov)) =
            resolve_type(&node.self_ty, file, module, &scope, aliases, resolver)
        {
            if let Some(owner_key) = self_tr.as_named() {
                self_prov.units.insert(file.to_owned());
                scope.self_ty = Some((owner_key.to_owned(), self_prov));
            }
        }
        if let Some((None, trait_path, _)) = &node.trait_ {
            let no_trait_args = trait_path
                .segments
                .iter()
                .all(|seg| matches!(seg.arguments, PathArguments::None));
            if no_trait_args {
                let segs: Vec<String> = trait_path
                    .segments
                    .iter()
                    .map(|s| s.ident.to_string())
                    .collect();
                scope.impl_trait = resolve_trait_identity(
                    &segs,
                    trait_path.leading_colon.is_some(),
                    file,
                    module,
                    &scope.local_type_shadows,
                    resolver,
                );
            }
            // Bounded fixpoint over non-GAT `ImplItem::Type` declarations inside
            // this trait impl (`type Out = Foo; type Pair = (Self::Out, u8);`).
            let assoc_items: Vec<(String, &Type)> = node
                .items
                .iter()
                .filter_map(|item| match item {
                    ImplItem::Type(it) if it.generics.params.is_empty() => {
                        Some((it.ident.to_string(), &it.ty))
                    }
                    _ => None,
                })
                .collect();
            if !assoc_items.is_empty() {
                for _ in 0..8 {
                    let mut next = scope.impl_assoc.clone();
                    let mut changed = false;
                    for (name, ty) in &assoc_items {
                        if let Some((tr, mut prov)) =
                            resolve_type(ty, file, module, &scope, aliases, resolver)
                        {
                            if tr.depth() <= 8 {
                                prov.units.insert(file.to_owned());
                                if next.get(name).map(|(old, _)| old) != Some(&tr) {
                                    changed = true;
                                }
                                next.insert(name.clone(), (tr, prov));
                            }
                        }
                    }
                    scope.impl_assoc = next;
                    if !changed {
                        break;
                    }
                }
            }
        }
        scope
    }

    fn lookup_unqualified_assoc(&self, owner: &str, assoc: &str) -> Option<(TypeRef, Prov)> {
        if owner == "Self" {
            if let Some(hit) = self.impl_assoc.get(assoc) {
                return Some(hit.clone());
            }
        }
        match self
            .assoc_unqualified
            .get(&(owner.to_owned(), assoc.to_owned()))
        {
            Some(BoundOutcome::Resolved(tr, prov)) => Some((tr.clone(), prov.clone())),
            _ => None,
        }
    }

    fn lookup_qualified_assoc(
        &self,
        owner: &str,
        trait_id: &TraitIdentity,
        trait_prov: &Prov,
        assoc: &str,
    ) -> Option<(TypeRef, Prov)> {
        if owner == "Self" {
            if let Some((impl_tid, impl_tprov)) = &self.impl_trait {
                if impl_tid == trait_id {
                    if let Some((tr, ap)) = self.impl_assoc.get(assoc) {
                        let mut prov = trait_prov.clone();
                        prov.merge(impl_tprov);
                        prov.merge(ap);
                        return Some((tr.clone(), prov));
                    }
                }
            }
        }
        match self
            .assoc_by_trait
            .get(&(owner.to_owned(), trait_id.clone(), assoc.to_owned()))
        {
            Some(BoundOutcome::Resolved(tr, ap)) => {
                let mut prov = trait_prov.clone();
                prov.merge(ap);
                Some((tr.clone(), prov))
            }
            _ => None,
        }
    }
}

/// Resolve a `syn::Type` strictly within `(file, module)` and `scope` via
/// [`Resolver`], returning both the canonical [`TypeRef`] and every AST file +
/// [`Dep`] it relied on.
fn resolve_type(
    ty: &Type,
    file: &str,
    module: &[String],
    scope: &TypeScope,
    aliases: &HashMap<String, AliasEntry>,
    resolver: &mut Resolver<'_>,
) -> Option<(TypeRef, Prov)> {
    match ty {
        Type::Reference(r) => {
            let (tr, prov) = resolve_type(&r.elem, file, module, scope, aliases, resolver)?;
            Some((tr.demote_borrowed()?, prov))
        }
        Type::Group(g) => resolve_type(&g.elem, file, module, scope, aliases, resolver),
        Type::Paren(p) => resolve_type(&p.elem, file, module, scope, aliases, resolver),
        Type::Ptr(p) => {
            let (tr, prov) = resolve_type(&p.elem, file, module, scope, aliases, resolver)?;
            match tr {
                TypeRef::Named(_) => Some((tr, prov)),
                _ => None,
            }
        }
        Type::Slice(s) => {
            let (elem, prov) = resolve_type(&s.elem, file, module, scope, aliases, resolver)?;
            Some((
                TypeRef::Collection {
                    kind: "Slice",
                    elem: Box::new(elem),
                },
                prov,
            ))
        }
        Type::Array(a) => {
            let (elem, prov) = resolve_type(&a.elem, file, module, scope, aliases, resolver)?;
            Some((
                TypeRef::Collection {
                    kind: "Array",
                    elem: Box::new(elem),
                },
                prov,
            ))
        }
        Type::Tuple(tt) => {
            if tt.elems.is_empty() {
                return None;
            }
            let mut prov = Prov::default();
            let mut elems = Vec::with_capacity(tt.elems.len());
            for elem_ty in &tt.elems {
                if let Some((etr, eprov)) =
                    resolve_type(elem_ty, file, module, scope, aliases, resolver)
                {
                    prov.merge(&eprov);
                    elems.push(Some(etr));
                } else {
                    elems.push(None);
                }
            }
            if elems.iter().any(Option::is_some) {
                Some((
                    TypeRef::Tuple {
                        borrowed: false,
                        elems,
                    },
                    prov,
                ))
            } else {
                None
            }
        }
        Type::Path(tp) => {
            // Qualified associated-type projection: `<T as Trait>::Assoc`, `<Self as Trait>::Assoc`,
            // `<T>::Assoc`, or `<Self>::Assoc`.
            if let Some(qself) = &tp.qself {
                if qself.position + 1 != tp.path.segments.len() {
                    return None;
                }
                let assoc_seg = tp.path.segments.last()?;
                if !matches!(assoc_seg.arguments, PathArguments::None) {
                    return None;
                }
                let owner = peel_bare_type_ident(&qself.ty)?;
                if owner != "Self"
                    && (scope.local_type_shadows.contains(&owner)
                        || !scope.type_params.contains(&owner))
                {
                    return None;
                }
                let assoc = assoc_seg.ident.to_string();
                if qself.position == 0 {
                    return scope.lookup_unqualified_assoc(&owner, &assoc);
                }
                let trait_slice: Vec<&syn::PathSegment> =
                    tp.path.segments.iter().take(qself.position).collect();
                if trait_slice
                    .iter()
                    .any(|seg| !matches!(seg.arguments, PathArguments::None))
                {
                    return None;
                }
                let trait_segs: Vec<String> =
                    trait_slice.iter().map(|s| s.ident.to_string()).collect();
                let (trait_id, trait_prov) = resolve_trait_identity(
                    &trait_segs,
                    tp.path.leading_colon.is_some(),
                    file,
                    module,
                    &scope.local_type_shadows,
                    resolver,
                )?;
                return scope.lookup_qualified_assoc(&owner, &trait_id, &trait_prov, &assoc);
            }

            let first_seg = tp.path.segments.first()?;
            let first_name = first_seg.ident.to_string();
            let leading = tp.path.leading_colon.is_some();

            // `Self` and `Self::Assoc` (non-GAT only).
            if !leading && first_name == "Self" {
                return match tp.path.segments.len() {
                    1 => {
                        let (key, sprov) = scope.self_ty.as_ref()?;
                        Some((TypeRef::Named(key.clone()), sprov.clone()))
                    }
                    2 => {
                        let assoc_seg = &tp.path.segments[1];
                        if !matches!(first_seg.arguments, PathArguments::None)
                            || !matches!(assoc_seg.arguments, PathArguments::None)
                        {
                            return None;
                        }
                        scope.lookup_unqualified_assoc("Self", &assoc_seg.ident.to_string())
                    }
                    _ => None,
                };
            }

            // Block-local type/trait/module/`use` item shadows outer generic params
            // (e.g. `use crate::alt as T;`), outer module-level items, and std wrappers.
            if !leading && scope.local_type_shadows.contains(&first_name) {
                return None;
            }

            // In-scope generic type parameter `T` (shadows any module-level type `T`)
            // and unqualified `T::Assoc` (non-GAT only).
            if !leading && scope.type_params.contains(&first_name) {
                return match tp.path.segments.len() {
                    2 => {
                        let assoc_seg = &tp.path.segments[1];
                        if !matches!(first_seg.arguments, PathArguments::None)
                            || !matches!(assoc_seg.arguments, PathArguments::None)
                        {
                            return None;
                        }
                        scope.lookup_unqualified_assoc(&first_name, &assoc_seg.ident.to_string())
                    }
                    _ => None,
                };
            }

            let seg = tp.path.segments.last()?;
            let raw = seg.ident.to_string();

            // First try resolving the path through `Resolver` in `(file, module)`.
            let (target_opt, outer_deps, all_deps) =
                resolver.resolve_path_target_with_all_deps(file, module, &tp.path, Role::Type);
            let mut prov = Prov::default();
            prov.deps.extend(outer_deps);

            if let Some(target) = target_opt {
                let key = canonical_key(&target);
                if target.kind == "type" {
                    if let Some(entry) = aliases.get(&key) {
                        prov.merge(&entry.prov);
                        return Some((entry.ty.clone(), prov));
                    }
                    return None;
                }
                if matches!(target.kind, "struct" | "enum" | "union") {
                    return Some((TypeRef::Named(key), prov));
                }
                return None;
            }

            // Not an in-revision type: allow std/external transparent smart pointers,
            // Option/Result wrappers, and standard collections ONLY when their inner
            // type resolves to a canonical in-revision type (keeping `outer_deps`
            // so a later shadowing declaration invalidates the binding).
            if matches!(
                raw.as_str(),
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
                            if let Some((res, inner_prov)) =
                                resolve_type(inner, file, module, scope, aliases, resolver)
                            {
                                let demoted = res.demote_borrowed()?;
                                prov.merge(&inner_prov);
                                return Some((demoted, prov));
                            }
                        }
                    }
                }
                return None;
            }
            // Primitive `usize` and `str` / `String`, plus canonical std `Range*` types,
            // strictly guarded against direct `use ... as <name>` shadowing via `outer_deps`
            // (Astra cd185773 `use std::ops::Range as usize;` / Pisib 76610366).
            let path_segs: Vec<String> = tp
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            if matches!(seg.arguments, PathArguments::None) {
                let is_canonical_usize = (path_segs.len() == 1
                    && !leading
                    && raw == "usize"
                    && !is_shadowed_by_use_dep(
                        &all_deps,
                        "usize",
                        &[
                            "use:core::primitive::usize",
                            "use:std::primitive::usize",
                            "use:::core::primitive::usize",
                            "use:::std::primitive::usize",
                        ],
                    ))
                    || (path_segs.len() == 3
                        && matches!(path_segs[0].as_str(), "core" | "std")
                        && path_segs[1] == "primitive"
                        && path_segs[2] == "usize");
                if is_canonical_usize {
                    return Some((TypeRef::Usize, prov));
                }
                let is_canonical_str = (path_segs.len() == 1
                    && !leading
                    && matches!(raw.as_str(), "str" | "String")
                    && !is_shadowed_by_use_dep(
                        &all_deps,
                        &raw,
                        &[
                            "use:core::primitive::str",
                            "use:std::primitive::str",
                            "use:std::string::String",
                            "use:alloc::string::String",
                        ],
                    ))
                    || (path_segs.len() == 3
                        && matches!(path_segs[0].as_str(), "std" | "alloc")
                        && path_segs[1] == "string"
                        && path_segs[2] == "String");
                if is_canonical_str {
                    return Some((TypeRef::StdStr, prov));
                }
            }
            if is_canonical_std_range_path(&path_segs, leading, &all_deps) {
                return Some((TypeRef::Range, prov));
            }
            if let PathArguments::AngleBracketed(ab) = &seg.arguments {
                let ty_args: Vec<&Type> = ab
                    .args
                    .iter()
                    .filter_map(|a| match a {
                        GenericArgument::Type(t) => Some(t),
                        _ => None,
                    })
                    .collect();
                // Select the FIRST type argument strictly, THEN resolve it:
                // `Result<(), E>` must inspect `()` -> None rather than skipping to `E`!
                let first_ty = ty_args
                    .first()
                    .and_then(|t| resolve_type(t, file, module, scope, aliases, resolver));
                match raw.as_str() {
                    "Option" => {
                        let (inner, inner_prov) = first_ty?;
                        prov.merge(&inner_prov);
                        return Some((TypeRef::Option(Box::new(inner)), prov));
                    }
                    "Result" => {
                        let (inner, inner_prov) = first_ty?;
                        prov.merge(&inner_prov);
                        return Some((TypeRef::Result(Box::new(inner)), prov));
                    }
                    "SmallVec" => {
                        // Pisib 76610366: `SmallVec<[T; N]>` takes the backing array `[T; N]`
                        // as its first type argument, NOT `T` directly.
                        if let Some(Type::Array(arr)) = ty_args.first() {
                            let (elem, inner_prov) =
                                resolve_type(&arr.elem, file, module, scope, aliases, resolver)?;
                            prov.merge(&inner_prov);
                            return Some((
                                TypeRef::Collection {
                                    kind: "SmallVec",
                                    elem: Box::new(elem),
                                },
                                prov,
                            ));
                        }
                        return None;
                    }
                    "HashMap" | "BTreeMap" => {
                        let kind: &'static str = if raw == "HashMap" {
                            "HashMap"
                        } else {
                            "BTreeMap"
                        };
                        let val_raw = *ty_args.get(1)?;
                        let (val, val_prov) =
                            resolve_type(val_raw, file, module, scope, aliases, resolver)?;
                        prov.merge(&val_prov);
                        let key = ty_args.first().and_then(|k| {
                            let (kt, kp) = resolve_type(k, file, module, scope, aliases, resolver)?;
                            prov.merge(&kp);
                            Some(Box::new(kt))
                        });
                        return Some((
                            TypeRef::Map {
                                kind,
                                key,
                                val: Box::new(val),
                            },
                            prov,
                        ));
                    }
                    "Vec" | "VecDeque" | "BTreeSet" | "HashSet" | "IndexSet" | "IntoIter"
                    | "Drain" => {
                        let kind: &'static str = match raw.as_str() {
                            "Vec" => "Vec",
                            "VecDeque" => "VecDeque",
                            "BTreeSet" => "BTreeSet",
                            "HashSet" => "HashSet",
                            "IndexSet" => "IndexSet",
                            "IntoIter" => "IntoIter",
                            _ => "Drain",
                        };
                        let (elem, inner_prov) = first_ty?;
                        prov.merge(&inner_prov);
                        return Some((
                            TypeRef::Collection {
                                kind,
                                elem: Box::new(elem),
                            },
                            prov,
                        ));
                    }
                    "Iter" | "IterMut" => {
                        let kind: &'static str = if raw == "Iter" { "Iter" } else { "IterMut" };
                        let (elem, inner_prov) = first_ty?;
                        let demoted = elem.demote_borrowed()?;
                        prov.merge(&inner_prov);
                        return Some((
                            TypeRef::Collection {
                                kind,
                                elem: Box::new(demoted),
                            },
                            prov,
                        ));
                    }
                    _ => {}
                }
            }
            None
        }
        _ => None,
    }
}

fn is_shadowed_by_use_dep(deps: &BTreeSet<Dep>, name: &str, allowed_uses: &[&str]) -> bool {
    deps.iter().any(|d| match d {
        Dep::Name {
            name: n, outcome, ..
        } if n == name => {
            if outcome.starts_with("def:") {
                true
            } else if let Some(rest) = outcome.strip_prefix("use:") {
                rest.split(';')
                    .any(|entry| !allowed_uses.contains(&format!("use:{entry}").as_str()))
            } else {
                false
            }
        }
        _ => false,
    })
}

fn is_canonical_std_range_path(segs: &[String], leading: bool, deps: &BTreeSet<Dep>) -> bool {
    let Some(last) = segs.last() else {
        return false;
    };
    if !matches!(
        last.as_str(),
        "Range" | "RangeFrom" | "RangeTo" | "RangeFull" | "RangeInclusive" | "RangeToInclusive"
    ) {
        return false;
    }
    if segs.len() == 1 && !leading {
        let allowed = [
            format!("use:core::ops::{last}"),
            format!("use:std::ops::{last}"),
            format!("use:::core::ops::{last}"),
            format!("use:::std::ops::{last}"),
        ];
        let allowed_refs: Vec<&str> = allowed.iter().map(String::as_str).collect();
        !is_shadowed_by_use_dep(deps, last, &allowed_refs)
    } else {
        segs.len() == 3 && matches!(segs[0].as_str(), "core" | "std") && segs[1] == "ops"
    }
}

fn register_type_ref(
    facts: &mut TribleSet,
    type_intern: &mut Interner,
    name_intern: &mut Interner,
    field_provs: &mut HashMap<(Id, Id, Id), Prov>,
    tr: &TypeRef,
) -> Id {
    let key = tr.canonical_key();
    let tid = type_intern.intern(&key);
    if !type_intern.registered.insert(tid) {
        return tid;
    }
    match tr {
        TypeRef::Named(_) => {
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
        }
        TypeRef::Option(inner) => {
            let iid = register_type_ref(facts, type_intern, name_intern, field_provs, inner);
            insert_edge(facts, tid, ATTR_IS_OWNED_OPTION, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_MATCH_OK_TYPE, iid);
            insert_edge(facts, tid, ATTR_INNER_OK_TYPE, iid);
            let res_tid = register_type_ref(
                facts,
                type_intern,
                name_intern,
                field_provs,
                &TypeRef::Result(inner.clone()),
            );
            insert_edge(facts, tid, ATTR_OPTION_TO_RESULT, res_tid);
            if let Some(btr) = tr.demote_borrowed() {
                let btid = register_type_ref(facts, type_intern, name_intern, field_provs, &btr);
                insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
            }
        }
        TypeRef::BorrowedOption(inner) => {
            let iid = register_type_ref(facts, type_intern, name_intern, field_provs, inner);
            insert_edge(facts, tid, ATTR_MATCH_OK_TYPE, iid);
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
        }
        TypeRef::Result(inner) => {
            let iid = register_type_ref(facts, type_intern, name_intern, field_provs, inner);
            insert_edge(facts, tid, ATTR_IS_OWNED_RESULT, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_MATCH_OK_TYPE, iid);
            insert_edge(facts, tid, ATTR_INNER_OK_TYPE, iid);
            let opt_tid = register_type_ref(
                facts,
                type_intern,
                name_intern,
                field_provs,
                &TypeRef::Option(inner.clone()),
            );
            insert_edge(facts, tid, ATTR_RESULT_TO_OPTION, opt_tid);
            if let Some(btr) = tr.demote_borrowed() {
                let btid = register_type_ref(facts, type_intern, name_intern, field_provs, &btr);
                insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
            }
        }
        TypeRef::BorrowedResult(inner) => {
            let iid = register_type_ref(facts, type_intern, name_intern, field_provs, inner);
            insert_edge(facts, tid, ATTR_MATCH_OK_TYPE, iid);
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
        }
        TypeRef::Collection { kind, elem } => {
            let eid = register_type_ref(facts, type_intern, name_intern, field_provs, elem);
            insert_edge(facts, tid, ATTR_INNER_ELEM_TYPE, eid);
            if matches!(
                *kind,
                "Vec" | "VecDeque" | "Slice" | "Array" | "SmallVec" | "IndexSet"
            ) {
                insert_edge(facts, tid, ATTR_SCALAR_INDEX_ELEM, eid);
            }
            if matches!(*kind, "Vec" | "Slice" | "Array" | "SmallVec") {
                let slice_tr = TypeRef::Collection {
                    kind: "Slice",
                    elem: elem.clone(),
                };
                let stid =
                    register_type_ref(facts, type_intern, name_intern, field_provs, &slice_tr);
                insert_edge(facts, tid, ATTR_SLICE_INDEX_TYPE, stid);
            }
            if let Some(btr) = tr.demote_borrowed() {
                if btr == *tr {
                    insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
                } else {
                    let btid =
                        register_type_ref(facts, type_intern, name_intern, field_provs, &btr);
                    insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
                }
            }
        }
        TypeRef::Map { key, val, .. } => {
            let vid = register_type_ref(facts, type_intern, name_intern, field_provs, val);
            insert_edge(facts, tid, ATTR_MAP_INDEX_VAL, vid);
            let entry_tr = TypeRef::Tuple {
                borrowed: false,
                elems: vec![key.as_deref().cloned(), Some((**val).clone())],
            };
            let etid = register_type_ref(facts, type_intern, name_intern, field_provs, &entry_tr);
            insert_edge(facts, tid, ATTR_INNER_ELEM_TYPE, etid);
            if let Some(btr) = tr.demote_borrowed() {
                if btr == *tr {
                    insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
                } else {
                    let btid =
                        register_type_ref(facts, type_intern, name_intern, field_provs, &btr);
                    insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
                }
            }
        }
        TypeRef::Usize => {
            insert_edge(facts, tid, ATTR_IS_USIZE, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_IS_STD_MAP_KEY, OWNED_MARKER_ID);
            let btid = register_type_ref(
                facts,
                type_intern,
                name_intern,
                field_provs,
                &TypeRef::BorrowedUsize,
            );
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
        }
        TypeRef::BorrowedUsize => {
            insert_edge(facts, tid, ATTR_IS_STD_MAP_KEY, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
        }
        TypeRef::Range => {
            insert_edge(facts, tid, ATTR_IS_RANGE, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_IS_STD_MAP_KEY, OWNED_MARKER_ID);
            let btid = register_type_ref(
                facts,
                type_intern,
                name_intern,
                field_provs,
                &TypeRef::BorrowedRange,
            );
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
        }
        TypeRef::BorrowedRange => {
            insert_edge(facts, tid, ATTR_IS_STD_MAP_KEY, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
        }
        TypeRef::StdStr => {
            insert_edge(facts, tid, ATTR_IS_STD_MAP_KEY, OWNED_MARKER_ID);
            insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
        }
        TypeRef::Tuple { borrowed, elems } => {
            for (idx, elem_opt) in elems.iter().enumerate() {
                if let Some(elem_tr) = elem_opt {
                    let etid =
                        register_type_ref(facts, type_intern, name_intern, field_provs, elem_tr);
                    let fn_id = name_intern.intern(&idx.to_string());
                    let fld_id = type_intern.intern(&format!("@tfld:{key}:{idx}"));
                    insert_edge(facts, tid, ATTR_HAS_FIELD, fld_id);
                    insert_edge(facts, fld_id, ATTR_FIELD_NAME, fn_id);
                    insert_edge(facts, fld_id, ATTR_FIELD_TYPE, etid);
                    field_provs.entry((tid, fn_id, etid)).or_default();
                }
            }
            if *borrowed {
                insert_edge(facts, tid, ATTR_BORROWED_TYPE, tid);
            } else if let Some(btr) = tr.demote_borrowed() {
                let btid = register_type_ref(facts, type_intern, name_intern, field_provs, &btr);
                insert_edge(facts, tid, ATTR_BORROWED_TYPE, btid);
            }
        }
        TypeRef::Future(inner) => {
            // Keep `@Future<T>` distinct from `T` and unborrowed (`&F` does not
            // implement `Future` / `IntoFuture`); `.await` unwraps via R11.
            let itid = register_type_ref(facts, type_intern, name_intern, field_provs, inner);
            insert_edge(facts, tid, ATTR_FUTURE_OUTPUT_TYPE, itid);
        }
    }
    tid
}

struct AliasCollector<'a, 's> {
    path: &'a str,
    module: Vec<String>,
    resolver: &'a mut Resolver<'s>,
    prev_aliases: &'a HashMap<String, AliasEntry>,
    next_aliases: &'a mut HashMap<String, AliasEntry>,
}

impl<'ast> Visit<'ast> for AliasCollector<'_, '_> {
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
        let alias_key = canonical_local_key(self.path, &self.module, &node.ident.to_string());
        let scope = TypeScope::from_generics(
            &node.generics,
            None,
            self.path,
            &self.module,
            self.prev_aliases,
            self.resolver,
            HashSet::new(),
        );
        if let Some((rhs, mut prov)) = resolve_type(
            &node.ty,
            self.path,
            &self.module,
            &scope,
            self.prev_aliases,
            self.resolver,
        ) {
            if rhs.depth() <= 8 {
                prov.units.insert(self.path.to_owned());
                self.next_aliases
                    .insert(alias_key, AliasEntry { ty: rhs, prov });
            }
        }
    }
}

struct DeclCollector<'a, 's> {
    sites: &'a mut BTreeMap<Site, String>,
    path: &'a str,
    offset: u64,
    module: Vec<String>,
    aliases: &'a HashMap<String, AliasEntry>,
    resolver: &'a mut Resolver<'s>,
    fields: HashMap<(String, String), Vec<(TypeRef, Prov)>>,
    tuple_structs: HashSet<String>,
    unit_structs: HashSet<String>,
    methods: Vec<MethodDef>,
    fn_rets: HashMap<String, (TypeRef, Prov)>,
}

impl<'ast> Visit<'ast> for DeclCollector<'_, '_> {
    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if let Some((_, items)) = &node.content {
            self.module.push(node.ident.to_string());
            for item in items {
                self.visit_item(item);
            }
            self.module.pop();
        }
    }

    fn visit_item_struct(&mut self, node: &'ast ItemStruct) {
        let struct_key = canonical_local_key(self.path, &self.module, &node.ident.to_string());
        let mut struct_prov = Prov::default();
        struct_prov.units.insert(self.path.to_owned());
        let mut scope = TypeScope::from_generics(
            &node.generics,
            None,
            self.path,
            &self.module,
            self.aliases,
            self.resolver,
            HashSet::new(),
        );
        scope.self_ty = Some((struct_key.clone(), struct_prov));
        match &node.fields {
            Fields::Named(named) => {
                for f in &named.named {
                    if let Some(ident) = &f.ident {
                        if let Some((tr, mut prov)) = resolve_type(
                            &f.ty,
                            self.path,
                            &self.module,
                            &scope,
                            self.aliases,
                            self.resolver,
                        ) {
                            prov.units.insert(self.path.to_owned());
                            self.fields
                                .entry((struct_key.clone(), ident.to_string()))
                                .or_default()
                                .push((tr, prov));
                        }
                    }
                }
            }
            Fields::Unnamed(unnamed) => {
                self.tuple_structs.insert(struct_key.clone());
                for (idx, f) in unnamed.unnamed.iter().enumerate() {
                    if let Some((tr, mut prov)) = resolve_type(
                        &f.ty,
                        self.path,
                        &self.module,
                        &scope,
                        self.aliases,
                        self.resolver,
                    ) {
                        prov.units.insert(self.path.to_owned());
                        self.fields
                            .entry((struct_key.clone(), idx.to_string()))
                            .or_default()
                            .push((tr, prov));
                    }
                }
            }
            Fields::Unit => {
                self.unit_structs.insert(struct_key);
            }
        }
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        let fn_key = canonical_local_key(self.path, &self.module, &node.sig.ident.to_string());
        if let ReturnType::Type(_, ty) = &node.sig.output {
            let scope = TypeScope::from_generics(
                &node.sig.generics,
                None,
                self.path,
                &self.module,
                self.aliases,
                self.resolver,
                HashSet::new(),
            );
            if let Some((tr, mut prov)) = resolve_type(
                ty,
                self.path,
                &self.module,
                &scope,
                self.aliases,
                self.resolver,
            ) {
                let tr = if node.sig.asyncness.is_some() {
                    TypeRef::Future(Box::new(tr))
                } else {
                    tr
                };
                prov.units.insert(self.path.to_owned());
                self.fn_rets.insert(fn_key, (tr, prov));
            }
        }
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        // A later type or import edit elsewhere cannot add a definition
        // retroactively to a previously ingested, byte-identical file.
        for item in &node.items {
            if let ImplItem::Fn(m) = item {
                self.sites.insert(
                    site_of(self.path, m.sig.ident.span(), self.offset),
                    m.sig.ident.to_string(),
                );
            }
        }
        let impl_scope = TypeScope::from_impl(
            node,
            self.path,
            &self.module,
            self.aliases,
            self.resolver,
            HashSet::new(),
        );
        let Some((owner_key, self_prov)) = impl_scope.self_ty.clone() else {
            return;
        };
        let type_name = owner_key
            .rsplit_once("::")
            .map(|(_, t)| t)
            .unwrap_or(&owner_key)
            .to_owned();
        let trait_name = node
            .trait_
            .as_ref()
            .and_then(|(_, p, _)| last_segment_ident(p));
        let module = self.module.join("::");
        for item in &node.items {
            if let ImplItem::Fn(m) = item {
                let method_name = m.sig.ident.to_string();
                let has_self = m.sig.inputs.iter().any(|a| matches!(a, FnArg::Receiver(_)));
                let arg_arity = m
                    .sig
                    .inputs
                    .iter()
                    .filter(|a| matches!(a, FnArg::Typed(_)))
                    .count();
                let (ret_type, ret_prov) = match &m.sig.output {
                    ReturnType::Default => (None, Prov::default()),
                    ReturnType::Type(_, ty) => {
                        let mut method_scope = impl_scope.clone();
                        method_scope.extend_from_generics(
                            &m.sig.generics,
                            None,
                            self.path,
                            &self.module,
                            self.aliases,
                            self.resolver,
                        );
                        match resolve_type(
                            ty,
                            self.path,
                            &self.module,
                            &method_scope,
                            self.aliases,
                            self.resolver,
                        ) {
                            Some((tr, mut rprov)) => {
                                let tr = if m.sig.asyncness.is_some() {
                                    TypeRef::Future(Box::new(tr))
                                } else {
                                    tr
                                };
                                rprov.units.insert(self.path.to_owned());
                                (Some(tr), rprov)
                            }
                            None => (None, Prov::default()),
                        }
                    }
                };
                let declared = match &trait_name {
                    Some(tr) => format!("<{type_name} as {tr}>::{method_name}"),
                    None => format!("{type_name}::{method_name}"),
                };
                self.methods.push(MethodDef {
                    eval_id: *ufoid(),
                    path: self.path.to_owned(),
                    module: module.clone(),
                    owner_key: owner_key.clone(),
                    type_name: type_name.clone(),
                    trait_name: trait_name.clone(),
                    method_name,
                    declared,
                    site: site_of(self.path, m.sig.ident.span(), self.offset),
                    has_self,
                    arg_arity,
                    ret_type,
                    self_prov: self_prov.clone(),
                    ret_prov,
                });
            }
        }
    }
}

struct CallSiteRecord {
    call_id: Id,
    recv_id: Id,
    path: String,
    method_name: String,
    site: Site,
}

fn collect_use_macro_shadows(
    tree: &syn::UseTree,
    prefix: &mut Vec<String>,
    out: &mut HashSet<String>,
) {
    match tree {
        syn::UseTree::Path(p) => {
            prefix.push(p.ident.to_string());
            collect_use_macro_shadows(&p.tree, prefix, out);
            prefix.pop();
        }
        syn::UseTree::Group(g) => {
            for item in &g.items {
                collect_use_macro_shadows(item, prefix, out);
            }
        }
        syn::UseTree::Name(n) => {
            let alias = n.ident.to_string();
            let root = prefix.first().map(String::as_str);
            if matches!(alias.as_str(), "core" | "std")
                || (matches!(
                    alias.as_str(),
                    "panic" | "unreachable" | "todo" | "unimplemented"
                ) && !matches!(root, Some("core" | "std")))
            {
                out.insert(alias);
            }
        }
        syn::UseTree::Rename(r) => {
            let alias = r.rename.to_string();
            let root = prefix.first().map(String::as_str);
            if matches!(alias.as_str(), "core" | "std")
                || (matches!(
                    alias.as_str(),
                    "panic" | "unreachable" | "todo" | "unimplemented"
                ) && !matches!(root, Some("core" | "std")))
            {
                out.insert(alias);
            }
        }
        syn::UseTree::Glob(_) => {}
    }
}

fn record_item_macro_shadow(item: &syn::Item, out: &mut HashSet<String>) {
    match item {
        syn::Item::Macro(im) => {
            if let Some(ref id) = im.ident {
                let name = id.to_string();
                if matches!(
                    name.as_str(),
                    "panic" | "unreachable" | "todo" | "unimplemented"
                ) {
                    out.insert(name);
                }
            }
        }
        syn::Item::Use(iu) => {
            let mut prefix = Vec::new();
            collect_use_macro_shadows(&iu.tree, &mut prefix, out);
        }
        syn::Item::Mod(im) => {
            let name = im.ident.to_string();
            if matches!(name.as_str(), "core" | "std") {
                out.insert(name);
            }
        }
        _ => {}
    }
}

fn collect_use_value_shadows(tree: &syn::UseTree, out: &mut HashSet<String>) {
    match tree {
        syn::UseTree::Path(p) => collect_use_value_shadows(&p.tree, out),
        syn::UseTree::Group(g) => {
            for item in &g.items {
                collect_use_value_shadows(item, out);
            }
        }
        syn::UseTree::Name(n) => {
            let name = n.ident.to_string();
            if name != "self" {
                out.insert(name);
            }
        }
        syn::UseTree::Rename(r) => {
            let alias = r.rename.to_string();
            if alias != "_" {
                out.insert(alias);
            }
        }
        syn::UseTree::Glob(_) => {}
    }
}

fn record_block_item_shadows(
    item: &syn::Item,
    macro_shadows: &mut HashSet<String>,
    fn_shadows: &mut HashSet<String>,
    type_shadows: &mut HashSet<String>,
) {
    record_item_macro_shadow(item, macro_shadows);
    match item {
        syn::Item::Fn(f) => {
            fn_shadows.insert(f.sig.ident.to_string());
        }
        syn::Item::Const(c) => {
            fn_shadows.insert(c.ident.to_string());
        }
        syn::Item::Static(s) => {
            fn_shadows.insert(s.ident.to_string());
        }
        syn::Item::Struct(s) => {
            let name = s.ident.to_string();
            type_shadows.insert(name.clone());
            if matches!(s.fields, Fields::Unnamed(_) | Fields::Unit) {
                fn_shadows.insert(name);
            }
        }
        syn::Item::Enum(e) => {
            type_shadows.insert(e.ident.to_string());
        }
        syn::Item::Union(u) => {
            type_shadows.insert(u.ident.to_string());
        }
        syn::Item::Type(t) => {
            type_shadows.insert(t.ident.to_string());
        }
        syn::Item::Trait(t) => {
            type_shadows.insert(t.ident.to_string());
        }
        syn::Item::Mod(m) => {
            type_shadows.insert(m.ident.to_string());
        }
        syn::Item::Use(iu) => {
            collect_use_value_shadows(&iu.tree, fn_shadows);
            collect_use_value_shadows(&iu.tree, type_shadows);
        }
        _ => {}
    }
}

/// True only when `ty` leaves the binding's primary payload type inferred
/// (`_`, `&_`, `&mut _`, or a standard transparent/wrapper container whose
/// first type argument is itself inferred, such as `Option<_>` or
/// `Result<_, E>`). Erasing annotations like `&dyn Runner`, `Box<dyn Runner>`,
/// or `Result<&dyn Runner, _>` return `false`.
fn pat_is_rest_binding(pat: &Pat) -> bool {
    match pat {
        Pat::Rest(_) => true,
        Pat::Paren(p) => pat_is_rest_binding(&p.pat),
        Pat::Reference(r) => pat_is_rest_binding(&r.pat),
        Pat::Type(t) => pat_is_rest_binding(&t.pat),
        Pat::Ident(pi) => pi
            .subpat
            .as_ref()
            .is_some_and(|(_, sub)| pat_is_rest_binding(sub)),
        _ => false,
    }
}

fn type_is_transparent_infer(ty: &Type, scope: &TypeScope) -> bool {
    match ty {
        Type::Infer(_) => true,
        Type::Reference(r) => type_is_transparent_infer(&r.elem, scope),
        Type::Group(g) => type_is_transparent_infer(&g.elem, scope),
        Type::Paren(p) => type_is_transparent_infer(&p.elem, scope),
        Type::Path(tp) => {
            if tp.qself.is_some() {
                return false;
            }
            if tp.path.leading_colon.is_none() {
                if let Some(first) = tp.path.segments.first() {
                    if scope.is_shadowed_type(&first.ident.to_string()) {
                        return false;
                    }
                }
            }
            let Some(seg) = tp.path.segments.last() else {
                return false;
            };
            let raw = seg.ident.to_string();
            if !matches!(
                raw.as_str(),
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
                    | "Option"
                    | "Result"
                    | "Vec"
                    | "VecDeque"
                    | "BTreeSet"
                    | "HashSet"
                    | "IndexSet"
                    | "SmallVec"
                    | "IntoIter"
                    | "Iter"
                    | "IterMut"
            ) {
                return false;
            }
            let PathArguments::AngleBracketed(ab) = &seg.arguments else {
                return false;
            };
            ab.args
                .iter()
                .find_map(|arg| match arg {
                    GenericArgument::Type(inner) => Some(inner),
                    _ => None,
                })
                .is_some_and(|inner| type_is_transparent_infer(inner, scope))
        }
        _ => false,
    }
}

fn macro_is_diverging(mac: &syn::Macro, shadowed: &HashSet<String>) -> bool {
    let segs: Vec<String> = mac
        .path
        .segments
        .iter()
        .map(|s| s.ident.to_string())
        .collect();
    let Some(last) = segs.last() else {
        return false;
    };
    if !matches!(
        last.as_str(),
        "panic" | "unreachable" | "todo" | "unimplemented"
    ) {
        return false;
    }
    match segs.len() {
        1 => mac.path.leading_colon.is_none() && !shadowed.contains(last),
        2 => {
            let root = segs[0].as_str();
            if !matches!(root, "core" | "std") {
                return false;
            }
            mac.path.leading_colon.is_some() || !shadowed.contains(root)
        }
        _ => false,
    }
}

fn block_diverges(block: &syn::Block, shadowed: &HashSet<String>) -> bool {
    let mut local = shadowed.clone();
    for stmt in &block.stmts {
        if let Stmt::Item(item) = stmt {
            record_item_macro_shadow(item, &mut local);
        }
    }
    block.stmts.last().is_some_and(|st| match st {
        Stmt::Expr(inner, _) => expr_diverges(inner, &local),
        Stmt::Macro(m) => macro_is_diverging(&m.mac, &local),
        _ => false,
    })
}

fn expr_diverges(e: &Expr, shadowed: &HashSet<String>) -> bool {
    match e {
        Expr::Return(_) | Expr::Break(_) | Expr::Continue(_) => true,
        Expr::Macro(m) => macro_is_diverging(&m.mac, shadowed),
        Expr::Block(b) => b.label.is_none() && block_diverges(&b.block, shadowed),
        Expr::Group(g) => expr_diverges(&g.expr, shadowed),
        Expr::Paren(p) => expr_diverges(&p.expr, shadowed),
        Expr::If(ei) => {
            if let Some((_, else_expr)) = &ei.else_branch {
                block_diverges(&ei.then_branch, shadowed) && expr_diverges(else_expr, shadowed)
            } else {
                false
            }
        }
        _ => false,
    }
}

/// True if `block` contains a `return` or unexpanded macro invocation targeting
/// `block` itself (ignoring nested functions, closures, and inner `async` blocks
/// whose control flow targets themselves). An unexpanded macro invocation can
/// expand to a coercing `return`, so async blocks containing either stay opaque.
fn block_has_return_or_macro(block: &syn::Block) -> bool {
    struct Finder(bool);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_item_fn(&mut self, _: &'ast ItemFn) {}
        fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
        fn visit_expr_async(&mut self, _: &'ast syn::ExprAsync) {}
        fn visit_expr_return(&mut self, _: &'ast syn::ExprReturn) {
            self.0 = true;
        }
        fn visit_expr_macro(&mut self, _: &'ast syn::ExprMacro) {
            self.0 = true;
        }
        fn visit_stmt_macro(&mut self, _: &'ast syn::StmtMacro) {
            self.0 = true;
        }
    }
    let mut finder = Finder(false);
    finder.visit_block(block);
    finder.0
}

/// True if `expr` (such as a closure body) contains a `return` or unexpanded
/// macro invocation targeting that closure itself (ignoring nested functions,
/// inner closures, and inner `async` blocks).
fn expr_has_return_or_macro(expr: &Expr) -> bool {
    struct Finder(bool);
    impl<'ast> Visit<'ast> for Finder {
        fn visit_item_fn(&mut self, _: &'ast ItemFn) {}
        fn visit_expr_closure(&mut self, _: &'ast syn::ExprClosure) {}
        fn visit_expr_async(&mut self, _: &'ast syn::ExprAsync) {}
        fn visit_expr_return(&mut self, _: &'ast syn::ExprReturn) {
            self.0 = true;
        }
        fn visit_expr_macro(&mut self, _: &'ast syn::ExprMacro) {
            self.0 = true;
        }
        fn visit_stmt_macro(&mut self, _: &'ast syn::StmtMacro) {
            self.0 = true;
        }
    }
    let mut finder = Finder(false);
    finder.visit_expr(expr);
    finder.0
}

#[derive(Default)]
struct ExprGraph {
    seeds: HashMap<Id, Vec<(Id, Prov)>>,
    assigned_from: HashMap<Id, Vec<Id>>,
    branch_both: HashMap<Id, Vec<(Id, Id)>>,
    unwrap_of: HashMap<Id, Vec<Id>>,
    match_unwrap_of: HashMap<Id, Vec<Id>>,
    iter_of: HashMap<Id, Vec<Id>>,
    result_ok_of: HashMap<Id, Vec<Id>>,
    option_ok_or_of: HashMap<Id, Vec<Id>>,
    ok_preserve_of: HashMap<Id, Vec<Id>>,
    opt_preserve_of: HashMap<Id, Vec<Id>>,
    res_preserve_of: HashMap<Id, Vec<Id>>,
    opt_unwrap_of: HashMap<Id, Vec<Id>>,
    map_synth: HashMap<Id, Vec<(Id, Id, bool)>>,
    synth_ok_from: HashMap<Id, Id>,
    and_then: HashMap<Id, Vec<(Id, Id)>>,
    index_of: HashMap<Id, Vec<(Id, Id)>>,
    usize_bin: HashMap<Id, Vec<(Id, Id)>>,
    ref_of: HashMap<Id, Vec<Id>>,
    await_of: HashMap<Id, Vec<Id>>,
    field_of: HashMap<Id, Vec<(Id, Id)>>,
    synth_field_src: HashMap<(Id, Id), Id>,
    call_recv: HashMap<Id, Id>,
}

struct BodyExtractor<'a, 's> {
    path: &'a str,
    offset: u64,
    module: Vec<String>,
    aliases: &'a HashMap<String, AliasEntry>,
    fn_rets: &'a HashMap<String, (TypeRef, Prov)>,
    tuple_structs: &'a HashSet<String>,
    unit_structs: &'a HashSet<String>,
    resolver: &'a mut Resolver<'s>,
    type_intern: &'a mut Interner,
    name_intern: &'a mut Interner,
    field_provs: &'a mut HashMap<(Id, Id, Id), Prov>,
    facts: &'a mut TribleSet,
    graph: &'a mut ExprGraph,
    calls: &'a mut Vec<CallSiteRecord>,
    scopes: Vec<HashMap<String, Id>>,
    type_scope: TypeScope,
    shadowed_macros: HashSet<String>,
    local_fn_shadows: HashSet<String>,
}

impl BodyExtractor<'_, '_> {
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

    fn seed_expr(&mut self, expr_id: Id, tid: Id, prov: Prov) {
        insert_edge(self.facts, expr_id, ATTR_EXPR_TYPE, tid);
        self.graph
            .seeds
            .entry(expr_id)
            .or_default()
            .push((tid, prov));
    }

    fn add_assigned(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_ASSIGNED_FROM, src);
        self.graph.assigned_from.entry(dst).or_default().push(src);
    }

    fn add_branch_both(&mut self, dst: Id, left: Id, right: Id) {
        insert_edge(self.facts, dst, ATTR_BRANCH_BOTH_A, left);
        insert_edge(self.facts, dst, ATTR_BRANCH_BOTH_B, right);
        self.graph
            .branch_both
            .entry(dst)
            .or_default()
            .push((left, right));
    }

    /// Combine non-diverging branch result IDs with pure Copy-only intersection:
    /// - 0 surviving arms -> diverging, unbound ID;
    /// - 1 surviving arm -> direct copy (`ATTR_ASSIGNED_FROM`);
    /// - >= 2 surviving arms -> pairwise `ATTR_BRANCH_BOTH_A`/`B` so mixed
    ///   coercions (`&Worker` vs `&dyn Runner`) never falsely seed `Worker`.
    fn combine_branches(&mut self, surviving: Vec<Id>) -> Id {
        match surviving.len() {
            0 => *ufoid(),
            1 => {
                let out = *ufoid();
                self.add_assigned(out, surviving[0]);
                out
            }
            _ => {
                let mut acc = surviving[0];
                for &next in &surviving[1..] {
                    let step = *ufoid();
                    self.add_branch_both(step, acc, next);
                    acc = step;
                }
                acc
            }
        }
    }

    fn add_unwrap(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_UNWRAP_OF, src);
        self.graph.unwrap_of.entry(dst).or_default().push(src);
    }

    fn add_match_unwrap(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_MATCH_UNWRAP_OF, src);
        self.graph.match_unwrap_of.entry(dst).or_default().push(src);
    }

    fn add_iter(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_ITER_OF, src);
        self.graph.iter_of.entry(dst).or_default().push(src);
    }

    fn add_index(&mut self, dst: Id, base: Id, key: Id) {
        insert_edge(self.facts, dst, ATTR_INDEX_BASE, base);
        insert_edge(self.facts, dst, ATTR_INDEX_KEY, key);
        self.graph
            .index_of
            .entry(dst)
            .or_default()
            .push((base, key));
    }

    fn add_usize_bin(&mut self, dst: Id, left: Id, right: Id) {
        insert_edge(self.facts, dst, ATTR_USIZE_BIN_A, left);
        insert_edge(self.facts, dst, ATTR_USIZE_BIN_B, right);
        self.graph
            .usize_bin
            .entry(dst)
            .or_default()
            .push((left, right));
    }

    fn add_result_ok(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_RESULT_OK_OF, src);
        self.graph.result_ok_of.entry(dst).or_default().push(src);
    }

    fn add_option_ok_or(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_OPTION_OK_OR_OF, src);
        self.graph.option_ok_or_of.entry(dst).or_default().push(src);
    }

    fn add_ok_preserve(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_OK_PRESERVE_OF, src);
        self.graph.ok_preserve_of.entry(dst).or_default().push(src);
    }

    fn add_opt_preserve(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_OPT_PRESERVE_OF, src);
        self.graph.opt_preserve_of.entry(dst).or_default().push(src);
    }

    fn add_res_preserve(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_RES_PRESERVE_OF, src);
        self.graph.res_preserve_of.entry(dst).or_default().push(src);
    }

    fn add_opt_unwrap(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_OPT_UNWRAP_OF, src);
        self.graph.opt_unwrap_of.entry(dst).or_default().push(src);
    }

    /// Evaluate a 1-arg combinator closure with `param_src` bound to its sole
    /// input pattern, returning an expression ID for its output value only when
    /// `allow_output` is true (no method-level turbofish that could erase the
    /// return type, Astra 46711e14 / Pisib 12c23fd1), the closure is non-async,
    /// any explicit `-> RetTy` resolves (abstaining on unresolvable `-> &dyn`),
    /// and unannotated bodies contain no `return` or unexpanded macro.
    fn eval_combinator_closure(
        &mut self,
        cl: &syn::ExprClosure,
        param_src: Id,
        allow_output: bool,
    ) -> Option<Id> {
        self.push_scope();
        self.bind_pat_typed(&cl.inputs[0], None, Some(param_src));
        let body_id = self.eval_expr(&cl.body);
        self.pop_scope();
        if !allow_output || cl.asyncness.is_some() {
            return None;
        }
        match &cl.output {
            ReturnType::Type(_, ret_ty) => {
                if let Some((tr, prov)) = resolve_type(
                    ret_ty,
                    self.path,
                    &self.module,
                    &self.type_scope,
                    self.aliases,
                    self.resolver,
                ) {
                    let out = *ufoid();
                    let tid = register_type_ref(
                        self.facts,
                        self.type_intern,
                        self.name_intern,
                        self.field_provs,
                        &tr,
                    );
                    self.seed_expr(out, tid, prov);
                    Some(out)
                } else {
                    None
                }
            }
            ReturnType::Default => {
                if expr_has_return_or_macro(&cl.body) {
                    None
                } else {
                    Some(body_id)
                }
            }
        }
    }

    fn add_ref(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_REF_OF, src);
        self.graph.ref_of.entry(dst).or_default().push(src);
    }

    fn add_await(&mut self, dst: Id, src: Id) {
        insert_edge(self.facts, dst, ATTR_AWAIT_OF, src);
        self.graph.await_of.entry(dst).or_default().push(src);
    }

    fn add_async_body(&mut self, dst: Id, body: Id) {
        insert_edge(self.facts, dst, ATTR_ASYNC_BODY, body);
    }

    fn add_field(&mut self, dst: Id, base: Id, fn_id: Id) {
        insert_edge(self.facts, dst, ATTR_FIELD_OF, base);
        insert_edge(self.facts, dst, ATTR_ACCESS_NAME, fn_id);
        self.graph
            .field_of
            .entry(dst)
            .or_default()
            .push((base, fn_id));
    }

    fn resolve_pat_struct_target(
        &mut self,
        path: &syn::Path,
        allow_alias: bool,
    ) -> Option<(String, Prov)> {
        let first = path.segments.first()?.ident.to_string();
        let leading = path.leading_colon.is_some();
        if path.segments.len() == 1 && !leading && first == "Self" {
            return self.type_scope.self_ty.clone();
        }
        if !leading
            && (self.type_scope.is_shadowed_type(&first)
                || (!allow_alias && self.local_fn_shadows.contains(&first)))
        {
            return None;
        }
        let (target_opt, deps) =
            self.resolver
                .resolve_path_target_scoped(self.path, &self.module, path, Role::Type);
        let target = target_opt?;
        let mut prov = Prov {
            units: BTreeSet::new(),
            deps,
        };
        let key = canonical_key(&target);
        if target.kind == "struct" {
            prov.units.insert(target.file.clone());
            Some((key, prov))
        } else if allow_alias && target.kind == "type" {
            // Rust type aliases exist only in the type namespace (valid in braced
            // `Pat::Struct` such as `Slot { 0: x }`, never in value-namespace
            // `Pat::TupleStruct` such as `Slot(x)`).
            self.aliases.get(&key).and_then(|entry| {
                prov.merge(&entry.prov);
                entry.ty.as_named().map(|k| (k.to_owned(), prov))
            })
        } else {
            None
        }
    }

    fn is_std_option_or_result_pat(&mut self, path: &syn::Path) -> bool {
        let segs: Vec<String> = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let leading = path.leading_colon.is_some();
        let Some(first) = segs.first() else {
            return false;
        };
        match segs.len() {
            1 if !leading && matches!(segs[0].as_str(), "Some" | "Ok") => {
                // Value-namespace resolution: a type alias (`type Some = Real;`)
                // never shadows prelude `Option::Some(x)`, whereas a block-local
                // value import/tuple-struct or in-revision tuple-struct/variant does.
                if self.local_fn_shadows.contains(first) {
                    return false;
                }
                let (t_pat, _) = self.resolver.resolve_path_target_scoped(
                    self.path,
                    &self.module,
                    path,
                    Role::Pattern,
                );
                if t_pat.as_ref().is_some_and(|t| t.kind != "type") {
                    return false;
                }
                let (t_ty, _) = self.resolver.resolve_path_target_scoped(
                    self.path,
                    &self.module,
                    path,
                    Role::Type,
                );
                if let Some(t) = t_ty {
                    if t.kind == "struct" && self.tuple_structs.contains(&canonical_key(&t)) {
                        return false;
                    }
                }
                true
            }
            _ if !leading && self.type_scope.is_shadowed_type(first) => false,
            2 if !leading
                && matches!(
                    (segs[0].as_str(), segs[1].as_str()),
                    ("Option", "Some") | ("Result", "Ok")
                ) =>
            {
                let (t_opt, _) = self.resolver.resolve_segments_target_scoped(
                    self.path,
                    &self.module,
                    &segs[..1],
                    false,
                    Role::Type,
                );
                t_opt.is_none()
            }
            4 if matches!(
                (
                    segs[0].as_str(),
                    segs[1].as_str(),
                    segs[2].as_str(),
                    segs[3].as_str()
                ),
                ("std" | "core", "option", "Option", "Some")
                    | ("std" | "core", "result", "Result", "Ok")
            ) =>
            {
                true
            }
            _ => false,
        }
    }

    fn pat_base_from_struct(
        &mut self,
        path: &syn::Path,
        require_tuple_struct: bool,
        ty: Option<&Type>,
    ) -> Option<Id> {
        let allow_alias = !require_tuple_struct;
        let (struct_key, struct_prov) = self.resolve_pat_struct_target(path, allow_alias)?;
        if require_tuple_struct && !self.tuple_structs.contains(&struct_key) {
            return None;
        }
        if let Some(t) = ty {
            if let Some((tr, prov)) = resolve_type(
                t,
                self.path,
                &self.module,
                &self.type_scope,
                self.aliases,
                self.resolver,
            ) {
                let ann_id = *ufoid();
                let tid = register_type_ref(
                    self.facts,
                    self.type_intern,
                    self.name_intern,
                    self.field_provs,
                    &tr,
                );
                self.seed_expr(ann_id, tid, prov);
                return Some(ann_id);
            } else if !type_is_transparent_infer(t, &self.type_scope) {
                return None;
            }
        }
        let base = *ufoid();
        let tid = self.type_intern.intern(&struct_key);
        self.seed_expr(base, tid, struct_prov);
        Some(base)
    }

    fn bind_pat_typed(&mut self, pat: &Pat, ty: Option<&Type>, src_expr: Option<Id>) {
        match pat {
            Pat::Ident(pi) => {
                let vid = *ufoid();
                let name = pi.ident.to_string();
                let is_by_ref = pi.by_ref.is_some();
                let mut seeded_from_ty = false;
                let mut sub_ty_src: Option<Id> = None;
                if let Some(t) = ty {
                    if let Some((tr, prov)) = resolve_type(
                        t,
                        self.path,
                        &self.module,
                        &self.type_scope,
                        self.aliases,
                        self.resolver,
                    ) {
                        if pi.subpat.is_some() {
                            let sub_id = *ufoid();
                            let sub_tid = register_type_ref(
                                self.facts,
                                self.type_intern,
                                self.name_intern,
                                self.field_provs,
                                &tr,
                            );
                            self.seed_expr(sub_id, sub_tid, prov.clone());
                            sub_ty_src = Some(sub_id);
                        }
                        let resolved = if is_by_ref {
                            tr.demote_borrowed()
                        } else {
                            Some(tr)
                        };
                        if let Some(tr) = resolved {
                            let tid = register_type_ref(
                                self.facts,
                                self.type_intern,
                                self.name_intern,
                                self.field_provs,
                                &tr,
                            );
                            self.seed_expr(vid, tid, prov);
                            seeded_from_ty = true;
                        }
                    }
                }
                // Only fall back to the initializer's type when no explicit
                // non-infer type annotation was given; an erasing annotation
                // such as `&dyn Runner` must not inherit the RHS concrete type.
                let allow_init = match ty {
                    None => true,
                    Some(t) => !seeded_from_ty && type_is_transparent_infer(t, &self.type_scope),
                };
                if allow_init {
                    if let Some(src) = src_expr {
                        if is_by_ref {
                            self.add_ref(vid, src);
                        } else {
                            self.add_assigned(vid, src);
                        }
                    }
                }
                self.bind_var(&name, vid);
                if let Some((_, subpat)) = &pi.subpat {
                    // Forward the original scrutinee (or un-demoted `ty`) independently
                    // of binding-local `ref` on `pi`, while never bypassing an erasing `ty`.
                    let sub_src = if pat_is_rest_binding(subpat) {
                        None
                    } else if sub_ty_src.is_some() {
                        sub_ty_src
                    } else if allow_init {
                        src_expr
                    } else {
                        None
                    };
                    self.bind_pat_typed(subpat, None, sub_src);
                }
            }
            Pat::Type(pt) => self.bind_pat_typed(&pt.pat, Some(&pt.ty), src_expr),
            Pat::Reference(pr) => self.bind_pat_typed(&pr.pat, ty, src_expr),
            Pat::Paren(pp) => self.bind_pat_typed(&pp.pat, ty, src_expr),
            Pat::TupleStruct(pts) => {
                if pts.elems.len() == 1
                    && !pat_is_rest_binding(&pts.elems[0])
                    && self.is_std_option_or_result_pat(&pts.path)
                {
                    let inner_src = src_expr.map(|s| {
                        let u = *ufoid();
                        self.add_match_unwrap(u, s);
                        u
                    });
                    self.bind_pat_typed(&pts.elems[0], None, inner_src);
                } else {
                    let struct_base = self.pat_base_from_struct(&pts.path, true, ty);
                    let mut seen_rest = false;
                    for (idx, elem) in pts.elems.iter().enumerate() {
                        if matches!(elem, Pat::Rest(_)) {
                            seen_rest = true;
                            continue;
                        }
                        let elem_src = if !seen_rest && !pat_is_rest_binding(elem) {
                            struct_base.map(|base| {
                                let f = *ufoid();
                                let fn_id = self.name_intern.intern(&idx.to_string());
                                self.add_field(f, base, fn_id);
                                // Demote via R9 so borrowed match ergonomics (`let Slot(a) = &w`)
                                // never exposes owned Option/Result `.unwrap()` or `Future::await`.
                                let d = *ufoid();
                                self.add_ref(d, f);
                                d
                            })
                        } else {
                            None
                        };
                        self.bind_pat_typed(elem, None, elem_src);
                    }
                }
            }
            // Destructure tuple elements via language-level `.0`/`.1` slot
            // access (stopping positional indexing at any `..` rest pattern).
            Pat::Tuple(pt) => {
                let tuple_src = if let Some(t) = ty {
                    if let Some((tr, prov)) = resolve_type(
                        t,
                        self.path,
                        &self.module,
                        &self.type_scope,
                        self.aliases,
                        self.resolver,
                    ) {
                        let ann_id = *ufoid();
                        let tid = register_type_ref(
                            self.facts,
                            self.type_intern,
                            self.name_intern,
                            self.field_provs,
                            &tr,
                        );
                        self.seed_expr(ann_id, tid, prov);
                        Some(ann_id)
                    } else if type_is_transparent_infer(t, &self.type_scope) {
                        src_expr
                    } else {
                        None
                    }
                } else {
                    src_expr
                };
                let mut seen_rest = false;
                for (idx, elem) in pt.elems.iter().enumerate() {
                    if matches!(elem, Pat::Rest(_)) {
                        seen_rest = true;
                        continue;
                    }
                    let elem_src = if !seen_rest {
                        tuple_src.map(|base| {
                            let e = *ufoid();
                            let fn_id = self.name_intern.intern(&idx.to_string());
                            self.add_field(e, base, fn_id);
                            e
                        })
                    } else {
                        None
                    };
                    self.bind_pat_typed(elem, None, elem_src);
                }
            }
            Pat::Struct(ps) => {
                let struct_base = self.pat_base_from_struct(&ps.path, false, ty);
                for field in &ps.fields {
                    let elem_src = struct_base.map(|base| {
                        let fname = match &field.member {
                            syn::Member::Named(ident) => ident.to_string(),
                            syn::Member::Unnamed(index) => index.index.to_string(),
                        };
                        let f = *ufoid();
                        let fn_id = self.name_intern.intern(&fname);
                        self.add_field(f, base, fn_id);
                        // Demote via R9 so borrowed match ergonomics (`let Holder { opt } = &h`)
                        // never exposes owned Option/Result `.unwrap()` or `Future::await`.
                        let d = *ufoid();
                        self.add_ref(d, f);
                        d
                    });
                    self.bind_pat_typed(&field.pat, None, elem_src);
                }
            }
            Pat::Slice(ps) => {
                let slice_src = if let Some(t) = ty {
                    if let Some((tr, prov)) = resolve_type(
                        t,
                        self.path,
                        &self.module,
                        &self.type_scope,
                        self.aliases,
                        self.resolver,
                    ) {
                        let ann_id = *ufoid();
                        let tid = register_type_ref(
                            self.facts,
                            self.type_intern,
                            self.name_intern,
                            self.field_provs,
                            &tr,
                        );
                        self.seed_expr(ann_id, tid, prov);
                        Some(ann_id)
                    } else if type_is_transparent_infer(t, &self.type_scope) {
                        src_expr
                    } else {
                        None
                    }
                } else {
                    src_expr
                };
                for elem in &ps.elems {
                    if matches!(elem, Pat::Rest(_)) {
                        continue;
                    }
                    let elem_src = if pat_is_rest_binding(elem) {
                        // `rest @ ..` binds a subslice `[T]` / `&[T]`, NOT a single element `T`.
                        None
                    } else {
                        slice_src.map(|base| {
                            let e = *ufoid();
                            self.add_iter(e, base);
                            let d = *ufoid();
                            self.add_ref(d, e);
                            d
                        })
                    };
                    self.bind_pat_typed(elem, None, elem_src);
                }
            }
            Pat::Or(po) => {
                for case in &po.cases {
                    self.bind_pat_typed(case, ty, src_expr);
                }
            }
            _ => {}
        }
    }

    fn eval_block_stmts(&mut self, block: &syn::Block) -> Option<Id> {
        let mut next_macros = self.shadowed_macros.clone();
        let mut next_fns = self.local_fn_shadows.clone();
        let mut next_types = self.type_scope.local_type_shadows.clone();
        for stmt in &block.stmts {
            if let Stmt::Item(item) = stmt {
                record_block_item_shadows(item, &mut next_macros, &mut next_fns, &mut next_types);
            }
        }
        let prev_macros = std::mem::replace(&mut self.shadowed_macros, next_macros);
        let prev_fns = std::mem::replace(&mut self.local_fn_shadows, next_fns);
        let prev_types = std::mem::replace(&mut self.type_scope.local_type_shadows, next_types);
        self.push_scope();
        let mut last = None;
        for stmt in &block.stmts {
            last = self.eval_stmt(stmt);
        }
        self.pop_scope();
        self.shadowed_macros = prev_macros;
        self.local_fn_shadows = prev_fns;
        self.type_scope.local_type_shadows = prev_types;
        last
    }

    fn eval_expr(&mut self, expr: &Expr) -> Id {
        match expr {
            Expr::Reference(r) => {
                let inner = self.eval_expr(&r.expr);
                let out = *ufoid();
                self.add_ref(out, inner);
                out
            }
            Expr::Paren(p) => self.eval_expr(&p.expr),
            Expr::Group(g) => self.eval_expr(&g.expr),
            // Unary `*`, `!`, `-` can invoke user `Deref`, `Not`, or `Neg` returning
            // another type; evaluate the operand for nested calls but stay opaque.
            Expr::Unary(u) => {
                self.eval_expr(&u.expr);
                *ufoid()
            }
            Expr::Await(a) => {
                let base = self.eval_expr(&a.base);
                let out = *ufoid();
                self.add_await(out, base);
                out
            }
            Expr::Async(ea) => {
                let body_id = self.eval_block_stmts(&ea.block);
                let out = *ufoid();
                if !block_has_return_or_macro(&ea.block) {
                    if let Some(body) = body_id {
                        self.add_async_body(out, body);
                    }
                }
                out
            }
            Expr::Path(ep) => self.eval_path(ep),
            Expr::Struct(es) => self.eval_struct(es),
            Expr::Call(ec) => self.eval_call(ec),
            Expr::Field(ef) => self.eval_field(ef),
            Expr::Try(et) => self.eval_try(et),
            Expr::MethodCall(mc) => self.eval_method_call(mc),
            // A labeled block can coerce its result via `break 'lbl other` without
            // returning from the enclosing function; evaluate its statements for nested
            // call sites while keeping the block expression itself opaque.
            Expr::Block(eb) => {
                let tail = self.eval_block_stmts(&eb.block);
                if eb.label.is_some() {
                    *ufoid()
                } else {
                    tail.unwrap_or_else(|| *ufoid())
                }
            }
            Expr::If(ei) => self.eval_if(ei),
            Expr::Let(el) => self.eval_let(el),
            Expr::ForLoop(fl) => {
                let iter_id = self.eval_expr(&fl.expr);
                let elem_id = *ufoid();
                self.add_iter(elem_id, iter_id);
                self.push_scope();
                self.bind_pat_typed(&fl.pat, None, Some(elem_id));
                let _ = self.eval_block_stmts(&fl.body);
                self.pop_scope();
                *ufoid()
            }
            Expr::While(wl) => {
                self.push_scope();
                self.eval_expr(&wl.cond);
                let _ = self.eval_block_stmts(&wl.body);
                self.pop_scope();
                *ufoid()
            }
            Expr::Loop(lp) => {
                let _ = self.eval_block_stmts(&lp.body);
                *ufoid()
            }
            Expr::Match(em) => {
                let scrut = self.eval_expr(&em.expr);
                let mut surviving = Vec::new();
                for arm in &em.arms {
                    self.push_scope();
                    self.bind_pat_typed(&arm.pat, None, Some(scrut));
                    if let Some((_, guard)) = &arm.guard {
                        self.eval_expr(guard);
                    }
                    let body_id = self.eval_expr(&arm.body);
                    if !expr_diverges(&arm.body, &self.shadowed_macros) {
                        surviving.push(body_id);
                    }
                    self.pop_scope();
                }
                self.combine_branches(surviving)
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
            Expr::Lit(el) => {
                let out = *ufoid();
                match &el.lit {
                    Lit::Int(li) if li.suffix().is_empty() || li.suffix() == "usize" => {
                        let tid = register_type_ref(
                            self.facts,
                            self.type_intern,
                            self.name_intern,
                            self.field_provs,
                            &TypeRef::Usize,
                        );
                        self.seed_expr(out, tid, Prov::default());
                    }
                    Lit::Str(_) => {
                        let tid = register_type_ref(
                            self.facts,
                            self.type_intern,
                            self.name_intern,
                            self.field_provs,
                            &TypeRef::StdStr,
                        );
                        self.seed_expr(out, tid, Prov::default());
                    }
                    _ => {}
                }
                out
            }
            Expr::Cast(ec) => {
                self.eval_expr(&ec.expr);
                let out = *ufoid();
                if let Some((TypeRef::Usize, prov)) = resolve_type(
                    &ec.ty,
                    self.path,
                    &self.module,
                    &self.type_scope,
                    self.aliases,
                    self.resolver,
                ) {
                    let tid = register_type_ref(
                        self.facts,
                        self.type_intern,
                        self.name_intern,
                        self.field_provs,
                        &TypeRef::Usize,
                    );
                    self.seed_expr(out, tid, prov);
                }
                out
            }
            Expr::Range(er) => {
                if let Some(s) = &er.start {
                    self.eval_expr(s);
                }
                if let Some(e) = &er.end {
                    self.eval_expr(e);
                }
                let out = *ufoid();
                let tid = register_type_ref(
                    self.facts,
                    self.type_intern,
                    self.name_intern,
                    self.field_provs,
                    &TypeRef::Range,
                );
                self.seed_expr(out, tid, Prov::default());
                out
            }
            Expr::Binary(eb) => {
                let left = self.eval_expr(&eb.left);
                let right = self.eval_expr(&eb.right);
                let out = *ufoid();
                if matches!(
                    eb.op,
                    BinOp::Add(_)
                        | BinOp::Sub(_)
                        | BinOp::Mul(_)
                        | BinOp::Div(_)
                        | BinOp::Rem(_)
                        | BinOp::BitAnd(_)
                        | BinOp::BitOr(_)
                        | BinOp::BitXor(_)
                        | BinOp::Shl(_)
                        | BinOp::Shr(_)
                ) {
                    self.add_usize_bin(out, left, right);
                }
                out
            }
            Expr::Return(er) => {
                if let Some(e) = &er.expr {
                    self.eval_expr(e);
                }
                *ufoid()
            }
            Expr::Tuple(et) => {
                let elem_ids: Vec<Id> = et.elems.iter().map(|e| self.eval_expr(e)).collect();
                let out = *ufoid();
                if !elem_ids.is_empty() {
                    // Fresh synthetic tuple type whose numbered slots populate via R14;
                    // intentionally unborrowed so `&(opt, 0)` never leaks owned `Option`.
                    let synth_tid = *ufoid();
                    self.seed_expr(out, synth_tid, Prov::default());
                    for (idx, elem_id) in elem_ids.into_iter().enumerate() {
                        let fn_id = self.name_intern.intern(&idx.to_string());
                        let fld_id = *ufoid();
                        insert_edge(self.facts, synth_tid, ATTR_HAS_FIELD, fld_id);
                        insert_edge(self.facts, fld_id, ATTR_FIELD_NAME, fn_id);
                        insert_edge(self.facts, fld_id, ATTR_ASSIGNED_FROM, elem_id);
                        self.graph
                            .synth_field_src
                            .insert((synth_tid, fn_id), elem_id);
                    }
                }
                out
            }
            Expr::Array(ea) => {
                for e in &ea.elems {
                    self.eval_expr(e);
                }
                *ufoid()
            }
            Expr::Index(ei) => {
                let base = self.eval_expr(&ei.expr);
                let key = self.eval_expr(&ei.index);
                let out = *ufoid();
                self.add_index(out, base, key);
                out
            }
            _ => {
                visit::visit_expr(self, expr);
                *ufoid()
            }
        }
    }

    fn eval_path(&mut self, ep: &ExprPath) -> Id {
        if ep.qself.is_some() {
            return *ufoid();
        }
        if ep.path.segments.len() == 1 && ep.path.leading_colon.is_none() {
            let ident = ep.path.segments[0].ident.to_string();
            if ident == "self" {
                if let Some(id) = self.lookup_var("self") {
                    return id;
                }
                if let Some((st, sprov)) = self.type_scope.self_ty.clone() {
                    let id = *ufoid();
                    let tid = self.type_intern.intern(&st);
                    self.seed_expr(id, tid, sprov);
                    return id;
                }
            }
            if let Some(id) = self.lookup_var(&ident) {
                return id;
            }
            if ident == "Self" {
                if let Some((st, sprov)) = self.type_scope.self_ty.clone() {
                    if self.unit_structs.contains(&st) {
                        let id = *ufoid();
                        let tid = self.type_intern.intern(&st);
                        self.seed_expr(id, tid, sprov);
                        return id;
                    }
                }
                return *ufoid();
            }
            if self.local_fn_shadows.contains(&ident) {
                return *ufoid();
            }
        }
        if ep.path.leading_colon.is_none() {
            if let Some(first) = ep.path.segments.first() {
                if self.type_scope.is_shadowed_type(&first.ident.to_string()) {
                    return *ufoid();
                }
            }
        }
        if !self.unit_structs.is_empty() {
            let (target_opt, deps) = self.resolver.resolve_path_target_scoped(
                self.path,
                &self.module,
                &ep.path,
                Role::Path,
            );
            if let Some(target) = target_opt {
                if target.kind == "struct" {
                    let key = canonical_key(&target);
                    if self.unit_structs.contains(&key) {
                        let id = *ufoid();
                        let mut prov = Prov {
                            units: BTreeSet::new(),
                            deps,
                        };
                        prov.units.insert(target.file.clone());
                        let tid = self.type_intern.intern(&key);
                        self.seed_expr(id, tid, prov);
                        return id;
                    }
                }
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
        if es.path.segments.len() == 1
            && es.path.leading_colon.is_none()
            && es.path.segments[0].ident == "Self"
        {
            if let Some((st, sprov)) = self.type_scope.self_ty.clone() {
                let tid = self.type_intern.intern(&st);
                self.seed_expr(id, tid, sprov);
            }
            return id;
        }
        if es.path.leading_colon.is_none() {
            if let Some(first) = es.path.segments.first() {
                if self.type_scope.is_shadowed_type(&first.ident.to_string()) {
                    return id;
                }
            }
        }
        let (target_opt, deps, all_deps) = self.resolver.resolve_path_target_with_all_deps(
            self.path,
            &self.module,
            &es.path,
            Role::Type,
        );
        if let Some(target) = target_opt {
            let mut prov = Prov {
                units: BTreeSet::new(),
                deps,
            };
            let key = canonical_key(&target);
            if target.kind == "type" {
                if let Some(entry) = self.aliases.get(&key) {
                    prov.merge(&entry.prov);
                    let tid = register_type_ref(
                        self.facts,
                        self.type_intern,
                        self.name_intern,
                        self.field_provs,
                        &entry.ty,
                    );
                    self.seed_expr(id, tid, prov);
                }
            } else if matches!(target.kind, "struct" | "enum" | "union") {
                let tid = self.type_intern.intern(&key);
                self.seed_expr(id, tid, prov);
            }
        } else {
            let segs: Vec<String> = es
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            if is_canonical_std_range_path(&segs, es.path.leading_colon.is_some(), &all_deps) {
                let prov = Prov {
                    units: BTreeSet::new(),
                    deps,
                };
                let tid = register_type_ref(
                    self.facts,
                    self.type_intern,
                    self.name_intern,
                    self.field_provs,
                    &TypeRef::Range,
                );
                self.seed_expr(id, tid, prov);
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
            if ep.qself.is_some() {
                return id;
            }
            let segs: Vec<String> = ep
                .path
                .segments
                .iter()
                .map(|s| s.ident.to_string())
                .collect();
            let leading = ep.path.leading_colon.is_some();
            // A local value binding or block-scoped fn/const/static item always
            // shadows any module-level free function of the same bare name.
            if segs.len() == 1
                && !leading
                && (self.lookup_var(&segs[0]).is_some() || self.local_fn_shadows.contains(&segs[0]))
            {
                return id;
            }
            // 0. `Self(...)` tuple-struct constructor inside `impl TupleStruct`.
            if segs.len() == 1 && !leading && segs[0] == "Self" {
                if let Some((owner_key, owner_prov)) = self.type_scope.self_ty.clone() {
                    if self.tuple_structs.contains(&owner_key) {
                        let tid = self.type_intern.intern(&owner_key);
                        self.seed_expr(id, tid, owner_prov);
                    }
                }
                return id;
            }
            // 1. Free-function call (`make_worker()`) or tuple-struct constructor (`Wrap(a, 1)`).
            let (fn_target_opt, fn_deps) = self.resolver.resolve_segments_target_scoped(
                self.path,
                &self.module,
                &segs,
                leading,
                Role::Call,
            );
            if let Some(target) = fn_target_opt {
                if target.kind == "fn" {
                    if let Some((tr, ret_prov)) = self.fn_rets.get(&canonical_key(&target)) {
                        let mut prov = Prov {
                            units: BTreeSet::new(),
                            deps: fn_deps,
                        };
                        prov.merge(ret_prov);
                        let tid = register_type_ref(
                            self.facts,
                            self.type_intern,
                            self.name_intern,
                            self.field_provs,
                            tr,
                        );
                        self.seed_expr(id, tid, prov);
                    }
                    return id;
                }
                if target.kind == "struct" {
                    let key = canonical_key(&target);
                    if self.tuple_structs.contains(&key) {
                        let mut prov = Prov {
                            units: BTreeSet::new(),
                            deps: fn_deps,
                        };
                        prov.units.insert(target.file.clone());
                        let tid = self.type_intern.intern(&key);
                        self.seed_expr(id, tid, prov);
                    }
                    return id;
                }
            }
            // 2. Associated method/constructor call (`Type::fn_seg(...)`, `Self::Assoc::fn_seg(...)`,
            // `T::Assoc::fn_seg(...)`, or `mod::Type::fn_seg(...)`).
            if segs.len() >= 2 {
                let prefix = &segs[..segs.len() - 1];
                let fn_seg = &segs[segs.len() - 1];
                let owner_resolved: Option<(String, Prov)> = if prefix.len() == 1
                    && !leading
                    && prefix[0] == "Self"
                {
                    self.type_scope.self_ty.clone()
                } else if !leading && self.type_scope.local_type_shadows.contains(&prefix[0]) {
                    None
                } else if prefix.len() == 2
                    && !leading
                    && (prefix[0] == "Self" || self.type_scope.type_params.contains(&prefix[0]))
                {
                    let p0_no_args = matches!(ep.path.segments[0].arguments, PathArguments::None);
                    let p1_no_args = matches!(ep.path.segments[1].arguments, PathArguments::None);
                    if p0_no_args && p1_no_args {
                        self.type_scope
                            .lookup_unqualified_assoc(&prefix[0], &prefix[1])
                            .and_then(|(tr, prov)| tr.as_named().map(|k| (k.to_owned(), prov)))
                    } else {
                        None
                    }
                } else if !leading && self.type_scope.is_shadowed_type(&prefix[0]) {
                    None
                } else {
                    let (target_opt, deps) = self.resolver.resolve_segments_target_scoped(
                        self.path,
                        &self.module,
                        prefix,
                        leading,
                        Role::Type,
                    );
                    target_opt.and_then(|target| {
                        let mut prov = Prov {
                            units: BTreeSet::new(),
                            deps,
                        };
                        let key = canonical_key(&target);
                        if target.kind == "type" {
                            self.aliases.get(&key).and_then(|entry| {
                                prov.merge(&entry.prov);
                                entry.ty.as_named().map(|k| (k.to_owned(), prov))
                            })
                        } else if matches!(target.kind, "struct" | "enum" | "union") {
                            Some((key, prov))
                        } else {
                            None
                        }
                    })
                };
                if let Some((owner_key, owner_prov)) = owner_resolved {
                    let tid = self.type_intern.intern(&owner_key);
                    let assoc_sig = format!("assoc:{fn_seg}/{}", ec.args.len());
                    let mn_id = self.name_intern.intern(&assoc_sig);
                    let fake_recv = *ufoid();
                    self.seed_expr(fake_recv, tid, owner_prov.clone());
                    insert_edge(self.facts, id, ATTR_CALL_RECV, fake_recv);
                    insert_edge(self.facts, id, ATTR_CALL_METHOD, mn_id);
                    self.graph.call_recv.insert(id, fake_recv);
                    // Do not heuristically assume `new`/`default`/`empty` returns
                    // `Self`: an unmodeled trait default method (e.g.
                    // `trait Make { fn new() -> Worker }` implemented with an
                    // empty block) or fallible constructor can return another type.
                    // In-revision associated methods propagate their declared
                    // return type via R5 + R6.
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
        let fname = match &ef.member {
            syn::Member::Named(ident) => ident.to_string(),
            syn::Member::Unnamed(index) => index.index.to_string(),
        };
        let fn_id = self.name_intern.intern(&fname);
        self.add_field(id, base, fn_id);
        id
    }

    fn eval_try(&mut self, et: &ExprTry) -> Id {
        let inner = self.eval_expr(&et.expr);
        let id = *ufoid();
        self.add_unwrap(id, inner);
        id
    }

    fn eval_method_call(&mut self, mc: &ExprMethodCall) -> Id {
        let recv_id = self.eval_expr(&mc.receiver);
        let call_id = *ufoid();
        let method_name = mc.method.to_string();
        let mn_id = self
            .name_intern
            .intern(&format!("dot:{method_name}/{}", mc.args.len()));
        insert_edge(self.facts, call_id, ATTR_CALL_RECV, recv_id);
        insert_edge(self.facts, call_id, ATTR_CALL_METHOD, mn_id);
        self.graph.call_recv.insert(call_id, recv_id);

        // Only propagate stdlib methods that are genuinely inherent by-value
        // `self` methods on owned `Option`/`Result` at exact arity (so no trait
        // impl, by-value receiver ordering, or autoderef step can shadow them):
        // - owned `Option`/`Result` inherent unwrapping (`R3`): `unwrap`,
        //   `unwrap_or_default`, `unwrap_unchecked`, `expect`, `unwrap_or`,
        //   `unwrap_or_else`;
        // - owned `Result::ok(self) -> Option<T>` (`R8`) & `Option::ok_or`/
        //   `ok_or_else` -> `Result<T, E>` (`R16`);
        // - owned wrapper-preserving `inspect`, `or`, `or_else` (`R15a`),
        //   owned-`Option` `filter` (`R15b`/`R15d`), owned-`Result` `map_err` (`R15c`);
        // - owned `Option`/`Result` closure-transforming `map` (`R17`) and
        //   `and_then` (`R18`), with output propagation gated on `mc.turbofish.is_none()`
        //   so method turbofish erasure (`o.map::<&dyn Do, _>(|x| x)`) abstains on output
        //   while still binding the closure parameter (Astra 46711e14 / Pisib 12c23fd1).
        // `&self`/`&mut self` inherent methods (`as_ref`/`as_mut`) and trait or
        // autoderef methods (`clone`, `deref`, `borrow`, `to_owned`, `context`,
        // `iter`, `first`, `next`, `pop`, `get`, ...) resolve only through
        // explicit in-revision `impl` methods (`R5` + `R6`).
        let mut args_evaluated = false;
        match (method_name.as_str(), mc.args.len()) {
            ("unwrap" | "unwrap_or_default" | "unwrap_unchecked", 0)
            | ("expect" | "unwrap_or" | "unwrap_or_else", 1) => {
                self.add_unwrap(call_id, recv_id);
            }
            ("ok", 0) => {
                self.add_result_ok(call_id, recv_id);
            }
            ("ok_or" | "ok_or_else", 1) => {
                self.add_option_ok_or(call_id, recv_id);
            }
            ("or" | "or_else", 1) => {
                self.add_ok_preserve(call_id, recv_id);
            }
            ("map_err", 1) => {
                self.add_res_preserve(call_id, recv_id);
            }
            ("inspect", 1) => {
                if let Expr::Closure(cl) = &mc.args[0] {
                    if cl.inputs.len() == 1 {
                        args_evaluated = true;
                        let owned_tmp = *ufoid();
                        self.add_unwrap(owned_tmp, recv_id);
                        let ref_param = *ufoid();
                        self.add_ref(ref_param, owned_tmp);
                        let _ = self.eval_combinator_closure(cl, ref_param, false);
                    }
                }
                self.add_ok_preserve(call_id, recv_id);
            }
            ("filter", 1) => {
                if let Expr::Closure(cl) = &mc.args[0] {
                    if cl.inputs.len() == 1 {
                        args_evaluated = true;
                        let owned_tmp = *ufoid();
                        self.add_opt_unwrap(owned_tmp, recv_id);
                        let ref_param = *ufoid();
                        self.add_ref(ref_param, owned_tmp);
                        let _ = self.eval_combinator_closure(cl, ref_param, false);
                    }
                }
                self.add_opt_preserve(call_id, recv_id);
            }
            ("map", 1) => {
                if let Expr::Closure(cl) = &mc.args[0] {
                    if cl.inputs.len() == 1 {
                        args_evaluated = true;
                        let param_id = *ufoid();
                        self.add_unwrap(param_id, recv_id);
                        let allow_output = mc.turbofish.is_none();
                        if let Some(ret_id) =
                            self.eval_combinator_closure(cl, param_id, allow_output)
                        {
                            let synth_opt = *ufoid();
                            let synth_res = *ufoid();
                            insert_edge(
                                self.facts,
                                synth_opt,
                                ATTR_IS_OWNED_OPTION,
                                OWNED_MARKER_ID,
                            );
                            insert_edge(
                                self.facts,
                                synth_res,
                                ATTR_IS_OWNED_RESULT,
                                OWNED_MARKER_ID,
                            );
                            insert_edge(self.facts, synth_opt, ATTR_OPTION_TO_RESULT, synth_res);
                            insert_edge(self.facts, synth_res, ATTR_RESULT_TO_OPTION, synth_opt);
                            insert_edge(self.facts, synth_opt, ATTR_SYNTH_OK_FROM, ret_id);
                            insert_edge(self.facts, synth_res, ATTR_SYNTH_OK_FROM, ret_id);
                            self.graph.synth_ok_from.insert(synth_opt, ret_id);
                            self.graph.synth_ok_from.insert(synth_res, ret_id);

                            insert_edge(self.facts, call_id, ATTR_MAP_OPT_RECV, recv_id);
                            insert_edge(self.facts, call_id, ATTR_MAP_OPT_SYNTH, synth_opt);
                            insert_edge(self.facts, call_id, ATTR_MAP_RES_RECV, recv_id);
                            insert_edge(self.facts, call_id, ATTR_MAP_RES_SYNTH, synth_res);
                            self.graph
                                .map_synth
                                .entry(call_id)
                                .or_default()
                                .push((recv_id, synth_opt, true));
                            self.graph
                                .map_synth
                                .entry(call_id)
                                .or_default()
                                .push((recv_id, synth_res, false));
                        }
                    }
                }
            }
            ("and_then", 1) => {
                if let Expr::Closure(cl) = &mc.args[0] {
                    if cl.inputs.len() == 1 {
                        args_evaluated = true;
                        let param_id = *ufoid();
                        self.add_unwrap(param_id, recv_id);
                        let allow_output = mc.turbofish.is_none();
                        if let Some(ret_id) =
                            self.eval_combinator_closure(cl, param_id, allow_output)
                        {
                            insert_edge(self.facts, call_id, ATTR_AND_THEN_RECV, recv_id);
                            insert_edge(self.facts, call_id, ATTR_AND_THEN_BODY, ret_id);
                            self.graph
                                .and_then
                                .entry(call_id)
                                .or_default()
                                .push((recv_id, ret_id));
                        }
                    }
                }
            }
            _ => {}
        }
        if !args_evaluated {
            for arg in &mc.args {
                self.eval_expr(arg);
            }
        }

        // This occurrence also belongs to the source file. A missing
        // candidate is a result, not a reason to omit the call site.
        self.calls.push(CallSiteRecord {
            call_id,
            recv_id,
            path: self.path.to_owned(),
            method_name,
            site: site_of(self.path, mc.method.span(), self.offset),
        });
        call_id
    }

    fn eval_if(&mut self, ei: &ExprIf) -> Id {
        self.push_scope();
        self.eval_expr(&ei.cond);
        let last = self.eval_block_stmts(&ei.then_branch);
        self.pop_scope();
        let Some((_, else_expr)) = &ei.else_branch else {
            return *ufoid();
        };
        let else_id = self.eval_expr(else_expr);
        let then_div = block_diverges(&ei.then_branch, &self.shadowed_macros);
        let else_div = expr_diverges(else_expr, &self.shadowed_macros);
        let mut surviving = Vec::new();
        if !then_div {
            surviving.push(last.unwrap_or_else(|| *ufoid()));
        }
        if !else_div {
            surviving.push(else_id);
        }
        self.combine_branches(surviving)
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
                if semi.is_none() { Some(id) } else { None }
            }
            Stmt::Item(item) => {
                self.visit_item(item);
                None
            }
            Stmt::Macro(_) => None,
        }
    }

    fn visit_fn_sig_and_body(&mut self, sig: &syn::Signature, block: &syn::Block) {
        let mut next_scope = self.type_scope.clone();
        next_scope.extend_from_generics(
            &sig.generics,
            None,
            self.path,
            &self.module,
            self.aliases,
            self.resolver,
        );
        let prev_scope = std::mem::replace(&mut self.type_scope, next_scope);
        self.push_scope();
        for inp in &sig.inputs {
            match inp {
                FnArg::Receiver(_) => {
                    if let Some((st, sprov)) = self.type_scope.self_ty.clone() {
                        let vid = *ufoid();
                        let tid = self.type_intern.intern(&st);
                        self.seed_expr(vid, tid, sprov);
                        self.bind_var("self", vid);
                    }
                }
                FnArg::Typed(pt) => {
                    self.bind_pat_typed(&pt.pat, Some(&pt.ty), None);
                }
            }
        }
        let _ = self.eval_block_stmts(block);
        self.pop_scope();
        self.type_scope = prev_scope;
    }
}

impl<'ast> Visit<'ast> for BodyExtractor<'_, '_> {
    fn visit_file(&mut self, file: &'ast syn::File) {
        let mut next = self.shadowed_macros.clone();
        for item in &file.items {
            record_item_macro_shadow(item, &mut next);
        }
        let prev = std::mem::replace(&mut self.shadowed_macros, next);
        for item in &file.items {
            self.visit_item(item);
        }
        self.shadowed_macros = prev;
    }

    fn visit_item_mod(&mut self, node: &'ast ItemMod) {
        if let Some((_, items)) = &node.content {
            let mut next = self.shadowed_macros.clone();
            for item in items {
                record_item_macro_shadow(item, &mut next);
            }
            let prev = std::mem::replace(&mut self.shadowed_macros, next);
            let prev_scope = std::mem::take(&mut self.type_scope);
            self.module.push(node.ident.to_string());
            for item in items {
                self.visit_item(item);
            }
            self.module.pop();
            self.type_scope = prev_scope;
            self.shadowed_macros = prev;
        }
    }

    fn visit_item_impl(&mut self, node: &'ast ItemImpl) {
        let next_scope = TypeScope::from_impl(
            node,
            self.path,
            &self.module,
            self.aliases,
            self.resolver,
            self.type_scope.local_type_shadows.clone(),
        );
        let prev_scope = std::mem::replace(&mut self.type_scope, next_scope);
        for item in &node.items {
            if let ImplItem::Fn(m) = item {
                self.visit_fn_sig_and_body(&m.sig, &m.block);
            }
        }
        self.type_scope = prev_scope;
    }

    fn visit_item_trait(&mut self, node: &'ast ItemTrait) {
        let next_scope = TypeScope::from_generics(
            &node.generics,
            Some(&node.supertraits),
            self.path,
            &self.module,
            self.aliases,
            self.resolver,
            self.type_scope.local_type_shadows.clone(),
        );
        let prev_scope = std::mem::replace(&mut self.type_scope, next_scope);
        for item in &node.items {
            if let syn::TraitItem::Fn(m) = item {
                if let Some(block) = &m.default {
                    self.visit_fn_sig_and_body(&m.sig, block);
                }
            }
        }
        self.type_scope = prev_scope;
    }

    fn visit_item_fn(&mut self, node: &'ast ItemFn) {
        // Nested `fn` items inside an `impl` or outer `fn` block cannot inherit
        // outer `Self` or outer generic parameters/bounds, while still seeing
        // block-local type shadows.
        let next_scope = TypeScope {
            local_type_shadows: self.type_scope.local_type_shadows.clone(),
            ..TypeScope::default()
        };
        let prev_scope = std::mem::replace(&mut self.type_scope, next_scope);
        self.visit_fn_sig_and_body(&node.sig, &node.block);
        self.type_scope = prev_scope;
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
        ("branch_both_a", ATTR_BRANCH_BOTH_A),
        ("branch_both_b", ATTR_BRANCH_BOTH_B),
        ("match_ok_type", ATTR_MATCH_OK_TYPE),
        ("result_to_option", ATTR_RESULT_TO_OPTION),
        ("result_ok_of", ATTR_RESULT_OK_OF),
        ("match_unwrap_of", ATTR_MATCH_UNWRAP_OF),
        ("ref_of", ATTR_REF_OF),
        ("borrowed_type", ATTR_BORROWED_TYPE),
        ("await_of", ATTR_AWAIT_OF),
        ("future_output_type", ATTR_FUTURE_OUTPUT_TYPE),
        ("async_body", ATTR_ASYNC_BODY),
        ("is_owned_option", ATTR_IS_OWNED_OPTION),
        ("is_owned_result", ATTR_IS_OWNED_RESULT),
        ("option_to_result", ATTR_OPTION_TO_RESULT),
        ("option_ok_or_of", ATTR_OPTION_OK_OR_OF),
        ("ok_preserve_of", ATTR_OK_PRESERVE_OF),
        ("opt_preserve_of", ATTR_OPT_PRESERVE_OF),
        ("res_preserve_of", ATTR_RES_PRESERVE_OF),
        ("opt_unwrap_of", ATTR_OPT_UNWRAP_OF),
        ("map_opt_recv", ATTR_MAP_OPT_RECV),
        ("map_opt_synth", ATTR_MAP_OPT_SYNTH),
        ("map_res_recv", ATTR_MAP_RES_RECV),
        ("map_res_synth", ATTR_MAP_RES_SYNTH),
        ("synth_ok_from", ATTR_SYNTH_OK_FROM),
        ("and_then_recv", ATTR_AND_THEN_RECV),
        ("and_then_body", ATTR_AND_THEN_BODY),
        ("is_usize", ATTR_IS_USIZE),
        ("is_range", ATTR_IS_RANGE),
        ("is_std_map_key", ATTR_IS_STD_MAP_KEY),
        ("scalar_index_elem", ATTR_SCALAR_INDEX_ELEM),
        ("slice_index_type", ATTR_SLICE_INDEX_TYPE),
        ("map_index_val", ATTR_MAP_INDEX_VAL),
        ("index_base", ATTR_INDEX_BASE),
        ("index_key", ATTR_INDEX_KEY),
        ("usize_bin_a", ATTR_USIZE_BIN_A),
        ("usize_bin_b", ATTR_USIZE_BIN_B),
    ];
    for var in [
        "v", "e", "t", "fe", "base", "fn_nm", "fld", "ft", "u", "wt", "it", "call", "recv", "m",
        "im", "rt", "a", "b", "ot", "bt", "fut", "yes", "yes2", "key", "kt", "et", "st", "vt",
        "ta", "tb",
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
    // R7: Pure Copy-only branch intersection across non-diverging if/match arms
    emit_rule(
        &[
            "(?v @branch_both_a ?a)",
            "(?v @branch_both_b ?b)",
            "(?a @expr_type ?t)",
            "(?b @expr_type ?t)",
        ],
        &["(?v @expr_type ?t)"],
    );
    // R8: Owned Result::ok() -> owned @Option<T> (never preserves @Result<T>)
    emit_rule(
        &[
            "(?v @result_ok_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @result_to_option ?ot)",
        ],
        &["(?v @expr_type ?ot)"],
    );
    // R9: &expr preserves concrete/collection types and demotes owned Option/Result -> @&Option/@&Result
    emit_rule(
        &[
            "(?v @ref_of ?e)",
            "(?e @expr_type ?t)",
            "(?t @borrowed_type ?bt)",
        ],
        &["(?v @expr_type ?bt)"],
    );
    // R10: Some(x)/Ok(x) pattern matching unwraps both owned and borrowed Option/Result
    emit_rule(
        &[
            "(?u @match_unwrap_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @match_ok_type ?it)",
        ],
        &["(?u @expr_type ?it)"],
    );
    // R11: `.await` unwraps `@Future<T>` from `async fn` / `async` impl methods
    emit_rule(
        &[
            "(?u @await_of ?e)",
            "(?e @expr_type ?fut)",
            "(?fut @future_output_type ?ot)",
        ],
        &["(?u @expr_type ?ot)"],
    );
    // R12: `.await` unwraps a return/macro-free `async { ... }` block's body type
    emit_rule(
        &[
            "(?u @await_of ?e)",
            "(?e @async_body ?b)",
            "(?b @expr_type ?t)",
        ],
        &["(?u @expr_type ?t)"],
    );
    // R13: local copy propagation of `async { ... }` block futures (`let g = f; g.await`)
    emit_rule(
        &["(?v @assigned_from ?e)", "(?e @async_body ?b)"],
        &["(?v @async_body ?b)"],
    );
    // R14: synthetic tuple-literal slot field type propagation (`(a, b)`)
    emit_rule(
        &["(?fld @assigned_from ?e)", "(?e @expr_type ?ft)"],
        &["(?fld @field_type ?ft)"],
    );
    // R15a: Owned Option/Result wrapper-preserving combinators (`inspect`, `or`, `or_else`)
    emit_rule(
        &[
            "(?v @ok_preserve_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @inner_ok_type ?it)",
        ],
        &["(?v @expr_type ?wt)"],
    );
    // R15b: Owned Option-only wrapper-preserving combinator (`Option::filter`)
    emit_rule(
        &[
            "(?v @opt_preserve_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @is_owned_option ?yes)",
        ],
        &["(?v @expr_type ?wt)"],
    );
    // R15c: Owned Result-only wrapper-preserving combinator (`Result::map_err`)
    emit_rule(
        &[
            "(?v @res_preserve_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @is_owned_result ?yes)",
        ],
        &["(?v @expr_type ?wt)"],
    );
    // R15d: Owned Option-only unwrap for `Option::filter`'s closure parameter
    emit_rule(
        &[
            "(?u @opt_unwrap_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @is_owned_option ?yes)",
            "(?wt @inner_ok_type ?it)",
        ],
        &["(?u @expr_type ?it)"],
    );
    // R16: Owned Option::ok_or / ok_or_else -> owned @Result<T>
    emit_rule(
        &[
            "(?v @option_ok_or_of ?e)",
            "(?e @expr_type ?wt)",
            "(?wt @option_to_result ?ot)",
        ],
        &["(?v @expr_type ?ot)"],
    );
    // R17a/b/c: Owned Option::map / Result::map synthetic wrapper types
    emit_rule(
        &[
            "(?call @map_opt_recv ?recv)",
            "(?recv @expr_type ?wt)",
            "(?wt @is_owned_option ?yes)",
            "(?call @map_opt_synth ?rt)",
        ],
        &["(?call @expr_type ?rt)"],
    );
    emit_rule(
        &[
            "(?call @map_res_recv ?recv)",
            "(?recv @expr_type ?wt)",
            "(?wt @is_owned_result ?yes)",
            "(?call @map_res_synth ?rt)",
        ],
        &["(?call @expr_type ?rt)"],
    );
    emit_rule(
        &["(?wt @synth_ok_from ?b)", "(?b @expr_type ?it)"],
        &["(?wt @inner_ok_type ?it)"],
    );
    emit_rule(
        &["(?wt @synth_ok_from ?b)", "(?b @expr_type ?it)"],
        &["(?wt @match_ok_type ?it)"],
    );
    // R18a/b: Owned Option::and_then / Result::and_then (double-gated on owned wrapper kind)
    emit_rule(
        &[
            "(?call @and_then_recv ?recv)",
            "(?recv @expr_type ?wt)",
            "(?wt @is_owned_option ?yes)",
            "(?call @and_then_body ?b)",
            "(?b @expr_type ?rt)",
            "(?rt @is_owned_option ?yes2)",
        ],
        &["(?call @expr_type ?rt)"],
    );
    emit_rule(
        &[
            "(?call @and_then_recv ?recv)",
            "(?recv @expr_type ?wt)",
            "(?wt @is_owned_result ?yes)",
            "(?call @and_then_body ?b)",
            "(?b @expr_type ?rt)",
            "(?rt @is_owned_result ?yes2)",
        ],
        &["(?call @expr_type ?rt)"],
    );
    // R19a: Positive scalar `usize` indexing on Vec/VecDeque/Slice/Array/SmallVec/IndexSet -> element `T`
    emit_rule(
        &[
            "(?v @index_base ?base)",
            "(?v @index_key ?key)",
            "(?base @expr_type ?wt)",
            "(?wt @scalar_index_elem ?et)",
            "(?key @expr_type ?kt)",
            "(?kt @is_usize ?yes)",
        ],
        &["(?v @expr_type ?et)"],
    );
    // R19b: Positive `Range*` indexing on Vec/Slice/Array/SmallVec -> subslice `@Slice[T]`
    emit_rule(
        &[
            "(?v @index_base ?base)",
            "(?v @index_key ?key)",
            "(?base @expr_type ?wt)",
            "(?wt @slice_index_type ?st)",
            "(?key @expr_type ?kt)",
            "(?kt @is_range ?yes)",
        ],
        &["(?v @expr_type ?st)"],
    );
    // R19c: Orphan-proof std-key indexing on HashMap/BTreeMap (`&usize`, `&Range*`, `&str`) -> value `V`
    emit_rule(
        &[
            "(?v @index_base ?base)",
            "(?v @index_key ?key)",
            "(?base @expr_type ?wt)",
            "(?wt @map_index_val ?vt)",
            "(?key @expr_type ?kt)",
            "(?kt @is_std_map_key ?yes)",
        ],
        &["(?v @expr_type ?vt)"],
    );
    // R20: Binary integer arithmetic preserves `@usize` only when BOTH operands are proven `@usize`
    emit_rule(
        &[
            "(?v @usize_bin_a ?a)",
            "(?v @usize_bin_b ?b)",
            "(?a @expr_type ?ta)",
            "(?ta @is_usize ?yes)",
            "(?b @expr_type ?tb)",
            "(?tb @is_usize ?yes2)",
        ],
        &["(?v @expr_type ?ta)"],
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

struct ProvWalkCtx<'a> {
    graph: &'a ExprGraph,
    expr_types: &'a HashMap<Id, HashSet<Id>>,
    inner_ok_rev: &'a HashMap<Id, Vec<Id>>,
    match_ok_rev: &'a HashMap<Id, Vec<Id>>,
    inner_elem_rev: &'a HashMap<Id, Vec<Id>>,
    result_to_option_rev: &'a HashMap<Id, Vec<Id>>,
    option_to_result_rev: &'a HashMap<Id, Vec<Id>>,
    owned_options: &'a HashSet<Id>,
    owned_results: &'a HashSet<Id>,
    usize_types: &'a HashSet<Id>,
    range_types: &'a HashSet<Id>,
    std_map_key_types: &'a HashSet<Id>,
    scalar_index_elem_rev: &'a HashMap<Id, Vec<Id>>,
    slice_index_type_rev: &'a HashMap<Id, Vec<Id>>,
    map_index_val_rev: &'a HashMap<Id, Vec<Id>>,
    borrowed_rev: &'a HashMap<Id, Vec<Id>>,
    future_output_rev: &'a HashMap<Id, Vec<Id>>,
    async_bodies: &'a HashMap<Id, HashSet<Id>>,
    field_provs: &'a HashMap<(Id, Id, Id), Prov>,
    call_resolves: &'a BTreeMap<Id, BTreeSet<usize>>,
    methods: &'a [MethodDef],
    method_owner_tids: &'a [Id],
    method_ret_tids: &'a [Option<Id>],
}

impl ProvWalkCtx<'_> {
    fn collect_expr_prov(
        &self,
        expr_id: Id,
        tid: Id,
        visited: &mut HashSet<(Id, Id)>,
        out: &mut Prov,
    ) {
        if !visited.insert((expr_id, tid)) {
            return;
        }
        if let Some(seeds) = self.graph.seeds.get(&expr_id) {
            for (seed_tid, seed_prov) in seeds {
                if *seed_tid == tid {
                    out.merge(seed_prov);
                }
            }
        }
        if let Some(srcs) = self.graph.assigned_from.get(&expr_id) {
            for &src in srcs {
                if self
                    .expr_types
                    .get(&src)
                    .is_some_and(|ts| ts.contains(&tid))
                {
                    self.collect_expr_prov(src, tid, visited, out);
                }
            }
        }
        if let Some(pairs) = self.graph.branch_both.get(&expr_id) {
            for &(left, right) in pairs {
                let left_has = self
                    .expr_types
                    .get(&left)
                    .is_some_and(|ts| ts.contains(&tid));
                let right_has = self
                    .expr_types
                    .get(&right)
                    .is_some_and(|ts| ts.contains(&tid));
                if left_has && right_has {
                    self.collect_expr_prov(left, tid, visited, out);
                    self.collect_expr_prov(right, tid, visited, out);
                }
            }
        }
        if let Some(fields) = self.graph.field_of.get(&expr_id) {
            for &(base, fname_id) in fields {
                if let Some(base_tids) = self.expr_types.get(&base) {
                    for &base_tid in base_tids {
                        if let Some(fprov) = self.field_provs.get(&(base_tid, fname_id, tid)) {
                            out.merge(fprov);
                            self.collect_expr_prov(base, base_tid, visited, out);
                        }
                        if let Some(&elem_expr) =
                            self.graph.synth_field_src.get(&(base_tid, fname_id))
                        {
                            if self
                                .expr_types
                                .get(&elem_expr)
                                .is_some_and(|ts| ts.contains(&tid))
                            {
                                self.collect_expr_prov(base, base_tid, visited, out);
                                self.collect_expr_prov(elem_expr, tid, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.unwrap_of.get(&expr_id) {
            if let Some(wrappers) = self.inner_ok_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &wt in wrappers {
                            if src_tids.contains(&wt) {
                                self.collect_expr_prov(src, wt, visited, out);
                                if let Some(&body_expr) = self.graph.synth_ok_from.get(&wt) {
                                    self.collect_expr_prov(body_expr, tid, visited, out);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.opt_unwrap_of.get(&expr_id) {
            if let Some(wrappers) = self.inner_ok_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &wt in wrappers {
                            if self.owned_options.contains(&wt) && src_tids.contains(&wt) {
                                self.collect_expr_prov(src, wt, visited, out);
                                if let Some(&body_expr) = self.graph.synth_ok_from.get(&wt) {
                                    self.collect_expr_prov(body_expr, tid, visited, out);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.match_unwrap_of.get(&expr_id) {
            if let Some(wrappers) = self.match_ok_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &wt in wrappers {
                            if src_tids.contains(&wt) {
                                self.collect_expr_prov(src, wt, visited, out);
                                if let Some(&body_expr) = self.graph.synth_ok_from.get(&wt) {
                                    self.collect_expr_prov(body_expr, tid, visited, out);
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.iter_of.get(&expr_id) {
            if let Some(wrappers) = self.inner_elem_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &wt in wrappers {
                            if src_tids.contains(&wt) {
                                self.collect_expr_prov(src, wt, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(pairs) = self.graph.index_of.get(&expr_id) {
            for &(base, key) in pairs {
                if let (Some(base_tids), Some(key_tids)) =
                    (self.expr_types.get(&base), self.expr_types.get(&key))
                {
                    if let Some(wrappers) = self.scalar_index_elem_rev.get(&tid) {
                        let key_usizes: Vec<Id> = key_tids
                            .iter()
                            .copied()
                            .filter(|kt| self.usize_types.contains(kt))
                            .collect();
                        if !key_usizes.is_empty() {
                            for &wt in wrappers {
                                if base_tids.contains(&wt) {
                                    self.collect_expr_prov(base, wt, visited, out);
                                    for &kt in &key_usizes {
                                        self.collect_expr_prov(key, kt, visited, out);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(wrappers) = self.slice_index_type_rev.get(&tid) {
                        let key_ranges: Vec<Id> = key_tids
                            .iter()
                            .copied()
                            .filter(|kt| self.range_types.contains(kt))
                            .collect();
                        if !key_ranges.is_empty() {
                            for &wt in wrappers {
                                if base_tids.contains(&wt) {
                                    self.collect_expr_prov(base, wt, visited, out);
                                    for &kt in &key_ranges {
                                        self.collect_expr_prov(key, kt, visited, out);
                                    }
                                }
                            }
                        }
                    }
                    if let Some(wrappers) = self.map_index_val_rev.get(&tid) {
                        let key_stds: Vec<Id> = key_tids
                            .iter()
                            .copied()
                            .filter(|kt| self.std_map_key_types.contains(kt))
                            .collect();
                        if !key_stds.is_empty() {
                            for &wt in wrappers {
                                if base_tids.contains(&wt) {
                                    self.collect_expr_prov(base, wt, visited, out);
                                    for &kt in &key_stds {
                                        self.collect_expr_prov(key, kt, visited, out);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        if let Some(pairs) = self.graph.usize_bin.get(&expr_id) {
            if self.usize_types.contains(&tid) {
                for &(left, right) in pairs {
                    if let (Some(ltids), Some(rtids)) =
                        (self.expr_types.get(&left), self.expr_types.get(&right))
                    {
                        let r_usizes: Vec<Id> = rtids
                            .iter()
                            .copied()
                            .filter(|rt| self.usize_types.contains(rt))
                            .collect();
                        if ltids.contains(&tid) && !r_usizes.is_empty() {
                            self.collect_expr_prov(left, tid, visited, out);
                            for &rt in &r_usizes {
                                self.collect_expr_prov(right, rt, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.result_ok_of.get(&expr_id) {
            if let Some(res_wrappers) = self.result_to_option_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &rwt in res_wrappers {
                            if src_tids.contains(&rwt) {
                                self.collect_expr_prov(src, rwt, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.option_ok_or_of.get(&expr_id) {
            if let Some(opt_wrappers) = self.option_to_result_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &owt in opt_wrappers {
                            if src_tids.contains(&owt) {
                                self.collect_expr_prov(src, owt, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.ok_preserve_of.get(&expr_id) {
            if self.owned_options.contains(&tid) || self.owned_results.contains(&tid) {
                for &src in srcs {
                    if self
                        .expr_types
                        .get(&src)
                        .is_some_and(|ts| ts.contains(&tid))
                    {
                        self.collect_expr_prov(src, tid, visited, out);
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.opt_preserve_of.get(&expr_id) {
            if self.owned_options.contains(&tid) {
                for &src in srcs {
                    if self
                        .expr_types
                        .get(&src)
                        .is_some_and(|ts| ts.contains(&tid))
                    {
                        self.collect_expr_prov(src, tid, visited, out);
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.res_preserve_of.get(&expr_id) {
            if self.owned_results.contains(&tid) {
                for &src in srcs {
                    if self
                        .expr_types
                        .get(&src)
                        .is_some_and(|ts| ts.contains(&tid))
                    {
                        self.collect_expr_prov(src, tid, visited, out);
                    }
                }
            }
        }
        if let Some(entries) = self.graph.map_synth.get(&expr_id) {
            for &(recv_id, synth_tid, is_opt) in entries {
                if synth_tid == tid {
                    if let Some(recv_tids) = self.expr_types.get(&recv_id) {
                        for &rwt in recv_tids {
                            let ok = if is_opt {
                                self.owned_options.contains(&rwt)
                            } else {
                                self.owned_results.contains(&rwt)
                            };
                            if ok {
                                self.collect_expr_prov(recv_id, rwt, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(pairs) = self.graph.and_then.get(&expr_id) {
            let is_opt = self.owned_options.contains(&tid);
            let is_res = self.owned_results.contains(&tid);
            if is_opt || is_res {
                for &(recv_id, body_id) in pairs {
                    if self
                        .expr_types
                        .get(&body_id)
                        .is_some_and(|ts| ts.contains(&tid))
                    {
                        if let Some(recv_tids) = self.expr_types.get(&recv_id) {
                            let mut recv_matched = false;
                            for &rwt in recv_tids {
                                if (is_opt && self.owned_options.contains(&rwt))
                                    || (is_res && self.owned_results.contains(&rwt))
                                {
                                    recv_matched = true;
                                    self.collect_expr_prov(recv_id, rwt, visited, out);
                                }
                            }
                            if recv_matched {
                                self.collect_expr_prov(body_id, tid, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.ref_of.get(&expr_id) {
            if let Some(src_types) = self.borrowed_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &st in src_types {
                            if src_tids.contains(&st) {
                                self.collect_expr_prov(src, st, visited, out);
                            }
                        }
                    }
                }
            }
        }
        if let Some(srcs) = self.graph.await_of.get(&expr_id) {
            if let Some(futures) = self.future_output_rev.get(&tid) {
                for &src in srcs {
                    if let Some(src_tids) = self.expr_types.get(&src) {
                        for &ft in futures {
                            if src_tids.contains(&ft) {
                                self.collect_expr_prov(src, ft, visited, out);
                            }
                        }
                    }
                }
            }
            for &src in srcs {
                if let Some(bodies) = self.async_bodies.get(&src) {
                    for &body in bodies {
                        if self
                            .expr_types
                            .get(&body)
                            .is_some_and(|ts| ts.contains(&tid))
                        {
                            self.collect_expr_prov(body, tid, visited, out);
                        }
                    }
                }
            }
        }
        if let Some(sub_cands) = self.call_resolves.get(&expr_id) {
            for &sub_idx in sub_cands {
                if self.method_ret_tids[sub_idx] == Some(tid) {
                    out.merge(&self.methods[sub_idx].self_prov);
                    out.merge(&self.methods[sub_idx].ret_prov);
                    if let Some(&sub_recv) = self.graph.call_recv.get(&expr_id) {
                        self.collect_expr_prov(
                            sub_recv,
                            self.method_owner_tids[sub_idx],
                            visited,
                            out,
                        );
                    }
                }
            }
        }
    }
}

/// Run the fourteen deterministic weakly-acyclic Avalanche method-resolution rules
/// once over a revision's already-parsed Rust ASTs, resolving every receiver,
/// alias, field, constructor, and free-function identity through `resolver`
/// and returning exact causal provenance for every derived candidate.
pub(crate) fn resolve_methods(
    parsed_files: &[(&str, &Parsed)],
    resolver: &mut Resolver<'_>,
) -> Result<MethodResolution> {
    // Pass 1a: resolve non-cyclic type aliases to fixpoint (bounded depth 8) so
    // chained and wrapped aliases (`type OptA = Option<A>; type RefOptA<'a> = &'a OptA;`,
    // `type MyPair = (MyInner, u8);`) resolve structurally with exact `demote_borrowed()`
    // and exact provenance without ever dropping `&` on an unresolved alias target.
    let mut aliases: HashMap<String, AliasEntry> = HashMap::new();
    for _ in 0..8 {
        let mut next_aliases: HashMap<String, AliasEntry> = HashMap::new();
        for &(path, parsed) in parsed_files {
            let mut ac = AliasCollector {
                path,
                module: Vec::new(),
                resolver,
                prev_aliases: &aliases,
                next_aliases: &mut next_aliases,
            };
            ac.visit_file(&parsed.file);
        }
        let changed = next_aliases.len() != aliases.len()
            || next_aliases
                .iter()
                .any(|(k, v)| aliases.get(k).map(|old| &old.ty) != Some(&v.ty));
        aliases = next_aliases;
        if !changed {
            break;
        }
    }

    // Pass 1b: declarations (struct fields, tuple-struct markers, free-fn return types, impl methods).
    let mut fields: HashMap<(String, String), Vec<(TypeRef, Prov)>> = HashMap::new();
    let mut tuple_structs: HashSet<String> = HashSet::new();
    let mut unit_structs: HashSet<String> = HashSet::new();
    let mut methods: Vec<MethodDef> = Vec::new();
    let mut sites = BTreeMap::new();
    let mut fn_rets: HashMap<String, (TypeRef, Prov)> = HashMap::new();

    for &(path, parsed) in parsed_files {
        let mut dc = DeclCollector {
            sites: &mut sites,
            path,
            offset: parsed.line_offset,
            module: Vec::new(),
            aliases: &aliases,
            resolver,
            fields: HashMap::new(),
            tuple_structs: HashSet::new(),
            unit_structs: HashSet::new(),
            methods: Vec::new(),
            fn_rets: HashMap::new(),
        };
        dc.visit_file(&parsed.file);
        for (k, v) in dc.fields {
            fields.entry(k).or_default().extend(v);
        }
        tuple_structs.extend(dc.tuple_structs);
        unit_structs.extend(dc.unit_structs);
        methods.extend(dc.methods);
        fn_rets.extend(dc.fn_rets);
    }

    // Sort method definitions deterministically by (path, site, declared).
    methods.sort_by(|a, b| {
        a.path
            .cmp(&b.path)
            .then_with(|| a.site.start.line.cmp(&b.site.start.line))
            .then_with(|| a.site.start.column.cmp(&b.site.start.column))
            .then_with(|| a.declared.cmp(&b.declared))
    });

    let mut type_intern = Interner::default();
    let mut name_intern = Interner::default();
    let mut facts = TribleSet::new();
    let mut field_provs: HashMap<(Id, Id, Id), Prov> = HashMap::new();

    // Seed unambiguous struct field types (keyed by canonical struct key).
    for ((struct_key, fname), entries) in &fields {
        let mut uniq_types: Vec<&TypeRef> = entries.iter().map(|(tr, _)| tr).collect();
        uniq_types.dedup();
        if uniq_types.len() == 1 {
            let sid = type_intern.intern(struct_key);
            let fid = *ufoid();
            let fn_id = name_intern.intern(fname);
            let ft_id = register_type_ref(
                &mut facts,
                &mut type_intern,
                &mut name_intern,
                &mut field_provs,
                uniq_types[0],
            );
            insert_edge(&mut facts, sid, ATTR_HAS_FIELD, fid);
            insert_edge(&mut facts, fid, ATTR_FIELD_NAME, fn_id);
            insert_edge(&mut facts, fid, ATTR_FIELD_TYPE, ft_id);
            let mut merged_prov = Prov::default();
            for (_, p) in entries {
                merged_prov.merge(p);
            }
            field_provs.insert((sid, fn_id, ft_id), merged_prov);
        }
    }

    // Seed impl methods keyed by canonical receiver type identity (`m.owner_key`)
    // AND exact `(call_kind, method_name, arg_arity)` directly in R5 so wrong-arity
    // calls and non-self associated fns never fire R5 or R6!
    let mut method_idx_by_eval: HashMap<Id, usize> = HashMap::with_capacity(methods.len());
    let mut method_owner_tids: Vec<Id> = Vec::with_capacity(methods.len());
    let mut method_ret_tids: Vec<Option<Id>> = Vec::with_capacity(methods.len());
    for (idx, m) in methods.iter().enumerate() {
        method_idx_by_eval.insert(m.eval_id, idx);
        let tid = type_intern.intern(&m.owner_key);
        method_owner_tids.push(tid);
        let sig_key = if m.has_self {
            format!("dot:{}/{}", m.method_name, m.arg_arity)
        } else {
            format!("assoc:{}/{}", m.method_name, m.arg_arity)
        };
        let mn_id = name_intern.intern(&sig_key);
        insert_edge(&mut facts, m.eval_id, ATTR_METHOD_ON, tid);
        insert_edge(&mut facts, m.eval_id, ATTR_METHOD_NAME, mn_id);
        let rtid = if let Some(tr) = &m.ret_type {
            let rt_id = register_type_ref(
                &mut facts,
                &mut type_intern,
                &mut name_intern,
                &mut field_provs,
                tr,
            );
            insert_edge(&mut facts, m.eval_id, ATTR_METHOD_RET, rt_id);
            Some(rt_id)
        } else {
            None
        };
        method_ret_tids.push(rtid);
    }

    // Pass 2: walk bodies once on the already-parsed ASTs.
    let mut graph = ExprGraph::default();
    let mut call_records: Vec<CallSiteRecord> = Vec::new();
    for &(path, parsed) in parsed_files {
        let mut be = BodyExtractor {
            path,
            offset: parsed.line_offset,
            module: Vec::new(),
            aliases: &aliases,
            fn_rets: &fn_rets,
            tuple_structs: &tuple_structs,
            unit_structs: &unit_structs,
            resolver,
            type_intern: &mut type_intern,
            name_intern: &mut name_intern,
            field_provs: &mut field_provs,
            facts: &mut facts,
            graph: &mut graph,
            calls: &mut call_records,
            scopes: vec![HashMap::new()],
            type_scope: TypeScope::default(),
            shadowed_macros: HashSet::new(),
            local_fn_shadows: HashSet::new(),
        };
        be.visit_file(&parsed.file);
    }

    // Every concrete struct/enum/union type (non-`@` interned key, including
    // `self` / `eval_struct` seeds interned outside `register_type_ref`) is
    // transparent across `&expr`. All `@`-prefixed wrappers (`Option`, `Result`,
    // `Collection`, `Tuple`, `Future`) emit their exact `ATTR_BORROWED_TYPE`
    // edges structurally inside `register_type_ref`.
    for (key, &tid) in &type_intern.by_str {
        if !key.starts_with('@') {
            insert_edge(&mut facts, tid, ATTR_BORROWED_TYPE, tid);
        }
    }

    // Analyze & execute the 14 positive Avalanche rules to quiescence.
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

    // Collect derived `call_id -> {method_idx}`, `expr_id -> {tid}`, and wrapper maps.
    let mut resolved_map: BTreeMap<Id, BTreeSet<usize>> = BTreeMap::new();
    let mut expr_types: HashMap<Id, HashSet<Id>> = HashMap::new();
    let mut inner_ok_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut match_ok_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut inner_elem_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut result_to_option_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut option_to_result_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut owned_options: HashSet<Id> = HashSet::new();
    let mut owned_results: HashSet<Id> = HashSet::new();
    let mut usize_types: HashSet<Id> = HashSet::new();
    let mut range_types: HashSet<Id> = HashSet::new();
    let mut std_map_key_types: HashSet<Id> = HashSet::new();
    let mut scalar_index_elem_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut slice_index_type_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut map_index_val_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut borrowed_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut future_output_rev: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut async_bodies: HashMap<Id, HashSet<Id>> = HashMap::new();
    for trible in derived.iter() {
        let a = *trible.a();
        let Ok(obj) = trible.v::<inlineencodings::GenId>().try_from_inline::<Id>() else {
            continue;
        };
        if a == ATTR_RESOLVES_TO {
            if let Some(&m_idx) = method_idx_by_eval.get(&obj) {
                resolved_map.entry(*trible.e()).or_default().insert(m_idx);
            }
        } else if a == ATTR_EXPR_TYPE {
            expr_types.entry(*trible.e()).or_default().insert(obj);
        } else if a == ATTR_INNER_OK_TYPE {
            inner_ok_rev.entry(obj).or_default().push(*trible.e());
        } else if a == ATTR_MATCH_OK_TYPE {
            match_ok_rev.entry(obj).or_default().push(*trible.e());
        } else if a == ATTR_INNER_ELEM_TYPE {
            inner_elem_rev.entry(obj).or_default().push(*trible.e());
        } else if a == ATTR_RESULT_TO_OPTION {
            result_to_option_rev
                .entry(obj)
                .or_default()
                .push(*trible.e());
        } else if a == ATTR_OPTION_TO_RESULT {
            option_to_result_rev
                .entry(obj)
                .or_default()
                .push(*trible.e());
        } else if a == ATTR_IS_OWNED_OPTION {
            owned_options.insert(*trible.e());
        } else if a == ATTR_IS_OWNED_RESULT {
            owned_results.insert(*trible.e());
        } else if a == ATTR_IS_USIZE {
            usize_types.insert(*trible.e());
        } else if a == ATTR_IS_RANGE {
            range_types.insert(*trible.e());
        } else if a == ATTR_IS_STD_MAP_KEY {
            std_map_key_types.insert(*trible.e());
        } else if a == ATTR_SCALAR_INDEX_ELEM {
            scalar_index_elem_rev
                .entry(obj)
                .or_default()
                .push(*trible.e());
        } else if a == ATTR_SLICE_INDEX_TYPE {
            slice_index_type_rev
                .entry(obj)
                .or_default()
                .push(*trible.e());
        } else if a == ATTR_MAP_INDEX_VAL {
            map_index_val_rev.entry(obj).or_default().push(*trible.e());
        } else if a == ATTR_BORROWED_TYPE {
            borrowed_rev.entry(obj).or_default().push(*trible.e());
        } else if a == ATTR_FUTURE_OUTPUT_TYPE {
            future_output_rev.entry(obj).or_default().push(*trible.e());
        } else if a == ATTR_ASYNC_BODY {
            async_bodies.entry(*trible.e()).or_default().insert(obj);
        }
    }

    let walk_ctx = ProvWalkCtx {
        graph: &graph,
        expr_types: &expr_types,
        inner_ok_rev: &inner_ok_rev,
        match_ok_rev: &match_ok_rev,
        inner_elem_rev: &inner_elem_rev,
        result_to_option_rev: &result_to_option_rev,
        option_to_result_rev: &option_to_result_rev,
        owned_options: &owned_options,
        owned_results: &owned_results,
        usize_types: &usize_types,
        range_types: &range_types,
        std_map_key_types: &std_map_key_types,
        scalar_index_elem_rev: &scalar_index_elem_rev,
        slice_index_type_rev: &slice_index_type_rev,
        map_index_val_rev: &map_index_val_rev,
        borrowed_rev: &borrowed_rev,
        future_output_rev: &future_output_rev,
        async_bodies: &async_bodies,
        field_provs: &field_provs,
        call_resolves: &resolved_map,
        methods: &methods,
        method_owner_tids: &method_owner_tids,
        method_ret_tids: &method_ret_tids,
    };

    let mut calls = Vec::with_capacity(call_records.len());
    for rec in call_records {
        let mut candidates = Vec::new();
        if let Some(cands) = resolved_map.get(&rec.call_id) {
            for &m_idx in cands {
                let mut prov = Prov::default();
                prov.merge(&methods[m_idx].self_prov);
                let mut visited = HashSet::new();
                walk_ctx.collect_expr_prov(
                    rec.recv_id,
                    method_owner_tids[m_idx],
                    &mut visited,
                    &mut prov,
                );
                prov.normalize_for_caller(&rec.path);
                candidates.push(MethodCandidate {
                    def_idx: m_idx,
                    prov,
                });
            }
        }
        calls.push(MethodCallResolution {
            path: rec.path,
            method_name: rec.method_name,
            site: rec.site,
            candidates,
        });
    }

    Ok(MethodResolution {
        sites,
        defs: methods,
        calls,
        verdict: analysis.termination,
        firings: advance.firings.len(),
    })
}
