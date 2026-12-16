//! Staging and publication for the Code collection.
//!
//! Both owned and hosted imports use the node's active key for the source
//! and its attachments. Staging compares facts before signing, so a replay
//! never asks for a fresh randomized signature for an unchanged unit.
//!
//! Commit granularity is one COMMIT per repository per run, never one per file.
//! `ArchiveImportWriter`'s own measurement is the reason: ~9.3 s of pile-opening
//! against ~1 s of projection put a 3,161-file backfill at 8.2 hours of pure
//! opening when the open was paid per unit. Pay it once.

use std::sync::Arc;

use anyhow::{anyhow, Context, Result};
use std::borrow::BorrowMut;
use triblespace::core::blob::encodings::{simplearchive::SimpleArchive, UnknownBlob};
use triblespace::core::blob::Blob;
use triblespace::core::collection::Collection;
use triblespace::core::inline::encodings::UnknownInline;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::async_store::AsyncBlobStoreGet;
use triblespace::core::repo::{BlobStorePut, SnapshotSource, StorageClose};
use triblespace::prelude::*;

use crate::schemas::code::DEFAULT_SCOPE_ID;
use crate::storage::{
    AcquiringReader, Authored, Commit, FactArchive, FacultySnapshot, FacultyStore, NodeKey, Storage,
};

/// Stage Code fragments for commit-last publication.
pub struct CodeImportWriter<P = FacultyStore> {
    pile: P,
    collection: Collection<SimpleArchive>,
    key: NodeKey,
    current: FactArchive,
    /// The open-time observation, for the texts `current`'s facts name.
    reader: AcquiringReader<FacultySnapshot>,
    delta: Fragment,
    runtime: Arc<tokio::runtime::Runtime>,
}

impl CodeImportWriter {
    /// Open a synchronous import session. Async callers run the complete
    /// open/stage/close lifetime on a blocking worker, not inside their runtime.
    pub fn open(pile_path: &std::path::Path, key_path: Option<&std::path::Path>) -> Result<Self> {
        let storage = Storage::new(pile_path.to_owned(), key_path.map(ToOwned::to_owned));
        let key = storage.node_key()?;
        let runtime = Arc::new(crate::storage::runtime()?);
        let mut pile = storage.open_owned_store(key.id().host())?;
        let result = Self::prepare(&mut Authored::new(&mut pile, &key), &runtime, &storage);
        match result {
            Ok((collection, current, reader)) => {
                let mut writer = Self {
                    pile,
                    collection,
                    key,
                    current,
                    reader,
                    delta: Fragment::empty(),
                    runtime,
                };
                if let Err(error) = writer.stage_fragment(crate::code::law_fragment()) {
                    return close_pile(
                        writer.pile,
                        Err(error),
                        "closing Code pile after extraction-law staging failed",
                    );
                }
                Ok(writer)
            }
            Err(error) => close_pile(
                pile,
                Err(error),
                "closing Code pile after failed open also failed",
            ),
        }
    }
}

impl<'s> CodeImportWriter<&'s mut FacultyStore> {
    /// Borrow the caller's store and key for this exact workspace.
    pub fn selected(
        author: &'s mut Authored<'_>,
        runtime: Arc<tokio::runtime::Runtime>,
        storage: &Storage,
    ) -> Result<Self> {
        let (collection, current, reader) = Self::prepare(author, &runtime, storage)?;
        let mut writer = Self {
            key: author.key().clone(),
            pile: author.store(),
            collection,
            current,
            reader,
            delta: Fragment::empty(),
            runtime,
        };
        writer.stage_fragment(crate::code::law_fragment())?;
        Ok(writer)
    }
}

