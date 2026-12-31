//! Discord's search indexes, over maximal live message observations'
//! `archive::content` texts.
//!
//! A document is one UTF-8 message body blob keyed by its `Handle<UTF8String>`.
//! Which messages hold a text — and whether an earlier pre-edit body has been
//! superseded — is never baked into any index: a reader joins each scored
//! handle strictly against the maximal live versions returned by
//! [`crate::discord::select_messages`] over the same frozen observation
//! (excluding empty voice presence notices, while including exclusive voice
//! messages and spoken utterance transcripts). Attachments live as Files
//! entities and are indexed by Files.
//!
//! Lexically there are two attached covers, each the generic
//! [`TextAttributeToBm25`] mapping over `archive::content`: word tokens for
//! ranked search and character trigrams for `--literal` case-insensitive
//! substring search (selecting a superset of candidates confirmed by reading
//! each body, with an unfiltered scan when the query carries no 3-character
//! alphanumeric run).
//!
//! Every Discord commit already ensures the collection's attached views, so
//! once [`index`] registers the covers they stay current as new messages
//! arrive. Semantically, one WeMM index is derived from `archive::content`,
//! maintained by `faculties maintain` alongside Memory, Knowledge, Files,
//! Mail, and Teams.

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{Context, Result};
use serde::Serialize;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;
use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace_search::tokens::{hash_tokens, ngram_tokens, NgramHash, WordHash};

use super::operations::format_interval;
use super::{
    channel_labels, interval_key, select_messages, user_labels, validate_snowflake, TextHandle,
};
use crate::schemas::archive::archive;
use crate::schemas::discord::{discord, DEFAULT_SCOPE_ID};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, FacultyStore, Noted};

type Reader = AcquiringReader<FacultySnapshot>;
type WordView = PortableBM25View<Handle<UTF8String>, WordHash>;
type TrigramView = PortableBM25View<Handle<UTF8String>, NgramHash>;

/// The attribute every Discord search indexes: message observation content.
pub fn text_attributes() -> [Id; 1] {
    [archive::content.id()]
}

/// One reading of a Discord search: its channel, message id (snowflake or
/// utterance anchor hex), author, timestamp, body, optional relevance score,
/// and native open target.
#[derive(Clone, Debug, Serialize)]
pub struct SearchHit {
    pub channel: String,
    pub message: String,
    pub author: String,
    pub created_at: String,
    pub content: String,
    pub score: Option<f32>,
    pub open: crate::search::OpenTarget,
}

#[derive(Clone, Copy)]
struct Covers {
    word: Collection<PortableBM25Blob>,
    trigram: Collection<PortableBM25Blob>,
}

impl Covers {
    fn all(self) -> [Collection<PortableBM25Blob>; 2] {
        [self.word, self.trigram]
    }
}

fn attach_covers(store: &mut FacultyStore, source: Collection<SimpleArchive>) -> Result<Covers> {
    let mut attach = |tokenizer: Bm25Tokenizer| {
        store
            .attach(
                source,
                TextAttributeToBm25 {
                    attribute: archive::content.id(),
                    tokenizer,
                },
            )
            .context("attach a Discord BM25 cover")
    };
    Ok(Covers {
        word: attach(Bm25Tokenizer::Word)?,
        trigram: attach(Bm25Tokenizer::Trigram)?,
    })
}

/// Which covers an observation reads: meaning search reads none, ranked and
/// universal search read only word, literal search reads only trigram.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Need {
    Facts,
    Word,
    Trigram,
}

struct Observation {
    collection: Collection<SimpleArchive>,
    facts: FactArchive,
    reader: Reader,
    word: Option<WordView>,
    trigram: Option<TrigramView>,
    notes: Vec<String>,
}

