//! Feed: outside feeds observed into their own collection.
//!
//! The schema module ([`crate::schemas::feed`]) states the identity model:
//! item anchors over `{source, external id, number}`, intrinsic versions,
//! per-fetch sightings, coverage receipts and cutoffs. This module builds
//! those fragments, keeps the coverage algebra over explicit integer
//! intervals, and runs the store operations the CLI asks for. Adapters (only
//! [`hn`] so far) turn a source's payload into a [`MappedItem`] and know
//! nothing about piles.
//!
//! Which part is Rust and which is rule-driven (Astra, 2 Dec 2026): today
//! everything is Rust. The fetch, the JSON parse and the HN mapping live in
//! [`hn`]; this module's fragment builders are source-independent. The raw
//! JSON a sighting keeps is the input an Avalanche rule over a parsed JSON
//! tree (triblespace-core `import::json`, `reactive`) would read to replace
//! [`hn::parse_item`]'s mapping half; a version names the mapping that
//! produced it ([`feed::mapping`]), so the two can stand side by side.
//!
//! What the pile can and cannot say (Astra's review, 2 Dec 2026):
//!
//! - Deleted and dead items are versions like any other. HN answers a
//!   deleted item with most fields gone and `deleted: true`, a dead one with
//!   `dead: true`; each is a new version tagged [`KIND_DELETED`] or
//!   [`KIND_DEAD`] beside the versions seen before. Nothing is retracted.
//! - A null answer leaves no durable null sighting. An id answered `null` is
//!   covered by a receipt and has no anchor; that is all a null is. If the
//!   item later appears (a refetch), the id then has a version and coverage
//!   counts it as an item: the pile no longer shows that it was once null.
//! - `updates.json` lists only recently changed items, at the moment it is
//!   read. Edits between two tails that it no longer lists, and several edits
//!   between two refetches, are never seen. Versions are what the pile saw,
//!   not a complete edit history.
//! - Coverage receipts name answered ids only. A failed request leaves its id
//!   unanswered, so the next backfill or tail asks it again; the tail asks
//!   every unanswered id above the oldest cutoff, so a cutoff records what
//!   maxitem said and never claims anything was fetched.
//!
//! Reads follow the code faculty's discipline: every relation is one
//! `find!` over the facts of one frozen observation, ids are opaque and
//! never rebuilt to look something up, and nothing read outlives the command.

pub mod cli;
pub mod hn;
pub mod mcp;

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{anyhow, bail, Context, Result};
use hifitime::Epoch;
use triblespace::core::blob::encodings::succinctarchive::Rank9AcceleratedSuccinctArchiveBlob;
use triblespace::core::collection::{
    AttachedSnapshot, Collection, CollectionSnapshotExt, CollectionStoreExt, Support,
};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::blobencodings::{RawBytes, SimpleArchive, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval, U256BE};
use triblespace::prelude::*;
use triblespace_search::portable_bm25::{PortableBM25Blob, PortableBM25View};
use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
use triblespace_search::tokens::{hash_tokens, WordHash};

use crate::schemas::archive::archive;
use crate::schemas::feed::{
    feed, DEFAULT_SCOPE_ID, KIND_COVERAGE, KIND_CUTOFF, KIND_DEAD, KIND_DELETED, KIND_SIGHTING,
    KIND_VERSION, MAPPING_HN_ITEM_V1, MAPPING_HN_ITEM_V1_LAW, MAPPING_HN_ITEM_V1_NAME,
    SOURCE_HACKER_NEWS,
};
use crate::storage::{AcquiringReader, FactArchive, FacultySnapshot, FacultyStore, Storage};

pub type TextHandle = Inline<Handle<UTF8String>>;
type Reader = AcquiringReader<FacultySnapshot>;
type Observed = AttachedSnapshot<Reader, Rank9AcceleratedSuccinctArchiveBlob>;
type FeedBM25View = PortableBM25View<Handle<UTF8String>, WordHash>;

