//! Go to definition and find references, over stored binding relations.
//!
//! Ingest resolves each scan's Rust once ([`store::stage_scan`], with the
//! rules [`resolve`] documents) and stores occurrences and what they bind to.
//! A question here then only QUERIES those relations, in one selected
//! revision (`--repo`, `--at`):
//!
//! - definition: the stored occurrence whose range holds the position, then
//!   its `binds` (or `unresolved`), either annotated on the occurrence itself
//!   when the binding read nothing but its own file, or on the one
//!   `KIND_BINDING` whose recorded environment (units read, paths present,
//!   paths absent) the selected scan satisfies;
//! - references: the same `binds` relation, inverted, restricted the same way.
//!
//! Nothing here parses a file or runs the resolver; [`resolve::resolutions`]
//! is the per-thread counter the tests read to prove it. A scan that carries no
//! coverage mark for the resolution law is refused by name rather than
//! answered as "no bindings".

pub mod methods;
pub mod render;
pub mod resolve;
pub mod store;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
#[cfg(feature = "widgets")]
use triblespace::prelude::blobencodings::RawBytes;
use triblespace::core::query::TriblePattern;
use triblespace::prelude::*;

#[cfg(feature = "widgets")]
use super::operations::all_scans;
use super::operations::{
    read_facts, read_notes, select_scans, Code, CodeReader, Filter, ScanSummary, Texts,
};
use crate::code::{self, SpanValue, TextHandle};
use crate::schemas::code::{
    attrs, KIND_BINDING, KIND_COMPILER_BINDING, KIND_DECLARATION, KIND_EXTERNAL_ITEM,
    KIND_OCCURRENCE, KIND_RESOLUTION, RESOLVER_RUSTC_V1, RESOLVER_RUSTC_V1_NAME,
    RESOLVER_RUST_NAV_V1, RESOLVER_RUST_NAV_V1_NAME, RESOLVER_RUST_NAV_V2,
};
use crate::storage::FactArchive;
use resolve::{Pos, Site};

/// What every answer here rests on, said the same way everywhere.
pub const EVIDENCE: &str = "stored syntactic Rust bindings (rust-nav-v1: module items, use/alias/re-export, crate/self/super, file-path module tree, local scopes), resolved at ingest; not compiler-checked: no macro expansion, cfg, trait or method dispatch";

/// Evidence string when the scan also carries additive `rust-nav-v2` Avalanche
/// method-call bindings.
pub const EVIDENCE_V2: &str = "stored syntactic Rust bindings (rust-nav-v1 + rust-nav-v2: additive 6-rule Avalanche syntactic method-call candidates within this revision), resolved at ingest; not compiler-checked: no macro expansion, cfg, trait-bound generic inference, or external impls";

/// Evidence string when the scan carries compiler-checked `rustc-v1` bindings
/// (possibly alongside syntactic `rust-nav-v1`/`v2` bindings for uncovered items).
pub const EVIDENCE_RUSTC: &str = "stored compiler-checked Rust bindings (rustc-v1: type-checked method calls, associated items, and local paths in this revision; syntactic fallback where uncompiled)";

/// A position in a file of the selected revision. Line and column are
/// 1-based; the column counts characters, as rustc's diagnostics do.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Selection {
    pub path: String,
    pub line: u64,
    pub column: u64,
}

impl Selection {
    /// `path:line:col`, the way an editor or a compiler diagnostic prints it.
    pub fn parse(raw: &str) -> Result<Self> {
        let mut parts = raw.rsplitn(3, ':');
        let (Some(column), Some(line), Some(path)) = (parts.next(), parts.next(), parts.next())
        else {
            bail!("expected PATH:LINE:COLUMN (1-based), got {raw:?}");
        };
        let line: u64 = line
            .parse()
            .map_err(|_| anyhow::anyhow!("line {line:?} is not a number"))?;
        let column: u64 = column
            .parse()
            .map_err(|_| anyhow::anyhow!("column {column:?} is not a number"))?;
        if line == 0 || column == 0 || path.is_empty() {
            bail!("expected PATH:LINE:COLUMN with 1-based line and column, got {raw:?}");
        }
        Ok(Self {
            path: path.to_owned(),
            line,
            column,
        })
    }
}

/// A stored occurrence, as a reader sees it.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct Spot {
    pub site: Site,
    pub role: String,
    pub spelling: String,
    pub id: Id,
}

/// The declaration a binding arrives at.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Declaration {
    pub id: Id,
    pub site: Site,
    /// `fn`, `struct`, `mod`, `variant`, …, or `local`.
    pub kind: String,
    pub name: Option<String>,
}

/// What one occurrence binds to in the selected revision.
/// A compiler-resolved target belonging to an external crate outside the scan.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ExternalTarget {
    pub crate_name: String,
    pub qualified: String,
    pub kind: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Bound {
    Declaration(Declaration),
    External(ExternalTarget),
    Unresolved(String),
}

/// One applicable stored answer, and the evidence it carries.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Answer {
    pub bound: Bound,
    /// The binding entity, when the answer depended on other files or a scan-scoped law.
    pub binding: Option<Id>,
    /// The explicit resolver law tagged on the binding (e.g. [`RESOLVER_RUST_NAV_V2`]), if any.
    pub resolver: Option<Id>,
    /// The name facts it relied on (`path module::name = outcome`), and the
    /// paths it needed present or absent.
    pub reads: Vec<String>,
    pub present: Vec<String>,
    pub absent: Vec<String>,
}

/// The catalogue's own record of a declaration: the placement holding it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Catalogued {
    pub item: Id,
    pub line: u64,
    pub end_line: u64,
    pub kind: Option<String>,
}

/// The answer to "what is this?".
#[derive(Clone, Debug)]
pub struct Definition {
    pub scan: ScanSummary,
    pub selection: Selection,
    /// The stored occurrence at the selection, if one is.
    pub spot: Option<Spot>,
    /// When none is: the stored occurrences on that line.
    pub on_line: Vec<(u64, String)>,
    /// Exactly one, unless the store holds conflicting answers (shown, not
    /// chosen between) or none for this revision.
    pub answers: Vec<Answer>,
    pub catalogued: Option<Catalogued>,
    /// Whether this scan carries a [`RESOLVER_RUST_NAV_V2`] coverage mark.
    pub v2_covered: bool,
    /// Whether this scan carries a [`RESOLVER_RUSTC_V1`] coverage mark.
    pub rustc_covered: bool,
    pub notes: Vec<String>,
}

impl Definition {
    pub fn declaration(&self) -> Option<&Declaration> {
        let mut iter = self.answers.iter();
        let Answer {
            bound: Bound::Declaration(first),
            ..
        } = iter.next()?
        else {
            return None;
        };
        if iter.all(|answer| matches!(&answer.bound, Bound::Declaration(other) if other == first)) {
            Some(first)
        } else {
            None
        }
    }
}

/// One occurrence that binds to the declaration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reference {
    pub spot: Spot,
    /// The innermost catalogued declaration holding it: `kind name`.
    pub within: Option<String>,
}

