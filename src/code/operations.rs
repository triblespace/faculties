//! The Code faculty's Rust API: no argv, no transport.
//!
//! Every read here ends by reporting the revisions it read at. Absence is only
//! meaningful with its denominator, and a tool that says "absent" without
//! saying absent *from what* is how the fourth wrong absence claim gets made.

use crate::storage::{AcquiringReader, FacultySnapshot};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::{Path, PathBuf};

use anybytes::View;
use anyhow::{anyhow, bail, Context, Result};
use hifitime::Epoch;
use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
use triblespace::core::collection::CollectionSnapshotExt;
use triblespace::core::collection::{AttachedSnapshot, Support};
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
#[allow(unused_imports)]
use triblespace::prelude::blobencodings::RawBytes;
#[allow(unused_imports)]
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

use crate::code::{self, extract, git, ingest, TextHandle};
use crate::schemas::code::{
    attrs, ItemKind, Language, EXTRACTOR_RUST_SYN_V2, EXTRACTOR_RUST_SYN_V2_NAME, KIND_REF_MARK,
    KIND_RESOLUTION, KIND_SCAN, KIND_UNIT, RESOLVER_RUST_NAV_V1,
};
use crate::storage::{FactArchive, Storage};
use triblespace::core::metadata;

/// Largest file this build will hold in a unit's content blob.
///
/// A generated or vendored monster in a tracked path would otherwise put tens
/// of megabytes into the pile for a file nobody will ever read here. Skipping it
/// is reported, not silent.
const MAX_UNIT_BYTES: usize = 4 * 1024 * 1024;

/// Flush a repository's staged delta if it grows past this, so one enormous
/// repository does not hold a million facts resident before its single commit.
const MAX_STAGED_FACTS: usize = 400_000;

mod history;
pub use history::HistoryImport;

pub struct Code {
    storage: Storage,
}

// ── shared result shapes ────────────────────────────────────────────────

/// One scan, resolved to text.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScanSummary {
    pub id: Id,
    pub repo: String,
    pub commit: String,
    pub observed_at: Epoch,
    /// The refs this scan was catalogued for (`main`, `lane/x`), sorted.
    pub refs: Vec<String>,
    /// Why this scan answers, when the selector chose it rather than naming
    /// it: `main`, `ref lane/x`, or that no scan of its repository is marked
    /// `main` and this is the newest observed one.
    pub chosen_as: Option<String>,
}

impl ScanSummary {
    /// `faculties@336a8765`, the way a footer names a revision.
    pub fn label(&self) -> String {
        let commit = if self.commit.starts_with("worktree:") {
            "worktree".to_owned()
        } else {
            self.commit.chars().take(8).collect()
        };
        format!("{}@{}", self.repo, commit)
    }
}

/// What every answer carries so it can be believed.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Provenance {
    pub scans: Vec<ScanSummary>,
    pub units: usize,
    pub placements: usize,
    pub extractor: String,
    /// What this answer's read could not load
    /// ([`crate::storage::unread_foundations_note`]): the denominator above
    /// counts only what is here.
    pub notes: Vec<String>,
}

/// One located declaration, as a reader sees it.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Hit {
    pub item: Id,
    pub unit: Id,
    pub repo: String,
    pub path: String,
    pub line: u64,
    pub end_line: u64,
    pub kind: Option<String>,
    pub visibility: Option<String>,
    pub name: Option<String>,
    pub signature: Option<String>,
    pub doc: Option<String>,
    pub scan: String,
}

impl Hit {
    pub fn location(&self) -> String {
        format!("{}/{}:{}", self.repo, self.path, self.line)
    }
}

/// An answer to a question about one identifier.
#[derive(Clone, Debug, Default)]
pub struct Answer {
    pub subject: String,
    pub hits: Vec<Hit>,
    /// Name-similar declarations. Explicitly NOT answers; printed below the
    /// verdict and labelled, because a list of near-misses presented as results
    /// is exactly how an absence gets misread as a presence.
    pub near: Vec<Hit>,
    pub caveat: Option<String>,
    pub followup: Option<String>,
    pub provenance: Provenance,
}

/// What one ingest run did to one repository.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct RepoIngest {
    pub repo: String,
    pub commit: String,
    /// The refs this run catalogued the scan for.
    pub refs: Vec<String>,
    pub files_seen: usize,
    pub files_parsed: usize,
    pub files_skipped: usize,
    pub parse_failures: usize,
    pub items: usize,
    pub commits: usize,
    /// Occurrences stored with their Rust binding (`code def` / `code refs`).
    pub bindings: usize,
    /// How the binding pass went, when it ran.
    pub binding_pass: Option<super::navigate::store::BindingReport>,
}

#[derive(Clone, Debug, Default)]
pub struct IngestReport {
    pub repos: Vec<RepoIngest>,
    pub dry_run: bool,
}

/// Per-repository counts.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct StatsRow {
    pub scan: String,
    pub units: usize,
    pub placements: usize,
    pub parse_failures: usize,
    pub kinds: Vec<(String, usize)>,
}

#[derive(Clone, Debug, Default)]
pub struct StatsReport {
    pub rows: Vec<StatsRow>,
    pub provenance: Provenance,
}

/// One item placed in more than one location.
#[derive(Clone, Debug)]
pub struct DuplicateGroup {
    pub item: Id,
    pub name: Option<String>,
    pub kind: Option<String>,
    pub lines: u64,
    pub places: Vec<Hit>,
}

#[derive(Clone, Debug, Default)]
pub struct DuplicateReport {
    pub groups: Vec<DuplicateGroup>,
    pub provenance: Provenance,
}

/// What `code show` found.
#[derive(Clone, Debug)]
pub struct ItemDetail {
    pub hit: Hit,
    pub places: Vec<Hit>,
    pub source: Option<String>,
    pub provenance: Provenance,
}

/// One commit a pickaxe search attributes a change to.
#[derive(Clone, Debug)]
pub struct BlameRow {
    pub repo: String,
    pub commit: String,
    pub date: String,
    pub subject: String,
    pub paths: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct BlameReport {
    pub identifier: String,
    pub rows: Vec<BlameRow>,
    pub searched: Vec<String>,
}

/// How a caller selected the revisions to answer at.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum Revision {
    /// Per repository, the scan most recently marked `main`; a repository
    /// with no scan marked `main` answers from its newest scan, and says so.
    #[default]
    Latest,
    /// Every scan of an uncommitted working tree.
    Worktree,
    /// `<repo>@<commit prefix>`, `<repo>@worktree`, a bare commit prefix, or
    /// `[<repo>@]ref:<name>`: per repository, the scan most recently marked
    /// with that ref. A commit prefix is hex and never contains `:`, so the
    /// `ref:` form cannot be mistaken for one.
    Selector(String),
}