/// What an adapter read one item as: the source's own words, no volatile
/// counters. Equal items make equal versions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MappedItem {
    pub external_id: String,
    pub item_type: Option<String>,
    pub author: Option<String>,
    pub created_unix: Option<i64>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub content: Option<String>,
    /// The parent's external id (the entry boundary the item sits under).
    pub parent: Option<String>,
    /// A poll's option ids, as external ids.
    pub parts: Vec<String>,
    pub deleted: bool,
    pub dead: bool,
}

/// A source this build has an adapter for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Source {
    pub id: Id,
    pub label: &'static str,
    pub name: &'static str,
    pub mapping: Id,
}

pub const HACKER_NEWS: Source = Source {
    id: SOURCE_HACKER_NEWS,
    label: "hn",
    name: "Hacker News",
    mapping: MAPPING_HN_ITEM_V1,
};

pub fn source_by_label(label: &str) -> Result<Source> {
    match label {
        "hn" => Ok(HACKER_NEWS),
        other => bail!("no feed source {other:?}; this build knows: hn"),
    }
}

// ── fragments ───────────────────────────────────────────────────────────

/// The source entity and the mapping law, so a reader holding the pile can
/// learn what a version's mapping id means without this code.
pub fn law_fragment(source: Source) -> Fragment {
    let mut fragment = Fragment::empty();
    let name = fragment.put::<UTF8String, _>(source.name.to_owned());
    fragment += entity! { ExclusiveId::force_ref(&source.id) @ metadata::name: name };
    if source.mapping == MAPPING_HN_ITEM_V1 {
        let law = fragment.put::<UTF8String, _>(MAPPING_HN_ITEM_V1_LAW.to_owned());
        let name = fragment.put::<UTF8String, _>(MAPPING_HN_ITEM_V1_NAME.to_owned());
        fragment += entity! { ExclusiveId::force_ref(&MAPPING_HN_ITEM_V1) @
            metadata::name: name,
            metadata::description: law,
        };
    }
    fragment
}

/// An item anchor: `{source, number}` when the source's id is a canonical
/// decimal (a numbered source like HN), else `{source, external id}`. A
/// number is an inline value; a short text would be a blob of its own, and a
/// pile record costs at least 512 bytes (measured 2 Dec 2026: about 850 bytes
/// per HN item went to id strings).
pub fn item_anchor(source: Id, external_id: &str) -> Fragment {
    match canonical_number(external_id) {
        Some(number) => entity! { _ @
            feed::source: source,
            feed::number: number,
        },
        None => entity! { _ @
            feed::source: source,
            feed::external_id: external_id.to_owned(),
        },
    }
}

/// A user anchor: `{source, handle}`.
pub fn user_anchor(source: Id, handle: &str) -> Fragment {
    entity! { _ @
        feed::source: source,
        feed::user_handle: handle.to_owned(),
    }
}

fn canonical_number(text: &str) -> Option<u64> {
    let value: u64 = text.parse().ok()?;
    (value.to_string() == text).then_some(value)
}

fn root(fragment: &Fragment) -> Id {
    fragment
        .root()
        .expect("an entity fragment has one intrinsic root")
}