/// The answer to "what refers to this?".
#[derive(Clone, Debug)]
pub struct References {
    pub definition: Definition,
    pub references: Vec<Reference>,
    /// Stored occurrences with the same spelling that bind elsewhere:
    /// (where, what declaration).
    pub elsewhere: Vec<(Site, String)>,
    /// Same spelling, not bound to a declaration, by reason (local, method,
    /// macro, glob, …).
    pub unbound: Vec<(String, Vec<Site>)>,
    pub spellings: BTreeSet<String>,
    pub units_in_scan: usize,
}

// ── relations, one find! each ───────────────────────────────────────────

fn covered<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> bool {
    find!(
        mark: Id,
        pattern!(facts, [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUST_NAV_V1,
        }])
    )
    .next()
    .is_some()
}

fn covered_v2<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> bool {
    find!(
        mark: Id,
        pattern!(facts, [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUST_NAV_V2,
        }])
    )
    .next()
    .is_some()
}

pub(crate) fn covered_rustc<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> bool {
    find!(
        mark: Id,
        pattern!(facts, [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUSTC_V1,
        }])
    )
    .next()
    .is_some()
}

/// Every unit explicitly attested as compiled by `RESOLVER_RUSTC_V1` on `scan`.
pub(crate) fn covered_rustc_units<P: TriblePattern + ?Sized>(facts: &P, scan: Id) -> BTreeSet<Id> {
    find!(
        unit: Id,
        pattern!(facts, [{ _?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUSTC_V1,
            attrs::holds: ?unit,
        }])
    )
    .collect()
}

fn direct_external_targets<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> Vec<Id> {
    find!(
        ext: Id,
        pattern!(facts, [{ binding @ attrs::binds_external: ?ext }])
    )
    .collect()
}

fn external_item_rows<P: TriblePattern + ?Sized>(
    facts: &P,
    ext: Id,
) -> Vec<(TextHandle, TextHandle)> {
    find!(
        (crate_name: TextHandle, qualified: TextHandle),
        pattern!(facts, [{ ext @
            metadata::tag: &KIND_EXTERNAL_ITEM,
            attrs::crate_name: ?crate_name,
            attrs::qualified: ?qualified,
        }])
    )
    .collect()
}

fn external_item_kinds<P: TriblePattern + ?Sized>(facts: &P, ext: Id) -> Vec<TextHandle> {
    find!(
        kind: TextHandle,
        pattern!(facts, [{ ext @ attrs::kind: ?kind }])
    )
    .collect()
}

fn compiler_bindings_of<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    occurrence: Id,
) -> Vec<Id> {
    find!(
        binding: Id,
        pattern!(facts, [{ ?binding @
            metadata::tag: &KIND_COMPILER_BINDING,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUSTC_V1,
            attrs::occurrence: occurrence,
        }])
    )
    .collect()
}

fn compiler_references<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    target: Id,
) -> Vec<Id> {
    find!(
        occurrence: Id,
        pattern!(facts, [{ _?binding @
            metadata::tag: &KIND_COMPILER_BINDING,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUSTC_V1,
            attrs::binds: target,
            attrs::occurrence: ?occurrence,
        }])
    )
    .collect()
}

fn binding_outcomes<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> Vec<TextHandle> {
    find!(outcome: TextHandle, pattern!(facts, [{ binding @ attrs::outcome: ?outcome }])).collect()
}

fn has_any_compiler_binding<P: TriblePattern + ?Sized>(facts: &P, occurrence: Id) -> bool {
    find!(
        binding: Id,
        pattern!(facts, [{ ?binding @
            metadata::tag: &KIND_COMPILER_BINDING,
            attrs::occurrence: occurrence,
        }])
    )
    .next()
    .is_some()
}

pub(crate) fn binding_resolvers<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> Vec<Id> {
    find!(resolver: Id, pattern!(facts, [{ binding @ attrs::resolver: ?resolver }])).collect()
}

fn relied_units<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> BTreeSet<Id> {
    find!(unit: Id, pattern!(facts, [{ binding @ attrs::relies_unit: ?unit }])).collect()
}

fn relied_units_held<P: TriblePattern + ?Sized>(facts: &P, binding: Id, scan: Id) -> BTreeSet<Id> {
    find!(
        unit: Id,
        pattern!(facts, [
            { binding @ attrs::relies_unit: ?unit },
            { scan @ attrs::holds: ?unit },
        ])
    )
    .collect()
}

fn scan_holds_unit<P: TriblePattern + ?Sized>(facts: &P, scan: Id, unit: Id) -> bool {
    find!((), pattern!(facts, [{ scan @ attrs::holds: unit }]))
        .next()
        .is_some()
}

fn units_at_path<P: TriblePattern + ?Sized>(facts: &P, scan: Id, path: TextHandle) -> Vec<Id> {
    find!(
        unit: Id,
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?unit @ attrs::path: path },
        ])
    )
    .collect()
}

fn occurrences_in_unit<P: TriblePattern + ?Sized>(
    facts: &P,
    unit: Id,
) -> Vec<(Id, SpanValue, TextHandle)> {
    find!(
        (occurrence: Id, range: SpanValue, spelling: TextHandle),
        pattern!(facts, [{ ?occurrence @
            metadata::tag: &KIND_OCCURRENCE,
            attrs::unit: unit,
            attrs::source_range: ?range,
            attrs::mentions: ?spelling,
        }])
    )
    .collect()
}

fn occurrence_annotations<P: TriblePattern + ?Sized>(
    facts: &P,
    occurrence: Id,
) -> Vec<(TextHandle, TextHandle)> {
    find!(
        (role: TextHandle, spelling: TextHandle),
        pattern!(facts, [{ occurrence @ attrs::role: ?role, attrs::mentions: ?spelling }])
    )
    .collect()
}

fn located<P: TriblePattern + ?Sized>(facts: &P, entity: Id) -> Vec<(Id, SpanValue)> {
    find!(
        (unit: Id, range: SpanValue),
        pattern!(facts, [{ entity @ attrs::unit: ?unit, attrs::source_range: ?range }])
    )
    .collect()
}

fn direct_targets<P: TriblePattern + ?Sized>(facts: &P, entity: Id) -> Vec<Id> {
    find!(target: Id, pattern!(facts, [{ entity @ attrs::binds: ?target }])).collect()
}

fn direct_reasons<P: TriblePattern + ?Sized>(facts: &P, entity: Id) -> Vec<TextHandle> {
    find!(
        reason: TextHandle,
        pattern!(facts, [{ entity @ attrs::unresolved: ?reason }])
    )
    .collect()
}

fn has_role<P: TriblePattern + ?Sized>(facts: &P, occurrence: Id, role: TextHandle) -> bool {
    find!((), pattern!(facts, [{ occurrence @ attrs::role: role }]))
        .next()
        .is_some()
}

/// Whether `occurrence` belongs exclusively to `rust-nav-v2` or `rustc-v1`
/// and must stay hidden on a `v1`-only scan that shares the same unit bytes.
fn hidden_on_v1_scan<P: TriblePattern + ?Sized>(facts: &P, occurrence: Id) -> bool {
    if has_role(facts, occurrence, code::text_handle("method_definition")) {
        return true;
    }
    if has_role(facts, occurrence, code::text_handle("method"))
        && direct_reasons(facts, occurrence).is_empty()
        && direct_targets(facts, occurrence).is_empty()
    {
        return true;
    }
    direct_reasons(facts, occurrence).is_empty()
        && direct_targets(facts, occurrence).is_empty()
        && !bindings_of(facts, occurrence)
            .into_iter()
            .any(|b| binding_resolvers(facts, b).is_empty())
        && has_any_compiler_binding(facts, occurrence)
}

