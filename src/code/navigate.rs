//! Go to definition and find references, at one selected occurrence.
//!
//! A question here names ONE revision (`--repo`, `--at`) and one position in
//! one of its files. The answer reads that revision's stored file text from
//! the pile — never the working tree — re-parses it, and binds the spelling at
//! the position with [`resolve`], whose module docs list every rule it applies
//! and every case it reports instead of guessing. The target is then matched
//! to the catalogue's own placement, so the answer carries the item id and
//! range `code find` and `code show` would print.
//!
//! References are found by reading only the units whose declarations
//! `mentions` the target's name (or an alias an import gives it), then binding
//! every occurrence of that spelling in them with the same rules and keeping
//! the ones that bind to the same declaration. Occurrences of the spelling
//! that do not bind there are counted by reason, so a method call or a macro
//! body that might be a caller is visible rather than silently dropped.
//!
//! Nothing is written. Parsed files live for one command, like
//! [`super::operations::Texts`].

pub mod render;
pub mod resolve;

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;

use super::operations::{
    read_facts, read_notes, select_scans, Code, CodeReader, Filter, ScanSummary, Texts,
};
use crate::code::{self, BytesHandle, SpanValue, TextHandle};
use crate::schemas::code::attrs;
use crate::storage::FactArchive;
use resolve::{Binding, Occurrence, Pos, Resolver, Role, Site, Sources, Target};

/// What every answer here rests on, said the same way everywhere.
pub const EVIDENCE: &str = "syntactic: Rust 2018 path rules (module items, use/alias/re-export, crate/self/super, file-path module tree, local scopes) over the stored file text; not compiler-checked — no macro expansion, cfg, trait or method dispatch";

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

/// The catalogue's own record of a target: the placement whose range holds it.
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
    /// The occurrence at the selection, or `None` when no identifier is there.
    pub occurrence: Option<Occurrence>,
    /// When nothing is at the selection: the identifiers on that line, by column.
    pub on_line: Vec<(u64, String)>,
    pub binding: Option<Binding>,
    pub catalogued: Option<Catalogued>,
    pub notes: Vec<String>,
}

impl Definition {
    pub fn target(&self) -> Option<&Target> {
        match &self.binding {
            Some(Binding::Item { target, .. }) => Some(target),
            _ => None,
        }
    }
}

/// One occurrence that binds to the target.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Reference {
    pub site: Site,
    pub role: Role,
    /// The innermost catalogued declaration holding it: `kind name`.
    pub within: Option<String>,
}

/// The answer to "what refers to this?".
#[derive(Clone, Debug)]
pub struct References {
    pub definition: Definition,
    pub references: Vec<Reference>,
    /// Same spelling, not bound to the target, by reason.
    pub unbound: BTreeMap<&'static str, Vec<Site>>,
    /// Same spelling, bound to a DIFFERENT declaration.
    pub elsewhere: Vec<(Site, String)>,
    pub spellings: BTreeSet<String>,
    pub searched_units: usize,
    pub units_in_scan: usize,
    pub unparsed_units: Vec<String>,
}

// ── file text from the selected revision ────────────────────────────────

/// Repo-relative path to file text, within one scan, read from the pile.
struct ScanSources<'a> {
    facts: &'a FactArchive,
    reader: &'a CodeReader,
    scan: Id,
}

/// Units of one scan at one repo-relative path.
fn units_at_path<P>(facts: &P, scan: Id, path: TextHandle) -> Vec<Id>
where
    P: TriblePattern + ?Sized,
{
    find!(
        unit: Id,
        pattern!(facts, [
            { scan @ attrs::holds: ?unit },
            { ?unit @ attrs::path: path },
        ])
    )
    .collect()
}

/// Placements of one unit with their item and range.
fn placements_in_unit<P>(facts: &P, unit: Id) -> Vec<(Id, SpanValue)>
where
    P: TriblePattern + ?Sized,
{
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

impl ScanSources<'_> {
    fn unit(&self, path: &str) -> Option<Id> {
        units_at_path(self.facts, self.scan, code::text_handle(path))
            .into_iter()
            .next()
    }
}

impl Sources for ScanSources<'_> {
    fn source(&mut self, path: &str) -> Option<String> {
        let unit = self.unit(path)?;
        code::unit_content(self.facts, unit)
            .into_iter()
            .find_map(|handle: BytesHandle| {
                let bytes: anybytes::Bytes = self.reader.get(handle).ok()?;
                String::from_utf8(bytes.to_vec()).ok()
            })
    }
}

/// The innermost placement of `unit` whose range holds `line`.
fn innermost(facts: &FactArchive, unit: Id, line: u64) -> Option<(Id, u64, u64)> {
    placements_in_unit(facts, unit)
        .into_iter()
        .map(|(item, range)| {
            let (start, _, end, _) = code::span_parts(range);
            (item, start, end)
        })
        .filter(|(_, start, end)| *start <= line && line <= *end)
        .min_by_key(|(_, start, end)| (end - start, std::cmp::Reverse(*start)))
}