/// One item's version, with every anchor it names. Returns the fragment and
/// the version's id (for the sighting that saw it).
pub fn version_fragment(source: Source, item: &MappedItem) -> Result<(Fragment, Id)> {
    let mut fragment = Fragment::empty();
    let anchor = item_anchor(source.id, &item.external_id);
    let anchor_id = root(&anchor);
    fragment += anchor;
    let author = item.author.as_deref().map(|handle| {
        let user = user_anchor(source.id, handle);
        let id = root(&user);
        fragment += user;
        id
    });
    let parent = item.parent.as_deref().map(|external| {
        let parent = item_anchor(source.id, external);
        let id = root(&parent);
        fragment += parent;
        id
    });
    let mut parts = Vec::new();
    for external in &item.parts {
        let part = item_anchor(source.id, external);
        parts.push(root(&part));
        fragment += part;
    }
    let created = item
        .created_unix
        .map(|seconds| crate::clock::point(Epoch::from_unix_seconds(seconds as f64)))
        .transpose()?;
    let mut tags = vec![KIND_VERSION];
    if item.deleted {
        tags.push(KIND_DELETED);
    }
    if item.dead {
        tags.push(KIND_DEAD);
    }
    let version = entity! { _ @
        metadata::tag*: tags,
        feed::item: anchor_id,
        feed::mapping: source.mapping,
        feed::item_type?: item.item_type.clone(),
        archive::author?: author,
        metadata::created_at?: created,
        feed::title?: item.title.clone(),
        feed::url?: item.url.clone(),
        archive::content?: item.content.clone(),
        feed::parent?: parent,
        feed::part*: parts,
    };
    let version_id = root(&version);
    fragment += version;
    Ok((fragment, version_id))
}

/// One fetch of one item: when, which version, the volatile counters, and
/// the raw payload when kept.
pub fn sighting_fragment(
    version: Id,
    observed_at: Inline<NsTAIInterval>,
    score: Option<u64>,
    descendants: Option<u64>,
    raw: Option<Vec<u8>>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    let raw = raw.map(|raw| fragment.put::<RawBytes, _>(raw));
    fragment += entity! { _ @
        metadata::tag: KIND_SIGHTING,
        feed::version: version,
        feed::observed_at: observed_at,
        feed::score?: score,
        feed::descendants?: descendants,
        feed::raw_json?: raw,
    };
    fragment
}

/// A coverage receipt: every id in `(after_exclusive, through_inclusive]`
/// was answered.
pub fn coverage_fragment(
    source: Id,
    after_exclusive: u64,
    through_inclusive: u64,
    observed_at: Inline<NsTAIInterval>,
) -> Result<Fragment> {
    if through_inclusive <= after_exclusive {
        bail!("coverage interval ({after_exclusive}, {through_inclusive}] is empty");
    }
    Ok(entity! { _ @
        metadata::tag: KIND_COVERAGE,
        feed::covers: source,
        feed::after_exclusive: after_exclusive,
        feed::through_inclusive: through_inclusive,
        feed::observed_at: observed_at,
    })
}

/// A cutoff: the source's highest id as observed.
pub fn cutoff_fragment(source: Id, max_id: u64, observed_at: Inline<NsTAIInterval>) -> Fragment {
    entity! { _ @
        metadata::tag: KIND_CUTOFF,
        feed::covers: source,
        feed::max_id: max_id,
        feed::observed_at: observed_at,
    }
}

// ── coverage algebra ────────────────────────────────────────────────────

/// Disjoint, sorted, merged inclusive ranges `[lo, hi]`.
pub type Ranges = Vec<(u64, u64)>;

/// Merge `(after_exclusive, through_inclusive]` intervals into inclusive
/// ranges; adjacent ranges join.
pub fn merge_intervals(intervals: impl IntoIterator<Item = (u64, u64)>) -> Ranges {
    let mut ranges: Vec<(u64, u64)> = intervals
        .into_iter()
        .filter(|(after, through)| through > after)
        .map(|(after, through)| (after + 1, through))
        .collect();
    ranges.sort_unstable();
    let mut merged: Ranges = Vec::new();
    for (lo, hi) in ranges {
        match merged.last_mut() {
            Some(last) if lo <= last.1.saturating_add(1) => last.1 = last.1.max(hi),
            _ => merged.push((lo, hi)),
        }
    }
    merged
}

