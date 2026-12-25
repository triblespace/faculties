//! The binding producer: one scan's files in, occurrence and binding
//! fragments out. Runs at ingest, inside the same commit as the units.
//!
//! Like [`super::resolve`] and [`crate::code::extract`], nothing here names a
//! pile or a collection: it reads the scan's files from memory and hands each
//! fragment to the caller's `stage`.
//!
//! What is stored, and why that much:
//!
//! - An OCCURRENCE (core `{unit, source_range}`) for every spelling that names
//!   a declaration of this revision (an item, a module or an enum variant) or
//!   that a renaming import (`use a::b as c`) introduces, with its role and
//!   spelling. A spelling no declaration has (`Vec`, `Ok`,
//!   a dependency's type) cannot be a reference to anything here, so it is
//!   not stored and a question at it says so.
//! - A binding that read nothing but its own file (locals, methods, macro
//!   tokens, items of the same module) is annotated on the occurrence itself:
//!   true in every revision holding those bytes, stored once.
//! - Any other binding is a [`KIND_BINDING`] whose core names the name facts
//!   (`{path, module, name} -> outcome`, declared by the units whose bytes
//!   make them true) and path existences it relied on. An edit that changes
//!   none of them re-derives the same entity and nothing grows; a changed
//!   import elsewhere mints a new one only revisions holding it satisfy.
//! - Items bind to a [`KIND_DECLARATION`] keyed by path, module and name, not
//!   by the declaring file's bytes, so editing that file's bodies leaves every
//!   caller's binding alone.
//! - A coverage mark `{scan, resolver}`, staged last: a reader trusts an
//!   absence of bindings only in a scan that carries it.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::Result;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::prelude::*;

use super::methods::resolve_methods;
use super::resolve::{Binding, Dep, Occurrence, Parsed, Resolver, Role, Site, Sources};
use crate::code::{self, SpanValue, TextHandle};
use crate::schemas::code::{
    attrs, Language, KIND_BINDING, KIND_COMPILER_BINDING, KIND_DECLARATION, KIND_EXTERNAL_ITEM,
    KIND_NAME_FACT, KIND_OCCURRENCE, KIND_RESOLUTION, RESOLVER_RUSTC_V1, RESOLVER_RUSTC_V1_LAW,
    RESOLVER_RUSTC_V1_NAME, RESOLVER_RUST_NAV_V1, RESOLVER_RUST_NAV_V1_LAW,
    RESOLVER_RUST_NAV_V1_NAME, RESOLVER_RUST_NAV_V2, RESOLVER_RUST_NAV_V2_LAW,
    RESOLVER_RUST_NAV_V2_NAME,
};

/// One scan's files, by repo-relative path, as ingest holds them.
struct ScanFiles<'a> {
    files: HashMap<&'a str, &'a [u8]>,
}

impl Sources for ScanFiles<'_> {
    fn source(&mut self, path: &str) -> Option<String> {
        let bytes = self.files.get(path)?;
        String::from_utf8(bytes.to_vec()).ok()
    }

    fn exists(&mut self, path: &str) -> bool {
        self.files.contains_key(path)
    }
}

/// What one resolution pass did.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct BindingReport {
    pub files: usize,
    pub unparsed: usize,
    pub occurrences: usize,
    /// Occurrences this scan answers (resolved fresh or reused).
    pub stored: usize,
    /// Freshly resolved bindings that depended on other files.
    pub environmental: usize,
    /// Occurrences the resolver ran for in this pass.
    pub fresh: usize,
    /// Own-file answers of unchanged units, taken as stored.
    pub reused_own: usize,
    /// Stored cross-file bindings whose every relied fact and path still
    /// holds in this scan, taken as stored.
    pub reused_bindings: usize,
    /// Relied name facts whose declaring file changed, evaluated on the new
    /// text: (held, did not hold or could not be checked).
    pub facts_rechecked: (usize, usize),
    /// Walking every Rust file of the scan for its occurrences.
    pub parse: Duration,
    /// Deciding reuse and resolving the rest.
    pub resolve: Duration,
    /// Method calls resolved to a unique syntactic candidate under `rust-nav-v2`.
    pub methods_resolved: usize,
    /// Method calls with competing in-revision candidates under `rust-nav-v2`.
    pub methods_ambiguous: usize,
}

/// What earlier ingests stored, as a binding producer may consult it: the
/// catalogue's facts and the texts their handles name. A reader that cannot
/// produce a text returns `None`, and whatever needed it is resolved afresh.
pub trait Recall {
    type Facts: TriblePattern;
    fn facts(&self) -> &Self::Facts;
    fn text(&self, handle: TextHandle) -> Option<String>;
}

/// No earlier ingests: resolve everything.
pub struct Fresh;

impl Recall for Fresh {
    type Facts = TribleSet;
    fn facts(&self) -> &TribleSet {
        static EMPTY: std::sync::OnceLock<TribleSet> = std::sync::OnceLock::new();
        EMPTY.get_or_init(TribleSet::new)
    }
    fn text(&self, _: TextHandle) -> Option<String> {
        None
    }
}

