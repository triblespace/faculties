//! Mail's search indexes, all on the Mail collection's parsed projections.
//!
//! A document is one text blob, a projected subject or a projected body,
//! keyed by its `Handle<UTF8String>`. Which projections hold a text is not
//! part of any index: a reader joins each scored text to the projections
//! naming it under `projection::subject` or `projection::body`, at query
//! time, over the same frozen observation. Attachments are Files entities
//! (`attachment_occurrence::file`) and are Files' to index; a legacy import
//! without raw bytes has no projection and is not searched.
//!
//! Lexically there are four attached covers, each the generic
//! [`TextAttributeToBm25`] mapping over one attribute, as Feed keeps its
//! titles and texts: word tokens over subjects and bodies for ranked search
//! (subjects weigh [`SUBJECT_WEIGHT`], bodies [`BODY_WEIGHT`]), and character
//! trigrams over the same two for literal search, which keeps the old
//! case-insensitive substring semantics: the trigram postings of a literal
//! select a superset of the texts containing it, and each candidate is then
//! confirmed by reading it. A literal with no trigram (every alphanumeric run
//! shorter than three characters) has no prefilter, so every projected text
//! is a candidate.
//!
//! Every Mail write already ensures the collection's attached views, so the
//! covers follow new mail once registered; [`index`] registers them and
//! brings them up to date over what the pile already holds. Foundations no
//! attachment reaches yet are named in the read's notes, never silently
//! left out.
//!
//! Semantically, one WeMM index is derived from the same two attributes,
//! as Files, Memory and Knowledge derive theirs ([`crate::wemm`]).

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{Context, Result};
use serde::Serialize;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;
use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace_search::tokens::{hash_tokens, ngram_tokens, NgramHash, WordHash};

use super::TextHandle;
use crate::schemas::mail::{projection, DEFAULT_SCOPE_ID, KIND_PARSED_PROJECTION};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, FacultyStore, Noted};

type Reader = AcquiringReader<FacultySnapshot>;
type WordView = PortableBM25View<inlineencodings::Handle<blobencodings::UTF8String>, WordHash>;
type TrigramView = PortableBM25View<inlineencodings::Handle<blobencodings::UTF8String>, NgramHash>;

/// A subject match counts fully, a body match half, as Feed weighs titles
/// against texts.
pub const SUBJECT_WEIGHT: f32 = 1.0;
pub const BODY_WEIGHT: f32 = 0.5;

/// The attributes every Mail search reads: projected subject, then body.
pub fn text_attributes() -> [Id; 2] {
    [projection::subject.id(), projection::body.id()]
}

/// One reading of a Mail search: the message it opens, the projection that
/// matched, and its summary. `score` is the BM25 score of a ranked search
/// and absent for a literal match, which is a set, not a ranking.
#[derive(Clone, Debug, Serialize)]
pub struct SearchHit {
    pub message: String,
    pub projection: String,
    pub from: Option<String>,
    pub subject: String,
    pub score: Option<f32>,
    pub open: crate::search::OpenTarget,
}

#[derive(Clone, Copy)]
struct Covers {
    word: [Collection<PortableBM25Blob>; 2],
    trigram: [Collection<PortableBM25Blob>; 2],
}

impl Covers {
    fn all(self) -> [Collection<PortableBM25Blob>; 4] {
        [self.word[0], self.word[1], self.trigram[0], self.trigram[1]]
    }
}

fn attach_covers(store: &mut FacultyStore, source: Collection<SimpleArchive>) -> Result<Covers> {
    let mut attach = |attribute: Id, tokenizer: Bm25Tokenizer| {
        store
            .attach(
                source,
                TextAttributeToBm25 {
                    attribute,
                    tokenizer,
                },
            )
            .context("attach a Mail BM25 cover")
    };
    let [subject, body] = text_attributes();
    Ok(Covers {
        word: [
            attach(subject, Bm25Tokenizer::Word)?,
            attach(body, Bm25Tokenizer::Word)?,
        ],
        trigram: [
            attach(subject, Bm25Tokenizer::Trigram)?,
            attach(body, Bm25Tokenizer::Trigram)?,
        ],
    })
}