/// The parts of `[lo, hi]` no range covers.
pub fn gaps(covered: &Ranges, lo: u64, hi: u64) -> Ranges {
    let mut out = Vec::new();
    if hi < lo {
        return out;
    }
    let mut next = lo;
    for &(a, b) in covered {
        if b < next {
            continue;
        }
        if a > hi {
            break;
        }
        if a > next {
            out.push((next, a - 1));
        }
        next = b.saturating_add(1);
        if next > hi || b == u64::MAX {
            return out;
        }
    }
    if next <= hi {
        out.push((next, hi));
    }
    out
}

/// How many ids of `[lo, hi]` the ranges cover.
pub fn covered_count(covered: &Ranges, lo: u64, hi: u64) -> u64 {
    covered
        .iter()
        .map(|&(a, b)| {
            let a = a.max(lo);
            let b = b.min(hi);
            if b >= a {
                b - a + 1
            } else {
                0
            }
        })
        .sum()
}

/// Whether one of the merged ranges holds `id`.
pub fn in_ranges(covered: &Ranges, id: u64) -> bool {
    let at = covered.partition_point(|&(_, hi)| hi < id);
    covered.get(at).is_some_and(|&(lo, _)| lo <= id)
}

/// The maximal runs of consecutive answered ids, as receipt intervals
/// `(first - 1, last]`. `answered` must be sorted.
pub fn answered_runs(answered: &[u64]) -> Vec<(u64, u64)> {
    let mut runs = Vec::new();
    let mut iter = answered.iter().copied();
    let Some(first) = iter.next() else {
        return runs;
    };
    let (mut start, mut end) = (first, first);
    for id in iter {
        if id == end + 1 {
            end = id;
        } else {
            runs.push((start - 1, end));
            start = id;
            end = id;
        }
    }
    runs.push((start - 1, end));
    runs
}

/// The unanswered ids of `wanted` (merged inclusive ranges), ascending, at
/// most `max` of them: what a resumed backfill asks.
pub fn plan(covered: &Ranges, wanted: &Ranges, max: usize) -> Vec<u64> {
    let mut ids = Vec::new();
    for &(lo, hi) in wanted {
        for (a, b) in gaps(covered, lo, hi) {
            for id in a..=b {
                if ids.len() >= max {
                    return ids;
                }
                ids.push(id);
            }
        }
    }
    ids
}

// ── relations (one find! each) ──────────────────────────────────────────

pub fn coverage_intervals<P: TriblePattern + ?Sized>(
    facts: &P,
    source: Id,
) -> Result<Vec<(u64, u64)>> {
    let mut out = Vec::new();
    for (after, through) in find!(
        (after: Inline<U256BE>, through: Inline<U256BE>),
        pattern!(facts, [{ _?receipt @
            metadata::tag: KIND_COVERAGE,
            feed::covers: source,
            feed::after_exclusive: ?after,
            feed::through_inclusive: ?through,
        }])
    ) {
        let after =
            u64::try_from_inline(&after).map_err(|_| anyhow!("coverage end exceeds u64"))?;
        let through =
            u64::try_from_inline(&through).map_err(|_| anyhow!("coverage end exceeds u64"))?;
        out.push((after, through));
    }
    Ok(out)
}

/// Every cutoff of `source`'s highest id, ascending.
pub fn cutoffs<P: TriblePattern + ?Sized>(facts: &P, source: Id) -> Result<Vec<u64>> {
    let mut out = Vec::new();
    for max in find!(
        max: Inline<U256BE>,
        pattern!(facts, [{ _?cutoff @
            metadata::tag: KIND_CUTOFF,
            feed::covers: source,
            feed::max_id: ?max,
        }])
    ) {
        out.push(u64::try_from_inline(&max).map_err(|_| anyhow!("cutoff exceeds u64"))?);
    }
    out.sort_unstable();
    Ok(out)
}

