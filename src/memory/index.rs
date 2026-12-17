//! Memory's attached BM25 and trigram search covers over `ctx::summary`.
//!
//! A document is one UTF-8 summary blob keyed by its `Handle<UTF8String>`.
//! Which chunks exist — and which handle is each chunk's least summary handle
//! — is resolved at read time from the frozen Memory facts.
//!
//! Reading checks for stored covers purely from `&PileSnapshot` without
//! mutating the pile: when a stored cover is complete (`residual().is_empty()`),
//! queries score straight from `PortableBM25View` instead of rebuilding an
//! in-memory `BM25Builder` over every chunk summary. When not yet indexed,
//! callers fall back identically to `memory_cover::lexical_relevance_scores`
//! or a literal scan over the frozen view.
//!
//! Once [`index`] registers both covers, every Memory publication keeps them
//! current through `ensure_downstream`.

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{Context, Result};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::repo::memoryrepo::MemoryRepo;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;
use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace_search::tokens::{hash_tokens, ngram_tokens, NgramHash, WordHash};

use crate::memory_cover::{all_chunk_ids, chunk_summary_handle};
use crate::schemas::memory::{ctx, DEFAULT_SCOPE_ID};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, Storage};

pub(crate) type SummaryHandle = Inline<Handle<UTF8String>>;
pub(crate) type WordView = PortableBM25View<Handle<UTF8String>, WordHash>;
pub(crate) type TrigramView = PortableBM25View<Handle<UTF8String>, NgramHash>;

fn mapping(tokenizer: Bm25Tokenizer) -> TextAttributeToBm25 {
    TextAttributeToBm25 {
        attribute: ctx::summary.id(),
        tokenizer,
    }
}

/// Compute the deterministic attached collection handle purely in memory
/// without writing any descriptor blob into the pile.
fn deterministic_target(
    source: Collection<SimpleArchive>,
    tokenizer: Bm25Tokenizer,
) -> Result<Collection<PortableBM25Blob>> {
    let mut mem = MemoryRepo::default();
    Ok(mem.attach(source, mapping(tokenizer))?)
}

/// Open the stored Word BM25 cover on `reader` if present and complete (zero
/// unread foundations); returns `None` without writing to the pile otherwise.
pub(crate) fn open_word(
    reader: &AcquiringReader<FacultySnapshot>,
    source: Collection<SimpleArchive>,
) -> Result<Option<WordView>> {
    let target = deterministic_target(source, Bm25Tokenizer::Word)?;
    let Ok(col) = Collection::<PortableBM25Blob>::open(reader, target.handle()) else {
        return Ok(None);
    };
    let att = reader
        .attached_acquiring(col)
        .context("observe Memory word BM25 cover")?;
    if !att.residual().is_empty() {
        return Ok(None);
    }
    Ok(Some(att.view::<WordView>()?))
}

/// Open the stored Trigram cover on `reader` if present and complete (zero
/// unread foundations); returns `None` without writing to the pile otherwise.
pub(crate) fn open_trigram(
    reader: &AcquiringReader<FacultySnapshot>,
    source: Collection<SimpleArchive>,
) -> Result<Option<TrigramView>> {
    let target = deterministic_target(source, Bm25Tokenizer::Trigram)?;
    let Ok(col) = Collection::<PortableBM25Blob>::open(reader, target.handle()) else {
        return Ok(None);
    };
    let att = reader
        .attached_acquiring(col)
        .context("observe Memory trigram cover")?;
    if !att.residual().is_empty() {
        return Ok(None);
    }
    Ok(Some(att.view::<TrigramView>()?))
}

fn by_least_summary(facts: &FactArchive) -> BTreeMap<SummaryHandle, Vec<Id>> {
    let mut by_handle: BTreeMap<SummaryHandle, Vec<Id>> = BTreeMap::new();
    for chunk in all_chunk_ids(facts) {
        if let Some(handle) = chunk_summary_handle(facts, chunk) {
            by_handle.entry(handle).or_default().push(chunk);
        }
    }
    by_handle
}