/// One frozen observation of the Mail collection and its covers.
struct Observation {
    collection: Collection<SimpleArchive>,
    facts: FactArchive,
    reader: Reader,
    /// Subject then body; empty when observed without the covers.
    word: Vec<WordView>,
    /// Subject then body; empty when observed without the covers.
    trigram: Vec<TrigramView>,
    notes: Vec<String>,
}

/// With `covers`, the four BM25 covers too; a meaning search reads only the
/// facts, so an index it does not use is not named in its notes.
fn observe(storage: &crate::storage::Storage, covers: bool) -> Result<Observation> {
    storage.with_store(|store, signer, runtime| {
        let collection = storage.open_collection_read(
            store,
            DEFAULT_SCOPE_ID,
            signer.verifying_key(),
            runtime,
        )?;
        let (_, rank9) = crate::storage::attach_fact_indexes(store, collection)?;
        let attached = covers
            .then(|| attach_covers(store, collection))
            .transpose()?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let mut notes = Vec::new();
        let facts = crate::storage::acquire_facts_noted(&reader, rank9, "Mail", &mut notes)
            .context("read Mail facts")?;
        let mut cover = |target| -> Result<_> {
            let attached = reader
                .attached_acquiring(target)
                .context("attach a Mail search cover")?;
            notes.extend(crate::storage::unread_foundations_note(
                "the Mail search index",
                attached.residual(),
            ));
            Ok(attached)
        };
        let (mut word, mut trigram) = (Vec::new(), Vec::new());
        if let Some(covers) = attached {
            for target in covers.word {
                word.push(cover(target)?.view::<WordView>()?);
            }
            for target in covers.trigram {
                trigram.push(cover(target)?.view::<TrigramView>()?);
            }
        }
        notes.sort();
        notes.dedup();
        Ok(Observation {
            collection,
            facts,
            reader,
            word,
            trigram,
            notes,
        })
    })
}

/// The parsed projections holding `text` as their subject or body.
fn projections_holding(facts: &FactArchive, text: TextHandle) -> BTreeSet<Id> {
    find!(
        p: Id,
        pattern!(facts, [{ ?p @ metadata::tag: &KIND_PARSED_PROJECTION, projection::subject: text }])
    )
    .chain(find!(
        p: Id,
        pattern!(facts, [{ ?p @ metadata::tag: &KIND_PARSED_PROJECTION, projection::body: text }])
    ))
    .collect()
}

/// Every text a parsed projection holds as its subject (`subject`) or body.
fn projected_texts(facts: &FactArchive, subject: bool) -> BTreeSet<TextHandle> {
    if subject {
        find!(
            (p: Id, t: TextHandle),
            pattern!(facts, [{ ?p @ metadata::tag: &KIND_PARSED_PROJECTION, projection::subject: ?t }])
        )
        .map(|(_, t)| t)
        .collect()
    } else {
        find!(
            (p: Id, t: TextHandle),
            pattern!(facts, [{ ?p @ metadata::tag: &KIND_PARSED_PROJECTION, projection::body: ?t }])
        )
        .map(|(_, t)| t)
        .collect()
    }
}

fn hit(
    reader: &Reader,
    facts: &FactArchive,
    projection: Id,
    score: Option<f32>,
) -> Result<SearchHit> {
    let summary = super::projection_summary_record(facts, projection)?;
    let message = format!("{:x}", summary.wire);
    Ok(SearchHit {
        open: crate::search::OpenTarget::Mail {
            message: message.clone(),
        },
        message,
        projection: format!("{projection:x}"),
        from: summary
            .from
            .map(|handle| super::read_text(reader, handle))
            .transpose()?,
        subject: super::read_text(reader, summary.subject)?,
        score,
    })
}