fn observe(storage: &crate::storage::Storage, need: Need) -> Result<Observation> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let store = writer.store();
        let collection =
            storage.open_collection_read_as(store, DEFAULT_SCOPE_ID, &node, runtime)?;
        let (_, rank9) = crate::storage::attach_fact_indexes(store, collection)?;
        let attached = (need != Need::Facts)
            .then(|| attach_covers(store, collection))
            .transpose()?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let mut notes = Vec::new();
        let facts = crate::storage::acquire_facts_noted(&reader, rank9, "Discord", &mut notes)
            .context("read Discord facts")?;
        let mut cover = |target| -> Result<_> {
            let attached = reader
                .attached_acquiring(target)
                .context("attach a Discord search cover")?;
            notes.extend(crate::storage::unread_foundations_note(
                "the Discord search index",
                attached.residual(),
            ));
            Ok(attached)
        };
        let (mut word, mut trigram) = (None, None);
        if let Some(covers) = attached {
            if need == Need::Word {
                word = Some(cover(covers.word)?.view::<WordView>()?);
            }
            if need == Need::Trigram {
                trigram = Some(cover(covers.trigram)?.view::<TrigramView>()?);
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

#[derive(Clone, Debug, PartialEq, Eq)]
struct LiveEntry {
    anchor: Id,
    variant_index: usize,
    channel: String,
    message: String,
    author: String,
    created_at: Inline<NsTAIInterval>,
    created_at_key: i128,
    content_handle: TextHandle,
}

fn read_text(reader: &Reader, handle: TextHandle, what: &str) -> Result<String> {
    let view: View<str> = reader
        .get(handle)
        .with_context(|| format!("read {what} {}", hex::encode(handle.raw)))?;
    Ok(view.as_ref().to_owned())
}

fn message_label(facts: &FactArchive, reader: &Reader, anchor: Id) -> String {
    let mut ids: BTreeSet<String> = BTreeSet::new();
    for handle in find!(
        h: TextHandle,
        pattern!(facts, [{ anchor @ discord::message_id: ?h }])
    ) {
        if let Ok(id) = read_text(reader, handle, "Discord message id") {
            ids.insert(id);
        }
    }
    if ids.is_empty() {
        format!("{anchor:x}")
    } else {
        ids.into_iter().collect::<Vec<_>>().join("/")
    }
}

/// Collect every maximal live Discord message version (optionally scoped to
/// one external channel snowflake), excluding empty voice presence notices.
fn live_entries(
    facts: &FactArchive,
    reader: &Reader,
    channel_id: Option<&str>,
) -> Result<Vec<LiveEntry>> {
    let allowed_channels: Option<BTreeSet<Id>> = match channel_id {
        Some(raw) => {
            validate_snowflake(raw).context("invalid Discord channel id")?;
            let handle: TextHandle = raw.to_owned().to_blob().get_handle();
            let found: BTreeSet<Id> = find!(
                ch: Id,
                pattern!(facts, [{ ?ch @ discord::channel_id: handle }])
            )
            .collect();
            Some(found)
        }
        None => None,
    };

    let selected = select_messages(facts, None, None)?;
    if selected.is_empty() {
        return Ok(Vec::new());
    }
    let channels = channel_labels(facts, reader)?;
    let authors = user_labels(facts, reader)?;

    let mut entries = Vec::new();
    for version in selected {
        if version.presence.is_some() {
            continue;
        }
        if let Some(allowed) = &allowed_channels {
            if !allowed.contains(&version.channel) {
                continue;
            }
        }
        let channel = channels
            .get(&version.channel)
            .cloned()
            .unwrap_or_else(|| format!("{:x}", version.channel));
        let author = authors
            .get(&version.author)
            .cloned()
            .unwrap_or_else(|| format!("{:x}", version.author));
        let message = message_label(facts, reader, version.anchor);
        entries.push(LiveEntry {
            anchor: version.anchor,
            variant_index: version.variant_index,
            channel,
            message,
            author,
            created_at: version.created_at,
            created_at_key: interval_key(version.created_at),
            content_handle: version.content,
        });
    }
    Ok(entries)
}

fn build_hit(reader: &Reader, entry: &LiveEntry, score: Option<f32>) -> Result<SearchHit> {
    let content = read_text(reader, entry.content_handle, "Discord message content")?;
    Ok(SearchHit {
        open: crate::search::OpenTarget::Discord {
            channel_id: entry.channel.clone(),
            message_id: entry.message.clone(),
        },
        channel: entry.channel.clone(),
        message: entry.message.clone(),
        author: entry.author.clone(),
        created_at: format_interval(entry.created_at),
        content,
        score,
    })
}

fn ranked(
    observation: &Observation,
    channel_id: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<(Vec<SearchHit>, usize)> {
    let terms = hash_tokens(query);
    let entries = live_entries(&observation.facts, &observation.reader, channel_id)?;
    let mut by_content: BTreeMap<TextHandle, Vec<usize>> = BTreeMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        by_content
            .entry(entry.content_handle)
            .or_default()
            .push(idx);
    }
    let word = observation
        .word
        .as_ref()
        .expect("ranked search observes word cover");
    let bm25 = word.query().context("prepare a Discord BM25 query")?;
    let mut best: BTreeMap<usize, f32> = BTreeMap::new();
    for (handle, score) in bm25
        .query_multi(&terms)
        .context("score a Discord BM25 query")?
    {
        if let Some(indices) = by_content.get(&handle) {
            for &idx in indices {
                let slot = best.entry(idx).or_insert(f32::NEG_INFINITY);
                *slot = slot.max(score);
            }
        }
    }
    let mut ranked: Vec<(usize, f32)> = best.into_iter().collect();
    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| {
                entries[b.0]
                    .created_at_key
                    .cmp(&entries[a.0].created_at_key)
            })
            .then_with(|| entries[a.0].anchor.cmp(&entries[b.0].anchor))
            .then_with(|| entries[a.0].variant_index.cmp(&entries[b.0].variant_index))
    });
    let total = ranked.len();
    if limit > 0 {
        ranked.truncate(limit);
    }
    let hits = ranked
        .into_iter()
        .map(|(idx, score)| build_hit(&observation.reader, &entries[idx], Some(score)))
        .collect::<Result<Vec<_>>>()?;
    Ok((hits, total))
}

