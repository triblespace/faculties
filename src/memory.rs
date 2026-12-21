//! Canonical entries in the immutable episodic Memory journal.
//!
//! A memory is what was remembered in one moment. Later understanding adds a
//! later memory; it does not turn the earlier experience into a false database
//! row. Every typed chunk in the collection is therefore visible. There
//! are no heads, tombstones, or semantic retractions in this model.
//!
//! Historical native chunks may carry `metadata::supersedes` because those
//! edges participated in their content-derived identities. They have no
//! ordering or visibility semantics, and new chunks never emit them at
//! creation. Entity ids remain opaque: old random ids and newer intrinsic
//! ids are ordinary, additive members of the same journal.
//!
//! One edge is written on purpose, after the fact: `memory respan <id>
//! <from>..<to>` writes the SAME memory over corrected time coordinates -- a
//! new chunk with the identical text, superseding the old one. The cover lets
//! the old chunk stand aside from its temporal structure only when the text
//! is identical, so the one thing this can change is where a memory sits in
//! time, never what it says (JP, 2026-09-05: allow superseding, but limit the
//! interface to time-range adjustments; a journal is not a mutable fact
//! store). Both chunks remain members of the journal and answer by id.

pub mod cli;
mod cli_cover;
pub mod index;
pub mod mcp;
pub mod operations;
#[cfg(test)]
mod raw_tests;
pub use crate::memory_cover::{CoverOpts, CoverReport};
pub use operations::{
    ChurnOptions, CorrectionAction, CorrectionReceipt, CreatedMemory, Memory, RespanReceipt,
};

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use anyhow::{anyhow, bail, Result};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;

use crate::schemas::memory::{
    correction, ctx, visual_impression, KIND_CHUNK_ID, KIND_CORRECTION,
    KIND_VISUAL_IMPRESSION_NVFP4,
};

pub type IntervalValue = Inline<inlineencodings::NsTAIInterval>;

/// The human-perceptible present, about three seconds: a memory stamped at
/// one instant lasted at least a moment. A rangeless `memory create` spans
/// the moment ending now, and `memory respan-instants` gives an instant that
/// carries no range of its own this much time (JP, 2026-09-05: no zero-length
/// memories; give them the length of a moment).
pub const MOMENT_SECONDS: f64 = 3.0;
pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;
pub type ImageHandle = Inline<inlineencodings::Handle<blobencodings::RawBytes>>;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ChunkContent {
    Text(TextHandle),
    Image(ImageHandle),
    TextWithImage(TextHandle, ImageHandle),
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ChunkDraftContent {
    Text(String),
    Image(Vec<u8>),
    TextWithImage { summary: String, image: Vec<u8> },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ChunkDraft {
    pub content: ChunkDraftContent,
    pub start_at: IntervalValue,
    pub end_at: IntervalValue,
    /// Tag names, attached as `metadata::tag` annotations outside the
    /// identity core (see [`tag_fragment`]).
    pub tags: BTreeSet<String>,
    pub references: BTreeSet<Id>,
    pub about_exec_result: Option<Id>,
    pub about_archive_message: Option<Id>,
    /// When this was written, as `metadata::created_at` outside the identity
    /// core: the author's clock, so neither a causal order between memories
    /// nor when another host received them. Writing the same chunk again adds
    /// an observation, and the earliest is when it was first told. Chunks
    /// written with an explicit range before 2026-11-25 may carry their span's
    /// end here instead, and respans the time of the respan. Those can't be
    /// told from real times and stay as they are.
    pub observed_at: BTreeSet<IntervalValue>,
    pub aliases: BTreeSet<Id>,
    /// The original this chunk was written to correct
    /// (`memory correct`), in its identity core: a replacement is never the
    /// same chunk as an independent memory that says the same over the same
    /// span, and a respan keeps it.
    pub corrects: Option<Id>,
}

fn point_bounds(field: &str, value: IntervalValue) -> Result<i128> {
    let (lower, upper): (i128, i128) = value
        .try_from_inline()
        .map_err(|error| anyhow!("decode {field}: {error:?}"))?;
    if lower != upper {
        bail!("{field} must be a point interval");
    }
    Ok(lower)
}

#[allow(clippy::too_many_arguments)]
fn chunk_core(
    content: ChunkContent,
    start_at: IntervalValue,
    end_at: IntervalValue,
    references: &BTreeSet<Id>,
    about_exec_result: Option<Id>,
    about_archive_message: Option<Id>,
    predecessors: &BTreeSet<Id>,
    corrects: Option<Id>,
) -> Fragment {
    let summary = match content {
        ChunkContent::Text(handle) | ChunkContent::TextWithImage(handle, _) => Some(handle),
        ChunkContent::Image(_) => None,
    };
    let image = match content {
        ChunkContent::Text(_) => None,
        ChunkContent::Image(handle) | ChunkContent::TextWithImage(_, handle) => Some(handle),
    };
    entity! {
        metadata::tag: &KIND_CHUNK_ID,
        ctx::summary?: summary.as_ref(),
        ctx::image?: image.as_ref(),
        ctx::start_at: start_at,
        ctx::end_at: end_at,
        ctx::reference*: references.iter(),
        ctx::about_exec_result?: about_exec_result.as_ref(),
        ctx::about_archive_message?: about_archive_message.as_ref(),
        metadata::supersedes*: predecessors.iter(),
        correction::of?: corrects.as_ref(),
    }
}

fn annotate_chunk(
    mut fragment: Fragment,
    observed_at: &BTreeSet<IntervalValue>,
    aliases: &BTreeSet<Id>,
    tags: &BTreeSet<String>,
) -> Result<(Fragment, Id)> {
    let id = fragment
        .root()
        .expect("canonical Memory chunk core has one intrinsic root");
    for tag in tags {
        fragment += tag_fragment(id, tag)?;
    }
    for at in observed_at {
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: at };
    }
    for alias in aliases {
        let alias = inlineencodings::GenId::inline_from(*alias);
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::anchor: alias };
    }
    // A tag record exports its own intrinsic root, so the chunk's id is the
    // core's root, taken before any tag joins the fragment.
    Ok((fragment, id))
}