/// The numbers of the source's items that have at least one version.
pub fn numbers_with_versions<P: TriblePattern + ?Sized>(
    facts: &P,
    source: Id,
) -> Result<BTreeSet<u64>> {
    let mut out = BTreeSet::new();
    for number in find!(
        number: Inline<U256BE>,
        pattern!(facts, [
            { _?anchor @ feed::source: source, feed::number: ?number },
            { _?version @ metadata::tag: KIND_VERSION, feed::item: _?anchor },
        ])
    ) {
        out.insert(u64::try_from_inline(&number).map_err(|_| anyhow!("item number exceeds u64"))?);
    }
    Ok(out)
}

/// The anchors of a source's item by its id as the source writes it
/// (normally one), keyed the way [`item_anchor`] keys it.
pub fn anchors_of<P: TriblePattern + ?Sized>(facts: &P, source: Id, id: &str) -> BTreeSet<Id> {
    match canonical_number(id) {
        Some(number) => {
            let number: Inline<U256BE> = number.to_inline();
            find!(anchor: Id, pattern!(facts, [{ ?anchor @
                feed::source: source,
                feed::number: number,
            }]))
            .collect()
        }
        None => {
            let external: TextHandle = id.to_owned().to_blob().get_handle();
            find!(anchor: Id, pattern!(facts, [{ ?anchor @
                feed::source: source,
                feed::external_id: external,
            }]))
            .collect()
        }
    }
}

/// Every version of an anchor.
pub fn versions_of<P: TriblePattern + ?Sized>(facts: &P, anchor: Id) -> BTreeSet<Id> {
    find!(version: Id, pattern!(facts, [{ ?version @
        metadata::tag: KIND_VERSION,
        feed::item: anchor,
    }]))
    .collect()
}

/// The anchors a version names as its parent.
pub fn parents_of<P: TriblePattern + ?Sized>(facts: &P, version: Id) -> BTreeSet<Id> {
    find!(parent: Id, pattern!(facts, [{ version @ feed::parent: ?parent }])).collect()
}

/// The anchors of items one of whose versions names `anchor` as parent.
pub fn children_of<P: TriblePattern + ?Sized>(facts: &P, anchor: Id) -> BTreeSet<Id> {
    find!(child: Id, pattern!(facts, [{ _?version @
        metadata::tag: KIND_VERSION,
        feed::parent: anchor,
        feed::item: ?child,
    }]))
    .collect()
}

/// An anchor's ids as the source writes them (normally one).
pub fn ids_of<P: TriblePattern + ?Sized>(
    facts: &P,
    reader: &Reader,
    anchor: Id,
) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for number in find!(n: Inline<U256BE>, pattern!(facts, [{ anchor @ feed::number: ?n }])) {
        let number =
            u64::try_from_inline(&number).map_err(|_| anyhow!("item number exceeds u64"))?;
        out.push(number.to_string());
    }
    for external in find!(t: TextHandle, pattern!(facts, [{ anchor @ feed::external_id: ?t }])) {
        out.push(read_text(reader, external)?);
    }
    Ok(out)
}

/// The sightings of a version, as `(sighting, observed_at)`; the optional
/// counters are their own queries.
pub fn sightings_of<P: TriblePattern + ?Sized>(
    facts: &P,
    version: Id,
) -> Vec<(Id, Inline<NsTAIInterval>)> {
    find!((sighting: Id, at: Inline<NsTAIInterval>), pattern!(facts, [{ ?sighting @
        metadata::tag: KIND_SIGHTING,
        feed::version: version,
        feed::observed_at: ?at,
    }]))
    .collect()
}

pub fn sighting_score<P: TriblePattern + ?Sized>(facts: &P, sighting: Id) -> Option<u64> {
    find!(score: Inline<U256BE>, pattern!(facts, [{ sighting @ feed::score: ?score }]))
        .filter_map(|score| u64::try_from_inline(&score).ok())
        .next()
}