fn literal(
    observation: &Observation,
    channel_id: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<(Vec<SearchHit>, usize)> {
    let needle = query.to_lowercase();
    let grams = ngram_tokens(query, 3);
    let entries = live_entries(&observation.facts, &observation.reader, channel_id)?;
    let mut by_content: BTreeMap<TextHandle, Vec<usize>> = BTreeMap::new();
    for (idx, entry) in entries.iter().enumerate() {
        by_content
            .entry(entry.content_handle)
            .or_default()
            .push(idx);
    }
    let trigram = observation
        .trigram
        .as_ref()
        .expect("literal search observes trigram cover");
    let trigram_query = trigram.query().context("prepare a Discord trigram query")?;
    let candidates: BTreeSet<TextHandle> = match trigram_query
        .docs_with_all(&grams)
        .context("read the Discord trigram postings")?
    {
        Some(found) => found
            .into_iter()
            .filter(|h| by_content.contains_key(h))
            .collect(),
        None => by_content.keys().copied().collect(),
    };

    let mut matched: Vec<usize> = Vec::new();
    for handle in candidates {
        let body = read_text(&observation.reader, handle, "candidate Discord message")?;
        if body.to_lowercase().contains(&needle) {
            if let Some(indices) = by_content.get(&handle) {
                matched.extend(indices.iter().copied());
            }
        }
    }
    matched.sort_by(|&a, &b| {
        entries[b]
            .created_at_key
            .cmp(&entries[a].created_at_key)
            .then_with(|| entries[a].anchor.cmp(&entries[b].anchor))
            .then_with(|| entries[a].variant_index.cmp(&entries[b].variant_index))
    });
    matched.dedup();
    let total = matched.len();
    if limit > 0 {
        matched.truncate(limit);
    }
    let hits = matched
        .into_iter()
        .map(|idx| build_hit(&observation.reader, &entries[idx], None))
        .collect::<Result<Vec<_>>>()?;
    Ok((hits, total))
}

/// Search live Discord messages: ranked BM25 words, or with `literal_match`
/// case-insensitive substring matching backed by trigram covers.
pub fn search(
    storage: &crate::storage::Storage,
    channel_id: Option<&str>,
    query: &str,
    literal_match: bool,
    limit: usize,
) -> Result<Noted<Vec<SearchHit>>> {
    anyhow::ensure!(!query.trim().is_empty(), "discord search requires a query");
    if let Some(raw) = channel_id {
        validate_snowflake(raw).context("invalid Discord channel id")?;
    }
    let observation = observe(
        storage,
        if literal_match {
            Need::Trigram
        } else {
            Need::Word
        },
    )?;
    let (value, total) = if literal_match {
        literal(&observation, channel_id, query, limit)?
    } else {
        ranked(&observation, channel_id, query, limit)?
    };
    let mut notes = observation.notes;
    if limit > 0 && total > limit {
        let order = if literal_match { "newest" } else { "top" };
        notes.push(format!(
            "showing {order} {limit} of {total} matching Discord message version(s); pass a larger limit or limit=0 for all"
        ));
    }
    Ok(Noted { value, notes })
}

/// Ranked BM25 word search as one source of universal `search`. Reports the
/// source unavailable whenever any Discord foundation is unindexed or away.
pub fn search_hits(
    storage: &crate::storage::Storage,
    query: &str,
) -> Result<crate::search::SourceRead<SearchHit>> {
    anyhow::ensure!(!query.trim().is_empty(), "discord search requires a query");
    let observation = observe(storage, Need::Word)?;
    anyhow::ensure!(
        observation.notes.is_empty(),
        "the Discord search is incomplete: {}",
        observation.notes.join("; ")
    );
    Ok(crate::search::SourceRead {
        collection: observation.collection.handle(),
        hits: ranked(&observation, None, query, 0)?.0,
    })
}

/// Register the two Discord BM25 covers (word and trigram over
/// `archive::content`) and bring them up to date over what the pile holds;
/// later Discord commits keep them current via `ensure_downstream`. Returns
/// `[word_docs, trigram_docs]`.
pub fn index(storage: &crate::storage::Storage) -> Result<[usize; 2]> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let collection =
            storage.open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
        writer.preflight_write(collection, runtime)?;
        let covers = attach_covers(writer.store(), collection)?;
        for target in covers.all() {
            writer
                .maintain_attached(target, runtime)
                .context("maintain a Discord BM25 cover")?;
        }
        let snapshot = writer.store().snapshot()?;
        let reader = AcquiringReader::new(snapshot, runtime.clone());
        let word_view = reader.attached_acquiring(covers.word)?.view::<WordView>()?;
        let trigram_view = reader
            .attached_acquiring(covers.trigram)?
            .view::<TrigramView>()?;
        let word_docs = word_view.segments().iter().map(|i| i.doc_count()).sum();
        let trigram_docs = trigram_view.segments().iter().map(|i| i.doc_count()).sum();
        Ok([word_docs, trigram_docs])
    })
}