fn bindings_of<P: TriblePattern + ?Sized>(facts: &P, occurrence: Id) -> Vec<Id> {
    find!(
        binding: Id,
        pattern!(facts, [{ ?binding @
            metadata::tag: &KIND_BINDING,
            attrs::occurrence: occurrence,
        }])
    )
    .collect()
}

fn relied_facts<P: TriblePattern + ?Sized>(
    facts: &P,
    binding: Id,
) -> Vec<(TextHandle, TextHandle, TextHandle, TextHandle)> {
    find!(
        (path: TextHandle, module: TextHandle, name: TextHandle, outcome: TextHandle),
        pattern!(facts, [
            { binding @ attrs::relies: _?fact },
            { _?fact @
                attrs::path: ?path,
                attrs::module: ?module,
                attrs::mentions: ?name,
                attrs::outcome: ?outcome },
        ])
    )
    .collect()
}

fn relied<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> BTreeSet<Id> {
    find!(fact: Id, pattern!(facts, [{ binding @ attrs::relies: ?fact }])).collect()
}

/// Relied-on name facts that a unit of this scan declares.
fn relied_held<P: TriblePattern + ?Sized>(facts: &P, binding: Id, scan: Id) -> BTreeSet<Id> {
    find!(
        fact: Id,
        pattern!(facts, [
            { binding @ attrs::relies: ?fact },
            { scan @ attrs::holds: _?unit },
            { _?unit @ attrs::declares: ?fact },
        ])
    )
    .collect()
}

fn tags<P: TriblePattern + ?Sized>(facts: &P, entity: Id) -> Vec<Id> {
    find!(tag: Id, pattern!(facts, [{ entity @ metadata::tag: ?tag }])).collect()
}

fn declaration_place<P: TriblePattern + ?Sized>(
    facts: &P,
    declaration: Id,
) -> Vec<(TextHandle, TextHandle)> {
    find!(
        (path: TextHandle, declared: TextHandle),
        pattern!(facts, [{ declaration @ attrs::path: ?path, attrs::mentions: ?declared }])
    )
    .collect()
}

/// Definition or variant occurrences of a spelling in one unit.
fn declaring_occurrences<P: TriblePattern + ?Sized>(
    facts: &P,
    unit: Id,
    spelling: TextHandle,
    role: TextHandle,
) -> Vec<(Id, SpanValue)> {
    find!(
        (occurrence: Id, range: SpanValue),
        pattern!(facts, [{ ?occurrence @
            attrs::unit: unit,
            attrs::mentions: spelling,
            attrs::role: role,
            attrs::source_range: ?range,
        }])
    )
    .collect()
}

fn present_of<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> Vec<TextHandle> {
    find!(path: TextHandle, pattern!(facts, [{ binding @ attrs::present: ?path }])).collect()
}

fn absent_of<P: TriblePattern + ?Sized>(facts: &P, binding: Id) -> Vec<TextHandle> {
    find!(path: TextHandle, pattern!(facts, [{ binding @ attrs::absent: ?path }])).collect()
}

fn declaration_text<P: TriblePattern + ?Sized>(
    facts: &P,
    declaration: Id,
) -> (Vec<TextHandle>, Vec<TextHandle>) {
    let kinds = find!(
        kind: TextHandle,
        pattern!(facts, [{ declaration @ attrs::kind: ?kind }])
    )
    .collect();
    let names = find!(
        name: TextHandle,
        pattern!(facts, [{ declaration @ metadata::name: ?name }])
    )
    .collect();
    (kinds, names)
}

/// Occurrences in this scan that bind to `declaration` directly.
fn direct_references<P: TriblePattern + ?Sized>(facts: &P, scan: Id, declaration: Id) -> Vec<Id> {
    find!(
        occurrence: Id,
        pattern!(facts, [
            { scan @ attrs::holds: _?unit },
            { ?occurrence @ attrs::binds: declaration, attrs::unit: _?unit },
        ])
    )
    .collect()
}

/// Bindings to `declaration` whose occurrence this scan holds; each still has
/// to have its environment satisfied.
fn environmental_references<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    declaration: Id,
) -> Vec<(Id, Id)> {
    find!(
        (binding: Id, occurrence: Id),
        pattern!(facts, [
            { scan @ attrs::holds: _?unit },
            { ?binding @ attrs::binds: declaration, attrs::occurrence: ?occurrence },
            { ?occurrence @ attrs::unit: _?unit },
        ])
    )
    .collect()
}

/// Stored occurrences in this scan with one spelling.
fn spelled<P: TriblePattern + ?Sized>(facts: &P, scan: Id, spelling: TextHandle) -> Vec<Id> {
    find!(
        occurrence: Id,
        pattern!(facts, [
            { scan @ attrs::holds: _?unit },
            { ?occurrence @ attrs::mentions: spelling, attrs::unit: _?unit },
        ])
    )
    .collect()
}

fn placements_in_unit<P: TriblePattern + ?Sized>(facts: &P, unit: Id) -> Vec<(Id, SpanValue)> {
    find!(
        (item: Id, range: SpanValue),
        pattern!(facts, [{ _?placement @
            attrs::unit: unit,
            attrs::item: ?item,
            attrs::source_range: ?range,
        }])
    )
    .collect()
}

/// A stored range (0-based columns) as a 1-based [`Site`].
fn site_of(path: String, range: SpanValue) -> Site {
    let (line, column, end_line, end_column) = code::span_parts(range);
    Site {
        path,
        start: Pos {
            line,
            column: column + 1,
        },
        end: Pos {
            line: end_line,
            column: end_column + 1,
        },
    }
}

// ── assembling answers ──────────────────────────────────────────────────

/// Read-side helper over one frozen observation and one scan. Holds nothing
/// but the blob-text memo; every relation is asked of `facts` on the spot.
struct Reading<'a, 'r, R: BlobStoreGet = CodeReader> {
    facts: &'a FactArchive,
    texts: Texts<'r, R>,
    scan: Id,
}

impl<R: BlobStoreGet> Reading<'_, '_, R> {
    fn path_of(&mut self, unit: Id) -> Result<Option<String>> {
        match code::unit_location(self.facts, unit).into_iter().next() {
            Some((_, path)) => Ok(Some(self.texts.get(path)?)),
            None => Ok(None),
        }
    }

    fn site(&mut self, entity: Id) -> Result<Option<Site>> {
        let Some((unit, range)) = located(self.facts, entity).into_iter().next() else {
            return Ok(None);
        };
        Ok(self.path_of(unit)?.map(|path| site_of(path, range)))
    }

    fn spot(&mut self, occurrence: Id) -> Result<Option<Spot>> {
        let Some(site) = self.site(occurrence)? else {
            return Ok(None);
        };
        let Some((role, spelling)) = occurrence_annotations(self.facts, occurrence)
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        Ok(Some(Spot {
            site,
            role: self.texts.get(role)?,
            spelling: self.texts.get(spelling)?,
            id: occurrence,
        }))
    }

    fn first(&mut self, handles: Vec<TextHandle>) -> Result<Option<String>> {
        Ok(self.texts_of(handles)?.into_iter().next())
    }