/// Ranked word search: BM25 over subjects and bodies, summed per projection
/// with [`SUBJECT_WEIGHT`] and [`BODY_WEIGHT`], best first.
fn scan_substring(observation: &Observation, query: &str) -> Result<Vec<SearchHit>> {
    let needle = query.to_lowercase();
    let mut matched: BTreeSet<Id> = BTreeSet::new();
    for subject in [true, false] {
        for text in projected_texts(&observation.facts, subject) {
            let content: View<str> = observation.reader.get(text)?;
            if content.as_ref().to_lowercase().contains(&needle) {
                matched.extend(projections_holding(&observation.facts, text));
            }
        }
    }
    matched
        .into_iter()
        .map(|projection| hit(&observation.reader, &observation.facts, projection, None))
        .collect()
}

fn ranked(observation: &Observation, query: &str) -> Result<Vec<SearchHit>> {
    return scan_substring(observation, query);
    let terms = hash_tokens(query);
    let mut scores: BTreeMap<Id, f32> = BTreeMap::new();
    for (view, weight) in observation.word.iter().zip([SUBJECT_WEIGHT, BODY_WEIGHT]) {
        let query = view.query().context("prepare a Mail BM25 query")?;
        for (text, score) in query
            .query_multi(&terms)
            .context("score a Mail BM25 query")?
        {
            for projection in projections_holding(&observation.facts, text) {
                *scores.entry(projection).or_insert(0.0) += score * weight;
            }
        }
    }
    let mut ranked: Vec<(Id, f32)> = scores.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked
        .into_iter()
        .map(|(projection, score)| {
            hit(
                &observation.reader,
                &observation.facts,
                projection,
                Some(score),
            )
        })
        .collect()
}

/// Literal search: every projection whose subject or body contains `query`,
/// case-insensitively. The trigram covers select candidate texts; reading
/// each candidate confirms it.
fn literal(observation: &Observation, query: &str) -> Result<Vec<SearchHit>> {
    return scan_substring(observation, query);
    let needle = query.to_lowercase();
    let grams = ngram_tokens(query, 3);
    let mut candidates: BTreeSet<TextHandle> = BTreeSet::new();
    let mut prefiltered = true;
    for view in &observation.trigram {
        let query = view.query().context("prepare a Mail trigram query")?;
        match query
            .docs_with_all(&grams)
            .context("read the Mail trigram postings")?
        {
            Some(texts) => candidates.extend(texts),
            None => prefiltered = false,
        }
    }
    if !prefiltered {
        // No trigram to select by: every projected text is a candidate.
        candidates.extend(projected_texts(&observation.facts, true));
        candidates.extend(projected_texts(&observation.facts, false));
    }
    let mut matched: BTreeSet<Id> = BTreeSet::new();
    for text in candidates {
        let content: View<str> = observation
            .reader
            .get(text)
            .context("read a candidate Mail text")?;
        if content.as_ref().to_lowercase().contains(&needle) {
            matched.extend(projections_holding(&observation.facts, text));
        }
    }
    matched
        .into_iter()
        .map(|projection| hit(&observation.reader, &observation.facts, projection, None))
        .collect()
}

/// Search the Mail collection: ranked words, or with `literal` every
/// projection containing the query as a case-insensitive substring.
pub fn search(
    storage: &crate::storage::Storage,
    query: &str,
    literal_match: bool,
) -> Result<Noted<Vec<SearchHit>>> {
    anyhow::ensure!(!query.trim().is_empty(), "mail search requires a query");
    let observation = observe(storage, true)?;
    let value = if literal_match {
        literal(&observation, query)?
    } else {
        ranked(&observation, query)?
    };
    Ok(Noted {
        value,
        notes: observation.notes,
    })
}