impl<P: BorrowMut<FacultyStore>> CodeImportWriter<P> {
    fn prepare(
        author: &mut Authored<'_>,
        runtime: &Arc<tokio::runtime::Runtime>,
        storage: &Storage,
    ) -> Result<(
        Collection<SimpleArchive>,
        FactArchive,
        AcquiringReader<FacultySnapshot>,
    )> {
        let id = author.key().id();
        storage.open_collection_read_as(author.store(), DEFAULT_SCOPE_ID, &id, runtime)?;
        let source =
            storage.open_collection_write_as(author.store(), DEFAULT_SCOPE_ID, &id, runtime)?;
        // A historical route may still be readable after the switch. Refuse
        // it before staging blobs or publishing any attachments. Legacy
        // imports retain their acquiring admission check at publication.
        if matches!(author.key(), NodeKey::Keyed(_)) {
            author.preflight_write(source, runtime)?;
        }
        let (succinct, rank9) = crate::storage::attach_fact_indexes(author.store(), source)?;
        author.maintain_attached(succinct, runtime)?;
        author.maintain_attached(rank9, runtime)?;
        let pile = author.store();
        let reader = crate::storage::AcquiringReader::new(pile.snapshot()?, runtime.clone());
        // Read completely: what is already catalogued decides what is parsed
        // and staged, and whether a scan gets its first observation time, so
        // a foundation that is away would make an ingest write as if it had
        // never seen what that foundation holds.
        let current =
            crate::storage::acquire_facts(&reader, rank9).context("read Code import facts")?;
        Ok((source, current, reader))
    }

    /// The facts already published, as of this writer's opening plus every
    /// unit it has committed since. Ingest queries them at the point of use.
    pub fn published(&self) -> &FactArchive {
        &self.current
    }

    /// The facts staged in this run and not yet committed.
    pub fn staged(&self) -> &TribleSet {
        self.delta.facts()
    }

    /// The scan with this ref name that was most recently stamped in this
    /// repository, among published and staged facts. Ties go to the lower mark
    /// id, so two readers agree.
    pub fn newest_ref_scan(
        &self,
        repo: crate::code::TextHandle,
        ref_name: crate::code::TextHandle,
    ) -> Option<Id> {
        crate::code::ref_marks_in_repo(&self.current, repo, ref_name)
            .into_iter()
            .chain(crate::code::ref_marks_in_repo(
                self.delta.facts(),
                repo,
                ref_name,
            ))
            .map(|row| (crate::code::interval_lower(row.at), row.mark, row.scan))
            .max_by(|left, right| left.0.cmp(&right.0).then(right.1.cmp(&left.1)))
            .map(|(_, _, scan)| scan)
    }

    /// What was catalogued before this run's staged delta, as the binding
    /// producer recalls it: the facts, and their texts as of this writer's
    /// opening (a text published since reads as absent, which only means the
    /// answer needing it is resolved afresh).
    pub fn catalogued(&self) -> Catalogued<FacultySnapshot> {
        Catalogued {
            facts: self.current.clone(),
            reader: self.reader.clone(),
        }
    }

    pub fn stage_fragment(&mut self, fragment: Fragment) -> Result<()> {
        // A Fragment is the independently derivable source unit. A wholly known
        // candidate is an idempotent replay and can be skipped. Once it
        // contributes even one new fact, retain its complete closure in this
        // COMMIT element — set union makes that duplication semantically free,
        // while exact homomorphisms can derive every leaf without depending on
        // an implicit merge with historical commits.
        let (_, facts, metafacts, blobs) = fragment.into_parts();
        if facts.iter().all(|fact| {
            self.delta.facts().contains(fact) || fact_archive_contains(&self.current, fact)
        }) {
            return Ok(());
        }

        // Embedded payloads dominate an ingest's resident memory — a unit
        // carries its whole file. Append each content-addressed dependency
        // immediately, keeping payload bytes out of the long-lived delta. They
        // stay semantically unreachable until a signed COMMIT names the facts
        // referencing them.
        let embedded = embedded_blobs(blobs);
        stage_embedded_blobs(self.pile.borrow_mut(), embedded)?;

        self.delta += Fragment::from_parts(facts, metafacts, Default::default());
        Ok(())
    }

    pub fn delta_len(&self) -> usize {
        self.delta.facts().len()
    }