fn describe_item(facts: &FactArchive, texts: &mut Texts<'_>, item: Id) -> Result<String> {
    let kind = code::item_row(facts, item)
        .into_iter()
        .next()
        .map(|row| row.kind.name().to_owned())
        .unwrap_or_else(|| "item".to_owned());
    let mut names = Vec::new();
    for handle in code::item_names(facts, item) {
        names.push(texts.get(handle)?);
    }
    names.sort();
    Ok(match names.first() {
        Some(name) => format!("{kind} {name}"),
        None => kind,
    })
}

// ── the operations ──────────────────────────────────────────────────────

impl Code {
    /// What the occurrence at `selection` binds to, in exactly one revision.
    pub fn definition(&self, selection: &Selection, filter: &Filter) -> Result<Definition> {
        self.with_operation(|code| {
            let observed = code.observe()?;
            let (facts, unread) = read_facts(&observed)?;
            let reader = observed.snapshot();
            let mut texts = Texts::new(reader);
            let scan = one_scan(&facts, &mut texts, filter)?;
            let notes = read_notes(&unread, &[]);
            let mut sources = ScanSources {
                facts: &facts,
                reader,
                scan: scan.id,
            };
            let mut resolver = Resolver::new(&mut sources);
            definition_in(&facts, &mut texts, &mut resolver, scan, selection, notes)
        })
    }

    /// Every occurrence in the selected revision that binds to the same
    /// declaration as the occurrence at `selection`.
    pub fn references(&self, selection: &Selection, filter: &Filter) -> Result<References> {
        self.with_operation(|code| {
            let observed = code.observe()?;
            let (facts, unread) = read_facts(&observed)?;
            let reader = observed.snapshot();
            let mut texts = Texts::new(reader);
            let scan = one_scan(&facts, &mut texts, filter)?;
            let mut notes = read_notes(&unread, &[]);
            let units_in_scan = code::units_in_scan(&facts, scan.id).len();
            let mut unparsed_units = Vec::new();
            for (unit, error) in code::parse_failures_in_scan(&facts, scan.id) {
                let _ = error;
                if let Some((_, path)) = code::unit_location(&facts, unit).into_iter().next() {
                    unparsed_units.push(texts.get(path)?);
                }
            }
            unparsed_units.sort();
            if !unparsed_units.is_empty() {
                notes.push(format!(
                    "{} unit(s) of this revision do not parse and were not searched",
                    unparsed_units.len()
                ));
            }

            let mut sources = ScanSources {
                facts: &facts,
                reader,
                scan: scan.id,
            };
            let mut resolver = Resolver::new(&mut sources);
            let definition = definition_in(
                &facts,
                &mut texts,
                &mut resolver,
                scan.clone(),
                selection,
                notes,
            )?;
            let Some(target) = definition.target().cloned() else {
                return Ok(References {
                    definition,
                    references: Vec::new(),
                    unbound: BTreeMap::new(),
                    elsewhere: Vec::new(),
                    spellings: BTreeSet::new(),
                    searched_units: 0,
                    units_in_scan,
                    unparsed_units,
                });
            };

            // Widen the spellings by aliases until no new unit appears.
            let mut spellings: BTreeSet<String> = BTreeSet::from([target.name.clone()]);
            let mut searched: BTreeSet<String> = BTreeSet::new();
            let mut pending: Vec<String> = vec![target.name.clone()];
            let mut paths: BTreeSet<String> = BTreeSet::from([target.site.path.clone()]);
            let mut references = Vec::new();
            let mut unbound: BTreeMap<&'static str, Vec<Site>> = BTreeMap::new();
            let mut elsewhere = Vec::new();
            while let Some(spelling) = pending.pop() {
                for located in code::usages_in_scan(&facts, scan.id, code::text_handle(&spelling)) {
                    if let Some((_, path)) =
                        code::unit_location(&facts, located.unit).into_iter().next()
                    {
                        paths.insert(texts.get(path)?);
                    }
                }
                for path in paths.clone() {
                    if !searched.insert(path.clone()) {
                        continue;
                    }
                    let Some(occurrences) = resolver.occurrences(&path) else {
                        continue;
                    };
                    for alias in resolve::aliases_in(&mut resolver, &occurrences, &target) {
                        if spellings.insert(alias.clone()) {
                            pending.push(alias);
                            // New spelling: already-searched units must be read again.
                            searched.clear();
                        }
                    }
                }
            }
            // One final pass over every candidate unit with every spelling.
            for path in &paths {
                let Some(occurrences) = resolver.occurrences(path) else {
                    continue;
                };
                let unit = units_at_path(&facts, scan.id, code::text_handle(path))
                    .into_iter()
                    .next();
                for occurrence in occurrences
                    .iter()
                    .filter(|o| spellings.contains(o.spelling()))
                {
                    match resolver.resolve(occurrence) {
                        Binding::Item { target: bound, .. } if bound == target => {
                            let within = match unit.and_then(|unit| {
                                innermost(&facts, unit, occurrence.site.start.line)
                            }) {
                                Some((item, _, _)) => {
                                    Some(describe_item(&facts, &mut texts, item)?)
                                }
                                None => None,
                            };
                            references.push(Reference {
                                site: occurrence.site.clone(),
                                role: occurrence.role,
                                within,
                            });
                        }
                        Binding::Item { target: bound, .. } => {
                            elsewhere.push((occurrence.site.clone(), bound.qualified));
                        }
                        Binding::Local { .. } => unbound
                            .entry("local")
                            .or_default()
                            .push(occurrence.site.clone()),
                        Binding::Unresolved { reason, .. } => unbound
                            .entry(reason.name())
                            .or_default()
                            .push(occurrence.site.clone()),
                    }
                }
            }
            references.sort_by(|a, b| a.site.cmp(&b.site));
            references.dedup();
            elsewhere.sort();
            elsewhere.dedup();
            Ok(References {
                definition,
                references,
                unbound,
                elsewhere,
                spellings,
                searched_units: paths.len(),
                units_in_scan,
                unparsed_units,
            })
        })
    }
}

