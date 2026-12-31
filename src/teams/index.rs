//! Teams' search indexes, over live `Present` message observations'
//! `archive::content` texts.
//!
//! A document is one UTF-8 message body blob keyed by its `Handle<UTF8String>`.
//! Which messages hold a text — and whether they are still live after edits or
//! deletions — is never baked into any index: a reader joins each scored handle
//! strictly against the currently live `Present` frontier from
//! [`crate::teams::current_message_states`] over the same frozen observation.
//! Deleted messages and superseded pre-edit bodies therefore never appear as
//! hits. Attachments live as Files entities and are indexed by Files.
//!
//! Lexically there are two attached covers, each the generic
//! [`TextAttributeToBm25`] mapping over `archive::content`: word tokens for
//! ranked search and character trigrams for `--literal` case-insensitive
//! substring search (selecting a superset of candidates confirmed by reading
//! each body, with an unfiltered scan when the query carries no 3-character
//! alphanumeric run).
//!
//! Every Teams commit already ensures the collection's attached views, so once
//! [`index`] registers the covers they stay current as new messages arrive.
//! Semantically, one WeMM index is derived from `archive::content`, maintained
//! by `faculties maintain` alongside Memory, Knowledge, Files, and Mail.

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{Context, Result};
use serde::Serialize;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::collection::{Collection, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;
use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace_search::tokens::{hash_tokens, ngram_tokens, NgramHash, WordHash};

use super::operations::{format_interval, message_content_with_forwards, source_id_for_tenant};
use super::{current_message_states, source_ids, MessageVersion, TextHandle};
use crate::schemas::archive::archive;
use crate::schemas::teams::{teams, DEFAULT_SCOPE_ID};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, FacultyStore, Noted};

type Reader = AcquiringReader<FacultySnapshot>;
type WordView = PortableBM25View<Handle<UTF8String>, WordHash>;
type TrigramView = PortableBM25View<Handle<UTF8String>, NgramHash>;

/// The attribute every Teams search indexes: message observation content.
pub fn text_attributes() -> [Id; 1] {
    [archive::content.id()]
}