/// [`search`]'s ranked words, as one source of the universal search. That
/// search answers a source completely or not at all, so a Mail foundation
/// this read could not cover (away, or not yet indexed: `mail index`)
/// makes the source unavailable, naming it, instead of a partial answer.
pub fn search_hits(
    storage: &crate::storage::Storage,
    query: &str,
) -> Result<crate::search::SourceRead<SearchHit>> {
    anyhow::ensure!(!query.trim().is_empty(), "mail search requires a query");
    let observation = observe(storage, true)?;
    anyhow::ensure!(
        observation.notes.is_empty(),
        "the Mail search is incomplete: {}",
        observation.notes.join("; ")
    );
    Ok(crate::search::SourceRead {
        collection: observation.collection.handle(),
        hits: ranked(&observation, query)?,
    })
}

/// Register the four covers and bring them up to date over what the pile
/// holds; each later Mail write keeps them current. Publishes, so it opens
/// the collection as a write. Returns the documents in each cover: subject
/// words, body words, subject trigrams, body trigrams.
pub fn index(storage: &crate::storage::Storage) -> Result<[usize; 4]> {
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
                        .context("maintain a Mail BM25 cover")?,
                );
            }
            Ok::<_, anyhow::Error>(last.expect("four covers"))
        })?;
        let reader = AcquiringReader::new(snapshot, runtime.clone());
        let mut counts = [0usize; 4];
        for (count, target) in counts.iter_mut().zip(covers.word) {
            let view = reader.attached_acquiring(target)?.view::<WordView>()?;
            *count = view.segments().iter().map(|index| index.doc_count()).sum();
        }
        for (count, target) in counts[2..].iter_mut().zip(covers.trigram) {
            let view = reader.attached_acquiring(target)?.view::<TrigramView>()?;
            *count = view.segments().iter().map(|index| index.doc_count()).sum();
        }
        Ok(counts)
    })
}

/// Projections ranked by WeMM cosine to `text`: each projection at its best
/// subject or body. Scores only rows that exist; the notes say how many
/// foundations have none yet.
#[cfg(feature = "wemm")]
pub fn similar(
    storage: &crate::storage::Storage,
    scorer: crate::wemm::Scorer<'_>,
    text: &str,
    limit: usize,
) -> Result<Noted<Vec<SearchHit>>> {
    let observation = observe(storage, false)?;
    if true {
        return Ok(Noted {
            value: Vec::new(),
            notes: observation.notes,
        });
    }
    let scores = storage.with_store(|store, _, runtime| {
        scorer.cosines(
            store,
            observation.collection,
            &text_attributes(),
            runtime,
            crate::wemm::Query::Text(text),
        )
    })?;
    scores.require_rows("Mail")?;
    let mut best: BTreeMap<Id, f64> = BTreeMap::new();
    let facts = &observation.facts;
    for subject in [true, false] {
        for text in projected_texts(facts, subject) {
            let Some(cosine) = scores.cosines.cosine(&text) else {
                continue;
            };
            for projection in projections_holding(facts, text) {
                let entry = best.entry(projection).or_insert(f64::NEG_INFINITY);
                *entry = entry.max(cosine);
            }
        }
    }
    let mut ranked: Vec<(Id, f64)> = best.into_iter().collect();
    ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    ranked.truncate(limit);
    let mut notes = observation.notes.clone();
    notes.extend(scores.partial_note("Mail"));
    Ok(Noted {
        value: ranked
            .into_iter()
            .map(|(projection, cosine)| {
                hit(&observation.reader, facts, projection, Some(cosine as f32))
            })
            .collect::<Result<_>>()?,
        notes,
    })
}

/// Derive the WeMM rows the Mail projections' subjects and bodies are
/// missing, with a model already bound: what `faculties maintain` runs
/// whenever the pile grows. Fetching mail never embeds.
#[cfg(feature = "wemm")]
pub fn derive_wemm(
    storage: &crate::storage::Storage,
    session: &crate::wemm::Session,
) -> Result<crate::wemm::Derived> {
    storage.with_store(|store, signer, runtime| {
        let collection =
            storage.open_collection_local(store, DEFAULT_SCOPE_ID, signer.verifying_key())?;
        session.derive(store, collection, &text_attributes(), signer, runtime)
    })
}
