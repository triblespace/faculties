//! Queries embedded by the resident maintainer, not by the process that
//! asks.
//!
//! A bind costs tens of seconds and gigabytes of device memory, so a process
//! that only asks a question (`memory similar`, `memory context --about`,
//! `knowledge similar`, `files similar --text` and `files similar <id>`, the
//! wake's and a spawn's topic tint) does not bind the model. It asks the one
//! process that already holds it bound, `faculties maintain`, through the
//! pile:
//!
//! - The asker writes one query fact into the pile-local collection
//!   [`COLLECTION_NAME`]: the query text, or the handle of a stored content
//!   (a file's blob, already in the pile, so the query adds no bytes), and
//!   the model it wants it embedded by ([`WemmIdentity`]: model collection,
//!   root, kernel profile). The entity's id is intrinsic, so two askers of
//!   one text or one content ask once.
//! - The maintainer notices the pile grow ([`SERVE_POLL`]), embeds each query
//!   of a model it serves that has no answer yet ([`serve`]), and commits the
//!   answer beside it: the [`Embedding`] blob, or the reason the model gives
//!   that input none (a text over the token limit, a content it reads
//!   nothing in). A content is read and embedded the way the index reads it
//!   (`triblespace_search::semantic_wemm::content_input`). A refusal is an
//!   answer, so every query is answered once and never recomputed.
//! - The asker reads the embedding ([`text_embedding`], [`content_embedding`]).
//!   A scoring-capable answer also advertises the exact-cover protocol: the
//!   asker names its immutable index members and receives every keyed cosine
//!   through [`Scoring`]. The resident uses its existing CUDA device. An old
//!   embed-only answer selects caller CPU scoring immediately; an unanswered
//!   score request selects it after [`SCORE_WAIT`]. Cached embeddings and
//!   scores remain independently reusable.
//!
//! The asker waits a bounded time and then gives up with an error naming
//! the maintainer. The wait, not any lock or presence check, decides: the
//! maintainer may exist and still not answer (stopped by its yield unit
//! during voice, or busy deriving a long backlog), and an asker must neither
//! hang on it nor pretend it answered. The wake and a spawn's tint wait
//! [`WAKE_WAIT`] and then fall back to their lexical readers; the `similar`
//! commands wait [`SIMILAR_WAIT`] and say so when they give up.
//!
//! The collection is signer-private and pile-local: it is not one of the
//! faculty collections (`collection_names::table`), so no workspace or sync
//! selection names it. Every query a host asks stays in it (a grow-only
//! store), one small fact and one 16 KiB embedding per distinct text or
//! content. Score answers additionally retain 40 bytes per distinct scored key,
//! per query and exact index cover. A new cover never reuses an older score answer.

