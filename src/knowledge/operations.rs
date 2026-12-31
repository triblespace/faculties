//! Direct resident Knowledge operations. Content arguments are literal strings.
//!
//! Views, payload acquisition and publication retain the existing frozen-query
//! boundaries. Only preparation is retried; model work, output and publication
//! remain outside that retry. Typst validation refuses external files, but is
//! still compiler execution: a hosted untrusted deployment needs independent
//! CPU/memory limits. Index and similar bind the WeMM model the environment names.

#[cfg(test)]
use crate::storage::FactRead;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write as _;
#[cfg(test)]
use std::fs;
use std::path::PathBuf;
use std::sync::OnceLock;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use crate::clock;
#[cfg(test)]
use crate::collection_names::open_configured;
use crate::files::{content_hash_hex, ContentHandle};
use crate::knowledge::{
    self as knowledge_model, EntryRecord, FrontierModel, LinkClass, LinkReference, RevisionDraft,
    RevisionRecord,
};
use crate::schemas::files::DEFAULT_SCOPE_ID as FILES_SCOPE_ID;
use crate::schemas::files::{file, KIND_FILE};
use crate::schemas::wiki::{self as schema, extract_link_targets};
use crate::storage::{
    read, AcquiringReader, FactArchive, FacultySnapshot, FacultyStore, Noted, Storage,
};
use anyhow::{anyhow, bail, Context, Result};
#[cfg(test)]
use hifitime::Epoch;
use triblespace::core::collection::latest::LatestIndex;
use triblespace::core::collection::{CollectionSnapshotExt, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;
#[cfg(feature = "wemm")]
use triblespace_search::nvfp4::ReconstructedCosines;

use crate::out::Out;

/// Trusted storage configuration, supplied by the application/launcher.
#[derive(Clone, Debug)]
pub struct Knowledge {
    storage: Storage,
    /// The writing persona (a Relations selector), recorded on every revision
    /// this writes as a persona authorship beside the signer's. `None`
    /// records none; never read from the environment here.
    writer: Option<String>,
}

/// An exact stored UTF-8 revision export, not a sensory presentation.
#[derive(Clone, Debug)]
pub struct Export {
    pub revision: Id,
    pub bytes: anybytes::Bytes,
}
impl Export {
    pub fn uri(&self) -> String {
        format!("knowledge:{:x}", self.revision)
    }
}

#[derive(Clone, Debug, Default)]
pub struct ListOptions {
    pub tags: Vec<String>,
    pub with_backlink_tag: Vec<String>,
    pub without_backlink_tag: Vec<String>,
    pub with_backlink_type: Vec<String>,
    pub without_backlink_type: Vec<String>,
    pub all: bool,
}

/// Resident import text; title is a fallback when content has no '= ' heading.
#[derive(Clone, Debug)]
pub struct ImportDocument {
    pub title: String,
    pub content: String,
}

/// One matching current revision reading, retaining its exact title/body.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub struct SearchHit {
    pub revision: String,
    pub title: String,
    pub title_handle: String,
    pub content: String,
    /// None means context was not requested, not that no body lines matched.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matching_lines: Option<Vec<String>>,
    /// BM25 relevance score (`1.0 * title + 0.5 * body`) in ranked mode; `None`
    /// in literal substring mode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub score: Option<f32>,
    pub fork: bool,
    pub open: crate::search::OpenTarget,
}

impl Knowledge {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }
    pub fn with_storage(storage: Storage) -> Self {
        Self {
            storage,
            writer: None,
        }
    }
    /// This Knowledge, recording `writer` as the author of each revision it
    /// writes: an authorship record naming that Relations person, beside the
    /// one naming the signing key. The revision's id is the same either way,
    /// since its identity author stays the key (schemas/wiki.rs). The
    /// persona is a cooperative claim, resolved to an active person or
    /// refused; `None` records none.
    pub fn by(&self, writer: Option<&str>) -> Self {
        Self {
            storage: self.storage.clone(),
            writer: writer.map(str::to_owned),
        }
    }
    /// Strict: every selected foundation is read, or the command refuses.
    /// For a write that supersedes the frontier it saw (edit, tag, archive,
    /// restore, revert, the importers), where a newer head held in a
    /// foundation that is away would be forked past without the writer
    /// knowing it, and for whole-collection exports a caller keeps.
    fn storage(&self) -> KnowledgeStorage<'_> {
        KnowledgeStorage {
            storage: &self.storage,
            notes: None,
            writer: self.writer.as_deref(),
        }
    }

    /// Over what is here: `operation` reads what this
    /// observation could load, and the answer carries a note naming each
    /// foundation it could not. Not finding something while one is away
    /// refuses with the note, rather than answering "none".
    fn read<T>(
        &self,
        operation: impl FnOnce(KnowledgeStorage<'_>) -> Result<T>,
    ) -> Result<Noted<T>> {
        let notes = std::cell::RefCell::new(Vec::new());
        let result = operation(KnowledgeStorage {
            storage: &self.storage,
            notes: Some(&notes),
            writer: self.writer.as_deref(),
        });
        let notes = notes.into_inner();
        match result {
            Ok(value) => Ok(Noted { value, notes }),
            Err(error) => Err(crate::storage::with_unread_notes(error, &notes)),
        }
    }
    pub fn create(&self, title: &str, content: &str, tags: &[String], force: bool) -> Result<Id> {
        self.create_noted(title, content, tags, force)
            .map(|created| created.value)
    }
    /// [`Self::create`], with the notes of what its read could not load. A
    /// new entry supersedes nothing, so it is written over what is here: its
    /// links and tags resolve against what this observation could load, and
    /// a link it cannot find while a foundation is away refuses with the
    /// note.
    pub fn create_noted(
        &self,
        title: &str,
        content: &str,
        tags: &[String],
        force: bool,
    ) -> Result<Noted<Id>> {
        self.read(|storage| cmd_create(storage, title.into(), content.into(), tags.to_vec(), force))
    }
    pub fn edit(
        &self,
        id: &str,
        content: Option<&str>,
        title: Option<&str>,
        tags: &[String],
        force: bool,
    ) -> Result<Id> {
        cmd_edit(
            self.storage(),
            id.into(),
            content.map(str::to_owned),
            title.map(str::to_owned),
            tags.to_vec(),
            force,
        )
    }
    pub fn show(&self, id: &str, exact: bool) -> Result<Noted<String>> {
        self.read(|storage| cmd_show(storage, id.into(), exact))
    }
    pub fn export(&self, id: &str, exact: bool) -> Result<Noted<Export>> {
        self.read(|storage| cmd_export(storage, id.into(), exact))
    }
    pub fn diff(&self, id: &str, from: Option<usize>, to: Option<usize>) -> Result<Noted<String>> {
        self.read(|storage| cmd_diff(storage, id.into(), from, to))
    }
    pub fn archive(&self, id: &str) -> Result<Option<Id>> {
        self.tag(id, "archived", true)
    }
    pub fn restore(&self, id: &str) -> Result<Option<Id>> {
        self.tag(id, "archived", false)
    }
    pub fn revert(&self, id: &str, to: usize) -> Result<Id> {
        cmd_revert(self.storage(), id.into(), to)
    }
    pub fn links(
        &self,
        id: Option<&str>,
        top: usize,
        strict: bool,
        out: &mut Out<'_>,
    ) -> Result<()> {
        let done =
            self.read(|storage| cmd_links(storage, id.map(str::to_owned), top, strict, out))?;
        deliver_notes(&done.notes, out)
    }
    pub fn list(&self, options: &ListOptions) -> Result<Noted<String>> {
        self.read(|storage| {
            cmd_list(
                storage,
                options.tags.clone(),
                options.with_backlink_tag.clone(),
                options.without_backlink_tag.clone(),
                options.with_backlink_type.clone(),
                options.without_backlink_type.clone(),
                options.all,
            )
        })
    }
    pub fn history(&self, id: &str) -> Result<Noted<String>> {
        self.read(|storage| cmd_history(storage, id.into()))
    }
    pub fn tag(&self, id: &str, name: &str, add: bool) -> Result<Option<Id>> {
        mutate_tags(self.storage(), id.into(), name, add)
    }
    pub fn tags(&self, out: &mut Out<'_>) -> Result<()> {
        let done = self.read(|storage| cmd_tag_list(storage, out))?;
        deliver_notes(&done.notes, out)
    }
    /// A tag is minted once per name over what is here: a name held only in
    /// a foundation that is away is minted again, as the same content-derived
    /// tag.
    pub fn mint_tag(&self, name: &str) -> Result<Id> {
        self.read(|storage| cmd_tag_mint(storage, name.into()))
            .map(|minted| minted.value)
    }
    /// Keyed attachment upkeep for Knowledge as the typed ML-DSA-44 node key:
    /// the explicitly configured collection, READ decided for the key, then
    /// its current frontier keyed-attached into the supersession index and
    /// the Succinct and Rank9 fact indexes. This is a direct library call; no
    /// operator command runs it. What it did not maintain is reported.
    pub fn maintain_keyed(&self) -> Result<crate::storage::KeyedUpkeep> {
        self.storage.with_keyed_store(|pile, signer, runtime| {
            let source =
                self.storage
                    .open_collection_read_keyed(pile, schema::DEFAULT_SCOPE_ID, signer)?;
            runtime.block_on(async {
                let latest = knowledge_model::latest_for_source(pile, source)?;
                crate::storage::seed_attached_keyed(pile, latest, signer).await?;
                crate::storage::ensure_downstream_keyed(pile, source, &[latest.handle()], signer)
                    .await
            })
        })
    }
    pub fn search(&self, query: &str, context: bool, all: bool) -> Result<Noted<String>> {
        self.search_with(query, context, all, false)
    }
    pub fn search_with(
        &self,
        query: &str,
        context: bool,
        all: bool,
        literal: bool,
    ) -> Result<Noted<String>> {
        self.read(|storage| cmd_search(storage, query.into(), context, all, literal))
    }
    pub fn search_hits(
        &self,
        query: &str,
        context: bool,
        all: bool,
    ) -> Result<crate::search::SourceRead<SearchHit>> {
        self.search_hits_with(query, context, all, false)
    }
    pub fn search_hits_with(
        &self,
        query: &str,
        context: bool,
        all: bool,
        literal: bool,
    ) -> Result<crate::search::SourceRead<SearchHit>> {
        search_hits(self.storage(), query, context, all, literal)
    }
    /// Register Knowledge's four BM25 covers (title/body word and trigram) and
    /// bring them up to date over what the pile holds; later Knowledge
    /// publications keep them current via `ensure_downstream`.
    pub fn index(&self) -> Result<[usize; 4]> {
        self.storage.scope(super::index::index)
    }
    /// Derive the WeMM rows the revisions' text is missing, with a model
    /// already bound: what `faculties maintain` runs whenever the pile grows.
    /// Writing a fragment never embeds.
    #[cfg(feature = "wemm")]
    pub fn derive_wemm(&self, session: &crate::wemm::Session) -> Result<crate::wemm::Derived> {
        session.derive_scope(
            &self.storage,
            schema::DEFAULT_SCOPE_ID,
            &content_attributes(),
        )
    }
    /// Rank current revisions by meaning under the model the environment
    /// names, as the resident maintainer embeds the query
    /// (`crate::wemm::resident`): this process binds no model.
    #[cfg(feature = "wemm")]
    pub fn similar(&self, query: &str) -> Result<Noted<String>> {
        self.similar_limited(query, DEFAULT_SIMILAR_LIMIT)
    }
    /// [`Self::similar`] with an explicit row cap (`0` means unlimited).
    #[cfg(feature = "wemm")]
    pub fn similar_limited(&self, query: &str, limit: usize) -> Result<Noted<String>> {
        let asked =
            crate::wemm::Asked::text(&self.storage, query, crate::wemm::resident::SIMILAR_WAIT)?;
        self.read(|storage| {
            cmd_similar(
                storage,
                crate::wemm::Scorer::Asked(&asked),
                query.into(),
                limit,
            )
        })
    }
    /// [`Self::similar`] with a model already bound in this process.
    #[cfg(feature = "wemm")]
    pub fn similar_with(
        &self,
        session: &crate::wemm::Session,
        query: &str,
    ) -> Result<Noted<String>> {
        self.similar_with_limited(session, query, DEFAULT_SIMILAR_LIMIT)
    }
    /// [`Self::similar_with`] with an explicit row cap (`0` means unlimited).
    #[cfg(feature = "wemm")]
    pub fn similar_with_limited(
        &self,
        session: &crate::wemm::Session,
        query: &str,
        limit: usize,
    ) -> Result<Noted<String>> {
        self.read(|storage| {
            cmd_similar(
                storage,
                crate::wemm::Scorer::Bound(session),
                query.into(),
                limit,
            )
        })
    }
    /// Every current revision's best WeMM cosine to `query`, highest first:
    /// the scores [`Self::similar_with`] prints the top of, for a host that
    /// colours the whole graph by them. The note names commits that have no
    /// rows yet, so a partial index is said rather than read as low scores.
    #[cfg(feature = "wemm")]
    pub fn similar_scores_with(
        &self,
        session: &crate::wemm::Session,
        query: &str,
    ) -> Result<(Vec<(f64, Id)>, Option<String>)> {
        similar_scores(self.storage(), crate::wemm::Scorer::Bound(session), query)
    }
    #[cfg(not(feature = "wemm"))]
    pub fn similar(&self, _query: &str) -> Result<Noted<String>> {
        crate::wemm_unavailable()
    }
    #[cfg(not(feature = "wemm"))]
    pub fn similar_limited(&self, _query: &str, _limit: usize) -> Result<Noted<String>> {
        crate::wemm_unavailable()
    }
    pub fn check(&self, compile: bool, out: &mut Out<'_>) -> Result<()> {
        let done = self.read(|storage| cmd_check(storage, compile, out))?;
        deliver_notes(&done.notes, out)
    }
    pub fn fix_truncated(&self, input: &str, out: &mut Out<'_>) -> Result<()> {
        cmd_fix_truncated(self.storage(), input.into(), out)
    }
    /// A lint that only reports reads what is here; `--fix` rewrites entries,
    /// so it supersedes what it saw and stays strict.
    pub fn lint(&self, fix: bool, check: bool, out: &mut Out<'_>) -> Result<()> {
        if fix {
            return cmd_lint(self.storage(), fix, check, out);
        }
        let done = self.read(|storage| cmd_lint(storage, fix, check, out))?;
        deliver_notes(&done.notes, out)
    }
    pub fn import_texts(&self, documents: Vec<ImportDocument>, tags: &[String]) -> Result<Vec<Id>> {
        cmd_import(self.storage(), documents, tags.to_vec())
    }
    /// Replay a translated foreign history; see [`ImportPlan`].
    pub fn import_plan(&self, plan: ImportPlan, tags: &[String]) -> Result<PlanReport> {
        cmd_import_plan(
            self.storage(),
            plan,
            tags.to_vec(),
            PlanMode::PerCommit,
            None,
        )
    }

    /// Stage the full plan before publishing its Files and Knowledge fragments.
    /// Native revision identities and source provenance match per-commit replay.
    pub fn import_plan_batched(&self, plan: ImportPlan, tags: &[String]) -> Result<PlanReport> {
        cmd_import_plan(self.storage(), plan, tags.to_vec(), PlanMode::Batched, None)
    }
    /// Bind a translated plan to its exact source bundle and import both.
    pub fn import_plan_with_source(
        &self,
        mut plan: ImportPlan,
        tags: &[String],
        name: &str,
        bytes: anybytes::Bytes,
    ) -> Result<(Id, PlanReport)> {
        let (file, id, _) = crate::files::operations::stage_byte_import(
            bytes,
            name,
            "application/octet-stream",
            &[],
            name,
        )?;
        if plan.bundle.is_some_and(|original| original != id) {
            anyhow::bail!("translated plan names a different source bundle");
        }
        plan.bundle = Some(id);
        let report = cmd_import_plan(
            self.storage(),
            plan,
            tags.to_vec(),
            PlanMode::Batched,
            Some(file),
        )?;
        Ok((id, report))
    }

    /// Reuse the source occurrence of an article imported by an earlier Gollum renderer.
    pub fn import_gollum_plan(&self, plan: ImportPlan, tags: &[String]) -> Result<PlanReport> {
        cmd_import_plan(self.storage(), plan, tags.to_vec(), PlanMode::Gollum, None)
    }

    pub fn export_all(&self) -> Result<Vec<(Id, String)>> {
        cmd_batch_export(self.storage())
    }
    pub fn import_revisions(&self, imports: Vec<(Id, String)>) -> Result<()> {
        cmd_batch_import(self.storage(), imports)
    }
    /// Republish one exact revision of this Knowledge's workspace into
    /// `destination`'s, with only the opted-in history, links and files.
    pub fn transfer(
        &self,
        destination: &Knowledge,
        revision: Id,
        options: TransferOptions,
    ) -> Result<TransferReport> {
        transfer::transfer(&self.storage, &destination.storage, revision, options)
    }
}

#[derive(Clone, Copy)]
struct KnowledgeStorage<'a> {
    storage: &'a Storage,
    /// Where a read over what is here leaves the notes of what it could not
    /// load; `None` reads strictly, refusing an observation that misses a
    /// foundation ([`Knowledge::storage`]).
    notes: Option<&'a std::cell::RefCell<Vec<String>>>,
    /// The writing persona's selector, for [`stage_revision`]'s persona
    /// authorship; `None` writes none.
    writer: Option<&'a str>,
}

/// Deliver the notes of what a read could not load beside its answer.
pub(super) fn deliver_notes(notes: &[String], out: &mut Out<'_>) -> Result<()> {
    for note in notes {
        out.note(note.clone())?;
    }
    Ok(())
}

/// Deliver a text answer and the notes of what its read could not load.
pub(super) fn noted_text(answer: Noted<String>, out: &mut Out<'_>) -> Result<()> {
    deliver_notes(&answer.notes, out)?;
    out.text(answer.value)
}

#[derive(Clone)]
struct KnowledgeView {
    source: triblespace::core::collection::CollectionHandle,
    facts: FactArchive,
    reader: FacultySnapshot,
    latest: LatestIndex,
    search_covers: Option<super::index::SearchCovers>,
}

impl KnowledgeStorage<'_> {
    #[cfg(test)]
    fn with_pile<T>(
        &self,
        f: impl FnOnce(
            &mut FacultyStore,
            &ed25519_dalek::SigningKey,
            &std::sync::Arc<tokio::runtime::Runtime>,
        ) -> Result<T>,
    ) -> Result<T> {
        self.storage
            .with_store(|pile, signer, runtime| f(pile, signer, runtime))
    }

    /// Freeze the query relations once, then acquire only selected payloads
    /// while preparing a result. Output, model work, and publication belong
    /// after this returns: only the pure preparation may be retried.
    fn views<T>(
        &self,
        scopes: &[(Id, &str)],
        prepare: impl FnMut(&KnowledgeView, &[FactArchive]) -> Result<T>,
    ) -> Result<T> {
        self.views_with_search(scopes, None, prepare)
    }

    fn views_with_search<T>(
        &self,
        scopes: &[(Id, &str)],
        search_need: Option<super::index::Need>,
        prepare: impl FnMut(&KnowledgeView, &[FactArchive]) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let source = self.storage.open_collection_read_as(
                pile,
                schema::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let mut auxiliaries = Vec::with_capacity(scopes.len());
            for &(scope, label) in scopes {
                let collection = self
                    .storage
                    .open_collection_read_as(pile, scope, &node, runtime)?;
                auxiliaries.push((collection, label));
            }
            views_in_with_search(
                pile,
                source,
                &auxiliaries,
                runtime,
                self.notes,
                search_need,
                prepare,
            )
        })
    }

    fn view<T>(&self, mut prepare: impl FnMut(&KnowledgeView) -> Result<T>) -> Result<T> {
        self.views(&[], |knowledge, _| prepare(knowledge))
    }

    fn search_view<T>(
        &self,
        need: super::index::Need,
        mut prepare: impl FnMut(&KnowledgeView) -> Result<T>,
    ) -> Result<T> {
        self.views_with_search(&[], Some(need), |knowledge, _| prepare(knowledge))
    }

    fn view_with_scope<T>(
        &self,
        scope: Id,
        label: &str,
        mut prepare: impl FnMut(&KnowledgeView, &FactArchive) -> Result<T>,
    ) -> Result<T> {
        self.views(&[(scope, label)], |knowledge, facts| {
            prepare(knowledge, &facts[0])
        })
    }

    fn publish(&self, fragment: Fragment) -> Result<crate::storage::Commit> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_write_as(
                writer.store(),
                schema::DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            let commit = writer
                .commit_command(collection, fragment, "Knowledge", "knowledge show", runtime)
                .context("publish Knowledge fragment")?;
            runtime
                .block_on(async {
                    let latest = knowledge_model::latest_for_source(writer.store(), collection)?;
                    writer.ensure_downstream_with(collection, latest).await
                })
                .context(
                    "Knowledge fragment was committed, but ensuring its derived views failed",
                )?;
            Ok(commit)
        })
    }

    fn author_fragment(&self) -> Result<(Fragment, Id)> {
        Ok(knowledge_model::node_author_record(
            self.storage.node_key()?.author(),
        ))
    }
}

/// Preparation selects stored facts and latest-state support once, acquiring
/// selected cover payloads and then the bodies the operation actually reads. It
/// does not replace either selected view after a cache fill. An edit therefore
/// supersedes the frontier it saw; later delivered revisions may branch that
/// entry's history, which is what a monotone store is for.
fn views_in<T>(
    pile: &mut FacultyStore,
    knowledge_source: Collection<blobencodings::SimpleArchive>,
    scopes: &[(Collection<blobencodings::SimpleArchive>, &str)],
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    notes: Option<&std::cell::RefCell<Vec<String>>>,
    prepare: impl FnMut(&KnowledgeView, &[FactArchive]) -> Result<T>,
) -> Result<T> {
    views_in_with_search(
        pile,
        knowledge_source,
        scopes,
        runtime,
        notes,
        None,
        prepare,
    )
}