impl Revision {
    pub fn parse(raw: Option<&str>) -> Self {
        match raw.map(str::trim) {
            None | Some("") => Self::Latest,
            Some("worktree") => Self::Worktree,
            Some(selector) => Self::Selector(selector.to_owned()),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct Filter {
    pub kind: Option<String>,
    pub repo: Option<String>,
    pub revision: Revision,
}

#[derive(Clone, Debug, Default)]
pub struct IngestOptions {
    /// Ingest one named revision from git objects instead of the working tree.
    pub commit: Option<String>,
    /// Refs to mark the scan as catalogued for (`main`, `lane/x`). A mark is
    /// an annotation: it never changes which scan a commit is.
    pub refs: Vec<String>,
    pub dry_run: bool,
    /// Resolve every Rust occurrence of a new scan, instead of taking the
    /// stored answers whose evidence still holds (see
    /// [`super::navigate::store::stage_scan`]). Library-only: the comparison
    /// and measurement switch, not a user-facing mode.
    pub fresh_bindings: bool,
}

// ── reading ─────────────────────────────────────────────────────────────

pub(crate) type CodeReader = AcquiringReader<FacultySnapshot>;
type Observed = AttachedSnapshot<CodeReader, Rank9AcceleratedSuccinctArchiveBlob>;

/// A per-invocation memo of blob text.
///
/// This is the blob reader's cache, not a model of the pile's relations: it
/// holds strings keyed by content handle for the length of one command and is
/// dropped with it. Nothing queries it, nothing joins against it, and it never
/// answers a question the pile was not asked.
pub(crate) struct Texts<'a, R: BlobStoreGet = CodeReader> {
    reader: &'a R,
    seen: HashMap<[u8; 32], String>,
}

impl<'a, R: BlobStoreGet> Texts<'a, R> {
    pub(crate) fn new(reader: &'a R) -> Self {
        Self {
            reader,
            seen: HashMap::new(),
        }
    }

    pub(crate) fn get(&mut self, handle: TextHandle) -> Result<String> {
        if let Some(text) = self.seen.get(&handle.raw) {
            return Ok(text.clone());
        }
        let value: View<str> = self
            .reader
            .get(handle)
            .context("read catalogued text from the pile")?;
        let text = value.to_string();
        self.seen.insert(handle.raw, text.clone());
        Ok(text)
    }

    /// The first value, when a relation this reader models happens to hold one.
    /// Absence is ordinary; several values are ordinary too, and neither is an
    /// error, because the schema language cannot express cardinality and
    /// re-imposing it in Rust would be inventing a constraint the substrate
    /// deliberately refuses.
    fn first(&mut self, handles: Vec<TextHandle>) -> Result<Option<String>> {
        let mut texts: Vec<String> = Vec::new();
        for handle in handles {
            texts.push(self.get(handle)?);
        }
        texts.sort();
        Ok(texts.into_iter().next())
    }
}

impl Code {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }

    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }

    /// One frozen observation of the Code facts through the stored Rank9
    /// attachments. A read publishes nothing: `code ingest` ensures the
    /// attachments of what it commits, and the maintenance daemon carries the
    /// rest. A foundation no stored attachment reaches stays out of the facts
    /// and is named beside the answer ([`read_notes`]), never rebuilt here.
    pub(crate) fn observe(&self) -> Result<Observed> {
        self.storage.with_authored(|author, runtime| {
            let id = author.key().id();
            let store = author.store();
            let source = self.storage.open_collection_read_as(
                store,
                crate::schemas::code::DEFAULT_SCOPE_ID,
                &id,
                runtime,
            )?;
            let (_, rank9) = crate::storage::attach_fact_indexes(store, source)?;
            AcquiringReader::new(store.snapshot()?, runtime.clone())
                .attached_acquiring(rank9)
                .context("attach Code facts from one frozen observation")
        })
    }

    pub(crate) fn with_operation<T>(
        &self,
        operation: impl FnOnce(&Self) -> Result<T>,
    ) -> Result<T> {
        self.storage
            .scope(|storage| operation(&Self::with_storage(storage.clone())))
    }

    // ── ingest ──────────────────────────────────────────────────────────

    /// Catalogue one or more git working copies.
    ///
    /// Git is the walker: ignore rules, submodules, `target*` and the
    /// tracked/untracked split all come from it rather than from a hand-rolled
    /// filesystem walk with an ignore list that would drift.
    pub fn ingest(&self, dirs: &[PathBuf], options: &IngestOptions) -> Result<IngestReport> {
        let mut plans = Vec::new();
        for dir in dirs {
            let dir = dir
                .canonicalize()
                .with_context(|| format!("resolve {}", dir.display()))?;
            if !git::is_repository(&dir) {
                bail!("{} is not a git working copy", dir.display());
            }
            plans.push(plan_repository(&dir, options)?);
        }

        let mut report = IngestReport {
            dry_run: options.dry_run,
            ..IngestReport::default()
        };
        if options.dry_run {
            for plan in &plans {
                report.repos.push(RepoIngest {
                    repo: plan.repo.clone(),
                    commit: plan.commit.clone(),
                    refs: plan.refs.clone(),
                    files_seen: plan.sources.len(),
                    files_skipped: plan.skipped,
                    ..RepoIngest::default()
                });
            }
            return Ok(report);
        }

        report.repos = self.storage.with_authored(|author, runtime| {
            let mut writer =
                ingest::CodeImportWriter::selected(author, runtime.clone(), &self.storage)?;
            let mut rows = Vec::new();
            for plan in plans {
                rows.push(ingest_repository(&mut writer, plan, options.fresh_bindings, None)?.0);
            }
            // Publish whatever the last repository left staged.
            writer.commit_unit()?;
            Ok(rows)
        })?;
        Ok(report)
    }

    // ── questions ───────────────────────────────────────────────────────

    /// Where is `name` defined — and if nowhere, say so with a denominator.
    pub fn find(&self, name: &str, filter: &Filter) -> Result<Answer> {
        self.with_operation(|code| code.find_scoped(name, filter))
    }

    fn find_scoped(&self, name: &str, filter: &Filter) -> Result<Answer> {
        let observed = self.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let notes = read_notes(&unread, &[]);
        let reader = observed.snapshot();
        let mut texts = Texts::new(reader);
        let scans = select_scans(&facts, &mut texts, filter)?;
        let provenance = provenance(&facts, &mut texts, &scans, &notes)?;

        let handle = code::text_handle(name);
        let mut hits = Vec::new();
        for scan in &scans {
            for located in code::definitions_in_scan(&facts, scan.id, handle) {
                hits.push(hit(&facts, &mut texts, scan, located)?);
            }
        }
        hits.retain(|hit| keeps(hit, filter));
        sort_hits(&mut hits);
        hits.dedup_by(|left, right| left.item == right.item && left.location() == right.location());

        let mut near = Vec::new();
        if hits.is_empty() {
            for candidate in near_miss_candidates(name) {
                let candidate_handle = code::text_handle(&candidate);
                for scan in &scans {
                    for located in code::definitions_in_scan(&facts, scan.id, candidate_handle) {
                        near.push(hit(&facts, &mut texts, scan, located)?);
                    }
                }
            }
            near.retain(|hit| keeps(hit, filter));
            sort_hits(&mut near);
            near.dedup_by(|left, right| left.location() == right.location());
            near.truncate(8);
        }

        Ok(Answer {
            subject: name.to_owned(),
            hits,
            near,
            caveat: None,
            followup: Some(format!(
                "`code blame {name}` searches history for a removal."
            )),
            provenance,
        })
    }