    fn texts_of(&mut self, handles: Vec<TextHandle>) -> Result<Vec<String>> {
        let mut out = Vec::new();
        for handle in handles {
            out.push(self.texts.get(handle)?);
        }
        out.sort();
        Ok(out)
    }

    fn declaration(&mut self, id: Id) -> Result<Option<Declaration>> {
        let site = if tags(self.facts, id).contains(&KIND_DECLARATION) {
            self.declared_site(id)?
        } else {
            self.site(id)?
        };
        let Some(site) = site else {
            return Ok(None);
        };
        let (kinds, names) = declaration_text(self.facts, id);
        let kind = self.first(kinds)?.unwrap_or_else(|| "?".to_owned());
        let name = self.first(names)?;
        Ok(Some(Declaration {
            id,
            site,
            kind,
            name,
        }))
    }

    /// Where a declaration is in THIS revision: its definition (or variant)
    /// occurrence in the unit at its path that binds to it, or the file's
    /// start for a module itself.
    fn declared_site(&mut self, declaration: Id) -> Result<Option<Site>> {
        let Some((path, declared)) = declaration_place(self.facts, declaration)
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let path_text = self.texts.get(path)?;
        let Some(unit) = units_at_path(self.facts, self.scan, path)
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let declared_text = self.texts.get(declared)?;
        if declared_text.is_empty() {
            return Ok(Some(Site {
                path: path_text,
                start: Pos { line: 1, column: 1 },
                end: Pos { line: 1, column: 1 },
            }));
        }
        let (kinds, _) = declaration_text(self.facts, declaration);
        let is_method = self.first(kinds)?.as_deref() == Some("method");
        let (spelling, role) = if is_method {
            let bare = declared_text
                .rsplit_once("::")
                .map(|(_, method)| method)
                .unwrap_or(&declared_text);
            (bare.to_owned(), "method_definition")
        } else {
            match declared_text.rsplit_once("::") {
                Some((_, variant)) => (variant.to_owned(), "variant"),
                None => (declared_text.clone(), "definition"),
            }
        };
        for (occurrence, range) in declaring_occurrences(
            self.facts,
            unit,
            code::text_handle(&spelling),
            code::text_handle(role),
        ) {
            if self.binds_to(occurrence, declaration) {
                return Ok(Some(site_of(path_text, range)));
            }
        }
        Ok(None)
    }

    /// Distinct satisfied `rust-nav-v2` target declarations for `occurrence`
    /// in `self.scan` (counting distinct targets, not supporting proof count),
    /// mapped to one deterministic supporting binding ID per target.
    fn v2_satisfied_targets(&self, occurrence: Id) -> BTreeMap<Id, Id> {
        let mut targets: BTreeMap<Id, Id> = BTreeMap::new();
        if !covered_v2(self.facts, self.scan) {
            return targets;
        }
        let mut bindings = bindings_of(self.facts, occurrence);
        bindings.sort();
        for binding in bindings {
            let resolvers = binding_resolvers(self.facts, binding);
            if !resolvers.contains(&RESOLVER_RUST_NAV_V2) || !self.satisfied(binding) {
                continue;
            }
            for target in direct_targets(self.facts, binding) {
                targets.entry(target).or_insert(binding);
            }
        }
        targets
    }

    /// The unique satisfied `rust-nav-v2` target declaration for `occurrence`
    /// in `self.scan`, or `None` when zero or competing targets (`>= 2`) match.
    fn v2_unique_target(&self, occurrence: Id) -> Option<Id> {
        let targets = self.v2_satisfied_targets(occurrence);
        if targets.len() == 1 {
            targets.into_keys().next()
        } else {
            None
        }
    }

    /// Distinct compiler-resolved targets for `occurrence` in `self.scan`,
    /// mapped to one deterministic supporting binding ID per target.
    fn compiler_targets(&self, occurrence: Id) -> BTreeMap<Id, Id> {
        let mut targets: BTreeMap<Id, Id> = BTreeMap::new();
        if !covered_rustc(self.facts, self.scan) {
            return targets;
        }
        let mut bindings = compiler_bindings_of(self.facts, self.scan, occurrence);
        bindings.sort();
        for binding in bindings {
            for target in direct_targets(self.facts, binding) {
                targets.entry(target).or_insert(binding);
            }
        }
        targets
    }

    /// All compiler-backed answers for `occurrence` in `self.scan`.
    fn compiler_answers(&mut self, occurrence: Id) -> Result<Vec<Answer>> {
        if !covered_rustc(self.facts, self.scan) {
            return Ok(Vec::new());
        }
        let mut bindings = compiler_bindings_of(self.facts, self.scan, occurrence);
        bindings.sort();
        let mut out = Vec::new();
        let mut seen: BTreeSet<(Id, Option<String>)> = BTreeSet::new();
        let mut seen_ext: BTreeSet<ExternalTarget> = BTreeSet::new();
        for binding in bindings {
            let qualified = self.first(binding_outcomes(self.facts, binding))?;
            for target in direct_targets(self.facts, binding) {
                if !seen.insert((target, qualified.clone())) {
                    continue;
                }
                if let Some(mut declaration) = self.declaration(target)? {
                    if let Some(q) = &qualified {
                        declaration.name = Some(q.clone());
                    }
                    out.push(Answer {
                        bound: Bound::Declaration(declaration),
                        binding: Some(binding),
                        resolver: Some(RESOLVER_RUSTC_V1),
                        reads: Vec::new(),
                        present: Vec::new(),
                        absent: Vec::new(),
                    });
                }
            }
            let mut exts = direct_external_targets(self.facts, binding);
            exts.sort();
            exts.dedup();
            for ext in exts {
                let kind = self
                    .first(external_item_kinds(self.facts, ext))?
                    .unwrap_or_else(|| "item".to_owned());
                let mut rows = external_item_rows(self.facts, ext);
                rows.sort_by_key(|(c, q)| (c.raw, q.raw));
                for (crate_h, qual_h) in rows {
                    let target = ExternalTarget {
                        crate_name: self.texts.get(crate_h)?,
                        qualified: self.texts.get(qual_h)?,
                        kind: kind.clone(),
                    };
                    if seen_ext.insert(target.clone()) {
                        out.push(Answer {
                            bound: Bound::External(target),
                            binding: Some(binding),
                            resolver: Some(RESOLVER_RUSTC_V1),
                            reads: Vec::new(),
                            present: Vec::new(),
                            absent: Vec::new(),
                        });
                    }
                }
            }
            for reason in direct_reasons(self.facts, binding) {
                out.push(Answer {
                    bound: Bound::Unresolved(self.texts.get(reason)?),
                    binding: Some(binding),
                    resolver: Some(RESOLVER_RUSTC_V1),
                    reads: Vec::new(),
                    present: Vec::new(),
                    absent: Vec::new(),
                });
            }
        }
        Ok(out)
    }

    /// Whether an occurrence binds to `target` in this revision.
    fn binds_to(&self, occurrence: Id, target: Id) -> bool {
        if !covered_v2(self.facts, self.scan) && hidden_on_v1_scan(self.facts, occurrence) {
            return false;
        }
        if direct_targets(self.facts, occurrence).contains(&target) {
            return true;
        }
        if self.v2_unique_target(occurrence) == Some(target) {
            return true;
        }
        bindings_of(self.facts, occurrence)
            .into_iter()
            .any(|binding| {
                binding_resolvers(self.facts, binding).is_empty()
                    && direct_targets(self.facts, binding).contains(&target)
                    && self.satisfied(binding)
            })
    }