use super::{Session, Target, WemmIdentity};
use crate::storage::{AcquiringReader, FacultyStore, Storage};
use anybytes::View;
use anyhow::{Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::sync::Arc;
use std::time::{Duration, Instant};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::CollectionSnapshotExt;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::collection::{DeriveMapping, TryFromCover};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::Fragment;
use triblespace::macros::{exists, find, pattern};
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;
use triblespace_search::nvfp4::{NvFp4CosineIndex, ReconstructedCosines};
use triblespace_search::schemas::Embedding;
use triblespace_search::semantic_wemm::{model_collection, model_root, wemm_kernel_profile};

/// The pile-local collection queries and their answers live in.
pub const COLLECTION_NAME: &str = "wemm-queries";
/// How long the wake and a spawn's topic tint wait for an answer before
/// they fall back to their lexical readers. A launch never waits on the
/// maintainer's full upkeep pass.
pub const WAKE_WAIT: Duration = Duration::from_secs(3);
/// How long a `similar` command waits for an answer before it gives up.
pub const SIMILAR_WAIT: Duration = Duration::from_secs(30);
/// How often the maintainer looks for new queries between its upkeep passes.
pub const SERVE_POLL: Duration = Duration::from_millis(250);
/// How often an asker looks for its answer.
const ANSWER_POLL: Duration = Duration::from_millis(100);
/// A scoring service may be stopped after advertising. Never delay the CPU
/// fallback by the embedding timeout.
pub const SCORE_WAIT: Duration = Duration::from_secs(1);

use crate::schemas::wemm_query as schema;

type TextHandle = Inline<Handle<UTF8String>>;
/// A stored content, as Files holds it under `file::content`.
pub type ContentHandle = Inline<Handle<RawBytes>>;
type EmbeddingHandle = Inline<Handle<Embedding>>;

/// What a query asks to have embedded, as the maintainer reads it: a text,
/// or a stored content's bytes.
#[derive(Clone, Copy, Debug)]
pub enum Input<'a> {
    Text(&'a str),
    Content(&'a [u8]),
}

/// What a query names: its text's handle, or a stored content's.
#[derive(Clone, Copy)]
enum Asks {
    Text(TextHandle),
    Content(ContentHandle),
}

/// The collection queries go to, under `authority`'s private policy.
fn open(store: &mut FacultyStore, authority: VerifyingKey) -> Result<Collection<SimpleArchive>> {
    store
        .collection(
            COLLECTION_NAME,
            crate::collection_names::private_policy(authority),
        )
        .context("open the WeMM query collection")
}

/// The query entity for `asks` under `identity`: intrinsic, so it is the
/// same entity whoever asks.
fn query_core(identity: &WemmIdentity, asks: Asks) -> Fragment {
    match asks {
        Asks::Text(text) => entity! {
            schema::query_text: text,
            model_collection: identity.model_collection,
            model_root: identity.model_root,
            wemm_kernel_profile: identity.kernel_profile,
        },
        Asks::Content(content) => entity! {
            schema::query_content: content,
            model_collection: identity.model_collection,
            model_root: identity.model_root,
            wemm_kernel_profile: identity.kernel_profile,
        },
    }
}

/// What the maintainer answered.
enum Answer {
    Embedding(EmbeddingHandle),
    Refusal(TextHandle),
}

fn answer_in(facts: &TribleSet, query: Id) -> Option<Answer> {
    if let Some(handle) = find!(
        handle: EmbeddingHandle,
        pattern!(facts, [{ _?answer @ schema::answers: query, schema::embedding: ?handle }])
    )
    .next()
    {
        return Some(Answer::Embedding(handle));
    }
    find!(
        reason: TextHandle,
        pattern!(facts, [{ _?answer @ schema::answers: query, schema::refusal: ?reason }])
    )
    .next()
    .map(Answer::Refusal)
}

/// How a lookup went: answered, refused, or not yet.
enum Lookup {
    Answered(Vec<f32>),
    Refused(String),
    Pending,
}

fn lookup(
    store: &mut FacultyStore,
    runtime: &Arc<tokio::runtime::Runtime>,
    collection: Collection<SimpleArchive>,
    query: Id,
) -> Result<Lookup> {
    let snapshot = AcquiringReader::new(store.snapshot()?, runtime.clone());
    let facts = snapshot
        .collection_acquiring(collection)?
        .view::<TribleSet>()?;
    Ok(match answer_in(&facts, query) {
        None => Lookup::Pending,
        Some(Answer::Embedding(handle)) => {
            let view: View<[f32]> = snapshot
                .get(handle)
                .context("read the answered query embedding")?;
            Lookup::Answered(view.to_vec())
        }
        Some(Answer::Refusal(reason)) => {
            let reason: View<str> = snapshot.get(reason).context("read the query refusal")?;
            Lookup::Refused(reason.as_ref().to_owned())
        }
    })
}

#[cfg(test)]
thread_local! {
    /// Test-only: every wait on this thread lasts this long instead.
    static WAIT_OVERRIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) };
}