/// Whether some scan resolved by this law held `unit`: only then are the
/// answers stored on the unit's occurrences evidence about its bytes.
fn unit_resolved<P: TriblePattern + ?Sized>(facts: &P, unit: Id) -> bool {
    find!(
        mark: Id,
        pattern!(facts, [
            { ?mark @
                metadata::tag: &KIND_RESOLUTION,
                attrs::scan: _?scan,
                attrs::resolver: &RESOLVER_RUST_NAV_V1 },
            { _?scan @ attrs::holds: unit },
        ])
    )
    .next()
    .is_some()
}

fn fact_rows<P: TriblePattern + ?Sized>(
    facts: &P,
    fact: Id,
) -> Vec<(TextHandle, TextHandle, TextHandle, TextHandle)> {
    find!(
        (path: TextHandle, module: TextHandle, name: TextHandle, outcome: TextHandle),
        pattern!(facts, [{ fact @
            metadata::tag: &KIND_NAME_FACT,
            attrs::path: ?path,
            attrs::module: ?module,
            attrs::mentions: ?name,
            attrs::outcome: ?outcome,
        }])
    )
    .collect()
}

fn unit_declares<P: TriblePattern + ?Sized>(facts: &P, unit: Id, fact: Id) -> bool {
    find!((), pattern!(facts, [{ unit @ attrs::declares: fact }]))
        .next()
        .is_some()
}

/// Whether a relied fact holds in the new scan, and what staging it needs.
#[derive(Clone)]
enum FactCheck {
    /// Declared by the unit this scan holds at its path, already stored.
    Stored,
    /// The new text at its path states it; stage `{unit declares fact}`.
    Rechecked { unit: Id, fragment: Fragment },
    /// Does not hold, or could not be checked: resolve afresh.
    Fails,
}

/// A stored range: `(line, column, end line, end column)`, columns 0-based as
/// the catalogue's placements store them.
pub fn range_of(site: &Site) -> SpanValue {
    (
        site.start.line,
        site.start.column.saturating_sub(1),
        site.end.line,
        site.end.column.saturating_sub(1),
    )
        .to_inline()
}

/// The occurrence entity's core.
pub fn occurrence_core(unit: Id, range: SpanValue) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_OCCURRENCE,
        attrs::unit: &unit,
        attrs::source_range: range,
    }
}

/// A declaration's place, independent of its file's bytes.
pub fn declaration_core(path: TextHandle, module: TextHandle, declared: TextHandle) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_DECLARATION,
        attrs::path: path,
        attrs::module: module,
        attrs::mentions: declared,
    }
}

/// What one file says under one name in one of its modules.
pub fn name_fact_core(
    path: TextHandle,
    module: TextHandle,
    name: TextHandle,
    outcome: TextHandle,
) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_NAME_FACT,
        attrs::path: path,
        attrs::module: module,
        attrs::mentions: name,
        attrs::outcome: outcome,
    }
}

/// The coverage mark's core.
pub fn resolution_core(scan: Id) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_RESOLUTION,
        attrs::scan: &scan,
        attrs::resolver: &RESOLVER_RUST_NAV_V1,
    }
}

/// The resolution law, published like the extraction law.
pub fn law_fragment() -> Fragment {
    let mut fragment = Fragment::empty();
    let law = fragment.put::<blobencodings::UTF8String, _>(RESOLVER_RUST_NAV_V1_LAW.to_owned());
    let name = fragment.put::<blobencodings::UTF8String, _>(RESOLVER_RUST_NAV_V1_NAME.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&RESOLVER_RUST_NAV_V1) @
        metadata::name: name,
        metadata::description: law,
    };
    fragment
}

/// The v2 method-resolution coverage mark's core.
pub fn resolution_v2_core(scan: Id) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_RESOLUTION,
        attrs::scan: &scan,
        attrs::resolver: &RESOLVER_RUST_NAV_V2,
    }
}

/// The v2 method-resolution law, published beside v1.
pub fn law_v2_fragment() -> Fragment {
    let mut fragment = Fragment::empty();
    let law = fragment.put::<blobencodings::UTF8String, _>(RESOLVER_RUST_NAV_V2_LAW.to_owned());
    let name = fragment.put::<blobencodings::UTF8String, _>(RESOLVER_RUST_NAV_V2_NAME.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&RESOLVER_RUST_NAV_V2) @
        metadata::name: name,
        metadata::description: law,
    };
    fragment
}

/// The compiler-backed resolution coverage mark's core.
pub fn resolution_rustc_core(scan: Id) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_RESOLUTION,
        attrs::scan: &scan,
        attrs::resolver: &RESOLVER_RUSTC_V1,
    }
}

