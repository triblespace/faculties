//! Knowledge's attached BM25 and trigram search covers over `wiki::attrs::title`
//! and `wiki::attrs::content`.
//!
//! A document is one UTF-8 title or body blob keyed by its `Handle<UTF8String>`.
//! Which revisions are currently live — and whether an entry is archived or
//! superseded — is never baked into any index: a reader intersects scored
//! handles strictly against the current frontier from
//! [`crate::knowledge::entries`] over the same frozen observation.
//!
//! Body word tokens reuse [`super::recall::topic_index`] (the exact cover
//! wake recall already attaches); title word tokens and both trigram covers
//! use the same generic [`TextAttributeToBm25`] mapping with zero new IDs.
//!
//! Once [`index`] registers the covers, every Knowledge publication keeps them
//! current through `ensure_downstream`. When a pile has not run `knowledge
//! index` yet (or on keyed ML-DSA-44 reads whose `maintain_keyed` maintains
//! only Succinct/Rank9/Latest), search falls back to the exact same BM25
//! scoring or literal substring matching over the observed current frontier.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{Context, Result};
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::repo::{BlobStoreGet, CapabilityProofRead, SnapshotSource};
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::Handle;
use triblespace::prelude::*;
use triblespace_search::bm25::BM25Builder;
use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace_search::tokens::{hash_tokens, ngram_tokens, NgramHash, WordHash};

use super::recall::topic_index;
use crate::schemas::wiki::{attrs, TextHandle, DEFAULT_SCOPE_ID};
use crate::storage::{AcquiringReader, FacultySnapshot, Storage};

pub(crate) type WordView = PortableBM25View<Handle<UTF8String>, WordHash>;
pub(crate) type TrigramView = PortableBM25View<Handle<UTF8String>, NgramHash>;

/// Title hits outweigh body hits, matching Mail's subject/body weighting.
pub(crate) const TITLE_WEIGHT: f32 = 1.0;
pub(crate) const BODY_WEIGHT: f32 = 0.5;

#[derive(Clone, Copy)]
pub(crate) struct Covers {
    pub title_word: Collection<PortableBM25Blob>,
    pub body_word: Collection<PortableBM25Blob>,
    pub title_trigram: Collection<PortableBM25Blob>,
    pub body_trigram: Collection<PortableBM25Blob>,
}

impl Covers {
    pub fn all(self) -> [Collection<PortableBM25Blob>; 4] {
        [
            self.title_word,
            self.body_word,
            self.title_trigram,
            self.body_trigram,
        ]
    }
}