    fn paths_held(&self, paths: &[TextHandle]) -> usize {
        paths
            .iter()
            .filter(|path| !units_at_path(self.facts, self.scan, **path).is_empty())
            .count()
    }

    /// Whether the scan satisfies a binding.
    ///
    /// - `rust-nav-v2` monotone positive candidate bindings require
    ///   `RESOLVER_RUST_NAV_V2`, a matching `KIND_RESOLUTION` coverage mark on
    ///   `self.scan`, every relied unit (`attrs::relies_unit`) and target
    ///   defining unit to be held by `self.scan`, PLUS every relied name fact,
    ///   present path, and absent path to hold in `self.scan`.
    /// - Plain `rust-nav-v1` environmental bindings require every relied name
    ///   fact, present path, and absent path to hold in `self.scan`.
    fn satisfied(&self, binding: Id) -> bool {
        let resolvers = binding_resolvers(self.facts, binding);
        if !resolvers.is_empty() {
            if !resolvers.contains(&RESOLVER_RUST_NAV_V2) || !covered_v2(self.facts, self.scan) {
                return false;
            }
            let units = relied_units(self.facts, binding);
            if relied_units_held(self.facts, binding, self.scan) != units {
                return false;
            }
            for target in direct_targets(self.facts, binding) {
                let target_units: BTreeSet<Id> = located(self.facts, target)
                    .into_iter()
                    .map(|(u, _)| u)
                    .collect();
                if target_units.is_empty()
                    || !target_units
                        .iter()
                        .all(|&u| scan_holds_unit(self.facts, self.scan, u))
                {
                    return false;
                }
            }
        }
        if relied_held(self.facts, binding, self.scan) != relied(self.facts, binding) {
            return false;
        }
        let present = present_of(self.facts, binding);
        if self.paths_held(&present) != present.len() {
            return false;
        }
        self.paths_held(&absent_of(self.facts, binding)) == 0
    }

    fn outcome(&mut self, entity: Id, binding: Option<Id>) -> Result<Vec<Answer>> {
        let resolver = binding.and_then(|b| {
            let rs = binding_resolvers(self.facts, b);
            if rs.contains(&RESOLVER_RUST_NAV_V2) {
                Some(RESOLVER_RUST_NAV_V2)
            } else {
                rs.into_iter().next()
            }
        });
        let (reads, present, absent) = match binding {
            Some(binding) if resolver.is_none() => {
                let mut reads = Vec::new();
                for (path, module, name, outcome) in relied_facts(self.facts, binding) {
                    let module = self.texts.get(module)?;
                    reads.push(format!(
                        "{} {}{} = {}",
                        self.texts.get(path)?,
                        if module.is_empty() {
                            String::new()
                        } else {
                            format!("{module}::")
                        },
                        self.texts.get(name)?,
                        self.texts.get(outcome)?
                    ));
                }
                reads.sort();
                let present = self.texts_of(present_of(self.facts, binding))?;
                let absent = self.texts_of(absent_of(self.facts, binding))?;
                (reads, present, absent)
            }
            _ => (Vec::new(), Vec::new(), Vec::new()),
        };
        let mut bounds = Vec::new();
        for target in direct_targets(self.facts, entity) {
            if let Some(declaration) = self.declaration(target)? {
                bounds.push(Bound::Declaration(declaration));
            }
        }
        for reason in direct_reasons(self.facts, entity) {
            bounds.push(Bound::Unresolved(self.texts.get(reason)?));
        }
        Ok(bounds
            .into_iter()
            .map(|bound| Answer {
                bound,
                binding,
                resolver,
                reads: reads.clone(),
                present: present.clone(),
                absent: absent.clone(),
            })
            .collect())
    }

    /// Every stored answer for one occurrence that holds in this scan.
    ///
    /// When `rustc-v1` compiler evidence resolves an occurrence in this scan,
    /// those compiler-checked answers supersede syntactic `v1`/`v2` answers on
    /// that occurrence while preserving any disagreement between multiple
    /// compiler bindings honestly. Otherwise, when a satisfied `rust-nav-v2`
    /// binding supplies a method-call answer for this scan, `rust-nav-v1`'s
    /// generic own-file `Unresolved("method")` placeholder is superseded for
    /// this scan while staying intact on v1-only scans.
    fn answers(&mut self, occurrence: Id) -> Result<Vec<Answer>> {
        let v2_covered = covered_v2(self.facts, self.scan);
        let rustc_covered = covered_rustc(self.facts, self.scan);
        if !v2_covered && !rustc_covered && hidden_on_v1_scan(self.facts, occurrence) {
            return Ok(Vec::new());
        }
        if rustc_covered {
            let compiler = self.compiler_answers(occurrence)?;
            if compiler
                .iter()
                .any(|a| matches!(a.bound, Bound::Declaration(_) | Bound::External(_)))
            {
                return Ok(compiler);
            }
        }
        let mut direct = self.outcome(occurrence, None)?;
        let mut v1_bound = Vec::new();
        for binding in bindings_of(self.facts, occurrence) {
            if binding_resolvers(self.facts, binding).is_empty() && self.satisfied(binding) {
                v1_bound.extend(self.outcome(binding, Some(binding))?);
            }
        }
        let v2_targets = self.v2_satisfied_targets(occurrence);
        let mut v2_answers = Vec::new();
        match v2_targets.len() {
            0 => {}
            1 => {
                let (target_id, bind_id) = v2_targets.into_iter().next().expect("one v2 target");
                if let Some(declaration) = self.declaration(target_id)? {
                    v2_answers.push(Answer {
                        bound: Bound::Declaration(declaration),
                        binding: Some(bind_id),
                        resolver: Some(RESOLVER_RUST_NAV_V2),
                        reads: Vec::new(),
                        present: Vec::new(),
                        absent: Vec::new(),
                    });
                }
            }
            _ => {
                v2_answers.push(Answer {
                    bound: Bound::Unresolved("method-ambiguous".to_owned()),
                    binding: None,
                    resolver: Some(RESOLVER_RUST_NAV_V2),
                    reads: Vec::new(),
                    present: Vec::new(),
                    absent: Vec::new(),
                });
            }
        }
        if !v2_answers.is_empty() {
            direct.retain(|a| !matches!(&a.bound, Bound::Unresolved(r) if r == "method"));
        }
        direct.extend(v1_bound);
        direct.extend(v2_answers);
        // Under `rust-nav-v2`, `k == 0` method calls carry only `role: "method"`
        // on the occurrence (no v1 unresolved annotation stamped by v2, and no
        // v2 candidate written). Surface that absence honestly as `method`.
        if direct.is_empty() && v2_covered {
            let is_method = occurrence_annotations(self.facts, occurrence)
                .into_iter()
                .any(|(role, _)| self.texts.get(role).ok().as_deref() == Some("method"));
            if is_method {
                direct.push(Answer {
                    bound: Bound::Unresolved("method".to_owned()),
                    binding: None,
                    resolver: Some(RESOLVER_RUST_NAV_V2),
                    reads: Vec::new(),
                    present: Vec::new(),
                    absent: Vec::new(),
                });
            }
        }
        Ok(direct)
    }