/// The compiler-backed resolution law, published beside syntactic laws.
pub fn law_rustc_fragment() -> Fragment {
    let mut fragment = Fragment::empty();
    let law = fragment.put::<blobencodings::UTF8String, _>(RESOLVER_RUSTC_V1_LAW.to_owned());
    let name = fragment.put::<blobencodings::UTF8String, _>(RESOLVER_RUSTC_V1_NAME.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&RESOLVER_RUSTC_V1) @
        metadata::name: name,
        metadata::description: law,
    };
    fragment
}

/// The core of a scan-scoped compiler binding for one occurrence.
pub fn compiler_binding_core(scan: Id, occurrence: Id) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_COMPILER_BINDING,
        attrs::scan: &scan,
        attrs::resolver: &RESOLVER_RUSTC_V1,
        attrs::occurrence: &occurrence,
    }
}

/// The core of a compiler-resolved external crate item.
pub fn external_item_core(crate_name: TextHandle, qualified: TextHandle) -> Fragment {
    entity! { _ @
        metadata::tag: &KIND_EXTERNAL_ITEM,
        attrs::crate_name: crate_name,
        attrs::qualified: qualified,
    }
}

/// One call or reference site resolved by the Rust compiler inside a unit.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CompilerSite {
    pub unit: Id,
    /// `(start_line, start_col, end_line, end_col)`, 1-based lines and 0-based
    /// character columns, matching [`SpanValue`].
    pub range: (u64, u64, u64, u64),
    /// Role spelling such as `"method"`, `"call"`, `"path"`, or `"definition"`.
    pub role: String,
    /// Spelled identifier text at `range`, e.g. `"play"`.
    pub spelling: String,
}

/// One local definition site resolved to by the Rust compiler inside a unit.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CompilerTarget {
    pub unit: Id,
    /// `(start_line, start_col, end_line, end_col)`, 1-based lines and 0-based
    /// character columns, matching [`SpanValue`].
    pub range: (u64, u64, u64, u64),
    /// Declaration kind such as `"method"`, `"fn"`, `"struct"`, `"enum"`,
    /// `"trait"`, `"const"`, `"static"`, `"type"`, `"variant"`.
    pub kind: String,
    /// Short identifier name matching catalogue declarations, e.g. `"play"`.
    pub name: String,
    /// Compiler qualified definition path, e.g. `"provider::Alpha::play"`.
    pub qualified: Option<String>,
}

/// One compiler-checked binding from a site to a local target definition.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CompilerResolution {
    pub site: CompilerSite,
    pub target: CompilerTarget,
}

/// One compiler-resolved external crate target outside the scan.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CompilerExternalTarget {
    /// Canonical external crate name (`tcx.crate_name`), independent of
    /// `--extern` or `use ... as ...` aliases.
    pub crate_name: String,
    /// Compiler qualified definition path (e.g. `serde_json::from_str`).
    pub qualified: String,
    /// Declaration kind such as `"fn"`, `"method"`, `"struct"`, `"trait"`, `"mod"`.
    pub kind: String,
}

/// One compiler-checked binding from an in-scan site to an external crate item.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct CompilerExternalResolution {
    pub site: CompilerSite,
    pub target: CompilerExternalTarget,
}

/// Stage compiler-backed resolution facts (local bindings only) for one scan.
///
/// Purely additive and idempotent: every occurrence keeps its `{unit, range}`
/// core so it joins seamlessly with syntactic `rust-nav-v1`/`v2` occurrences,
/// while every binding is keyed on `{scan, RESOLVER_RUSTC_V1, occurrence}` so
/// identical caller bytes across two revisions never collide.
pub fn stage_compiler_bindings(
    scan: Id,
    resolutions: &[CompilerResolution],
    stage: impl FnMut(Fragment) -> Result<()>,
) -> Result<usize> {
    stage_compiler_facts(scan, &[], resolutions, &[], stage)
}

