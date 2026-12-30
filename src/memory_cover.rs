//! The memory context-cover renderer, extracted so it can be assembled
//! IN-PROCESS by more than one caller.
//!
//! `memory context` (in `src/bin/memory.rs`) and `orient wake` (in
//! `src/bin/orient.rs`) both need the same recollection of a
//! persona's memories, fit to a character budget and rendered to a string.
//! Keeping the render (and the chunk accessors it needs) here means the two
//! callers can never drift: the recollection semantics, character budget, and
//! `--about`/`--filter`/`--remove`/`--tag`/`--without-tag` composition live
//! in exactly one place.
//! Context never gets to rewrite the temporal structure:
//! `--about` may choose one recollection among entries with the exact same
//! temporal coverage, but cannot change which spans the cover refines.
//! A successor can also prefer its own telling of an equal span or substitute
//! a comparably fitting overlapping recollection within a finished piece.
//!
//! Callers hand this module a maintained Memory view frozen from one pile
//! snapshot, its attachment reader, parsed [`CoverOpts`] and a [`Semantic`]
//! scorer. The result is the cover text.

use std::collections::{BTreeSet, HashMap};

use anyhow::{Context, Result};
use hifitime::Epoch;

use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::blobencodings::{RawBytes, UTF8String};
use triblespace::prelude::inlineencodings::{Handle, NsTAIInterval};
use triblespace::prelude::*;
use triblespace_search::bm25::BM25Builder;
use triblespace_search::tokens::hash_tokens;

use crate::schemas::archive::archive;
use crate::schemas::memory::{correction, ctx, KIND_CHUNK_ID, KIND_CORRECTION};

mod fill;

pub use fill::{select_recollection_cut, RecollectionCut, PIECE_NS};

// ---------------------------------------------------------------------------
// on-demand chunk queries — moved here from memory.rs so the render is
// self-contained. memory.rs re-imports these via `use faculties::memory_cover::…`.
// ---------------------------------------------------------------------------

pub fn chunk_summary_handle<P: TriblePattern>(
    space: &P,
    id: Id,
) -> Option<Inline<Handle<UTF8String>>> {
    find!(h: Inline<Handle<UTF8String>>, pattern!(space, [{ id @ ctx::summary: ?h }])).min()
}

/// The raw image bytes handle of a WORDLESS image memory chunk, if it is one.
/// An image chunk has no `ctx::summary`; its content is the picture itself.
pub fn chunk_image_handle<P: TriblePattern>(space: &P, id: Id) -> Option<Inline<Handle<RawBytes>>> {
    find!(h: Inline<Handle<RawBytes>>, pattern!(space, [{ id @ ctx::image: ?h }])).min()
}

/// Every chunk's summary handle in one query, the least handle per chunk (the
/// choice `chunk_summary_handle` makes), so residency can be checked for all
/// candidates without a query per chunk.
pub fn summary_handles<P: TriblePattern>(space: &P) -> HashMap<Id, Inline<Handle<UTF8String>>> {
    let mut handles: HashMap<Id, Inline<Handle<UTF8String>>> = HashMap::new();
    for (id, handle) in find!(
        (id: Id, handle: Inline<Handle<UTF8String>>),
        pattern!(space, [{ ?id @ ctx::summary: ?handle }])
    ) {
        handles
            .entry(id)
            .and_modify(|current| {
                if handle < *current {
                    *current = handle;
                }
            })
            .or_insert(handle);
    }
    handles
}

/// A chunk's `from..to` span as a string (or `?` if missing) — used to render
/// a wordless image memory as `[image memory @ <span>]` everywhere a summary
/// would otherwise print.
pub fn chunk_span_str<P: TriblePattern>(space: &P, id: Id) -> String {
    match (chunk_start_at(space, id), chunk_end_at(space, id)) {
        (Some(s), Some(e)) => format_time_range(epoch_from_interval(s), epoch_end_from_interval(e)),
        _ => "?".to_string(),
    }
}

/// A chunk's historical `ctx::lens` theme, if it was written as a lens. No
/// longer written and no longer read by the cover: such a memory sits in the
/// timeline like any other. Read only to carry the theme forward as a tag.
pub fn chunk_lens_handle<P: TriblePattern>(
    space: &P,
    id: Id,
) -> Option<Inline<Handle<UTF8String>>> {
    find!(h: Inline<Handle<UTF8String>>, pattern!(space, [{ id @ ctx::lens: ?h }])).min()
}

pub fn chunk_start_at<P: TriblePattern>(space: &P, id: Id) -> Option<Inline<NsTAIInterval>> {
    find!(v: Inline<NsTAIInterval>, pattern!(space, [{ id @ ctx::start_at: ?v }])).min()
}

pub fn chunk_end_at<P: TriblePattern>(space: &P, id: Id) -> Option<Inline<NsTAIInterval>> {
    find!(v: Inline<NsTAIInterval>, pattern!(space, [{ id @ ctx::end_at: ?v }])).max()
}

/// What archive message this chunk is about, if any.
pub fn chunk_about_archive_message<P: TriblePattern>(space: &P, id: Id) -> Option<Id> {
    find!(v: Id, pattern!(space, [{ id @ ctx::about_archive_message: ?v }])).min()
}