/// One reading of a Teams search: its chat, message id, author, timestamp,
/// body, optional relevance score, and native open target.
#[derive(Clone, Debug, Serialize)]
pub struct SearchHit {
    pub chat: String,
    pub message: String,
    pub author: String,
    pub created_at: Option<String>,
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
            .context("attach a Teams BM25 cover")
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
        let facts = crate::storage::acquire_facts_noted(&reader, rank9, "Teams", &mut notes)
            .context("read Teams facts")?;
        let mut cover = |target| -> Result<_> {
            let attached = reader
                .attached_acquiring(target)
                .context("attach a Teams search cover")?;
            notes.extend(crate::storage::unread_foundations_note(
                "the Teams search index",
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
    message_entity: Id,
    chat: String,
    message: String,
    author: String,
    created_at: Option<Inline<NsTAIInterval>>,
    created_at_key: i128,
    content_handle: TextHandle,
    raw_handle: Option<TextHandle>,
}

fn read_text(reader: &Reader, handle: TextHandle, what: &str) -> Result<String> {
    let view: View<str> = reader
        .get(handle)
        .with_context(|| format!("read {what} {}", hex::encode(handle.raw)))?;
    Ok(view.as_ref().to_owned())
}

fn interval_key(interval: Inline<NsTAIInterval>) -> i128 {
    let (lower, _): (hifitime::Epoch, hifitime::Epoch) = interval.try_from_inline().unwrap();
    lower.to_tai_duration().total_nanoseconds()
}

/// Collect every currently live `Present` Teams message observation in the
/// selected tenant (or across every resident source when `tenant` is `None`),
/// deduplicated per semantic version so etag-only repeats produce one hit.
fn live_entries(
    facts: &FactArchive,
    reader: &Reader,
    tenant: Option<&str>,
) -> Result<Vec<LiveEntry>> {
    let sources: BTreeSet<Id> = match tenant {
        Some(tenant) => BTreeSet::from([source_id_for_tenant(tenant)?]),
        None => source_ids(facts),
    };
    let mut entries = Vec::new();
    for source_id in sources {
        let mut chat_external: BTreeMap<Id, String> = BTreeMap::new();
        for (chat_id, handle) in find!(
            (chat_id: Id, handle: TextHandle),
            pattern!(facts, [{
                ?chat_id @
                metadata::tag: teams::kind_chat,
                teams::source: source_id,
                teams::chat_id: ?handle,
            }])
        ) {
            chat_external
                .entry(chat_id)
                .or_insert_with(|| read_text(reader, handle, "Teams chat id").unwrap_or_default());
        }

        let mut msg_meta: BTreeMap<Id, (Id, String)> = BTreeMap::new();
        for (msg_id, chat_id, handle) in find!(
            (msg_id: Id, chat_id: Id, handle: TextHandle),
            pattern!(facts, [
                {
                    ?msg_id @
                    metadata::tag: archive::kind_message,
                    teams::chat: ?chat_id,
                    teams::message_id: ?handle,
                },
                {
                    ?chat_id @
                    metadata::tag: teams::kind_chat,
                    teams::source: source_id,
                }
            ])
        ) {
            msg_meta.entry(msg_id).or_insert_with(|| {
                let ext = read_text(reader, handle, "Teams message id")
                    .unwrap_or_else(|_| format!("{msg_id:x}"));
                (chat_id, ext)
            });
        }

        for (message_entity, versions) in current_message_states(facts, source_id) {
            let Some((chat_id, message_ext)) = msg_meta.get(&message_entity) else {
                continue;
            };
            let chat_ext = chat_external
                .get(chat_id)
                .cloned()
                .unwrap_or_else(|| format!("{chat_id:x}"));

            let mut seen_versions: Vec<(TextHandle, String, Option<Inline<NsTAIInterval>>)> =
                Vec::new();
            for version in versions {
                let MessageVersion::Present(obs_id) = version else {
                    continue;
                };
                let Some(content_handle) = find!(
                    c: TextHandle,
                    pattern!(facts, [{ obs_id @ archive::content: ?c }])
                )
                .min() else {
                    continue;
                };
                let created_at = find!(
                    t: Inline<NsTAIInterval>,
                    pattern!(facts, [{ obs_id @ metadata::created_at: ?t }])
                )
                .min_by_key(|t| (interval_key(*t), *t));
                let modified_at = find!(
                    t: Inline<NsTAIInterval>,
                    pattern!(facts, [{ obs_id @ teams::modified_at: ?t }])
                )
                .min_by_key(|t| (interval_key(*t), *t));
                let created = created_at.or(modified_at);
                let created_at_key = created.map_or(0, interval_key);
                let mut names: Vec<String> = find!(
                    n: TextHandle,
                    pattern!(facts, [{ obs_id @ teams::author_name: ?n }])
                )
                .filter_map(|h| read_text(reader, h, "Teams author display name").ok())
                .collect();
                names.sort();
                names.dedup();
                let author = if names.is_empty() {
                    "unknown".to_owned()
                } else {
                    names.join(" / ")
                };
                let key = (content_handle, author.clone(), created);
                if seen_versions.contains(&key) {
                    continue;
                }
                seen_versions.push(key);
                let raw_handle = find!(
                    r: TextHandle,
                    pattern!(facts, [{ obs_id @ teams::message_raw: ?r }])
                )
                .min();
                entries.push(LiveEntry {
                    message_entity,
                    chat: chat_ext.clone(),
                    message: message_ext.clone(),
                    author,
                    created_at: created,
                    created_at_key,
                    content_handle,
                    raw_handle,
                });
            }
        }
    }
    Ok(entries)
}

fn build_hit(reader: &Reader, entry: &LiveEntry, score: Option<f32>) -> Result<SearchHit> {
    let body = read_text(reader, entry.content_handle, "Teams message content")?;
    let raw = entry
        .raw_handle
        .and_then(|h| read_text(reader, h, "Teams raw message").ok());
    let content = message_content_with_forwards(&body, raw.as_deref());
    Ok(SearchHit {
        open: crate::search::OpenTarget::Teams {
            chat_id: entry.chat.clone(),
            message_id: entry.message.clone(),
        },
        chat: entry.chat.clone(),
        message: entry.message.clone(),
        author: entry.author.clone(),
        created_at: entry.created_at.map(format_interval),
        content,
        score,
    })
}

fn ranked(
    observation: &Observation,
    tenant: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<(Vec<SearchHit>, usize)> {
    let terms = hash_tokens(query);
    let entries = live_entries(&observation.facts, &observation.reader, tenant)?;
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
    let bm25 = word.query().context("prepare a Teams BM25 query")?;
    let mut best: BTreeMap<usize, f32> = BTreeMap::new();
    for (handle, score) in bm25
        .query_multi(&terms)
        .context("score a Teams BM25 query")?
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
            .then_with(|| {
                entries[a.0]
                    .message_entity
                    .cmp(&entries[b.0].message_entity)
            })
            .then_with(|| {
                entries[a.0]
                    .content_handle
                    .cmp(&entries[b.0].content_handle)
            })
            .then_with(|| entries[a.0].author.cmp(&entries[b.0].author))
            .then_with(|| entries[a.0].created_at.cmp(&entries[b.0].created_at))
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
    tenant: Option<&str>,
    query: &str,
    limit: usize,
) -> Result<(Vec<SearchHit>, usize)> {
    let needle = query.to_lowercase();
    let grams = ngram_tokens(query, 3);
    let entries = live_entries(&observation.facts, &observation.reader, tenant)?;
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
    let trigram_query = trigram.query().context("prepare a Teams trigram query")?;
    let candidates: BTreeSet<TextHandle> = match trigram_query
        .docs_with_all(&grams)
        .context("read the Teams trigram postings")?
    {
        Some(found) => found
            .into_iter()
            .filter(|h| by_content.contains_key(h))
            .collect(),
        None => by_content.keys().copied().collect(),
    };

    let mut matched: Vec<usize> = Vec::new();
    for handle in candidates {
        let body = read_text(&observation.reader, handle, "candidate Teams message")?;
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
            .then_with(|| entries[a].message_entity.cmp(&entries[b].message_entity))
            .then_with(|| entries[a].content_handle.cmp(&entries[b].content_handle))
            .then_with(|| entries[a].author.cmp(&entries[b].author))
            .then_with(|| entries[a].created_at.cmp(&entries[b].created_at))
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

/// Search live Teams messages: ranked BM25 words, or with `literal_match`
/// case-insensitive substring matching backed by trigram covers.
pub fn search(
    storage: &crate::storage::Storage,
    tenant: Option<&str>,
    query: &str,
    literal_match: bool,
    limit: usize,
) -> Result<Noted<Vec<SearchHit>>> {
    anyhow::ensure!(!query.trim().is_empty(), "teams search requires a query");
    let observation = observe(
        storage,
        if literal_match {
            Need::Trigram
        } else {
            Need::Word
        },
    )?;
    let (value, total) = if literal_match {
        literal(&observation, tenant, query, limit)?
    } else {
        ranked(&observation, tenant, query, limit)?
    };
    let mut notes = observation.notes;
    if limit > 0 && total > limit {
        let order = if literal_match { "newest" } else { "top" };
        notes.push(format!(
            "showing {order} {limit} of {total} matching Teams message version(s); pass a larger limit or limit=0 for all"
        ));
    }
    Ok(Noted { value, notes })
}

/// Ranked BM25 word search as one source of universal `search`. Reports the
/// source unavailable whenever any Teams foundation is unindexed or away.
pub fn search_hits(
    storage: &crate::storage::Storage,
    query: &str,
) -> Result<crate::search::SourceRead<SearchHit>> {
    anyhow::ensure!(!query.trim().is_empty(), "teams search requires a query");
    let observation = observe(storage, Need::Word)?;
    anyhow::ensure!(
        observation.notes.is_empty(),
        "the Teams search is incomplete: {}",
        observation.notes.join("; ")
    );
    Ok(crate::search::SourceRead {
        collection: observation.collection.handle(),
        hits: ranked(&observation, None, query, 0)?.0,
    })
}

/// Register the two Teams BM25 covers (word and trigram over `archive::content`)
/// and bring them up to date over what the pile holds; later Teams commits keep
/// them current via `ensure_downstream`. Returns `[word_docs, trigram_docs]`.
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
                .context("maintain a Teams BM25 cover")?;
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

/// Live Teams messages ranked by WeMM cosine to `text`. Scores only derived
/// rows that exist; notes report any uncovered foundations.
#[cfg(feature = "wemm")]
pub fn similar(
    storage: &crate::storage::Storage,
    scorer: crate::wemm::Scorer<'_>,
    tenant: Option<&str>,
    text: &str,
    limit: usize,
) -> Result<Noted<Vec<SearchHit>>> {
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
    scores.require_rows("Teams")?;
    let entries = live_entries(&observation.facts, &observation.reader, tenant)?;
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
            .then_with(|| {
                entries[a.0]
                    .message_entity
                    .cmp(&entries[b.0].message_entity)
            })
            .then_with(|| {
                entries[a.0]
                    .content_handle
                    .cmp(&entries[b.0].content_handle)
            })
            .then_with(|| entries[a.0].author.cmp(&entries[b.0].author))
            .then_with(|| entries[a.0].created_at.cmp(&entries[b.0].created_at))
    });
    let total = ranked.len();
    if limit > 0 {
        ranked.truncate(limit);
    }
    let mut notes = observation.notes.clone();
    if limit > 0 && total > limit {
        notes.push(format!(
            "showing top {limit} of {total} similar Teams message version(s); pass a larger limit or limit=0 for all"
        ));
    }
    notes.extend(scores.partial_note("Teams"));
    Ok(Noted {
        value: ranked
            .into_iter()
            .map(|(idx, cosine)| build_hit(&observation.reader, &entries[idx], Some(cosine as f32)))
            .collect::<Result<_>>()?,
        notes,
    })
}

/// Derive missing WeMM rows for Teams message bodies (`archive::content`), with
/// a model already bound (`faculties maintain`).
#[cfg(feature = "wemm")]
pub fn derive_wemm(
    storage: &crate::storage::Storage,
    session: &crate::wemm::Session,
) -> Result<crate::wemm::Derived> {
    session.derive_scope(storage, DEFAULT_SCOPE_ID, &text_attributes())
}