/// Stage complete compiler-backed facts for one scan: unit coverage marks on
/// `KIND_RESOLUTION`, in-revision local/workspace target bindings, and
/// external-crate bindings (`KIND_EXTERNAL_ITEM` + `attrs::binds_external`).
///
/// Purely additive and idempotent. Returns the total count of deduplicated
/// local + external resolutions staged.
pub fn stage_compiler_facts(
    scan: Id,
    covered_units: &[Id],
    resolutions: &[CompilerResolution],
    external_resolutions: &[CompilerExternalResolution],
    mut stage: impl FnMut(Fragment) -> Result<()>,
) -> Result<usize> {
    let put_text = |fragment: &mut Fragment, s: &str| -> TextHandle {
        fragment.put::<blobencodings::UTF8String, _>(s.to_owned())
    };
    let mut unique: Vec<CompilerResolution> = resolutions.to_vec();
    unique.sort();
    unique.dedup();

    let mut target_ids: HashMap<(Id, (u64, u64, u64, u64)), Id> = HashMap::new();
    let mut target_frag = Fragment::empty();
    for res in &unique {
        let key = (res.target.unit, res.target.range);
        if target_ids.contains_key(&key) {
            continue;
        }
        let range: SpanValue = res.target.range.to_inline();
        let core = occurrence_core(res.target.unit, range);
        let target_id = core.root().expect("target occurrence core has one root");
        target_frag += core;
        let role_str = if res.target.kind == "method" {
            "method_definition"
        } else {
            "definition"
        };
        let role_h = put_text(&mut target_frag, role_str);
        let name_h = put_text(&mut target_frag, &res.target.name);
        let kind_h = put_text(&mut target_frag, &res.target.kind);
        target_frag += entity! { ExclusiveId::force_ref(&target_id) @
            attrs::role: role_h,
            attrs::mentions: name_h,
            attrs::kind: kind_h,
            metadata::name: name_h,
        };
        let self_core = compiler_binding_core(scan, target_id);
        let self_bind = self_core
            .root()
            .expect("self compiler binding core has one root");
        target_frag += self_core;
        let qualified_h = res
            .target
            .qualified
            .as_deref()
            .map(|q| put_text(&mut target_frag, q));
        target_frag += entity! { ExclusiveId::force_ref(&self_bind) @
            attrs::binds: &target_id,
            attrs::outcome?: qualified_h,
        };
        target_ids.insert(key, target_id);
    }
    if !target_frag.facts().is_empty() {
        stage(target_frag)?;
    }

    let mut bind_frag = Fragment::empty();
    for res in &unique {
        let target_id = target_ids[&(res.target.unit, res.target.range)];
        let range: SpanValue = res.site.range.to_inline();
        let occ_core = occurrence_core(res.site.unit, range);
        let occ_id = occ_core.root().expect("site occurrence core has one root");
        bind_frag += occ_core;
        let role_h = put_text(&mut bind_frag, &res.site.role);
        let spell_h = put_text(&mut bind_frag, &res.site.spelling);
        bind_frag += entity! { ExclusiveId::force_ref(&occ_id) @
            attrs::role: role_h,
            attrs::mentions: spell_h,
        };
        let b_core = compiler_binding_core(scan, occ_id);
        let b_id = b_core.root().expect("compiler binding core has one root");
        bind_frag += b_core;
        let qualified_h = res
            .target
            .qualified
            .as_deref()
            .map(|q| put_text(&mut bind_frag, q));
        bind_frag += entity! { ExclusiveId::force_ref(&b_id) @
            attrs::binds: &target_id,
            attrs::outcome?: qualified_h,
        };
    }
    if !bind_frag.facts().is_empty() {
        stage(bind_frag)?;
    }

    let mut unique_ext: Vec<CompilerExternalResolution> = external_resolutions.to_vec();
    unique_ext.sort();
    unique_ext.dedup();

    let mut ext_ids: HashMap<(String, String), Id> = HashMap::new();
    let mut ext_frag = Fragment::empty();
    for res in &unique_ext {
        let key = (res.target.crate_name.clone(), res.target.qualified.clone());
        let ext_id = if let Some(&id) = ext_ids.get(&key) {
            id
        } else {
            let crate_h = put_text(&mut ext_frag, &res.target.crate_name);
            let qual_h = put_text(&mut ext_frag, &res.target.qualified);
            let core = external_item_core(crate_h, qual_h);
            let id = core.root().expect("external item core has one root");
            ext_frag += core;
            if !res.target.kind.is_empty() {
                let kind_h = put_text(&mut ext_frag, &res.target.kind);
                ext_frag += entity! { ExclusiveId::force_ref(&id) @
                    attrs::kind: kind_h,
                };
            }
            ext_ids.insert(key, id);
            id
        };
        let range: SpanValue = res.site.range.to_inline();
        let occ_core = occurrence_core(res.site.unit, range);
        let occ_id = occ_core.root().expect("external site occurrence core has one root");
        ext_frag += occ_core;
        let role_h = put_text(&mut ext_frag, &res.site.role);
        let spell_h = put_text(&mut ext_frag, &res.site.spelling);
        ext_frag += entity! { ExclusiveId::force_ref(&occ_id) @
            attrs::role: role_h,
            attrs::mentions: spell_h,
        };
        let b_core = compiler_binding_core(scan, occ_id);
        let b_id = b_core.root().expect("external compiler binding core has one root");
        ext_frag += b_core;
        ext_frag += entity! { ExclusiveId::force_ref(&b_id) @
            attrs::binds_external: &ext_id,
        };
    }
    if !ext_frag.facts().is_empty() {
        stage(ext_frag)?;
    }

    let mut mark = law_rustc_fragment();
    let res_core = resolution_rustc_core(scan);
    let res_id = res_core.root().expect("rustc resolution core has one root");
    mark += res_core;
    if !covered_units.is_empty() {
        let mut unique_units: Vec<Id> = covered_units.to_vec();
        unique_units.sort();
        unique_units.dedup();
        mark += entity! { ExclusiveId::force_ref(&res_id) @
            attrs::holds*: unique_units.iter(),
        };
    }
    stage(mark)?;
    Ok(unique.len() + unique_ext.len())
}

