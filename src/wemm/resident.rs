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
//! - The asker reads the answer ([`text_embedding`], [`content_embedding`])
//!   and scores the index's
//!   rows on the CPU (`NvFp4CosineIndex::reconstructed_cosines`). An answer
//!   already there is a cache hit: nothing is written and nothing waits.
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
//! content.
//!
//! It is the ground truth, and like every faculty source it is read through
//! its stored Rank9 index ([`stored_facts`]), never unioned: the maintainer
//! looks for queries every [`SERVE_POLL`] the pile grows, so a read that
//! decoded the whole history would be paid about four times a second. Each
//! writer -- an asker committing its query, the maintainer its answer --
//! calls [`ensure_downstream`] right after, so what it wrote is readable
//! through the index at once; carrying the collection (its merges) is the
//! maintenance daemon's, as for any source.
//!
//! The two readers differ in what they may decide from a read that does not
//! reach every commit yet. An answer found is an answer, so the asker reads
//! what is here and treats anything else, an index not stored yet included,
//! as not answered yet: it polls on within its wait. The maintainer decides
//! that a query has *no* answer, and absence in an incomplete read is no
//! evidence, so [`serve`] answers only over a complete read and otherwise
//! waits for the next round. A commit left unattached because its writer
//! stopped between commit and upkeep is attached by the next write's
//! [`ensure_downstream`], which takes the whole frontier: the asker still
//! waiting re-asks once and so heals it. Nothing is answered twice, and
//! nothing waits past its asker's bound.

use super::{Session, WemmIdentity};
use crate::storage::{
    acquire_attached_facts_read, ensure_downstream, stored_facts, AcquiringReader, FactArchive,
    FacultyStore, NoStoredFactIndex, Storage,
};
use anybytes::View;
use anyhow::{Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use std::sync::Arc;
use std::time::{Duration, Instant};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::core::trible::Fragment;
use triblespace::macros::{exists, find, pattern};
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;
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

/// Commit `fragment` into the query collection and attach it to the
/// collection's stored indexes, so it is readable through them at once
/// ([`ensure_downstream`]). An attachment that fails is this write's
/// failure: the commit stands, and a reader would otherwise wait on it
/// without a word.
fn commit_upkept(
    store: &mut FacultyStore,
    signer: &SigningKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    collection: Collection<SimpleArchive>,
    fragment: Fragment,
) -> Result<()> {
    store.commit(collection, signer, fragment)?;
    let report = runtime
        .block_on(ensure_downstream(store, collection, signer))
        .context("attach the WeMM query collection's indexes")?;
    if let Some((attached, why)) = report.failed_attached.first() {
        anyhow::bail!(
            "the WeMM query collection's index {} could not attach the commit: {why}",
            hex::encode(attached.handle.raw)
        );
    }
    Ok(())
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

fn answer_in(facts: &FactArchive, query: Id) -> Option<Answer> {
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
    let facts = match stored_facts(&snapshot, collection) {
        // What the stored cover does not reach yet is not answered yet.
        Ok(attached) => acquire_attached_facts_read(&attached)?.into_parts().0,
        Err(error) if error.is::<NoStoredFactIndex>() => return Ok(Lookup::Pending),
        Err(error) => return Err(error),
    };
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
        .with_store(|store, signer, runtime| {
            let collection = open(store, signer.verifying_key())?;
            commit_upkept(store, signer, runtime, collection, core)
                .context("ask a query without its text")
        })
        .unwrap();
    query
}

/// Test-only: commit an answer to `query` the way [`serve`] does, but stop
/// before its upkeep, as a maintainer killed between the two leaves it.
#[cfg(test)]
pub(crate) fn answer_without_upkeep(storage: &Storage, query: Id, vector: Vec<f32>) {
    storage
        .with_store(|store, signer, _| {
            let collection = open(store, signer.verifying_key())?;
            let mut fragment = Fragment::empty();
            let handle = fragment.put::<Embedding, _>(vector);
            fragment += entity! { schema::answers: query, schema::embedding: handle };
            store
                .commit(collection, signer, fragment)
                .context("answer without upkeep")?;
            Ok(())
        })
        .unwrap();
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
                    commit_upkept(store, signer, runtime, collection, fragment)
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

fn pending(facts: &FactArchive) -> Vec<Pending> {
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
///
/// Reads through the collection's stored index, and only a complete read
/// decides that a query has no answer: when the stored cover does not reach
/// every commit yet, this round answers nothing (see the module notes).
pub fn serve(
    store: &mut FacultyStore,
    signer: &SigningKey,
    runtime: &Arc<tokio::runtime::Runtime>,
    mut serves: impl FnMut(&WemmIdentity) -> bool,
    mut embed: impl FnMut(WemmIdentity, Input<'_>, &crate::storage::FacultySnapshot) -> Result<Embedded>,
) -> Result<usize> {
    let collection = open(store, signer.verifying_key())?;
    // Model weights are local-only. Acquire query payloads through a reader
    // of the same snapshot, without giving the binder a network reader.
    let local = store.snapshot()?;
    let snapshot = AcquiringReader::new(local.clone(), runtime.clone());
    let attached = match stored_facts(&snapshot, collection) {
        Ok(attached) => attached,
        // No ask has written through the index yet, so none is pending.
        Err(error) if error.is::<NoStoredFactIndex>() => return Ok(0),
        Err(error) => return Err(error),
    };
    let (facts, unread) = acquire_attached_facts_read(&attached)?.into_parts();
    if !unread.is_empty() {
        // An answer may be in what this read does not reach: decide nothing
        // until it does (its writer's upkeep, or the next write's).
        return Ok(0);
    }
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
        let Some(result) = embed(identity, input, &local)? else {
            continue;
        };
        let mut fragment = Fragment::empty();
        let answer = match result {
            Ok(vector) => {
                let handle = fragment.put::<Embedding, _>(vector);
                entity! { schema::answers: query, schema::embedding: handle }
            }
            Err(reason) => {
                let handle = fragment.put::<UTF8String, _>(reason);
                entity! { schema::answers: query, schema::refusal: handle }
            }
        };
        fragment += answer;
        commit_upkept(store, signer, runtime, collection, fragment)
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
    serve(
        store,
        signer,
        runtime,
        |identity| *identity == bound,
        |_, input, _| session.embed_query(input).map(Some),
    )
}