/// Score chunks by their least summary handle using a complete attached Word
/// BM25 cover.
pub(crate) fn score_attached_word(
    word: &WordView,
    facts: &FactArchive,
    query: &str,
) -> Result<Vec<(Id, f32)>> {
    let terms = hash_tokens(query);
    if terms.is_empty() {
        return Ok(Vec::new());
    }
    let by_handle = by_least_summary(facts);
    let bm25 = word.query().context("prepare Memory BM25 query")?;
    let mut scores = Vec::new();
    for (handle, score) in bm25
        .query_multi(&terms)
        .context("score Memory BM25 query")?
    {
        if let Some(chunks) = by_handle.get(&handle) {
            for &chunk in chunks {
                scores.push((chunk, score));
            }
        }
    }
    Ok(scores)
}

/// Find chunks whose least summary contains `query` case-insensitively,
/// pruning candidates through `trigram` when complete and `query` has at least
/// one 3-character alphanumeric run.
pub(crate) fn literal_chunks(
    facts: &FactArchive,
    reader: &AcquiringReader<FacultySnapshot>,
    trigram: Option<&TrigramView>,
    query: &str,
) -> Result<Vec<Id>> {
    let needle = query.to_lowercase();
    let by_handle = by_least_summary(facts);
    let grams = ngram_tokens(query, 3);
    let candidates: BTreeSet<SummaryHandle> = match (trigram, grams.is_empty()) {
        (Some(view), false) => {
            let tq = view.query().context("prepare Memory trigram query")?;
            match tq
                .docs_with_all(&grams)
                .context("read Memory trigram postings")?
            {
                Some(found) => found
                    .into_iter()
                    .filter(|h| by_handle.contains_key(h))
                    .collect(),
                None => by_handle.keys().copied().collect(),
            }
        }
        _ => by_handle.keys().copied().collect(),
    };

    let mut matched = Vec::new();
    for handle in candidates {
        let text: View<str> = reader
            .get(handle)
            .with_context(|| format!("read Memory summary {}", hex::encode(handle.raw)))?;
        if text.as_ref().to_lowercase().contains(&needle) {
            if let Some(chunks) = by_handle.get(&handle) {
                matched.extend(chunks.iter().copied());
            }
        }
    }
    matched.sort_unstable();
    matched.dedup();
    Ok(matched)
}

/// Register Memory's Word and Trigram BM25 covers over `ctx::summary` and
/// bring them up to date over what the pile holds; later Memory publications
/// keep them current via `ensure_downstream`. Returns `[word_docs, trigram_docs]`.
pub fn index(storage: &Storage) -> Result<[usize; 2]> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection =
            storage.open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
        writer.preflight_write(collection, runtime)?;
        let word = writer
            .store()
            .attach(collection, mapping(Bm25Tokenizer::Word))
            .context("attach Memory word BM25 cover")?;
        let trigram = writer
            .store()
            .attach(collection, mapping(Bm25Tokenizer::Trigram))
            .context("attach Memory trigram cover")?;
        writer
            .maintain_attached(word, runtime)
            .context("maintain Memory word BM25 cover")?;
        writer
            .maintain_attached(trigram, runtime)
            .context("maintain Memory trigram cover")?;
        let snapshot = writer.store().snapshot()?;
        let reader = AcquiringReader::new(snapshot, runtime.clone());
        let word_docs = reader
            .attached_acquiring(word)?
            .view::<WordView>()?
            .segments()
            .iter()
            .map(|i| i.doc_count())
            .sum();
        let trigram_docs = reader
            .attached_acquiring(trigram)?
            .view::<TrigramView>()?
            .segments()
            .iter()
            .map(|i| i.doc_count())
            .sum();
        Ok([word_docs, trigram_docs])
    })
}