fn views_in_with_search<T>(
    pile: &mut FacultyStore,
    knowledge_source: Collection<blobencodings::SimpleArchive>,
    scopes: &[(Collection<blobencodings::SimpleArchive>, &str)],
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    notes: Option<&std::cell::RefCell<Vec<String>>>,
    search_need: Option<super::index::Need>,
    mut prepare: impl FnMut(&KnowledgeView, &[FactArchive]) -> Result<T>,
) -> Result<T> {
    let knowledge_succinct = pile
        .attach(knowledge_source, simple_to_succinct())
        .context("register Knowledge Succinct collection")?;
    let knowledge_rank9 = pile
        .attach(knowledge_source, raw_to_rank9(knowledge_succinct))
        .context("register Knowledge Rank9 collection")?;
    let latest = knowledge_model::latest_for_source(pile, knowledge_source)?;
    let search_pair = search_need
        .map(|need| super::index::attach_pair(pile, knowledge_source, need))
        .transpose()?;
    let mut auxiliaries = Vec::with_capacity(scopes.len());
    for &(source, label) in scopes {
        let succinct = pile
            .attach(source, simple_to_succinct())
            .with_context(|| format!("register {label} Succinct collection"))?;
        let rank9 = pile
            .attach(source, raw_to_rank9(succinct))
            .with_context(|| format!("register {label} Rank9 collection"))?;
        auxiliaries.push((rank9, label));
    }
    // Facts and latest are selected at one store boundary; their fixed
    // residuals are read below without running publication or maintenance.
    let reader = pile
        .snapshot()
        .context("freeze Knowledge and auxiliary snapshot")?;
    let acquiring = AcquiringReader::new(reader.clone(), runtime.clone());
    let observed_facts = acquiring
        .attached_acquiring(knowledge_rank9)
        .context("observe Knowledge fact collection")?;
    let observed_latest = acquiring
        .attached_acquiring(latest)
        .context("observe Knowledge supersession index")?;
    // This is the history this observation knows, not a globally complete
    // history. Read the stored cover and report every uncovered foundation;
    // resident raw bytes do not make a pending attachment visible.
    // An unseen later commit can still branch an edit's history. The edit
    // ensures its own images after it commits.
    //
    // With a notes sink the read is over the stored cover instead: a foundation
    // still awaiting a usable attachment is named in a note, not refused.
    let mut unread_notes = Vec::new();
    let mut keep =
        |unread: triblespace::core::collection::Support<blobencodings::SimpleArchive>,
         label: &str|
         -> Result<()> {
            if notes.is_none() && !unread.is_empty() {
                return Err(crate::storage::IncompleteAttachedRead { unread }.into());
            }
            unread_notes.extend(crate::storage::unread_foundations_note(label, &unread));
            Ok(())
        };
    let (facts, unread_facts) = crate::storage::acquire_attached_facts_read(&observed_facts)
        .context("read Knowledge fact collection")?
        .into_parts();
    // Read stored latest membership independently. A revision without a
    // usable attachment stays unread; name its gap separately only when the
    // facts' note does not already cover it (strict reads check both).
    let latest = observed_latest
        .view::<LatestIndex>()
        .context("read Knowledge supersession index")?;
    let unread_latest = observed_latest.residual().clone();
    let latest_beyond_facts = unread_latest
        .members()
        .any(|member| !unread_facts.contains(member));
    keep(unread_facts.clone(), "Knowledge")?;
    if latest_beyond_facts || notes.is_none() {
        keep(unread_latest, "Knowledge supersession index")?;
    }
    let mut seen_aux: HashMap<
        _,
        (
            FactArchive,
            triblespace::core::collection::Support<blobencodings::SimpleArchive>,
        ),
    > = HashMap::new();
    let mut auxiliary_facts = Vec::with_capacity(auxiliaries.len());
    for (rank9, label) in &auxiliaries {
        if *rank9 == knowledge_rank9 {
            keep(unread_facts.clone(), label)?;
            auxiliary_facts.push(facts.clone());
        } else if let Some((cached_facts, cached_unread)) = seen_aux.get(rank9) {
            keep(cached_unread.clone(), label)?;
            auxiliary_facts.push(cached_facts.clone());
        } else {
            let (aux_facts, unread) = crate::storage::acquire_facts_read(&acquiring, *rank9)
                .with_context(|| format!("read {label} fact collection"))?
                .into_parts();
            keep(unread.clone(), label)?;
            seen_aux.insert(*rank9, (aux_facts.clone(), unread));
            auxiliary_facts.push(aux_facts);
        }
    }
    if let Some(sink) = notes {
        let mut sink = sink.borrow_mut();
        for note in unread_notes {
            if !sink.contains(&note) {
                sink.push(note);
            }
        }
    }
    let search_covers = search_pair
        .as_ref()
        .map(|pair| super::index::complete_covers(&acquiring, pair))
        .transpose()?
        .flatten();
    let mut view = KnowledgeView {
        source: knowledge_source.handle(),
        facts,
        reader,
        latest,
        search_covers,
    };
    let snapshot = view.reader.clone();
    runtime.block_on(read(pile, &snapshot, |reader| {
        // New bytes may be resident, but the fact archives and latest relation
        // never select a newer frontier during payload preparation.
        view.reader = reader.clone();
        prepare(&view, &auxiliary_facts)
    }))
}

fn now_interval() -> Result<Inline<inlineencodings::NsTAIInterval>> {
    clock::point_now()
}

fn entry_label(entry: &EntryRecord) -> String {
    format!("{:x}", entry.label())
}

/// Every id the CLI accepts. A revision, and nothing else: the legacy anchor
/// stopped being a selector on 2026-08-18, so an anchor id now matches nothing
/// rather than silently naming whatever text is current.
fn all_selectors<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    knowledge_model::revision_ids(facts)
}

fn resolve_prefix<P: TriblePattern>(facts: &P, raw: &str) -> Result<Id> {
    let clean = raw.trim().to_ascii_lowercase();
    if clean.is_empty() || clean.len() > 32 || !clean.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        bail!("invalid Knowledge selector '{raw}'");
    }
    let candidates = all_selectors(facts);
    let matches: Vec<Id> = candidates
        .into_iter()
        .filter(|id| format!("{id:x}").starts_with(&clean))
        .collect();
    match matches.as_slice() {
        [] => bail!("no Knowledge id matches '{raw}'"),
        [only] => Ok(*only),
        many => bail!("ambiguous Knowledge id '{raw}' ({} matches)", many.len()),
    }
}

/// Resolve a selector to the revisions a command should act on.
///
/// `follow_frontier` is the read-side policy: true asks the ENTRY what it says
/// now — which may be several heads on a fork — and false pins the one named
/// revision. Mutations resolve exact here and then join the whole frontier
/// through [`mutation_entry`], so a write already follows the entry no matter
/// which member id it is handed.
///
/// An entry the latest index names no current state for (every member is
/// superseded: a supersedes cycle, or a claim from outside the Knowledge) has
/// nothing to follow to, so the named revision itself is the answer.
fn selector_revisions(
    view: &KnowledgeView,
    selector: Id,
    follow_frontier: bool,
) -> Result<Vec<RevisionRecord>> {
    selector_revisions_in(&view.facts, &view.latest, selector, follow_frontier)
}

fn selector_revisions_in<P: TriblePattern>(
    facts: &P,
    latest: &LatestIndex,
    selector: Id,
    follow_frontier: bool,
) -> Result<Vec<RevisionRecord>> {
    let revisions = knowledge_model::revision_records(facts, selector);
    if revisions.is_empty() {
        bail!("unknown Knowledge selector {selector:x}");
    }
    let frontier = if follow_frontier {
        knowledge_model::entry(facts, latest, selector)
            .expect("queryable revision belongs to one entry")
            .frontier
    } else {
        Vec::new()
    };
    Ok(if frontier.is_empty() {
        revisions
    } else {
        frontier
    })
}

fn mutation_entry(view: &KnowledgeView, raw: &str) -> Result<EntryRecord> {
    let selector = resolve_prefix(&view.facts, raw)?;
    knowledge_model::entry(&view.facts, &view.latest, selector)
        .ok_or_else(|| anyhow!("unknown Knowledge selector {selector:x}"))
}

fn read_string(reader: &PileSnapshot, handle: schema::TextHandle) -> Result<String> {
    knowledge_model::read_text(reader, handle)
}

fn tag_name<P: TriblePattern>(facts: &P, reader: &PileSnapshot, id: Id) -> Result<String> {
    let mut names = BTreeSet::new();
    for handle in find!(
        handle: schema::TextHandle,
        pattern!(facts, [{ id @ metadata::name: ?handle }])
    ) {
        names.insert(read_string(reader, handle)?);
    }
    Ok(if names.is_empty() {
        schema::TAG_SPECS
            .iter()
            .find_map(|(known, label)| (*known == id).then_some((*label).to_owned()))
            .unwrap_or_else(|| format!("{id:x}"))
    } else {
        names.into_iter().collect::<Vec<_>>().join(" / ")
    })
}

fn tag_ids_named<P: TriblePattern>(
    facts: &P,
    reader: &PileSnapshot,
    wanted: &str,
) -> Result<BTreeSet<Id>> {
    let wanted = wanted.trim().to_lowercase();
    let used_tags = knowledge_model::used_revision_tag_ids(facts);
    let mut ids = BTreeSet::new();
    for (id, handle) in find!(
        (id: Id, handle: schema::TextHandle),
        pattern!(facts, [{ ?id @ metadata::name: ?handle }])
    ) {
        if !knowledge_model::is_tag_entity_in_used(&used_tags, id, handle) {
            continue;
        }
        if read_string(reader, handle)?.to_lowercase() == wanted {
            ids.insert(id);
        }
    }
    Ok(ids)
}

fn format_tags_cached<P: TriblePattern>(
    facts: &P,
    reader: &PileSnapshot,
    tags: &BTreeSet<Id>,
    cache: &mut HashMap<Id, String>,
) -> Result<String> {
    if tags.is_empty() {
        return Ok(String::new());
    }
    let mut names = Vec::with_capacity(tags.len());
    for tag in tags {
        if let Some(cached) = cache.get(tag) {
            names.push(cached.clone());
        } else {
            let resolved = tag_name(facts, reader, *tag)?;
            cache.insert(*tag, resolved.clone());
            names.push(resolved);
        }
    }
    Ok(format!(" [{}]", names.join(", ")))
}

fn format_tags<P: TriblePattern>(
    facts: &P,
    reader: &PileSnapshot,
    tags: &BTreeSet<Id>,
) -> Result<String> {
    let mut cache = HashMap::new();
    format_tags_cached(facts, reader, tags, &mut cache)
}

fn is_spec_tag_id(id: Id) -> bool {
    schema::TAG_SPECS.iter().any(|(spec_id, _)| *spec_id == id)
}

fn spec_tag_id(normalized: &str) -> Option<Id> {
    schema::TAG_SPECS
        .iter()
        .find_map(|(spec_id, label)| (*label == normalized).then_some(*spec_id))
}

fn eligible_tag_ids(ids: &BTreeSet<Id>, normalized: &str) -> BTreeSet<Id> {
    let own_spec = spec_tag_id(normalized);
    ids.iter()
        .copied()
        .filter(|&id| !is_spec_tag_id(id) || own_spec == Some(id))
        .collect()
}

fn choose_tag_id(
    existing: Option<&BTreeSet<Id>>,
    normalized: &str,
) -> Result<(Id, Option<Fragment>)> {
    if normalized.is_empty() {
        bail!("Knowledge tag name must not be empty");
    }
    if let Some(spec_id) = spec_tag_id(normalized) {
        if existing.is_some_and(|ids| ids.contains(&spec_id)) {
            return Ok((spec_id, None));
        }
        let (record, _, _) = knowledge_model::tag_record(normalized)?;
        return Ok((spec_id, Some(record)));
    }
    if let Some(id) = existing.and_then(|ids| ids.iter().copied().find(|&id| !is_spec_tag_id(id))) {
        return Ok((id, None));
    }
    let (record, id, _) = knowledge_model::tag_record(normalized)?;
    Ok((id, Some(record)))
}

fn resolve_tags<P: TriblePattern>(
    facts: &P,
    reader: &PileSnapshot,
    names: &[String],
    fragment: &mut Fragment,
) -> Result<BTreeSet<Id>> {
    if names.is_empty() {
        return Ok(BTreeSet::new());
    }
    let used_tags = knowledge_model::used_revision_tag_ids(facts);
    let mut by_name: BTreeMap<String, BTreeSet<Id>> = BTreeMap::new();
    for (id, handle) in find!(
        (id: Id, handle: schema::TextHandle),
        pattern!(facts, [{ ?id @ metadata::name: ?handle }])
    ) {
        if !knowledge_model::is_tag_entity_in_used(&used_tags, id, handle) {
            continue;
        }
        by_name
            .entry(read_string(reader, handle)?.to_lowercase())
            .or_default()
            .insert(id);
    }
    let mut out = BTreeSet::new();
    for raw in names {
        let name = raw.trim().to_lowercase();
        if name.is_empty() {
            continue;
        }
        let (id, record) = choose_tag_id(by_name.get(&name), &name)?;
        if let Some(record) = record {
            *fragment += record;
            by_name.entry(name).or_default().insert(id);
        }
        out.insert(id);
    }
    Ok(out)
}

fn agreed<T: Clone + Eq>(
    entry: &EntryRecord,
    field: impl Fn(&RevisionRecord) -> T,
    name: &str,
) -> Result<T> {
    let first = entry.frontier.first().expect("entry frontier is non-empty");
    let value = field(first);
    if entry
        .frontier
        .iter()
        .skip(1)
        .any(|head| field(head) != value)
    {
        bail!("entry frontier disagrees on {name}; supply a complete resolution explicitly");
    }
    Ok(value)
}

fn stage_revision(
    storage: KnowledgeStorage<'_>,
    fragment: &mut Fragment,
    entry: Option<&EntryRecord>,
    title: String,
    content: String,
    tags: BTreeSet<Id>,
) -> Result<Id> {
    let (author_fragment, author) = storage.author_fragment()?;
    *fragment += author_fragment;
    let writer = storage
        .writer
        .map(|writer| crate::relations::operations::resolve_writer(storage.storage, writer))
        .transpose()
        .context("resolve the revision's writer")?;
    let predecessors = entry
        .map(|entry| entry.frontier.iter().map(|head| head.id).collect())
        .unwrap_or_default();
    let authored_at = now_interval()?;
    let (record, revision) = knowledge_model::revision_record(RevisionDraft {
        title,
        content,
        tags,
        predecessors,
        author,
        authored_at,
    })?;
    *fragment += record;
    // Who wrote it, beside the signer: the revision's identity author is the
    // signing key, which every zooid on a host shares, so the persona is a
    // second authorship observation of the same act, never part of the id.
    if let Some(writer) = writer {
        *fragment += schema::authorship_fragment(revision, Some(writer), Some(authored_at))
            .expect("a persona authorship is non-empty");
    }
    Ok(revision)
}

fn known_link_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    all_selectors(facts)
}

/// The hex token of every `#link("<scheme>:...")` target in `content`, past
/// an optional `kind:` qualifier. Only link targets are checked: a bare
/// `<scheme>:` token in prose or code is not a link, and [`lint_fix`] has
/// already turned every Markdown `[label](<scheme>:...)` into one.
fn link_targets<'a>(content: &'a str, scheme: &str) -> Vec<&'a str> {
    let re = regex::Regex::new(&format!(
        r#"#link\("{scheme}:(?:[A-Za-z_][A-Za-z0-9_]*:)?([0-9A-Fa-f]+)""#
    ))
    .unwrap();
    re.captures_iter(content)
        .map(|captures| captures.get(1).expect("one capture group").as_str())
        .collect()
}

/// Every page link as written: its scheme, and the token past an optional kind.
fn page_links(content: &str) -> Vec<(&str, &str)> {
    static LINK: OnceLock<regex::Regex> = OnceLock::new();
    LINK.get_or_init(|| {
        regex::Regex::new(r#"#link\("(wiki|knowledge):(?:[A-Za-z_][A-Za-z0-9_]*:)?([0-9A-Fa-f]+)""#)
            .unwrap()
    })
    .captures_iter(content)
    .map(|m| (m.get(1).unwrap().as_str(), m.get(2).unwrap().as_str()))
    .collect()
}

fn validate_links<P: TriblePattern>(content: &str, facts: &P, allow_dangling: bool) -> Result<()> {
    let known = known_link_ids(facts);
    let mut failures = Vec::new();
    for (scheme, token) in page_links(content) {
        if token.len() != 32 {
            failures.push(format!("truncated link {scheme}:{token}"));
        } else if let Some(id) = Id::from_hex(token) {
            if !known.contains(&id) && !allow_dangling {
                failures.push(format!("broken link {scheme}:{token}"));
            }
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!(
            "Knowledge link validation failed:\n  {}",
            failures.join("\n  ")
        )
    }
}

/// A content handle is commonly shown cut to this many hex digits.
const TRUNCATED_DISPLAY_DIGITS: usize = 8;

/// Check every `files:` link target against the Files catalog at write time.
///
/// Only [`link_targets`] are checked. A complete content handle passes only when
/// some file record carries it. That is catalog presence, not body residency:
/// a catalog commit syncs as a record before its bytes, so a file whose bytes
/// have not arrived is still a real file. A handle typed from a truncated display keeps its true prefix
/// and invents the rest, so the refusal names the one catalog handle sharing
/// the longest prefix, when exactly one does and the prefix is at least as
/// long as a truncated display, and never rewrites the link.
/// Entity ids stay direct, as in [`crate::files::resolve_reference`]. A short
/// selector that survived [`lint_fix`] matched nothing or several things.
fn validate_file_links<P: TriblePattern>(
    content: &str,
    files: Option<&P>,
    allow_dangling: bool,
) -> Result<()> {
    let mut failures = Vec::new();
    for token in link_targets(content, "files") {
        let token = token.to_ascii_lowercase();
        match (token.len(), files) {
            (32, _) => {}
            (64, _) if allow_dangling => {}
            (64, None) => failures.push(format!(
                "cannot check files:{token} without the Files collection"
            )),
            (64, Some(files)) => {
                let hash = inlineencodings::Hash::<inlineencodings::Blake3>::from_hex(&token)
                    .map_err(|_| anyhow!("invalid content hash '{token}'"))?;
                let handle: ContentHandle = inlineencodings::Handle::from_hash(hash);
                if exists!(
                    (),
                    pattern!(files, [{
                        _?file @ metadata::tag: &KIND_FILE,
                        file::content: &handle,
                    }])
                ) {
                    continue;
                }
                let mut nearest = BTreeSet::new();
                let mut shared = 0;
                for content in find!(
                    content: ContentHandle,
                    pattern!(files, [{
                        _?file @ metadata::tag: &KIND_FILE,
                        file::content: ?content,
                    }])
                ) {
                    let hex = content_hash_hex(content);
                    let common = hex
                        .bytes()
                        .zip(token.bytes())
                        .take_while(|(left, right)| left == right)
                        .count();
                    if common > shared {
                        shared = common;
                        nearest.clear();
                    }
                    if common == shared && common > 0 {
                        nearest.insert(hex);
                    }
                }
                match nearest.len() {
                    1 if shared >= TRUNCATED_DISPLAY_DIGITS => failures.push(format!(
                        "files:{token} names no cataloged file; files:{} shares its first {shared} hex digits",
                        nearest.first().expect("one nearest handle")
                    )),
                    _ => failures.push(format!("files:{token} names no cataloged file")),
                }
            }
            (_, None) => failures.push(format!("truncated link files:{token}")),
            (_, Some(files)) => match crate::files::resolve_reference(files, &token) {
                Ok(reference) => failures.push(format!(
                    "truncated link files:{token} (expands to files:{})",
                    reference.hex()
                )),
                Err(error) => failures.push(format!("truncated link files:{token}: {error}")),
            },
        }
    }
    if failures.is_empty() {
        Ok(())
    } else {
        bail!("Files link validation failed:\n  {}", failures.join("\n  "))
    }
}

struct ReferenceResolver<'a, P: TriblePattern> {
    knowledge: &'a P,
    files: Option<&'a P>,
}

impl<P: TriblePattern> Copy for ReferenceResolver<'_, P> {}

impl<P: TriblePattern> Clone for ReferenceResolver<'_, P> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<P: TriblePattern> ReferenceResolver<'_, P> {
    fn expand(&self, scheme: &str, rest: &str) -> Result<String> {
        match scheme {
            // A Knowledge reference names a REVISION: immutable, pinned to the text
            // its author read. Legacy anchors resolved here until 2026-08-18 —
            // `knowledge lint` rewrote every anchor reference in the corpus to the
            // anchor's then-current head first — and now an anchor id simply
            // does not resolve, so a reference that survives is left as it is
            // and `knowledge check` reports it broken rather than following it.
            "wiki" | "knowledge" => {
                let (kind, hex) = split_typed(rest);
                Ok(format!("{kind}{:x}", resolve_prefix(self.knowledge, hex)?))
            }
            "files" => {
                if rest.contains(':') {
                    bail!("files references do not have typed targets");
                }
                let clean = rest.trim().to_ascii_lowercase();
                let reference = match self.files {
                    Some(files) => crate::files::resolve_reference(files, &clean),
                    None if clean.len() == 32 || clean.len() == 64 => {
                        crate::files::resolve_reference(&TribleSet::new(), &clean)
                    }
                    None => {
                        bail!("cannot resolve short files selector without the Files collection")
                    }
                }?;
                Ok(reference.hex())
            }
            _ => bail!("unknown reference scheme '{scheme}'"),
        }
    }
}

fn split_typed(rest: &str) -> (String, &str) {
    if let Some((kind, hex)) = rest.split_once(':') {
        if !kind.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return (format!("{kind}:"), hex);
        }
    }
    (String::new(), rest)
}

fn lint_fix<P: TriblePattern>(content: &str, resolver: ReferenceResolver<'_, P>) -> String {
    let mut output = String::with_capacity(content.len());
    let mut fenced = false;
    for line in content.lines() {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        let line = if fenced {
            line.to_owned()
        } else {
            lint_line(line, resolver)
        };
        output.push_str(&line);
        output.push('\n');
    }
    if !content.ends_with('\n') {
        output.pop();
    }
    output
}

fn regexes() -> &'static LintPatterns {
    static PATTERNS: OnceLock<LintPatterns> = OnceLock::new();
    PATTERNS.get_or_init(|| LintPatterns {
        bold: regex::Regex::new(r"\*\*([^*]+)\*\*").unwrap(),
        markdown_links: regex::Regex::new(
            r"\[([^\]]+)\]\((wiki|knowledge|files):((?:[A-Za-z_][A-Za-z0-9_]*:)?[0-9A-Fa-f]+)\)",
        )
        .unwrap(),
        web_links: regex::Regex::new(r"\[([^\]]+)\]\((https?://[^)]+)\)").unwrap(),
        knowledge_references: regex::Regex::new(
            r"(wiki|\bknowledge):((?:[A-Za-z_][A-Za-z0-9_]*:)?[0-9A-Fa-f]+)\b",
        )
        .unwrap(),
        old_scheme_links: regex::Regex::new(
            r#"#link\("wiki:((?:[A-Za-z_][A-Za-z0-9_]*:)?[0-9A-Fa-f]+)""#,
        )
        .unwrap(),
    })
}

struct LintPatterns {
    bold: regex::Regex,
    markdown_links: regex::Regex,
    web_links: regex::Regex,
    knowledge_references: regex::Regex,
    old_scheme_links: regex::Regex,
}

/// `content` with each `#link("wiki:X")` written `#link("knowledge:X")`, the
/// spelling new text uses. A label, a bare mention and raw text keep theirs:
/// both spellings name the same page, for every reader and for ever.
///
/// Authoring passes through here and `lint` does not, so a page takes the new
/// spelling when somebody edits it and never because a pass went over it.
fn link_by_knowledge(content: &str) -> String {
    let mut output = String::with_capacity(content.len());
    let mut fenced = false;
    for line in content.split_inclusive('\n') {
        if line.trim_start().starts_with("```") {
            fenced = !fenced;
        }
        for (index, part) in line.split('`').enumerate() {
            if index > 0 {
                output.push('`');
            }
            if fenced || index % 2 == 1 {
                output.push_str(part);
            } else {
                output.push_str(
                    &regexes()
                        .old_scheme_links
                        .replace_all(part, "#link(\"knowledge:$1\""),
                );
            }
        }
    }
    output
}