/// Exactly one revision, or a refusal naming the ones that matched.
fn one_scan(facts: &FactArchive, texts: &mut Texts<'_>, filter: &Filter) -> Result<ScanSummary> {
    let mut scans = select_scans(facts, texts, filter)?;
    match scans.len() {
        1 => Ok(scans.remove(0)),
        0 => bail!("no catalogued revision matches; `code stats` lists what is catalogued"),
        _ => bail!(
            "{} revisions match ({}); name one with --repo and --at <repo>@<commit prefix>|worktree",
            scans.len(),
            scans
                .iter()
                .map(ScanSummary::label)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn definition_in(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    resolver: &mut Resolver<'_>,
    scan: ScanSummary,
    selection: &Selection,
    notes: Vec<String>,
) -> Result<Definition> {
    let units = units_at_path(facts, scan.id, code::text_handle(&selection.path));
    if units.is_empty() {
        bail!(
            "{} is not a file of {} ({} units); paths are repo-relative, as `code find` prints them",
            selection.path,
            scan.label(),
            code::units_in_scan(facts, scan.id).len()
        );
    }
    if !resolver.parses(&selection.path) {
        bail!(
            "{} at {} does not parse as Rust, so nothing in it can be bound",
            selection.path,
            scan.label()
        );
    }
    let at = Pos {
        line: selection.line,
        column: selection.column,
    };
    let occurrence = resolver.occurrence_at(&selection.path, at);
    let on_line = if occurrence.is_none() {
        let mut on_line: Vec<(u64, String)> = resolver
            .occurrences(&selection.path)
            .unwrap_or_default()
            .into_iter()
            .filter(|o| o.site.start.line == selection.line)
            .map(|o| (o.site.start.column, o.spelling().to_owned()))
            .collect();
        on_line.sort();
        on_line.dedup();
        on_line
    } else {
        Vec::new()
    };
    let binding = occurrence.as_ref().map(|o| resolver.resolve(o));
    let catalogued = match &binding {
        Some(Binding::Item { target, .. }) => catalogued(facts, texts, scan.id, target)?,
        _ => None,
    };
    Ok(Definition {
        scan,
        selection: selection.clone(),
        occurrence,
        on_line,
        binding,
        catalogued,
        notes,
    })
}

/// The catalogue placement that holds a target's declared name.
fn catalogued(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    scan: Id,
    target: &Target,
) -> Result<Option<Catalogued>> {
    let Some(unit) = units_at_path(facts, scan, code::text_handle(&target.site.path))
        .into_iter()
        .next()
    else {
        return Ok(None);
    };
    let line = target.site.start.line;
    let named = code::definitions_in_scan(facts, scan, code::text_handle(&target.name));
    let best = named
        .into_iter()
        .filter(|located| located.unit == unit)
        .map(|located| {
            let (start, _, end, _) = code::span_parts(located.range);
            (located.item, start, end)
        })
        .filter(|(_, start, end)| *start <= line && line <= *end)
        .min_by_key(|(_, start, end)| end - start);
    let _ = texts;
    Ok(best.map(|(item, start, end)| Catalogued {
        item,
        line: start,
        end_line: end,
        kind: code::item_row(facts, item)
            .into_iter()
            .next()
            .map(|row| row.kind.name().to_owned()),
    }))
}