/// Tag a chunk: the canonical `metadata::tag` edge to a tag entity named by
/// `metadata::name`, the same tag record the Knowledge writes, so one name is one
/// tag across faculties. The edge annotates the chunk; it is not part of the
/// identity core, so tagging an existing memory keeps its id, and a tag is
/// only a tag: it neither moves the memory in time nor files it elsewhere.
pub fn tag_fragment(chunk: Id, name: &str) -> Result<Fragment> {
    if name.trim().is_empty() {
        bail!("memory tag must not be empty");
    }
    let (mut fragment, tag, _) = crate::knowledge::tag_record(name)?;
    fragment += entity! { ExclusiveId::force_ref(&chunk) @ metadata::tag: &tag };
    Ok(fragment)
}

/// Who wrote a chunk: the writing persona's Relations person, as the one
/// generic `archive::author` relation, annotating the chunk outside its
/// identity core. The chunk's id is the same with or without it, and two
/// writers of the same text are two observations on one chunk. The memory
/// still belongs to the one being; this records authorship, not ownership,
/// and a chunk without it is as valid as one with it.
pub fn author_fragment(chunk: Id, author: Id) -> Fragment {
    use crate::schemas::archive::archive;
    entity! { ExclusiveId::force_ref(&chunk) @ archive::author: author }
}

/// A correction record (see [`KIND_CORRECTION`]): recall presents `presents`
/// in place of `of`, or nothing when it is `None`, following the records in
/// `after`. Its id is intrinsic, so writing the same correction twice is one
/// record.
pub fn correction_fragment(of: Id, presents: Option<Id>, after: &BTreeSet<Id>) -> (Fragment, Id) {
    let fragment = entity! {
        metadata::tag: &KIND_CORRECTION,
        correction::of: of,
        correction::presents?: presents.as_ref(),
        correction::after*: after.iter(),
    };
    let id = fragment
        .root()
        .expect("a correction record has one intrinsic root");
    (fragment, id)
}

/// The edge a respan writes: `newer` is the same memory as `older`, over
/// corrected time coordinates. The cover honours it only when the two texts
/// are identical (see [`crate::memory_cover::collect_chunk_spans`]).
pub fn respan_edge(newer: Id, older: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&newer) @ metadata::supersedes: older }
}

pub fn chunk_fragment(draft: ChunkDraft) -> Result<(Fragment, Id)> {
    let start = point_bounds("chunk start", draft.start_at)?;
    let end = point_bounds("chunk end", draft.end_at)?;
    if end < start {
        bail!("chunk end precedes its start");
    }
    for at in &draft.observed_at {
        point_bounds("chunk observation time", *at)?;
    }

    let mut fragment = Fragment::empty();
    let content = match draft.content {
        ChunkDraftContent::Text(summary) => {
            if summary.is_empty() {
                bail!("memory summary must not be empty");
            }
            ChunkContent::Text(fragment.put(summary))
        }
        ChunkDraftContent::Image(image) => {
            if image.is_empty() {
                bail!("memory image must not be empty");
            }
            ChunkContent::Image(fragment.put::<blobencodings::RawBytes, _>(image))
        }
        ChunkDraftContent::TextWithImage { summary, image } => {
            if summary.is_empty() {
                bail!("memory summary must not be empty");
            }
            if image.is_empty() {
                bail!("memory image must not be empty");
            }
            let summary_handle = fragment.put(summary);
            let image_handle = fragment.put::<blobencodings::RawBytes, _>(image);
            ChunkContent::TextWithImage(summary_handle, image_handle)
        }
    };
    let (annotated, id) = annotate_chunk(
        chunk_core(
            content,
            draft.start_at,
            draft.end_at,
            &draft.references,
            draft.about_exec_result,
            draft.about_archive_message,
            &BTreeSet::new(),
            draft.corrects,
        ),
        &draft.observed_at,
        &draft.aliases,
        &draft.tags,
    )?;
    fragment += annotated;
    Ok((fragment, id))
}