fn lint_line<P: TriblePattern>(line: &str, resolver: ReferenceResolver<'_, P>) -> String {
    let patterns = regexes();
    let line = if let Some(rest) = line.strip_prefix("### ") {
        format!("=== {rest}")
    } else if let Some(rest) = line.strip_prefix("## ") {
        format!("== {rest}")
    } else if let Some(rest) = line.strip_prefix("# ") {
        format!("= {rest}")
    } else {
        line.to_owned()
    };
    let line = patterns.bold.replace_all(&line, "*$1*").to_string();
    let line = patterns
        .markdown_links
        .replace_all(&line, |captures: &regex::Captures| {
            let scheme = &captures[2];
            let rest = &captures[3];
            let resolved = resolver
                .expand(scheme, rest)
                .unwrap_or_else(|_| rest.to_ascii_lowercase());
            format!("#link(\"{scheme}:{resolved}\")[{}]", &captures[1])
        })
        .to_string();
    let line = patterns
        .web_links
        .replace_all(&line, "#link(\"$2\")[$1]")
        .to_string();
    // Every remaining `wiki:` reference — a Typst link target, a link LABEL
    // that repeats the id, a bare prose mention — names its target the same
    // way. This is what retires the legacy anchors: an anchor becomes the
    // citation it always stood for (its current head revision), a truncated
    // prefix becomes the full id, and anything that already names a revision
    // keeps its exact bytes, so a page of citations is a fixpoint of the pass.
    let line = patterns
        .knowledge_references
        .replace_all(&line, |captures: &regex::Captures| {
            let (scheme, rest) = (&captures[1], &captures[2]);
            match resolver.expand(scheme, rest) {
                Ok(resolved) if !resolved.eq_ignore_ascii_case(rest) => {
                    format!("{scheme}:{resolved}")
                }
                _ => captures[0].to_owned(),
            }
        })
        .to_string();
    if matches!(line.trim(), "---" | "***" | "___") {
        String::new()
    } else {
        line
    }
}

fn validate_typst(content: &str) -> Result<()> {
    let world = typst_validate::ValidateWorld::new(content);
    world
        .validate()
        .map_err(|errors| anyhow!("typst compilation failed:\n{}", errors.join("\n")))
}

fn prepare_content(
    raw: &str,
    knowledge: &FactArchive,
    files: Option<&FactArchive>,
    allow_dangling: bool,
) -> Result<String> {
    let content = link_by_knowledge(&lint_fix(raw, ReferenceResolver { knowledge, files }));
    validate_typst(&content)?;
    validate_links(&content, knowledge, allow_dangling)?;
    validate_file_links(&content, files, allow_dangling)?;
    Ok(content)
}

fn revision_title(reader: &PileSnapshot, revision: &RevisionRecord) -> Result<String> {
    read_string(reader, revision.title)
}

fn revision_content(reader: &PileSnapshot, revision: &RevisionRecord) -> Result<String> {
    read_string(reader, revision.content)
}

fn cmd_create(
    storage: KnowledgeStorage<'_>,
    title: String,
    content: String,
    tags: Vec<String>,
    force: bool,
) -> Result<Id> {
    let raw = content;
    let (content, tags, mut fragment) =
        storage.view_with_scope(FILES_SCOPE_ID, "Files", |view, files| {
            let content = prepare_content(&raw, &view.facts, Some(files), force)?;
            let mut fragment = Fragment::empty();
            let tags = resolve_tags(&view.facts, &view.reader, &tags, &mut fragment)?;
            Ok((content, tags, fragment))
        })?;
    let revision = stage_revision(storage, &mut fragment, None, title, content, tags)?;
    storage.publish(fragment)?;
    Ok(revision)
}

fn cmd_edit(
    storage: KnowledgeStorage<'_>,
    id: String,
    content: Option<String>,
    title: Option<String>,
    tag_names: Vec<String>,
    force: bool,
) -> Result<Id> {
    let scopes = if content.is_some() {
        vec![(FILES_SCOPE_ID, "Files")]
    } else {
        Vec::new()
    };
    let (entry, title, content, tags, mut fragment) = storage.views(&scopes, |view, files| {
        let entry = mutation_entry(view, &id)?;
        if content.is_none() && title.is_none() && tag_names.is_empty() && entry.frontier.len() == 1
        {
            bail!("nothing to change");
        }
        let title = match &title {
            Some(value) => value.clone(),
            None => read_string(&view.reader, agreed(&entry, |head| head.title, "title")?)?,
        };
        let content = match &content {
            Some(raw) => prepare_content(raw, &view.facts, files.first(), force)?,
            None => read_string(
                &view.reader,
                agreed(&entry, |head| head.content, "content")?,
            )?,
        };
        let mut fragment = Fragment::empty();
        let tags = if tag_names.is_empty() {
            agreed(&entry, |head| head.tags.clone(), "tags")?
        } else {
            resolve_tags(&view.facts, &view.reader, &tag_names, &mut fragment)?
        };
        Ok((entry, title, content, tags, fragment))
    })?;
    let revision = stage_revision(storage, &mut fragment, Some(&entry), title, content, tags)?;
    storage.publish(fragment)?;
    Ok(revision)
}

fn render_revision<P: TriblePattern>(
    facts: &P,
    reader: &PileSnapshot,
    revision: &RevisionRecord,
) -> Result<String> {
    let mut report = String::new();
    let title = revision_title(reader, revision)?;
    writeln!(report, "# {title}").unwrap();
    writeln!(report, "revision: {:x}", revision.id).unwrap();
    if !revision.supersedes.is_empty() {
        writeln!(
            report,
            "supersedes: {}",
            revision
                .supersedes
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        )
        .unwrap();
    }
    let tags = format_tags(facts, reader, &revision.tags)?;
    if !tags.is_empty() {
        writeln!(report, "tags:{tags}").unwrap();
    }
    report.push('\n');
    report.push_str(&knowledge_model::content_with_original_sources(
        facts,
        revision.id,
        revision_content(reader, revision)?,
    ));
    Ok(report)
}

fn cmd_show(storage: KnowledgeStorage<'_>, id: String, exact: bool) -> Result<String> {
    storage.view(|view| {
        let selector = resolve_prefix(&view.facts, &id)?;
        render_show(&view.facts, &view.latest, &view.reader, selector, !exact)
    })
}

/// The writers a revision names beside its signer: the authors of its
/// authorship records other than its identity author (the signing key's
/// description), so the persona of whoever wrote it.
fn revision_writers(revision: &RevisionRecord) -> BTreeSet<Id> {
    revision
        .authorships
        .iter()
        .filter_map(|record| record.author)
        .filter(|author| Some(*author) != revision.author)
        .collect()
}