    /// What names `identifier` — definitions included, since a definition names
    /// itself.
    pub fn uses(&self, identifier: &str, filter: &Filter) -> Result<Answer> {
        self.with_operation(|code| code.uses_scoped(identifier, filter))
    }

    fn uses_scoped(&self, identifier: &str, filter: &Filter) -> Result<Answer> {
        let observed = self.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let notes = read_notes(&unread, &[]);
        let reader = observed.snapshot();
        let mut texts = Texts::new(reader);
        let scans = select_scans(&facts, &mut texts, filter)?;
        let provenance = provenance(&facts, &mut texts, &scans, &notes)?;

        let handle = code::text_handle(identifier);
        let mut hits = Vec::new();
        for scan in &scans {
            let located = match filter.kind.as_deref() {
                Some(kind) => code::items_of_kind_mentioning_in_scan(&facts, scan.id, kind, handle),
                None => code::usages_in_scan(&facts, scan.id, handle),
            };
            for located in located {
                hits.push(hit(&facts, &mut texts, scan, located)?);
            }
        }
        hits.retain(|hit| keeps(hit, filter));
        sort_hits(&mut hits);
        hits.dedup_by(|left, right| left.location() == right.location());

        Ok(Answer {
            subject: identifier.to_owned(),
            caveat: spread_caveat(&hits),
            hits,
            near: Vec::new(),
            followup: None,
            provenance,
        })
    }

    /// Which `use` roots appear in the catalogued corpus, and how often.
    pub fn imports(&self, root: &str, filter: &Filter) -> Result<(usize, Provenance)> {
        self.with_operation(|code| code.imports_scoped(root, filter))
    }

    fn imports_scoped(&self, root: &str, filter: &Filter) -> Result<(usize, Provenance)> {
        let observed = self.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let notes = read_notes(&unread, &[]);
        let reader = observed.snapshot();
        let mut texts = Texts::new(reader);
        let scans = select_scans(&facts, &mut texts, filter)?;
        let provenance = provenance(&facts, &mut texts, &scans, &notes)?;
        let count = code::import_root_frequency(&facts, code::text_handle(root));
        Ok((count, provenance))
    }

    /// Everything the catalogue holds about one item.
    pub fn show(&self, selector: &str, with_source: bool) -> Result<ItemDetail> {
        self.show_at(selector, with_source, &Filter::default())
    }

    /// Resolve and read the declaration in the same selected scans, even
    /// after a later edit has removed its last current placement.
    pub fn show_at(
        &self,
        selector: &str,
        with_source: bool,
        filter: &Filter,
    ) -> Result<ItemDetail> {
        self.with_operation(|code| code.show_scoped(selector, with_source, filter))
    }

    fn show_scoped(
        &self,
        selector: &str,
        with_source: bool,
        filter: &Filter,
    ) -> Result<ItemDetail> {
        let observed = self.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let notes = read_notes(&unread, &[]);
        let reader = observed.snapshot();
        let mut texts = Texts::new(reader);
        let scans = select_scans(&facts, &mut texts, filter)?;
        let provenance = provenance(&facts, &mut texts, &scans, &notes)?;

        let item = resolve_item(&facts, &mut texts, &scans, selector, filter)
            .map_err(|error| crate::storage::with_unread_notes(error, &notes))?;
        // Placements of exactly this item, in every selected scan.
        let mut places = Vec::new();
        for scan in &scans {
            for located in placements_of_item(&facts, scan.id, item) {
                places.push(hit(&facts, &mut texts, scan, located)?);
            }
        }
        places.retain(|place| keeps(place, filter));
        sort_hits(&mut places);
        places.dedup_by(|left, right| left.location() == right.location());

        let head = places
            .first()
            .cloned()
            .ok_or_else(|| anyhow!("item {item:x} has no placement in the selected revisions"))
            .map_err(|error| crate::storage::with_unread_notes(error, &notes))?;

        let source = if with_source {
            item_source(&facts, reader, &head)?
        } else {
            None
        };

        Ok(ItemDetail {
            hit: head,
            places,
            source,
            provenance,
        })
    }

    /// Code that exists in more than one place.
    ///
    /// Byte-identical code is already ONE item, so this is a self-join on the
    /// placement relation, not a comparison pass: the pile's content addressing
    /// IS the clone detector. Near-duplicates are out of scope, and the
    /// renderer says so — `arc_points` being exact is luck, not a guarantee.
    pub fn duplicates(
        &self,
        min_lines: u64,
        cross_repo: bool,
        filter: &Filter,
    ) -> Result<DuplicateReport> {
        self.with_operation(|code| code.duplicates_scoped(min_lines, cross_repo, filter))
    }

    fn duplicates_scoped(
        &self,
        min_lines: u64,
        cross_repo: bool,
        filter: &Filter,
    ) -> Result<DuplicateReport> {
        let observed = self.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let notes = read_notes(&unread, &[]);
        let reader = observed.snapshot();
        let mut texts = Texts::new(reader);
        let scans = select_scans(&facts, &mut texts, filter)?;
        let provenance = provenance(&facts, &mut texts, &scans, &notes)?;

        let mut pairs: BTreeSet<(Id, Id, Id)> = BTreeSet::new();
        for (index, left_scan) in scans.iter().enumerate() {
            for right_scan in &scans[index..] {
                for (item, left, right, _, _) in
                    code::duplicate_placements_between_scans(&facts, left_scan.id, right_scan.id)
                {
                    // Bag-to-set presentation: joining a scan with itself yields
                    // reflexive pairs and both orderings. Different scans may
                    // also share an unchanged unit and its placements.
                    if left == right {
                        continue;
                    }
                    let (low, high) = if left < right {
                        (left, right)
                    } else {
                        (right, left)
                    };
                    pairs.insert((item, low, high));
                }
            }
        }

        let mut by_item: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
        for (item, left, right) in pairs {
            let entry = by_item.entry(item).or_default();
            entry.insert(left);
            entry.insert(right);
        }

        let mut groups = Vec::new();
        for (item, placements) in by_item {
            let mut places = Vec::new();
            for scan in &scans {
                for located in placements_of_item(&facts, scan.id, item) {
                    if placements.contains(&located.placement) {
                        places.push(hit(&facts, &mut texts, scan, located)?);
                    }
                }
            }
            sort_hits(&mut places);
            places.dedup_by(|left, right| left.location() == right.location());
            if places.len() < 2 {
                continue;
            }
            let lines = places
                .iter()
                .map(|place| place.end_line.saturating_sub(place.line) + 1)
                .max()
                .unwrap_or(1);
            if lines < min_lines {
                continue;
            }
            if cross_repo {
                let repos: BTreeSet<&str> =
                    places.iter().map(|place| place.repo.as_str()).collect();
                if repos.len() < 2 {
                    continue;
                }
            }
            groups.push(DuplicateGroup {
                item,
                name: places.first().and_then(|place| place.name.clone()),
                kind: places.first().and_then(|place| place.kind.clone()),
                lines,
                places,
            });
        }
        groups.sort_by(|left, right| {
            right
                .places
                .len()
                .cmp(&left.places.len())
                .then(right.lines.cmp(&left.lines))
                .then(left.name.cmp(&right.name))
        });

        Ok(DuplicateReport { groups, provenance })
    }