/// A chunk's extrinsic historical names. Annotation, never intrinsic state.
pub fn chunk_aliases<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    find!(v: Id, pattern!(space, [{ id @ metadata::anchor: ?v }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

pub fn all_chunk_ids<P: TriblePattern>(space: &P) -> Vec<Id> {
    find!(id: Id, pattern!(space, [{ ?id @ metadata::tag: &KIND_CHUNK_ID }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Outgoing contextual references of a chunk, ordered by `start_at`.
pub fn chunk_references<P: TriblePattern>(space: &P, id: Id) -> Vec<Id> {
    let mut children: Vec<Id> =
        find!(c: Id, pattern!(space, [{ id @ ctx::reference: ?c }])).collect();
    // Sort referenced chunks by their start_at time.
    children.sort_by_key(|child_id| {
        chunk_start_at(space, *child_id)
            .map(interval_key)
            .unwrap_or(i128::MAX)
    });
    children.dedup();
    children
}

/// The exec result this chunk is about, if it records one.
pub fn chunk_about_exec_result<P: TriblePattern>(space: &P, id: Id) -> Option<Id> {
    find!(v: Id, pattern!(space, [{ id @ ctx::about_exec_result: ?v }])).min()
}

/// A chunk's recorded times of writing (see
/// [`crate::memory::ChunkDraft::observed_at`] for what they do and don't say).
/// These sit OUTSIDE intrinsic state -- they are additive provenance, so
/// several may coexist and that multiplicity is returned rather than
/// arbitrated.
pub fn chunk_observed_at<P: TriblePattern>(space: &P, id: Id) -> Vec<Inline<NsTAIInterval>> {
    find!(v: Inline<NsTAIInterval>, pattern!(space, [{ id @ metadata::created_at: ?v }]))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect()
}

// ---------------------------------------------------------------------------
// time-range helpers
// ---------------------------------------------------------------------------

pub fn format_time_range(start: Epoch, end: Epoch) -> String {
    let (y1, m1, d1, h1, mi1, s1, _) = start.to_gregorian_tai();
    let (y2, m2, d2, h2, mi2, s2, _) = end.to_gregorian_tai();
    format!(
        "{y1:04}-{m1:02}-{d1:02}T{h1:02}:{mi1:02}:{s1:02}..{y2:04}-{m2:02}-{d2:02}T{h2:02}:{mi2:02}:{s2:02}"
    )
}

pub fn fmt_epoch(e: Epoch) -> String {
    let (y, m, d, h, mi, s, _) = e.to_gregorian_tai();
    format!("{y:04}-{m:02}-{d:02}T{h:02}:{mi:02}:{s:02}")
}

pub fn epoch_from_interval(interval: Inline<NsTAIInterval>) -> Epoch {
    let (lower, _): (Epoch, Epoch) = interval.try_from_inline().unwrap();
    lower
}

pub fn epoch_end_from_interval(interval: Inline<NsTAIInterval>) -> Epoch {
    let (_, upper): (Epoch, Epoch) = interval.try_from_inline().unwrap();
    upper
}

pub fn interval_key(interval: Inline<NsTAIInterval>) -> i128 {
    let (lower, _): (Epoch, Epoch) = interval.try_from_inline().unwrap();
    lower.to_tai_duration().total_nanoseconds()
}

pub fn key_to_epoch(key: i128) -> Epoch {
    Epoch::from_tai_duration(hifitime::Duration::from_total_nanoseconds(key))
}

// ---------------------------------------------------------------------------
// cover helpers
// ---------------------------------------------------------------------------

/// What the correction register asks recall to present
/// ([`crate::schemas::memory::KIND_CORRECTION`]).
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Corrections {
    /// Chunks that stand aside from recall.
    pub aside: BTreeSet<Id>,
    /// Originals whose register has more than one head, with those heads.
    pub conflicts: Vec<(Id, Vec<Id>)>,
}

/// Read the correction register. A register belongs to a memory, so it is
/// keyed on the memory's respan root: a record naming any of its coordinates
/// joins the same register. For each, the heads (records no later record of
/// the same register follows) decide what stands. The memory, and every
/// chunk any of its records presents, stand aside unless a head presents
/// them; so does every respan of what stands aside, so moving a withdrawn
/// memory in time cannot bring it back. Nothing is chosen by clock, length
/// or id: concurrent heads all stand, and are named in `conflicts`.
pub fn corrections<P: TriblePattern>(space: &P) -> Corrections {
    let mut register = Corrections::default();
    let records = correction_records(space);
    if records.is_empty() {
        return register;
    }
    let pairs = respan_pairs(space);
    let registers = registers(&pairs, &records);
    let presented = |record: Id| -> BTreeSet<Id> {
        find!(chunk: Id, pattern!(space, [{ record @ correction::presents: ?chunk }])).collect()
    };
    let mut shown = BTreeSet::new();
    for (root, members) in &registers {
        register.aside.insert(*root);
        for &record in members {
            for chunk in presented(record) {
                register.aside.insert(respan_root_in(&pairs, chunk));
            }
        }
        let heads = register_heads(space, members);
        for &head in &heads {
            for chunk in presented(head) {
                shown.insert(respan_root_in(&pairs, chunk));
            }
        }
        if heads.len() > 1 {
            register
                .conflicts
                .push((*root, heads.into_iter().collect()));
        }
    }
    register.aside.retain(|chunk| !shown.contains(chunk));
    register.conflicts.sort();
    // A respan is the same memory over other coordinates.
    let mut frontier: Vec<Id> = register.aside.iter().copied().collect();
    while let Some(older) = frontier.pop() {
        for &(newer, _) in pairs.iter().filter(|(_, o)| *o == older) {
            if register.aside.insert(newer) {
                frontier.push(newer);
            }
        }
    }
    register
}

/// The heads of the register `of` belongs to (its respan root's): what
/// recall presents for that memory now. Empty when it was never corrected.
pub fn correction_heads<P: TriblePattern>(space: &P, of: Id) -> BTreeSet<Id> {
    let pairs = respan_pairs(space);
    let root = respan_root_in(&pairs, of);
    let records = correction_records(space);
    registers(&pairs, &records)
        .get(&root)
        .map(|members| register_heads(space, members))
        .unwrap_or_default()
}

/// Every correction record and the original it names.
fn correction_records<P: TriblePattern>(space: &P) -> Vec<(Id, Id)> {
    find!(
        (record: Id, of: Id),
        pattern!(space, [{ ?record @ metadata::tag: &KIND_CORRECTION, correction::of: ?of }])
    )
    .collect()
}

/// The records grouped by the respan root of the original they name.
fn registers(pairs: &[(Id, Id)], records: &[(Id, Id)]) -> HashMap<Id, BTreeSet<Id>> {
    let mut registers: HashMap<Id, BTreeSet<Id>> = HashMap::new();
    for &(record, of) in records {
        registers
            .entry(respan_root_in(pairs, of))
            .or_default()
            .insert(record);
    }
    registers
}

/// The members of one register that no other member follows.
fn register_heads<P: TriblePattern>(space: &P, members: &BTreeSet<Id>) -> BTreeSet<Id> {
    let followed: BTreeSet<Id> = members
        .iter()
        .flat_map(|&record| {
            find!(earlier: Id, pattern!(space, [{ record @ correction::after: ?earlier }]))
                .collect::<Vec<_>>()
        })
        .filter(|earlier| members.contains(earlier))
        .collect();
    members.difference(&followed).copied().collect()
}

/// The memory `id` is, before any respan moved it: follow identical-text
/// respans back to a chunk that respans nothing (the least, if a merge
/// left two).
pub fn respan_root<P: TriblePattern>(space: &P, id: Id) -> Id {
    respan_root_in(&respan_pairs(space), id)
}

fn respan_root_in(pairs: &[(Id, Id)], id: Id) -> Id {
    let mut root = id;
    let mut seen = BTreeSet::from([id]);
    while let Some(&(_, older)) = pairs
        .iter()
        .filter(|(newer, older)| *newer == root && !seen.contains(older))
        .min_by_key(|(_, older)| *older)
    {
        seen.insert(older);
        root = older;
    }
    root
}

/// What a chunk says: its text, or its picture when it has no text. A respan
/// is the same memory only when this is identical.
fn chunk_content<P: TriblePattern>(space: &P, id: Id) -> Option<[u8; 32]> {
    chunk_summary_handle(space, id)
        .map(|h| h.raw)
        .or_else(|| chunk_image_handle(space, id).map(|h| h.raw))
}

/// Every respan as `(newer, older)`: a chunk superseding another with the
/// identical text or picture. Any other supersedes edge (a different text,
/// the old comb's history) means nothing here.
fn respan_pairs<P: TriblePattern>(space: &P) -> Vec<(Id, Id)> {
    find!(
        (newer: Id, older: Id),
        pattern!(space, [{
            ?newer @ metadata::tag: &KIND_CHUNK_ID,
            metadata::supersedes: ?older,
        }])
    )
    .filter(|(newer, older)| {
        let newer = chunk_content(space, *newer);
        newer.is_some() && newer == chunk_content(space, *older)
    })
    .collect()
}

/// `id`'s place in time as recall shows it: `id` itself, or the newest
/// respan standing in for it.
pub fn standing_respan<P: TriblePattern>(space: &P, id: Id) -> Id {
    let pairs = respan_pairs(space);
    let mut standing = id;
    let mut seen = BTreeSet::from([id]);
    while let Some(&(newer, _)) = pairs
        .iter()
        .filter(|(newer, older)| *older == standing && !seen.contains(newer))
        .max()
    {
        seen.insert(newer);
        standing = newer;
    }
    standing
}

/// Project every usable Memory span as `(start_key, end_key, id)`.
///
/// Start/end observations remain additive: the raw projected tuple is the
/// identity, so another typed value adds another span instead of invalidating
/// or silently rewriting an entity. Incomplete and backwards ranges simply do
/// not inhabit the view this renderer can use.
pub fn collect_chunk_spans<P: TriblePattern>(space: &P) -> Vec<(i128, i128, Id)> {
    let mut spans: Vec<_> = find!(
        (id: Id, start: Inline<NsTAIInterval>, end: Inline<NsTAIInterval>),
        pattern!(space, [{
            ?id @ metadata::tag: &KIND_CHUNK_ID,
            ctx::start_at: ?start,
            ctx::end_at: ?end,
        }])
    )
    .map(|(id, start, end)| (interval_key(start), interval_key(end), id))
    .filter(|(start, end, _)| start <= end)
    .collect();
    spans.sort_unstable();
    spans.dedup();

    // A respan -- `memory respan` -- is the same memory over corrected time
    // coordinates: a chunk with the IDENTICAL text that supersedes the old
    // one. The old coordinates stand aside from the temporal structure; the
    // old chunk stays in the journal and answers by id. Any other supersedes
    // edge (a different text, the old comb's history) means nothing here: the
    // one thing an edge may move is where a memory sits in time.
    let respanned: BTreeSet<Id> = respan_pairs(space)
        .into_iter()
        .map(|(_, older)| older)
        .collect();
    // The correction register: what a correction stands in for, and what an
    // earlier correction presented, stand aside the same way.
    let aside = corrections(space).aside;
    if !respanned.is_empty() || !aside.is_empty() {
        spans.retain(|(_, _, id)| !respanned.contains(id) && !aside.contains(id));
    }
    spans
}

/// Exact rendered character-cost of a chunk, loaded lazily and cached by span
/// index. This includes the leading blank line, range label, body, and their
/// newlines; `budget_chars` therefore bounds the returned string rather than
/// Conservative character-budget charge for one compact NVFP4 visual memory
/// impression (`<= 16` visual tokens * `4` chars/token). Applied uniformly when
/// a chunk carries at least one resolved visual impression so cover selection
/// stays a pure host-invariant function of the pile while preventing a wake
/// with many visual memories from silently outgrowing its window.
pub const VISUAL_IMPRESSION_BUDGET_CHARS: usize = 64;

/// Legacy cover cost estimator: counts only text / placeholder framing, without
/// visual impressions.
pub fn context_chunk_cost<B: BlobStoreGet, P: TriblePattern>(
    ws: &B,
    space: &P,
    spans: &[(i128, i128, Id)],
    cache: &mut [Option<usize>],
    i: usize,
) -> Result<usize> {
    chunk_cost(ws, space, spans, cache, i, false, None)
}

#[allow(clippy::too_many_arguments)]
fn chunk_cost<B: BlobStoreGet, P: TriblePattern>(
    ws: &B,
    space: &P,
    spans: &[(i128, i128, Id)],
    cache: &mut [Option<usize>],
    i: usize,
    raw_memory: bool,
    chunks_with_impressions: Option<&std::collections::HashSet<Id>>,
) -> Result<usize> {
    if let Some(c) = cache[i] {
        return Ok(c);
    }
    let (start, end, id) = spans[i];
    let range = format_time_range(key_to_epoch(start), key_to_epoch(end));
    // Leading blank line plus the range and its newline.
    let framing = 1usize
        .saturating_add(range.chars().count())
        .saturating_add(1);
    let carries_impression = chunks_with_impressions.is_some_and(|set| set.contains(&id));
    let body = match chunk_summary_handle(space, id) {
        Some(handle) => {
            let summary: View<str> = ws.get(handle).context("read chunk summary")?;
            let text_chars = if raw_memory {
                summary.chars().count()
            } else {
                summary.trim_end().chars().count()
            };
            Some(if carries_impression {
                text_chars.saturating_add(VISUAL_IMPRESSION_BUDGET_CHARS)
            } else {
                text_chars
            })
        }
        None if chunk_image_handle(space, id).is_some() => {
            let placeholder = format!("[image memory @ {range}]").chars().count();
            Some(if carries_impression {
                placeholder.max(VISUAL_IMPRESSION_BUDGET_CHARS)
            } else {
                placeholder
            })
        }
        None => None,
    };
    let c = body.map_or(framing, |chars| {
        framing.saturating_add(chars).saturating_add(1)
    });
    cache[i] = Some(c);
    Ok(c)
}

/// Default cosine cutoff for `--filter`/`--remove` eligibility. It was chosen
/// in the gap of the nomic score distribution on this pile (matched chunks
/// ~0.62–0.73, unrelated ~0.40–0.52). WeMM cosines are not calibrated against
/// it: in the WeMM gates relevant items scored ~0.70–0.79 and unrelated ones
/// ~0.20–0.31, so it still falls between them there, but it is a convention,
/// not a measured threshold. Override per call with `--sim-threshold <f>`.
pub const DEFAULT_SIM_THRESHOLD: f32 = 0.55;

/// A query's scores by meaning, per chunk that has them, or `None` when no
/// semantic index answers and exact BM25 stands in. Asked only when a score is
/// needed, so a scorer may bind a model on its first call. Scores are
/// non-negative, as BM25's are.
pub type Semantic<'a> = dyn FnMut(&str) -> Result<Option<HashMap<Id, f32>>> + 'a;

/// Rebuild the exact lexical view from the frozen maintained Memory facts.
/// BM25 is query-time machinery, not durable journal state: there is no stale
/// index entity to arbitrate and every text journal entry among `chunks`
/// participates in this one scored postings walk. Each of `chunks` that has a
/// summary must be readable: a caller that leaves out a memory whose text has
/// not arrived passes the chunks it kept ([`render_cover_report`]), one that
/// wants the miss to surface passes [`all_chunk_ids`] (`memory search`).
pub fn lexical_relevance_scores<B: BlobStoreGet, P: TriblePattern>(
    space: &P,
    reader: &B,
    query: &str,
    chunks: &[Id],
) -> Result<HashMap<Id, f32>> {
    let mut builder = BM25Builder::new();
    for &chunk in chunks {
        let Some(handle) = chunk_summary_handle(space, chunk) else {
            continue;
        };
        let summary: View<str> = reader
            .get(handle)
            .with_context(|| format!("read Memory chunk {chunk:x} for lexical search"))?;
        builder.insert(chunk, hash_tokens(summary.as_ref()));
    }
    Ok(builder
        .build()
        .query_multi(&hash_tokens(query))
        .into_iter()
        .filter_map(|(doc, score)| Some((doc.try_from_inline().ok()?, score)))
        .collect())
}

/// Per-chunk relevance scores for `memory context --about`: by meaning when the
/// [`Semantic`] scorer answers, else exact lexical BM25. Both are non-negative.
/// The scores choose between recollections with identical temporal coverage;
/// they never participate in structural refinement. `lexical` are the chunks
/// BM25 reads, as in [`lexical_relevance_scores`].
pub fn about_relevance_scores<B, P>(
    space: &P,
    reader: &B,
    query: &str,
    lexical: &[Id],
    semantic: &mut Semantic<'_>,
) -> Result<HashMap<Id, f32>>
where
    B: BlobStoreGet,
    P: TriblePattern,
{
    match semantic(query)? {
        Some(scores) => Ok(scores),
        None => lexical_relevance_scores(space, reader, query, lexical),
    }
}

/// [`about_relevance_scores`]'s semantic half, asked ahead of a render
/// (spawn scores its tint before Orient's wake renders the cover): `None`
/// without asking when no exact span holds more than one recollection,
/// since `--about` can then choose nothing and the render would never bind
/// a model for it either.
pub fn about_scores_if_choice<P: TriblePattern>(
    space: &P,
    query: &str,
    semantic: &mut Semantic<'_>,
) -> Result<Option<HashMap<Id, f32>>> {
    let raw_spans = collect_chunk_spans(space);
    if !recollection_classes(&raw_spans)
        .1
        .iter()
        .any(|class| class.len() > 1)
    {
        return Ok(None);
    }
    semantic(query)
}

/// Per-chunk positive-similarity scores for `--filter`/`--remove` ELIGIBILITY,
/// using the SAME scoring as `--about`. With semantic scores, a chunk the index
/// has no row for falls back to its exact lexical score if it has text; a
/// wordless image without a row cannot be scored at all and is returned in the
/// second value, which the caller keeps fail-open and warns about, so the
/// guardrail use of `--remove` never *silently* leaks an unassessable chunk.
/// Without semantic scores every chunk gets BM25 normalized to a fraction of
/// the top score, so the [0,1] threshold still means something; a chunk absent
/// from the postings scored a genuine 0.
///
/// Scores are POSITIVE similarity to the query (the reliable direction).
/// `--remove` negates in the RETRIEVAL LOGIC (drop the high-match chunks), never
/// by embedding a negated query. `universe` is the exact set of chunks that can
/// appear in the cover, so the unscorable warning never lists chunks that could
/// never surface anyway. `lexical` are the chunks BM25 reads, as in
/// [`lexical_relevance_scores`].
pub fn eligibility_scores<B, P>(
    space: &P,
    reader: &B,
    query: &str,
    universe: &[Id],
    lexical: &[Id],
    semantic: &mut Semantic<'_>,
) -> Result<(HashMap<Id, f32>, Vec<Id>)>
where
    B: BlobStoreGet,
    P: TriblePattern,
{
    let semantic = semantic(query)?;
    let lexical = lexical_relevance_scores(space, reader, query, lexical)?;
    let lexical_max = lexical.values().copied().fold(0.0_f32, f32::max).max(1e-6);
    let lexical_score = |chunk: &Id| lexical.get(chunk).map_or(0.0, |score| score / lexical_max);
    let Some(semantic) = semantic else {
        let scores = universe.iter().map(|id| (*id, lexical_score(id))).collect();
        return Ok((scores, Vec::new()));
    };
    let mut scores = HashMap::new();
    let mut unscorable = Vec::new();
    for &chunk in universe {
        if let Some(&score) = semantic.get(&chunk) {
            scores.insert(chunk, score);
        } else if chunk_summary_handle(space, chunk).is_some() {
            scores.insert(chunk, lexical_score(&chunk));
        } else {
            unscorable.push(chunk);
        }
    }
    Ok((scores, unscorable))
}

/// Parsed options for [`render_cover`] — the same knobs `memory context`
/// accepts, already parsed from argv by the caller.
pub struct CoverOpts {
    /// CHARACTER budget for the cover.
    pub budget_chars: usize,
    /// Fixed CHARACTER-equivalent cost charged for each selected chunk by the
    /// consumer (framing, tokenization, or other per-chunk overhead). This is
    /// selection accounting only: stored summaries retain their intrinsic
    /// character lengths and rendered cover text is unchanged.
    pub chunk_overhead: usize,
    /// Preserve selected text bytes for raw wake pairs. Cost counts all raw
    /// characters, retaining the conservative cover framing charge. Image
    /// entries keep their existing placeholder and ordinary recall command.
    pub raw_memory: bool,
    /// `--about <query>`: choose the most relevant recollection whenever
    /// multiple memories have identical temporal coverage.
    pub about: Option<String>,
    /// Prefer this explicit writer among comparable recollections in a successor wake.
    pub preferred_author: Option<Id>,
    /// Minimum finished bucket level (`sealed_level`) kept neutral (ignoring
    /// `about` and `preferred_author`) so residents share an identical prefix.
    /// `None` tints all buckets; `Some(1)` keeps older finished buckets
    /// (`level >= 1`) neutral while leaving `level == 0` and open personal;
    /// `Some(0)` keeps all finished buckets (`level >= 0`) neutral.
    pub neutral_sealed_min_level: Option<u32>,
    /// `--filter <query>`: keep ONLY chunks whose similarity exceeds the threshold.
    pub filter: Option<String>,
    /// `--remove <query>`: the anti-filter — drop chunks whose similarity exceeds it.
    pub remove: Option<String>,
    /// Cosine cutoff for `--filter`/`--remove` eligibility.
    pub sim_threshold: f32,
    /// `--tag <tag>` (repeatable): keep ONLY memories carrying every one of
    /// these tags. Crisp, where `--filter` is fuzzy: a memory carries a tag or
    /// it does not. Names are trimmed and lowercased, as `memory create --tag`
    /// writes them.
    pub tags: Vec<String>,
    /// `--without-tag <tag>` (repeatable): drop memories carrying any of these.
    pub without_tags: Vec<String>,
}

impl CoverOpts {
    /// Plain recollection: no semantic gating or substitution.
    pub fn plain(budget_chars: usize) -> Self {
        CoverOpts {
            budget_chars,
            chunk_overhead: 0,
            raw_memory: false,
            about: None,
            preferred_author: None,
            neutral_sealed_min_level: None,
            filter: None,
            remove: None,
            sim_threshold: DEFAULT_SIM_THRESHOLD,
            tags: Vec::new(),
            without_tags: Vec::new(),
        }
    }
}

/// A point memory lasts one journal moment when its endpoints are compared
/// with an ideal slot; otherwise its temporal density would be exactly zero.
const MOMENT_NS: i128 = (crate::memory::MOMENT_SECONDS * 1_000_000_000.0) as i128;

/// Gaps longer than one quarter of the currently available life which no
/// selected memory overlaps.
///
/// This is an instrument, never an admission rule: recollection remains the
/// pure projection of [`select_recollection_cut`]. A reported silent era points to missing
/// coarse support for the comb to improve. Overlapping selected memories are
/// unioned before gaps are measured.
pub fn silent_life_quarters(spans: &[(i128, i128, Id)], cover: &[usize]) -> Vec<(i128, i128)> {
    let (Some(earliest), Some(latest)) = (
        spans.iter().map(|span| span.0).min(),
        spans.iter().map(|span| span.1).max(),
    ) else {
        return Vec::new();
    };
    let life = latest.saturating_sub(earliest);
    if life <= 0 {
        return Vec::new();
    }

    let mut selected: Vec<(i128, i128)> = cover
        .iter()
        .map(|&i| {
            let span = spans
                .get(i)
                .unwrap_or_else(|| panic!("cover index {i} is outside {} spans", spans.len()));
            (span.0.max(earliest), span.1.min(latest))
        })
        .filter(|(start, end)| end > start)
        .collect();
    selected.sort_unstable();

    let threshold = life / 4;
    let mut silent = Vec::new();
    let mut cursor = earliest;
    for (start, end) in selected {
        if start > cursor && start.saturating_sub(cursor) > threshold {
            silent.push((cursor, start));
        }
        cursor = cursor.max(end);
        if cursor >= latest {
            break;
        }
    }
    if latest.saturating_sub(cursor) > threshold {
        silent.push((cursor, latest));
    }
    silent
}

/// Collapse memories which are interchangeable to the temporal sampler into
/// one structural position.
///
/// Recollection has one axis: chronological memories, tagged or not. Exact equality
/// of `(start, end)` is therefore the strongest possible structural
/// equivalence. Every member is later assigned the class's conservative
/// maximum rendered charge, so substituting its prose cannot alter the ideal
/// slot or its contribution to a silent-stretch diagnostic. Content, intrinsic
/// id, and an individual member's rendered size deliberately do not split the
/// class.
///
/// The structural id is the least member id. It exists only as a stable final
/// tie-break for the sampler; the id of the recollection eventually
/// rendered is selected separately.
fn recollection_classes(
    raw_spans: &[(i128, i128, Id)],
) -> (Vec<(i128, i128, Id)>, Vec<Vec<usize>>) {
    let mut order: Vec<usize> = (0..raw_spans.len()).collect();
    order.sort_by(|&a, &b| {
        raw_spans[a]
            .0
            .cmp(&raw_spans[b].0)
            .then(raw_spans[a].1.cmp(&raw_spans[b].1))
            .then(raw_spans[a].2.cmp(&raw_spans[b].2))
    });

    let mut spans = Vec::new();
    let mut members: Vec<Vec<usize>> = Vec::new();
    for raw in order {
        let (start, end, id) = raw_spans[raw];
        if spans
            .last()
            .is_some_and(|&(class_start, class_end, _)| class_start == start && class_end == end)
        {
            members.last_mut().expect("class exists").push(raw);
        } else {
            spans.push((start, end, id));
            members.push(vec![raw]);
        }
    }
    (spans, members)
}

/// Conservative charge of one structural position. A contextual substitution
/// must not change whether a split fits, so the whole equivalence class is
/// charged at its largest member rather than at the currently selected prose.
#[allow(clippy::too_many_arguments)]
fn recollection_class_cost<B: BlobStoreGet, P: TriblePattern>(
    reader: &B,
    space: &P,
    raw_spans: &[(i128, i128, Id)],
    raw_costs: &mut [Option<usize>],
    classes: &[Vec<usize>],
    class_costs: &mut [Option<usize>],
    class: usize,
    raw_memory: bool,
    chunks_with_impressions: Option<&std::collections::HashSet<Id>>,
) -> Result<usize> {
    if let Some(cost) = class_costs[class] {
        return Ok(cost);
    }
    let mut cost = 0;
    for &raw in &classes[class] {
        cost = cost.max(chunk_cost(
            reader,
            space,
            raw_spans,
            raw_costs,
            raw,
            raw_memory,
            chunks_with_impressions,
        )?);
    }
    class_costs[class] = Some(cost);
    Ok(cost)
}

/// The first journal observation of each exact-span structural class.
///
/// A range says what period a memory recalls; `created_at` says when it was
/// written, by the author's clock. Historical replay must use the latter or a
/// summary written today about an old month appears before it existed. It is
/// not when the memory reached another host, and older memories written over
/// an explicit range carry that range's end, so those still appear too early.
/// Memories without an observation fall back to their range end, and the count
/// is returned so that approximation remains visible.
fn recollection_class_observations<P: TriblePattern>(
    space: &P,
    raw_spans: &[(i128, i128, Id)],
    classes: &[Vec<usize>],
) -> (Vec<i128>, usize) {
    let mut raw_ids: Vec<Id> = raw_spans.iter().map(|&(_, _, id)| id).collect();
    raw_ids.sort_unstable();
    raw_ids.dedup();
    let raw_id_set = triblespace::core::query::sortedsliceconstraint::SortedSlice::new_unchecked(&raw_ids);
    let mut first_by_id: HashMap<Id, i128> = HashMap::new();
    for (id, observed) in find!(
        (id: Id, observed: Inline<NsTAIInterval>),
        and!(
            raw_id_set.has(id),
            pattern!(space, [{ ?id @ metadata::created_at: ?observed }])
        )
    ) {
        let observed = interval_key(observed);
        first_by_id
            .entry(id)
            .and_modify(|first| *first = (*first).min(observed))
            .or_insert(observed);
    }

    let mut missing = 0usize;
    let observations = classes
        .iter()
        .map(|members| {
            let mut observed = None;
            for &raw in members {
                if let Some(at) = first_by_id.get(&raw_spans[raw].2).copied() {
                    observed = Some(observed.map_or(at, |first: i128| first.min(at)));
                }
            }
            observed.unwrap_or_else(|| {
                missing += 1;
                members
                    .iter()
                    .map(|&raw| raw_spans[raw].1)
                    .min()
                    .unwrap_or(0)
            })
        })
        .collect();
    (observations, missing)
}

/// Pick one recollection for a structural position. Eligibility is decided
/// before contextual ranking, so a preference cannot hide a span by choosing
/// a filtered-out alternative when an eligible one exists. The successor's
/// author preference and the topic score decide before length does.
///
/// With nothing asked for, the longest telling stands: the member with the
/// largest `costs` entry, the measure [`recollection_class_cost`] charges the
/// whole class by, so the text shown is the one already paid for (unless the
/// longest member is not eligible). A short stub or a placeholder then does
/// not stand in front of the full telling. Equal costs tie by intrinsic id for
/// byte-stable output, whatever order the members were merged in.
///
/// It is a neutral choice between coexisting tellings, not a verdict: no clock
/// and no relation between them is read, and every telling stays in the
/// journal under its own id. Length is not merit. A concise correction can
/// still lose to the longer text it corrects, and so does a short rewrite of a
/// long handover, however often it is written.
fn select_recollection(
    raw_spans: &[(i128, i128, Id)],
    members: &[usize],
    costs: &[usize],
    about_scores: Option<&HashMap<Id, f32>>,
    eligible: &[bool],
    authored: Option<&BTreeSet<Id>>,
) -> usize {
    let has_eligible = members.iter().any(|&raw| eligible[raw]);
    members
        .iter()
        .copied()
        .filter(|&raw| !has_eligible || eligible[raw])
        .max_by(|&a, &b| {
            let rank = |raw: usize| {
                let id = &raw_spans[raw].2;
                let own = authored.is_some_and(|authored| authored.contains(id));
                let topic = about_scores
                    .and_then(|scores| scores.get(id))
                    .copied()
                    .unwrap_or(0.0);
                (own, topic)
            };
            let (a_own, a_topic) = rank(a);
            let (b_own, b_topic) = rank(b);
            a_own
                .cmp(&b_own)
                .then_with(|| a_topic.total_cmp(&b_topic))
                .then_with(|| costs[a].cmp(&costs[b]))
                // `max_by` should select the lexicographically least id on a
                // tie, hence the deliberately reversed id comparison.
                .then_with(|| raw_spans[b].2.cmp(&raw_spans[a].2))
        })
        .expect("a recollection class is never empty")
}

/// One step of a historical replay, using when memories actually joined the
/// journal rather than pretending a later-written summary always existed.
#[derive(Clone, Debug)]
pub struct ReplayRow {
    pub observed_now: i128,
    pub semantic_now: i128,
    pub chunks: usize,
    pub used: usize,
    pub silent_life_quarters: Vec<(i128, i128)>,
    pub kept: usize,
    pub prev_used: usize,
    pub first: Option<(i128, i128)>,
    pub changed_at: Option<(i128, i128)>,
    pub unobserved_classes: usize,
    /// Whether the emitted cover differed from the previous replay step.
    pub cover_changed: bool,
    /// Characters reused from the previous step's single-head sealed boundary
    /// (`[prev_finished]`), or `0` if that prefix did not match.
    pub sealed_single_kept: usize,
    /// Characters reused from the deepest matching boundary in the previous
    /// step's per-level sealed boundaries, or `0` if none matched.
    pub sealed_multi_kept: usize,
    /// Number of distinct sealed bucket boundaries on this step's cover.
    pub sealed_boundaries: usize,
}

/// One replay sampling quantum: about 4.55 hours, historically the resident's
/// working-quarter cadence. This is measurement cadence only, never a boundary
/// in the recollection algorithm.
pub const REPLAY_QUANTUM_NS: i128 = (1i128 << 14) * 1_000_000_000;

/// Replay the recollection over the pile's observation history.
pub fn replay_cover<B: BlobStoreGet, P: TriblePattern>(
    space: &P,
    ws: &B,
    budget_chars: usize,
    chunk_overhead: usize,
    steps: usize,
    step_units: i128,
) -> Result<Vec<ReplayRow>> {
    let raw_spans = collect_chunk_spans(space);
    let (spans, classes) = recollection_classes(&raw_spans);
    let (observed_at, unobserved_classes) =
        recollection_class_observations(space, &raw_spans, &classes);
    let mut rows = Vec::new();
    let Some(latest_observation) = observed_at.iter().copied().max() else {
        return Ok(rows);
    };
    let chunks_with_impressions = crate::memory::chunks_with_visual_impression(space);
    let mut raw_costs: Vec<Option<usize>> = vec![None; raw_spans.len()];
    let mut class_costs: Vec<Option<usize>> = vec![None; spans.len()];
    let mut costs = Vec::with_capacity(spans.len());
    for i in 0..spans.len() {
        costs.push(
            recollection_class_cost(
                ws,
                space,
                &raw_spans,
                &mut raw_costs,
                &classes,
                &mut class_costs,
                i,
                false,
                Some(&chunks_with_impressions),
            )?
            .saturating_add(chunk_overhead),
        );
    }
    let step_ns = step_units.max(1) * REPLAY_QUANTUM_NS;
    let mut previous: Vec<usize> = Vec::new();
    let mut prev_used = 0usize;
    let mut prev_finished = 0usize;
    let mut prev_boundaries: Vec<usize> = Vec::new();
    for k in (0..=steps).rev() {
        let point = latest_observation - (k as i128) * step_ns;
        let mut map: Vec<usize> = Vec::new();
        let mut sub: Vec<(i128, i128, Id)> = Vec::new();
        let mut sub_costs = Vec::new();
        for (i, s) in spans.iter().enumerate() {
            if observed_at[i] <= point {
                map.push(i);
                sub.push(*s);
                sub_costs.push(costs[i]);
            }
        }
        let Some(semantic_now) = sub.iter().map(|s| s.1).max() else {
            continue;
        };
        let cut = select_recollection_cut(&sub, &sub_costs, &vec![true; sub.len()], budget_chars);
        let silent_life_quarters = silent_life_quarters(&sub, &cut.cover);
        let cover: Vec<usize> = cut.cover.iter().map(|&j| map[j]).collect();
        let mut kept = 0usize;
        let mut changed_at = None;
        for (n, (a, b)) in cover.iter().zip(previous.iter()).enumerate() {
            if a != b {
                changed_at = Some((spans[*a].0, spans[*a].1));
                break;
            }
            kept = kept.saturating_add(costs[*a]);
            if n + 1 == previous.len() && cover.len() > previous.len() {
                changed_at = Some((spans[cover[n + 1]].0, spans[cover[n + 1]].1));
            }
        }
        if changed_at.is_none() && previous.is_empty() {
            changed_at = cover.first().map(|&i| (spans[i].0, spans[i].1));
        }
        let cover_changed = cover != previous;
        let prefix_match_chars = |boundary: usize| -> Option<usize> {
            if boundary == 0 || boundary > previous.len() || boundary > cover.len() {
                return None;
            }
            if cover[..boundary] == previous[..boundary] {
                Some(
                    cover[..boundary]
                        .iter()
                        .fold(0usize, |acc, &i| acc.saturating_add(costs[i])),
                )
            } else {
                None
            }
        };
        let sealed_single_kept = prefix_match_chars(prev_finished).unwrap_or(0);
        let sealed_multi_kept = prev_boundaries
            .iter()
            .rev()
            .find_map(|&b| prefix_match_chars(b))
            .unwrap_or(0);
        let boundaries = cut.sealed_boundaries();
        rows.push(ReplayRow {
            observed_now: point,
            semantic_now,
            chunks: cover.len(),
            used: cut.used,
            silent_life_quarters,
            kept,
            prev_used,
            first: cover.first().map(|&i| (spans[i].0, spans[i].1)),
            changed_at,
            unobserved_classes,
            cover_changed,
            sealed_single_kept,
            sealed_multi_kept,
            sealed_boundaries: boundaries.len(),
        });
        previous = cover;
        prev_used = cut.used;
        prev_finished = cut.finished;
        prev_boundaries = boundaries;
    }
    Ok(rows)
}

// ---------------------------------------------------------------------------
// the render
// ---------------------------------------------------------------------------

/// Exact charged cover text plus non-cover diagnostics. Diagnostics must not be
/// inserted into the stored cover or counted as selected-memory framing.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverReport {
    pub text: String,
    pub diagnostics: Vec<String>,
    /// The selected recollections in emitted order, each exactly as `text`
    /// renders it. Written by the same loop that writes `text`, so a consumer
    /// that needs the cover as recall pairs reads the one selection rather
    /// than re-parsing (and possibly disagreeing with) its printed form.
    pub entries: Vec<CoverEntry>,
    /// Number of spanned memory chunks omitted before selection because their
    /// summary blob was not resident in this snapshot.
    pub unavailable_summaries: usize,
}

/// One deterministically resolved compact NVFP4 visual impression attached to
/// a selected [`CoverEntry`], carrying only handles and metadata (never raw
/// bytes or base64).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverVisualImpression {
    pub model_root: Id,
    pub payload: crate::memory::ImageHandle,
    pub source_image: Option<crate::memory::ImageHandle>,
    pub codec_version: String,
    pub origin: String,
}

/// One selected recollection of a [`CoverReport`].
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CoverEntry {
    /// Start of the range line, `YYYY-MM-DDTHH:MM:SS` (TAI).
    pub start: String,
    /// End of the range line, `YYYY-MM-DDTHH:MM:SS` (TAI).
    pub end: String,
    /// The selected memory itself (its exact-span class's representative).
    pub chunk: Id,
    /// The recall that prints `body`, and resolves to exactly `chunk`:
    /// `memory raw <id>` for exact text in raw mode; otherwise
    /// `memory <from>..<to>` when `memory`'s own range lookup, applied to the
    /// printed range, selects `chunk`; otherwise `memory <id>`. A range is
    /// printed at second resolution and looked up by best overlap, so it can
    /// name a different memory: always for a point (an instant overlaps
    /// nothing, and its widening loses to a one-second memory), and for any
    /// range with sub-second endpoints or an exact-span twin with a smaller id.
    pub recall: String,
    /// The line(s) printed under the range: the summary without trailing
    /// whitespace (unchanged bytes in raw mode), or the `[image memory @ <range>]` placeholder. `None` when
    /// the chosen chunk has neither, in which case only the range is printed.
    pub body: Option<String>,
    /// Whether it stands in a finished piece ([`RecollectionCut::finished`]).
    /// Such entries lead the cover and stay as they are between wakes, so a
    /// consumer can keep them as one prefix.
    pub sealed: bool,
    /// Bucket level (`0` = youngest finished bucket, larger = older/coarser
    /// bucket) for a finished entry, or `None` for an open-piece entry.
    /// Always `Some(_)` iff `sealed` is `true`, and non-increasing across
    /// the leading sealed entries.
    pub sealed_level: Option<u32>,
    /// Deterministically resolved NVFP4 visual impressions for this chunk
    /// (at most one per `model_root`, sorted by `model_root`). Empty when none
    /// exist or none are readable.
    pub visual_impressions: Vec<CoverVisualImpression>,
}

fn unscorable_warning(label: &str, unscorable: &[Id]) -> Option<String> {
    if unscorable.is_empty() {
        return None;
    }
    let ids: Vec<String> = unscorable.iter().map(|id| format!("{id:x}")).collect();
    Some(format!(
        "memory: {} unindexed chunk(s) not scorable for {label} — kept (fail-open); \
         `faculties maintain` makes them filterable: {}",
        unscorable.len(),
        ids.join(", ")
    ))
}

/// Legacy text-only entrypoint: retain its stderr diagnostics and byte framing.
pub fn render_cover<B, P>(
    space: &P,
    reader: &B,
    opts: &CoverOpts,
    semantic: &mut Semantic<'_>,
) -> Result<String>
where
    B: BlobStoreGet,
    P: TriblePattern,
{
    let report = render_cover_report(space, reader, opts, semantic)?;
    for diagnostic in report.diagnostics {
        eprintln!("{diagnostic}");
    }
    Ok(report.text)
}

/// Render using the same sampler, with fail-open warnings returned explicitly.
pub fn render_cover_report<B, P>(
    space: &P,
    reader: &B,
    opts: &CoverOpts,
    semantic: &mut Semantic<'_>,
) -> Result<CoverReport>
where
    B: BlobStoreGet,
    P: TriblePattern,
{
    use std::fmt::Write as _;

    let budget_chars = opts.budget_chars;
    let chunk_overhead = opts.chunk_overhead;
    let about = opts.about.as_deref();
    let filter_q = opts.filter.as_deref();
    let remove_q = opts.remove.as_deref();
    let sim_threshold = opts.sim_threshold;
    // Tag names as `memory create --tag` writes them: trimmed and lowercased.
    let normalize = |names: &[String]| -> Result<BTreeSet<String>> {
        names
            .iter()
            .map(|name| {
                let name = name.trim().to_lowercase();
                anyhow::ensure!(!name.is_empty(), "memory context tag must not be empty");
                Ok(name)
            })
            .collect()
    };
    let with_tags = normalize(&opts.tags)?;
    let without_tags = normalize(&opts.without_tags)?;

    let mut diagnostics = Vec::new();
    let mut out = String::new();
    let mut raw_spans = collect_chunk_spans(space);
    // `memory <from>..<to>` resolves against every span, readable or not, so
    // the recall check below uses this whole projection, taken once here
    // rather than once per selected entry.
    let lookup_spans = raw_spans.clone();
    for (of, heads) in corrections(space).conflicts {
        diagnostics.push(format!(
            "memory context — correction conflict on {of:x}: {} concurrent corrections ({}) all stand in its place; the next `memory correct {of:x}` settles it",
            heads.len(),
            heads
                .iter()
                .map(|id| format!("{id:x}"))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    // A memory whose summary bytes have not arrived is not a candidate. Commit
    // records travel ahead of their member blobs, so a chunk written on another
    // machine is visible here while its summary is still in flight (the standing
    // belief on physical residency versus semantic validity). The open-world
    // rule applies: skip what is not here yet, say so, and render the rest. The
    // chunk stays in the journal and answers by range once its bytes land;
    // seven of them must not refuse a whole wake. Only absence is skipped:
    // bytes that are here and do not read are damage to my own history, and
    // fail the wake (wiki "Damage to my own history fails loudly").
    // Every chunk is asked, not only those with a span here: scoring by words
    // reads them all, a respanned duplicate included.
    let handles = summary_handles(space);
    let mut unresident: HashMap<Id, String> = HashMap::new();
    for (&id, &handle) in &handles {
        match reader.get::<View<str>, UTF8String>(handle) {
            Ok(_) => {}
            Err(error) if triblespace::core::repo::is_missing_blob(&error) => {
                unresident.insert(id, error.to_string());
            }
            Err(error) => {
                return Err(
                    anyhow::Error::new(error).context(format!("read Memory chunk {id:x} summary"))
                );
            }
        }
    }
    // Named are the memories the cover could have shown.
    let mut unreadable: Vec<String> = Vec::new();
    raw_spans.retain(|&(start, end, id)| match unresident.get(&id) {
        Some(error) => {
            unreadable.push(format!(
                "{} chunk {id:x} ({error})",
                format_time_range(key_to_epoch(start), key_to_epoch(end))
            ));
            false
        }
        None => true,
    });
    if !unreadable.is_empty() {
        diagnostics.push(format!(
            "memory context — {} memory(ies) skipped, text not resident in this snapshot (usually still replicating from the machine that wrote it): {}",
            unreadable.len(),
            unreadable.join(", ")
        ));
    }
    // Scoring by words reads every journal text it is given, so it is given
    // the journal less what was just left out: in a healthy snapshot that is
    // every chunk, as before.
    let lexical: Vec<Id> = all_chunk_ids(space)
        .into_iter()
        .filter(|id| !unresident.contains_key(id))
        .collect();
    if raw_spans.is_empty() {
        writeln!(out, "no memory chunks")?;
        return Ok(CoverReport {
            text: out,
            diagnostics,
            entries: Vec::new(),
            unavailable_summaries: unreadable.len(),
        });
    }
    let (spans, classes) = recollection_classes(&raw_spans);
    if spans.is_empty() {
        diagnostics.push("memory context — 0 chunk(s)".to_owned());
        return Ok(CoverReport {
            text: String::new(),
            diagnostics,
            entries: Vec::new(),
            unavailable_summaries: unreadable.len(),
        });
    }
    let n = spans.len();

    // Eligibility gates. `--filter` keeps only chunks whose positive
    // similarity to its query is ABOVE the threshold; `--remove` drops chunks
    // whose similarity is above it (an anti-filter — the negation lives in the
    // RETRIEVAL, not the query text, sidestepping embedding-negation failure).
    // These decide WHICH chunks may appear; `--about` chooses one recollection
    // inside an eligible exact-span class; the budget decides how many / how
    // coarse. A removed chunk must never be emitted at any granularity
    // (enforced by gating the selected cover below). Both compose with each
    // other and with `--about`.
    //
    // `--tag` and `--without-tag` are the crisp gates beside them: a memory
    // carries a tag or it does not, so no score and no threshold. A tag is
    // matched by its NAME, as `memory tag <tag>` matches it: the `metadata::tag`
    // edge reaches an entity whose `metadata::name` is exactly the normalized
    // text, compared by content handle inside the pattern. Every gate must
    // pass, so repeated `--tag`s intersect (AND, like `--filter` with
    // `--remove`) and any one `--without-tag` excludes.
    let carrying = |name: &str| -> BTreeSet<Id> {
        let name: Inline<Handle<UTF8String>> = name.to_owned().to_blob().get_handle();
        find!(
            chunk: Id,
            pattern!(space, [
                { ?chunk @ metadata::tag: &KIND_CHUNK_ID, metadata::tag: _?tag },
                { _?tag @ metadata::name: name },
            ])
        )
        .collect()
    };
    let mut required: Option<BTreeSet<Id>> = None;
    for name in &with_tags {
        let tagged = carrying(name);
        required = Some(match required {
            Some(kept) => kept.intersection(&tagged).copied().collect(),
            None => tagged,
        });
    }
    let excluded: BTreeSet<Id> = without_tags
        .iter()
        .flat_map(|name| carrying(name))
        .collect();
    let tag_eligible =
        |id: &Id| required.as_ref().is_none_or(|kept| kept.contains(id)) && !excluded.contains(id);
    // The scored gates assess only what the crisp gates let through: that is
    // the exact set of chunks that can still appear, so an unscorable warning
    // never names a memory the tags already ruled out.
    let universe: Vec<Id> = raw_spans
        .iter()
        .map(|s| s.2)
        .filter(|id| tag_eligible(id))
        .collect();
    let filter_elig = match filter_q {
        Some(q) => Some(eligibility_scores(
            space, reader, q, &universe, &lexical, semantic,
        )?),
        None => None,
    };
    let remove_elig = match remove_q {
        Some(q) => Some(eligibility_scores(
            space, reader, q, &universe, &lexical, semantic,
        )?),
        None => None,
    };
    // Fail-open honesty: unindexed, un-lexically-scorable chunks can't be
    // assessed, so they are KEPT — but say so loudly, because for the
    // intimate-exclusion use of `--remove` a silent keep would LEAK.
    for (label, elig) in [("--filter", &filter_elig), ("--remove", &remove_elig)] {
        if let Some((_, unscorable)) = elig {
            if let Some(warning) = unscorable_warning(label, unscorable) {
                diagnostics.push(warning);
            }
        }
    }
    let eligible_id = |id: Id| -> bool {
        if !tag_eligible(&id) {
            return false;
        }
        if let Some((scores, _)) = &filter_elig {
            if let Some(v) = scores.get(&id) {
                if *v <= sim_threshold {
                    return false;
                }
            }
            // unscorable → fail-open KEEP (warned above)
        }
        if let Some((scores, _)) = &remove_elig {
            if let Some(v) = scores.get(&id) {
                if *v > sim_threshold {
                    return false;
                }
            }
            // unscorable (absent from map) → fail-open KEEP
        }
        true
    };

    let member_eligible: Vec<bool> = raw_spans.iter().map(|span| eligible_id(span.2)).collect();
    let class_eligible: Vec<bool> = classes
        .iter()
        .map(|members| members.iter().any(|&raw| member_eligible[raw]))
        .collect();

    // Topic similarity chooses one member of an exact-span class. The
    // sampler still receives the same spans, costs and eligibility.
    let about_scores = if classes.iter().any(|class| class.len() > 1) {
        about
            .map(|query| about_relevance_scores(space, reader, query, &lexical, semantic))
            .transpose()?
    } else {
        // With no structural alternatives there is nothing context may choose.
        // In particular, do not bind a model for a guaranteed no-op.
        None
    };
    let chunks_with_impressions = crate::memory::chunks_with_visual_impression(space);
    // The recollection. Cost is the exact-span class's conservative character
    // count plus consumer overhead, once per selected memory.
    let mut raw_costs: Vec<Option<usize>> = vec![None; raw_spans.len()];
    let mut class_costs: Vec<Option<usize>> = vec![None; n];
    let mut costs = Vec::with_capacity(n);
    for i in 0..n {
        costs.push(
            recollection_class_cost(
                reader,
                space,
                &raw_spans,
                &mut raw_costs,
                &classes,
                &mut class_costs,
                i,
                opts.raw_memory,
                Some(&chunks_with_impressions),
            )?
            .saturating_add(chunk_overhead),
        );
    }
    // Charging the classes measured every member, so the representative is
    // chosen by the figures its class was charged from.
    let member_costs: Vec<usize> = raw_costs
        .into_iter()
        .map(|cost| cost.expect("every member was measured for its class"))
        .collect();
    // Only touch the preferred writer's indexed facts, once per render.
    let authored: Option<BTreeSet<Id>> = opts.preferred_author.map(|author| {
        find!(id: Id, pattern!(space, [{
            ?id @ metadata::tag: &KIND_CHUNK_ID,
            archive::author: author,
        }]))
        .collect()
    });
    let representatives: Vec<usize> = classes
        .iter()
        .map(|members| {
            select_recollection(
                &raw_spans,
                members,
                &member_costs,
                about_scores.as_ref(),
                &member_eligible,
                authored.as_ref(),
            )
        })
        .collect();
    let neutral_representatives: Option<Vec<usize>> = opts.neutral_sealed_min_level.map(|_| {
        classes
            .iter()
            .map(|members| {
                select_recollection(
                    &raw_spans,
                    members,
                    &member_costs,
                    None,
                    &member_eligible,
                    None,
                )
            })
            .collect()
    });
    let preferred: Option<Vec<_>> = authored.as_ref().filter(|ids| !ids.is_empty()).map(|ids| {
        representatives
            .iter()
            .map(|&raw| ids.contains(&raw_spans[raw].2))
            .collect()
    });
    let cut = fill::select_recollection_cut_with_preference(
        &spans,
        &costs,
        &class_eligible,
        budget_chars,
        preferred.as_deref(),
        opts.neutral_sealed_min_level,
    );
    let used = cut.used;
    let finished = cut.finished;
    let finished_levels = cut.finished_levels;
    let cover = cut.cover;
    let rep_at = |at: usize, class_idx: usize| -> usize {
        let neutral = finished_levels.get(at).is_some_and(|&level| {
            opts.neutral_sealed_min_level
                .is_some_and(|min| level >= min)
        });
        if neutral {
            neutral_representatives
                .as_ref()
                .expect("neutral representatives computed when neutral_sealed_min_level is set")
                [class_idx]
        } else {
            representatives[class_idx]
        }
    };

    // The selected order is the emitted order, and that is time order. Ranges
    // may overlap, leave gaps, or lie inside one another.
    let mode = {
        let mut parts = vec![match about {
            Some(q) => format!("recollections about \"{q}\" within equal spans"),
            None => "filled buckets".to_string(),
        }];
        if let Some(q) = filter_q {
            parts.push(format!("filtered to \"{q}\""));
        }
        if let Some(q) = remove_q {
            parts.push(format!("excluding \"{q}\""));
        }
        let quoted = |names: &BTreeSet<String>, joint: &str| {
            names
                .iter()
                .map(|name| format!("\"{name}\""))
                .collect::<Vec<_>>()
                .join(joint)
        };
        if !with_tags.is_empty() {
            parts.push(format!("tagged {}", quoted(&with_tags, " and ")));
        }
        if !without_tags.is_empty() {
            parts.push(format!("without tag {}", quoted(&without_tags, " or ")));
        }
        format!("oldest first; {}", parts.join("; "))
    };
    // The status header goes to STDERR, not into the returned cover buffer: the
    // time-ranges are the drill key the wake ritual ingests, and this line's
    // volatile counts (chunk/char totals) would perturb the otherwise
    // prefix-stable cover on every call. Keep it visible to a human on stderr,
    // out of the stored/ingested cover text.
    let selected_ids: std::collections::HashSet<Id> = cover
        .iter()
        .enumerate()
        .map(|(at, &i)| raw_spans[rep_at(at, i)].2)
        .filter(|id| chunks_with_impressions.contains(id))
        .collect();
    let (impressions_by_chunk, impression_diags) =
        crate::memory::visual_impressions_for_chunks(space, reader, &selected_ids);
    diagnostics.extend(impression_diags);

    let mut entries = Vec::with_capacity(cover.len());
    for (at, &i) in cover.iter().enumerate() {
        let (s, e, _) = spans[i];
        let id = raw_spans[rep_at(at, i)].2;
        writeln!(out)?;
        // Ranges are the drill key (`memory <from>..<to>`); the opaque hex id is
        // boot-theatre noise in the wake, so it stays out of the cover line.
        writeln!(
            out,
            "{}",
            format_time_range(key_to_epoch(s), key_to_epoch(e)),
        )?;
        let summary_handle = chunk_summary_handle(space, id);
        let body = if let Some(handle) = summary_handle {
            let summary: View<str> = reader.get(handle).context("read chunk summary")?;
            Some(if opts.raw_memory {
                summary.to_string()
            } else {
                summary.trim_end().to_owned()
            })
        } else if chunk_image_handle(space, id).is_some() {
            let range = format_time_range(key_to_epoch(s), key_to_epoch(e));
            Some(format!("[image memory @ {range}]"))
        } else {
            None
        };
        if let Some(body) = &body {
            writeln!(out, "{body}")?;
        }
        let start = fmt_epoch(key_to_epoch(s));
        let end = fmt_epoch(key_to_epoch(e));
        let range = format!("{start}..{end}");
        // Exactly the lookup `memory <from>..<to>` performs on this range.
        let range_selects_id = start != end
            && crate::memory::operations::parse_time_range(&range)
                .ok()
                .and_then(|(from, to)| {
                    crate::memory::operations::find_chunk_in_spans(&lookup_spans, from, to)
                })
                == Some(id);
        let recall = if opts.raw_memory && summary_handle.is_some() {
            format!("memory raw {id:x}")
        } else if range_selects_id {
            format!("memory {range}")
        } else {
            format!("memory {id:x}")
        };
        let sealed_level = (at < finished).then(|| finished_levels[at]);
        let visual_impressions = impressions_by_chunk
            .get(&id)
            .map(|list| {
                list.iter()
                    .map(|imp| CoverVisualImpression {
                        model_root: imp.model_root,
                        payload: imp.payload,
                        source_image: imp.source_image,
                        codec_version: imp.codec_version.clone(),
                        origin: imp.origin.clone(),
                    })
                    .collect()
            })
            .unwrap_or_default();
        entries.push(CoverEntry {
            chunk: id,
            recall,
            start,
            end,
            body,
            sealed: sealed_level.is_some(),
            sealed_level,
            visual_impressions,
        });
    }
    let fill = if budget_chars == 0 {
        0.0
    } else {
        100.0 * used as f64 / budget_chars as f64
    };
    diagnostics.push(format!(
        "memory context — {} of {} eligible memories recalled, ~{} of {} characters ({fill:.1}% full; {mode})",
        cover.len(),
        class_eligible.iter().filter(|&&yes| yes).count(),
        used,
        budget_chars,
    ));
    Ok(CoverReport {
        text: out,
        diagnostics,
        entries,
        unavailable_summaries: unreadable.len(),
    })
}

#[cfg(test)]
mod recollection_tests {
    use super::*;
    use triblespace::macros::id_hex;

    const A: Id = id_hex!("C1000000000000000000000000000001");
    const B: Id = id_hex!("C1000000000000000000000000000002");
    const C: Id = id_hex!("C1000000000000000000000000000003");

    #[test]
    fn raw_memory_cover_preserves_empty_unicode_and_counts_untrimmed_characters() {
        use triblespace::core::repo::SnapshotSource;
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        for text in [
            "",
            "\n\n",
            " \t",
            "\nleading\n",
            "CRLF\r\n",
            "trailing \t\n",
            "\u{2003}\u{a0}",
            "e\u{301} 🐝\n",
        ] {
            let fragment = entity! {
                ExclusiveId::force_ref(&A) @
                metadata::tag: &KIND_CHUNK_ID,
                ctx::summary: text,
                ctx::start_at: point(0.0),
                ctx::end_at: point(100.0),
            };
            let mut blobs = fragment.blobs().clone();
            let reader = blobs.snapshot().unwrap();
            let spans = collect_chunk_spans(fragment.facts());
            let ordinary = chunk_cost(
                &reader,
                fragment.facts(),
                &spans,
                &mut [None],
                0,
                false,
                None,
            )
            .unwrap();
            let raw = chunk_cost(
                &reader,
                fragment.facts(),
                &spans,
                &mut [None],
                0,
                true,
                None,
            )
            .unwrap();
            assert_eq!(
                raw - ordinary,
                text.chars().count() - text.trim_end().chars().count()
            );
            let mut options = CoverOpts::plain(raw);
            options.raw_memory = true;
            let report = render_cover_report(fragment.facts(), &reader, &options, &mut |_| {
                panic!("plain raw recall must not score semantically")
            })
            .unwrap();
            assert_eq!(report.entries.len(), 1);
            assert_eq!(report.entries[0].body.as_deref(), Some(text));
            assert_eq!(report.entries[0].recall, format!("memory raw {A:x}"));
            options.budget_chars = raw - 1;
            assert!(
                render_cover_report(fragment.facts(), &reader, &options, &mut |_| Ok(None))
                    .unwrap()
                    .entries
                    .is_empty()
            );
        }
    }

    #[test]
    fn raw_memory_cover_keeps_images_as_ordinary_placeholders() {
        use triblespace::core::repo::SnapshotSource;
        let mut blobs = MemoryBlobStore::new();
        let handle = blobs.insert(Blob::<blobencodings::RawBytes>::new(
            anybytes::Bytes::from_source(b"synthetic image, never decoded".to_vec()),
        ));
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let facts = entity! {
            ExclusiveId::force_ref(&A) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::image: handle,
            ctx::start_at: point(0.0),
            ctx::end_at: point(100.0),
        };
        let reader = blobs.snapshot().unwrap();
        let mut options = CoverOpts::plain(10_000);
        let ordinary =
            render_cover_report(facts.facts(), &reader, &options, &mut |_| Ok(None)).unwrap();
        options.raw_memory = true;
        let raw = render_cover_report(facts.facts(), &reader, &options, &mut |_| Ok(None)).unwrap();
        assert_eq!(raw.entries, ordinary.entries);
        assert_eq!(raw.entries.len(), 1);
        assert!(!raw.entries[0].recall.starts_with("memory raw "));
        assert!(raw.entries[0]
            .body
            .as_ref()
            .unwrap()
            .starts_with("[image memory @ "));
    }

    #[test]
    fn fail_open_diagnostic_names_the_gate_and_exact_unscorable_ids() {
        assert_eq!(unscorable_warning("--remove", &[]), None);
        for gate in ["--filter", "--remove"] {
            assert_eq!(
                unscorable_warning(gate, &[B, A]).unwrap(),
                format!("memory: 2 unindexed chunk(s) not scorable for {gate} — kept (fail-open); `faculties maintain` makes them filterable: {B:x}, {A:x}")
            );
        }
    }

    #[test]
    fn a_memory_whose_summary_has_not_arrived_is_skipped_and_named() {
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let mut blobs = MemoryBlobStore::new();
        let here = blobs.insert("the summary that arrived".to_owned().to_blob());
        let elsewhere = "a summary still in flight"
            .to_owned()
            .to_blob()
            .get_handle();
        let mut facts = entity! {
            ExclusiveId::force_ref(&A) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: here,
            ctx::start_at: point(0.0),
            ctx::end_at: point(100.0),
        };
        facts += entity! {
            ExclusiveId::force_ref(&B) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: elsewhere,
            ctx::start_at: point(100.0),
            ctx::end_at: point(200.0),
        };
        let reader = blobs.snapshot().expect("in-memory snapshot is infallible");
        let report = render_cover_report(
            facts.facts(),
            &reader,
            &CoverOpts::plain(10_000),
            &mut |_| Ok(None),
        )
        .expect("a missing summary must not fail the render");
        assert!(report.text.contains("the summary that arrived"));
        let skipped = format_time_range(
            key_to_epoch(interval_key(point(100.0))),
            key_to_epoch(interval_key(point(200.0))),
        );
        assert!(
            !report.text.contains(&skipped),
            "the unreadable memory must not be emitted: {}",
            report.text
        );
        let named = report.diagnostics.iter().any(|line| {
            // The store names the cause in its own words (a pile says "not resident",
            // the in-memory store "not found"); the count and the range are ours.
            line.contains("1 memory(ies) skipped") && line.contains(&skipped)
        });
        assert!(named, "diagnostics: {:?}", report.diagnostics);
    }

    /// Two readable tellings of one span (so `--about` has a choice to make)
    /// and a third memory whose summary is still in flight. Its commit can
    /// reach a host a minute before its text does; on 13 Dec 2026 such a
    /// memory, Sol's from Stars, refused Astra's next context on sky in the
    /// lexical scorer.
    fn tellings_and_one_in_flight() -> (Fragment, triblespace::core::blob::MemoryBlobStoreSnapshot)
    {
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let mut blobs = MemoryBlobStore::new();
        let lamps = blobs.insert("amber lamps in the hall".to_owned().to_blob());
        let reading = blobs.insert("a quiet evening reading".to_owned().to_blob());
        let in_flight = "amber lamps, written a minute ago on another machine"
            .to_owned()
            .to_blob()
            .get_handle();
        let mut facts = entity! {
            ExclusiveId::force_ref(&A) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: lamps,
            ctx::start_at: point(0.0),
            ctx::end_at: point(100.0),
        };
        facts += entity! {
            ExclusiveId::force_ref(&B) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: reading,
            ctx::start_at: point(0.0),
            ctx::end_at: point(100.0),
        };
        facts += entity! {
            ExclusiveId::force_ref(&C) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: in_flight,
            ctx::start_at: point(200.0),
            ctx::end_at: point(300.0),
        };
        (
            facts,
            blobs.snapshot().expect("in-memory snapshot is infallible"),
        )
    }

    /// Scoring by words (`--about` without scores by meaning, `--filter`,
    /// `--remove`) leaves out a memory whose text is not here yet, as the
    /// render already does, and the wake names it by its chunk id.
    #[test]
    fn a_wake_scored_by_words_leaves_out_an_unresident_memory_and_names_it() {
        let (facts, reader) = tellings_and_one_in_flight();
        let chunk = format!("{C:x}");
        for options in [
            CoverOpts {
                about: Some("amber lamps".to_owned()),
                ..CoverOpts::plain(10_000)
            },
            CoverOpts {
                filter: Some("amber lamps".to_owned()),
                sim_threshold: 0.0,
                ..CoverOpts::plain(10_000)
            },
            CoverOpts {
                remove: Some("quiet evening".to_owned()),
                ..CoverOpts::plain(10_000)
            },
        ] {
            let report = render_cover_report(facts.facts(), &reader, &options, &mut |_| Ok(None))
                .expect("a memory whose text has not arrived must not fail the wake");
            assert!(
                report.text.contains("amber lamps in the hall"),
                "{}",
                report.text
            );
            assert!(!report.text.contains("another machine"), "{}", report.text);
            let named = report
                .diagnostics
                .iter()
                .any(|line| line.contains("1 memory(ies) skipped") && line.contains(&chunk));
            assert!(named, "diagnostics: {:?}", report.diagnostics);
        }
    }

    /// Only "not here yet" is left out. A summary whose bytes are here and
    /// damaged is my own history failing to read, and the wake says so by
    /// failing (wiki "Damage to my own history fails loudly").
    #[test]
    fn a_damaged_summary_still_fails_the_wake() {
        use triblespace::core::blob::{Blob, MemoryBlobStore};
        use triblespace::core::repo::SnapshotSource;
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let mut blobs = MemoryBlobStore::new();
        let whole = blobs.insert("the summary that reads".to_owned().to_blob());
        // Not UTF-8: a byte that never starts a character.
        let damaged = blobs.insert(Blob::<UTF8String>::new(anybytes::Bytes::from_source(
            b"half a memory \xff".to_vec(),
        )));
        let mut facts = entity! {
            ExclusiveId::force_ref(&A) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: whole,
            ctx::start_at: point(0.0),
            ctx::end_at: point(100.0),
        };
        facts += entity! {
            ExclusiveId::force_ref(&B) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::summary: damaged,
            ctx::start_at: point(100.0),
            ctx::end_at: point(200.0),
        };
        let reader = blobs.snapshot().expect("in-memory snapshot is infallible");
        let rendered = render_cover_report(
            facts.facts(),
            &reader,
            &CoverOpts::plain(10_000),
            &mut |_| Ok(None),
        );
        assert!(
            rendered.is_err(),
            "a damaged summary must fail the wake, not be skipped: {:?}",
            rendered.map(|report| report.diagnostics)
        );
    }

    /// Scores by meaning reach `--about` and the eligibility gates through the
    /// scorer, which is asked only when a score is needed: a plain cover, or
    /// `--about` over spans that offer no choice, never binds a model.
    #[test]
    fn the_semantic_scorer_decides_and_is_asked_only_when_needed() {
        use triblespace::core::blob::encodings::rawbytes::RawBytes;
        use triblespace::core::blob::{Blob, MemoryBlobStore};
        use triblespace::core::repo::SnapshotSource;
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let mut blobs = MemoryBlobStore::new();
        let mut chunk = |id: Id, summary: &str, from: f64, to: f64| {
            let handle = blobs.insert(summary.to_owned().to_blob());
            entity! {
                ExclusiveId::force_ref(&id) @
                metadata::tag: &KIND_CHUNK_ID,
                ctx::summary: handle,
                ctx::start_at: point(from),
                ctx::end_at: point(to),
            }
        };
        let lamps = chunk(A, "amber lamps in the hall", 0.0, 100.0);
        let reading = chunk(B, "a quiet evening reading", 0.0, 100.0);
        let picture = blobs.insert(Blob::<RawBytes>::new(anybytes::Bytes::from_source(
            b"\x89PNG picture".to_vec(),
        )));
        let image = entity! {
            ExclusiveId::force_ref(&C) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::image: picture,
            ctx::start_at: point(200.0),
            ctx::end_at: point(300.0),
        };
        let mut facts = lamps.clone();
        facts += reading;
        facts += image.clone();
        let reader = blobs.snapshot().expect("in-memory snapshot is infallible");
        let options = |about: Option<&str>, remove: Option<&str>| CoverOpts {
            about: about.map(str::to_owned),
            remove: remove.map(str::to_owned),
            ..CoverOpts::plain(10_000)
        };
        let render = |facts: &Fragment, options: &CoverOpts, semantic: &mut Semantic<'_>| {
            render_cover_report(facts.facts(), &reader, options, semantic).unwrap()
        };

        render(&facts, &options(None, None), &mut |_| {
            panic!("a plain cover asked")
        });
        let mut distinct = lamps;
        distinct += image;
        render(&distinct, &options(Some("amber"), None), &mut |_| {
            panic!("--about without equal spans asked")
        });
        // Scoring ahead of the render (spawn's tint) keeps the same guard.
        let ahead = about_scores_if_choice(distinct.facts(), "amber", &mut |_| {
            panic!("scoring ahead without equal spans asked")
        });
        assert!(ahead.unwrap().is_none());
        let mut asked_ahead = 0;
        about_scores_if_choice(facts.facts(), "amber", &mut |_| {
            asked_ahead += 1;
            Ok(None)
        })
        .unwrap();
        assert_eq!(asked_ahead, 1);

        // Lexically "amber" is the lamps; by meaning it is the reading.
        let mut asked = Vec::new();
        let about = render(&facts, &options(Some("amber"), None), &mut |query| {
            asked.push(query.to_owned());
            Ok(Some(HashMap::from([(A, 0.1), (B, 0.9)])))
        });
        assert_eq!(asked, ["amber"]);
        assert!(
            about.text.contains("a quiet evening reading"),
            "{}",
            about.text
        );
        assert!(!about.text.contains("amber lamps"), "{}", about.text);
        let lexical = render(&facts, &options(Some("amber"), None), &mut |_| Ok(None));
        assert!(lexical.text.contains("amber lamps"), "{}", lexical.text);

        // Indexed lamps are removed by meaning; the unindexed reading has text
        // and keeps its lexical score; the unindexed image cannot be scored and
        // is kept, by name.
        let removed = render(&facts, &options(None, Some("lamps")), &mut |_| {
            Ok(Some(HashMap::from([(A, 0.9)])))
        });
        assert!(!removed.text.contains("amber lamps"), "{}", removed.text);
        assert!(
            removed.text.contains("a quiet evening reading"),
            "{}",
            removed.text
        );
        assert!(
            removed
                .diagnostics
                .iter()
                .any(|line| line.contains("--remove") && line.contains(&format!("{C:x}"))),
            "{:?}",
            removed.diagnostics
        );
    }

    /// `--tag` and `--without-tag` are crisp eligibility gates: a memory carries
    /// the tag or it does not, so they never ask the scorer. Repeated `--tag`s
    /// intersect, any `--without-tag` excludes, names normalize as on create,
    /// and the gates compose with `--about` (which still chooses only among
    /// eligible equal-span memories) and with `--filter`.
    #[test]
    fn tag_gates_are_crisp_and_compose_with_about_and_filter() {
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;
        const D: Id = id_hex!("C1000000000000000000000000000004");
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let mut blobs = MemoryBlobStore::new();
        let mut facts = Fragment::empty();
        for (id, summary, from, to, tags) in [
            (A, "amber lamps in the hall", 0.0, 100.0, &["home"][..]),
            (B, "a quiet evening reading", 0.0, 100.0, &[][..]),
            (
                C,
                "a walk by the river",
                200.0,
                300.0,
                &["Home", "outside"][..],
            ),
            (D, "an untagged later note", 400.0, 500.0, &[][..]),
        ] {
            let handle = blobs.insert(summary.to_owned().to_blob());
            facts += entity! {
                ExclusiveId::force_ref(&id) @
                metadata::tag: &KIND_CHUNK_ID,
                ctx::summary: handle,
                ctx::start_at: point(from),
                ctx::end_at: point(to),
            };
            for tag in tags {
                facts += crate::memory::tag_fragment(id, tag).unwrap();
            }
        }
        let reader = blobs.snapshot().expect("in-memory snapshot is infallible");
        let tagged = |tags: &[&str], without: &[&str]| CoverOpts {
            tags: tags.iter().map(|tag| (*tag).to_owned()).collect(),
            without_tags: without.iter().map(|tag| (*tag).to_owned()).collect(),
            ..CoverOpts::plain(10_000)
        };
        let shown = |options: &CoverOpts, semantic: &mut Semantic<'_>| -> Vec<&'static str> {
            let report = render_cover_report(facts.facts(), &reader, options, semantic).unwrap();
            [
                "amber lamps in the hall",
                "a quiet evening reading",
                "a walk by the river",
                "an untagged later note",
            ]
            .into_iter()
            .filter(|summary| report.text.contains(summary))
            .collect()
        };
        let crisp = |options: &CoverOpts| {
            shown(options, &mut |_| {
                panic!("a crisp tag gate asked the scorer")
            })
        };

        // Untagged B shares A's span; `--tag` keeps the tagged one only, and
        // the name normalizes as `memory create --tag` writes it.
        assert_eq!(
            crisp(&tagged(&[" HOME "], &[])),
            ["amber lamps in the hall", "a walk by the river"]
        );
        assert_eq!(
            crisp(&tagged(&[], &["home"])),
            ["a quiet evening reading", "an untagged later note"]
        );
        // Repeated `--tag`s intersect; `--without-tag` removes from what is left.
        assert_eq!(
            crisp(&tagged(&["home", "outside"], &[])),
            ["a walk by the river"]
        );
        assert_eq!(
            crisp(&tagged(&["home"], &["outside"])),
            ["amber lamps in the hall"]
        );
        // A tag nothing carries leaves nothing eligible, and says so.
        let none = render_cover_report(
            facts.facts(),
            &reader,
            &tagged(&["absent"], &[]),
            &mut |_| panic!("asked"),
        )
        .unwrap();
        assert_eq!(none.text, "");
        assert!(
            none.diagnostics
                .iter()
                .any(|line| line.contains("0 of 0 eligible") && line.contains("tagged \"absent\"")),
            "{:?}",
            none.diagnostics
        );
        assert!(
            render_cover_report(facts.facts(), &reader, &tagged(&["  "], &[]), &mut |_| Ok(
                None
            ))
            .is_err()
        );

        // With `--about`, meaning prefers the untagged reading in A's span;
        // `--tag home` makes it ineligible, so the tagged lamps stand there.
        let about = |tags: &[&str]| CoverOpts {
            about: Some("reading".to_owned()),
            ..tagged(tags, &[])
        };
        let by_meaning = || -> Result<Option<HashMap<Id, f32>>> {
            Ok(Some(HashMap::from([(A, 0.1), (B, 0.9)])))
        };
        assert_eq!(
            shown(&about(&[]), &mut |_| by_meaning()),
            [
                "a quiet evening reading",
                "a walk by the river",
                "an untagged later note"
            ]
        );
        assert_eq!(
            shown(&about(&["home"]), &mut |_| by_meaning()),
            ["amber lamps in the hall", "a walk by the river"]
        );

        // With `--filter`, the fuzzy gate scores only what the crisp gates
        // let through, and both must pass.
        let mut scored = Vec::new();
        let filtered = CoverOpts {
            filter: Some("later".to_owned()),
            ..tagged(&[], &["home"])
        };
        assert_eq!(
            shown(&filtered, &mut |_| {
                scored.push(());
                Ok(Some(HashMap::from([(C, 0.9), (D, 0.9), (B, 0.1)])))
            }),
            ["an untagged later note"]
        );
        assert_eq!(scored.len(), 1);
    }

    /// The correction register: a record names an original by id and the
    /// chunk recall presents in its place. Only the heads' chunks stand; the
    /// original and every earlier presented chunk leave the journal the cover
    /// samples, so the cover is byte for byte the one of a journal that never
    /// held them. Correct, correct again, withdraw and restore each move the
    /// head; a respan cannot bring a withdrawn text back; concurrent heads all
    /// stand as alternatives and the cover names the conflict. Factual
    /// siblings at the same span, exact or a fraction apart, are untouched.
    #[test]
    fn the_correction_register_presents_its_heads_in_the_originals_place() {
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;
        const O: Id = id_hex!("C2000000000000000000000000000001");
        const B: Id = id_hex!("C2000000000000000000000000000002");
        const F: Id = id_hex!("C2000000000000000000000000000003");
        const D: Id = id_hex!("C2000000000000000000000000000004");
        const C1: Id = id_hex!("C2000000000000000000000000000005");
        const C2: Id = id_hex!("C2000000000000000000000000000006");
        const C3: Id = id_hex!("C2000000000000000000000000000007");
        const O2: Id = id_hex!("C2000000000000000000000000000008");
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let scene = "a scene composed awake at a lighthouse. ".repeat(20);
        let text = |id: Id| -> String {
            match id {
                O | O2 => scene.clone(),
                B => "what actually happened that evening".into(),
                F => "a factual note a fraction of a second later".into(),
                D => "rereading an old night from the archive".into(),
                C1 => "first correction: I wrote an imagined scene that night".into(),
                C2 => "second correction: the scene, quoted as fiction".into(),
                C3 => "a concurrent correction from another host".into(),
                _ => unreachable!(),
            }
        };
        let span = |id: Id| match id {
            F => (1.0e-7, 100.0 + 1.0e-7),
            D => (200.0, 300.0),
            O2 => (0.0, 50.0),
            _ => (0.0, 100.0),
        };
        // A record by a local name, following earlier records by name.
        #[derive(Clone, Copy, Debug)]
        struct Record {
            name: &'static str,
            of: Id,
            presents: Option<Id>,
            after: &'static [&'static str],
        }
        let record = |name: &'static str,
                      of: Id,
                      presents: Option<Id>,
                      after: &'static [&'static str]| Record {
            name,
            of,
            presents,
            after,
        };
        let journal = |chunks: &[Id], records: &[Record]| {
            let mut blobs = MemoryBlobStore::new();
            let mut facts = Fragment::empty();
            for &id in chunks {
                let handle = blobs.insert(text(id).to_blob());
                let (from, to) = span(id);
                facts += entity! {
                    ExclusiveId::force_ref(&id) @
                    metadata::tag: &KIND_CHUNK_ID,
                    ctx::summary: handle,
                    ctx::start_at: point(from),
                    ctx::end_at: point(to),
                };
            }
            if chunks.contains(&O2) {
                facts += crate::memory::respan_edge(O2, O);
            }
            let mut ids: HashMap<&str, Id> = HashMap::new();
            for record in records {
                let after: BTreeSet<Id> = record.after.iter().map(|name| ids[name]).collect();
                let (facts_of, id) =
                    crate::memory::correction_fragment(record.of, record.presents, &after);
                facts += facts_of;
                ids.insert(record.name, id);
            }
            (
                facts,
                blobs.snapshot().expect("in-memory snapshot is infallible"),
                ids,
            )
        };
        let render = |chunks: &[Id], records: &[Record], options: &CoverOpts| {
            let (facts, reader, _) = journal(chunks, records);
            render_cover_report(facts.facts(), &reader, options, &mut |_| {
                Ok(Some(HashMap::from([(C2, 0.9), (C3, 0.1)])))
            })
            .unwrap()
        };
        let lived = [B, F, D];
        let with = |extra: &[Id]| -> Vec<Id> { lived.iter().chain(extra).copied().collect() };
        let all = with(&[O, C1, C2]);
        let same = |records: &[Record], shown: &[Id]| {
            for budget in [150, 400, 10_000] {
                let options = CoverOpts::plain(budget);
                let corrected = render(&all, records, &options);
                let plain = render(&with(shown), &[], &options);
                assert_eq!(corrected.text, plain.text, "budget {budget}, {records:?}");
                assert_eq!(corrected.entries, plain.entries, "budget {budget}");
            }
        };

        // Uncorrected, the scene stands like any memory.
        let text_of = |records: &[Record], chunks: &[Id]| {
            render(chunks, records, &CoverOpts::plain(100_000)).text
        };
        assert!(text_of(&[], &with(&[O])).contains("a scene composed awake"));
        // Correct.
        let r1 = record("r1", O, Some(C1), &[]);
        same(&[r1], &[C1]);
        // Correct again: the first correction does not come back on its own.
        let r2 = record("r2", O, Some(C2), &["r1"]);
        same(&[r1, r2], &[C2]);
        // Withdraw: nothing stands in the original's place.
        let w = record("w", O, None, &["r2"]);
        same(&[r1, r2, w], &[]);
        // Restore: the original again, and neither correction.
        let back = record("back", O, Some(O), &["w"]);
        same(&[r1, r2, w, back], &[O]);
        // A respan of the withdrawn original stays aside too.
        let shown = text_of(&[r1, r2, w], &with(&[O, O2, C1, C2]));
        assert!(!shown.contains("a scene composed awake"), "{shown}");
        // The original and every correction stay in the journal, by id.
        let (facts, _, _) = journal(&all, &[r1, r2, w]);
        let held: BTreeSet<Id> = all_chunk_ids(facts.facts()).into_iter().collect();
        assert!(held.is_superset(&BTreeSet::from([O, C1, C2])));
        assert_eq!(
            corrections(facts.facts()).aside,
            BTreeSet::from([O, C1, C2])
        );

        // Two heads: both stand as alternatives in the original's slot, the
        // original and the first correction stay out, and the cover says so.
        let r3 = record("r3", O, Some(C3), &["r1"]);
        let conflict = [r1, r2, r3];
        let all = with(&[O, C1, C2, C3]);
        let (facts, _, ids) = journal(&all, &conflict);
        let register = corrections(facts.facts());
        assert_eq!(register.aside, BTreeSet::from([O, C1]));
        let mut heads = vec![ids["r2"], ids["r3"]];
        heads.sort();
        assert_eq!(register.conflicts, vec![(O, heads)]);
        let report = render(&all, &conflict, &CoverOpts::plain(100_000));
        assert!(
            !report.text.contains("a scene composed awake"),
            "{}",
            report.text
        );
        assert!(!report.text.contains("first correction"), "{}", report.text);
        assert!(
            report.diagnostics.iter().any(
                |line| line.contains("correction conflict") && line.contains(&format!("{O:x}"))
            ),
            "{:?}",
            report.diagnostics
        );
        // Either head can be the one recalled: meaning chooses, as for any
        // two tellings of one span.
        let about = |favoured: Id| {
            let mut options = CoverOpts::plain(100_000);
            options.about = Some("zzqx".to_owned());
            let (facts, reader, _) = journal(&all, &conflict);
            render_cover_report(facts.facts(), &reader, &options, &mut |_| {
                Ok(Some(HashMap::from([(favoured, 0.9), (B, 0.0)])))
            })
            .unwrap()
            .text
        };
        assert!(about(C2).contains("the scene, quoted as fiction"));
        assert!(about(C3).contains("a concurrent correction"));
        // A correction and a withdrawal at once: the correction stands, the
        // original stays out, and it is a conflict.
        let wd = record("wd", O, None, &["r1"]);
        let (facts, _, _) = journal(&all, &[r1, r2, wd]);
        let register = corrections(facts.facts());
        assert_eq!(register.aside, BTreeSet::from([O, C1]));
        assert_eq!(register.conflicts.len(), 1);
    }

    #[test]
    fn exact_span_is_the_structural_equivalence_class() {
        let spans = vec![(10, 20, C), (10, 21, B), (10, 20, A)];
        let (structural, classes) = recollection_classes(&spans);
        assert_eq!(
            structural,
            vec![(10, 20, A), (10, 21, B)],
            "only exact endpoint equality collapses, and the structural id is stable"
        );
        let member_ids: Vec<Vec<Id>> = classes
            .iter()
            .map(|class| class.iter().map(|&raw| spans[raw].2).collect())
            .collect();
        assert_eq!(member_ids, vec![vec![A, C], vec![B]]);
    }

    #[test]
    fn span_projection_keeps_additive_typed_observations() {
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let start_0 = point(0.0);
        let start_10 = point(10.0);
        let end_20 = point(20.0);
        let end_30 = point(30.0);
        let expected = vec![
            (interval_key(start_0), interval_key(end_20), A),
            (interval_key(start_0), interval_key(end_30), A),
            (interval_key(start_10), interval_key(end_20), A),
            (interval_key(start_10), interval_key(end_30), A),
        ];
        let facts = entity! {
            ExclusiveId::force_ref(&A) @
            metadata::tag: &KIND_CHUNK_ID,
            ctx::start_at: start_0,
            ctx::start_at: start_10,
            ctx::end_at: end_20,
            ctx::end_at: end_30,
        };

        assert_eq!(collect_chunk_spans(facts.facts()), expected);
    }

    #[test]
    fn recollection_classes_ignore_input_order() {
        let original = [(0, 100, C), (0, 100, A), (10, 20, B)];
        for permutation in [
            [0usize, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let raw: Vec<_> = permutation.into_iter().map(|i| original[i]).collect();
            let (spans, classes) = recollection_classes(&raw);
            assert_eq!(spans, vec![(0, 100, A), (10, 20, B)]);
            let ids: Vec<Vec<Id>> = classes
                .iter()
                .map(|members| members.iter().map(|&i| raw[i].2).collect())
                .collect();
            assert_eq!(ids, vec![vec![A, C], vec![B]]);
        }
    }

    #[test]
    fn contextual_selection_stays_inside_one_class_and_respects_eligibility() {
        let spans = vec![(0, 10, A), (0, 10, B), (0, 10, C)];
        let members = vec![0, 1, 2];
        let costs = [30, 10, 20];
        let scores = HashMap::from([(A, 0.1), (B, 0.8), (C, 0.5)]);
        assert_eq!(
            select_recollection(&spans, &members, &costs, Some(&scores), &[true; 3], None),
            1,
            "the most relevant equal-span recollection wins, though it is the shortest"
        );
        assert_eq!(
            select_recollection(
                &spans,
                &members,
                &costs,
                Some(&scores),
                &[true, false, true],
                None,
            ),
            2,
            "context cannot select an ineligible recollection"
        );
    }

    #[test]
    fn without_context_the_longest_eligible_telling_stands() {
        let spans = vec![(0, 10, A), (0, 10, B), (0, 10, C)];
        for members in [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ] {
            let pick = |costs: &[usize; 3], eligible: &[bool; 3]| {
                select_recollection(&spans, &members, costs, None, eligible, None)
            };
            assert_eq!(pick(&[10, 30, 20], &[true; 3]), 1, "the longest");
            assert_eq!(pick(&[30, 10, 20], &[true; 3]), 0);
            assert_eq!(pick(&[10, 30, 30], &[true; 3]), 1, "ties by least id");
            assert_eq!(pick(&[20, 20, 20], &[true; 3]), 0, "ties by least id");
            assert_eq!(
                pick(&[10, 30, 20], &[true, false, true]),
                2,
                "an ineligible longest does not stand"
            );
            assert_eq!(
                pick(&[10, 30, 20], &[false; 3]),
                1,
                "a class with nothing eligible is gated elsewhere"
            );
            let even = HashMap::from([(A, 0.5), (B, 0.5), (C, 0.5)]);
            assert_eq!(
                select_recollection(
                    &spans,
                    &members,
                    &[10, 20, 30],
                    Some(&even),
                    &[true; 3],
                    None
                ),
                2,
                "equal scores leave the choice to length"
            );
        }
    }

    /// A stub, a placeholder image and two full tellings of one span, rendered.
    /// The longest is shown, it is what the class is charged, and an `--about`
    /// score still chooses another. Lengths are compared as they are charged:
    /// characters and not bytes, and trailing whitespace only in raw mode.
    #[test]
    fn the_cover_shows_the_telling_its_class_is_charged_for() {
        use crate::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;
        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let long = format!("The whole evening. {}", "It went on. ".repeat(12));
        // More bytes than `long`, fewer characters.
        let wide = format!("Der kürzere Abend. {}", "äöü".repeat(40));
        assert!(wide.len() > long.len() && wide.chars().count() < long.trim_end().chars().count());
        let padded = format!("A padded stub.{}", "\n".repeat(200));
        let contents = [
            ChunkDraftContent::Text("@-".to_owned()),
            ChunkDraftContent::Image(vec![1, 2, 3]),
            ChunkDraftContent::Text(wide.clone()),
            ChunkDraftContent::Text(long.clone()),
            ChunkDraftContent::Text(padded.clone()),
        ];
        let mut facts = TribleSet::new();
        let mut blobs = MemoryBlobStore::new();
        let mut ids = Vec::new();
        for content in contents {
            let (fragment, id) = chunk_fragment(ChunkDraft {
                content,
                start_at: point(1_000.0),
                end_at: point(9_000.0),
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::new(),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            ids.push(id);
            let (chunk_facts, chunk_blobs) = fragment.into_facts_and_blobs();
            facts += chunk_facts;
            blobs.union(chunk_blobs);
        }
        let reader = blobs.snapshot().unwrap();
        let render = |opts: &CoverOpts, scores: Option<HashMap<Id, f32>>| {
            let mut report =
                render_cover_report(&facts, &reader, opts, &mut |_| Ok(scores.clone())).unwrap();
            assert_eq!(report.entries.len(), 1, "one structural position");
            (report.entries.remove(0), report.text)
        };

        let (entry, text) = render(&CoverOpts::plain(5_000), None);
        assert_eq!(entry.body.as_deref(), Some(long.trim_end()));
        assert_eq!(entry.chunk, ids[3]);
        let spans = collect_chunk_spans(&facts);
        let (_, classes) = recollection_classes(&spans);
        let charged = recollection_class_cost(
            &reader,
            &facts,
            &spans,
            &mut vec![None; spans.len()],
            &classes,
            &mut [None],
            0,
            false,
            None,
        )
        .unwrap();
        assert_eq!(text.chars().count(), charged, "the shown one is charged");

        let mut raw = CoverOpts::plain(5_000);
        raw.raw_memory = true;
        assert_eq!(render(&raw, None).0.body.as_deref(), Some(padded.as_str()));

        let mut about = CoverOpts::plain(5_000);
        about.about = Some("the stub".to_owned());
        let scores = HashMap::from([(ids[0], 0.9), (ids[3], 0.2)]);
        assert_eq!(render(&about, Some(scores)).0.chunk, ids[0]);

        // Only the stub passes the anti-filter.
        let mut remove = CoverOpts::plain(5_000);
        remove.remove = Some("evenings".to_owned());
        let scores = ids.iter().skip(1).map(|&id| (id, 0.9)).collect();
        assert_eq!(render(&remove, Some(scores)).0.chunk, ids[0]);
    }

    /// `created_at` is not an input: permuting every memory's observation time
    /// leaves the rendered cover byte-identical.
    #[test]
    fn permuting_created_at_leaves_the_cover_byte_identical() {
        use crate::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;
        let point = |key: i128| {
            let epoch = key_to_epoch(key);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let hour = 3600 * 1_000_000_000;
        let base: i128 = 20_000 * 24 * hour + 123_456_789;
        let spans: Vec<(i128, i128)> = (0..30 * 24)
            .map(|h| (base + h * hour, base + (h + 1) * hour))
            .chain((0..25).map(|d| (base + 24 * d * hour, base + 24 * (d + 1) * hour)))
            .collect();
        let render = |shift: usize| {
            let mut facts = TribleSet::new();
            let mut blobs = MemoryBlobStore::new();
            for (k, &(start, end)) in spans.iter().enumerate() {
                // Observation times are a rotation of the range ends.
                let observed = spans[(k + shift) % spans.len()].1;
                let (fragment, _) = chunk_fragment(ChunkDraft {
                    content: ChunkDraftContent::Text(format!("memory {k}, {}.", "x".repeat(k % 9))),
                    start_at: point(start),
                    end_at: point(end),
                    tags: BTreeSet::new(),
                    references: BTreeSet::new(),
                    about_exec_result: None,
                    about_archive_message: None,
                    observed_at: BTreeSet::from([point(observed)]),
                    aliases: BTreeSet::new(),
                    corrects: None,
                })
                .unwrap();
                let (chunk_facts, chunk_blobs) = fragment.into_facts_and_blobs();
                facts += chunk_facts;
                blobs.union(chunk_blobs);
            }
            let reader = blobs.snapshot().unwrap();
            let report =
                render_cover_report(&facts, &reader, &CoverOpts::plain(6_000), &mut |_| Ok(None))
                    .unwrap();
            let raw = collect_chunk_spans(&facts);
            let (_, classes) = recollection_classes(&raw);
            (
                report,
                recollection_class_observations(&facts, &raw, &classes).0,
            )
        };
        let (want, observed) = render(0);
        assert!(want.entries.len() > 10 && want.entries.len() < spans.len());
        for shift in [1, 17, 400] {
            let (moved, moved_observed) = render(shift);
            assert_ne!(moved_observed, observed, "the permutation moved created_at");
            assert_eq!(moved, want);
        }
    }

    fn ids(n: usize) -> Vec<Id> {
        (1..=n)
            .map(|k| {
                Id::new(u128::to_be_bytes(
                    0xC1000000000000000000000000000000 + k as u128,
                ))
                .unwrap()
            })
            .collect()
    }

    #[test]
    fn silent_era_detection_is_observation_not_selection() {
        let id = ids(4);
        let spans = vec![
            (0, 100 * MOMENT_NS, id[0]),
            (0, 20 * MOMENT_NS, id[1]),
            (10 * MOMENT_NS, 25 * MOMENT_NS, id[2]),
            (60 * MOMENT_NS, 100 * MOMENT_NS, id[3]),
        ];
        assert_eq!(
            silent_life_quarters(&spans, &[1, 2, 3]),
            vec![(25 * MOMENT_NS, 60 * MOMENT_NS)]
        );
        assert_eq!(
            silent_life_quarters(&spans, &[]),
            vec![(0, 100 * MOMENT_NS)]
        );
        assert!(
            silent_life_quarters(&spans, &[0]).is_empty(),
            "a broad selected arc makes the instrument quiet; it is not forced into selection"
        );
    }

    #[test]
    fn render_and_replay_expose_monotonic_sealed_levels_and_multi_boundary_reuse() {
        use crate::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::SnapshotSource;

        let point = |key: i128| {
            let epoch = key_to_epoch(key);
            (epoch, epoch).try_to_inline().unwrap()
        };
        let hour = 3600 * 1_000_000_000_i128;
        let base: i128 = 20_000 * 24 * hour + 123_456_789;
        let mut facts = TribleSet::new();
        let mut blobs = MemoryBlobStore::new();
        // 45 days of 6-hour memories so multiple buckets fold during replay.
        for k in 0..(45 * 4) {
            let start = base + k * 6 * hour;
            let end = start + 6 * hour;
            let (fragment, _) = chunk_fragment(ChunkDraft {
                content: ChunkDraftContent::Text(format!("journal entry {k:04}.")),
                start_at: point(start),
                end_at: point(end),
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([point(end)]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            let (chunk_facts, chunk_blobs) = fragment.into_facts_and_blobs();
            facts += chunk_facts;
            blobs.union(chunk_blobs);
        }
        let reader = blobs.snapshot().unwrap();
        let report =
            render_cover_report(&facts, &reader, &CoverOpts::plain(8_000), &mut |_| Ok(None))
                .unwrap();

        let mut seen_unsealed = false;
        let mut levels = Vec::new();
        for entry in &report.entries {
            assert_eq!(entry.sealed, entry.sealed_level.is_some());
            if let Some(level) = entry.sealed_level {
                assert!(!seen_unsealed, "sealed entries must lead the cover");
                levels.push(level);
            } else {
                seen_unsealed = true;
            }
        }
        assert!(levels.len() > 5);
        assert!(levels.windows(2).all(|w| w[0] >= w[1]));
        assert!(
            levels.first().copied().unwrap_or(0) > levels.last().copied().unwrap_or(0),
            "expected multiple distinct sealed levels, got {levels:?}"
        );

        let rows = replay_cover(&facts, &reader, 8_000, 0, 80, 1).unwrap();
        assert!(rows.len() > 40);
        let mut rescued = 0usize;
        for row in rows.iter().skip(1) {
            assert!(row.sealed_single_kept <= row.sealed_multi_kept);
            assert!(row.sealed_multi_kept <= row.kept);
            if row.cover_changed && row.sealed_single_kept == 0 && row.sealed_multi_kept > 0 {
                rescued += 1;
            }
        }
        assert!(
            rescued > 0,
            "multi-boundary replay should rescue at least one fold transition where single-head resets"
        );
    }
}

#[cfg(test)]
mod recall_lookup_tests {
    use super::*;
    use crate::memory::operations::{find_chunk_by_time_range, parse_time_range};
    use crate::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
    use triblespace::core::blob::MemoryBlobStore;
    use triblespace::core::repo::SnapshotSource;

    fn at(seconds: f64) -> Inline<NsTAIInterval> {
        let epoch = Epoch::from_gregorian_tai(2026, 8, 27, 0, 0, 0, 0)
            + hifitime::Duration::from_seconds(seconds);
        (epoch, epoch).try_to_inline().unwrap()
    }

    /// Facts for `(start, end, text, readable)` memories; an unreadable one's
    /// summary blob is withheld from the store, as for a memory whose bytes
    /// are still replicating.
    fn journal(
        memories: &[(f64, f64, String, bool)],
    ) -> (TribleSet, triblespace::core::blob::MemoryBlobStoreSnapshot) {
        let mut facts = TribleSet::new();
        let mut blobs = MemoryBlobStore::new();
        for (start, end, text, readable) in memories {
            let (fragment, _) = chunk_fragment(ChunkDraft {
                content: ChunkDraftContent::Text(text.clone()),
                start_at: at(*start),
                end_at: at(*end),
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([at(*end)]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            let (chunk_facts, chunk_blobs) = fragment.into_facts_and_blobs();
            facts += chunk_facts;
            if *readable {
                blobs.union(chunk_blobs);
            }
        }
        (
            facts,
            blobs.snapshot().expect("in-memory snapshot is infallible"),
        )
    }

    /// The recall each entry would get by resolving its range against a fresh
    /// whole-journal projection: the per-call path the shared projection
    /// replaced.
    fn per_call_recall(space: &TribleSet, entry: &CoverEntry) -> String {
        let range = format!("{}..{}", entry.start, entry.end);
        let selects = entry.start != entry.end
            && parse_time_range(&range)
                .ok()
                .and_then(|(from, to)| find_chunk_by_time_range(space, from, to))
                == Some(entry.chunk);
        if selects {
            format!("memory {range}")
        } else {
            format!("memory {:x}", entry.chunk)
        }
    }

    #[test]
    fn one_shared_projection_picks_the_per_call_recalls() {
        let readable = |start: f64, end: f64, text: &str| (start, end, text.to_owned(), true);
        let unreadable = |start: f64, end: f64, text: &str| (start, end, text.to_owned(), false);
        let (facts, reader) = journal(&[
            // The deterministic wake fixture's shapes.
            readable(0.0, 7_200.0, "The coarse arc."),
            readable(7_200.0, 7_200.0, "A whole-second point."),
            readable(7_200.0, 12_600.0, "The closing arc."),
            readable(20_000.0, 20_100.0, "An outlier after a gap."),
            // A sub-second point inside a one-second memory.
            readable(3_600.5, 3_600.5, "The point inside a second."),
            readable(3_600.0, 3_601.0, "Exactly one second."),
            // A sub-second range beside its whole-second twin.
            readable(30_000.3, 30_005.7, "Sub-second ends."),
            readable(30_000.0, 30_005.0, "Five whole seconds."),
            // A readable range whose printed span an UNREADABLE memory matches
            // exactly: it is not in the cover, but replay scores it all the
            // same, so the readable one must be recalled by id.
            readable(
                40_000.4,
                40_009.6,
                "Readable, losing to an unreadable twin.",
            ),
            unreadable(40_000.0, 40_009.0, "Unreadable twin, still replicating."),
            // A readable range an unreadable memory does NOT beat keeps it.
            readable(
                50_000.0,
                50_010.0,
                "Readable, beating its unreadable neighbour.",
            ),
            unreadable(50_002.0, 50_004.0, "Unreadable inner moment."),
        ]);
        let report = render_cover_report(&facts, &reader, &CoverOpts::plain(800_000), &mut |_| {
            Ok(None)
        })
        .unwrap();
        assert_eq!(
            report.entries.len(),
            10,
            "every readable memory is recalled"
        );
        for entry in &report.entries {
            assert_eq!(entry.recall, per_call_recall(&facts, entry), "{entry:?}");
        }
        let recall_of = |body: &str| {
            report
                .entries
                .iter()
                .find(|entry| entry.body.as_deref() == Some(body))
                .unwrap_or_else(|| panic!("{body} not recalled"))
                .recall
                .clone()
        };
        for by_id in [
            "A whole-second point.",
            "The point inside a second.",
            "Sub-second ends.",
            "Readable, losing to an unreadable twin.",
        ] {
            assert!(!recall_of(by_id).contains(".."), "{by_id}");
        }
        for by_range in [
            "The coarse arc.",
            "Exactly one second.",
            "Five whole seconds.",
            "Readable, beating its unreadable neighbour.",
        ] {
            assert!(recall_of(by_range).contains(".."), "{by_range}");
        }
    }

    /// FIXTURE MEASUREMENT, not production: the lookup work only, in a debug
    /// build, on synthetic disjoint one-minute memories. Run with
    /// `--ignored --nocapture`; the numbers are recorded in the commit.
    #[test]
    #[ignore = "timing note, not a gate"]
    fn fixture_timing_of_shared_versus_per_call_projection() {
        const MEMORIES: usize = 2_000;
        let memories: Vec<_> = (0..MEMORIES)
            .map(|index| {
                let start = index as f64 * 120.0;
                (start, start + 60.0, format!("Memory number {index}."), true)
            })
            .collect();
        let (facts, reader) = journal(&memories);
        let started = std::time::Instant::now();
        let report =
            render_cover_report(&facts, &reader, &CoverOpts::plain(10_000_000), &mut |_| {
                Ok(None)
            })
            .unwrap();
        let render = started.elapsed();
        let started = std::time::Instant::now();
        let per_call: Vec<_> = report
            .entries
            .iter()
            .map(|entry| per_call_recall(&facts, entry))
            .collect();
        let per_call_lookups = started.elapsed();
        let started = std::time::Instant::now();
        let spans = collect_chunk_spans(&facts);
        let shared: Vec<_> = report
            .entries
            .iter()
            .map(|entry| {
                let range = format!("{}..{}", entry.start, entry.end);
                parse_time_range(&range).ok().and_then(|(from, to)| {
                    crate::memory::operations::find_chunk_in_spans(&spans, from, to)
                })
            })
            .collect();
        let shared_lookups = started.elapsed();
        assert_eq!(per_call.len(), shared.len());
        eprintln!(
            "FIXTURE ({MEMORIES} memories, {} recalled, debug build): whole render with the \
             shared projection {render:?}; recall lookups per call {per_call_lookups:?}, \
             shared projection {shared_lookups:?}",
            report.entries.len()
        );
    }

    #[test]
    fn visual_impression_cost_is_fact_only_and_cover_never_reads_payload_blobs() {
        use std::cell::RefCell;

        use crate::memory::{
            chunk_fragment, visual_impression_fragment, ChunkDraft, ChunkDraftContent,
            VisualImpressionDraft, VisualImpressionOrigin,
        };
        use crate::schemas::memory::{visual_impression, KIND_VISUAL_IMPRESSION_NVFP4};
        use triblespace::core::repo::SnapshotSource;

        struct CountingReader<'a, B> {
            inner: &'a B,
            read_handles: RefCell<Vec<[u8; 32]>>,
        }
        impl<B: BlobStoreGet> BlobStoreGet for CountingReader<'_, B> {
            type GetError<E: std::error::Error + Send + Sync + 'static> = B::GetError<E>;
            fn get<T, S>(
                &self,
                handle: Inline<Handle<S>>,
            ) -> std::result::Result<T, Self::GetError<<T as TryFromBlob<S>>::Error>>
            where
                S: triblespace::core::blob::BlobEncoding + 'static,
                T: TryFromBlob<S>,
                Handle<S>: triblespace::core::inline::InlineEncoding,
            {
                self.read_handles.borrow_mut().push(handle.raw);
                self.inner.get(handle)
            }
        }

        let point = |seconds: f64| {
            let epoch = Epoch::from_tai_seconds(seconds);
            (epoch, epoch).try_to_inline().unwrap()
        };

        // 1. Compare identical facts with payload blob PRESENT vs ABSENT at the exact tight budget.
        let (text_frag, chunk_id) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("desk lamp on the left".into()),
            start_at: point(1000.0),
            end_at: point(1060.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(1060.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let model_a = Id::new([0xAA; 16]).unwrap();
        let (backfill_frag, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: chunk_id,
            model_root: model_a,
            nvfp4_payload: vec![0x11; 1296],
            source_image: None,
            codec_version: "nvfp4-spatial-pool-v1".into(),
            origin: VisualImpressionOrigin::Backfill,
            observed_at: BTreeSet::from([point(1100.0)]),
        })
        .unwrap();
        let (live_frag, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: chunk_id,
            model_root: model_a,
            nvfp4_payload: vec![0x22; 16 * 1296],
            source_image: None,
            codec_version: "nvfp4-hybrid-allvis-v1".into(),
            origin: VisualImpressionOrigin::Live,
            observed_at: BTreeSet::from([point(1061.0)]),
        })
        .unwrap();
        let present = text_frag.clone() + backfill_frag + live_frag;

        // Build identical-fact absent-payload scenario: keep text + codec/origin strings, omit payload blobs.
        let mut absent_blobs = text_frag.blobs().clone();
        absent_blobs
            .put::<UTF8String, _>("nvfp4-spatial-pool-v1".to_owned())
            .unwrap();
        absent_blobs
            .put::<UTF8String, _>("nvfp4-hybrid-allvis-v1".to_owned())
            .unwrap();
        absent_blobs
            .put::<UTF8String, _>("backfill".to_owned())
            .unwrap();
        absent_blobs
            .put::<UTF8String, _>("live".to_owned())
            .unwrap();

        let mut base_blobs = text_frag.blobs().clone();
        let base_reader = base_blobs.snapshot().unwrap();
        let base_spans = collect_chunk_spans(text_frag.facts());
        let base_cost = chunk_cost(
            &base_reader,
            text_frag.facts(),
            &base_spans,
            &mut [None],
            0,
            false,
            None,
        )
        .unwrap();

        let tight_fit = base_cost + VISUAL_IMPRESSION_BUDGET_CHARS;
        let tight_miss = tight_fit - 1;

        let mut present_blobs = present.blobs().clone();
        let present_reader = present_blobs.snapshot().unwrap();
        let absent_reader = absent_blobs.snapshot().unwrap();

        let rep_present = render_cover_report(
            present.facts(),
            &present_reader,
            &CoverOpts::plain(tight_fit),
            &mut |_| Ok(None),
        )
        .unwrap();
        let rep_absent = render_cover_report(
            present.facts(),
            &absent_reader,
            &CoverOpts::plain(tight_fit),
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(rep_present.entries, rep_absent.entries);
        assert_eq!(rep_present.entries.len(), 1);
        // Both live and backfill candidates are preserved in priority order (live first).
        assert_eq!(rep_present.entries[0].visual_impressions.len(), 2);
        assert_eq!(rep_present.entries[0].visual_impressions[0].origin, "live");
        assert_eq!(
            rep_present.entries[0].visual_impressions[1].origin,
            "backfill"
        );
        // At 1 char below tight_fit, both present and absent refuse identically.
        assert_eq!(
            render_cover_report(
                present.facts(),
                &present_reader,
                &CoverOpts::plain(tight_miss),
                &mut |_| Ok(None),
            )
            .unwrap()
            .entries
            .len(),
            0
        );
        assert_eq!(
            render_cover_report(
                present.facts(),
                &absent_reader,
                &CoverOpts::plain(tight_miss),
                &mut |_| Ok(None),
            )
            .unwrap()
            .entries
            .len(),
            0
        );

        // 2. Verify zero payload blob reads for BOTH selected AND unselected chunks.
        let (unsel_text, unsel_chunk) = chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text("a much longer unselected memory ".repeat(10)),
            start_at: point(100.0),
            end_at: point(160.0),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([point(160.0)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap();
        let (unsel_imp, _) = visual_impression_fragment(VisualImpressionDraft {
            about_chunk: unsel_chunk,
            model_root: model_a,
            nvfp4_payload: vec![0x99; 8 * 1296],
            source_image: None,
            codec_version: "nvfp4-unselected-codec-v1".into(),
            origin: VisualImpressionOrigin::Live,
            observed_at: BTreeSet::from([point(161.0)]),
        })
        .unwrap();
        let both = present + unsel_text + unsel_imp;
        let payload_handles: BTreeSet<[u8; 32]> = find!(
            h: Inline<Handle<RawBytes>>,
            pattern!(both.facts(), [{
                _?e @ metadata::tag: &KIND_VISUAL_IMPRESSION_NVFP4,
                visual_impression::nvfp4_payload: ?h,
            }])
        )
        .map(|h| h.raw)
        .collect();
        assert_eq!(payload_handles.len(), 3);

        let mut both_blobs = both.blobs().clone();
        let both_snap = both_blobs.snapshot().unwrap();
        let counting = CountingReader {
            inner: &both_snap,
            read_handles: RefCell::new(Vec::new()),
        };
        let rep_counted = render_cover_report(
            both.facts(),
            &counting,
            &CoverOpts::plain(tight_fit),
            &mut |_| Ok(None),
        )
        .unwrap();
        assert_eq!(rep_counted.entries.len(), 1);
        assert_eq!(rep_counted.entries[0].chunk, chunk_id);
        let payload_reads = counting
            .read_handles
            .borrow()
            .iter()
            .filter(|h| payload_handles.contains(*h))
            .count();
        assert_eq!(
            payload_reads, 0,
            "memory_cover must never read NVFP4 payload blobs (selected or unselected)"
        );
    }

    /// `neutral_sealed_min_level` keeps older finished buckets byte-identical
    /// across different authors and `--about` cues (including both equal-span
    /// representative choice and cheaper-authored-overlap substitution in
    /// `fill_piece`), while preserving personal selection in younger levels and
    /// the open tail.
    #[test]
    fn neutral_sealed_min_level_keeps_older_buckets_identical_while_leaving_level_0_personal() {
        use crate::schemas::archive::archive;

        let author_a = Id::new([0xA1; 16]).unwrap();
        let author_b = Id::new([0xB2; 16]).unwrap();
        let piece_s = (fill::PIECE_NS / 1_000_000_000) as f64;
        // Anchor `now = 200` (a multiple of 4 so level 0 holds 4 pieces [196..200)
        // and level 1 holds pieces [180..196), cleanly separated).
        let now_piece = 200i64;
        let t_of = |piece_idx: i64, offset_s: f64| -> Epoch {
            let secs = (piece_idx as f64) * piece_s + offset_s;
            Epoch::from_tai_seconds(secs)
        };

        let mut space = Fragment::empty();
        let mut add_chunk = |start: Epoch, end: Epoch, text: &str, author: Option<Id>| -> Id {
            let start_i: Inline<NsTAIInterval> = (start, start).try_to_inline().unwrap();
            let end_i: Inline<NsTAIInterval> = (end, end).try_to_inline().unwrap();
            let (mut frag, id) = chunk_fragment(ChunkDraft {
                content: ChunkDraftContent::Text(text.to_owned()),
                start_at: start_i,
                end_at: end_i,
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([end_i]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap();
            if let Some(a) = author {
                frag += entity! { ExclusiveId::force_ref(&id) @ archive::author: a };
            }
            space += frag;
            id
        };

        // 1) Oldest anchor in level 2 (piece 160) so buckets >= 3.
        add_chunk(
            t_of(160, 10.0),
            t_of(160, 100.0),
            "oldest anchor memory",
            None,
        );

        // 2) Level 1 (piece 184): equal-span pair authored by A vs B (same length so
        //    neutral tie-break is purely deterministic by ID, while author preference
        //    and --about would flip it if not neutralized).
        let l1_a = add_chunk(
            t_of(184, 100.0),
            t_of(184, 400.0),
            "level-one alpha sailing harbor timber",
            Some(author_a),
        );
        let l1_b = add_chunk(
            t_of(184, 100.0),
            t_of(184, 400.0),
            "level-one bravo espresso copper roast",
            Some(author_b),
        );

        // 3) Level 0 (piece 197): equal-span pair authored by A vs B.
        let l0_a = add_chunk(
            t_of(197, 100.0),
            t_of(197, 400.0),
            "level-zero alpha sailing harbor timber",
            Some(author_a),
        );
        let l0_b = add_chunk(
            t_of(197, 100.0),
            t_of(197, 400.0),
            "level-zero bravo espresso copper roast",
            Some(author_b),
        );

        // 4) Open piece (piece 200): equal-span pair authored by A vs B, setting `now = 200`.
        let open_a = add_chunk(
            t_of(200, 100.0),
            t_of(200, 400.0),
            "open alpha sailing harbor timber",
            Some(author_a),
        );
        let open_b = add_chunk(
            t_of(200, 100.0),
            t_of(200, 400.0),
            "open bravo espresso copper roast",
            Some(author_b),
        );

        let mut blobs = space.blobs().clone();
        let snap = blobs.snapshot().unwrap();

        let run = |author: Id, about: &str, min_lvl: Option<u32>| {
            let mut opts = CoverOpts::plain(40_000);
            opts.preferred_author = Some(author);
            opts.about = Some(about.to_owned());
            opts.neutral_sealed_min_level = min_lvl;
            render_cover_report(space.facts(), &snap, &opts, &mut |_| Ok(None)).unwrap()
        };

        // Current (None): A and B diverge in level 1, level 0, and open.
        let cur_a = run(author_a, "sailing", None);
        let cur_b = run(author_b, "espresso", None);
        let ids_of = |r: &CoverReport| -> Vec<(Option<u32>, Id)> {
            r.entries
                .iter()
                .map(|e| (e.sealed_level, e.chunk))
                .collect()
        };
        assert!(ids_of(&cur_a).contains(&(Some(1), l1_a)));
        assert!(ids_of(&cur_b).contains(&(Some(1), l1_b)));
        assert_ne!(l1_a, l1_b);

        // Some(1): level >= 1 entries (both IDs and rendered text) are IDENTICAL
        // across A and B, while level 0 and open still pick each author's own chunk.
        let ge1_a = run(author_a, "sailing", Some(1));
        let ge1_b = run(author_b, "espresso", Some(1));
        let ge1_prefix_a: Vec<_> = ge1_a
            .entries
            .iter()
            .filter(|e| e.sealed_level.is_some_and(|l| l >= 1))
            .map(|e| (e.sealed_level, e.chunk, e.body.clone()))
            .collect();
        let ge1_prefix_b: Vec<_> = ge1_b
            .entries
            .iter()
            .filter(|e| e.sealed_level.is_some_and(|l| l >= 1))
            .map(|e| (e.sealed_level, e.chunk, e.body.clone()))
            .collect();
        assert!(!ge1_prefix_a.is_empty());
        assert_eq!(
            ge1_prefix_a, ge1_prefix_b,
            "level >= 1 entries must be byte-identical under Some(1)"
        );
        assert!(ids_of(&ge1_a).contains(&(Some(0), l0_a)));
        assert!(ids_of(&ge1_b).contains(&(Some(0), l0_b)));
        assert!(ids_of(&ge1_a).contains(&(None, open_a)));
        assert!(ids_of(&ge1_b).contains(&(None, open_b)));

        // Some(0): ALL finished entries (level >= 0) are IDENTICAL across A and B,
        // while open (sealed_level == None) still picks each author's own chunk.
        let ge0_a = run(author_a, "sailing", Some(0));
        let ge0_b = run(author_b, "espresso", Some(0));
        let ge0_prefix_a: Vec<_> = ge0_a
            .entries
            .iter()
            .filter(|e| e.sealed_level.is_some())
            .map(|e| (e.sealed_level, e.chunk, e.body.clone()))
            .collect();
        let ge0_prefix_b: Vec<_> = ge0_b
            .entries
            .iter()
            .filter(|e| e.sealed_level.is_some())
            .map(|e| (e.sealed_level, e.chunk, e.body.clone()))
            .collect();
        assert_eq!(
            ge0_prefix_a, ge0_prefix_b,
            "all finished entries must be byte-identical under Some(0)"
        );
        assert!(ids_of(&ge0_a).contains(&(None, open_a)));
        assert!(ids_of(&ge0_b).contains(&(None, open_b)));
    }
}