/// Live Discord messages ranked by WeMM cosine to `text`. Scores only derived
/// rows that exist; notes report any uncovered foundations.
#[cfg(feature = "wemm")]
pub fn similar(
    storage: &crate::storage::Storage,
    scorer: crate::wemm::Scorer<'_>,
    channel_id: Option<&str>,
    text: &str,
    limit: usize,
) -> Result<Noted<Vec<SearchHit>>> {
    if let Some(raw) = channel_id {
        validate_snowflake(raw).context("invalid Discord channel id")?;
    }
    let observation = observe(storage, Need::Facts)?;
    let scores = storage.with_authored(|writer, runtime| {
        scorer.cosines(
            writer.store(),
            observation.collection,
            &text_attributes(),
            runtime,
            crate::wemm::Query::Text(text),
        )
    })?;
    scores.require_rows("Discord")?;
    let entries = live_entries(&observation.facts, &observation.reader, channel_id)?;
    let mut ranked: Vec<(usize, f64)> = entries
        .iter()
        .enumerate()
        .filter_map(|(idx, entry)| {
            scores
                .cosines
                .cosine(&entry.content_handle)
                .map(|cosine| (idx, cosine))
        })
        .collect();
    ranked.sort_by(|a, b| {
        b.1.total_cmp(&a.1)
            .then_with(|| {
                entries[b.0]
                    .created_at_key
                    .cmp(&entries[a.0].created_at_key)
            })
            .then_with(|| entries[a.0].anchor.cmp(&entries[b.0].anchor))
            .then_with(|| entries[a.0].variant_index.cmp(&entries[b.0].variant_index))
    });
    let total = ranked.len();
    if limit > 0 {
        ranked.truncate(limit);
    }
    let mut notes = observation.notes.clone();
    if limit > 0 && total > limit {
        notes.push(format!(
            "showing top {limit} of {total} similar Discord message version(s); pass a larger limit or limit=0 for all"
        ));
    }
    notes.extend(scores.partial_note("Discord"));
    Ok(Noted {
        value: ranked
            .into_iter()
            .map(|(idx, cosine)| build_hit(&observation.reader, &entries[idx], Some(cosine as f32)))
            .collect::<Result<_>>()?,
        notes,
    })
}

/// Derive missing WeMM rows for Discord message bodies (`archive::content`),
/// with a model already bound (`faculties maintain`).
#[cfg(feature = "wemm")]
pub fn derive_wemm(
    storage: &crate::storage::Storage,
    session: &crate::wemm::Session,
) -> Result<crate::wemm::Derived> {
    session.derive_scope(storage, DEFAULT_SCOPE_ID, &text_attributes())
}