    /// What the catalogue holds, per revision.
    pub fn stats(&self, filter: &Filter) -> Result<StatsReport> {
        self.with_operation(|code| code.stats_scoped(filter))
    }

    fn stats_scoped(&self, filter: &Filter) -> Result<StatsReport> {
        let observed = self.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let notes = read_notes(&unread, &[]);
        let reader = observed.snapshot();
        let mut texts = Texts::new(reader);
        let scans = select_scans(&facts, &mut texts, filter)?;

        // `stats` and the footer want the same two counts, so they are asked
        // for once and the footer is built from them rather than re-running the
        // join over every placement a second time.
        let mut rows = Vec::new();
        let mut total_units = 0;
        let mut total_placements = 0;
        for scan in &scans {
            let units = code::units_in_scan(&facts, scan.id).len();
            let placements = code::placement_count_in_scan(&facts, scan.id);
            total_units += units;
            total_placements += placements;
            let parse_failures = code::parse_failures_in_scan(&facts, scan.id).len();
            let mut kinds = Vec::new();
            for kind in [
                ItemKind::Fn,
                ItemKind::Struct,
                ItemKind::Enum,
                ItemKind::Trait,
                ItemKind::Impl,
                ItemKind::Mod,
                ItemKind::Use,
                ItemKind::Const,
                ItemKind::Static,
                ItemKind::Type,
                ItemKind::Macro,
            ] {
                let count = code::items_of_kind_in_scan(&facts, scan.id, kind.name()).len();
                if count > 0 {
                    kinds.push((kind.name().to_owned(), count));
                }
            }
            kinds.sort_by(|left, right| right.1.cmp(&left.1));
            rows.push(StatsRow {
                scan: scan.label(),
                units,
                placements,
                parse_failures,
                kinds,
            });
        }
        let extractor = scan_extractor_label(&facts, &mut texts, &scans)?;
        Ok(StatsReport {
            rows,
            provenance: Provenance {
                scans,
                units: total_units,
                placements: total_placements,
                extractor,
                notes,
            },
        })
    }

    /// Ask git which commits added or removed an occurrence of `identifier`.
    ///
    /// The deliberate seam: the catalogue answers from facts when it holds them
    /// and asks git when it does not. Git shows the DIFF, so unlike a name-set
    /// difference between two scans this cannot misread a rename-with-edit as a
    /// removal.
    pub fn blame(&self, identifier: &str, dirs: &[PathBuf], limit: usize) -> Result<BlameReport> {
        let mut report = BlameReport {
            identifier: identifier.to_owned(),
            ..BlameReport::default()
        };
        for dir in dirs {
            let dir = dir
                .canonicalize()
                .with_context(|| format!("resolve {}", dir.display()))?;
            if !git::is_repository(&dir) {
                continue;
            }
            let repo = repo_name(&dir);
            report.searched.push(repo.clone());
            for change in git::pickaxe(&dir, identifier, limit)? {
                let paths = git::commit_paths(&dir, &change.commit, 6).unwrap_or_default();
                report.rows.push(BlameRow {
                    repo: repo.clone(),
                    commit: change.commit,
                    date: change.date,
                    subject: change.subject,
                    paths,
                });
            }
        }
        report
            .rows
            .sort_by(|left, right| right.date.cmp(&left.date));
        Ok(report)
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }
}

// ── ingest internals ────────────────────────────────────────────────────

struct RepoPlan {
    repo: String,
    commit: String,
    refs: Vec<String>,
    mode: String,
    sources: Vec<(String, Vec<u8>)>,
    skipped: usize,
}

fn repo_name(dir: &Path) -> String {
    dir.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| dir.display().to_string())
}

/// Read one repository's catalogued files, and decide what commit value names
/// what was read.
///
/// A dirty tree gets `worktree:<blake3 of the sorted (path, content-handle)
/// list>`, so two agents ingesting the same uncommitted tree converge on one
/// scan and a differing tree is visibly a different one.
fn plan_repository(dir: &Path, options: &IngestOptions) -> Result<RepoPlan> {
    let repo = repo_name(dir);
    let mut sources: Vec<(String, Vec<u8>)> = Vec::new();
    let mut skipped = 0usize;

    let (commit, mode) = match &options.commit {
        Some(revision) => {
            let resolved = git::resolve(dir, revision)?;
            let entries = git::ls_tree(dir, &resolved)?;
            let mut by_object: BTreeMap<String, Vec<String>> = BTreeMap::new();
            for entry in &entries {
                if Language::of_path(&entry.path).is_none() {
                    continue;
                }
                by_object
                    .entry(entry.object.clone())
                    .or_default()
                    .push(entry.path.clone());
            }
            let objects: Vec<String> = by_object.keys().cloned().collect();
            let mut payloads: BTreeMap<String, Vec<u8>> = BTreeMap::new();
            git::cat_objects(dir, &objects, |object, payload| {
                payloads.insert(object.to_owned(), payload);
                Ok(())
            })?;
            for (object, paths) in by_object {
                let payload = payloads
                    .get(&object)
                    .with_context(|| format!("missing Git blob {object} at {resolved}"))?;
                for path in paths {
                    if payload.len() > MAX_UNIT_BYTES {
                        skipped += 1;
                        continue;
                    }
                    sources.push((path, payload.clone()));
                }
            }
            (resolved, "commit".to_owned())
        }
        None => {
            for path in git::ls_files(dir)? {
                if Language::of_path(&path).is_none() {
                    // An extension this build cannot model is skipped, never
                    // rejected, and never even read.
                    continue;
                }
                let full = dir.join(&path);
                let Ok(bytes) = std::fs::read(&full) else {
                    // A tracked path missing from the working tree is something
                    // this reader cannot establish, not an error to refuse over.
                    skipped += 1;
                    continue;
                };
                if bytes.len() > MAX_UNIT_BYTES {
                    skipped += 1;
                    continue;
                }
                sources.push((path, bytes));
            }
            if git::is_dirty(dir)? {
                (worktree_commit(&sources), "worktree".to_owned())
            } else {
                (git::head(dir)?, "head".to_owned())
            }
        }
    };

    sources.sort_by(|left, right| left.0.cmp(&right.0));
    Ok(RepoPlan {
        repo,
        commit,
        refs: ref_names(&options.refs)?,
        mode,
        sources,
        skipped,
    })
}