    /// The innermost catalogue placement holding a site, as `kind name`.
    fn within(&mut self, site: &Site) -> Result<Option<String>> {
        let Some(unit) = units_at_path(self.facts, self.scan, code::text_handle(&site.path))
            .into_iter()
            .next()
        else {
            return Ok(None);
        };
        let line = site.start.line;
        let best = placements_in_unit(self.facts, unit)
            .into_iter()
            .map(|(item, range)| {
                let (start, _, end, _) = code::span_parts(range);
                (item, start, end)
            })
            .filter(|(_, start, end)| *start <= line && line <= *end)
            .min_by_key(|(_, start, end)| (end - start, std::cmp::Reverse(*start)));
        let Some((item, _, _)) = best else {
            return Ok(None);
        };
        let kind = code::item_row(self.facts, item)
            .into_iter()
            .next()
            .map(|row| row.kind.name().to_owned())
            .unwrap_or_else(|| "item".to_owned());
        Ok(Some(
            match self.first(code::item_names(self.facts, item))? {
                Some(name) => format!("{kind} {name}"),
                None => kind,
            },
        ))
    }

    /// The catalogue placement of a declaration: an item of that name placed
    /// in that unit whose range holds the declared name.
    fn catalogued(&mut self, declaration: &Declaration) -> Result<Option<Catalogued>> {
        let Some(name) = &declaration.name else {
            return Ok(None);
        };
        let Some(unit) = units_at_path(
            self.facts,
            self.scan,
            code::text_handle(&declaration.site.path),
        )
        .into_iter()
        .next() else {
            return Ok(None);
        };
        let lookup_name = name.rsplit_once("::").map(|(_, m)| m).unwrap_or(name);
        let line = declaration.site.start.line;
        let best = code::definitions_in_scan(self.facts, self.scan, code::text_handle(lookup_name))
            .into_iter()
            .filter(|located| located.unit == unit)
            .map(|located| {
                let (start, _, end, _) = code::span_parts(located.range);
                (located.item, start, end)
            })
            .filter(|(_, start, end)| *start <= line && line <= *end)
            .min_by_key(|(_, start, end)| end - start);
        Ok(best.map(|(item, start, end)| Catalogued {
            item,
            line: start,
            end_line: end,
            kind: code::item_row(self.facts, item)
                .into_iter()
                .next()
                .map(|row| row.kind.name().to_owned()),
        }))
    }
}

// ── the operations ──────────────────────────────────────────────────────

impl Code {
    /// Record compiler-backed resolution facts for one scan into the selected
    /// Code collection. Purely additive and idempotent.
    pub fn record_compiler_bindings(
        &self,
        scan: Id,
        resolutions: &[store::CompilerResolution],
    ) -> Result<usize> {
        self.record_compiler_facts(scan, &[], resolutions, &[])
    }

    /// Record complete compiler-backed facts (unit coverage, local/workspace
    /// bindings, and external-crate bindings) for one scan into the selected
    /// Code collection. Purely additive and idempotent.
    pub fn record_compiler_facts(
        &self,
        scan: Id,
        covered_units: &[Id],
        resolutions: &[store::CompilerResolution],
        external_resolutions: &[store::CompilerExternalResolution],
    ) -> Result<usize> {
        self.storage().with_authored(|author, runtime| {
            let mut writer =
                super::ingest::CodeImportWriter::selected(author, runtime.clone(), self.storage())?;
            let count = store::stage_compiler_facts(
                scan,
                covered_units,
                resolutions,
                external_resolutions,
                |frag| writer.stage_fragment(frag),
            )?;
            writer.commit_unit()?;
            Ok(count)
        })
    }

    /// What the occurrence at `selection` binds to, in exactly one revision.
    pub fn definition(&self, selection: &Selection, filter: &Filter) -> Result<Definition> {
        self.with_operation(|code| {
            let observed = code.observe()?;
            let (facts, unread) = read_facts(&observed)?;
            let mut texts = Texts::new(observed.snapshot());
            let scan = one_scan(&facts, &mut texts, filter)?;
            let notes = read_notes(&unread, &[]);
            let mut reading = Reading {
                facts: &facts,
                texts,
                scan: scan.id,
            };
            definition_in(&mut reading, scan, selection, notes)
        })
    }

    /// Every occurrence in the selected revision that binds to the same
    /// declaration as the occurrence at `selection`: the `binds` relation,
    /// inverted.
    pub fn references(&self, selection: &Selection, filter: &Filter) -> Result<References> {
        self.with_operation(|code| {
            let observed = code.observe()?;
            let (facts, unread) = read_facts(&observed)?;
            let mut texts = Texts::new(observed.snapshot());
            let scan = one_scan(&facts, &mut texts, filter)?;
            let notes = read_notes(&unread, &[]);
            let units_in_scan = code::units_in_scan(&facts, scan.id).len();
            let mut reading = Reading {
                facts: &facts,
                texts,
                scan: scan.id,
            };
            let definition = definition_in(&mut reading, scan, selection, notes)?;
            let Some(declaration) = definition.declaration().cloned() else {
                return Ok(References {
                    definition,
                    references: Vec::new(),
                    elsewhere: Vec::new(),
                    unbound: Vec::new(),
                    spellings: BTreeSet::new(),
                    units_in_scan,
                });
            };
            references_to(&mut reading, definition, declaration, units_in_scan)
        })
    }
}