pub fn read_text<B: BlobStoreGet>(reader: &B, handle: TextHandle) -> Result<String> {
    let value: anybytes::View<str> = reader.get(handle)?;
    Ok(value.to_string())
}

/// Format a 32-byte `Handle<RawBytes>` as 64 lowercase hex characters.
pub fn format_raw_handle_hex(handle: ImageHandle) -> String {
    hex::encode(handle.raw)
}

/// Parse a 64-character hex string (optionally prefixed with `blake3:`) into an
/// [`ImageHandle`].
pub fn parse_raw_handle_hex(input: &str) -> Result<ImageHandle> {
    let trimmed = input.trim();
    let hex_part = trimmed.strip_prefix("blake3:").unwrap_or(trimmed);
    let bytes = hex::decode(hex_part)
        .map_err(|error| anyhow!("invalid raw blob handle {input:?}: {error}"))?;
    let raw: [u8; 32] = bytes
        .try_into()
        .map_err(|_| anyhow!("raw blob handle {input:?} must decode to 32 bytes"))?;
    Ok(Inline::new(raw))
}

/// Provenance of a compact NVFP4 visual impression: written live alongside a
/// memory, or derived later during backfill.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum VisualImpressionOrigin {
    Live,
    Backfill,
}

impl VisualImpressionOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Backfill => "backfill",
        }
    }

    pub fn parse(input: &str) -> Result<Self> {
        match input.trim() {
            "live" => Ok(Self::Live),
            "backfill" => Ok(Self::Backfill),
            other => bail!("visual impression origin must be `live` or `backfill`, got {other:?}"),
        }
    }
}

/// Draft for an additive `KIND_VISUAL_IMPRESSION_NVFP4` observation inside the
/// Memory collection. Never mutates the referenced chunk's identity core.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VisualImpressionDraft {
    pub about_chunk: Id,
    pub model_root: Id,
    pub nvfp4_payload: Vec<u8>,
    pub source_image: Option<ImageHandle>,
    pub codec_version: String,
    pub origin: VisualImpressionOrigin,
    pub observed_at: BTreeSet<IntervalValue>,
}

/// Build the canonical intrinsic fragment for a `KIND_VISUAL_IMPRESSION_NVFP4`
/// observation.
pub fn visual_impression_fragment(draft: VisualImpressionDraft) -> Result<(Fragment, Id)> {
    if draft.nvfp4_payload.is_empty() {
        bail!("visual impression NVFP4 payload must not be empty");
    }
    if draft.codec_version.trim().is_empty() {
        bail!("visual impression codec_version must not be empty");
    }
    for at in &draft.observed_at {
        point_bounds("visual impression observation time", *at)?;
    }
    let mut fragment = Fragment::empty();
    let payload_handle = fragment.put::<blobencodings::RawBytes, _>(draft.nvfp4_payload);
    let codec_handle = fragment.put(draft.codec_version);
    let origin_handle = fragment.put(draft.origin.as_str().to_owned());
    let core = entity! {
        metadata::tag: &KIND_VISUAL_IMPRESSION_NVFP4,
        visual_impression::about_chunk: draft.about_chunk,
        visual_impression::model_root: draft.model_root,
        visual_impression::nvfp4_payload: &payload_handle,
        visual_impression::source_image?: draft.source_image.as_ref(),
        visual_impression::codec_version: &codec_handle,
        visual_impression::origin: &origin_handle,
    };
    let id = core
        .root()
        .expect("canonical visual impression core has one intrinsic root");
    fragment += core;
    for at in &draft.observed_at {
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: at };
    }
    Ok((fragment, id))
}

/// One deterministically resolved visual impression for a Memory chunk and model root.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedVisualImpression {
    pub id: Id,
    pub model_root: Id,
    pub payload: ImageHandle,
    pub source_image: Option<ImageHandle>,
    pub codec_version: String,
    pub origin: String,
}

fn origin_rank(origin: &str) -> u8 {
    match origin {
        "live" => 0,
        "backfill" => 1,
        _ => 2,
    }
}

/// Chunks that carry at least one `KIND_VISUAL_IMPRESSION_NVFP4` observation,
/// derived strictly from facts with zero blob reads.
pub fn chunks_with_visual_impression<P: TriblePattern>(space: &P) -> HashSet<Id> {
    find!(
        chunk: Id,
        pattern!(space, [{
            _?id @ metadata::tag: &KIND_VISUAL_IMPRESSION_NVFP4,
            visual_impression::about_chunk: ?chunk,
            visual_impression::model_root: _?model_root,
            visual_impression::nvfp4_payload: _?payload,
        }])
    )
    .collect()
}