pub(crate) fn attach_covers<S>(store: &mut S, source: Collection<SimpleArchive>) -> Result<Covers>
where
    S: CollectionStoreExt + SnapshotSource,
    S::Snapshot: BlobStoreGet + CapabilityProofRead,
{
    let body_word = topic_index(store, source)?;
    let mut attach = |attribute: Id, tokenizer: Bm25Tokenizer| {
        store
            .attach(
                source,
                TextAttributeToBm25 {
                    attribute,
                    tokenizer,
                },
            )
            .context("attach a Knowledge BM25 cover")
    };
    Ok(Covers {
        title_word: attach(attrs::title.id(), Bm25Tokenizer::Word)?,
        body_word,
        title_trigram: attach(attrs::title.id(), Bm25Tokenizer::Trigram)?,
        body_trigram: attach(attrs::content.id(), Bm25Tokenizer::Trigram)?,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Need {
    Word,
    Trigram,
}

pub(crate) enum AttachedPair {
    Word {
        title: Collection<PortableBM25Blob>,
        body: Collection<PortableBM25Blob>,
    },
    Trigram {
        title: Collection<PortableBM25Blob>,
        body: Collection<PortableBM25Blob>,
    },
}

#[derive(Clone)]
pub(crate) enum SearchCovers {
    Word {
        title: WordView,
        body: WordView,
    },
    Trigram {
        title: TrigramView,
        body: TrigramView,
    },
}

pub(crate) fn attach_pair<S>(
    store: &mut S,
    source: Collection<SimpleArchive>,
    need: Need,
) -> Result<AttachedPair>
where
    S: CollectionStoreExt + SnapshotSource,
    S::Snapshot: BlobStoreGet + CapabilityProofRead,
{
    match need {
        Need::Word => Ok(AttachedPair::Word {
            title: store
                .attach(
                    source,
                    TextAttributeToBm25 {
                        attribute: attrs::title.id(),
                        tokenizer: Bm25Tokenizer::Word,
                    },
                )
                .context("attach Knowledge title word BM25 cover")?,
            body: topic_index(store, source)?,
        }),
        Need::Trigram => Ok(AttachedPair::Trigram {
            title: store
                .attach(
                    source,
                    TextAttributeToBm25 {
                        attribute: attrs::title.id(),
                        tokenizer: Bm25Tokenizer::Trigram,
                    },
                )
                .context("attach Knowledge title trigram BM25 cover")?,
            body: store
                .attach(
                    source,
                    TextAttributeToBm25 {
                        attribute: attrs::content.id(),
                        tokenizer: Bm25Tokenizer::Trigram,
                    },
                )
                .context("attach Knowledge body trigram BM25 cover")?,
        }),
    }
}

/// Open the attached pair on `reader` when both covers are complete (zero
/// unread foundations). Returns `None` when either cover has not been indexed
/// up to the snapshot so the caller runs the identical current-frontier path.
pub(crate) fn complete_covers(
    reader: &AcquiringReader<FacultySnapshot>,
    pair: &AttachedPair,
) -> Result<Option<SearchCovers>> {
    match pair {
        AttachedPair::Word { title, body } => {
            let title_att = reader
                .attached_acquiring(*title)
                .context("observe Knowledge title word cover")?;
            let body_att = reader
                .attached_acquiring(*body)
                .context("observe Knowledge body word cover")?;
            if !title_att.residual().is_empty() || !body_att.residual().is_empty() {
                return Ok(None);
            }
            Ok(Some(SearchCovers::Word {
                title: title_att.view::<WordView>()?,
                body: body_att.view::<WordView>()?,
            }))
        }
        AttachedPair::Trigram { title, body } => {
            let title_att = reader
                .attached_acquiring(*title)
                .context("observe Knowledge title trigram cover")?;
            let body_att = reader
                .attached_acquiring(*body)
                .context("observe Knowledge body trigram cover")?;
            if !title_att.residual().is_empty() || !body_att.residual().is_empty() {
                return Ok(None);
            }
            Ok(Some(SearchCovers::Trigram {
                title: title_att.view::<TrigramView>()?,
                body: body_att.view::<TrigramView>()?,
            }))
        }
    }
}

/// Register the four Knowledge BM25 covers (title/body word and trigram) and
/// bring them up to date over what the pile holds; later Knowledge publications
/// keep them current via `ensure_downstream`. Returns
/// `[title_word_docs, body_word_docs, title_trigram_docs, body_trigram_docs]`.
pub fn index(storage: &Storage) -> Result<[usize; 4]> {
    storage.with_store(|store, signer, runtime| {
        let collection = storage.open_collection_write(
            store,
            DEFAULT_SCOPE_ID,
            signer.verifying_key(),
            runtime,
        )?;
        let covers = attach_covers(store, collection)?;
        let snapshot = runtime.block_on(async {
            let mut last = None;
            for target in covers.all() {
                last = Some(
                    store
                        .maintain_attached(target, signer)
                        .await
                        .context("maintain a Knowledge BM25 cover")?,
                );
            }
            Ok::<_, anyhow::Error>(last.expect("four covers"))
        })?;
        let reader = AcquiringReader::new(snapshot, runtime.clone());
        let count_word = |col| -> Result<usize> {
            let view = reader.attached_acquiring(col)?.view::<WordView>()?;
            Ok(view.segments().iter().map(|i| i.doc_count()).sum())
        };
        let count_trigram = |col| -> Result<usize> {
            let view = reader.attached_acquiring(col)?.view::<TrigramView>()?;
            Ok(view.segments().iter().map(|i| i.doc_count()).sum())
        };
        Ok([
            count_word(covers.title_word)?,
            count_word(covers.body_word)?,
            count_trigram(covers.title_trigram)?,
            count_trigram(covers.body_trigram)?,
        ])
    })
}

/// Score eligible current title/body handles using complete attached Word
/// covers (`title` weight `1.0`, `body` weight `0.5`).
pub(crate) fn score_attached_word(
    title_view: &WordView,
    body_view: &WordView,
    terms: &[Inline<WordHash>],
    eligible_titles: &BTreeSet<TextHandle>,
    eligible_bodies: &BTreeSet<TextHandle>,
) -> Result<(BTreeMap<TextHandle, f32>, BTreeMap<TextHandle, f32>)> {
    let mut title_scores = BTreeMap::new();
    let title_q = title_view
        .query()
        .context("prepare Knowledge title BM25 query")?;
    for (handle, score) in title_q
        .query_multi(terms)
        .context("score Knowledge title BM25 query")?
    {
        if eligible_titles.contains(&handle) {
            title_scores.insert(handle, score * TITLE_WEIGHT);
        }
    }
    let mut body_scores = BTreeMap::new();
    let body_q = body_view
        .query()
        .context("prepare Knowledge body BM25 query")?;
    for (handle, score) in body_q
        .query_multi(terms)
        .context("score Knowledge body BM25 query")?
    {
        if eligible_bodies.contains(&handle) {
            body_scores.insert(handle, score * BODY_WEIGHT);
        }
    }
    Ok((title_scores, body_scores))
}

/// Score eligible current title/body handles directly from their texts when
/// the attached Word covers are not yet complete (same weights and tokenizer).
pub(crate) fn score_ephemeral_word(
    title_texts: &BTreeMap<TextHandle, String>,
    body_texts: &BTreeMap<TextHandle, String>,
    terms: &[Inline<WordHash>],
) -> (BTreeMap<TextHandle, f32>, BTreeMap<TextHandle, f32>) {
    let mut title_builder: BM25Builder<Handle<UTF8String>, WordHash> = BM25Builder::new();
    for (&handle, text) in title_texts {
        title_builder.insert(handle, hash_tokens(text));
    }
    let title_scores = title_builder
        .build()
        .query_multi(terms)
        .into_iter()
        .map(|(handle, score)| (handle, score * TITLE_WEIGHT))
        .collect();

    let mut body_builder: BM25Builder<Handle<UTF8String>, WordHash> = BM25Builder::new();
    for (&handle, text) in body_texts {
        body_builder.insert(handle, hash_tokens(text));
    }
    let body_scores = body_builder
        .build()
        .query_multi(terms)
        .into_iter()
        .map(|(handle, score)| (handle, score * BODY_WEIGHT))
        .collect();

    (title_scores, body_scores)
}

/// Return candidate `(title_handles, body_handles)` from complete attached
/// Trigram covers, or `None` when `query` carries no 3-character alphanumeric
/// run (so the caller scans all eligible current readings).
pub(crate) fn trigram_candidates(
    title_view: &TrigramView,
    body_view: &TrigramView,
    query: &str,
    eligible_titles: &BTreeSet<TextHandle>,
    eligible_bodies: &BTreeSet<TextHandle>,
) -> Result<Option<(BTreeSet<TextHandle>, BTreeSet<TextHandle>)>> {
    let grams = ngram_tokens(query, 3);
    if grams.is_empty() {
        return Ok(None);
    }
    let title_q = title_view
        .query()
        .context("prepare Knowledge title trigram query")?;
    let body_q = body_view
        .query()
        .context("prepare Knowledge body trigram query")?;
    let Some(title_found) = title_q
        .docs_with_all(&grams)
        .context("read Knowledge title trigram postings")?
    else {
        return Ok(None);
    };
    let Some(body_found) = body_q
        .docs_with_all(&grams)
        .context("read Knowledge body trigram postings")?
    else {
        return Ok(None);
    };
    let titles = title_found
        .into_iter()
        .filter(|h| eligible_titles.contains(h))
        .collect();
    let bodies = body_found
        .into_iter()
        .filter(|h| eligible_bodies.contains(h))
        .collect();
    Ok(Some((titles, bodies)))
}