#[cfg(test)]
pub(crate) fn with_wait<R>(wait: Duration, f: impl FnOnce() -> R) -> R {
    struct Reset(Option<Duration>);
    impl Drop for Reset {
        fn drop(&mut self) {
            WAIT_OVERRIDE.with(|slot| slot.set(self.0));
        }
    }
    let _reset = Reset(WAIT_OVERRIDE.with(|slot| slot.replace(Some(wait))));
    f()
}

fn effective(wait: Duration) -> Duration {
    #[cfg(test)]
    if let Some(wait) = WAIT_OVERRIDE.with(std::cell::Cell::get) {
        return wait;
    }
    wait
}

/// Test-only: ask `text` of `identity` without writing the text itself, as
/// a query whose bytes have not arrived here yet looks to the maintainer.
#[cfg(test)]
pub(crate) fn ask_without_text(storage: &Storage, identity: WemmIdentity, text: &str) -> Id {
    let core = query_core(
        &identity,
        Asks::Text(text.to_owned().to_blob().get_handle()),
    );
    let query = core.root().expect("a query core has one root");
    storage
        .with_store(|store, signer, _| {
            let collection = open(store, signer.verifying_key())?;
            store
                .commit(collection, signer, core)
                .context("ask a query without its text")?;
            Ok(())
        })
        .unwrap();
    query
}

/// Test-only: whether this process tried to read `query`'s text and could
/// not ([`serve`] names such a query once).
#[cfg(test)]
pub(crate) fn reported_unread(query: Id) -> bool {
    UNREAD
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .contains(&query)
}

/// `text`'s embedding by the model `identity` names, as the resident
/// maintainer answers it: read if it is already answered (nothing written),
/// else asked once and waited for at most `wait`. A refusal and a wait that
/// ran out are errors; the latter names the maintainer.
pub fn text_embedding(
    storage: &Storage,
    identity: WemmIdentity,
    text: &str,
    wait: Duration,
) -> Result<Vec<f32>> {
    anyhow::ensure!(!text.is_empty(), "a WeMM query needs text");
    let handle: TextHandle = text.to_owned().to_blob().get_handle();
    embedding(storage, identity, Asks::Text(handle), Some(text), wait)
}

/// The embedding of the stored `content` by the model `identity` names, read
/// the way the index reads it, as the resident maintainer answers it: like
/// [`text_embedding`], except that the asker writes only the query fact. The
/// bytes are the pile's own blob, which the maintainer reads; one it cannot
/// read yet leaves the query pending, so the wait decides.
pub fn content_embedding(
    storage: &Storage,
    identity: WemmIdentity,
    content: ContentHandle,
    wait: Duration,
) -> Result<Vec<f32>> {
    embedding(storage, identity, Asks::Content(content), None, wait)
}

fn embedding(
    storage: &Storage,
    identity: WemmIdentity,
    asks: Asks,
    text: Option<&str>,
    wait: Duration,
) -> Result<Vec<f32>> {
    let wait = effective(wait);
    let core = query_core(&identity, asks);
    let query = core.root().expect("a query core has one root");
    let started = Instant::now();
    storage.scope(|storage| {
        let mut asked = false;
        loop {
            let found = storage.with_store(|store, signer, runtime| {
                let collection = open(store, signer.verifying_key())?;
                let found = lookup(store, runtime, collection, query)?;
                if matches!(found, Lookup::Pending) && !asked {
                    let mut fragment = Fragment::empty();
                    if let Some(text) = text {
                        fragment.put::<UTF8String, _>(text.to_owned());
                    }
                    fragment += core.clone();
                    store
                        .commit(collection, signer, fragment)
                        .context("ask the WeMM maintainer to embed a query")?;
                }
                Ok(found)
            })?;
            asked = true;
            match found {
                Lookup::Answered(embedding) => return Ok(embedding),
                Lookup::Refused(reason) => {
                    anyhow::bail!("the WeMM model gives this query no embedding: {reason}")
                }
                Lookup::Pending if started.elapsed() >= wait => anyhow::bail!(
                    "no WeMM query embedding within {:.1} s: the resident maintainer (`faculties maintain`, configured with this model {}) did not answer; it may be stopped, busy, or not running",
                    wait.as_secs_f64(),
                    super::declared::model_name(&identity),
                ),
                Lookup::Pending => std::thread::sleep(ANSWER_POLL.min(wait)),
            }
        }
    })
}