/// Collect NVFP4 visual impression candidates across the Memory collection
/// without reading any `nvfp4_payload` blob. Candidates are sorted
/// deterministically by `(model_root, origin_rank, codec_version, payload_raw, id)`
/// (`live` before `backfill`) so downstream consumers (Drive) read payloads
/// lazily only for selected chunks and matching model roots, and can fall back
/// from a missing or malformed higher-priority candidate to a valid sibling.
pub fn visual_impressions_by_chunk<B: BlobStoreGet, P: TriblePattern>(
    space: &P,
    reader: &B,
) -> (HashMap<Id, Vec<ResolvedVisualImpression>>, Vec<String>) {
    let all = chunks_with_visual_impression(space);
    visual_impressions_for_chunks(space, reader, &all)
}

/// Same as [`visual_impressions_by_chunk`], restricted strictly to `selected`
/// chunks so unselected chunks incur zero metadata or payload blob reads.
pub fn visual_impressions_for_chunks<B: BlobStoreGet, P: TriblePattern>(
    space: &P,
    reader: &B,
    selected: &HashSet<Id>,
) -> (HashMap<Id, Vec<ResolvedVisualImpression>>, Vec<String>) {
    if selected.is_empty() {
        return (HashMap::new(), Vec::new());
    }
    let mut source_by_entity: HashMap<Id, ImageHandle> = HashMap::new();
    for (id, chunk, src) in find!(
        (id: Id, chunk: Id, src: ImageHandle),
        pattern!(space, [{
            ?id @ metadata::tag: &KIND_VISUAL_IMPRESSION_NVFP4,
            visual_impression::about_chunk: ?chunk,
            visual_impression::source_image: ?src,
        }])
    ) {
        if !selected.contains(&chunk) {
            continue;
        }
        source_by_entity
            .entry(id)
            .and_modify(|cur| {
                if src < *cur {
                    *cur = src;
                }
            })
            .or_insert(src);
    }

    let mut by_chunk: BTreeMap<Id, Vec<ResolvedVisualImpression>> = BTreeMap::new();
    let mut diagnostics = Vec::new();
    let mut seen_unreadable: BTreeSet<(Id, Id, [u8; 32])> = BTreeSet::new();

    for (id, chunk, model_root, payload, codec_h, origin_h) in find!(
        (
            id: Id,
            chunk: Id,
            model_root: Id,
            payload: ImageHandle,
            codec_h: TextHandle,
            origin_h: TextHandle
        ),
        pattern!(space, [{
            ?id @ metadata::tag: &KIND_VISUAL_IMPRESSION_NVFP4,
            visual_impression::about_chunk: ?chunk,
            visual_impression::model_root: ?model_root,
            visual_impression::nvfp4_payload: ?payload,
            visual_impression::codec_version: ?codec_h,
            visual_impression::origin: ?origin_h,
        }])
    ) {
        if !selected.contains(&chunk) {
            continue;
        }
        let Ok(codec_view) = reader.get::<anybytes::View<str>, blobencodings::UTF8String>(codec_h)
        else {
            if seen_unreadable.insert((chunk, model_root, payload.raw)) {
                diagnostics.push(format!(
                    "memory visual impression codec unreadable — chunk {chunk:x} model {model_root:x}; keeping text/placeholder"
                ));
            }
            continue;
        };
        let Ok(origin_view) =
            reader.get::<anybytes::View<str>, blobencodings::UTF8String>(origin_h)
        else {
            if seen_unreadable.insert((chunk, model_root, payload.raw)) {
                diagnostics.push(format!(
                    "memory visual impression origin unreadable — chunk {chunk:x} model {model_root:x}; keeping text/placeholder"
                ));
            }
            continue;
        };
        by_chunk
            .entry(chunk)
            .or_default()
            .push(ResolvedVisualImpression {
                id,
                model_root,
                payload,
                source_image: source_by_entity.get(&id).copied(),
                codec_version: codec_view.to_string(),
                origin: origin_view.to_string(),
            });
    }

    let mut out: HashMap<Id, Vec<ResolvedVisualImpression>> =
        HashMap::with_capacity(by_chunk.len());
    for (chunk, mut list) in by_chunk {
        list.sort_by(|a, b| {
            (
                a.model_root,
                origin_rank(&a.origin),
                a.codec_version.as_str(),
                a.payload.raw,
                a.id,
            )
                .cmp(&(
                    b.model_root,
                    origin_rank(&b.origin),
                    b.codec_version.as_str(),
                    b.payload.raw,
                    b.id,
                ))
        });
        list.dedup_by(|a, b| {
            a.model_root == b.model_root
                && a.origin == b.origin
                && a.codec_version == b.codec_version
                && a.payload.raw == b.payload.raw
        });
        out.insert(chunk, list);
    }
    diagnostics.sort();
    (out, diagnostics)
}