/// Exactly what `knowledge show <selector>` (`follow_frontier`) or `knowledge show
/// --exact <selector>` prints for a resolved selector, from one frozen view.
/// `orient wake --pairs` renders its belief pairs with this same function.
pub(crate) fn render_show<P: TriblePattern>(
    facts: &P,
    latest: &LatestIndex,
    reader: &PileSnapshot,
    selector: Id,
    follow_frontier: bool,
) -> Result<String> {
    {
        let revisions = selector_revisions_in(facts, latest, selector, follow_frontier)?;
        let mut report = String::new();
        // A forked entry has no single current text, so print EVERY head under a
        // banner naming them. Silently picking one would be the same class of
        // wrong answer this command's default exists to remove — indistinguishable
        // from a correct one, and only discovered later by an edit that disagrees.
        if revisions.len() > 1 {
            writeln!(
                report,
                "fork: {} current revisions ({}); all shown, --exact pins one",
                revisions.len(),
                revisions
                    .iter()
                    .map(|revision| format!("{:x}", revision.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .unwrap();
        }
        for (index, revision) in revisions.iter().enumerate() {
            if index > 0 {
                report.push_str("\n---\n\n");
            }
            report.push_str(&render_revision(facts, reader, revision)?);
        }
        Ok(report)
    }
}

fn cmd_export(storage: KnowledgeStorage<'_>, id: String, exact: bool) -> Result<Export> {
    let content = storage.view(|view| {
        let selector = resolve_prefix(&view.facts, &id)?;
        let mut revisions = selector_revisions(view, selector, !exact)?;
        // Several readings of one revision that agree on its content export
        // that content; only disagreeing revisions are a fork to choose from.
        let mut seen = BTreeSet::new();
        revisions.retain(|revision| seen.insert((revision.id, revision.content)));
        let [revision] = revisions.as_slice() else {
            bail!(
                "selector resolves to a fork ({}); choose one with --exact",
                revisions
                    .iter()
                    .map(|revision| format!("{:x}", revision.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        };
        Ok(Export {
            revision: revision.id,
            bytes: anybytes::Bytes::from(revision_content(&view.reader, revision)?.into_bytes()),
        })
    })?;
    Ok(content)
}

fn unified_diff(old: &str, new: &str) -> Vec<String> {
    let old: Vec<&str> = old.lines().collect();
    let new: Vec<&str> = new.lines().collect();
    let mut out = Vec::new();
    let count = old.len().max(new.len());
    for index in 0..count {
        match (old.get(index), new.get(index)) {
            (Some(left), Some(right)) if left == right => out.push(format!(" {left}")),
            (Some(left), Some(right)) => {
                out.push(format!("-{left}"));
                out.push(format!("+{right}"));
            }
            (Some(left), None) => out.push(format!("-{left}")),
            (None, Some(right)) => out.push(format!("+{right}")),
            (None, None) => {}
        }
    }
    out
}

fn cmd_diff(
    storage: KnowledgeStorage<'_>,
    id: String,
    from: Option<usize>,
    to: Option<usize>,
) -> Result<String> {
    let report = storage.view(|view| {
        let entry = mutation_entry(view, &id)?;
        let rows = knowledge_model::entry_history(&view.facts, &entry);
        if rows.len() < 2 {
            bail!("entry has only {} revision(s)", rows.len());
        }
        let left = from.unwrap_or(rows.len() - 1).saturating_sub(1);
        let right = to.unwrap_or(rows.len()).saturating_sub(1);
        let Some(old) = rows.get(left) else {
            bail!("--from is out of range")
        };
        let Some(new) = rows.get(right) else {
            bail!("--to is out of range")
        };
        let mut report = String::new();
        writeln!(
            report,
            "--- {} {}",
            old.id,
            revision_title(&view.reader, old)?
        )
        .unwrap();
        writeln!(
            report,
            "+++ {} {}",
            new.id,
            revision_title(&view.reader, new)?
        )
        .unwrap();
        for line in unified_diff(
            &revision_content(&view.reader, old)?,
            &revision_content(&view.reader, new)?,
        ) {
            writeln!(report, "{line}").unwrap();
        }
        Ok(report)
    })?;
    Ok(report)
}

fn mutate_tags(
    storage: KnowledgeStorage<'_>,
    id: String,
    name: &str,
    add: bool,
) -> Result<Option<Id>> {
    let normalized = name.trim().to_lowercase();
    if normalized.is_empty() {
        bail!("tag name cannot be empty");
    }
    let prepared = storage.views(&[], |view, _| {
        let entry = mutation_entry(view, &id)?;
        let mut fragment = Fragment::empty();
        let mut tags: BTreeSet<Id> = agreed(&entry, |head| head.tags.clone(), "tags")?
            .into_iter()
            .collect();
        let existing = tag_ids_named(&view.facts, &view.reader, &normalized)?;
        let eligible = eligible_tag_ids(&existing, &normalized);
        let spec_id = spec_tag_id(&normalized);
        let changed = if add {
            let already_tagged = match spec_id {
                Some(spec) => tags.contains(&spec),
                None => !tags.is_disjoint(&eligible),
            };
            if already_tagged {
                false
            } else {
                let (tag_id, record) = choose_tag_id(Some(&eligible), &normalized)?;
                if let Some(record) = record {
                    fragment += record;
                }
                tags.insert(tag_id)
            }
        } else {
            let mut ids = eligible;
            if let Some(spec) = spec_id {
                if tags.contains(&spec) {
                    ids.insert(spec);
                }
            }
            if ids.is_empty() {
                bail!("unknown tag '{normalized}'");
            }
            let before = tags.len();
            for id in ids {
                tags.remove(&id);
            }
            tags.len() != before
        };
        if !changed {
            return Ok(None);
        }
        let title = read_string(&view.reader, agreed(&entry, |head| head.title, "title")?)?;
        let content = read_string(
            &view.reader,
            agreed(&entry, |head| head.content, "content")?,
        )?;
        Ok(Some((entry, title, content, tags, fragment)))
    })?;
    let Some((entry, title, content, tags, mut fragment)) = prepared else {
        return Ok(None);
    };
    let revision = stage_revision(storage, &mut fragment, Some(&entry), title, content, tags)?;
    storage.publish(fragment)?;
    Ok(Some(revision))
}

fn cmd_revert(storage: KnowledgeStorage<'_>, id: String, to: usize) -> Result<Id> {
    let (entry, title, content, tags) = storage.views(&[], |view, _| {
        let entry = mutation_entry(view, &id)?;
        let rows = knowledge_model::entry_history(&view.facts, &entry);
        let Some(chosen) = rows.get(to.saturating_sub(1)) else {
            bail!("revision index out of range")
        };
        let title = revision_title(&view.reader, chosen)?;
        let content = revision_content(&view.reader, chosen)?;
        let tags = chosen.tags.iter().copied().collect();
        Ok((entry, title, content, tags))
    })?;
    let mut fragment = Fragment::empty();
    let revision = stage_revision(storage, &mut fragment, Some(&entry), title, content, tags)?;
    storage.publish(fragment)?;
    Ok(revision)
}

/// Link targets cited by one immutable revision.
fn revision_links(reader: &PileSnapshot, revision: &RevisionRecord) -> Result<BTreeSet<Id>> {
    let mut out = BTreeSet::new();
    for raw in extract_link_targets(&revision_content(reader, revision)?) {
        if let Some(id) = Id::from_hex(&raw) {
            out.insert(id);
        }
    }
    Ok(out)
}

fn derived_links(reader: &PileSnapshot, entry: &EntryRecord) -> Result<BTreeSet<Id>> {
    let mut out = BTreeSet::new();
    for head in &entry.frontier {
        out.extend(revision_links(reader, head)?);
    }
    Ok(out)
}

#[derive(Default)]
struct BacklinkSummary {
    tags: BTreeSet<Id>,
    types: BTreeSet<String>,
}

/// Invert every revision's citations, one revision at a time.
///
/// A citation is a claim about what its author actually read, so the citing
/// unit is the revision, never the entry that contains it. Summarizing an
/// entry's frontier would attribute a dropped citation to the whole page: if
/// A1 cited X and A2 removed it, an entry-scoped index still reports "A cites
/// X", which A's current text does not say.
fn backlink_summaries(
    reader: &PileSnapshot,
    facts: &FactArchive,
) -> Result<BTreeMap<Id, BacklinkSummary>> {
    let expression = regex::Regex::new(
        r#"#link\("(?:wiki|knowledge):(?:(?P<kind>[A-Za-z_][A-Za-z0-9_]*):)?(?P<id>[0-9A-Fa-f]{32})"\)"#,
    )
    .expect("static Knowledge link expression");
    let mut summaries = BTreeMap::<Id, BacklinkSummary>::new();
    for id in knowledge_model::revision_ids(facts) {
        for source in knowledge_model::revision_records(facts, id) {
            let content = revision_content(reader, &source)?;
            for captures in expression.captures_iter(&content) {
                let target = Id::from_hex(&captures["id"]).expect("expression matched a full id");
                let summary = summaries.entry(target).or_default();
                summary.tags.extend(source.tags.iter().copied());
                if let Some(kind) = captures.name("kind") {
                    summary.types.insert(kind.as_str().to_ascii_lowercase());
                }
            }
        }
    }
    Ok(summaries)
}

fn cmd_links(
    storage: KnowledgeStorage<'_>,
    id: Option<String>,
    top: usize,
    strict: bool,
    out: &mut Out<'_>,
) -> Result<()> {
    let Some(id) = id else {
        let model =
            storage.view(|view| FrontierModel::load(&view.reader, &view.facts, &view.latest))?;
        return cmd_link_audit(&model, top, strict, out);
    };
    let (outgoing, incoming) = storage.view(|view| {
        let entry = match mutation_entry(view, &id) {
            Ok(entry) => entry,
            Err(error) => return Err(explain_selector(view, &id, error)?),
        };
        Ok((
            derived_links(&view.reader, &entry)?,
            incoming_revisions(view, &entry)?,
        ))
    })?;
    out.line(format!("outgoing:"))?;
    for target in outgoing {
        out.line(format!("  {target:x}"))?;
    }
    out.line(format!("incoming:"))?;
    for source in incoming {
        out.line(format!("  {source:x}"))?;
    }
    Ok(())
}

/// Say WHY an id does not resolve, not merely that it does not.
///
/// An id someone is holding -- out of an old note, a goal, a
/// pre-cutover citation -- fails for three different reasons, and "no Knowledge id
/// matches" is the same sentence for all of them. Only reached on the failure
/// path, so the ordinary lookup pays nothing for it.
fn explain_selector(
    view: &KnowledgeView,
    raw: &str,
    error: anyhow::Error,
) -> Result<anyhow::Error> {
    let Some(target) = Id::from_hex(raw.trim()) else {
        return Ok(error);
    };
    let model = FrontierModel::load(&view.reader, &view.facts, &view.latest)?;
    let entry = |index: usize| {
        let entry = &model.entries[index];
        format!(
            "{} [knowledge:{:x}]",
            short(&entry.title(), 55),
            entry.label
        )
    };
    let diagnosis = match model.classify(target) {
        LinkClass::Legacy { entries, retired } => format!(
            "it is a LEGACY FRAGMENT ANCHOR for {}{}. Anchors stopped being \
             selectors on 2026-08-18 -- an id names a revision or it names \
             nothing -- so cite a revision of that entry instead.",
            entries
                .iter()
                .map(|index| entry(*index))
                .collect::<Vec<_>>()
                .join(" | "),
            if retired { " (archived)" } else { "" }
        ),
        LinkClass::Unwritten(Some(kind)) => format!(
            "it names a {}, not a page. Nothing in Knowledge is addressable by it.",
            kind.label()
        ),
        LinkClass::Unwritten(None) => {
            "no fragment has ever had it, at any revision. If it came from another \
             pile, it is that pile's id and does not travel."
                .to_owned()
        }
        // A resolvable id reaches here only when the selector spans entries.
        LinkClass::Live(index) | LinkClass::Retired(index) => {
            format!("it resolves to {}", entry(index))
        }
        LinkClass::Ambiguous(candidates) => format!(
            "it names several disconnected entries: {}",
            candidates
                .iter()
                .map(|index| entry(*index))
                .collect::<Vec<_>>()
                .join(" | ")
        ),
    };
    Ok(error.context(diagnosis))
}

fn describe_target(model: &FrontierModel, reference: &LinkReference) -> String {
    let entry = |index: usize| {
        let entry = &model.entries[index];
        format!(
            "{} [knowledge:{:x}]",
            short(&entry.title(), 55),
            entry.label
        )
    };
    match &reference.class {
        LinkClass::Live(index) | LinkClass::Retired(index) => entry(*index),
        LinkClass::Ambiguous(candidates) => candidates
            .iter()
            .map(|index| entry(*index))
            .collect::<Vec<_>>()
            .join(" | "),
        LinkClass::Legacy { entries, retired } => format!(
            "{}{}",
            entries
                .iter()
                .map(|index| entry(*index))
                .collect::<Vec<_>>()
                .join(" | "),
            if *retired { " (archived)" } else { "" }
        ),
        LinkClass::Unwritten(Some(kind)) => format!("names a {}, not a page", kind.label()),
        LinkClass::Unwritten(None) => "nothing, at any revision".to_owned(),
    }
}

fn print_class(
    model: &FrontierModel,
    heading: &str,
    rows: &[LinkReference],
    top: usize,
    out: &mut Out<'_>,
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    out.line(format!("\n--- {heading} ({}) ---", rows.len()))?;
    for reference in rows.iter().take(top) {
        out.line(format!(
            "{} [knowledge:{:x}]",
            short(&reference.source_title, 60),
            reference.source
        ))?;
        out.line(format!(
            "  -> knowledge:{:x}  {}",
            reference.target,
            describe_target(model, reference)
        ))?;
    }
    if rows.len() > top {
        out.line(format!("  … {} more", rows.len() - top))?;
    }
    Ok(())
}

/// Classify every citation the live frontier makes.
///
/// Diagnostic by design: this reports, it does not gate. The one class that
/// means something broke is a citation into an entry whose every current state
/// is archived; an unwritten target is Knowledge's link-liberally convention
/// working as intended, and a legacy anchor is a migration signal.
fn cmd_link_audit(
    model: &FrontierModel,
    top: usize,
    strict: bool,
    out: &mut Out<'_>,
) -> Result<()> {
    let audit = model.audit();
    let unreferenced = model.unreferenced(&audit);

    out.line(format!("=== KNOWLEDGE: Frontier Link Audit ===\n"))?;
    out.line(format!(
        "Live entries:          {} ({} current states)",
        model.active_count(),
        audit.states
    ))?;
    out.line(format!("Outgoing citations:    {}", audit.total))?;
    out.line(format!("  resolve live:        {}", audit.live))?;
    out.line(format!(
        "  ambiguous selector:  {}  (a fork is evidence, not breakage)",
        audit.ambiguous.len()
    ))?;
    out.line(format!(
        "  archived target:     {}  <- BROKEN: the frontier dropped it",
        audit.retired.len()
    ))?;
    out.line(format!(
        "  legacy anchor only:  {}  <- migration signal, still reachable",
        audit.legacy.len()
    ))?;
    out.line(format!(
        "  never written:       {}  <- forward references, a TODO list",
        audit.unwritten.len()
    ))?;
    out.line(format!(
        "Legacy anchors indexed: {}  (a zero above means none is CITED, not\n\
         \x20                        that none exists)",
        model.anchor_count()
    ))?;

    print_class(&model, "ARCHIVED TARGETS", &audit.retired, top, out)?;
    print_class(&model, "LEGACY ANCHORS", &audit.legacy, top, out)?;
    print_class(&model, "NEVER WRITTEN", &audit.unwritten, top, out)?;
    print_class(&model, "AMBIGUOUS SELECTORS", &audit.ambiguous, top, out)?;

    out.line(format!(
        "\n--- UNREFERENCED LIVE ENTRIES ({} of {}) ---",
        unreferenced.len(),
        model.active_count()
    ))?;
    for index in unreferenced.iter().take(top) {
        let entry = &model.entries[*index];
        out.line(format!(
            "{} [knowledge:{:x}]",
            short(&entry.title(), 60),
            entry.label
        ))?;
    }
    if unreferenced.len() > top {
        out.line(format!("  … {} more", unreferenced.len() - top))?;
    }

    if strict && audit.breakage() > 0 {
        bail!(
            "{} frontier citation(s) point into an archived entry",
            audit.breakage()
        );
    }
    Ok(())
}

fn short(value: &str, chars: usize) -> String {
    value.chars().take(chars).collect()
}

/// Every revision whose own text cites `entry`, superseded revisions included.
///
/// REVISION-scoped by design. An entry-scoped answer asserts a citation that
/// may no longer exist: if A1 cited this page and A2 dropped the citation,
/// naming "A" claims A currently cites it, which A's text denies. Naming A1 is
/// exactly true — A1 did — and `knowledge show <A1>`, which follows the entry
/// forward, shows whether A's current text still does.
fn incoming_revisions(view: &KnowledgeView, entry: &EntryRecord) -> Result<Vec<Id>> {
    let target_ids: BTreeSet<Id> = entry.members.iter().copied().collect();
    let mut out = Vec::new();
    for id in knowledge_model::revision_ids(&view.facts) {
        for source in knowledge_model::revision_records(&view.facts, id) {
            if revision_links(&view.reader, &source)?
                .iter()
                .any(|id| target_ids.contains(id))
            {
                out.push(source.id);
            }
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

fn cmd_list(
    storage: KnowledgeStorage<'_>,
    tag_names: Vec<String>,
    with_backlink_tag: Vec<String>,
    without_backlink_tag: Vec<String>,
    with_backlink_type: Vec<String>,
    without_backlink_type: Vec<String>,
    all: bool,
) -> Result<String> {
    let report = storage.view(|view| {
        let wanted: Vec<BTreeSet<Id>> = tag_names
            .iter()
            .map(|name| tag_ids_named(&view.facts, &view.reader, name))
            .collect::<Result<_>>()?;
        let with_backlink_tags: Vec<BTreeSet<Id>> = with_backlink_tag
            .iter()
            .map(|name| tag_ids_named(&view.facts, &view.reader, name))
            .collect::<Result<_>>()?;
        let without_backlink_tags: Vec<BTreeSet<Id>> = without_backlink_tag
            .iter()
            .map(|name| tag_ids_named(&view.facts, &view.reader, name))
            .collect::<Result<_>>()?;
        for (name, ids) in tag_names
            .iter()
            .zip(&wanted)
            .chain(with_backlink_tag.iter().zip(&with_backlink_tags))
            .chain(without_backlink_tag.iter().zip(&without_backlink_tags))
        {
            if ids.is_empty() {
                bail!("unknown tag '{}'", name.trim());
            }
        }
        let with_backlink_types: Vec<String> = with_backlink_type
            .iter()
            .map(|kind| kind.to_ascii_lowercase())
            .collect();
        let without_backlink_types: Vec<String> = without_backlink_type
            .iter()
            .map(|kind| kind.to_ascii_lowercase())
            .collect();
        let has_backlink_filter = !with_backlink_tags.is_empty()
            || !without_backlink_tags.is_empty()
            || !with_backlink_types.is_empty()
            || !without_backlink_types.is_empty();
        // Only backlink filters need page content, so scan every revision once and
        // invert its links on demand.
        let backlink_summaries = if has_backlink_filter {
            Some(backlink_summaries(&view.reader, &view.facts)?)
        } else {
            None
        };
        let mut entries = knowledge_model::entries(&view.facts, &view.latest);
        if !all {
            entries.retain(|entry| {
                !entry
                    .frontier
                    .iter()
                    .all(|revision| revision.tags.contains(&schema::TAG_ARCHIVED_ID))
            });
        }
        let mut report = String::new();
        let mut tag_names_cache = HashMap::new();
        for entry in entries {
            if !wanted.is_empty()
                && !entry
                    .frontier
                    .iter()
                    .any(|head| wanted.iter().all(|ids| !head.tags.is_disjoint(ids)))
            {
                continue;
            }
            if let Some(backlink_summaries) = &backlink_summaries {
                let mut incoming_tags = BTreeSet::new();
                let mut incoming_types = BTreeSet::new();
                for target in entry.members.iter() {
                    if let Some(summary) = backlink_summaries.get(target) {
                        incoming_tags.extend(summary.tags.iter().copied());
                        incoming_types.extend(summary.types.iter().cloned());
                    }
                }
                if !with_backlink_tags
                    .iter()
                    .all(|ids| !incoming_tags.is_disjoint(ids))
                    || without_backlink_tags
                        .iter()
                        .any(|ids| !incoming_tags.is_disjoint(ids))
                    || !with_backlink_types
                        .iter()
                        .all(|kind| incoming_types.contains(kind))
                    || without_backlink_types
                        .iter()
                        .any(|kind| incoming_types.contains(kind))
                {
                    continue;
                }
            }
            writeln!(
                report,
                "{}{}",
                entry_label(&entry),
                if entry.frontier.len() > 1 {
                    "  [fork]"
                } else {
                    ""
                }
            )
            .unwrap();
            for head in &entry.frontier {
                writeln!(
                    report,
                    "  {:x}  {}{}",
                    head.id,
                    revision_title(&view.reader, head)?,
                    format_tags_cached(
                        &view.facts,
                        &view.reader,
                        &head.tags,
                        &mut tag_names_cache
                    )?
                )
                .unwrap();
            }
        }
        Ok(report)
    })?;
    Ok(report)
}

fn cmd_history(storage: KnowledgeStorage<'_>, id: String) -> Result<String> {
    // Each version names who wrote it, when that was recorded beside the
    // signer. Labels come from Relations after the Knowledge view is closed:
    // `knowledge show`, whose output the wake replays as a pair, stays as it is.
    let (header, rows) = storage.view(|view| {
        let entry = mutation_entry(view, &id)?;
        let header = format!("# History: {}", entry_label(&entry));
        let mut rows = Vec::new();
        for (index, revision) in knowledge_model::entry_history(&view.facts, &entry)
            .iter()
            .enumerate()
        {
            let line = format!(
                "v{}  {:x}  {}  parents=[{}]",
                index + 1,
                revision.id,
                revision_title(&view.reader, revision)?,
                revision
                    .supersedes
                    .iter()
                    .map(|id| format!("{id:x}"))
                    .collect::<Vec<_>>()
                    .join(","),
            );
            let head = entry.frontier.iter().any(|head| head.id == revision.id);
            rows.push((line, revision_writers(revision), head));
        }
        Ok((header, rows))
    })?;
    let mut report = String::new();
    writeln!(report, "{header}").unwrap();
    for (line, writers, head) in rows {
        let writers =
            crate::relations::operations::writer_labels(storage.storage, &writers).join(",");
        let by = if writers.is_empty() {
            String::new()
        } else {
            format!("  by={writers}")
        };
        writeln!(report, "{line}{by}{}", if head { "  [head]" } else { "" }).unwrap();
    }
    Ok(report)
}

fn cmd_tag_list(storage: KnowledgeStorage<'_>, out: &mut Out<'_>) -> Result<()> {
    let rows = storage.view(|view| {
        let counts = knowledge_model::revision_tag_counts(&view.facts);
        let used_tags = knowledge_model::used_revision_tag_ids(&view.facts);
        let mut rows = Vec::new();
        for (id, handle) in find!(
            (id: Id, handle: schema::TextHandle),
            pattern!(&view.facts, [{ ?id @ metadata::name: ?handle }])
        ) {
            if !knowledge_model::is_tag_entity_in_used(&used_tags, id, handle) {
                continue;
            }
            rows.push((
                read_string(&view.reader, handle)?,
                id,
                counts.get(&id).copied().unwrap_or(0),
            ));
        }
        rows.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
        Ok(rows)
    })?;
    for (name, id, count) in rows {
        out.line(format!("{id:x}  {name}  ({count})"))?;
    }
    Ok(())
}

fn cmd_tag_mint(storage: KnowledgeStorage<'_>, name: String) -> Result<Id> {
    let normalized = name.trim().to_lowercase();
    let (id, record) = storage.views(&[], |view, _| {
        let existing = tag_ids_named(&view.facts, &view.reader, &normalized)?;
        choose_tag_id(Some(&existing), &normalized)
    })?;
    if let Some(fragment) = record {
        storage.publish(fragment)?;
    }
    Ok(id)
}

fn cmd_import(
    storage: KnowledgeStorage<'_>,
    documents: Vec<ImportDocument>,
    tags: Vec<String>,
) -> Result<Vec<Id>> {
    let (view, files_catalog, tags, mut fragment) =
        storage.view_with_scope(FILES_SCOPE_ID, "Files", |view, files| {
            let mut fragment = Fragment::empty();
            let tags = resolve_tags(&view.facts, &view.reader, &tags, &mut fragment)?;
            Ok((view.clone(), files.clone(), tags, fragment))
        })?;
    let mut ids = Vec::new();
    for document in documents {
        let content = document.content;
        let content = prepare_content(&content, &view.facts, Some(&files_catalog), true)?;
        let title = content
            .lines()
            .find_map(|line| line.strip_prefix("= "))
            .map(str::to_owned)
            .unwrap_or(document.title);
        let revision = stage_revision(storage, &mut fragment, None, title, content, tags.clone())?;
        ids.push(revision);
    }
    if !fragment.facts().is_empty() {
        storage.publish(fragment)?;
    }
    Ok(ids)
}

/// A translated foreign history (a Gollum git repository, say), replayed as
/// Knowledge revisions by the importer.
///
/// Commits come in topological order, and inside one commit attachments come
/// before revisions. Keys are plan-local names: a revision key names one
/// revision, a page key the page across renames, an attachment key one file.
/// Nothing stores a key. Every revision id is a pure function of the plan and
/// the importer's key, so replaying the plan converges.
#[derive(Clone, Debug, Default)]
pub struct ImportPlan {
    /// The Files id of the exact source bundle every provenance record cites.
    pub bundle: Option<Id>,
    pub commits: Vec<PlanCommit>,
}

/// One source commit and what it changed.
#[derive(Clone, Debug)]
pub struct PlanCommit {
    pub commit: String,
    /// The source's own author string, kept as text: never a Relations person.
    pub author: String,
    /// The source's own author date. It is source provenance, not the
    /// importer's publication time.
    pub authored_at: Option<Inline<inlineencodings::NsTAIInterval>>,
    pub attachments: Vec<PlanAttachment>,
    pub revisions: Vec<PlanRevision>,
}

#[derive(Clone, Debug)]
pub struct PlanAttachment {
    pub key: String,
    /// Path in the source tree.
    pub path: String,
    pub media_type: String,
    pub bytes: anybytes::Bytes,
}

/// One page state at one commit. `content` may name earlier plan pages and
/// attachments as `#link("plan:<key>")`.
#[derive(Clone, Debug)]
pub struct PlanRevision {
    pub key: String,
    pub page: String,
    /// Path in the source tree.
    pub path: String,
    pub title: String,
    pub content: String,
    /// Optional attachment key for the exact original article bytes.
    pub source: Option<String>,
    /// Revision keys of the source parents' states of this page.
    pub predecessors: Vec<String>,
}

/// What one plan run published. A replay of a completed plan reports zero
/// of everything new and zero publications.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanReport {
    /// Every plan revision key with its revision id, in plan order.
    pub revisions: Vec<(String, Id)>,
    pub new_revisions: usize,
    pub new_provenance: usize,
    pub new_source_references: usize,
    pub new_files: usize,
    pub publications: usize,
}

/// Structural checks before anything is staged: unique keys, predecessors
/// that come earlier on the same page, and no key naming two things.
fn check_plan(plan: &ImportPlan) -> Result<()> {
    let mut revision_pages: HashMap<&str, &str> = HashMap::new();
    let mut attachments: BTreeSet<&str> = BTreeSet::new();
    let mut pages: BTreeSet<&str> = BTreeSet::new();
    for commit in &plan.commits {
        for attachment in &commit.attachments {
            if pages.contains(attachment.key.as_str()) {
                bail!(
                    "plan key '{}' names both a page and an attachment",
                    attachment.key
                );
            }
            attachments.insert(&attachment.key);
        }
        for revision in &commit.revisions {
            if revision_pages.contains_key(revision.key.as_str()) {
                bail!("plan revision key '{}' appears twice", revision.key);
            }
            if attachments.contains(revision.page.as_str()) {
                bail!(
                    "plan key '{}' names both a page and an attachment",
                    revision.page
                );
            }
            if let Some(source) = &revision.source {
                if !attachments.contains(source.as_str()) {
                    bail!(
                        "revision '{}' names an unavailable source attachment '{source}'",
                        revision.key
                    );
                }
            }
            for predecessor in &revision.predecessors {
                match revision_pages.get(predecessor.as_str()) {
                    None => bail!(
                        "plan revision '{}' names predecessor '{predecessor}', which no earlier revision defines",
                        revision.key
                    ),
                    Some(page) if *page != revision.page => bail!(
                        "plan revision '{}' on page '{}' names predecessor '{predecessor}' on page '{page}'",
                        revision.key,
                        revision.page
                    ),
                    Some(_) => {}
                }
            }
            revision_pages.insert(&revision.key, &revision.page);
            pages.insert(&revision.page);
        }
    }
    Ok(())
}

/// Replace every `#link("plan:<key>")` with the page's latest revision so
/// far in the plan, or the attachment's content handle. A key the plan has
/// not reached yet fails loudly: content-derived ids cannot point forward,
/// so the plan breaks such a link with an extra revision.
fn resolve_plan_links(
    content: &str,
    pages: &HashMap<String, Id>,
    revisions: &HashMap<String, Id>,
    attachments: &HashMap<String, ContentHandle>,
    revision: &str,
) -> Result<String> {
    static PLAN_LINK: OnceLock<regex::Regex> = OnceLock::new();
    let re = PLAN_LINK.get_or_init(|| regex::Regex::new(r#"#link\("plan:([^"]+)"\)"#).unwrap());
    let mut missing = None;
    let resolved = re.replace_all(content, |captures: &regex::Captures| {
        let key = &captures[1];
        if let Some(id) = pages.get(key) {
            format!("#link(\"knowledge:{id:x}\")")
        } else if let Some(handle) = attachments.get(key) {
            format!("#link(\"files:{}\")", content_hash_hex(*handle))
        } else if let Some(id) = revisions.get(key) {
            format!("#link(\"knowledge:{id:x}\")")
        } else {
            missing.get_or_insert_with(|| key.to_owned());
            captures[0].to_owned()
        }
    });
    if let Some(key) = missing {
        bail!(
            "plan revision '{revision}' links plan key '{key}', which no earlier page or attachment defines"
        );
    }
    Ok(resolved.into_owned())
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum PlanMode {
    PerCommit,
    Batched,
    Gollum,
}

/// Existing imports may have rendered the same article differently. Reuse
/// an exact source occurrence in its original page history, including its
/// native author and prior bundle provenance. A colliding custom projection or
/// competing histories must not silently create or splice a second history.
fn existing_gollum_revision(
    facts: &FactArchive,
    reader: &FacultySnapshot,
    commit: &PlanCommit,
    revision: &PlanRevision,
    candidate: Id,
    tags: &BTreeSet<Id>,
    predecessors: &[Id],
) -> Result<Option<(Id, BTreeSet<Id>)>> {
    use crate::schemas::{archive::import_schema, code::attrs as code};
    let sha: schema::TextHandle = commit.commit.clone().to_blob().get_handle();
    let path: schema::TextHandle = revision.path.clone().to_blob().get_handle();
    let source_author: schema::TextHandle = commit.author.clone().to_blob().get_handle();
    let title: schema::TextHandle = revision.title.clone().to_blob().get_handle();
    let date = commit
        .authored_at
        .context("Gollum source commit has no author date")?;
    let mut prior: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (id, origin) in find!((id: Id, origin: Id), pattern!(facts, [{
        ?origin @ metadata::tag: &schema::KIND_SOURCE_PROVENANCE,
        code::commit: sha, file::source_path: path,
        import_schema::source_author: source_author, import_schema::source_created_at: date,
        schema::attrs::revision: ?id,
    }])) {
        prior.entry(id).or_default().insert(origin);
    }
    if prior.is_empty() {
        return Ok(None);
    }
    if let Some(origins) = prior.remove(&candidate) {
        return Ok(Some((candidate, origins)));
    }
    let parents: BTreeSet<Id> = predecessors.iter().copied().collect();
    let root_marker = format!("// Gollum source root {}\n", revision.key);
    let mut matches = BTreeSet::new();
    for &id in prior.keys() {
        for old in knowledge_model::revision_records(facts, id) {
            if !old.native || old.title != title || old.tags != *tags || old.supersedes != parents {
                continue;
            }
            if !parents.is_empty() || revision_content(reader, &old)?.starts_with(&root_marker) {
                matches.insert(id);
            }
        }
    }
    if matches.len() == 1 {
        let matched = matches.pop_first().expect("one matching history");
        return Ok(Some((
            matched,
            prior.remove(&matched).expect("matched source occurrence"),
        )));
    }
    bail!("source occurrence {} {} already exists, but its Knowledge history is ambiguous or has a different root, title, or tags; stopped before publication", commit.commit, revision.path)
}

/// Add an original-file citation to a source occurrence as an open annotation.
fn add_source_reference(
    facts: &FactArchive,
    fragment: &mut Fragment,
    staged: &mut BTreeSet<(Id, ContentHandle)>,
    origin: Id,
    source: Option<ContentHandle>,
) -> bool {
    let Some(content) = source else { return false };
    if !staged.insert((origin, content))
        || exists!(
            (),
            pattern!(facts, [{ origin @ schema::attrs::references_file_content: content }])
        )
    {
        return false;
    }
    *fragment += entity! { ExclusiveId::force_ref(&origin) @ schema::attrs::references_file_content: content };
    true
}

fn cmd_import_plan(
    storage: KnowledgeStorage<'_>,
    plan: ImportPlan,
    tags: Vec<String>,
    mode: PlanMode,
    source_bundle: Option<Fragment>,
) -> Result<PlanReport> {
    check_plan(&plan)?;
    let (knowledge_facts, reader, files_facts, known_files, tags, tag_fragment) = storage
        .view_with_scope(FILES_SCOPE_ID, "Files", |view, files| {
            let mut fragment = Fragment::empty();
            let tags = resolve_tags(&view.facts, &view.reader, &tags, &mut fragment)?;
            let known_files: BTreeSet<Id> = find!(
                id: Id,
                pattern!(files, [{ ?id @ metadata::tag: &KIND_FILE }])
            )
            .collect();
            Ok((
                view.facts.clone(),
                view.reader.clone(),
                files.clone(),
                known_files,
                tags,
                fragment,
            ))
        })?;
    if let Some(bundle) = plan.bundle {
        if source_bundle.is_none() && !known_files.contains(&bundle) {
            bail!("plan bundle {bundle:x} names no cataloged file");
        }
    }
    let known_revisions = all_selectors(&knowledge_facts);
    let known_provenance: BTreeSet<Id> = find!(
        id: Id,
        pattern!(&knowledge_facts, [{ ?id @ metadata::tag: &schema::KIND_SOURCE_PROVENANCE }])
    )
    .collect();
    let (author_fragment, author) = storage.author_fragment()?;
    let tag_list: Vec<Id> = tags.iter().copied().collect();
    let files = crate::files::Files::with_storage(storage.storage.clone());

    let mut report = PlanReport::default();
    let mut revisions: HashMap<String, Id> = HashMap::new();
    let mut pages: HashMap<String, Id> = HashMap::new();
    let mut attachments: HashMap<String, ContentHandle> = HashMap::new();
    let mut staged_files = BTreeSet::new();
    let mut staged_revisions = BTreeSet::new();
    let mut staged_provenance = BTreeSet::new();
    let mut staged_sources = BTreeSet::new();
    let mut all_files = Fragment::empty();
    if let (Some(id), Some(file)) = (plan.bundle, source_bundle) {
        if !known_files.contains(&id) {
            staged_files.insert(id);
            all_files += file;
            report.new_files += 1;
        }
    }
    let mut all_revisions = Fragment::empty();
    let mut pending_tags = Some(tag_fragment);
    for commit in &plan.commits {
        // Attachments first, in their own Files commit, so a page that links
        // one names a cataloged file. A file already cataloged gets no new
        // import occurrence: replaying is not importing the bytes again.
        let mut files_fragment = Fragment::empty();
        for attachment in &commit.attachments {
            let staged = crate::files::stage(
                attachment.bytes.clone(),
                crate::files::leaf_name(&attachment.path),
                &attachment.media_type,
            )?;
            let file_id = staged.root().expect("a staged file has one root");
            let content = find!(
                content: ContentHandle,
                pattern!(staged.facts(), [{ file_id @ file::content: ?content }])
            )
            .next()
            .context("staged file content")?;
            attachments.insert(attachment.key.clone(), content);
            if !known_files.contains(&file_id) && staged_files.insert(file_id) {
                let source_path: schema::TextHandle =
                    files_fragment.put(format!("{}:{}", commit.commit, attachment.path));
                files_fragment += staged;
                files_fragment += entity! {
                    metadata::tag: &crate::schemas::files::KIND_IMPORT,
                    file::root: &file_id,
                    file::imported_at: now_interval()?,
                    file::source_path: source_path,
                };
                report.new_files += 1;
            }
        }
        if mode != PlanMode::PerCommit {
            all_files += files_fragment;
        } else if !files_fragment.facts().is_empty() {
            files.publish(files_fragment).with_context(|| {
                format!("publish attachments of source commit {}", commit.commit)
            })?;
            report.publications += 1;
        }

        let mut fragment = pending_tags.take().unwrap_or_else(Fragment::empty);
        for revision in &commit.revisions {
            knowledge_model::check_revision_inputs(&revision.title, &tags)?;
            let content = prepare_content(
                &revision.content,
                &knowledge_facts,
                Some(&files_facts),
                true,
            )
            .with_context(|| format!("plan revision '{}'", revision.key))?;
            let content =
                resolve_plan_links(&content, &pages, &revisions, &attachments, &revision.key)?;
            let predecessors: Vec<Id> = revision
                .predecessors
                .iter()
                .map(|key| revisions[key])
                .collect();
            let record = schema::revision_fragment(
                author,
                &revision.title,
                &content,
                &tag_list,
                &predecessors,
            );
            let id = record.root().expect("revision has one intrinsic root");
            let source = revision.source.as_ref().map(|key| attachments[key]);
            if mode == PlanMode::Gollum {
                if let Some((previous, origins)) = existing_gollum_revision(
                    &knowledge_facts,
                    &reader,
                    commit,
                    revision,
                    id,
                    &tags,
                    &predecessors,
                )? {
                    for origin in origins {
                        if add_source_reference(
                            &knowledge_facts,
                            &mut fragment,
                            &mut staged_sources,
                            origin,
                            source,
                        ) {
                            report.new_source_references += 1;
                        }
                    }
                    revisions.insert(revision.key.clone(), previous);
                    pages.insert(revision.page.clone(), previous);
                    report.revisions.push((revision.key.clone(), previous));
                    continue;
                }
            }
            // The authorship observation carries the importer's publication
            // time, so it is written once: a revision already present was
            // already published.
            if !known_revisions.contains(&id) && staged_revisions.insert(id) {
                fragment += author_fragment.clone();
                fragment += record;
                fragment += schema::authorship_fragment(id, Some(author), Some(now_interval()?))
                    .expect("native authorship is non-empty");
                report.new_revisions += 1;
            }
            let provenance = schema::source_provenance_fragment(
                id,
                &commit.commit,
                &revision.path,
                &commit.author,
                commit.authored_at,
                plan.bundle,
            );
            let provenance_id = provenance.root().expect("provenance has one root");
            if !known_provenance.contains(&provenance_id) && staged_provenance.insert(provenance_id)
            {
                fragment += provenance;
                report.new_provenance += 1;
            }
            if add_source_reference(
                &knowledge_facts,
                &mut fragment,
                &mut staged_sources,
                provenance_id,
                source,
            ) {
                report.new_source_references += 1;
            }
            revisions.insert(revision.key.clone(), id);
            pages.insert(revision.page.clone(), id);
            report.revisions.push((revision.key.clone(), id));
        }
        if mode != PlanMode::PerCommit {
            all_revisions += fragment;
        } else if !fragment.facts().is_empty() {
            storage
                .publish(fragment)
                .with_context(|| format!("publish revisions of source commit {}", commit.commit))?;
            report.publications += 1;
        }
    }
    // Publish only after every input has been staged. If the second publication
    // fails, a retry discovers the already cataloged Files and resumes at Knowledge.
    if !all_files.facts().is_empty() {
        files
            .publish(all_files)
            .context("publish plan attachments")?;
        report.publications += 1;
    }
    if !all_revisions.facts().is_empty() {
        storage
            .publish(all_revisions)
            .context("publish plan revisions")?;
        report.publications += 1;
    }
    Ok(report)
}

fn search_hits(
    storage: KnowledgeStorage<'_>,
    query: &str,
    context: bool,
    all: bool,
    literal: bool,
) -> Result<crate::search::SourceRead<SearchHit>> {
    let need = if literal {
        super::index::Need::Trigram
    } else {
        super::index::Need::Word
    };
    storage.search_view(need, |view| {
        let mut eligible: Vec<(Id, schema::TextHandle, schema::TextHandle, bool)> = Vec::new();
        let mut seen = BTreeSet::new();
        let mut eligible_titles = BTreeSet::new();
        let mut eligible_bodies = BTreeSet::new();
        for entry in knowledge_model::entries(&view.facts, &view.latest) {
            if !all
                && entry
                    .frontier
                    .iter()
                    .all(|revision| revision.tags.contains(&schema::TAG_ARCHIVED_ID))
            {
                continue;
            }
            let fork = entry.frontier.len() > 1;
            for head in &entry.frontier {
                // Several authorship witnesses do not turn the same reading
                // into several hits. Distinct titles/bodies remain distinct.
                if !seen.insert((head.id, head.title, head.content)) {
                    continue;
                }
                eligible_titles.insert(head.title);
                eligible_bodies.insert(head.content);
                eligible.push((head.id, head.title, head.content, fork));
            }
        }

        let mut hits = Vec::new();
        if !literal {
            let terms = triblespace_search::tokens::hash_tokens(query);
            if terms.is_empty() {
                return Ok(crate::search::SourceRead {
                    collection: view.source,
                    hits,
                });
            }
            let term_set: BTreeSet<_> = terms.iter().copied().collect();
            let (title_scores, body_scores, cached_titles, cached_bodies) =
                if let Some(super::index::SearchCovers::Word { title, body }) = &view.search_covers
                {
                    let (ts, bs) = super::index::score_attached_word(
                        title,
                        body,
                        &terms,
                        &eligible_titles,
                        &eligible_bodies,
                    )?;
                    (ts, bs, BTreeMap::new(), BTreeMap::new())
                } else {
                    let mut cached_titles = BTreeMap::new();
                    let mut cached_bodies = BTreeMap::new();
                    for &(_, title_h, content_h, _) in &eligible {
                        if !cached_titles.contains_key(&title_h) {
                            cached_titles.insert(title_h, read_string(&view.reader, title_h)?);
                        }
                        if !cached_bodies.contains_key(&content_h) {
                            cached_bodies.insert(content_h, read_string(&view.reader, content_h)?);
                        }
                    }
                    let (ts, bs) =
                        super::index::score_ephemeral_word(&cached_titles, &cached_bodies, &terms);
                    (ts, bs, cached_titles, cached_bodies)
                };

            let mut ranked: Vec<(usize, f32)> = eligible
                .iter()
                .enumerate()
                .filter_map(|(idx, &(_, title_h, content_h, _))| {
                    let score = title_scores.get(&title_h).copied().unwrap_or(0.0)
                        + body_scores.get(&content_h).copied().unwrap_or(0.0);
                    (score > 0.0).then_some((idx, score))
                })
                .collect();
            ranked.sort_by(|a, b| {
                b.1.total_cmp(&a.1)
                    .then_with(|| eligible[a.0].0.cmp(&eligible[b.0].0))
                    .then_with(|| eligible[a.0].1.cmp(&eligible[b.0].1))
                    .then_with(|| eligible[a.0].2.cmp(&eligible[b.0].2))
            });

            for (idx, score) in ranked {
                let (id, title_h, content_h, fork) = eligible[idx];
                let title = match cached_titles.get(&title_h) {
                    Some(text) => text.clone(),
                    None => read_string(&view.reader, title_h)?,
                };
                let matching_lines = if context {
                    let body = match cached_bodies.get(&content_h) {
                        Some(text) => text.clone(),
                        None => read_string(&view.reader, content_h)?,
                    };
                    Some(
                        body.lines()
                            .filter(|line| {
                                triblespace_search::tokens::hash_tokens(line)
                                    .iter()
                                    .any(|tok| term_set.contains(tok))
                            })
                            .map(|line| line.trim().to_owned())
                            .collect(),
                    )
                } else {
                    None
                };
                let revision = format!("{id:x}");
                hits.push(SearchHit {
                    open: crate::search::OpenTarget::Knowledge {
                        id: revision.clone(),
                        exact: true,
                    },
                    revision,
                    title,
                    title_handle: hex::encode(title_h.raw),
                    content: hex::encode(content_h.raw),
                    matching_lines,
                    score: Some(score),
                    fork,
                });
            }
            return Ok(crate::search::SourceRead {
                collection: view.source,
                hits,
            });
        }

        // Literal case-insensitive substring mode (trigram-pruned when attached
        // trigram covers are complete, scanning all eligible current heads
        // otherwise or when the query carries no 3-char alphanumeric run).
        let needle = query.to_lowercase();
        let candidates = if let Some(super::index::SearchCovers::Trigram { title, body }) =
            &view.search_covers
        {
            super::index::trigram_candidates(
                title,
                body,
                query,
                &eligible_titles,
                &eligible_bodies,
            )?
        } else {
            None
        };
        for &(id, title_h, content_h, fork) in &eligible {
            if let Some((ref cand_titles, ref cand_bodies)) = candidates {
                if !cand_titles.contains(&title_h) && !cand_bodies.contains(&content_h) {
                    continue;
                }
            }
            let title = read_string(&view.reader, title_h)?;
            let content_text = read_string(&view.reader, content_h)?;
            if !(title.to_lowercase().contains(&needle)
                || content_text.to_lowercase().contains(&needle))
            {
                continue;
            }
            let revision = format!("{id:x}");
            hits.push(SearchHit {
                open: crate::search::OpenTarget::Knowledge {
                    id: revision.clone(),
                    exact: true,
                },
                revision,
                title,
                title_handle: hex::encode(title_h.raw),
                content: hex::encode(content_h.raw),
                matching_lines: context.then(|| {
                    content_text
                        .lines()
                        .filter(|line| line.to_lowercase().contains(&needle))
                        .map(|line| line.trim().to_owned())
                        .collect()
                }),
                score: None,
                fork,
            });
        }
        Ok(crate::search::SourceRead {
            collection: view.source,
            hits,
        })
    })
}

fn cmd_search(
    storage: KnowledgeStorage<'_>,
    query: String,
    context: bool,
    all: bool,
    literal: bool,
) -> Result<String> {
    let mut report = String::new();
    for hit in search_hits(storage, &query, context, all, literal)?.hits {
        writeln!(
            report,
            "{}  {}{}",
            hit.revision,
            hit.title,
            if hit.fork { "  [fork]" } else { "" }
        )
        .unwrap();
        if let Some(lines) = hit.matching_lines {
            for line in lines {
                writeln!(report, "    {line}").unwrap();
            }
        }
    }
    Ok(report)
}

/// Report what is actually wrong, which is narrower than what is dangling.
///
/// Until 2026-08-27 every unresolved target counted as a BROKEN_LINK, which
/// made a corpus that links liberally -- a link to a page nobody has written
/// yet marks work worth doing -- report thousands of defects it does not have.
/// Only a citation into an entry whose every current state is archived is
/// breakage; a legacy anchor and an unwritten target are reported separately
/// and counted as neither. `knowledge links` is the full classified report.
fn cmd_check(storage: KnowledgeStorage<'_>, compile: bool, out: &mut Out<'_>) -> Result<()> {
    let (summary, diagnostics, issues, observations) = storage.view(|view| {
        let model = FrontierModel::load(&view.reader, &view.facts, &view.latest)?;
        let mut diagnostics = String::new();
        let mut issues = 0usize;
        let mut legacy = 0usize;
        let mut unwritten = 0usize;
        let mut archived = 0usize;
        let mut stateless = 0usize;
        let mut several = BTreeSet::new();
        let entries = knowledge_model::entries(&view.facts, &view.latest);
        for entry in &entries {
            if entry.frontier.is_empty() {
                stateless += 1;
            }
            let mut heads = BTreeSet::new();
            for head in &entry.frontier {
                if !heads.insert(head.id) {
                    several.insert(head.id);
                }
            }
            // An archived page citing an archived page is not actionable, and
            // scoping links to the LIVE frontier is what keeps this command and
            // `knowledge links` from reporting two different numbers for one corpus.
            // Typst still compiles every entry: bad markup is bad archived too.
            let live = entry
                .frontier
                .iter()
                .any(|head| !head.tags.contains(&schema::TAG_ARCHIVED_ID));
            if !live {
                archived += 1;
            }
            for head in &entry.frontier {
                let content = revision_content(&view.reader, head)?;
                for raw in extract_link_targets(&content).into_iter().filter(|_| live) {
                    let id = Id::from_hex(&raw).expect("extractor returns full ids");
                    match model.classify(id) {
                        LinkClass::Live(_) | LinkClass::Ambiguous(_) => {}
                        LinkClass::Retired(target) => {
                            writeln!(
                                diagnostics,
                                "BROKEN_LINK  {:x}  knowledge:{raw}  -> archived entry knowledge:{:x}",
                                head.id, model.entries[target].label
                            )
                            .unwrap();
                            issues += 1;
                        }
                        LinkClass::Legacy { .. } => {
                            writeln!(diagnostics, "LEGACY_LINK  {:x}  knowledge:{raw}", head.id)
                                .unwrap();
                            legacy += 1;
                        }
                        LinkClass::Unwritten(_) => unwritten += 1,
                    }
                }
                if compile {
                    if let Err(error) = validate_typst(&content) {
                        writeln!(diagnostics, "TYPST_ERROR  {:x}  {error}", head.id).unwrap();
                        issues += 1;
                    }
                }
            }
        }
        let entries = entries.len();
        let summary = format!(
            "Checked {} live entries ({archived} archived, links not scanned), \
         {issues} issues ({legacy} legacy anchor, {unwritten} unwritten target)",
            entries - archived
        );
        let mut observations = Vec::new();
        if stateless > 0 {
            observations.push(format!(
                "{stateless} entries have no current state: every member is superseded \
                 (a supersedes cycle, or a claim from outside the Knowledge); knowledge history \
                 reads them"
            ));
        }
        if !several.is_empty() {
            observations.push(format!(
                "{} current revisions carry several titles, contents or authors; \
                 knowledge show prints each reading",
                several.len()
            ));
        }
        Ok((summary, diagnostics, issues, observations))
    })?;
    out.text(format!("{diagnostics}"))?;
    out.line(format!("{summary}"))?;
    if issues == 0 {
        out.line(format!("All clear!"))?;
    }
    for observation in observations {
        out.note(observation)?;
    }
    Ok(())
}

enum ReferenceLineResolution {
    AlreadyFull,
    Expanded(String),
}

fn resolve_reference_line(
    line: &str,
    resolver: ReferenceResolver<'_, FactArchive>,
) -> Result<ReferenceLineResolution> {
    let (scheme, rest) = line
        .split_once(':')
        .ok_or_else(|| anyhow!("no scheme:selector format"))?;
    let expanded = resolver.expand(scheme, rest)?;
    let canonical = format!("{scheme}:{expanded}");
    if canonical == line {
        Ok(ReferenceLineResolution::AlreadyFull)
    } else {
        Ok(ReferenceLineResolution::Expanded(canonical))
    }
}

fn cmd_fix_truncated(
    storage: KnowledgeStorage<'_>,
    input: String,
    out: &mut Out<'_>,
) -> Result<()> {
    let (view, files) = storage.view_with_scope(FILES_SCOPE_ID, "Files", |view, files| {
        Ok((view.clone(), files.clone()))
    })?;
    let resolver = ReferenceResolver {
        knowledge: &view.facts,
        files: Some(&files),
    };
    for line in input.lines().map(str::trim).filter(|line| !line.is_empty()) {
        match resolve_reference_line(line, resolver) {
            Ok(ReferenceLineResolution::AlreadyFull) => {}
            Ok(ReferenceLineResolution::Expanded(value)) => out.line(format!("{line}\t{value}"))?,
            Err(error) => out.line(format!("FAILED: {line} — {error}"))?,
        }
    }
    Ok(())
}

fn cmd_lint(
    storage: KnowledgeStorage<'_>,
    fix: bool,
    check: bool,
    out: &mut Out<'_>,
) -> Result<()> {
    let (report, changed, revisions, unfixed, old_scheme) =
        storage.view_with_scope(FILES_SCOPE_ID, "Files", |view, files| {
            let resolver = ReferenceResolver {
                knowledge: &view.facts,
                files: Some(files),
            };
            let mut report = String::new();
            let mut old_scheme = 0usize;
            let mut revisions = Vec::new();
            let mut unfixed = Vec::new();
            let mut changed = 0usize;
            for entry in knowledge_model::entries(&view.facts, &view.latest) {
                for head in &entry.frontier {
                    let content = revision_content(&view.reader, head)?;
                    old_scheme += usize::from(link_by_knowledge(&content) != content);
                    let revised = lint_fix(&content, resolver);
                    if revised == content {
                        continue;
                    }
                    changed += 1;
                    if !check {
                        writeln!(
                            report,
                            "would fix {:x} ({})",
                            head.id,
                            revision_title(&view.reader, head)?
                        )
                        .unwrap();
                    }
                    if fix {
                        // A fork, or one revision read several ways, has no
                        // single text to fix; it is named, and the rest of
                        // Knowledge is still fixed.
                        if entry.frontier.len() != 1 {
                            unfixed.push(entry_label(&entry));
                            break;
                        }
                        let title = revision_title(&view.reader, head)?;
                        let tags = head.tags.iter().copied().collect();
                        revisions.push((entry.clone(), title, revised, tags));
                        break;
                    }
                }
            }
            Ok((report, changed, revisions, unfixed, old_scheme))
        })?;
    let mut fragment = Fragment::empty();
    for (entry, title, content, tags) in revisions {
        stage_revision(storage, &mut fragment, Some(&entry), title, content, tags)?;
    }
    if fix && !fragment.facts().is_empty() {
        storage.publish(fragment)?;
    }
    out.text(format!("{report}"))?;
    out.line(format!("{changed} revision(s) need lint fixes"))?;
    if old_scheme > 0 {
        out.line(format!(
            "{old_scheme} revision(s) link with wiki:, written knowledge: when next edited"
        ))?;
    }
    for label in unfixed {
        out.note(format!(
            "not fixed: entry {label} has several current revisions or readings; \
             resolve it with knowledge edit"
        ))?;
    }
    if check && changed > 0 {
        bail!("lint check failed")
    }
    Ok(())
}

fn cmd_batch_export(storage: KnowledgeStorage<'_>) -> Result<Vec<(Id, String)>> {
    let exports = storage.view(|view| {
        let mut exports = Vec::new();
        for entry in knowledge_model::entries(&view.facts, &view.latest) {
            for head in &entry.frontier {
                exports.push((head.id, revision_content(&view.reader, head)?));
            }
        }
        // One file per revision and content, however many readings carry it.
        let mut seen = BTreeSet::new();
        exports.retain(|export| seen.insert(export.clone()));
        Ok(exports)
    })?;
    Ok(exports)
}

fn cmd_batch_import(storage: KnowledgeStorage<'_>, imports: Vec<(Id, String)>) -> Result<()> {
    let revisions = storage.view_with_scope(FILES_SCOPE_ID, "Files", |view, files| {
        let mut revisions = Vec::new();
        for (revision_id, content) in &imports {
            let revision_id = *revision_id;
            let entry = knowledge_model::entry(&view.facts, &view.latest, revision_id)
                .ok_or_else(|| anyhow!("unknown revision {revision_id:x}"))?;
            if entry.frontier.len() != 1 || entry.frontier[0].id != revision_id {
                bail!("stale batch file {revision_id:x}: entry frontier changed");
            }
            let head = &entry.frontier[0];
            if content == &revision_content(&view.reader, head)? {
                continue;
            }
            validate_file_links(content, Some(files), false)
                .with_context(|| format!("batch file {revision_id:x}"))?;
            revisions.push((
                entry.clone(),
                revision_title(&view.reader, head)?,
                content.clone(),
                head.tags.iter().copied().collect(),
            ));
        }
        Ok(revisions)
    })?;
    let mut fragment = Fragment::empty();
    for (entry, title, content, tags) in revisions {
        stage_revision(storage, &mut fragment, Some(&entry), title, content, tags)?;
    }
    if !fragment.facts().is_empty() {
        storage.publish(fragment)?;
    }
    Ok(())
}

/// The Knowledge content the WeMM index reads: each revision's text. The index is
/// derived per commit, so every revision ever written gets rows; which of
/// them are current is decided when a query joins them.
#[cfg(feature = "wemm")]
fn content_attributes() -> [Id; 1] {
    [schema::attrs::content.id()]
}

/// Current revisions ranked by their best WeMM cosine: the index joined at
/// read time to the frontier, so a superseded revision's rows are simply not
/// joined. Archived revisions stay out, as they do in `knowledge list`.
#[cfg(feature = "wemm")]
fn similar_revisions(view: &KnowledgeView, cosines: &ReconstructedCosines) -> Vec<(f64, Id)> {
    type Content = inlineencodings::Handle<blobencodings::UTF8String>;
    let mut best: HashMap<Id, f64> = HashMap::new();
    for (revision, content) in find!(
        (revision: Id, content: Inline<Content>),
        and!(
            cosines.similar_to::<Content>(content, f64::NEG_INFINITY),
            view.latest.has(revision),
            pattern!(&view.facts, [{ ?revision @ schema::attrs::content: ?content }]),
        )
    ) {
        let cosine = cosines
            .cosine(&content)
            .expect("similar_to binds scored contents");
        best.entry(revision)
            .and_modify(|kept| *kept = kept.max(cosine))
            .or_insert(cosine);
    }
    let mut ranked: Vec<(f64, Id)> = best
        .into_iter()
        .filter(|(revision, _)| {
            !knowledge_model::revision_records(&view.facts, *revision)
                .iter()
                .any(|record| record.tags.contains(&schema::TAG_ARCHIVED_ID))
        })
        .map(|(revision, cosine)| (cosine, revision))
        .collect();
    ranked.sort_by(|a, b| b.0.total_cmp(&a.0).then(a.1.cmp(&b.1)));
    ranked
}

#[cfg(feature = "wemm")]
fn similar_scores(
    storage: KnowledgeStorage<'_>,
    scorer: crate::wemm::Scorer<'_>,
    query: &str,
) -> Result<(Vec<(f64, Id)>, Option<String>)> {
    storage.storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let pile = writer.store();
        let source = storage.storage.open_collection_read_as(
            pile,
            schema::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        let query = crate::wemm::Query::Text(query);
        let scores = scorer.cosines(pile, source, &content_attributes(), runtime, query)?;
        scores.require_rows("Knowledge")?;
        views_in(pile, source, &[], runtime, storage.notes, |view, _| {
            Ok((
                similar_revisions(view, &scores.cosines),
                scores.partial_note("Knowledge"),
            ))
        })
    })
}

pub const DEFAULT_SIMILAR_LIMIT: usize = 10;

#[cfg(feature = "wemm")]
fn cmd_similar(
    storage: KnowledgeStorage<'_>,
    scorer: crate::wemm::Scorer<'_>,
    query: String,
    limit: usize,
) -> Result<String> {
    storage.storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let pile = writer.store();
        let source = storage.storage.open_collection_read_as(
            pile,
            schema::DEFAULT_SCOPE_ID,
            &node,
            runtime,
        )?;
        let query = crate::wemm::Query::Text(&query);
        let scores = scorer.cosines(pile, source, &content_attributes(), runtime, query)?;
        scores.require_rows("Knowledge")?;
        views_in(pile, source, &[], runtime, storage.notes, |view, _| {
            let ranked = similar_revisions(view, &scores.cosines);
            let total = ranked.len();
            let take = if limit == 0 { total } else { limit.min(total) };
            let mut report = String::new();
            for (score, revision) in ranked.into_iter().take(take) {
                let title = knowledge_model::revision_records(&view.facts, revision)
                    .first()
                    .map(|row| revision_title(&view.reader, row))
                    .transpose()?
                    .unwrap_or_default();
                writeln!(report, "{score:6.3}  {revision:x}  {title}").unwrap();
            }
            if limit > 0 && total > limit {
                writeln!(
                    report,
                    "(showing top {take} of {total} similar revisions; pass a larger limit or limit=0 for all)"
                )
                .unwrap();
            }
            if let Some(note) = scores.partial_note("Knowledge") {
                writeln!(report, "{note}").unwrap();
            }
            Ok(report)
        })
    })
}

mod typst_validate {
    use typst::diag::FileResult;
    use typst::foundations::{Bytes, Datetime};
    use typst::layout::PagedDocument;
    use typst::syntax::{FileId, Source, VirtualPath};
    use typst::text::{Font, FontBook};
    use typst::utils::LazyHash;
    use typst::{Library, LibraryExt, World};

    pub struct ValidateWorld {
        library: LazyHash<Library>,
        book: LazyHash<FontBook>,
        main_id: FileId,
        source: Source,
    }

    impl ValidateWorld {
        pub fn new(content: &str) -> Self {
            let main_id = FileId::new(None, VirtualPath::new("main.typ"));
            Self {
                library: LazyHash::new(Library::default()),
                book: LazyHash::new(FontBook::new()),
                main_id,
                source: Source::new(main_id, content.to_owned()),
            }
        }
        pub fn validate(&self) -> Result<(), Vec<String>> {
            match typst::compile::<PagedDocument>(self).output {
                Ok(_) => Ok(()),
                Err(errors) => {
                    let errors: Vec<String> = errors
                        .iter()
                        .filter(|error| !error.message.contains("no font"))
                        .map(|error| error.message.to_string())
                        .collect();
                    if errors.is_empty() {
                        Ok(())
                    } else {
                        Err(errors)
                    }
                }
            }
        }
    }
    impl World for ValidateWorld {
        fn library(&self) -> &LazyHash<Library> {
            &self.library
        }
        fn book(&self) -> &LazyHash<FontBook> {
            &self.book
        }
        fn main(&self) -> FileId {
            self.main_id
        }
        fn source(&self, id: FileId) -> FileResult<Source> {
            if id == self.main_id {
                Ok(self.source.clone())
            } else {
                Err(typst::diag::FileError::NotFound(
                    id.vpath().as_rootless_path().into(),
                ))
            }
        }
        fn file(&self, id: FileId) -> FileResult<Bytes> {
            Err(typst::diag::FileError::NotFound(
                id.vpath().as_rootless_path().into(),
            ))
        }
        fn font(&self, _index: usize) -> Option<Font> {
            None
        }
        fn today(&self, _offset: Option<i64>) -> Option<Datetime> {
            None
        }
    }
}

#[path = "transfer.rs"]
mod transfer;
pub use transfer::{
    Carried, Presence, Reason, Reference, ReferenceKind, TransferOptions, TransferReport,
};

#[cfg(test)]
#[path = "plan_tests.rs"]
mod plan_tests;

#[cfg(test)]
#[path = "transfer_tests.rs"]
mod transfer_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::load_signer;
    use anybytes::Bytes;
    use std::fs::File;
    use triblespace::core::blob::MemoryBlobStoreSnapshot;
    use triblespace::core::repo::{BlobStoreList, MissingBlob, WantRead};

    #[test]
    fn typed_knowledge_reopens_with_its_author_and_search_covers() -> Result<()> {
        use triblespace::core::{signing::SCHEME_ML_DSA_44, signing_key_file};
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("knowledge.pile");
        File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let owner = Storage::shared_local(path, Some(key));
        let knowledge = Knowledge::with_storage(owner.clone());
        let first = knowledge.create("Freesia", "Yellow flowers", &[], false)?;
        assert_eq!(crate::knowledge::index::index(&owner)?, [1; 4]);
        knowledge.create("Violet", "Small blossoms", &[], false)?;
        owner.close()?;
        assert!(knowledge
            .show(&format!("{first:x}"), true)?
            .value
            .contains("Yellow flowers"));
        assert!(knowledge
            .search("blossoms", false, false)?
            .value
            .contains("Violet"));
        let health = crate::knowledge::health::KnowledgeHealth::with_storage(owner.clone());
        assert_eq!(health.health()?.value.entries, 2);
        let crate::storage::Author::Keyed(handle) = owner.node_key()?.author() else {
            unreachable!()
        };
        for need in [
            crate::knowledge::index::Need::Word,
            crate::knowledge::index::Need::Trigram,
        ] {
            knowledge.storage().search_view(need, |view| {
                use triblespace::core::repo::KeyedCommitRead;
                assert!(view.search_covers.is_some());
                let commits = view.reader.keyed_commits(view.source)?;
                assert_eq!(commits.len(), 2);
                assert!(commits.iter().all(|commit| commit.public_key() == handle));
                let author = knowledge_model::revision_records(&view.facts, first)[0].author.unwrap();
                assert!(find!(key: Inline<inlineencodings::Handle<triblespace::core::signing::SigningPublicKey>>,
                    pattern!(&view.facts, [{ author @ schema::attrs::author_key: ?key }])
                ).any(|key| key == handle));
                let model = FrontierModel::load(&view.reader, &view.facts, &view.latest)?;
                assert_eq!(model.classify(author), LinkClass::Unwritten(Some(knowledge_model::OtherKind::Author)));
                Ok(())
            })?;
        }
        owner.close()
    }

    #[test]
    fn typst_validation_world_refuses_external_sources_and_files() {
        use typst::syntax::{FileId, VirtualPath};
        use typst::World;

        let world = typst_validate::ValidateWorld::new("resident text");
        let external = FileId::new(None, VirtualPath::new("external.typ"));
        assert!(world.source(external).is_err());
        assert!(world.file(external).is_err());
        assert!(world.source(world.main()).is_ok());
        assert!(validate_typst("#include \"external.typ\"").is_err());
        assert!(validate_typst("#read(\"external.typ\")").is_err());
    }

    struct Fixture {
        _directory: tempfile::TempDir,
        pile: PathBuf,
        key: PathBuf,
        storage: Storage,
    }

    impl Fixture {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let pile = directory.path().join("wiki.pile");
            let key = directory.path().join("wiki.key");
            File::create(&pile).unwrap();
            crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
            Self {
                _directory: directory,
                storage: Storage::new(pile.clone(), Some(key.clone())),
                pile,
                key,
            }
        }

        fn storage(&self) -> KnowledgeStorage<'_> {
            KnowledgeStorage {
                storage: &self.storage,
                notes: None,
                writer: None,
            }
        }

        /// The maintenance worker's carry: every view derived from the Knowledge
        /// source, and from each auxiliary source given, as the daemon does
        /// between a raw commit and a read. A read attaches what was carried
        /// and never maintains; a publish ensures its own images itself.
        fn carry(&self, auxiliaries: &[Collection<blobencodings::SimpleArchive>]) {
            self.storage
                .with_pile(|pile, signer| {
                    crate::knowledge::carry_for_tests(pile, signer);
                    for &source in auxiliaries {
                        crate::storage::carry_facts(pile, source, signer);
                    }
                    Ok(())
                })
                .unwrap();
        }
    }

    /// Plant one more Knowledge foundation through the raw pile, returning
    /// its handle in hex.
    fn plant_knowledge(
        fixture: &Fixture,
        plant: impl FnOnce(
            &mut triblespace::core::repo::pile::Pile,
            Collection<blobencodings::SimpleArchive>,
            &ed25519_dalek::SigningKey,
        )
            -> Result<Inline<inlineencodings::Handle<blobencodings::SimpleArchive>>>,
    ) -> String {
        let handle = fixture
            .storage
            .with_pile(|pile, signer| {
                let source =
                    open_configured(pile, schema::DEFAULT_SCOPE_ID, signer.verifying_key())?;
                plant(pile, source, signer)
            })
            .unwrap();
        hex::encode(handle.raw)
    }

    /// A revision written by a persona records that Relations person as an
    /// authorship beside the signer's, outside the revision's identity: the
    /// id is the one the same text gets with no writer, the identity author
    /// stays the signing key, an unknown persona is refused rather than
    /// guessed, and a revision without a persona still shows (goal 28ea283c).
    #[test]
    fn a_revision_records_its_writer_beside_an_unchanged_id() {
        let fixture = Fixture::new();
        let writer = crate::relations::operations::Relations::with_storage(fixture.storage.clone())
            .add(
                crate::relations::ProfileInput {
                    label: "test-writer".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap()
            .person;
        let knowledge = Knowledge::with_storage(fixture.storage.clone());
        let plain = knowledge
            .create("a written page", "Its body.", &[], false)
            .unwrap();
        let by = knowledge
            .by(Some("test-writer"))
            .create("a written page", "Its body.", &[], false)
            .unwrap();
        assert_eq!(
            by, plain,
            "the writer is not part of the revision's identity"
        );
        let alone = knowledge
            .create("an unclaimed page", "Nobody said.", &[], false)
            .unwrap();
        assert!(knowledge
            .by(Some("nobody-by-that-name"))
            .create("a written page", "Its body.", &[], false)
            .is_err());

        let (_, key_author) = fixture.storage().author_fragment().unwrap();
        fixture
            .storage()
            .view(|view| {
                let records = knowledge_model::revision_records(&view.facts, plain);
                assert_eq!(records.len(), 1);
                assert_eq!(records[0].author, Some(key_author), "identity author stays");
                assert_eq!(revision_writers(&records[0]), BTreeSet::from([writer]));
                let records = knowledge_model::revision_records(&view.facts, alone);
                assert!(revision_writers(&records[0]).is_empty());
                Ok(())
            })
            .unwrap();

        // Ordinary show is the same bytes with or without a writer: the wake
        // replays it as a pair and renders it through `render_show`.
        let shown = knowledge.show(&format!("{plain:x}"), true).unwrap();
        let rendered = fixture
            .storage()
            .view(|view| render_show(&view.facts, &view.latest, &view.reader, plain, false))
            .unwrap();
        assert_eq!(shown.value, rendered);
        assert!(!shown.contains("test-writer"), "{}", shown.value);
        let history = knowledge.history(&format!("{plain:x}")).unwrap();
        assert!(history.contains("by=test-writer"), "{}", history.value);
        let history = knowledge.history(&format!("{alone:x}")).unwrap();
        assert!(!history.contains("by="), "{}", history.value);
        let shown = knowledge.show(&format!("{alone:x}"), true).unwrap();
        assert!(shown.contains("Nobody said."), "{}", shown.value);
    }

    /// A Knowledge foundation stranded on another host: reads
    /// and a new entry answer over what is here and name it; a write that
    /// supersedes the frontier it saw still refuses, because a newer head
    /// may be held in the foundation that is away.
    #[test]
    fn reads_go_on_while_a_knowledge_foundation_is_away() {
        let fixture = Fixture::new();
        let knowledge = Knowledge::with_storage(fixture.storage.clone());
        let here = knowledge
            .create("resident page", "Resident body.", &[], false)
            .unwrap();
        let (away_tag, _, _) = knowledge_model::tag_record("away tag").unwrap();
        let away = plant_knowledge(&fixture, |pile, source, signer| {
            crate::storage::residual_fixture::strand(pile, source, signer, away_tag)
        });
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away));
        let selector = format!("{here:x}");

        // (a) A new entry supersedes nothing: it is written, naming the gap.
        let created = knowledge
            .create_noted("added meanwhile", "Added body.", &[], false)
            .unwrap();
        assert!(named(&created.notes), "{:?}", created.notes);

        // (b) Reads answer over what is here and name it.
        let shown = knowledge.show(&selector, false).unwrap();
        assert!(shown.contains("Resident body.") && named(&shown.notes));
        let listed = knowledge.list(&ListOptions::default()).unwrap();
        assert!(listed.contains("resident page") && listed.contains("added meanwhile"));
        assert!(named(&listed.notes));
        assert!(named(&knowledge.history(&selector).unwrap().notes));
        assert!(named(
            &knowledge.search("Resident", false, false).unwrap().notes
        ));
        let health =
            crate::knowledge::health::KnowledgeHealth::with_storage(fixture.storage.clone());
        assert!(named(&health.health().unwrap().notes));
        let mut parts = Vec::new();
        knowledge
            .tags(&mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }))
            .unwrap();
        assert!(
            parts.iter().any(|part| format!("{part:?}").contains(&away)),
            "{parts:?}"
        );

        // Not finding an entry while a foundation is away says so.
        let missing = knowledge.show("0123456789abcdef", false).unwrap_err();
        assert!(format!("{missing:#}").contains(&away), "{missing:#}");

        // (d) Superseding writes stay strict.
        let edit = knowledge
            .edit(&selector, Some("Edited body."), None, &[], false)
            .unwrap_err();
        assert!(
            edit.downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_some(),
            "{edit:#}"
        );
        assert!(knowledge.archive(&selector).is_err());
    }

    #[test]
    fn a_malformed_raw_knowledge_foundation_stays_pending() {
        let fixture = Fixture::new();
        let knowledge = Knowledge::with_storage(fixture.storage.clone());
        let here = knowledge
            .create("resident page", "Resident body.", &[], false)
            .unwrap();
        let pending = plant_knowledge(&fixture, crate::storage::residual_fixture::malformed);
        let before = fixture
            .storage
            .with_pile(|pile, _| Ok(pile.snapshot()?.records()?.collect::<Result<Vec<_>, _>>()?))
            .unwrap();
        let shown = knowledge.show(&format!("{here:x}"), false).unwrap();
        assert!(shown.contains("Resident body."));
        assert!(shown.notes.iter().any(|note| note.contains(&pending)));
        let listed = knowledge.list(&ListOptions::default()).unwrap();
        assert!(listed.contains("resident page"));
        assert!(listed.notes.iter().any(|note| note.contains(&pending)));
        let health =
            crate::knowledge::health::KnowledgeHealth::with_storage(fixture.storage.clone())
                .health()
                .unwrap();
        assert!(health.notes.iter().any(|note| note.contains(&pending)));
        let error = knowledge
            .edit(&format!("{here:x}"), Some("replacement"), None, &[], false)
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_some(),
            "{error:#}"
        );
        let after = fixture
            .storage
            .with_pile(|pile, _| Ok(pile.snapshot()?.records()?.collect::<Result<Vec<_>, _>>()?))
            .unwrap();
        assert_eq!(
            before, after,
            "reads and refused edits do not map the raw fault"
        );
    }

    #[test]
    fn a_malformed_selected_knowledge_attachment_fails_reads_loudly() {
        let fixture = Fixture::new();
        let knowledge = Knowledge::with_storage(fixture.storage.clone());
        let here = knowledge
            .create("resident page", "Resident body.", &[], false)
            .unwrap();
        crate::storage::residual_fixture::malformed_attachment_in(
            &fixture.storage,
            schema::DEFAULT_SCOPE_ID,
        );
        let error = knowledge.show(&format!("{here:x}"), false).unwrap_err();
        assert!(
            error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_none(),
            "a fault is not an unread gap: {error:#}"
        );
        assert!(knowledge.list(&ListOptions::default()).is_err());
        assert!(
            crate::knowledge::health::KnowledgeHealth::with_storage(fixture.storage.clone())
                .health()
                .is_err()
        );
    }

    #[test]
    fn successive_publications_advance_the_views_a_reader_prepares() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let (succinct, rank9, latest) = fixture
            .storage
            .with_pile(|pile, signer| {
                let source =
                    open_configured(pile, schema::DEFAULT_SCOPE_ID, signer.verifying_key())?;
                let succinct = pile.attach(source, simple_to_succinct())?;
                let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
                Ok((
                    succinct,
                    rank9,
                    knowledge_model::latest_for_source(pile, source)?,
                ))
            })
            .unwrap();
        let observe = || {
            fixture
                .storage
                .with_pile(|pile, signer| {
                    let snapshot = pollster::block_on(async {
                        drop(pile.maintain_attached(succinct, signer).await?);
                        drop(pile.maintain_attached(rank9, signer).await?);
                        pile.maintain_attached(latest, signer).await
                    })?;
                    Ok((
                        snapshot.read_facts(rank9)?,
                        snapshot.attached(latest)?.view::<LatestIndex>()?,
                    ))
                })
                .unwrap()
        };
        let mut first = Fragment::empty();
        let root = stage_revision(
            storage,
            &mut first,
            None,
            "first".into(),
            "body".into(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(first).unwrap();
        let (first_facts, first_latest) = observe();
        let entry = knowledge_model::entry(&first_facts, &first_latest, root).unwrap();
        let mut successor = Fragment::empty();
        let next = stage_revision(
            storage,
            &mut successor,
            Some(&entry),
            "next".into(),
            "new body".into(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(successor).unwrap();
        let (facts, latest) = observe();
        let current = knowledge_model::entry(&facts, &latest, root).unwrap();
        assert_eq!(
            current
                .frontier
                .iter()
                .map(|head| head.id)
                .collect::<Vec<_>>(),
            vec![next]
        );
        assert_eq!(
            entry
                .frontier
                .iter()
                .map(|head| head.id)
                .collect::<Vec<_>>(),
            vec![root]
        );
        assert!(first_latest.contains(root));
        assert!(!latest.contains(root));
        assert!(latest.contains(next));
    }

    #[test]
    fn reads_keep_stored_revisions_and_name_pending_raw_commits_until_host_upkeep() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let source = storage
            .with_pile(|pile, signer, _| {
                Ok(crate::collection_names::open(
                    pile,
                    schema::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?)
            })
            .unwrap();
        let mut genesis = Fragment::empty();
        let root = stage_revision(
            storage,
            &mut genesis,
            None,
            "original".to_owned(),
            "old body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage
            .with_pile(|pile, signer, _| {
                pile.commit(source, signer, genesis)?;
                Ok(())
            })
            .unwrap();
        // A raw commit is the worker's to carry; no read images it.
        fixture.carry(&[]);
        let owner_read = |notes: Option<&std::cell::RefCell<Vec<String>>>| {
            storage.with_pile(|pile, _, runtime| {
                views_in(
                    pile,
                    source,
                    &[],
                    runtime,
                    notes,
                    |view, _| Ok(view.clone()),
                )
            })
        };
        let current = owner_read(None).unwrap();
        let entry = knowledge_model::entry(&current.facts, &current.latest, root).unwrap();
        let mut successor = Fragment::empty();
        let next = stage_revision(
            storage,
            &mut successor,
            Some(&entry),
            "current".to_owned(),
            "new body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let pending = storage
            .with_pile(|pile, signer, _| Ok(pile.commit(source, signer, successor)?.data()))
            .unwrap();
        let pending = hex::encode(pending.raw);

        // Raw received facts have no host attachment yet. Strict reads refuse;
        // noted reads retain the old stored revision and name the gap without
        // constructing or publishing the successor's image.
        let before = storage
            .with_pile(|pile, _, _| {
                Ok(pile.snapshot()?.records()?.collect::<Result<Vec<_>, _>>()?)
            })
            .unwrap();
        match owner_read(None) {
            Err(error) => assert!(
                error
                    .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                    .is_some(),
                "{error:#}",
            ),
            Ok(_) => panic!("strict read must refuse the pending successor"),
        }
        let notes = std::cell::RefCell::new(Vec::new());
        let resident = owner_read(Some(&notes)).unwrap();
        assert!(
            notes.borrow().iter().any(|note| note.contains(&pending)),
            "the pending foundation must be named"
        );
        let entry = knowledge_model::entry(&resident.facts, &resident.latest, root).unwrap();
        assert_eq!(
            entry
                .frontier
                .iter()
                .map(|head| head.id)
                .collect::<Vec<_>>(),
            [root]
        );
        assert_eq!(
            revision_content(&resident.reader, &entry.frontier[0]).unwrap(),
            "old body"
        );
        assert!(!knowledge_model::revision_ids(&resident.facts).contains(&next));
        assert_eq!(
            storage
                .with_pile(|pile, _, _| Ok(pile
                    .snapshot()?
                    .records()?
                    .collect::<Result<Vec<_>, _>>()?))
                .unwrap(),
            before,
            "a read publishes nothing",
        );

        // Explicit host upkeep attaches the successor; a fresh read advances.
        fixture.carry(&[]);
        let current = owner_read(None).unwrap();
        let entry = knowledge_model::entry(&current.facts, &current.latest, root).unwrap();
        assert_eq!(
            entry
                .frontier
                .iter()
                .map(|head| head.id)
                .collect::<Vec<_>>(),
            [next]
        );
        assert_eq!(
            revision_content(&current.reader, &entry.frontier[0]).unwrap(),
            "new body"
        );
    }

    #[test]
    fn owner_reads_report_cold_selected_source_or_auxiliary_members() {
        for cold_auxiliary in [false, true] {
            let fixture = Fixture::new();
            let storage = fixture.storage();
            let mut genesis = Fragment::empty();
            let root = stage_revision(
                storage,
                &mut genesis,
                None,
                "resident revision".to_owned(),
                "resident body".to_owned(),
                BTreeSet::new(),
            )
            .unwrap();
            let auxiliary_marker = ufoid();
            let (source, auxiliary) = storage
                .with_pile(|pile, signer, _| {
                    let source = crate::collection_names::open(
                        pile,
                        schema::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                    )?;
                    let auxiliary = crate::collection_names::open(
                        pile,
                        FILES_SCOPE_ID,
                        signer.verifying_key(),
                    )?;
                    pile.commit(source, signer, genesis)?;
                    pile.commit(
                        auxiliary,
                        signer,
                        entity! { &auxiliary_marker @ metadata::tag: &auxiliary_marker },
                    )?;
                    Ok((source, auxiliary))
                })
                .unwrap();
            // A raw commit is the worker's to carry, the Files marker's too;
            // every member is still warm here, so the carry needs no cold bytes.
            fixture.carry(&[auxiliary]);
            let warm = storage
                .with_pile(|pile, _, runtime| {
                    views_in(
                        pile,
                        source,
                        &[(auxiliary, "Files")],
                        runtime,
                        None,
                        |view, auxiliaries| {
                            let entry = knowledge_model::entry(&view.facts, &view.latest, root).unwrap();
                            assert_eq!(
                                entry.frontier.iter().map(|head| head.id).collect::<Vec<_>>(),
                                [root],
                            );
                            assert_eq!(
                                revision_content(&view.reader, &entry.frontier[0])?,
                                "resident body",
                            );
                            assert_eq!(
                                find!(id: Id, pattern!(&auxiliaries[0], [{ ?id @ metadata::tag: &auxiliary_marker }]))
                                    .collect::<Vec<_>>(),
                                [*auxiliary_marker],
                            );
                            Ok(view.clone())
                        },
                    )
                })
                .unwrap();
            let entry = knowledge_model::entry(&warm.facts, &warm.latest, root).unwrap();
            let later = if cold_auxiliary {
                let marker = ufoid();
                entity! { &marker @ metadata::tag: &marker }
            } else {
                let mut fragment = Fragment::empty();
                stage_revision(
                    storage,
                    &mut fragment,
                    Some(&entry),
                    "cold revision".to_owned(),
                    "cold body".to_owned(),
                    BTreeSet::new(),
                )
                .unwrap();
                fragment
            };

            storage
                .with_pile(|pile, signer, runtime| {
                    let mut remote = MemoryRepo::default();
                    let arriving = remote.commit(
                        if cold_auxiliary { auxiliary } else { source },
                        signer,
                        later,
                    )?;
                    pile.insert(triblespace::core::collection::CollectionRecord::Commit(
                        arriving,
                    ))?;
                    let cold = inlineencodings::Handle::<blobencodings::SimpleArchive>::from_hash(
                        arriving.data(),
                    );
                    let before = pile.snapshot()?;
                    let selected_source = if cold_auxiliary { auxiliary } else { source };
                    assert!(selected_source.admitted(&before)?.contains(cold));
                    assert!(!before.contains_blob(cold)?);
                    let records = before.records()?.collect::<Result<Vec<_>, _>>()?;
                    assert!(pile.health().started_at.is_none());
                    assert!(!pile.health().store.serving_snapshot);

                    let error = views_in(
                        pile,
                        source,
                        &[(auxiliary, "Files")],
                        runtime,
                        None,
                        |_, _| -> Result<()> {
                            panic!("an incomplete observation must not reach the reader")
                        },
                    )
                    .unwrap_err();
                    let incomplete = error
                        .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                        .unwrap();
                    assert_eq!(incomplete.unread.collection(), selected_source);
                    assert_eq!(incomplete.unread.members().collect::<Vec<_>>(), vec![cold]);
                    let after = pile.snapshot()?;
                    assert!(!after.contains_blob(cold)?);
                    assert_eq!(after.records()?.collect::<Result<Vec<_>, _>>()?, records);
                    assert_eq!(after.wants()?.count(), 0);
                    // Exact acquisition may start the demand-side host, but
                    // cannot publish this foreground observation for serving.
                    let health = pile.health();
                    assert!(!health.store.serving_snapshot);
                    assert!(health.store.last_snapshot_published_at.is_none());
                    Ok(())
                })
                .unwrap();
        }
    }

    /// Model the exact requested bytes arriving from a concurrent replicator
    /// between a resident miss and the live store's acquisition attempt.
    /// Returning the original miss still exercises the production retry loop.
    fn supply_selected_blob(
        fixture: &Fixture,
        remote: &MemoryBlobStoreSnapshot,
        error: &anyhow::Error,
    ) -> Inline<inlineencodings::Handle<blobencodings::UnknownBlob>> {
        let missing = error
            .chain()
            .find_map(|error| error.downcast_ref::<MissingBlob>())
            .expect("the selected payload must identify its exact missing handle");
        let bytes: Bytes = remote.get(missing.handle).unwrap();
        let mut arrival = crate::storage::open_pile_strict(&fixture.pile).unwrap();
        assert_eq!(
            arrival.put::<blobencodings::UnknownBlob, _>(bytes).unwrap(),
            missing.handle
        );
        arrival.close().unwrap();
        missing.handle
    }

    #[test]
    fn sparse_payload_retry_keeps_selected_revision_and_publishes_only_after_preparation() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut genesis = Fragment::empty();
        let (tag_fragment, tag, _) = knowledge_model::tag_record("selected-tag").unwrap();
        genesis += tag_fragment;
        let root = stage_revision(
            storage,
            &mut genesis,
            None,
            "selected title".to_owned(),
            "selected original body".to_owned(),
            BTreeSet::from([tag]),
        )
        .unwrap();
        let unrelated = stage_revision(
            storage,
            &mut genesis,
            None,
            "unrelated title".to_owned(),
            "unrelated body stays cold".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let selected = knowledge_model::revision_records(genesis.facts(), root).remove(0);
        let cold = knowledge_model::revision_records(genesis.facts(), unrelated).remove(0);
        let mut remote = genesis.blobs().clone();
        let remote = remote.snapshot().unwrap();
        genesis.blobs_mut().keep([]);
        storage.publish(genesis).unwrap();

        // This later revision is staged before the read but arrives only on
        // its first payload miss. The selected frontier must not follow it.
        let (_, author) = storage.author_fragment().unwrap();
        let (arrival, later) = knowledge_model::revision_record(RevisionDraft {
            title: "later title".to_owned(),
            content: "later body".to_owned(),
            tags: BTreeSet::from([tag]),
            predecessors: BTreeSet::from([root]),
            author,
            authored_at: point(2.0),
        })
        .unwrap();
        let mut arrival = Some(arrival);
        let mut requested = Vec::new();
        let mut original = None::<FacultySnapshot>;
        let (report, entry, title, content) = storage
            .view(|view| {
                original.get_or_insert_with(|| view.reader.clone());
                let entry = mutation_entry(view, &format!("{root:x}"))?;
                assert_eq!(
                    entry
                        .frontier
                        .iter()
                        .map(|head| head.id)
                        .collect::<Vec<_>>(),
                    [root]
                );
                let head = &entry.frontier[0];
                let prepared = (|| {
                    Ok((
                        render_revision(&view.facts, &view.reader, head)?,
                        entry.clone(),
                        revision_title(&view.reader, head)?,
                        revision_content(&view.reader, head)?,
                    ))
                })();
                if let Err(error) = &prepared {
                    requested.push(supply_selected_blob(&fixture, &remote, error));
                    if let Some(arrival) = arrival.take() {
                        let signer = load_signer(&fixture.pile, Some(&fixture.key))?;
                        let mut writer = crate::storage::open_pile_strict(&fixture.pile)?;
                        let source = open_configured(
                            &mut writer,
                            schema::DEFAULT_SCOPE_ID,
                            signer.verifying_key(),
                        )?;
                        writer.commit(source, &signer, arrival)?;
                        writer.close()?;
                    }
                }
                prepared
            })
            .unwrap();
        assert!(report.contains("selected original body"));
        assert!(!report.contains("later body"));
        assert_eq!(
            requested.len(),
            3,
            "only the selected title, tag name, and body are read"
        );
        let original = original.unwrap();
        for handle in &requested {
            assert!(!original.contains_blob(*handle).unwrap());
        }
        assert!(requested.contains(&selected.title.transmute()));
        assert!(requested.contains(&selected.content.transmute()));
        assert!(!requested.contains(&cold.title.transmute()));
        assert!(!requested.contains(&cold.content.transmute()));

        // Authored time and publication happen once, after every retry. The
        // concurrent revision remains a separate visible frontier branch.
        let mut edit = Fragment::empty();
        let written = stage_revision(
            storage,
            &mut edit,
            Some(&entry),
            title,
            format!("{content}\nprepared once"),
            BTreeSet::from([tag]),
        )
        .unwrap();
        storage.publish(edit).unwrap();
        storage
            .view(|view| {
                let entry = mutation_entry(view, &format!("{root:x}"))?;
                assert_eq!(
                    entry
                        .frontier
                        .iter()
                        .map(|head| head.id)
                        .collect::<BTreeSet<_>>(),
                    BTreeSet::from([later, written])
                );
                let written = knowledge_model::revision_records(&view.facts, written).remove(0);
                assert_eq!(
                    written.authorships.len(),
                    1,
                    "retrying text must not repeat authored observations"
                );
                assert!(!view.reader.contains_blob(cold.title).unwrap());
                assert!(!view.reader.contains_blob(cold.content).unwrap());
                assert_eq!(view.reader.wants().unwrap().count(), 0);
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn a_cold_tag_name_is_not_absence_and_mint_does_not_republish_it() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let (mut tag, expected, _) = knowledge_model::tag_record("known-cold-tag").unwrap();
        let mut remote = tag.blobs().clone();
        let remote = remote.snapshot().unwrap();
        tag.blobs_mut().keep([]);
        storage.publish(tag).unwrap();
        let mut requested = Vec::new();
        let ids = storage
            .view(|view| {
                let result = tag_ids_named(&view.facts, &view.reader, "known-cold-tag");
                if let Err(error) = &result {
                    requested.push(supply_selected_blob(&fixture, &remote, error));
                }
                result
            })
            .unwrap();
        assert_eq!(ids, BTreeSet::from([expected]));
        assert_eq!(requested.len(), 1);
        let before = fs::read(&fixture.pile).unwrap();
        cmd_tag_mint(storage, "known-cold-tag".to_owned()).unwrap();
        assert_eq!(
            fs::read(&fixture.pile).unwrap(),
            before,
            "an existing cold tag must not be republished"
        );
    }

    #[test]
    fn edit_joins_the_complete_current_frontier() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut genesis = Fragment::empty();
        let root = stage_revision(
            storage,
            &mut genesis,
            None,
            "root".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        let current = storage.view(|view| Ok(view.clone())).unwrap();
        let entry = knowledge_model::entry(&current.facts, &current.latest, root).unwrap();
        let mut forks = Fragment::empty();
        let left = stage_revision(
            storage,
            &mut forks,
            Some(&entry),
            "left".to_owned(),
            "left".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let right = stage_revision(
            storage,
            &mut forks,
            Some(&entry),
            "right".to_owned(),
            "right".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(forks).unwrap();

        cmd_edit(
            storage,
            format!("{left:x}"),
            Some("joined".to_owned()),
            Some("joined".to_owned()),
            Vec::new(),
            true,
        )
        .unwrap();
        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let entry = knowledge_model::entry(&after.facts, &after.latest, left).unwrap();
        assert_eq!(entry.frontier.len(), 1);
        assert_eq!(entry.frontier[0].supersedes, BTreeSet::from([left, right]));
    }

    /// Publish `root`, then supersede it, and hand back both ids.
    fn superseded_pair(storage: KnowledgeStorage<'_>) -> (Id, Id) {
        let mut genesis = Fragment::empty();
        let root = stage_revision(
            storage,
            &mut genesis,
            None,
            "page".to_owned(),
            "first draft".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        cmd_edit(
            storage,
            format!("{root:x}"),
            Some("second draft".to_owned()),
            None,
            Vec::new(),
            true,
        )
        .unwrap();

        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let entry = knowledge_model::entry(&after.facts, &after.latest, root).unwrap();
        assert_eq!(entry.frontier.len(), 1);
        (root, entry.frontier[0].id)
    }

    /// The default reading follows the entry: naming a superseded id returns
    /// what that page says NOW, not the text it said when it was cited.
    #[test]
    fn show_follows_a_superseded_id_to_the_frontier_by_default() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let (root, head) = superseded_pair(storage);
        assert_ne!(root, head, "the fixture must actually supersede something");

        let view = storage.view(|view| Ok(view.clone())).unwrap();
        let shown = selector_revisions(&view, root, true).unwrap();
        assert_eq!(
            shown.iter().map(|r| r.id).collect::<Vec<_>>(),
            vec![head],
            "a superseded selector must resolve forward to the head"
        );
        assert_eq!(
            revision_content(&view.reader, &shown[0]).unwrap(),
            "second draft"
        );
        cmd_show(storage, format!("{root:x}"), false).unwrap();
    }

    /// `--exact` is the whole escape hatch: it must return the frozen text,
    /// or history becomes unreadable.
    #[test]
    fn exact_pins_the_named_revision() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let (root, head) = superseded_pair(storage);

        let view = storage.view(|view| Ok(view.clone())).unwrap();
        let pinned = selector_revisions(&view, root, false).unwrap();
        assert_eq!(pinned.iter().map(|r| r.id).collect::<Vec<_>>(), vec![root]);
        assert_eq!(
            revision_content(&view.reader, &pinned[0]).unwrap(),
            "first draft"
        );
        cmd_show(storage, format!("{root:x}"), true).unwrap();
        // The head still reads as itself under either policy.
        assert_eq!(
            selector_revisions(&view, head, true)
                .unwrap()
                .iter()
                .map(|r| r.id)
                .collect::<Vec<_>>(),
            vec![head]
        );
    }

    /// Following the entry must not soften the one honest failure: an id that
    /// names nothing still fails, with the same message it always had.
    #[test]
    fn an_id_that_names_nothing_still_fails_loudly() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let (_root, _head) = superseded_pair(storage);
        let view = storage.view(|view| Ok(view.clone())).unwrap();

        let absent = "f40312df406d1bf1bb5c94ec954e490b";
        let error = resolve_prefix(&view.facts, absent).unwrap_err().to_string();
        assert!(error.contains("no Knowledge id matches"), "got: {error}");
        assert!(cmd_show(storage, absent.to_owned(), false).is_err());
        assert!(cmd_show(storage, absent.to_owned(), true).is_err());
    }

    /// A forked entry has no single current text. `show` prints EVERY head —
    /// picking one silently is precisely the failure the new default removes —
    /// while `export`, which must emit one document, refuses and names them.
    #[test]
    fn a_forked_frontier_shows_every_head_and_export_refuses() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut genesis = Fragment::empty();
        let root = stage_revision(
            storage,
            &mut genesis,
            None,
            "root".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        let current = storage.view(|view| Ok(view.clone())).unwrap();
        let entry = knowledge_model::entry(&current.facts, &current.latest, root).unwrap();
        let mut forks = Fragment::empty();
        let left = stage_revision(
            storage,
            &mut forks,
            Some(&entry),
            "left".to_owned(),
            "left".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let right = stage_revision(
            storage,
            &mut forks,
            Some(&entry),
            "right".to_owned(),
            "right".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(forks).unwrap();

        let view = storage.view(|view| Ok(view.clone())).unwrap();
        let heads: BTreeSet<Id> = selector_revisions(&view, root, true)
            .unwrap()
            .iter()
            .map(|r| r.id)
            .collect();
        assert_eq!(heads, BTreeSet::from([left, right]));
        cmd_show(storage, format!("{root:x}"), false).unwrap();

        let error = cmd_export(storage, format!("{root:x}"), false)
            .unwrap_err()
            .to_string();
        assert!(error.contains("fork"), "got: {error}");
        assert!(error.contains(&format!("{left:x}")), "got: {error}");
        // Naming one head exactly is how a caller resolves the ambiguity.
        cmd_export(storage, format!("{left:x}"), true).unwrap();
    }

    #[test]
    fn unanchored_native_revision_is_a_cli_selector() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let files = storage
            .view_with_scope(FILES_SCOPE_ID, "Files", |_, files| Ok(files.clone()))
            .unwrap();
        assert!(find!(
            id: Id,
            pattern!(&files, [{ ?id @ metadata::tag: _?kind }])
        )
        .next()
        .is_none());
        let mut fragment = Fragment::empty();
        let revision = stage_revision(
            storage,
            &mut fragment,
            None,
            "native".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(fragment).unwrap();
        let after = storage.view(|view| Ok(view.clone())).unwrap();
        assert_eq!(
            resolve_prefix(&after.facts, &format!("{revision:x}")).unwrap(),
            revision
        );
        let entry = knowledge_model::entry(&after.facts, &after.latest, revision).unwrap();
        assert_eq!(entry.roots, vec![revision]);
    }

    #[test]
    fn lint_preserves_typed_link_while_expanding_the_selector() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut fragment = Fragment::empty();
        let revision = stage_revision(
            storage,
            &mut fragment,
            None,
            "target".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(fragment).unwrap();
        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let short = &format!("{revision:x}")[..8];
        let fixed = lint_fix(
            &format!("[review](wiki:reviews:{short})"),
            ReferenceResolver {
                knowledge: &after.facts,
                files: None,
            },
        );
        assert_eq!(
            fixed,
            format!("#link(\"wiki:reviews:{revision:x}\")[review]")
        );
    }

    /// A citation belongs to the revision that made it, not to the page.
    ///
    /// A1 cites X and its successor A2 does not. Incoming links on X must name
    /// A1 — that citation was really written — and must NOT name A2, whose
    /// text says nothing about X. Naming the entry would have to pick one of
    /// those two answers and would be wrong either way.
    #[test]
    fn backlinks_name_the_citing_revision_not_its_successor() {
        let fixture = Fixture::new();
        let storage = fixture.storage();

        let mut genesis = Fragment::empty();
        let target = stage_revision(
            storage,
            &mut genesis,
            None,
            "target".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let citing = stage_revision(
            storage,
            &mut genesis,
            None,
            "source".to_owned(),
            format!("cites #link(\"wiki:{target:x}\")[target]"),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        // A2: same page, citation removed.
        let current = storage.view(|view| Ok(view.clone())).unwrap();
        let source_entry = knowledge_model::entry(&current.facts, &current.latest, citing).unwrap();
        let mut edit = Fragment::empty();
        let dropped = stage_revision(
            storage,
            &mut edit,
            Some(&source_entry),
            "source".to_owned(),
            "no citation any more".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(edit).unwrap();

        let after = storage.view(|view| Ok(view.clone())).unwrap();
        // `dropped` really is the page's current text, so an entry-scoped
        // answer would have had a live entry to name.
        let source_entry = knowledge_model::entry(&after.facts, &after.latest, citing).unwrap();
        assert_eq!(
            source_entry
                .frontier
                .iter()
                .map(|head| head.id)
                .collect::<Vec<_>>(),
            vec![dropped]
        );

        let target_entry = knowledge_model::entry(&after.facts, &after.latest, target).unwrap();
        let incoming = incoming_revisions(&after, &target_entry).unwrap();
        assert!(
            incoming.contains(&citing),
            "the revision that wrote the citation must be listed"
        );
        assert!(
            !incoming.contains(&dropped),
            "a revision whose text does not cite the target must not be listed"
        );
    }

    /// The same asymmetry, seen through the `--with-backlink-tag` index: the
    /// citing revision's own tags describe the citation, not its successor's.
    #[test]
    fn backlink_summaries_carry_the_citing_revision_tags_only() {
        let fixture = Fixture::new();
        let storage = fixture.storage();

        let mut genesis = Fragment::empty();
        let target = stage_revision(
            storage,
            &mut genesis,
            None,
            "target".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let (citing_tag_fragment, citing_tag, _) = knowledge_model::tag_record("citing").unwrap();
        let (later_tag_fragment, later_tag, _) = knowledge_model::tag_record("later").unwrap();
        genesis += citing_tag_fragment;
        genesis += later_tag_fragment;
        let citing = stage_revision(
            storage,
            &mut genesis,
            None,
            "source".to_owned(),
            format!("cites #link(\"wiki:{target:x}\")[target]"),
            BTreeSet::from([citing_tag]),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        let current = storage.view(|view| Ok(view.clone())).unwrap();
        let source_entry = knowledge_model::entry(&current.facts, &current.latest, citing).unwrap();
        let mut edit = Fragment::empty();
        stage_revision(
            storage,
            &mut edit,
            Some(&source_entry),
            "source".to_owned(),
            "no citation any more".to_owned(),
            BTreeSet::from([later_tag]),
        )
        .unwrap();
        storage.publish(edit).unwrap();

        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let summaries = backlink_summaries(&after.reader, &after.facts).unwrap();
        assert_eq!(
            summaries.get(&target).unwrap().tags,
            BTreeSet::from([citing_tag])
        );
    }

    #[test]
    fn backlink_summaries_index_typed_links_and_source_tags() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut fragment = Fragment::empty();
        let target = stage_revision(
            storage,
            &mut fragment,
            None,
            "target".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        let (tag_fragment, source_tag, _) = knowledge_model::tag_record("source").unwrap();
        fragment += tag_fragment;
        stage_revision(
            storage,
            &mut fragment,
            None,
            "source".to_owned(),
            format!("#link(\"wiki:Reviews:{target:x}\")[review]"),
            BTreeSet::from([source_tag]),
        )
        .unwrap();
        storage.publish(fragment).unwrap();

        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let summaries = backlink_summaries(&after.reader, &after.facts).unwrap();
        let incoming = summaries.get(&target).unwrap();
        assert_eq!(incoming.tags, BTreeSet::from([source_tag]));
        assert_eq!(incoming.types, BTreeSet::from(["reviews".to_owned()]));
    }

    use triblespace::core::metadata;

    fn point(seconds: f64) -> Inline<inlineencodings::NsTAIInterval> {
        let epoch = Epoch::from_tai_seconds(seconds);
        (epoch, epoch).try_to_inline().unwrap()
    }

    /// Anchor A with two versions, v2 current. Returns (facts, A, v1, v2).
    fn legacy_anchor_pair() -> (Fragment, Id, Id, Id) {
        let anchor = genid().id;
        let mut fragment = Fragment::empty();
        let title: schema::TextHandle = fragment.put("T".to_owned());
        let older: schema::TextHandle = fragment.put("first text".to_owned());
        let newer: schema::TextHandle = fragment.put("second text".to_owned());
        let v1 = genid().id;
        let v2 = genid().id;
        fragment += entity! { ExclusiveId::force_ref(&v1) @
            metadata::tag: &schema::KIND_VERSION_ID,
            schema::attrs::fragment: anchor,
            schema::attrs::title: title,
            schema::attrs::content: older,
            metadata::created_at: point(1.0),
        };
        fragment += entity! { ExclusiveId::force_ref(&v2) @
            metadata::tag: &schema::KIND_VERSION_ID,
            schema::attrs::fragment: anchor,
            schema::attrs::title: title,
            schema::attrs::content: newer,
            metadata::created_at: point(2.0),
            metadata::supersedes: v1,
        };
        (fragment, anchor, v1, v2)
    }

    /// A legacy anchor resolves to nothing at all.
    ///
    /// `knowledge lint` rewrote every anchor reference in the corpus to the
    /// anchor's then-current head before this lookup was removed, so what
    /// remains is history: superseded revisions whose text still names an
    /// anchor. Those must be left EXACTLY as written — an unresolvable
    /// reference is a fact about the past, and mangling it would be worse than
    /// leaving it broken. `knowledge check` is what reports it.
    #[test]
    fn a_legacy_anchor_is_not_a_selector_and_is_left_untouched() {
        let (fragment, anchor, v1, _v2) = legacy_anchor_pair();
        let resolver = ReferenceResolver {
            knowledge: fragment.facts(),
            files: None,
        };
        assert!(
            !knowledge_model::revision_records(fragment.facts(), v1).is_empty(),
            "the fixture's legacy versions must load, or this proves nothing"
        );
        let error = resolve_prefix(fragment.facts(), &format!("{anchor:x}"))
            .unwrap_err()
            .to_string();
        assert!(error.contains("no Knowledge id matches"), "got: {error}");

        for content in [
            format!("see #link(\"wiki:{anchor:x}\")[the page]\n"),
            format!("#link(\"wiki:{anchor:x}\")[knowledge:{anchor:x}]\n"),
            format!("context: wiki:{anchor:x} says so\n"),
        ] {
            assert_eq!(lint_fix(&content, resolver), content);
        }
    }

    /// A citation is already pinned, so the pass must not touch it — including
    /// a citation of a SUPERSEDED revision, which names what its author read.
    #[test]
    fn lint_leaves_revision_citations_byte_unchanged() {
        let (fragment, _anchor, v1, v2) = legacy_anchor_pair();
        let resolver = ReferenceResolver {
            knowledge: fragment.facts(),
            files: None,
        };
        for target in [v1, v2] {
            let content = format!("cites #link(\"wiki:{target:x}\")[pinned]\n");
            assert_eq!(lint_fix(&content, resolver), content);
        }
        // A truncated prefix of a revision still resolves, and completing it
        // is a fixpoint.
        let once = lint_fix(&format!("wiki:{}", &format!("{v2:x}")[..12]), resolver);
        assert_eq!(once, format!("wiki:{v2:x}"));
        assert_eq!(lint_fix(&once, resolver), once);
    }

    /// Authoring writes knowledge: links and nothing else: the target, a label,
    /// a bare mention and raw text keep their bytes, and `lint` leaves the old
    /// spelling alone.
    #[test]
    fn authoring_writes_knowledge_links_and_lint_does_not() {
        let (fragment, _anchor, v1, _v2) = legacy_anchor_pair();
        let resolver = ReferenceResolver {
            knowledge: fragment.facts(),
            files: None,
        };
        let content = format!(
            "#link(\"wiki:{v1:x}\")[wiki:{v1:x}] and #link(\"wiki:reviews:{v1:x}\")[b], wiki:{v1:x}\n\
             `#link(\"wiki:{v1:x}\")[raw]` then #link(\"wiki:{v1:x}\")[c]\n\
             ```\n#link(\"wiki:{v1:x}\")[fenced]\n```\n\
             #link(\"knowledge:{v1:x}\")[d] #link(\"https://example.org/wiki:{v1:x}\")[e]"
        );
        assert_eq!(lint_fix(&content, resolver), content);
        let written = link_by_knowledge(&content);
        assert_eq!(
            written,
            format!(
                "#link(\"knowledge:{v1:x}\")[wiki:{v1:x}] and #link(\"knowledge:reviews:{v1:x}\")[b], wiki:{v1:x}\n\
                 `#link(\"wiki:{v1:x}\")[raw]` then #link(\"knowledge:{v1:x}\")[c]\n\
                 ```\n#link(\"wiki:{v1:x}\")[fenced]\n```\n\
                 #link(\"knowledge:{v1:x}\")[d] #link(\"https://example.org/wiki:{v1:x}\")[e]"
            )
        );
        assert_eq!(link_by_knowledge(&written), written);
    }

    /// End to end: `knowledge lint --fix` mints a SUCCESSOR carrying the corrected
    /// reference and leaves the revision it found exactly as it found it.
    #[test]
    fn lint_fix_mints_a_successor_and_never_edits_the_original() {
        let fixture = Fixture::new();
        let storage = fixture.storage();

        let mut genesis = Fragment::empty();
        let target = stage_revision(
            storage,
            &mut genesis,
            None,
            "target".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        let truncated = format!("{target:x}")[..12].to_owned();
        let mut fragment = Fragment::empty();
        let citing = stage_revision(
            storage,
            &mut fragment,
            None,
            "source".to_owned(),
            format!("see #link(\"wiki:{truncated}\")[the page]"),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(fragment).unwrap();

        cmd_lint(storage, true, false, &mut Out::new(&mut |_| Ok(()))).unwrap();

        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let original = knowledge_model::revision_records(&after.facts, citing)
            .into_iter()
            .next()
            .unwrap();
        assert_eq!(
            read_string(&after.reader, original.content).unwrap(),
            format!("see #link(\"wiki:{truncated}\")[the page]"),
            "the original revision is content-addressed and must be untouched"
        );
        let entry = knowledge_model::entry(&after.facts, &after.latest, citing).unwrap();
        assert_eq!(entry.frontier.len(), 1);
        let head = &entry.frontier[0];
        assert_ne!(head.id, citing, "the fix is a successor, not a mutation");
        assert_eq!(head.supersedes, BTreeSet::from([citing]));
        assert_eq!(
            read_string(&after.reader, head.content).unwrap(),
            format!("see #link(\"wiki:{target:x}\")[the page]")
        );
    }

    /// Every read command answers over facts the strict catalog used to
    /// refuse: one revision id with two titles, a supersedes cycle, and a
    /// revision whose predecessor is absent. Each command gives the reading
    /// documented on it; none refuses the collection.
    #[test]
    fn every_read_answers_over_open_world_facts() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut fragment = Fragment::empty();
        let (author_fragment, author) = storage.author_fragment().unwrap();
        fragment += author_fragment;
        let (record, orphan) = knowledge_model::revision_record(RevisionDraft {
            title: "orphan".to_owned(),
            content: "its predecessor never arrived".to_owned(),
            tags: BTreeSet::new(),
            predecessors: BTreeSet::from([genid().id]),
            author,
            authored_at: point(3.0),
        })
        .unwrap();
        fragment += record;
        // A truncated citation, so lint has something to fix here.
        let cited = format!("see wiki:{}", &format!("{orphan:x}")[..12]);
        let doubled = stage_revision(
            storage,
            &mut fragment,
            None,
            "first title".to_owned(),
            cited.clone(),
            BTreeSet::new(),
        )
        .unwrap();
        let other_title: schema::TextHandle = fragment.put("second title".to_owned());
        fragment +=
            entity! { ExclusiveId::force_ref(&doubled) @ schema::attrs::title: other_title };
        let (first, second) = (genid().id, genid().id);
        for (id, other, body, at) in [(first, second, "one", 1.0), (second, first, "two", 2.0)] {
            let title: schema::TextHandle = fragment.put("cycle".to_owned());
            let content: schema::TextHandle = fragment.put(body.to_owned());
            fragment += entity! { ExclusiveId::force_ref(&id) @
                metadata::tag: &schema::KIND_VERSION_ID,
                schema::attrs::title: title,
                schema::attrs::content: content,
                metadata::created_at: point(at),
                metadata::supersedes: other,
            };
        }
        storage.publish(fragment).unwrap();
        let mut notes = Vec::new();
        let mut sink = |part| {
            if let crate::out::Part::Note { text } = part {
                notes.push(text);
            }
            Ok(())
        };
        let mut out = Out::new(&mut sink);

        // Several titles under one id: show prints each reading, export
        // answers because they agree on the content it exports.
        let shown = cmd_show(storage, format!("{doubled:x}"), true).unwrap();
        assert!(shown.contains("# first title") && shown.contains("# second title"));
        let exported = cmd_export(storage, format!("{doubled:x}"), true).unwrap();
        assert_eq!(exported.bytes.as_ref(), cited.as_bytes());
        let listed = cmd_list(storage, vec![], vec![], vec![], vec![], vec![], false).unwrap();
        assert!(listed.contains("first title") && listed.contains("second title"));
        assert!(listed.contains("orphan"));

        // An absent predecessor: the revision is its entry's root.
        let history = cmd_history(storage, format!("{orphan:x}")).unwrap();
        assert!(
            history.contains(&format!("v1  {orphan:x}  orphan")),
            "{history}"
        );
        assert!(history.contains("[head]"));

        // A cycle: every member is retired by the index, so the entry has no
        // current state. History reads every member, earliest first; show
        // follows to the named revision itself.
        let history = cmd_history(storage, format!("{first:x}")).unwrap();
        assert!(history.contains(&format!("v1  {first:x}")), "{history}");
        assert!(history.contains(&format!("v2  {second:x}")), "{history}");
        let shown = cmd_show(storage, format!("{second:x}"), false).unwrap();
        assert!(shown.starts_with("# cycle\n"), "{shown}");
        assert!(shown.ends_with("two"), "{shown}");
        let diff = cmd_diff(storage, format!("{first:x}"), None, None).unwrap();
        assert!(diff.contains("-one") && diff.contains("+two"), "{diff}");

        cmd_links(storage, None, 10, false, &mut out).unwrap();
        cmd_links(storage, Some(format!("{first:x}")), 10, false, &mut out).unwrap();
        cmd_tag_list(storage, &mut out).unwrap();
        cmd_search(storage, "title".to_owned(), true, true, false).unwrap();
        // One export per revision, however many readings it has.
        assert_eq!(cmd_batch_export(storage).unwrap().len(), 2);

        // Check observes and reports; it calls nothing invalid.
        cmd_check(storage, false, &mut out).unwrap();
        // Lint names the entry it cannot fix and still finishes.
        cmd_lint(storage, true, false, &mut out).unwrap();
        drop(out);
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with("1 entries have no current state")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.starts_with("1 current revisions carry several")),
            "{notes:?}"
        );
        assert!(
            notes
                .iter()
                .any(|note| note.contains(&format!("not fixed: entry {doubled:x}"))),
            "{notes:?}"
        );
    }

    /// A selector that does not resolve must say WHICH kind of not-resolving.
    ///
    /// Measured need, not a hypothetical: the two knowledge ids named by the
    /// standing orphan goals both fail this lookup, and both turn out to be
    /// legacy anchors rather than typos -- which "no Knowledge id matches" alone
    /// could never tell anyone.
    #[test]
    fn a_failed_selector_says_whether_it_is_an_anchor_or_nothing() {
        let fixture = Fixture::new();
        let signer = load_signer(&fixture.pile, Some(&fixture.key)).unwrap();
        let (author_fragment, _) = knowledge_model::author_record(&signer.verifying_key());
        let (legacy, anchor, _v1, _v2) = legacy_anchor_pair();
        let mut pile =
            crate::storage::open_pile_strict_as(&fixture.pile, signer.verifying_key()).unwrap();
        let collection = crate::collection_names::open(
            &mut pile,
            schema::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        pile.commit(collection, &signer, author_fragment + legacy)
            .unwrap();
        // A raw commit is the worker's to carry; the read attaches what stands.
        crate::knowledge::carry_for_tests(&mut pile, &signer);
        pile.close().unwrap();

        let storage = fixture.storage();
        let view = storage.view(|view| Ok(view.clone())).unwrap();

        let anchor_hex = format!("{anchor:x}");
        let reported = explain_selector(
            &view,
            &anchor_hex,
            anyhow!("no Knowledge id matches '{anchor_hex}'"),
        )
        .unwrap()
        .to_string();
        assert!(
            reported.contains("LEGACY FRAGMENT ANCHOR"),
            "an anchor must be named as one; got: {reported}"
        );

        let never = "ffffffffffffffffffffffffffffffff";
        let reported = explain_selector(&view, never, anyhow!("no Knowledge id matches '{never}'"))
            .unwrap()
            .to_string();
        assert!(
            reported.contains("no fragment has ever had it") && !reported.contains("ANCHOR"),
            "an id no fragment ever had must not be called an anchor; got: {reported}"
        );
    }

    /// One file's catalog facts, without its bytes: a `TribleSet` holds no
    /// blobs, which is exactly a catalog record that synced ahead of its body.
    fn cataloged(bytes: &[u8], name: &str) -> (TribleSet, String) {
        let fragment = crate::files::stage(bytes.to_vec(), name, "text/plain").unwrap();
        let content = find!(
            content: ContentHandle,
            pattern!(&fragment, [{ _?file @ file::content: ?content }])
        )
        .next()
        .unwrap();
        let mut facts = TribleSet::new();
        facts += fragment;
        (facts, content_hash_hex(content))
    }

    /// The same length, every digit after `keep` replaced by a different one.
    fn invented_tail(hash: &str, keep: usize) -> String {
        let tail: String = hash[keep..]
            .chars()
            .map(|digit| if digit == '0' { '1' } else { '0' })
            .collect();
        format!("{}{tail}", &hash[..keep])
    }

    #[test]
    fn a_cataloged_handle_passes_without_its_body() {
        let (files, hash) = cataloged(b"catalog only", "note.txt");
        let content = format!("#link(\"files:{}\")[note]", hash.to_ascii_uppercase());
        validate_file_links(&content, Some(&files), false).unwrap();
    }

    #[test]
    fn an_invented_tail_is_refused_and_names_the_file_it_was_typed_from() {
        let (mut files, hash) = cataloged(b"the real file", "real.txt");
        let (other, other_hash) = cataloged(b"an unrelated file", "other.txt");
        files += other;
        let keep = 12;
        let shared_with_other = other_hash
            .bytes()
            .zip(hash.bytes())
            .take_while(|(left, right)| left == right)
            .count();
        assert!(
            shared_with_other < keep,
            "fixture hashes share {keep} digits"
        );
        let invented = invented_tail(&hash, keep);
        let error = validate_file_links(
            &format!("#link(\"files:{invented}\")[real]"),
            Some(&files),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains(&format!("files:{invented}")), "got: {error}");
        assert!(error.contains(&format!("files:{hash}")), "got: {error}");
        assert!(
            error.contains(&format!("first {keep} hex digits")),
            "got: {error}"
        );
        assert!(!error.contains(&other_hash), "got: {error}");
    }

    #[test]
    fn an_uncataloged_handle_without_a_unique_neighbour_is_refused_bare() {
        let (mut files, first) = cataloged(b"first file", "first.txt");
        let (second, second_hash) = cataloged(b"second file", "second.txt");
        files += second;
        let lead = "0123456789abcdef"
            .chars()
            .find(|digit| !first.starts_with(*digit) && !second_hash.starts_with(*digit))
            .unwrap();
        let stranger = format!("{lead}{}", "0".repeat(63));
        let link = format!("#link(\"files:{stranger}\")[x]");
        let error = validate_file_links(&link, Some(&files), false)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("files:{stranger} names no cataloged file")),
            "got: {error}"
        );
        assert!(
            !error.contains(&first) && !error.contains(&second_hash),
            "got: {error}"
        );
        assert!(validate_file_links(&link, Some(&files), true).is_ok());
    }

    #[test]
    fn a_neighbour_sharing_less_than_a_truncated_display_is_not_named() {
        let (files, hash) = cataloged(b"the only file", "only.txt");
        let invented = invented_tail(&hash, 3);
        let error = validate_file_links(
            &format!("#link(\"files:{invented}\")[x]"),
            Some(&files),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(
            error.contains(&format!("files:{invented} names no cataloged file")),
            "got: {error}"
        );
        assert!(!error.contains(&hash), "got: {error}");
    }

    #[test]
    fn bare_files_tokens_in_prose_are_not_links() {
        let (files, hash) = cataloged(b"prose", "prose.txt");
        let content = format!(
            "the files:export-not-a-perception URI, a bare files:{} and files:ab\n\
             ```\nfiles:{}\n```\n",
            invented_tail(&hash, 12),
            &hash[..6]
        );
        validate_file_links(&content, Some(&files), false).unwrap();
    }

    #[test]
    fn bare_knowledge_tokens_in_prose_are_not_links_and_truncated_targets_are_refused() {
        let knowledge = TribleSet::new();
        let prose = format!(
            "prose that mentions wiki:abc, a bare wiki:{}\n```\nwiki:kind:abc\n```\n",
            "ab".repeat(16)
        );
        validate_links(&prose, &knowledge, false).unwrap();

        let error = validate_links("#link(\"wiki:abc\")[short]", &knowledge, true)
            .unwrap_err()
            .to_string();
        assert!(error.contains("truncated link wiki:abc"), "got: {error}");
        let dangling = format!("#link(\"wiki:{}\")[gone]", "ab".repeat(16));
        assert!(validate_links(&dangling, &knowledge, false).is_err());
        validate_links(&dangling, &knowledge, true).unwrap();
    }

    #[test]
    fn a_unique_short_prefix_still_expands_and_a_dead_one_is_refused() {
        let (files, hash) = cataloged(b"short prefix", "short.txt");
        let knowledge = TribleSet::new();
        let resolver = ReferenceResolver {
            knowledge: &knowledge,
            files: Some(&files),
        };
        let fixed = lint_fix(&format!("[short](files:{})", &hash[..10]), resolver);
        assert_eq!(fixed, format!("#link(\"files:{hash}\")[short]"));
        validate_file_links(&fixed, Some(&files), false).unwrap();

        let dead = (0..16)
            .map(|digit| format!("{digit:x}"))
            .find(|digit| crate::files::resolve_reference(&files, digit).is_err())
            .unwrap();
        let fixed = lint_fix(&format!("[dead](files:{dead})"), resolver);
        let error = validate_file_links(&fixed, Some(&files), true)
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("truncated link files:{dead}")),
            "got: {error}"
        );
    }

    #[test]
    fn create_refuses_an_uncataloged_handle_and_publishes_nothing() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let invented = "ab".repeat(32);
        let error = cmd_create(
            storage,
            "cites a ghost".to_owned(),
            format!("#link(\"files:{invented}\")[ghost]"),
            Vec::new(),
            false,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("names no cataloged file"), "got: {error}");
        let after = storage.view(|view| Ok(view.clone())).unwrap();
        assert!(knowledge_model::entries(&after.facts, &after.latest).is_empty());
    }

    #[test]
    fn batch_import_refuses_an_uncataloged_handle_and_publishes_nothing() {
        let fixture = Fixture::new();
        let storage = fixture.storage();
        let mut genesis = Fragment::empty();
        let root = stage_revision(
            storage,
            &mut genesis,
            None,
            "root".to_owned(),
            "body".to_owned(),
            BTreeSet::new(),
        )
        .unwrap();
        storage.publish(genesis).unwrap();

        let invented = "ab".repeat(32);
        let error = cmd_batch_import(
            storage,
            vec![(root, format!("#link(\"files:{invented}\")[ghost]"))],
        )
        .unwrap_err();
        let error = format!("{error:#}");
        assert!(
            error.contains(&format!("batch file {root:x}")),
            "got: {error}"
        );
        assert!(error.contains("names no cataloged file"), "got: {error}");
        let after = storage.view(|view| Ok(view.clone())).unwrap();
        let entry = knowledge_model::entry(&after.facts, &after.latest, root).unwrap();
        assert_eq!(entry.frontier.len(), 1);
        assert_eq!(entry.frontier[0].id, root);
    }

    #[test]
    fn tag_writes_pick_one_opaque_id_across_duplicate_tags_and_handle_unicode() {
        let fixture = Fixture::new();
        let storage = fixture.storage();

        // Seed two legacy random tag IDs plus an intrinsic ID for "architecture",
        // and one sole legacy random tag ID for "legacy-only".
        let legacy_arch_a = Id::new([0x01; 16]).unwrap();
        let legacy_arch_b = Id::new([0xfe; 16]).unwrap();
        let (canonical_arch_frag, canonical_arch, _) =
            knowledge_model::tag_record("architecture").unwrap();
        let legacy_only = Id::new([0x02; 16]).unwrap();
        let expected_arch = BTreeSet::from([legacy_arch_a, legacy_arch_b, canonical_arch])
            .into_iter()
            .next()
            .unwrap();

        let mut seed = canonical_arch_frag;
        let arch_handle_a: schema::TextHandle = seed.put("architecture".to_owned());
        let arch_handle_b: schema::TextHandle = seed.put("Architecture".to_owned());
        let legacy_only_handle: schema::TextHandle = seed.put("legacy-only".to_owned());
        seed += entity! { ExclusiveId::force_ref(&legacy_arch_a) @ metadata::name: arch_handle_a };
        seed += entity! { ExclusiveId::force_ref(&legacy_arch_b) @ metadata::name: arch_handle_b };
        seed +=
            entity! { ExclusiveId::force_ref(&legacy_only) @ metadata::name: legacy_only_handle };

        let legacy_tagged_rev = stage_revision(
            storage,
            &mut seed,
            None,
            "legacy single".to_owned(),
            "body".to_owned(),
            BTreeSet::from([legacy_arch_b]),
        )
        .unwrap();
        let bloated_rev = stage_revision(
            storage,
            &mut seed,
            None,
            "bloated".to_owned(),
            "body".to_owned(),
            BTreeSet::from([legacy_arch_a, legacy_arch_b, canonical_arch, legacy_only]),
        )
        .unwrap();
        storage.publish(seed).unwrap();

        // 1. create attaches exactly ONE deterministic opaque existing ID per tag name.
        let created = cmd_create(
            storage,
            "fresh".to_owned(),
            "body".to_owned(),
            vec![
                "architecture".to_owned(),
                "ARCHITECTURE".to_owned(),
                "legacy-only".to_owned(),
            ],
            false,
        )
        .unwrap();
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let created_entry = knowledge_model::entry(&view.facts, &view.latest, created).unwrap();
        assert_eq!(
            created_entry.frontier[0].tags,
            BTreeSet::from([expected_arch, legacy_only])
        );

        // 2. tag_mint matches the same opaque deterministic selection.
        assert_eq!(
            cmd_tag_mint(storage, "Architecture".to_owned()).unwrap(),
            expected_arch
        );
        assert_eq!(
            cmd_tag_mint(storage, "legacy-only".to_owned()).unwrap(),
            legacy_only
        );

        // 3. tag_add is an idempotent no-op when a revision already carries any matching ID.
        assert_eq!(
            mutate_tags(
                storage,
                format!("{legacy_tagged_rev:x}"),
                "architecture",
                true
            )
            .unwrap(),
            None
        );

        // 4. tag_add onto an untagged revision attaches ONLY one ID.
        let untagged = cmd_create(
            storage,
            "untagged".to_owned(),
            "body".to_owned(),
            Vec::new(),
            false,
        )
        .unwrap();
        let after_add = mutate_tags(storage, format!("{untagged:x}"), "architecture", true)
            .unwrap()
            .expect("adding architecture to untagged entry publishes successor");
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let added_entry = knowledge_model::entry(&view.facts, &view.latest, after_add).unwrap();
        assert_eq!(
            added_entry.frontier[0].tags,
            BTreeSet::from([expected_arch])
        );

        // 5. edit with explicit tags collapses duplicate tag IDs down to one per name.
        let collapsed = cmd_edit(
            storage,
            format!("{bloated_rev:x}"),
            None,
            None,
            vec!["architecture".to_owned(), "legacy-only".to_owned()],
            false,
        )
        .unwrap();
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let collapsed_entry = knowledge_model::entry(&view.facts, &view.latest, collapsed).unwrap();
        assert_eq!(
            collapsed_entry.frontier[0].tags,
            BTreeSet::from([expected_arch, legacy_only])
        );

        // 6. tag_remove still removes ALL duplicate IDs matching the tag name at once.
        let mut bloated2_frag = Fragment::empty();
        let bloated2 = stage_revision(
            storage,
            &mut bloated2_frag,
            None,
            "bloated2".to_owned(),
            "body".to_owned(),
            BTreeSet::from([legacy_arch_a, legacy_arch_b, canonical_arch]),
        )
        .unwrap();
        storage.publish(bloated2_frag).unwrap();
        let removed = mutate_tags(storage, format!("{bloated2:x}"), "architecture", false)
            .unwrap()
            .expect("removing architecture strips all duplicate IDs");
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let removed_entry = knowledge_model::entry(&view.facts, &view.latest, removed).unwrap();
        assert!(removed_entry.frontier[0].tags.is_empty());

        // 7. Unicode case folding: create "Übung" stores "übung"; add/remove/mint "Übung" match it.
        let unicode_rev = cmd_create(
            storage,
            "unicode".to_owned(),
            "body".to_owned(),
            vec!["Übung".to_owned()],
            false,
        )
        .unwrap();
        assert_eq!(
            mutate_tags(storage, format!("{unicode_rev:x}"), "Übung", true).unwrap(),
            None
        );
        assert_eq!(
            mutate_tags(storage, format!("{unicode_rev:x}"), "übung", true).unwrap(),
            None
        );
        let unicode_tag_id = cmd_tag_mint(storage, "Übung".to_owned()).unwrap();
        assert_eq!(
            cmd_tag_mint(storage, "übung".to_owned()).unwrap(),
            unicode_tag_id
        );
        let unicode_removed = mutate_tags(storage, format!("{unicode_rev:x}"), "Übung", false)
            .unwrap()
            .expect("removing Übung matches stored übung");
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let unicode_entry =
            knowledge_model::entry(&view.facts, &view.latest, unicode_removed).unwrap();
        assert!(unicode_entry.frontier[0].tags.is_empty());
    }

    #[test]
    fn spec_tag_ids_cannot_be_hijacked_as_ordinary_tags_and_archive_uses_spec_id() {
        let fixture = Fixture::new();
        let storage = fixture.storage();

        // Stray random tag ID named "archived" (NOT TAG_ARCHIVED_ID).
        let stray_archived = Id::new([0x03; 16]).unwrap();
        let mut seed = Fragment::empty();
        let stray_name: schema::TextHandle = seed.put("archived".to_owned());
        seed += entity! { ExclusiveId::force_ref(&stray_archived) @ metadata::name: stray_name };
        let stray_rev = stage_revision(
            storage,
            &mut seed,
            None,
            "stray archived".to_owned(),
            "body".to_owned(),
            BTreeSet::from([stray_archived]),
        )
        .unwrap();
        storage.publish(seed).unwrap();

        // Archiving must attach canonical TAG_ARCHIVED_ID (not treat stray_archived as archived).
        let archived_rev = mutate_tags(storage, format!("{stray_rev:x}"), "archived", true)
            .unwrap()
            .expect("archive must attach TAG_ARCHIVED_ID");
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let entry = knowledge_model::entry(&view.facts, &view.latest, archived_rev).unwrap();
        assert!(entry.frontier[0].tags.contains(&schema::TAG_ARCHIVED_ID));
        assert_eq!(
            mutate_tags(storage, format!("{archived_rev:x}"), "archived", true).unwrap(),
            None
        );

        // Restoring removes BOTH TAG_ARCHIVED_ID and the stray "archived" tag.
        let restored_rev = mutate_tags(storage, format!("{archived_rev:x}"), "archived", false)
            .unwrap()
            .expect("restore strips TAG_ARCHIVED_ID and stray archived");
        let view = storage.view(|v| Ok(v.clone())).unwrap();
        let entry = knowledge_model::entry(&view.facts, &view.latest, restored_rev).unwrap();
        assert!(entry.frontier[0].tags.is_empty());

        // Nasty spec-aliasing control: TAG_ARCHIVED_ID is named "design" (sole matching candidate).
        // Adding "design" to a fresh entry must NOT archive it; removing "design" from an archived
        // entry must NOT remove TAG_ARCHIVED_ID; restoring "archived" must still remove TAG_ARCHIVED_ID.
        let fixture2 = Fixture::new();
        let storage2 = fixture2.storage();
        let mut seed2 = Fragment::empty();
        let aliased: schema::TextHandle = seed2.put("design".to_owned());
        seed2 +=
            entity! { ExclusiveId::force_ref(&schema::TAG_ARCHIVED_ID) @ metadata::name: aliased };
        let archived_aliased = stage_revision(
            storage2,
            &mut seed2,
            None,
            "archived aliased".to_owned(),
            "body".to_owned(),
            BTreeSet::from([schema::TAG_ARCHIVED_ID]),
        )
        .unwrap();
        storage2.publish(seed2).unwrap();

        // Removing ordinary tag "design" must refuse (unknown ordinary tag), never unarchiving!
        let rm_err = mutate_tags(storage2, format!("{archived_aliased:x}"), "design", false)
            .unwrap_err()
            .to_string();
        assert!(rm_err.contains("unknown tag 'design'"), "got: {rm_err}");

        // Creating / adding "design" must mint an ordinary tag ID, never reusing TAG_ARCHIVED_ID.
        let fresh_design = cmd_create(
            storage2,
            "fresh design".to_owned(),
            "body".to_owned(),
            vec!["design".to_owned()],
            false,
        )
        .unwrap();
        let view2 = storage2.view(|v| Ok(v.clone())).unwrap();
        let fresh_entry =
            knowledge_model::entry(&view2.facts, &view2.latest, fresh_design).unwrap();
        assert_eq!(fresh_entry.frontier[0].tags.len(), 1);
        assert!(!fresh_entry.frontier[0]
            .tags
            .contains(&schema::TAG_ARCHIVED_ID));
        assert_ne!(
            cmd_tag_mint(storage2, "design".to_owned()).unwrap(),
            schema::TAG_ARCHIVED_ID
        );

        // Even after ordinary "design" exists, removing "design" from archived_aliased must be a no-op
        // (leaving TAG_ARCHIVED_ID intact).
        assert_eq!(
            mutate_tags(storage2, format!("{archived_aliased:x}"), "design", false).unwrap(),
            None
        );

        // Restoring "archived" still removes TAG_ARCHIVED_ID even though it was named "design",
        // and does NOT remove another built-in spec ID (e.g. hypothesis) that happens to be named "archived".
        let hypothesis_spec = schema::TAG_SPECS
            .iter()
            .find_map(|(id, label)| (*label == "hypothesis").then_some(*id))
            .unwrap();
        let mut extra_spec = Fragment::empty();
        let hyp_as_arch: schema::TextHandle = extra_spec.put("archived".to_owned());
        extra_spec +=
            entity! { ExclusiveId::force_ref(&hypothesis_spec) @ metadata::name: hyp_as_arch };
        let with_hyp_and_arch = stage_revision(
            storage2,
            &mut extra_spec,
            None,
            "both specs".to_owned(),
            "body".to_owned(),
            BTreeSet::from([schema::TAG_ARCHIVED_ID, hypothesis_spec]),
        )
        .unwrap();
        storage2.publish(extra_spec).unwrap();
        let restored_both = mutate_tags(
            storage2,
            format!("{with_hyp_and_arch:x}"),
            "archived",
            false,
        )
        .unwrap()
        .expect("restore removes TAG_ARCHIVED_ID while keeping foreign spec ID");
        let view2 = storage2.view(|v| Ok(v.clone())).unwrap();
        let entry_both =
            knowledge_model::entry(&view2.facts, &view2.latest, restored_both).unwrap();
        assert_eq!(
            entry_both.frontier[0].tags,
            BTreeSet::from([hypothesis_spec])
        );

        let restored2 = mutate_tags(storage2, format!("{archived_aliased:x}"), "archived", false)
            .unwrap()
            .expect("restore must remove TAG_ARCHIVED_ID even if named design");
        let view2 = storage2.view(|v| Ok(v.clone())).unwrap();
        let entry2 = knowledge_model::entry(&view2.facts, &view2.latest, restored2).unwrap();
        assert!(entry2.frontier[0].tags.is_empty());
    }
}