/// One query that has no answer yet.
struct Pending {
    query: Id,
    identity: WemmIdentity,
    asks: Asks,
}

fn pending(facts: &TribleSet) -> Vec<Pending> {
    let identity = |collection, root, profile| WemmIdentity {
        model_collection: collection,
        model_root: root,
        kernel_profile: profile,
    };
    let texts = find!(
        (
            query: Id,
            text: TextHandle,
            collection: Inline<Handle<SimpleArchive>>,
            root: Id,
            profile: Id
        ),
        pattern!(facts, [{ ?query @
            schema::query_text: ?text,
            model_collection: ?collection,
            model_root: ?root,
            wemm_kernel_profile: ?profile,
        }])
    )
    .map(|(query, text, collection, root, profile)| Pending {
        query,
        identity: identity(collection, root, profile),
        asks: Asks::Text(text),
    });
    let contents = find!(
        (
            query: Id,
            content: ContentHandle,
            collection: Inline<Handle<SimpleArchive>>,
            root: Id,
            profile: Id
        ),
        pattern!(facts, [{ ?query @
            schema::query_content: ?content,
            model_collection: ?collection,
            model_root: ?root,
            wemm_kernel_profile: ?profile,
        }])
    )
    .map(|(query, content, collection, root, profile)| Pending {
        query,
        identity: identity(collection, root, profile),
        asks: Asks::Content(content),
    });
    texts
        .chain(contents)
        .filter(|pending| {
            let query = pending.query;
            !exists!(pattern!(facts, [{ _?answer @ schema::answers: query }]))
        })
        .collect()
}

/// What one embedding attempt gave: the vector, a refusal the text itself
/// causes (committed, so never asked again), or `None` when the model
/// cannot be had now (not listed here, not bound); the query then stays
/// pending. An `Err` is a failure of this process, not of the text.
pub type Embedded = Option<std::result::Result<Vec<f32>, String>>;