/// One active Memory chunk that carries raw image bytes (`ctx::image`) and
/// lacks a `KIND_VISUAL_IMPRESSION_NVFP4` observation for a target `model_root`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingVisualImpression {
    pub chunk_id: Id,
    pub image: ImageHandle,
    /// Optional verbal cue (`ctx::summary`) when the chunk is a text+image memory.
    /// `None` for wordless `memory::image` chunks.
    pub summary: Option<String>,
    /// Maximum recorded `ctx::end_at` interval for newest-first ordering.
    pub end_at: Option<IntervalValue>,
}

/// Find active (non-withdrawn) Memory chunks carrying `ctx::image` that do not
/// yet have a `KIND_VISUAL_IMPRESSION_NVFP4` observation for `model_root`.
///
/// Honors the correction register (`memory_cover::corrections(space).aside`) so
/// withdrawn or replaced memories are skipped, never reads raw `ctx::image`
/// blobs during discovery, and defers any chunk whose `ctx::summary` fact exists
/// but whose text blob is currently unreadable (so a cued memory is never
/// silently mis-extracted as wordless while syncing). Ordered newest-first by
/// `end_at`, with `chunk_id` as the deterministic tie-break.
pub fn chunks_missing_visual_impression<B: BlobStoreGet, P: TriblePattern>(
    space: &P,
    reader: &B,
    model_root: Id,
) -> (Vec<PendingVisualImpression>, Vec<String>) {
    let aside = crate::memory_cover::corrections(space).aside;
    let already_attached: HashSet<Id> = find!(
        chunk: Id,
        pattern!(space, [{
            _?id @ metadata::tag: &KIND_VISUAL_IMPRESSION_NVFP4,
            visual_impression::about_chunk: ?chunk,
            visual_impression::model_root: model_root,
            visual_impression::nvfp4_payload: _?payload,
        }])
    )
    .collect();

    let mut image_by_chunk: BTreeMap<Id, ImageHandle> = BTreeMap::new();
    for (chunk, img) in find!(
        (chunk: Id, img: ImageHandle),
        pattern!(space, [{
            ?chunk @ metadata::tag: &KIND_CHUNK_ID,
            ctx::image: ?img,
        }])
    ) {
        if aside.contains(&chunk) || already_attached.contains(&chunk) {
            continue;
        }
        image_by_chunk
            .entry(chunk)
            .and_modify(|cur| {
                if img < *cur {
                    *cur = img;
                }
            })
            .or_insert(img);
    }
    if image_by_chunk.is_empty() {
        return (Vec::new(), Vec::new());
    }

    let mut summary_by_chunk: HashMap<Id, TextHandle> = HashMap::new();
    for (chunk, handle) in find!(
        (chunk: Id, handle: TextHandle),
        pattern!(space, [{
            ?chunk @ metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: ?handle,
        }])
    ) {
        if !image_by_chunk.contains_key(&chunk) {
            continue;
        }
        summary_by_chunk
            .entry(chunk)
            .and_modify(|cur| {
                if handle < *cur {
                    *cur = handle;
                }
            })
            .or_insert(handle);
    }

    let mut end_by_chunk: HashMap<Id, IntervalValue> = HashMap::new();
    for (chunk, end) in find!(
        (chunk: Id, end: IntervalValue),
        pattern!(space, [{
            ?chunk @ metadata::tag: &KIND_CHUNK_ID,
            ctx::end_at: ?end,
        }])
    ) {
        if !image_by_chunk.contains_key(&chunk) {
            continue;
        }
        end_by_chunk
            .entry(chunk)
            .and_modify(|cur| {
                if end > *cur {
                    *cur = end;
                }
            })
            .or_insert(end);
    }

    let mut pending = Vec::with_capacity(image_by_chunk.len());
    let mut diagnostics = Vec::new();
    for (chunk_id, image) in image_by_chunk {
        let summary = match summary_by_chunk.get(&chunk_id).copied() {
            Some(handle) => {
                match reader.get::<anybytes::View<str>, blobencodings::UTF8String>(handle) {
                    Ok(text) => Some(text.to_string()),
                    Err(_) => {
                        diagnostics.push(format!(
                            "deferring visual impression for chunk {chunk_id:x}: summary blob unreadable"
                        ));
                        continue;
                    }
                }
            }
            None => None,
        };
        pending.push(PendingVisualImpression {
            chunk_id,
            image,
            summary,
            end_at: end_by_chunk.get(&chunk_id).copied(),
        });
    }
    pending.sort_by(|a, b| {
        b.end_at
            .cmp(&a.end_at)
            .then_with(|| a.chunk_id.cmp(&b.chunk_id))
    });
    (pending, diagnostics)
}