/// The ref names an ingest marks its scans with: trimmed, deduplicated, sorted.
/// An empty name is refused, because it would mark a scan for nothing.
fn ref_names(raw: &[String]) -> Result<Vec<String>> {
    let mut names = BTreeSet::new();
    for name in raw {
        let name = name.trim();
        if name.is_empty() {
            bail!("an empty --ref names no ref");
        }
        names.insert(name.to_owned());
    }
    Ok(names.into_iter().collect())
}

/// A commit value for an uncommitted tree: the tree's own content, digested.
pub fn worktree_commit(sources: &[(String, Vec<u8>)]) -> String {
    let mut entries: Vec<(String, String)> = sources
        .iter()
        .map(|(path, bytes)| (path.clone(), hex::encode(code::bytes_handle(bytes).raw)))
        .collect();
    entries.sort();
    let mut hasher = blake3::Hasher::new();
    for (path, handle) in entries {
        hasher.update(path.as_bytes());
        hasher.update(b"\0");
        hasher.update(handle.as_bytes());
        hasher.update(b"\n");
    }
    format!("worktree:{}", hasher.finalize().to_hex())
}

fn stage_refs(
    writer: &mut ingest::CodeImportWriter<&mut crate::storage::FacultyStore>,
    repo_handle: TextHandle,
    scan: Id,
    refs: &[String],
) -> Result<()> {
    // A ref is stamped onto its mark only when this scan is not already the
    // newest one marked with it, asked by scan id rather than a rebuilt mark
    // id, so an unchanged `main` re-ingested every fifteen minutes writes
    // nothing even when the scan or ref mark lives under an opaque id. When a
    // fresh seen time is needed, reuse the sole stored mark for `(scan, ref)`
    // if one exists; otherwise mint one from its core.
    for name in refs {
        let ref_handle = code::text_handle(name);
        if writer.newest_ref_scan(repo_handle, ref_handle) == Some(scan) {
            continue;
        }
        let mut stored_marks: Vec<Id> = find!(
            mark: Id,
            pattern!(writer.published(), [{ ?mark @
                metadata::tag: &KIND_REF_MARK,
                attrs::scan: scan,
                attrs::ref_name: ref_handle,
            }])
        )
        .chain(find!(
            mark: Id,
            pattern!(writer.staged(), [{ ?mark @
                metadata::tag: &KIND_REF_MARK,
                attrs::scan: scan,
                attrs::ref_name: ref_handle,
            }])
        ))
        .collect();
        stored_marks.sort();
        stored_marks.dedup();
        let mut mark_fragment = Fragment::empty();
        let mark = if let [existing_mark] = stored_marks[..] {
            existing_mark
        } else {
            let mark_core = code::ref_mark_core(scan, ref_handle);
            let mark = mark_core
                .root()
                .expect("ref mark core has one intrinsic root");
            let _ = mark_fragment.put::<blobencodings::UTF8String, _>(name.clone());
            mark_fragment += mark_core;
            mark
        };
        mark_fragment += code::ref_mark_seen(mark, crate::clock::point_now()?);
        writer.stage_fragment(mark_fragment)?;
    }

    Ok(())
}