/// Resolve every stored-worthy occurrence of one scan and stage it.
///
/// `sources` are the scan's `(path, bytes)` exactly as ingest catalogued them,
/// and `units` the unit each path is catalogued under, as ingest found or
/// staged it. Those ids are taken as given, never rebuilt from the bytes: a
/// unit stored under any id is the same evidence.
///
/// `recall` is what earlier ingests stored. An occurrence of a unit that a
/// scan resolved by this law already held is answered from it when the
/// evidence is complete, and resolved afresh otherwise. The stored occurrence
/// is the one row at this unit and range, found by those facts; none, or
/// several, mean the resolver runs.
///
/// - an answer annotated on the occurrence itself read nothing but these
///   bytes, so it holds as stored;
/// - a stored [`KIND_BINDING`] holds when every path it needed present is
///   here, none it needed absent is, and every name fact it relied on is
///   either declared by the unit now at that path or, evaluated on that
///   unit's new text, has the stored outcome. Exactly one such binding is
///   taken; none, several, or a text that cannot be read means the resolver
///   runs. A fact that held on changed text gets its `declares` staged, so
///   readers find the binding satisfied exactly as a fresh resolution would
///   have left it.
///
/// Pass [`Fresh`] to resolve everything.
pub fn stage_scan<R: Recall>(
    scan: Id,
    sources: &[(String, Vec<u8>)],
    units: &HashMap<String, Id>,
    recall: &R,
    mut stage: impl FnMut(Fragment) -> Result<()>,
) -> Result<BindingReport> {
    if let Some((path, _)) = sources.iter().find(|(path, _)| {
        Language::of_path(path) == Some(Language::Rust) && !units.contains_key(path)
    }) {
        anyhow::bail!("no catalogued unit was given for {path}");
    }
    // Paths by text handle: relied facts and paths name them by handle, so
    // whether this scan holds one needs no text read.
    let by_handle: HashMap<[u8; 32], &str> = sources
        .iter()
        .map(|(path, _)| (code::text_handle(path).raw, path.as_str()))
        .collect();
    let mut files = ScanFiles {
        files: sources
            .iter()
            .map(|(path, bytes)| (path.as_str(), bytes.as_slice()))
            .collect(),
    };
    let rust: Vec<&str> = sources
        .iter()
        .map(|(path, _)| path.as_str())
        .filter(|path| Language::of_path(path) == Some(Language::Rust))
        .collect();

    let mut report = BindingReport::default();
    let started = Instant::now();
    let mut resolver = Resolver::new(&mut files);
    let mut per_file: Vec<(&str, Vec<Occurrence>)> = Vec::new();
    let mut declared: BTreeSet<String> = BTreeSet::new();
    for path in rust {
        report.files += 1;
        let Some(occurrences) = resolver.occurrences(path) else {
            report.unparsed += 1;
            continue;
        };
        for occurrence in &occurrences {
            if matches!(occurrence.role, Role::Definition | Role::Variant) {
                declared.insert(occurrence.spelling().to_owned());
            }
            // `use a::helper as twice`: `twice` is a new name for something,
            // and its uses are references to whatever it binds.
            if let Some(alias) = &occurrence.binds {
                if Some(alias) != occurrence.segments.last() {
                    declared.insert(alias.clone());
                }
            }
        }
        report.occurrences += occurrences.len();
        per_file.push((path, occurrences));
    }
    report.parse = started.elapsed();
    let started = Instant::now();

    let facts = recall.facts();
    let resolved_units: HashSet<Id> = per_file
        .iter()
        .map(|(path, _)| units[*path])
        .filter(|unit| unit_resolved(facts, *unit))
        .collect();
    let mut checks: HashMap<Id, FactCheck> = HashMap::new();
    let mut texts: HashMap<[u8; 32], Option<String>> = HashMap::new();

    // Three kinds of fragment, because the writer keeps a whole fragment once
    // any one of its facts is new: a file's occurrences and own-file answers
    // (new only when that file changed), its bindings that relied on other
    // files (new only when one of those bindings changed), and per declaring
    // unit the name facts its bytes make true (new only for a changed unit).
    // One fragment per file holding all three re-staged every relying file's
    // bindings when a comment changed src/lib.rs: 21 MB for 2,200 new facts.
    let text = |fragment: &mut Fragment, value: &str| -> TextHandle {
        fragment.put::<blobencodings::UTF8String, _>(value.to_owned())
    };
    let mut declarations: HashMap<Id, Fragment> = HashMap::new();
    for (path, occurrences) in per_file {
        let unit = units[path];
        let known = resolved_units.contains(&unit);
        let mut local = Fragment::empty();
        let mut environment = Fragment::empty();
        for occurrence in occurrences
            .iter()
            .filter(|o| declared.contains(o.spelling()))
        {
            report.stored += 1;
            let range = range_of(&occurrence.site);

            // The occurrence an earlier scan stored at this site, found by
            // what it says rather than by an id rebuilt from its core: one row
            // is evidence, and none or several mean the resolver runs.
            let stored: BTreeSet<Id> = if known {
                find!(
                    occ: Id,
                    pattern!(facts, [{ ?occ @
                        metadata::tag: &KIND_OCCURRENCE,
                        attrs::unit: unit,
                        attrs::source_range: range,
                    }])
                )
                .collect()
            } else {
                BTreeSet::new()
            };
            if let (1, Some(&occ)) = (stored.len(), stored.first()) {
                if !super::direct_targets(facts, occ).is_empty()
                    || !super::direct_reasons(facts, occ).is_empty()
                {
                    report.reused_own += 1;
                    continue;
                }
                let mut satisfied: Vec<Vec<(Id, Fragment)>> = Vec::new();
                for binding in super::bindings_of(facts, occ) {
                    // Never let v1 reuse treat a scan-scoped resolver-tagged binding
                    // (such as `rust-nav-v2`, whose relies/present/absent are empty)
                    // as a satisfied v1 environmental binding.
                    if !super::binding_resolvers(facts, binding).is_empty() {
                        continue;
                    }
                    if super::direct_targets(facts, binding).is_empty()
                        && super::direct_reasons(facts, binding).is_empty()
                    {
                        continue;
                    }
                    if !super::present_of(facts, binding)
                        .iter()
                        .all(|path| by_handle.contains_key(&path.raw))
                        || super::absent_of(facts, binding)
                            .iter()
                            .any(|path| by_handle.contains_key(&path.raw))
                    {
                        continue;
                    }
                    let mut staging = Vec::new();
                    let mut holds = true;
                    for fact in super::relied(facts, binding) {
                        let check = match checks.get(&fact) {
                            Some(check) => check.clone(),
                            None => {
                                let check = check_fact(
                                    facts,
                                    recall,
                                    &mut texts,
                                    &mut resolver,
                                    &units,
                                    &by_handle,
                                    fact,
                                );
                                match &check {
                                    FactCheck::Stored => {}
                                    FactCheck::Rechecked { .. } => report.facts_rechecked.0 += 1,
                                    FactCheck::Fails => report.facts_rechecked.1 += 1,
                                }
                                checks.insert(fact, check.clone());
                                check
                            }
                        };
                        match check {
                            FactCheck::Stored => {}
                            FactCheck::Rechecked { unit, fragment } => {
                                staging.push((unit, fragment))
                            }
                            FactCheck::Fails => {
                                holds = false;
                                break;
                            }
                        }
                    }
                    if holds {
                        satisfied.push(staging);
                    }
                }
                if satisfied.len() == 1 {
                    for (declaring, fragment) in satisfied.pop().expect("one") {
                        *declarations
                            .entry(declaring)
                            .or_insert_with(Fragment::empty) += fragment;
                    }
                    report.reused_bindings += 1;
                    continue;
                }
            }

            report.fresh += 1;
            let core = occurrence_core(unit, range);
            let occ = core.root().expect("occurrence core has one root");
            let (binding, deps) = resolver.resolve_scoped(occurrence);
            local += core.clone();
            let role = text(&mut local, occurrence.role.name());
            let spelling = text(&mut local, occurrence.spelling());
            local += entity! { ExclusiveId::force_ref(&occ) @
                attrs::role: role,
                attrs::mentions: spelling,
            };

            // The answer: a declaration, a local's binding site, or a reason,
            // with its closure, added to whichever fragment holds the answer.
            let mut answer = Fragment::empty();
            let (target, reason) = match &binding {
                Binding::Item { target, .. } => {
                    let path = text(&mut answer, &target.file);
                    let module = text(&mut answer, &target.module);
                    let declared = text(&mut answer, &target.declared);
                    let core = declaration_core(path, module, declared);
                    let id = core.root().expect("declaration core has one root");
                    answer += core;
                    let kind = text(&mut answer, target.kind);
                    let name = text(&mut answer, &target.name);
                    answer += entity! { ExclusiveId::force_ref(&id) @
                        attrs::kind: kind,
                        metadata::name: name,
                    };
                    (Some(id), None)
                }
                Binding::Local { site } => {
                    let core = occurrence_core(unit, range_of(site));
                    let id = core.root().expect("occurrence core has one root");
                    answer += core;
                    let kind = text(&mut answer, "local");
                    answer += entity! { ExclusiveId::force_ref(&id) @ attrs::kind: kind };
                    (Some(id), None)
                }
                Binding::Unresolved { reason, .. } => {
                    (None, Some(text(&mut answer, reason.name())))
                }
            };

            if deps.is_empty() {
                local += answer;
                local += entity! { ExclusiveId::force_ref(&occ) @
                    attrs::binds?: target.as_ref(),
                    attrs::unresolved?: reason,
                };
                continue;
            }
            report.environmental += 1;
            environment += answer;
            environment += core;
            let mut relies: Vec<Id> = Vec::new();
            let mut present: Vec<TextHandle> = Vec::new();
            let mut absent: Vec<TextHandle> = Vec::new();
            for dep in &deps {
                match dep {
                    Dep::Name {
                        path,
                        module,
                        name,
                        outcome,
                    } => {
                        let mut fact_fragment = Fragment::empty();
                        let path_handle = text(&mut fact_fragment, path);
                        let module = text(&mut fact_fragment, module);
                        let name = text(&mut fact_fragment, name);
                        let outcome = text(&mut fact_fragment, outcome);
                        let core = name_fact_core(path_handle, module, name, outcome);
                        let fact = core.root().expect("name fact core has one root");
                        fact_fragment += core;
                        if let Some(declaring) = units.get(path.as_str()) {
                            let declares = declarations
                                .entry(*declaring)
                                .or_insert_with(Fragment::empty);
                            *declares += fact_fragment.clone();
                            *declares += entity! { ExclusiveId::force_ref(declaring) @ attrs::declares: &fact };
                        }
                        environment += fact_fragment;
                        relies.push(fact);
                    }
                    Dep::Present(path) => present.push(text(&mut environment, path)),
                    Dep::Absent(path) => absent.push(text(&mut environment, path)),
                }
            }
            let core = entity! { _ @
                metadata::tag: &KIND_BINDING,
                attrs::occurrence: &occ,
                attrs::relies*: relies.iter(),
                attrs::present*: present,
                attrs::absent*: absent,
            };
            let id = core.root().expect("binding core has one root");
            environment += core;
            environment += entity! { ExclusiveId::force_ref(&id) @
                attrs::binds?: target.as_ref(),
                attrs::unresolved?: reason,
            };
        }
        stage(local)?;
        stage(environment)?;
    }
    for (_, declares) in declarations {
        stage(declares)?;
    }

    // ── rust-nav-v2: additive Avalanche method-call resolution ────────────
    // Reuses the exact `syn::File` parses already memoised in `resolver`
    // (zero second parse pass), completely independent of v1's `declared`
    // filter and `reused_own`/`reused_bindings` shortcuts.
    let mut parsed_holders: Vec<(&str, std::rc::Rc<Parsed>)> = Vec::new();
    for (path, _) in sources {
        if Language::of_path(path) != Some(Language::Rust) {
            continue;
        }
        if let Some(parsed) = resolver.parsed_file(path) {
            parsed_holders.push((path.as_str(), parsed));
        }
    }
    let parsed_refs: Vec<(&str, &Parsed)> = parsed_holders
        .iter()
        .map(|(p, rc)| (*p, rc.as_ref()))
        .collect();
    let method_res = resolve_methods(&parsed_refs, &mut resolver)?;

    // Stage method definitions per file using the defining occurrence
    // (`unit + range`) as identity (pure own-file facts only — zero
    // environment-dependent owner names stamped onto a shared unit, and
    // same-file `impl a::T` / `impl b::T` methods never collide).
    let mut method_decl_ids = HashMap::new();
    let mut method_defs_by_file: BTreeMap<&str, Fragment> = BTreeMap::new();
    for (site, name) in &method_res.sites {
        let Some(&unit) = units.get(site.path.as_str()) else {
            continue;
        };
        let frag = method_defs_by_file
            .entry(site.path.as_str())
            .or_insert_with(Fragment::empty);
        let range = range_of(site);
        let occ_core = occurrence_core(unit, range);
        let occ_id = occ_core
            .root()
            .expect("method def occurrence core has one root");
        *frag += occ_core;
        let role_h = text(frag, "method_definition");
        let spell_h = text(frag, name);
        let kind_h = text(frag, "method");
        *frag += entity! { ExclusiveId::force_ref(&occ_id) @
            attrs::role: role_h,
            attrs::mentions: spell_h,
            attrs::kind: kind_h,
            metadata::name: spell_h,
            attrs::binds: &occ_id,
        };
        method_decl_ids.insert(site, occ_id);
    }
    for (_, frag) in method_defs_by_file {
        if !frag.facts().is_empty() {
            stage(frag)?;
        }
    }

    // Stage method-call occurrences (role + mentions ONLY — never stamping v1's
    // `attrs::unresolved: "method"` onto the occurrence entity from v2!) and
    // monotone dependency-keyed `rust-nav-v2` positive candidate bindings per
    // caller file (zero `attrs::scan` in the binding core!). Unchanged files
    // re-derive the exact same entity IDs so incremental ingests grow only for
    // files whose dependencies actually changed.
    let mut method_calls_by_file: BTreeMap<&str, Fragment> = BTreeMap::new();
    let mut v2_declarations: BTreeMap<Id, Fragment> = BTreeMap::new();
    for call in &method_res.calls {
        let Some(&unit) = units.get(call.path.as_str()) else {
            continue;
        };
        let frag = method_calls_by_file
            .entry(call.path.as_str())
            .or_insert_with(Fragment::empty);
        let range = range_of(&call.site);
        let occ_core = occurrence_core(unit, range);
        let occ_id = occ_core
            .root()
            .expect("method call occurrence core has one root");
        *frag += occ_core;
        let role_h = text(frag, Role::Method.name());
        let spell_h = text(frag, &call.method_name);
        *frag += entity! { ExclusiveId::force_ref(&occ_id) @
            attrs::role: role_h,
            attrs::mentions: spell_h,
        };

        let mut distinct_targets: BTreeSet<Id> = BTreeSet::new();
        for cand in &call.candidates {
            let Some(&target_decl) = method_decl_ids.get(&method_res.defs[cand.def_idx].site)
            else {
                continue;
            };
            let mut relied_units: Vec<Id> = Vec::with_capacity(cand.prov.units.len());
            let mut missing_unit = false;
            for dep_path in &cand.prov.units {
                if let Some(&dep_unit) = units.get(dep_path.as_str()) {
                    relied_units.push(dep_unit);
                } else {
                    missing_unit = true;
                    break;
                }
            }
            if missing_unit {
                continue;
            }
            let mut relies: Vec<Id> = Vec::new();
            let mut present: Vec<TextHandle> = Vec::new();
            let mut absent: Vec<TextHandle> = Vec::new();
            for dep in &cand.prov.deps {
                match dep {
                    Dep::Name {
                        path,
                        module,
                        name,
                        outcome,
                    } => {
                        let mut fact_fragment = Fragment::empty();
                        let path_handle = text(&mut fact_fragment, path);
                        let module = text(&mut fact_fragment, module);
                        let name = text(&mut fact_fragment, name);
                        let outcome = text(&mut fact_fragment, outcome);
                        let core = name_fact_core(path_handle, module, name, outcome);
                        let fact = core.root().expect("name fact core has one root");
                        fact_fragment += core;
                        if let Some(declaring) = units.get(path.as_str()) {
                            let declares = v2_declarations
                                .entry(*declaring)
                                .or_insert_with(Fragment::empty);
                            *declares += fact_fragment.clone();
                            *declares += entity! { ExclusiveId::force_ref(declaring) @
                                attrs::declares: &fact,
                            };
                        }
                        *frag += fact_fragment;
                        relies.push(fact);
                    }
                    Dep::Present(path) => present.push(text(frag, path)),
                    Dep::Absent(path) => absent.push(text(frag, path)),
                }
            }
            *frag += entity! { _ @
                metadata::tag: &KIND_BINDING,
                attrs::occurrence: &occ_id,
                attrs::resolver: &RESOLVER_RUST_NAV_V2,
                attrs::binds: &target_decl,
                attrs::relies_unit*: relied_units.iter(),
                attrs::relies*: relies.iter(),
                attrs::present*: present,
                attrs::absent*: absent,
            };
            distinct_targets.insert(target_decl);
        }
        match distinct_targets.len() {
            0 => {}
            1 => report.methods_resolved += 1,
            _ => report.methods_ambiguous += 1,
        }
    }
    for (_, frag) in method_calls_by_file {
        if !frag.facts().is_empty() {
            stage(frag)?;
        }
    }
    for (_, declares) in v2_declarations {
        if !declares.facts().is_empty() {
            stage(declares)?;
        }
    }

    report.resolve = started.elapsed();

    let mut mark = law_fragment();
    mark += resolution_core(scan);
    mark += law_v2_fragment();
    mark += resolution_v2_core(scan);
    stage(mark)?;
    Ok(report)
}