    /// Publish the staged delta as ONE signed COMMIT and keep the pile open.
    ///
    /// `current` MUST absorb what was just published, or the next unit's
    /// idempotence check would re-stage facts this commit already carries.
    pub fn commit_unit(&mut self) -> Result<Option<Commit>> {
        if self.delta.facts().is_empty() {
            return Ok(None);
        }
        let fragment = std::mem::replace(&mut self.delta, Fragment::empty());
        let published = fragment.facts().clone();
        let mut author = Authored::new(self.pile.borrow_mut(), &self.key);
        if let NodeKey::Legacy(signer) = &self.key {
            crate::collection_names::require_command_write_admission_acquiring(
                author.store(),
                self.collection,
                signer,
                "Code",
                "code find",
                &self.runtime,
            )?;
        }
        let commit = author
            .commit(self.collection, fragment)
            .context("commit authored Code projection unit")?;
        self.current = extend_archive(&self.current, &published);
        // What every faculty write does: attach the new frontier into each
        // collection attached to the source (the fact pair, and the lexical
        // covers once `code index` has registered them), so reads, which
        // take stored attachments only, see this commit.
        drop(
            self.runtime
                .block_on(author.ensure_downstream_report(self.collection))
                .context("Code unit was committed, but ensuring its attachments failed")?,
        );
        Ok(Some(commit))
    }
}

impl CodeImportWriter {
    /// Close the pile, publishing any still-staged delta first.
    pub fn close<T>(mut self, surrounding: Result<T>) -> Result<T> {
        let result = surrounding.and_then(|value| {
            self.commit_unit()?;
            Ok(value)
        });
        close_pile(
            self.pile,
            result,
            "closing Code pile after failure also failed",
        )
    }
}

/// See [`CodeImportWriter::catalogued`].
pub struct Catalogued<S> {
    facts: FactArchive,
    reader: AcquiringReader<S>,
}

impl<S> crate::code::navigate::store::Recall for Catalogued<S>
where
    S: AsyncBlobStoreGet + triblespace::core::repo::StoreSnapshot,
{
    type Facts = FactArchive;

    fn facts(&self) -> &FactArchive {
        &self.facts
    }

    fn text(&self, handle: crate::code::TextHandle) -> Option<String> {
        use triblespace::core::repo::BlobStoreGet;
        let value: View<str> = BlobStoreGet::get(&self.reader, handle).ok()?;
        Some(value.to_string())
    }
}

fn stage_embedded_blobs<S>(store: &mut S, embedded: Vec<Blob<UnknownBlob>>) -> Result<()>
where
    S: BlobStorePut,
{
    for blob in embedded {
        store
            .put::<UnknownBlob, _>(blob)
            .context("stage Code embedded blob")?;
    }
    Ok(())
}

fn embedded_blobs(mut blobs: triblespace::core::blob::MemoryBlobStore) -> Vec<Blob<UnknownBlob>> {
    let reader = blobs
        .snapshot()
        .expect("MemoryBlobStore reader creation is infallible");
    let mut embedded: Vec<_> = reader.iter().collect();
    embedded.sort_unstable_by_key(|(store_key, _)| store_key.raw);
    embedded.into_iter().map(|(_, blob)| blob).collect()
}

/// Exact membership without rebuilding an in-memory `TribleSet` over the
/// maintained shard union.
fn fact_archive_contains(facts: &FactArchive, fact: &Trible) -> bool {
    exists!(facts.pattern(
        inlineencodings::GenId::inline_from(*fact.e()),
        inlineencodings::GenId::inline_from(*fact.a()),
        *fact.v::<UnknownInline>(),
    ))
}

fn extend_archive(current: &FactArchive, additions: &TribleSet) -> FactArchive {
    if additions.is_empty() {
        return current.clone();
    }
    current.with_segments([
        triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(additions),
    ])
}

fn close_pile<T>(pile: impl StorageClose, result: Result<T>, failure_context: &str) -> Result<T> {
    match (result, pile.close()) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        (Ok(_), Err(close_error)) => Err(anyhow!("close Code pile: {close_error}")),
        (Err(error), Err(close_error)) => {
            Err(error.context(format!("{failure_context} also failed: {close_error}")))
        }
    }
}