fn ingest_repository(
    writer: &mut ingest::CodeImportWriter<&mut crate::storage::FacultyStore>,
    plan: RepoPlan,
    fresh_bindings: bool,
    git_parents: Option<&[Id]>,
) -> Result<(RepoIngest, Option<Id>)> {
    let repo_handle = code::text_handle(&plan.repo);
    let commit_handle = code::text_handle(&plan.commit);

    // Find an already-catalogued scan for `(repo, commit)` by what it says,
    // never by rebuilding an intrinsic id and checking whether that id exists:
    // whatever opaque id a scan was stored under, it is the same revision.
    // One row is a hit (reusing its id, observation time, and resolution
    // marks so an identical re-ingest writes nothing); none or several (which
    // one would be a guess) stages a fresh scan from its core.
    let mut stored_scans: Vec<Id> = find!(
        scan: Id,
        pattern!(writer.published(), [{ ?scan @
            metadata::tag: &KIND_SCAN,
            attrs::repo: repo_handle,
            attrs::commit: commit_handle,
        }])
    )
    .chain(find!(
        scan: Id,
        pattern!(writer.staged(), [{ ?scan @
            metadata::tag: &KIND_SCAN,
            attrs::repo: repo_handle,
            attrs::commit: commit_handle,
        }])
    ))
    .collect();
    stored_scans.sort();
    stored_scans.dedup();
    let scan = if let [existing] = stored_scans[..] {
        existing
    } else {
        let scan_core = code::scan_core(repo_handle, commit_handle);
        let scan = scan_core.root().expect("scan core has one intrinsic root");
        let already_annotated = exists!(
            (at: code::IntervalValue),
            pattern!(writer.published(), [{ scan @ metadata::created_at: ?at }])
        ) || exists!(
            (at: code::IntervalValue),
            pattern!(writer.staged(), [{ scan @ metadata::created_at: ?at }])
        );
        let mut scan_fragment = Fragment::empty();
        // The blobs behind both identity values still have to reach the pile.
        let mut carrier = Fragment::empty();
        let _ = carrier.put::<blobencodings::UTF8String, _>(plan.repo.clone());
        let _ = carrier.put::<blobencodings::UTF8String, _>(plan.commit.clone());
        scan_fragment += carrier;
        scan_fragment += scan_core;
        if !already_annotated {
            scan_fragment += code::scan_annotation(scan, crate::clock::point_now()?, &plan.mode);
        }
        writer.stage_fragment(scan_fragment)?;
        scan
    };
    if !exists!(
        (),
        pattern!(writer.published(), [{ scan @ attrs::extractor: &EXTRACTOR_RUST_SYN_V2 }])
    ) && !exists!(
        (),
        pattern!(writer.staged(), [{ scan @ attrs::extractor: &EXTRACTOR_RUST_SYN_V2 }])
    ) {
        writer.stage_fragment(code::scan_extractor_mark(scan))?;
    }

    let mut row = RepoIngest {
        repo: plan.repo.clone(),
        commit: plan.commit.clone(),
        refs: plan.refs.clone(),
        files_seen: plan.sources.len(),
        files_skipped: plan.skipped,
        ..RepoIngest::default()
    };

    // The unit each path is catalogued under, as found or staged below; the
    // binding producer takes these ids as given.
    let mut units: HashMap<String, Id> = HashMap::new();
    for (path, bytes) in &plan.sources {
        let Some(language) = Language::of_path(path) else {
            // Unreachable: the plan only collects paths with a language. Kept
            // as a skip rather than an unwrap, because a reader that cannot
            // model something ignores it.
            row.files_skipped += 1;
            continue;
        };
        let path_handle = code::text_handle(path);
        let content_handle = code::bytes_handle(bytes);

        // The unit already catalogued for these bytes at this path, found by
        // what it says, never by an id rebuilt from its core: whatever id it
        // was stored under, it is the same evidence. One row is a hit: no
        // parse at all, one Blake3 and one query per unchanged file. None, or
        // several (which one would be a guess), means the file is parsed and
        // its unit staged afresh.
        let mut stored: Vec<Id> = find!(
            unit: Id,
            pattern!(writer.published(), [{ ?unit @
                metadata::tag: &KIND_UNIT,
                attrs::repo: repo_handle,
                attrs::path: path_handle,
                crate::schemas::files::file::content: content_handle,
                attrs::extractor: &EXTRACTOR_RUST_SYN_V2,
            }])
        )
        .chain(find!(
            unit: Id,
            pattern!(writer.staged(), [{ ?unit @
                metadata::tag: &KIND_UNIT,
                attrs::repo: repo_handle,
                attrs::path: path_handle,
                crate::schemas::files::file::content: content_handle,
                attrs::extractor: &EXTRACTOR_RUST_SYN_V2,
            }])
        ))
        .collect();
        stored.sort();
        stored.dedup();
        if let [unit] = stored[..] {
            // Always assert membership: it is cheap, it converges, and it is
            // what makes a re-scan of an unchanged tree zero-growth rather
            // than absent.
            writer.stage_fragment(code::scan_holds(scan, unit))?;
            units.insert(path.clone(), unit);
            continue;
        }

        let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
        if extracted.parse_error.is_some() {
            row.parse_failures += 1;
        }
        row.files_parsed += 1;
        row.items += extracted.items.len();
        let (fragment, unit) = code::unit_fragment(&plan.repo, path, language, bytes, &extracted);
        writer.stage_fragment(fragment)?;
        writer.stage_fragment(code::scan_holds(scan, unit))?;
        units.insert(path.clone(), unit);

        if writer.delta_len() > MAX_STAGED_FACTS {
            if writer.commit_unit()?.is_some() {
                row.commits += 1;
            }
        }
    }

    // Rust bindings for `code def` / `code refs`, resolved over this scan's
    // files and staged into the same commit. A scan already resolved by this
    // law (an identical re-ingest) is skipped; one catalogued before the law
    // existed is resolved now. Goal f078f048.
    // Whether the scan is resolved is asked of the coverage marks themselves,
    // not of an id rebuilt from the mark's core.
    let resolved = exists!(
        (mark: Id),
        pattern!(writer.published(), [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUST_NAV_V1,
        }])
    ) || exists!(
        (mark: Id),
        pattern!(writer.staged(), [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: scan,
            attrs::resolver: &RESOLVER_RUST_NAV_V1,
        }])
    );
    if !resolved {
        use super::navigate::store::{stage_scan, Fresh};
        let report = if fresh_bindings {
            stage_scan(scan, &plan.sources, &units, &Fresh, |fragment| {
                writer.stage_fragment(fragment)
            })?
        } else {
            let catalogued = writer.catalogued();
            stage_scan(scan, &plan.sources, &units, &catalogued, |fragment| {
                writer.stage_fragment(fragment)
            })?
        };
        row.bindings = report.stored;
        row.binding_pass = Some(report);
    }

    stage_refs(writer, repo_handle, scan, &plan.refs)?;
    // Only the final publication attests that the whole tree was visited.
    // Pin exactly the units from Git, even if an earlier working-copy scan
    // of this commit carries additional observations.
    let mut tree = None;
    if let Some(parents) = git_parents {
        let observation = history::tree_fragment(scan, parents, &units, row.files_skipped);
        tree = observation.root();
        writer.stage_fragment(observation)?;
    }
    if writer.commit_unit()?.is_some() {
        row.commits += 1;
    }
    Ok((row, tree))
}

// ── read internals ──────────────────────────────────────────────────────

pub(crate) fn placements_of_item<P>(facts: &P, scan: Id, item: Id) -> Vec<code::Located>
where
    P: TriblePattern + ?Sized,
{
    find!(
        (placement: Id, unit: Id, range: code::SpanValue),
        pattern!(facts, [
            { scan @ crate::schemas::code::attrs::holds: ?unit },
            { ?placement @
                crate::schemas::code::attrs::unit: ?unit,
                crate::schemas::code::attrs::item: item,
                crate::schemas::code::attrs::source_range: ?range },
        ])
    )
    .map(|(placement, unit, range)| code::Located {
        item,
        placement,
        unit,
        range,
    })
    .collect()
}

/// Which scans answer this question.
///
/// With no selector this is, per repository, the scan most recently marked
/// `main`: lane commits are catalogued too, and whichever zooid committed last
/// must not become everyone's answer. A repository with no scan marked `main`
/// answers from its newest scan, and the scan's `chosen_as` says so. Either way
/// it is one scan per repository, the only default that does not silently mix
/// two revisions of the same file.
/// Every scan present in `facts` with its ref marks, plus the latest ref stamp map.
pub(crate) fn all_scans<R: BlobStoreGet>(
    facts: &FactArchive,
    texts: &mut Texts<'_, R>,
) -> Result<(Vec<ScanSummary>, BTreeMap<(String, Id), i128>)> {
    // One summary per scan: a scan observed on two machines carries two
    // `created_at` values, and the later one is when it was last seen.
    let mut by_id: BTreeMap<Id, ScanSummary> = BTreeMap::new();
    for row in code::projected_scans(facts) {
        let observed_at = interval_start(row.observed_at);
        if let Some(known) = by_id.get_mut(&row.id) {
            known.observed_at = known.observed_at.max(observed_at);
            continue;
        }
        by_id.insert(
            row.id,
            ScanSummary {
                id: row.id,
                repo: texts.get(row.repo)?,
                commit: texts.get(row.commit)?,
                observed_at,
                refs: Vec::new(),
                chosen_as: None,
            },
        );
    }

    // When each scan was last stamped with each ref it carries.
    let mut stamped: BTreeMap<(String, Id), i128> = BTreeMap::new();
    for row in code::projected_ref_marks(facts) {
        if !by_id.contains_key(&row.scan) {
            continue;
        }
        let at = code::interval_lower(row.at);
        stamped
            .entry((texts.get(row.ref_name)?, row.scan))
            .and_modify(|latest| *latest = (*latest).max(at))
            .or_insert(at);
    }
    for (name, scan) in stamped.keys() {
        if let Some(summary) = by_id.get_mut(scan) {
            summary.refs.push(name.clone());
        }
    }

    let mut all: Vec<ScanSummary> = by_id.into_values().collect();
    for scan in &mut all {
        scan.refs.sort();
    }
    Ok((all, stamped))
}