fn references_to<R: BlobStoreGet>(
    reading: &mut Reading<'_, '_, R>,
    definition: Definition,
    declaration: Declaration,
    units_in_scan: usize,
) -> Result<References> {
    let facts = reading.facts;
    let rustc_covered = covered_rustc(facts, reading.scan);

    // Collect every target ID that denotes `declaration` in this scan so
    // `code refs` joins syntactic `KIND_DECLARATION` references and compiler
    // `KIND_OCCURRENCE` target references without duplicates.
    let mut target_ids: BTreeSet<Id> = BTreeSet::new();
    target_ids.insert(declaration.id);
    for unit in units_at_path(facts, reading.scan, code::text_handle(&declaration.site.path)) {
        for (occ, range, _) in occurrences_in_unit(facts, unit) {
            if site_of(declaration.site.path.clone(), range) == declaration.site {
                target_ids.insert(occ);
                for direct in direct_targets(facts, occ) {
                    target_ids.insert(direct);
                }
                for binding in bindings_of(facts, occ) {
                    if binding_resolvers(facts, binding).is_empty() && reading.satisfied(binding) {
                        for target in direct_targets(facts, binding) {
                            target_ids.insert(target);
                        }
                    }
                }
            }
        }
    }

    let compiler_points_elsewhere = |occ: Id| -> bool {
        if !rustc_covered {
            return false;
        }
        let targets = reading.compiler_targets(occ);
        !targets.is_empty() && !targets.keys().any(|t| target_ids.contains(t))
    };

    let mut occurrences: BTreeSet<Id> = BTreeSet::new();
    for &target_id in &target_ids {
        if rustc_covered {
            for occ in compiler_references(facts, reading.scan, target_id) {
                let targets = reading.compiler_targets(occ);
                if targets.len() == 1 && targets.contains_key(&target_id) {
                    occurrences.insert(occ);
                }
            }
        }
        for occ in direct_references(facts, reading.scan, target_id) {
            if !compiler_points_elsewhere(occ) {
                occurrences.insert(occ);
            }
        }
        for (binding, occurrence) in environmental_references(facts, reading.scan, target_id) {
            if compiler_points_elsewhere(occurrence) {
                continue;
            }
            let resolvers = binding_resolvers(facts, binding);
            if !resolvers.is_empty() {
                if resolvers.contains(&RESOLVER_RUST_NAV_V2)
                    && reading.v2_unique_target(occurrence) == Some(target_id)
                {
                    occurrences.insert(occurrence);
                }
            } else if reading.satisfied(binding) {
                occurrences.insert(occurrence);
            }
        }
    }
    let mut references = Vec::new();
    let mut spellings: BTreeSet<String> = declaration
        .name
        .iter()
        .map(|n| n.rsplit_once("::").map(|(_, m)| m).unwrap_or(n).to_owned())
        .collect();
    for occurrence in &occurrences {
        let Some(spot) = reading.spot(*occurrence)? else {
            continue;
        };
        spellings.insert(spot.spelling.clone());
        let within = reading.within(&spot.site)?;
        references.push(Reference { spot, within });
    }
    references.sort_by(|a, b| a.spot.cmp(&b.spot));

    // The same spellings elsewhere: bound to something else, or not at all.
    let mut elsewhere = Vec::new();
    let mut unbound: BTreeMap<String, Vec<Site>> = BTreeMap::new();
    for spelling in &spellings {
        for occurrence in spelled(facts, reading.scan, code::text_handle(spelling)) {
            if occurrences.contains(&occurrence) {
                continue;
            }
            let Some(site) = reading.site(occurrence)? else {
                continue;
            };
            for answer in reading.answers(occurrence)? {
                match answer.bound {
                    Bound::Declaration(other) if other.kind == "local" => unbound
                        .entry("local".to_owned())
                        .or_default()
                        .push(site.clone()),
                    Bound::Declaration(other) => elsewhere.push((
                        site.clone(),
                        format!(
                            "{} {} {}",
                            other.kind,
                            other.name.unwrap_or_default(),
                            other.site.label()
                        ),
                    )),
                    Bound::External(ext) => elsewhere.push((
                        site.clone(),
                        format!("external {} {}", ext.kind, ext.qualified),
                    )),
                    Bound::Unresolved(reason) => {
                        unbound.entry(reason).or_default().push(site.clone())
                    }
                }
            }
        }
    }
    elsewhere.sort();
    elsewhere.dedup();
    let unbound = unbound
        .into_iter()
        .map(|(reason, mut sites)| {
            sites.sort();
            sites.dedup();
            (reason, sites)
        })
        .collect();
    Ok(References {
        definition,
        references,
        elsewhere,
        unbound,
        spellings,
        units_in_scan,
    })
}