pub fn read_image<B: BlobStoreGet>(reader: &B, handle: ImageHandle) -> Result<anybytes::Bytes> {
    reader.get(handle).map_err(Into::into)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(seconds: f64) -> IntervalValue {
        let at = hifitime::Epoch::from_tai_seconds(seconds);
        (at, at).try_to_inline().unwrap()
    }

    fn draft(summary: &str) -> ChunkDraft {
        ChunkDraft {
            content: ChunkDraftContent::Text(summary.to_owned()),
            start_at: point(10.0),
            end_at: point(20.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(30.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        }
    }

    fn historical_chunk(summary: &str, predecessors: BTreeSet<Id>) -> (Fragment, Id) {
        let mut fragment = Fragment::empty();
        let content = ChunkContent::Text(fragment.put(summary.to_owned()));
        let (annotated, id) = annotate_chunk(
            chunk_core(
                content,
                point(10.0),
                point(20.0),
                &BTreeSet::new(),
                None,
                None,
                &predecessors,
                None,
            ),
            &BTreeSet::from([point(30.0)]),
            &BTreeSet::new(),
            &BTreeSet::new(),
        )
        .unwrap();
        fragment += annotated;
        (fragment, id)
    }

    fn facts(fragments: impl IntoIterator<Item = Fragment>) -> TribleSet {
        let mut facts = TribleSet::new();
        for fragment in fragments {
            facts += fragment;
        }
        facts
    }

    #[test]
    fn observation_times_and_aliases_do_not_change_revision_identity() {
        let first = chunk_fragment(draft("same")).unwrap();
        let mut replay = draft("same");
        replay.observed_at = BTreeSet::from([point(99.0)]);
        replay.aliases.insert(Id::new([0x11; 16]).unwrap());
        let replay = chunk_fragment(replay).unwrap();
        assert_eq!(first.1, replay.1);
        assert_ne!(first.0, replay.0);
    }

    /// `--tag` writes the canonical `metadata::tag` edge to a named tag
    /// entity, beside the chunk kind, and leaves the chunk's identity alone.
    #[test]
    fn tags_are_canonical_metadata_tags_outside_the_identity_core() {
        let (plain, plain_id) = chunk_fragment(draft("tagged")).unwrap();
        let mut tagged = draft("tagged");
        tagged.tags = BTreeSet::from(["Us".to_owned(), "becoming-self".to_owned()]);
        let (tagged, id) = chunk_fragment(tagged).unwrap();
        assert_eq!(plain_id, id, "a tag annotates; it is not identity");
        assert!(plain.facts().len() < tagged.facts().len());

        let mut store = tagged.clone();
        let reader = store.blobs_mut().snapshot().unwrap();
        let mut names = BTreeSet::new();
        for (tag, handle) in find!(
            (tag: Id, handle: TextHandle),
            pattern!(tagged.facts(), [
                { id @ metadata::tag: ?tag },
                { ?tag @ metadata::name: ?handle },
            ])
        ) {
            assert_ne!(tag, KIND_CHUNK_ID);
            names.insert(read_text(&reader, handle).unwrap());
        }
        assert_eq!(
            names,
            BTreeSet::from(["us".to_owned(), "becoming-self".to_owned()]),
            "the same normalized tag record the Knowledge writes"
        );
        let (_, knowledge_us, _) = crate::knowledge::tag_record("us").unwrap();
        assert!(exists!(
            (),
            pattern!(tagged.facts(), [{ id @ metadata::tag: &knowledge_us }])
        ));
        assert!(exists!(
            (),
            pattern!(tagged.facts(), [{ id @ metadata::tag: &KIND_CHUNK_ID }])
        ));

        let mut empty = draft("tagged");
        empty.tags.insert("  ".to_owned());
        assert!(chunk_fragment(empty).is_err());
    }

    #[test]
    fn new_writes_never_emit_supersedes() {
        let (fragment, id) = chunk_fragment(draft("one episode")).unwrap();
        assert!(find!(
            predecessor: Id,
            pattern!(fragment.facts(), [{ id @ metadata::supersedes: ?predecessor }])
        )
        .next()
        .is_none());
    }

    #[test]
    fn historical_edges_and_retractions_do_not_hide_episodes() {
        let (base_fragment, base) = chunk_fragment(draft("what I felt first")).unwrap();
        let (later_fragment, later) =
            historical_chunk("what I understood later", BTreeSet::from([base]));
        let retraction = entity! {
            metadata::tag: &crate::schemas::memory::KIND_RETRACTION,
            metadata::supersedes: base,
        };

        let facts = facts([base_fragment, later_fragment, retraction]);
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(&facts, [{ ?id @ metadata::tag: &KIND_CHUNK_ID }])
        )
        .collect();
        assert_eq!(ids, BTreeSet::from([base, later]));
        let predecessors: BTreeSet<Id> = find!(
            predecessor: Id,
            pattern!(&facts, [{ later @ metadata::supersedes: ?predecessor }])
        )
        .collect();
        assert_eq!(predecessors, BTreeSet::from([base]));
    }

    /// A respan -- the same text over corrected coordinates -- takes the old
    /// chunk's place in the cover's structure; a different text that claims to
    /// supersede changes nothing, because that is not a time-range adjustment.
    #[test]
    fn a_respan_stands_in_for_the_old_coordinates_and_nothing_else_does() {
        let (old_fragment, old) = chunk_fragment(draft("the same words")).unwrap();
        let mut moved = draft("the same words");
        moved.start_at = point(5.0);
        moved.end_at = point(25.0);
        let (moved_fragment, moved) = chunk_fragment(moved).unwrap();

        let (kept_fragment, kept) = chunk_fragment(draft("a second memory")).unwrap();
        let mut rewrite = draft("different words over a wider span");
        rewrite.start_at = point(0.0);
        rewrite.end_at = point(30.0);
        let (rewrite_fragment, rewrite) = chunk_fragment(rewrite).unwrap();

        let facts = facts([
            old_fragment,
            moved_fragment,
            kept_fragment,
            rewrite_fragment,
            respan_edge(moved, old),
            respan_edge(rewrite, kept),
        ]);
        let shown: BTreeSet<Id> = crate::memory_cover::collect_chunk_spans(&facts)
            .into_iter()
            .map(|(_, _, id)| id)
            .collect();
        assert!(shown.contains(&moved), "the respan stands");
        assert!(!shown.contains(&old), "the old coordinates stand aside");
        assert!(shown.contains(&kept), "a different text supersedes nothing");
        assert!(shown.contains(&rewrite));
        let all: BTreeSet<Id> = find!(
            id: Id,
            pattern!(&facts, [{ ?id @ metadata::tag: &KIND_CHUNK_ID }])
        )
        .collect();
        assert_eq!(
            all,
            BTreeSet::from([old, moved, kept, rewrite]),
            "all remain members"
        );
    }

    #[test]
    fn dangling_contextual_references_remain_additive_evidence() {
        let missing = Id::new([0x44; 16]).unwrap();
        let mut dangling = draft("dangling");
        dangling.references.insert(missing);
        let (dangling, id) = chunk_fragment(dangling).unwrap();
        let facts = facts([dangling]);
        assert!(find!(
            reference: Id,
            pattern!(&facts, [{ id @ ctx::reference: ?reference }])
        )
        .any(|reference| reference == missing));
    }

    #[test]
    fn repeated_values_and_unmodelled_annotations_do_not_poison_the_entity() {
        let (mut fragment, id) = chunk_fragment(draft("one")).unwrap();
        let other = fragment.put("two".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&id) @ ctx::summary: other };
        let unknown = Id::new([0x55; 16]).unwrap();
        fragment += entity! { ExclusiveId::force_ref(&unknown) @ ctx::reference: id };
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::description: other };
        let summaries: BTreeSet<TextHandle> = find!(
            summary: TextHandle,
            pattern!(fragment.facts(), [{ id @ ctx::summary: ?summary }])
        )
        .collect();
        assert_eq!(summaries.len(), 2);
    }

    #[test]
    fn random_ids_are_opaque_members_of_the_native_view() {
        let legacy_chunk = Id::new([0x56; 16]).unwrap();
        let summary = "legacy".to_owned().to_blob().get_handle();
        let rows = entity! { ExclusiveId::force_ref(&legacy_chunk) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: summary,
            ctx::start_at: point(10.0),
            ctx::end_at: point(20.0),
            metadata::created_at: point(30.0),
        };
        let ids: BTreeSet<Id> = find!(
            id: Id,
            pattern!(rows.facts(), [{ ?id @ metadata::tag: &KIND_CHUNK_ID }])
        )
        .collect();
        assert_eq!(ids, BTreeSet::from([legacy_chunk]));
    }

    #[test]
    fn visual_impression_preserves_chunk_identity_and_resolves_live_over_backfill() {
        let (text_frag, chunk_id) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("same prose".into()),
            start_at: point(100.0),
            end_at: point(120.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(120.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (with_img_frag, with_img_id) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::TextWithImage {
                summary: "same prose".into(),
                image: vec![1, 2, 3, 4],
            },
            start_at: point(100.0),
            end_at: point(120.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(120.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        assert_ne!(
            chunk_id, with_img_id,
            "explicit image opt-in changes chunk core"
        );

        let model_a = Id::new([0x11; 16]).unwrap();
        let model_b = Id::new([0x22; 16]).unwrap();
        let src_h = parse_raw_handle_hex(&format_raw_handle_hex(Inline::new([0x77; 32]))).unwrap();
        let (bf, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: chunk_id,
            model_root: model_a,
            nvfp4_payload: vec![0xAA; 1296],
            source_image: Some(src_h),
            codec_version: "nvfp4-spatial-pool-v1".into(),
            origin: VisualImpressionOrigin::Backfill,
            observed_at: BTreeSet::from([point(130.0)]),
        })
        .unwrap();
        let (lv, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: chunk_id,
            model_root: model_a,
            nvfp4_payload: vec![0xBB; 1296],
            source_image: Some(src_h),
            codec_version: "nvfp4-hybrid-allvis-v1".into(),
            origin: VisualImpressionOrigin::Live,
            observed_at: BTreeSet::from([point(121.0)]),
        })
        .unwrap();
        let (other_model, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: chunk_id,
            model_root: model_b,
            nvfp4_payload: vec![0xCC; 1296],
            source_image: None,
            codec_version: "nvfp4-spatial-pool-v1".into(),
            origin: VisualImpressionOrigin::Backfill,
            observed_at: BTreeSet::from([point(140.0)]),
        })
        .unwrap();

        let combined = text_frag + with_img_frag + bf + lv + other_model;
        let mut blobs = combined.blobs().clone();
        let reader = blobs.snapshot().unwrap();
        let (by_chunk, diags) = visual_impressions_by_chunk(combined.facts(), &reader);
        assert!(diags.is_empty(), "unexpected diagnostics: {diags:?}");
        let list = by_chunk.get(&chunk_id).expect("impressions for chunk_id");
        assert_eq!(
            list.len(),
            3,
            "all distinct observations coexist in priority order"
        );
        assert_eq!(list[0].model_root, model_a);
        assert_eq!(list[0].origin, "live");
        assert_eq!(list[0].source_image, Some(src_h));
        assert_eq!(list[1].model_root, model_a);
        assert_eq!(list[1].origin, "backfill");
        assert_eq!(list[2].model_root, model_b);
        assert_eq!(list[2].origin, "backfill");
    }

    #[test]
    fn chunks_missing_visual_impression_orders_newest_skips_withdrawn_and_defers_unreadable_summary(
    ) {
        let (old_img_frag, old_img_id) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Image(vec![1, 2, 3]),
            start_at: point(100.0),
            end_at: point(110.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(110.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (new_cued_frag, new_cued_id) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::TextWithImage {
                summary: "lamp on the desk".into(),
                image: vec![4, 5, 6],
            },
            start_at: point(200.0),
            end_at: point(220.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(220.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (withdrawn_frag, withdrawn_id) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Image(vec![7, 8, 9]),
            start_at: point(300.0),
            end_at: point(310.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(310.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (withdraw_rec, _) = correction_fragment(withdrawn_id, None, &BTreeSet::new());

        let model_a = Id::new([0x11; 16]).unwrap();
        let model_b = Id::new([0x22; 16]).unwrap();
        let (imp_a, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: old_img_id,
            model_root: model_a,
            nvfp4_payload: vec![0xAA; 1296],
            source_image: None,
            codec_version: "nvfp4-spatial-v1".into(),
            origin: VisualImpressionOrigin::Backfill,
            observed_at: BTreeSet::from([point(400.0)]),
        })
        .unwrap();

        let combined = old_img_frag + new_cued_frag + withdrawn_frag + withdraw_rec + imp_a;
        let mut blobs = combined.blobs().clone();
        let reader = blobs.snapshot().unwrap();

        // For model_a: old_img already attached, withdrawn excluded -> only new_cued pending.
        let (pending_a, diags_a) =
            chunks_missing_visual_impression(combined.facts(), &reader, model_a);
        assert!(diags_a.is_empty(), "unexpected diagnostics: {diags_a:?}");
        assert_eq!(pending_a.len(), 1);
        assert_eq!(pending_a[0].chunk_id, new_cued_id);
        assert_eq!(pending_a[0].summary.as_deref(), Some("lamp on the desk"));

        // For model_b: both new_cued (newest) and old_img (wordless) pending; withdrawn skipped.
        let (pending_b, diags_b) =
            chunks_missing_visual_impression(combined.facts(), &reader, model_b);
        assert!(diags_b.is_empty(), "unexpected diagnostics: {diags_b:?}");
        assert_eq!(pending_b.len(), 2);
        assert_eq!(pending_b[0].chunk_id, new_cued_id);
        assert_eq!(pending_b[1].chunk_id, old_img_id);
        assert_eq!(pending_b[1].summary, None);

        // Missing summary blob defers the cued chunk rather than mis-extracting it as wordless.
        let mut empty_blobs = MemoryBlobStore::new();
        let empty_reader = empty_blobs.snapshot().unwrap();
        let (pending_empty, diags_empty) =
            chunks_missing_visual_impression(combined.facts(), &empty_reader, model_b);
        assert_eq!(pending_empty.len(), 1);
        assert_eq!(pending_empty[0].chunk_id, old_img_id);
        assert_eq!(diags_empty.len(), 1);
        assert!(diags_empty[0].contains("summary blob unreadable"));
    }
}