pub(crate) fn select_scans<R: BlobStoreGet>(
    facts: &FactArchive,
    texts: &mut Texts<'_, R>,
    filter: &Filter,
) -> Result<Vec<ScanSummary>> {
    let (mut all, stamped) = all_scans(facts, texts)?;
    if let Some(repo) = &filter.repo {
        all.retain(|scan| &scan.repo == repo);
    }

    let mut selected = match &filter.revision {
        Revision::Latest => {
            let marked = newest_for_ref(&all, &stamped, "main");
            let mut chosen: BTreeMap<String, ScanSummary> = BTreeMap::new();
            for scan in marked {
                chosen.insert(
                    scan.repo.clone(),
                    ScanSummary {
                        chosen_as: Some("main".to_owned()),
                        ..scan
                    },
                );
            }
            let mut newest: BTreeMap<String, ScanSummary> = BTreeMap::new();
            for scan in all {
                if chosen.contains_key(&scan.repo) {
                    continue;
                }
                newest
                    .entry(scan.repo.clone())
                    .and_modify(|current| {
                        if scan.observed_at > current.observed_at {
                            *current = scan.clone();
                        }
                    })
                    .or_insert(scan);
            }
            for (repo, scan) in newest {
                chosen.insert(
                    repo,
                    ScanSummary {
                        chosen_as: Some(
                            "newest observed; no scan of this repository is marked main".to_owned(),
                        ),
                        ..scan
                    },
                );
            }
            chosen.into_values().collect::<Vec<_>>()
        }
        Revision::Worktree => all
            .into_iter()
            .filter(|scan| scan.commit.starts_with("worktree:"))
            .collect(),
        Revision::Selector(selector) => {
            let (repo, revision) = match selector.split_once('@') {
                Some((repo, revision)) => (Some(repo), revision),
                None => (None, selector.as_str()),
            };
            let all = all
                .into_iter()
                .filter(|scan| repo.is_none_or(|repo| scan.repo == repo));
            if let Some(name) = revision.strip_prefix("ref:") {
                let all: Vec<ScanSummary> = all.collect();
                newest_for_ref(&all, &stamped, name)
                    .into_iter()
                    .map(|scan| ScanSummary {
                        chosen_as: Some(format!("ref:{name}")),
                        ..scan
                    })
                    .collect()
            } else {
                all.filter(|scan| {
                    if revision == "worktree" {
                        scan.commit.starts_with("worktree:")
                    } else {
                        scan.commit.starts_with(revision)
                    }
                })
                .collect()
            }
        }
    };
    selected.sort_by(|left, right| left.repo.cmp(&right.repo));
    Ok(selected)
}

/// Per repository, the scan most recently stamped with this ref. Equal stamps
/// go to the lower scan id, so every reader picks the same one.
fn newest_for_ref(
    scans: &[ScanSummary],
    stamped: &BTreeMap<(String, Id), i128>,
    name: &str,
) -> Vec<ScanSummary> {
    let mut newest: BTreeMap<&str, (i128, &ScanSummary)> = BTreeMap::new();
    for scan in scans {
        let Some(&at) = stamped.get(&(name.to_owned(), scan.id)) else {
            continue;
        };
        newest
            .entry(scan.repo.as_str())
            .and_modify(|current| {
                if at > current.0 || (at == current.0 && scan.id < current.1.id) {
                    *current = (at, scan);
                }
            })
            .or_insert((at, scan));
    }
    newest.into_values().map(|(_, scan)| scan.clone()).collect()
}

/// The lower bound of an observation interval.
///
/// A value this reader cannot decode sorts to the epoch rather than failing the
/// command: an undecodable timestamp on someone else's scan is not a reason to
/// refuse to answer a question about ours.
fn interval_start(interval: code::IntervalValue) -> Epoch {
    let bounds: std::result::Result<(i128, i128), _> = interval.try_from_inline();
    let lower = bounds.map(|(lower, _)| lower).unwrap_or(0);
    Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(lower))
}

/// The facts of one frozen Code observation over what is here, and the
/// foundations it could not load. A question answers from them; ingest and
/// share, which decide from what they do not see, read completely.
pub(crate) fn read_facts(observed: &Observed) -> Result<(FactArchive, Support)> {
    Ok(crate::storage::acquire_attached_facts_read(observed)
        .context("read Code facts")?
        .into_parts())
}

/// The notes beside an answer: the fact foundations that could not be
/// loaded, and an index's only where it misses a foundation the facts did
/// not, since an index stands on the same foundations.
pub(crate) fn read_notes(unread: &Support, indexes: &[Support]) -> Vec<String> {
    let mut notes: Vec<String> = crate::storage::unread_foundations_note("Code", unread)
        .into_iter()
        .collect();
    for index in indexes {
        if index.members().any(|member| !unread.contains(member)) {
            notes.extend(crate::storage::unread_foundations_note(
                "the Code search index",
                index,
            ));
        }
    }
    notes.dedup();
    notes
}

fn scan_extractor_label(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    scans: &[ScanSummary],
) -> Result<String> {
    let mut names = BTreeSet::new();
    for scan in scans {
        for handle in code::scan_extractor_names(facts, scan.id) {
            names.insert(texts.get(handle)?);
        }
    }
    if names.is_empty() {
        Ok(EXTRACTOR_RUST_SYN_V2_NAME.to_owned())
    } else {
        Ok(names.into_iter().collect::<Vec<_>>().join(", "))
    }
}

pub(crate) fn provenance(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    scans: &[ScanSummary],
    notes: &[String],
) -> Result<Provenance> {
    let mut units = 0;
    let mut placements = 0;
    for scan in scans {
        units += code::units_in_scan(facts, scan.id).len();
        placements += code::placement_count_in_scan(facts, scan.id);
    }
    let extractor = scan_extractor_label(facts, texts, scans)?;
    Ok(Provenance {
        scans: scans.to_vec(),
        units,
        placements,
        extractor,
        notes: notes.to_vec(),
    })
}

/// Assemble one display row for one surviving result.
///
/// This is render-time projection: it is built per result that already passed
/// the relation query, it is never cached, and it never outlives the call.
pub(crate) fn hit(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    scan: &ScanSummary,
    located: code::Located,
) -> Result<Hit> {
    let (repo, path) = match code::unit_location(facts, located.unit).into_iter().next() {
        Some((repo, path)) => (texts.get(repo)?, texts.get(path)?),
        None => (scan.repo.clone(), "?".to_owned()),
    };
    let row = code::item_row(facts, located.item).into_iter().next();
    let (line, _, end_line, _) = code::span_parts(located.range);
    Ok(Hit {
        item: located.item,
        unit: located.unit,
        repo,
        path,
        line,
        end_line,
        kind: row.map(|row| row.kind.name().to_owned()),
        visibility: row.map(|row| row.visibility.name().to_owned()),
        name: texts.first(code::item_names(facts, located.item))?,
        signature: texts.first(code::item_signature(facts, located.item))?,
        doc: texts.first(code::item_doc(facts, located.item))?,
        scan: scan.label(),
    })
}