/// The queries whose text or content this process could not read and has
/// said so, so that an input still missing is named once, not on every round. It feeds
/// stderr only; what is answered never depends on it.
static UNREAD: std::sync::Mutex<std::collections::BTreeSet<Id>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Answer every pending query in the pile-local collection whose model
/// `serves` names with `embed`, returning how many were answered.
///
/// `serves` is asked first, so a query of a model this process does not
/// serve is never read. A query whose text or content cannot be read here
/// is skipped this round and stays pending (its input is missing, not
/// refused, so nothing is committed for it); it is named once on stderr and
/// answered when its bytes arrive. It never fails the other queries.
pub fn serve(
    store: &mut FacultyStore,
    signer: &SigningKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    serves: impl FnMut(&WemmIdentity) -> bool,
    embed: impl FnMut(WemmIdentity, Input<'_>) -> Result<Embedded>,
) -> Result<usize> {
    serve_impl(store, signer, runtime, serves, embed, false)
}

fn serve_impl(
    store: &mut FacultyStore,
    signer: &SigningKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    mut serves: impl FnMut(&WemmIdentity) -> bool,
    mut embed: impl FnMut(WemmIdentity, Input<'_>) -> Result<Embedded>,
    scoring: bool,
) -> Result<usize> {
    let collection = open(store, signer.verifying_key())?;
    let snapshot = AcquiringReader::new(store.snapshot()?, runtime.clone());
    let facts = snapshot
        .collection_acquiring(collection)?
        .view::<TribleSet>()?;
    let work = pending(&facts);
    let mut answered = 0;
    for Pending {
        query,
        identity,
        asks,
    } in work
    {
        if !serves(&identity) {
            continue;
        }
        let read = match asks {
            Asks::Text(text) => snapshot
                .get::<View<str>, _>(text)
                .map(Read::Text)
                .map_err(|error| ("text", anyhow::Error::new(error))),
            Asks::Content(content) => snapshot
                .get::<anybytes::Bytes, _>(content)
                .map(Read::Content)
                .map_err(|error| ("content", anyhow::Error::new(error))),
        };
        let read = match read {
            Ok(read) => {
                UNREAD
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .remove(&query);
                read
            }
            Err((what, error)) => {
                if UNREAD
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(query)
                {
                    eprintln!(
                        "maintain: WeMM query {query:X} left pending: its {what} is not readable here ({error:#})"
                    );
                }
                continue;
            }
        };
        let input = match &read {
            Read::Text(text) => Input::Text(text.as_ref()),
            Read::Content(bytes) => Input::Content(bytes.as_ref()),
        };
        let Some(result) = embed(identity, input)? else {
            continue;
        };
        let mut fragment = Fragment::empty();
        let answer = match result {
            Ok(vector) => {
                let handle = fragment.put::<Embedding, _>(vector);
                if scoring {
                    entity! { schema::answers: query, schema::embedding: handle, schema::scoring: true }
                } else {
                    entity! { schema::answers: query, schema::embedding: handle }
                }
            }
            Err(reason) => {
                let handle = fragment.put::<UTF8String, _>(reason);
                entity! { schema::answers: query, schema::refusal: handle }
            }
        };
        fragment += answer;
        store
            .commit(collection, signer, fragment)
            .context("answer a WeMM query")?;
        answered += 1;
    }
    Ok(answered)
}

/// A pending query's input, read.
enum Read {
    Text(View<str>),
    Content(anybytes::Bytes),
}

/// [`serve`] with one bound session: the queries of its own model.
pub fn serve_session(
    store: &mut FacultyStore,
    signer: &SigningKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    session: &Session,
) -> Result<usize> {
    let bound = session.identity();
    serve_scoring(
        store,
        signer,
        runtime,
        |identity| *identity == bound,
        |_, input| session.embed_query(input).map(Some),
        |_, index, embedding| session.score_embedding(index, embedding).map(Some),
    )
}

/// A query's publication authority and identity, captured while obtaining its
/// embedding. Scoring uses the caller's already open store, never a nested
/// Storage lock or a second model bind.
pub struct Scoring {
    query: Id,
    embedding: EmbeddingHandle,
    collection: Collection<SimpleArchive>,
    signer: SigningKey,
}

impl Scoring {
    pub fn new(
        storage: &Storage,
        identity: WemmIdentity,
        input: super::Query<'_>,
        embedding: &[f32],
    ) -> Result<Self> {
        let asks = match input {
            super::Query::Text(text) => Asks::Text(text.to_owned().to_blob().get_handle()),
            super::Query::Content(content) => Asks::Content(content),
        };
        let query = query_core(&identity, asks).root().expect("query root");
        storage.with_store(|store, signer, _| {
            Ok(Self {
                query,
                embedding: embedding.to_vec().to_blob().get_handle(),
                collection: open(store, signer.verifying_key())?,
                signer: signer.clone(),
            })
        })
    }

    /// Score exactly this frozen index. Absence of a protocol advertisement
    /// costs one read, no request and no wait. A stopped/newly replaced server
    /// costs at most SCORE_WAIT; the caller owns the CPU fallback.
    pub fn score(
        &self,
        store: &mut FacultyStore,
        runtime: &Arc<tokio::runtime::Runtime>,
        target: Target,
        index: &NvFp4CosineIndex<Embedding>,
    ) -> Result<Option<ReconstructedCosines>> {
        let snapshot = store.snapshot()?;
        let facts = snapshot.collection(self.collection)?.view::<TribleSet>()?;
        let query = self.query;
        if !exists!(
            pattern!(&facts, [{ _?advert @ schema::answers: query, schema::scoring: true }])
        ) {
            return Ok(None);
        }
        // Physical members, not the current source or a later target read:
        // identical bytes name identical scoring input across maintenance.
        let mut members: Vec<_> = index.segments().map(|(handle, _)| handle).collect();
        members.sort_unstable();
        members.dedup();
        let bytes: Vec<u8> = members.iter().flatten().copied().collect();
        let mut fragment = Fragment::empty();
        let members = fragment.put::<RawBytes, _>(anybytes::Bytes::from_source(bytes));
        let core = entity! {
            schema::score_query: query,
            schema::embedding: self.embedding,
            schema::score_target: target.handle(),
            schema::score_members: members,
        };
        let request = core.root().expect("score request root");
        if let Some(scores) = score_answer(&snapshot, &facts, request)? {
            return Ok(Some(scores));
        }
        if !exists!(pattern!(&facts, [{ request @ schema::score_query: query }])) {
            fragment += core;
            store.commit(self.collection, &self.signer, fragment)?;
        }
        let started = Instant::now();
        let wait = effective(SCORE_WAIT);
        loop {
            let snapshot = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let facts = snapshot.collection(self.collection)?.view::<TribleSet>()?;
            if let Some(scores) = score_answer(&snapshot, &facts, request)? {
                return Ok(Some(scores));
            }
            if started.elapsed() >= wait {
                return Ok(None);
            }
            std::thread::sleep(
                Duration::from_millis(5).min(wait.saturating_sub(started.elapsed())),
            );
        }
    }
}

fn score_answer<R: BlobStoreGet>(
    snapshot: &R,
    facts: &TribleSet,
    request: Id,
) -> Result<Option<ReconstructedCosines>>
where
    R::GetError<std::convert::Infallible>: std::fmt::Display,
{
    for handle in find!(handle: ContentHandle,
        pattern!(facts, [{ _?answer @ schema::answers: request, schema::score_values: ?handle }]))
    {
        let bytes: anybytes::Bytes = snapshot
            .get(handle)
            .map_err(|e| anyhow::anyhow!("read keyed scores: {e}"))?;
        anyhow::ensure!(bytes.len() % 40 == 0, "invalid keyed score byte count");
        let mut rows = Vec::with_capacity(bytes.len() / 40);
        let mut previous = None;
        for row in bytes.chunks_exact(40) {
            let key: [u8; 32] = row[..32].try_into().unwrap();
            anyhow::ensure!(
                previous.is_none_or(|p| p < key),
                "score keys must be strictly ordered"
            );
            previous = Some(key);
            rows.push((key, f64::from_le_bytes(row[32..].try_into().unwrap())));
        }
        return Ok(Some(ReconstructedCosines::from_scores(rows)?));
    }
    Ok(None)
}

/// Extend the embedding service with exact-cover scores. The callbacks are
/// seams for a host's bound device and fixtures; the production callbacks use
/// CUDA only. Existing embedding requests and answers retain their format.
pub fn serve_scoring(
    store: &mut FacultyStore,
    signer: &SigningKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    mut serves: impl FnMut(&WemmIdentity) -> bool,
    embed: impl FnMut(WemmIdentity, Input<'_>) -> Result<Embedded>,
    mut score: impl FnMut(
        WemmIdentity,
        &NvFp4CosineIndex<Embedding>,
        &[f32],
    ) -> Result<Option<ReconstructedCosines>>,
) -> Result<usize> {
    let mut answered = serve_impl(store, signer, runtime, &mut serves, embed, true)?;
    let collection = open(store, signer.verifying_key())?;
    let snapshot = store.snapshot()?;
    let facts = snapshot.collection(collection)?.view::<TribleSet>()?;
    // Annotate existing answers too: an upgrade can serve embeddings cached by
    // the older process, without asking the model to recompute them.
    let mut advertised = Fragment::empty();
    for (query, collection_handle, root, profile) in find!(
        (query: Id, collection: Inline<Handle<SimpleArchive>>, root: Id, profile: Id),
        pattern!(&facts, [{ ?query @ model_collection: ?collection, model_root: ?root, wemm_kernel_profile: ?profile }])
    ) {
        let identity = WemmIdentity {
            model_collection: collection_handle,
            model_root: root,
            kernel_profile: profile,
        };
        if serves(&identity)
            && matches!(answer_in(&facts, query), Some(Answer::Embedding(_)))
            && !exists!(
                pattern!(&facts, [{ _?advert @ schema::answers: query, schema::scoring: true }])
            )
        {
            advertised += entity! { schema::answers: query, schema::scoring: true };
        }
    }
    if !advertised.facts().is_empty() {
        store.commit(collection, signer, advertised)?;
    }
    for (request, query, embedding, target_handle, members) in find!(
        (request: Id, query: Id, embedding: EmbeddingHandle, target: Inline<Handle<SimpleArchive>>, members: ContentHandle),
        pattern!(&facts, [{ ?request @ schema::score_query: ?query, schema::embedding: ?embedding, schema::score_target: ?target, schema::score_members: ?members }])
    ) {
        if exists!(
            pattern!(&facts, [{ _?answer @ schema::answers: request, schema::score_values: _?values }])
        ) {
            continue;
        }
        let Some((collection_handle, root, profile)) = find!(
            (collection: Inline<Handle<SimpleArchive>>, root: Id, profile: Id),
            pattern!(&facts, [{ query @ model_collection: ?collection, model_root: ?root, wemm_kernel_profile: ?profile }])
        ).next() else { continue; };
        let identity = WemmIdentity {
            model_collection: collection_handle,
            model_root: root,
            kernel_profile: profile,
        };
        if !serves(&identity) {
            continue;
        }
        if !exists!(
            pattern!(&facts, [{ _?answer @ schema::answers: query, schema::embedding: embedding }])
        ) {
            continue;
        }
        // Unknown/missing request inputs stay pending without starving other
        // requests. Never reselect today's cover in place of the requested one.
        let input = (|| -> Result<_> {
            let target = Target::open(&snapshot, target_handle)?;
            let descriptor: TribleSet = BlobStoreGet::get(&snapshot, target_handle)?;
            let descriptor = Fragment::from(descriptor);
            let mapping = super::Index::bind(&Fragment::empty(), &descriptor)?;
            anyhow::ensure!(
                mapping.identity() == identity,
                "score target has a different model"
            );
            let bytes: anybytes::Bytes = BlobStoreGet::get(&snapshot, members)?;
            anyhow::ensure!(bytes.len() % 32 == 0, "invalid score cover");
            let handles = bytes
                .chunks_exact(32)
                .map(|b| Inline::new(b.try_into().unwrap()))
                .collect::<Vec<_>>();
            let cover = target.cover(handles);
            let index =
                NvFp4CosineIndex::<Embedding>::try_from_cover(&cover, &descriptor, &snapshot)?;
            let vector: View<[f32]> = BlobStoreGet::get(&snapshot, embedding)?;
            Ok((index, vector))
        })();
        let (index, vector) = match input {
            Ok(input) => input,
            Err(_) => continue,
        };
        let Some(scores) = score(identity, &index, &vector)? else {
            continue;
        };
        let mut bytes = Vec::with_capacity(scores.len() * 40);
        for (key, score) in scores.iter() {
            bytes.extend_from_slice(&key);
            bytes.extend_from_slice(&score.to_le_bytes());
        }
        let mut fragment = Fragment::empty();
        let values = fragment.put::<RawBytes, _>(anybytes::Bytes::from_source(bytes));
        fragment += entity! { schema::answers: request, schema::score_values: values };
        store.commit(collection, signer, fragment)?;
        answered += 1;
    }
    Ok(answered)
}