/// The versions holding one text under `attribute`.
fn versions_holding<P: TriblePattern + ?Sized>(facts: &P, text: TextHandle) -> BTreeSet<Id> {
    let mut out: BTreeSet<Id> = find!(version: Id, pattern!(facts, [{ ?version @
        metadata::tag: KIND_VERSION,
        feed::title: text,
    }]))
    .collect();
    out.extend(find!(version: Id, pattern!(facts, [{ ?version @
        metadata::tag: KIND_VERSION,
        archive::content: text,
    }])));
    out
}

// ── store operations ────────────────────────────────────────────────────

/// The Feed faculty over one [`Storage`] (which carries the selected
/// workspace, if any).
pub struct Feed {
    storage: Storage,
}

/// One batch to publish: its fragment and how many of each it holds.
#[derive(Default)]
pub struct Batch {
    pub fragment: Fragment,
    pub items: usize,
    pub nulls: usize,
    pub failed: Vec<(u64, String)>,
    pub raw_bytes: usize,
}

impl Feed {
    pub fn new(storage: Storage) -> Self {
        Self { storage }
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Commit one fragment; `ensure` also brings the derived views (fact
    /// indexes, and any attached BM25 cover) up to date.
    pub fn commit(
        &self,
        mut fragment: Fragment,
        description: &'static str,
        ensure: bool,
    ) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            fragment.describe_with(entity! { metadata::description: description });
            writer
                .commit(collection, fragment)
                .context("commit Feed observations")?;
            if ensure {
                writer.ensure_downstream(collection).context(
                    "Feed facts were committed, but ensuring their derived views failed",
                )?;
            }
            Ok(())
        })
    }

    /// Bring the derived views up to date without writing observations.
    pub fn ensure(&self) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = self.storage.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer
                .ensure_downstream(collection)
                .context("Feed facts were committed, but ensuring their derived views failed")
        })
    }

    /// Run `read` over the facts of one frozen observation, with the notes
    /// of foundations it could not read.
    pub fn read<T>(
        &self,
        read: impl FnOnce(&FactArchive, &Reader, &[String]) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let store = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(store, DEFAULT_SCOPE_ID, &node, runtime)?;
            let (_, rank9) = crate::storage::attach_fact_indexes(store, source)?;
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let observed: Observed = reader
                .attached_acquiring(rank9)
                .context("attach Feed facts from one frozen observation")?;
            let (facts, unread) = crate::storage::acquire_attached_facts_read(&observed)
                .context("read Feed facts")?
                .into_parts();
            let notes: Vec<String> = crate::storage::unread_foundations_note("Feed", &unread)
                .into_iter()
                .collect();
            read(&facts, observed.snapshot(), &notes)
        })
    }

    /// Register the two lexical covers (titles, texts) and bring them up to
    /// date. Afterwards each ensured commit keeps them current. This
    /// publishes, so it opens the destination as a write.
    pub fn index(&self) -> Result<(usize, usize)> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = self.storage.open_collection_write_as(
                writer.store(),
                DEFAULT_SCOPE_ID,
                &node,
                runtime,
            )?;
            writer.preflight_write(source, runtime)?;
            let targets = lexical_targets(writer.store(), source)?;
            for target in targets {
                match writer.key() {
                    crate::storage::NodeKey::Legacy(signer) => {
                        runtime
                            .block_on(writer.store().maintain_attached(target, signer))
                            .context("maintain a Feed BM25 cover")?;
                    }
                    crate::storage::NodeKey::Keyed(node) => {
                        runtime
                            .block_on(crate::storage::seed_attached_keyed(
                                writer.store(),
                                target,
                                node.signer(),
                            ))
                            .context("maintain a Feed BM25 cover")?;
                    }
                }
            }
            let snapshot = writer.store().snapshot()?;
            let reader = AcquiringReader::new(snapshot, runtime.clone());
            let mut counts = [0usize; 2];
            for (count, target) in counts.iter_mut().zip(targets) {
                let attached = reader.attached_acquiring(target)?;
                let view = attached.view::<FeedBM25View>()?;
                *count = view.segments().iter().map(|index| index.doc_count()).sum();
            }
            Ok((counts[0], counts[1]))
        })
    }

    /// BM25 over titles (weight 1) and texts (weight 0.5), joined to the
    /// versions holding each scored text.
    pub fn search(&self, query: &str) -> Result<(Vec<(Id, f32)>, Vec<String>)> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let store = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(store, DEFAULT_SCOPE_ID, &node, runtime)?;
            let (_, rank9) = crate::storage::attach_fact_indexes(store, source)?;
            let targets = lexical_targets(store, source)?;
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let terms = hash_tokens(query);
            let mut text_scores: BTreeMap<TextHandle, f32> = BTreeMap::new();
            let mut unread: Vec<Support> = Vec::new();
            for (target, weight) in targets.into_iter().zip([1.0f32, 0.5]) {
                let attached = reader.attached_acquiring(target)?;
                let view = attached.view::<FeedBM25View>()?;
                unread.push(attached.residual().clone());
                let query = view.query().context("prepare Feed BM25 query")?;
                for (document, score) in
                    query.query_multi(&terms).context("score Feed BM25 query")?
                {
                    *text_scores.entry(document).or_insert(0.0) += score * weight;
                }
            }
            let observed: Observed = reader
                .attached_acquiring(rank9)
                .context("attach Feed facts from one frozen observation")?;
            let (facts, fact_unread) = crate::storage::acquire_attached_facts_read(&observed)
                .context("read Feed facts")?
                .into_parts();
            let mut notes: Vec<String> =
                crate::storage::unread_foundations_note("Feed", &fact_unread)
                    .into_iter()
                    .collect();
            for residual in &unread {
                notes.extend(crate::storage::unread_foundations_note(
                    "the Feed search index",
                    residual,
                ));
            }
            if text_scores.is_empty() {
                notes.push(
                    "no lexical cover answered: if the collection holds items, run `feed index`"
                        .to_owned(),
                );
            }
            let mut scores: BTreeMap<Id, f32> = BTreeMap::new();
            for (text, score) in &text_scores {
                for version in versions_holding(&facts, *text) {
                    let anchor = find!(
                        anchor: Id,
                        pattern!(&facts, [{ version @ feed::item: ?anchor }])
                    );
                    for anchor in anchor {
                        *scores.entry(anchor).or_insert(0.0) += score;
                    }
                }
            }
            let mut ranked: Vec<(Id, f32)> = scores.into_iter().collect();
            ranked.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
            Ok((ranked, notes))
        })
    }
}