/// Whether one relied name fact holds in the new scan. See [`stage_scan`].
fn check_fact<R: Recall>(
    facts: &R::Facts,
    recall: &R,
    texts: &mut HashMap<[u8; 32], Option<String>>,
    resolver: &mut Resolver<'_>,
    units: &HashMap<String, Id>,
    by_handle: &HashMap<[u8; 32], &str>,
    fact: Id,
) -> FactCheck {
    let rows = fact_rows(facts, fact);
    let [(path_handle, module, name, outcome)] = rows.as_slice() else {
        return FactCheck::Fails;
    };
    // Only a unit at that path can declare it; without one it does not hold.
    let Some(path) = by_handle.get(&path_handle.raw).copied() else {
        return FactCheck::Fails;
    };
    let Some(&unit) = units.get(path) else {
        return FactCheck::Fails;
    };
    if unit_declares(facts, unit, fact) {
        return FactCheck::Stored;
    }
    let mut read = |handle: &TextHandle| -> Option<String> {
        texts
            .entry(handle.raw)
            .or_insert_with(|| recall.text(*handle))
            .clone()
    };
    let (Some(module), Some(name), Some(outcome)) = (read(module), read(name), read(outcome))
    else {
        return FactCheck::Fails;
    };
    if resolver.name_fact(path, &module, &name) != outcome {
        return FactCheck::Fails;
    }
    // The fact and its texts are already catalogued; what this scan adds is
    // only that the unit now at its path says it. The fact's id is taken as
    // stored, never rebuilt from its texts to be compared.
    let fragment = entity! { ExclusiveId::force_ref(&unit) @ attrs::declares: &fact };
    FactCheck::Rechecked { unit, fragment }
}