/// Exactly one revision, or a refusal naming the ones that matched.
fn one_scan(facts: &FactArchive, texts: &mut Texts<'_>, filter: &Filter) -> Result<ScanSummary> {
    let mut scans = select_scans(facts, texts, filter)?;
    match scans.len() {
        1 => Ok(scans.remove(0)),
        0 => bail!("no catalogued revision matches; `code stats` lists what is catalogued"),
        _ => bail!(
            "{} revisions match ({}); name one with --repo and --at <repo>@<commit prefix>|worktree|ref:<name>",
            scans.len(),
            scans
                .iter()
                .map(ScanSummary::label)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn definition_in<R: BlobStoreGet>(
    reading: &mut Reading<'_, '_, R>,
    scan: ScanSummary,
    selection: &Selection,
    notes: Vec<String>,
) -> Result<Definition> {
    let v1_covered = covered(reading.facts, scan.id);
    let rustc_covered = covered_rustc(reading.facts, scan.id);
    if !v1_covered && !rustc_covered {
        bail!(
            "{} has no stored Rust bindings ({RESOLVER_RUST_NAV_V1_NAME} or {RESOLVER_RUSTC_V1_NAME}): it was catalogued \
             before they existed. Re-ingest that revision (`code ingest`, with --commit for a \
             commit) to resolve it",
            scan.label()
        );
    }
    let units = units_at_path(reading.facts, scan.id, code::text_handle(&selection.path));
    if units.is_empty() {
        bail!(
            "{} is not a file of {} ({} units); paths are repo-relative, as `code find` prints them",
            selection.path,
            scan.label(),
            code::units_in_scan(reading.facts, scan.id).len()
        );
    }
    let v2_covered = covered_v2(reading.facts, scan.id);
    // Collect EVERY stored occurrence covering the selection (in deterministic
    // order) so open-world merges carrying distinct occurrence ids at one
    // position never silently drop an answer or pick an arbitrary winner.
    let mut spots: Vec<Spot> = Vec::new();
    let mut on_line = Vec::new();
    for unit in units {
        for (occurrence, range, spelling) in occurrences_in_unit(reading.facts, unit) {
            if !v2_covered && !rustc_covered && hidden_on_v1_scan(reading.facts, occurrence) {
                continue;
            }
            let site = site_of(selection.path.clone(), range);
            if site.start.line != selection.line {
                continue;
            }
            if selection.column >= site.start.column && selection.column < site.end.column {
                if let Some(s) = reading.spot(occurrence)? {
                    spots.push(s);
                }
            } else {
                on_line.push((site.start.column, reading.texts.get(spelling)?));
            }
        }
    }
    spots.sort();
    spots.dedup_by_key(|s| s.id);
    on_line.sort();
    on_line.dedup();
    let spot = spots.first().cloned();
    let mut answers = Vec::new();
    for matched in &spots {
        for answer in reading.answers(matched.id)? {
            if !answers.contains(&answer) {
                answers.push(answer);
            }
        }
    }
    let mut definition = Definition {
        scan,
        selection: selection.clone(),
        spot,
        on_line,
        answers,
        catalogued: None,
        v2_covered,
        rustc_covered,
        notes,
    };
    if let Some(declaration) = definition.declaration().cloned() {
        definition.catalogued = reading.catalogued(&declaration)?;
    }
    Ok(definition)
}

// ── direct read-only view helpers for widgets ───────────────────────────

/// One catalogued scan with its unit count and resolver coverage flags.
#[cfg(feature = "widgets")]
#[derive(Clone, Debug)]
pub(crate) struct ScanOverview {
    pub(crate) summary: ScanSummary,
    pub(crate) units: usize,
    pub(crate) v1_covered: bool,
    pub(crate) v2_covered: bool,
    pub(crate) rustc_covered: bool,
}

/// One file unit held by a scan.
#[cfg(feature = "widgets")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnitEntry {
    pub(crate) id: Id,
    pub(crate) path: String,
    pub(crate) language: Option<String>,
}

/// Visual provenance category for one catalogued source occurrence.
#[cfg(feature = "widgets")]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TokenKind {
    CompilerBound,
    SyntacticBound,
    Declaration,
    Unresolved,
}

/// One clickable occurrence inside a rendered source unit.
#[cfg(feature = "widgets")]
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct UnitToken {
    pub(crate) id: Id,
    /// 1-based line number.
    pub(crate) line: u64,
    /// 0-based character column (inclusive).
    pub(crate) start_col: u64,
    /// 0-based character column (exclusive).
    pub(crate) end_col: u64,
    pub(crate) spelling: String,
    pub(crate) role: String,
    pub(crate) kind: TokenKind,
}

/// List every scan present in `facts`, ordered newest observed first.
#[cfg(feature = "widgets")]
pub(crate) fn scans_in_view<R: BlobStoreGet>(
    facts: &FactArchive,
    reader: &R,
) -> Result<Vec<ScanOverview>> {
    let mut texts = Texts::new(reader);
    let (scans, _) = all_scans(facts, &mut texts)?;
    let mut out: Vec<ScanOverview> = scans
        .into_iter()
        .map(|summary| {
            let scan = summary.id;
            ScanOverview {
                units: code::units_in_scan(facts, scan).len(),
                v1_covered: covered(facts, scan),
                v2_covered: covered_v2(facts, scan),
                rustc_covered: covered_rustc(facts, scan),
                summary,
            }
        })
        .collect();
    out.sort_by(|left, right| {
        right
            .summary
            .observed_at
            .cmp(&left.summary.observed_at)
            .then_with(|| left.summary.repo.cmp(&right.summary.repo))
            .then_with(|| left.summary.commit.cmp(&right.summary.commit))
            .then_with(|| left.summary.id.cmp(&right.summary.id))
    });
    Ok(out)
}

/// List all units held by `scan`, sorted by repo-relative path.
#[cfg(feature = "widgets")]
pub(crate) fn units_in_scan_view<R: BlobStoreGet>(
    facts: &FactArchive,
    reader: &R,
    scan: Id,
) -> Result<Vec<UnitEntry>> {
    let mut texts = Texts::new(reader);
    let mut entries = Vec::new();
    for unit in code::units_in_scan(facts, scan) {
        let Some((_, path_h)) = code::unit_location(facts, unit).into_iter().next() else {
            continue;
        };
        let path = texts.get(path_h)?;
        let language = code::unit_languages(facts, unit)
            .into_iter()
            .next()
            .map(|lang| lang.name().to_owned());
        entries.push(UnitEntry {
            id: unit,
            path,
            language,
        });
    }
    entries.sort_by(|left, right| left.path.cmp(&right.path).then_with(|| left.id.cmp(&right.id)));
    entries.dedup_by(|left, right| left.path == right.path && left.id == right.id);
    Ok(entries)
}

/// Read the source text and single-line clickable occurrences of `path` in `scan`.
#[cfg(feature = "widgets")]
pub(crate) fn unit_source_and_tokens<R: BlobStoreGet>(
    facts: &FactArchive,
    reader: &R,
    scan: Id,
    path: &str,
) -> Result<Option<(String, Vec<UnitToken>)>> {
    let units = units_at_path(facts, scan, code::text_handle(path));
    let Some(&unit) = units.first() else {
        return Ok(None);
    };
    let Some(content_h) = code::unit_content(facts, unit).into_iter().next() else {
        return Ok(None);
    };
    let bytes: anybytes::Bytes = reader
        .get::<anybytes::Bytes, RawBytes>(content_h)
        .map_err(|e| anyhow::anyhow!("read source bytes for {path}: {e}"))?;
    let source = String::from_utf8_lossy(bytes.as_ref()).into_owned();

    let v2_covered = covered_v2(facts, scan);
    let rustc_covered = covered_rustc(facts, scan);
    let mut texts = Texts::new(reader);
    let mut tokens = Vec::new();

    for &u in &units {
        for (occurrence, range, spelling_h) in occurrences_in_unit(facts, u) {
            if !v2_covered && !rustc_covered && hidden_on_v1_scan(facts, occurrence) {
                continue;
            }
            let (line, start_col, end_line, end_col) = code::span_parts(range);
            if line == 0 || end_line != line || end_col <= start_col {
                continue;
            }
            let spelling = texts.get(spelling_h)?;
            let role = occurrence_annotations(facts, occurrence)
                .into_iter()
                .next()
                .map(|(role_h, _)| texts.get(role_h))
                .transpose()?
                .unwrap_or_default();

            let has_compiler = rustc_covered
                && compiler_bindings_of(facts, scan, occurrence)
                    .into_iter()
                    .any(|b| !direct_targets(facts, b).is_empty());
            let is_decl = matches!(
                role.as_str(),
                "definition" | "method_definition" | "variant" | "local_definition"
            );
            let has_syntactic = !is_decl
                && (!direct_targets(facts, occurrence).is_empty()
                    || bindings_of(facts, occurrence)
                        .into_iter()
                        .any(|b| !direct_targets(facts, b).is_empty()));

            let kind = if has_compiler {
                TokenKind::CompilerBound
            } else if is_decl {
                TokenKind::Declaration
            } else if has_syntactic {
                TokenKind::SyntacticBound
            } else {
                TokenKind::Unresolved
            };

            tokens.push(UnitToken {
                id: occurrence,
                line,
                start_col,
                end_col,
                spelling,
                role,
                kind,
            });
        }
    }

    // Prefer CompilerBound > Declaration > SyntacticBound > Unresolved when multiple
    // occurrences share the exact same span (e.g. merged open-world observations).
    fn kind_rank(kind: TokenKind) -> u8 {
        match kind {
            TokenKind::CompilerBound => 0,
            TokenKind::Declaration => 1,
            TokenKind::SyntacticBound => 2,
            TokenKind::Unresolved => 3,
        }
    }
    tokens.sort_by(|a, b| {
        a.line
            .cmp(&b.line)
            .then_with(|| a.start_col.cmp(&b.start_col))
            .then_with(|| kind_rank(a.kind).cmp(&kind_rank(b.kind)))
            .then_with(|| b.end_col.cmp(&a.end_col))
            .then_with(|| a.id.cmp(&b.id))
    });
    tokens.dedup_by(|b, a| a.line == b.line && a.start_col == b.start_col && a.end_col == b.end_col);

    Ok(Some((source, tokens)))
}

/// Evaluate `code_definition` directly against a borrowed widget `FactArchive` + `BlobStoreGet`.
#[cfg(feature = "widgets")]
pub(crate) fn definition_in_view<R: BlobStoreGet>(
    facts: &FactArchive,
    reader: &R,
    scan: ScanSummary,
    selection: &Selection,
    notes: Vec<String>,
) -> Result<Definition> {
    let mut reading = Reading {
        facts,
        texts: Texts::new(reader),
        scan: scan.id,
    };
    definition_in(&mut reading, scan, selection, notes)
}

/// Evaluate `code_references` directly against a borrowed widget `FactArchive` + `BlobStoreGet`.
#[cfg(feature = "widgets")]
pub(crate) fn references_in_view<R: BlobStoreGet>(
    facts: &FactArchive,
    reader: &R,
    scan: ScanSummary,
    selection: &Selection,
    notes: Vec<String>,
) -> Result<References> {
    let units_in_scan = code::units_in_scan(facts, scan.id).len();
    let mut reading = Reading {
        facts,
        texts: Texts::new(reader),
        scan: scan.id,
    };
    let definition = definition_in(&mut reading, scan, selection, notes)?;
    let Some(declaration) = definition.declaration().cloned() else {
        return Ok(References {
            definition,
            references: Vec::new(),
            elsewhere: Vec::new(),
            unbound: Vec::new(),
            spellings: BTreeSet::new(),
            units_in_scan,
        });
    };
    references_to(&mut reading, definition, declaration, units_in_scan)
}