pub(crate) fn keeps(hit: &Hit, filter: &Filter) -> bool {
    if let Some(kind) = &filter.kind {
        if hit.kind.as_deref() != Some(kind.as_str()) {
            return false;
        }
    }
    if let Some(repo) = &filter.repo {
        if &hit.repo != repo {
            return false;
        }
    }
    true
}

fn sort_hits(hits: &mut [Hit]) {
    hits.sort_by(|left, right| {
        left.repo
            .cmp(&right.repo)
            .then(left.path.cmp(&right.path))
            .then(left.line.cmp(&right.line))
    });
}

/// A spread line for an identifier common enough that a list means little.
///
/// A tool that says "0 hits" beautifully and "4,912 hits" identically has
/// learned nothing. `mentions` is unresolved, so above a threshold the honest
/// output is the shape of the answer plus what it cannot tell you.
fn spread_caveat(hits: &[Hit]) -> Option<String> {
    if hits.len() < 60 {
        return None;
    }
    let units: BTreeSet<(&str, &str)> = hits
        .iter()
        .map(|hit| (hit.repo.as_str(), hit.path.as_str()))
        .collect();
    let repos: BTreeSet<&str> = hits.iter().map(|hit| hit.repo.as_str()).collect();
    Some(format!(
        "{} item(s) across {} file(s) across {} repo(s). `mentions` is UNRESOLVED: \
these are declarations that spell this identifier, not resolved references to one \
definition, so a common name returns a list this catalogue cannot narrow.",
        hits.len(),
        units.len(),
        repos.len(),
    ))
}

/// Exact queries for name-similar declarations, rather than a fuzzy scan.
///
/// `LearnerBuilder` yields `Learner` and `Builder`; `snapshot_at` yields
/// `snapshot` and `at`. Each candidate is looked up exactly, so the near-miss
/// list costs a handful of constant-folded index probes rather than reading
/// thirty thousand names.
pub fn near_miss_candidates(name: &str) -> Vec<String> {
    let mut candidates: BTreeSet<String> = BTreeSet::new();

    let camel = split_camel(name);
    for window in 1..camel.len() {
        candidates.insert(camel[..window].concat());
        candidates.insert(camel[window..].concat());
    }
    for word in &camel {
        candidates.insert((*word).to_owned());
    }

    let snake: Vec<&str> = name.split('_').filter(|part| !part.is_empty()).collect();
    for window in 1..snake.len() {
        candidates.insert(snake[..window].join("_"));
        candidates.insert(snake[window..].join("_"));
    }
    for word in &snake {
        candidates.insert((*word).to_owned());
    }

    candidates.remove(name);
    candidates.retain(|candidate| candidate.len() >= 3);
    candidates.into_iter().collect()
}

fn split_camel(name: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    for character in name.chars() {
        if character.is_uppercase() && !current.is_empty() {
            words.push(std::mem::take(&mut current));
        }
        current.push(character);
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

fn resolve_item(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    scans: &[ScanSummary],
    selector: &str,
    filter: &Filter,
) -> Result<Id> {
    let trimmed = selector.trim();
    if trimmed
        .chars()
        .all(|character| character.is_ascii_hexdigit())
        && trimmed.len() >= 4
    {
        if let Ok(id) = crate::resolve_id_prefix(trimmed, code::all_item_ids(facts)) {
            return Ok(id);
        }
    }
    let handle = code::text_handle(trimmed);
    for scan in scans {
        for located in code::definitions_in_scan(facts, scan.id, handle) {
            if filter.kind.is_none() || keeps(&hit(facts, texts, scan, located)?, filter) {
                return Ok(located.item);
            }
        }
    }
    bail!("no catalogued item matches {selector:?}")
}

/// The declaration's own lines, sliced out of the exact unit it was placed in.
///
/// Addressing the unit rather than the path matters: two revisions of one file
/// are two units with the same path, and slicing the wrong one would print
/// lines that do not say what the reported line number says they do.
pub(crate) fn item_source(
    facts: &FactArchive,
    reader: &CodeReader,
    hit: &Hit,
) -> Result<Option<String>> {
    for handle in code::unit_content(facts, hit.unit) {
        let bytes: anybytes::Bytes = match reader.get(handle) {
            Ok(bytes) => bytes,
            Err(_) => continue,
        };
        let text = String::from_utf8_lossy(&bytes).into_owned();
        let start = hit.line.saturating_sub(1) as usize;
        let end = (hit.end_line as usize).min(text.lines().count());
        if start >= end {
            continue;
        }
        return Ok(Some(
            text.lines()
                .skip(start)
                .take(end - start)
                .collect::<Vec<_>>()
                .join("\n"),
        ));
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_camel_name_yields_its_head_and_tail_as_near_misses() {
        let candidates = near_miss_candidates("LearnerBuilder");
        assert!(candidates.contains(&"Learner".to_owned()), "{candidates:?}");
        assert!(candidates.contains(&"Builder".to_owned()));
        assert!(!candidates.contains(&"LearnerBuilder".to_owned()));
    }

    #[test]
    fn a_snake_name_yields_its_segments_as_near_misses() {
        let candidates = near_miss_candidates("snapshot_at");
        assert!(
            candidates.contains(&"snapshot".to_owned()),
            "{candidates:?}"
        );
    }

    #[test]
    fn a_worktree_commit_is_stable_for_the_same_tree() {
        let tree = vec![
            ("b.rs".to_owned(), b"two".to_vec()),
            ("a.rs".to_owned(), b"one".to_vec()),
        ];
        let reversed = vec![
            ("a.rs".to_owned(), b"one".to_vec()),
            ("b.rs".to_owned(), b"two".to_vec()),
        ];
        assert_eq!(worktree_commit(&tree), worktree_commit(&reversed));
        assert!(worktree_commit(&tree).starts_with("worktree:"));

        let changed = vec![
            ("a.rs".to_owned(), b"one".to_vec()),
            ("b.rs".to_owned(), b"three".to_vec()),
        ];
        assert_ne!(worktree_commit(&tree), worktree_commit(&changed));
    }

    #[test]
    fn a_revision_selector_defaults_to_the_newest_scan_per_repo() {
        assert_eq!(Revision::parse(None), Revision::Latest);
        assert_eq!(Revision::parse(Some("  ")), Revision::Latest);
        assert_eq!(Revision::parse(Some("worktree")), Revision::Worktree);
        assert_eq!(
            Revision::parse(Some("faculties@336a8765")),
            Revision::Selector("faculties@336a8765".to_owned())
        );
    }
}