fn lexical_targets(
    store: &mut FacultyStore,
    source: Collection<SimpleArchive>,
) -> Result<[Collection<PortableBM25Blob>; 2]> {
    let mut out = Vec::new();
    for attribute in [feed::title.id(), archive::content.id()] {
        out.push(
            store
                .attach(
                    source,
                    TextAttributeToBm25 {
                        attribute,
                        tokenizer: Bm25Tokenizer::Word,
                    },
                )
                .context("attach a Feed BM25 cover")?,
        );
    }
    Ok([out[0], out[1]])
}

/// Read one text through the observation's reader.
pub fn read_text(reader: &Reader, handle: TextHandle) -> Result<String> {
    let text: View<str> = reader.get(handle).context("read Feed text")?;
    Ok(text.to_string())
}

pub fn read_raw(reader: &Reader, handle: Inline<Handle<RawBytes>>) -> Result<Vec<u8>> {
    let bytes: anybytes::Bytes = reader.get(handle).context("read Feed raw payload")?;
    Ok(bytes.to_vec())
}

#[cfg(test)]
mod tests;

/// The lower end of an interval in nanoseconds, for ordering.
pub fn interval_key(at: Inline<NsTAIInterval>) -> i128 {
    let (lower, _): (Epoch, Epoch) = at.try_from_inline().expect("valid TAI interval");
    lower.to_tai_duration().total_nanoseconds()
}
