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

use std::collections::{BTreeSet, HashMap};

use anyhow::Result;
use triblespace::core::metadata;
use triblespace::prelude::*;

use super::resolve::{Binding, Dep, Occurrence, Resolver, Role, Site, Sources};
use crate::code::{self, SpanValue, TextHandle};
use crate::schemas::code::{
    attrs, Language, KIND_BINDING, KIND_DECLARATION, KIND_NAME_FACT, KIND_OCCURRENCE,
    KIND_RESOLUTION, RESOLVER_RUST_NAV_V1, RESOLVER_RUST_NAV_V1_LAW, RESOLVER_RUST_NAV_V1_NAME,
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
    pub stored: usize,
    /// Bindings that depended on other files.
    pub environmental: usize,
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

/// Resolve every stored-worthy occurrence of one scan and stage it.
///
/// `sources` are the scan's `(path, bytes)` exactly as ingest catalogued them;
/// unit ids are derived from them the way ingest derives them, from the
/// unit's own core.
pub fn stage_scan(
    repo: &str,
    scan: Id,
    sources: &[(String, Vec<u8>)],
    mut stage: impl FnMut(Fragment) -> Result<()>,
) -> Result<BindingReport> {
    let repo_handle = code::text_handle(repo);
    let units: HashMap<&str, Id> = sources
        .iter()
        .map(|(path, bytes)| {
            let core = code::unit_core(
                repo_handle,
                code::text_handle(path),
                code::bytes_handle(bytes),
            );
            (path.as_str(), core.root().expect("unit core has one root"))
        })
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
        let mut local = Fragment::empty();
        let mut environment = Fragment::empty();
        for occurrence in occurrences
            .iter()
            .filter(|o| declared.contains(o.spelling()))
        {
            let (binding, deps) = resolver.resolve_scoped(occurrence);
            report.stored += 1;
            let core = occurrence_core(unit, range_of(&occurrence.site));
            let occ = core.root().expect("occurrence core has one root");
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

    let mut mark = law_fragment();
    mark += resolution_core(scan);
    stage(mark)?;
    Ok(report)
}
