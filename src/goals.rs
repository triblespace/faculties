//! Collection-native Goals values and semantic views.
//!
//! Goals is deliberately a small event algebra, not a mutable board
//! snapshot protocol. Goals and notes are stable occurrence anchors; status
//! and priority changes are immutable events. The collection value is their
//! set union. Reads derive the current view with one deterministic rule:
//! timestamp first, event id second. Replica merge therefore cannot make the
//! visible board depend on insertion or iteration order.
//!
//! Priorities are reified as priority snapshots
//! ([`priority_snapshot_fragment`]): one goal's place in the order at one
//! time, ranking over a set of other snapshots. The snapshot id is derived
//! from the ids it ranks over, so a well-behaved writer cannot build a
//! cycle; a reader still reads one, and notes it, when a bug or a hand-written
//! entity brings it. Which snapshot of a goal is current is a register over
//! `(priority_of, created_at)`, like status. The pairwise
//! `prioritize`/`deprioritize` events written before snapshots existed stay
//! in the pile (open world) and are not read: only snapshots make priority
//! edges ([`active_priority_edges`]).

pub mod cli;
pub mod mcp;
pub mod operations;
mod render;

pub use operations::{
    AddOptions, AddedGoal, AddedNote, Board, GoalNote, GoalReading, GoalState, Goals, ListOptions,
    MovedGoal, NoteOptions, PriorityChange, TaggedGoal,
};

use crate::storage::FactRead;
use std::collections::{BTreeMap, BTreeSet};
use triblespace::core::collection::lww_register::register_coordinates;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use anybytes::View;
use anyhow::{bail, Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use triblespace::core::collection::lww_register::{LwwIndex, LwwQuery, LwwRegisterBlob};
use triblespace::core::collection::{
    CollectionCommit, CollectionRead, CollectionRegistrationError, CollectionSnapshotExt,
    CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::core::query::register::{resolve, StatedOrder};
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
use triblespace::core::repo::pile::{Pile, PileSnapshot};
use triblespace::core::repo::{BlobStoreGet, CapabilityProofRead, SnapshotSource};
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::*;

use crate::collection_names::open_configured;
use crate::schemas::compass::{
    board, DEFAULT_SCOPE_ID, KIND_GOAL_ID, KIND_NOTE_ID, KIND_PRIORITY_ID, KIND_SPECS,
    KIND_STATUS_ID,
};
use crate::storage::FactArchive;

pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;
pub type IntervalValue = Inline<inlineencodings::NsTAIInterval>;

/// One coherent Goals source snapshot plus its maintained status register.
///
/// Facts, positive status membership, and blob reader are captured at one
/// immutable store observation without requiring equal support. Maintained
/// artifacts are cache exhaust, never additional semantic authority.
pub struct GoalsSnapshot<R = PileSnapshot> {
    facts: FactArchive,
    store_snapshot: R,
    status: LwwQuery,
}

impl<R> GoalsSnapshot<R> {
    /// Shard-preserving facts admitted by this exact snapshot.
    pub fn facts(&self) -> &FactArchive {
        &self.facts
    }

    /// Store snapshot captured with this exact collection view.
    pub fn store_snapshot(&self) -> &R {
        &self.store_snapshot
    }

    /// Known complete LWW winners attached from the same store observation.
    pub fn status_register(&self) -> &LwwQuery {
        &self.status
    }

    /// Consume the coherent snapshot into facts, store snapshot, and status index.
    pub fn into_parts(self) -> (FactArchive, R, LwwQuery) {
        (self.facts, self.store_snapshot, self.status)
    }
}

/// The exact maintained LWW projection used for current Goals status.
pub fn status_register_collection<S>(
    store: &mut S,
    authority: VerifyingKey,
) -> Result<Collection<LwwRegisterBlob>>
where
    S: CollectionStoreExt + SnapshotSource,
    <S as SnapshotSource>::Snapshot: BlobStoreGet + CapabilityProofRead + CollectionRead,
{
    let source = crate::collection_names::open_configured(store, DEFAULT_SCOPE_ID, authority)?;
    Ok(status_register_for_source(store, source)?)
}

pub(crate) fn status_register_for_source<S>(
    store: &mut S,
    source: Collection<blobencodings::SimpleArchive>,
) -> std::result::Result<Collection<LwwRegisterBlob>, CollectionRegistrationError<S::PutError>>
where
    S: CollectionStoreExt + SnapshotSource,
    <S as SnapshotSource>::Snapshot: BlobStoreGet + CapabilityProofRead,
{
    store.attach(
        source,
        register_coordinates(board::status_of.id(), metadata::created_at.id()),
    )
}

fn validate_label(label: &str, value: &str) -> Result<()> {
    if value.bytes().any(|byte| byte == 0) {
        bail!("{label} contains a NUL byte: {value}");
    }
    Ok(())
}

pub fn canonical_status(value: impl Into<String>) -> Result<String> {
    let value = value.into().trim().to_ascii_lowercase();
    validate_label("status", &value)?;
    Ok(value)
}

pub fn canonical_tags(values: impl IntoIterator<Item = String>) -> Result<Vec<String>> {
    let mut values: Vec<String> = values
        .into_iter()
        .map(|value| value.trim().to_owned())
        .collect();
    for value in &values {
        validate_label("tag", value)?;
    }
    values.sort();
    values.dedup();
    Ok(values)
}

/// The `@label` tokens in a goal title or note body, in first-seen order and
/// deduplicated by [`crate::relations::lookup_key`].
///
/// A token starts at the beginning of the text or after a character that is
/// not alphanumeric, so `ada@example.org` mentions nobody. The label runs over
/// ASCII letters, digits, `_`, `.` and `-`, with trailing punctuation trimmed,
/// so `@ada.` names `ada`.
pub fn mention_labels(text: &str) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    let mut previous: Option<char> = None;
    let mut chars = text.char_indices().peekable();
    while let Some((at, ch)) = chars.next() {
        let starts = ch == '@' && !previous.is_some_and(char::is_alphanumeric);
        previous = Some(ch);
        if !starts {
            continue;
        }
        let rest = &text[at + 1..];
        let end = rest
            .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '-')))
            .unwrap_or(rest.len());
        let label = rest[..end].trim_end_matches(['_', '.', '-']);
        if !label.is_empty()
            && !labels.iter().any(|seen| {
                crate::relations::lookup_key(seen) == crate::relations::lookup_key(label)
            })
        {
            labels.push(label.to_owned());
        }
    }
    labels
}

/// The Relations anchors `targets` that a goal or note's text mentioned, as
/// an annotation beside that entity's core. The entity id is whatever its own
/// constructor derived; mentions never enter it.
pub fn mention_fragment(entity: Id, targets: &[Id]) -> Fragment {
    let targets = sorted_ids(targets.iter().copied());
    if targets.is_empty() {
        return Fragment::empty();
    }
    entity! { ExclusiveId::force_ref(&entity) @ board::mention*: targets.iter() }
}

fn sorted_ids(values: impl IntoIterator<Item = Id>) -> Vec<Id> {
    let mut values: Vec<Id> = values.into_iter().collect();
    values.sort_unstable();
    values.dedup();
    values
}

fn sorted_strings(values: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut values: Vec<String> = values.into_iter().collect();
    values.sort();
    values.dedup();
    values
}

/// Self-contained descriptions of Goals's published event kinds.
///
/// Adding these same facts to every authored action is harmless set
/// duplication and lets a fresh collection explain itself without a special
/// bootstrap transaction.
pub fn kind_catalog_fragment() -> Fragment {
    let mut fragment = Fragment::empty();
    for (id, label) in KIND_SPECS {
        let name = fragment.put::<blobencodings::UTF8String, _>(label.to_owned());
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::name: name };
    }
    fragment
}

/// One immutable goal occurrence with an identity derived from all of its
/// defining fields. Exact replay converges; the creation time distinguishes
/// otherwise-equal occurrences.
pub fn goal_fragment(
    title: impl Into<String>,
    tags: Vec<String>,
    parent: Option<Id>,
    created_at: IntervalValue,
) -> Result<(Fragment, Id)> {
    goal_fragment_impl(None, title, tags, parent, created_at)
}

fn goal_fragment_impl(
    goal: Option<Id>,
    title: impl Into<String>,
    tags: Vec<String>,
    parent: Option<Id>,
    created_at: IntervalValue,
) -> Result<(Fragment, Id)> {
    let tags = canonical_tags(tags)?;
    let mut fragment = Fragment::empty();
    let title = fragment.put::<blobencodings::UTF8String, _>(title.into());
    let record = if let Some(goal) = goal {
        entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: created_at,
            board::parent?: parent.as_ref(),
            board::tag*: tags.iter().map(String::as_str),
        }
    } else {
        entity! {
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: created_at,
            board::parent?: parent.as_ref(),
            board::tag*: tags.iter().map(String::as_str),
        }
    };
    let goal = record.root().expect("goal record exports one root");
    fragment += record;
    Ok((fragment, goal))
}

/// More `board::tag` facts on an existing goal, as an annotation beside its
/// core. The goal id is whatever its constructor derived; tags asserted later
/// never enter it, and no reader recomputes it. No time is written, so an
/// exact retry converges.
pub fn tag_fragment(goal: Id, tags: &[String]) -> Fragment {
    entity! { ExclusiveId::force_ref(&goal) @ board::tag*: tags.iter().map(String::as_str) }
}

/// One intrinsic status event. Exact replay has the same entity id; two
/// independently timed actions remain distinct events.
///
/// The goal is named through `board::status_of`, not `board::task`: this
/// event is a state of *the status of* that goal, which is a narrower claim
/// than *attached to* it and is the register's identity. `board::task`
/// remains readable on events written before that identity existed, but is
/// no longer written or read for status.
pub fn status_fragment(
    goal: Id,
    status: impl Into<String>,
    by: Option<Id>,
    created_at: IntervalValue,
) -> Result<Fragment> {
    let status = canonical_status(status)?;
    Ok(entity! {
        metadata::tag: &KIND_STATUS_ID,
        board::status_of: &goal,
        board::status: status.as_str(),
        board::by?: by.as_ref(),
        metadata::created_at: created_at,
    })
}

/// One independent note occurrence whose identity includes every immutable
/// field. Creation time distinguishes repeated prose while exact retries
/// converge to one occurrence.
#[allow(clippy::too_many_arguments)]
pub fn note_fragment(
    goal: Id,
    body: impl Into<String>,
    tags: Vec<String>,
    references: Vec<String>,
    supersedes: Vec<Id>,
    by: Option<Id>,
    created_at: IntervalValue,
) -> Result<(Fragment, Id)> {
    note_fragment_impl(
        None, goal, body, tags, references, supersedes, by, created_at,
    )
}

#[allow(clippy::too_many_arguments)]
fn note_fragment_impl(
    note: Option<Id>,
    goal: Id,
    body: impl Into<String>,
    tags: Vec<String>,
    references: Vec<String>,
    supersedes: Vec<Id>,
    by: Option<Id>,
    created_at: IntervalValue,
) -> Result<(Fragment, Id)> {
    let tags = canonical_tags(tags)?;
    let references = sorted_strings(references);
    let supersedes = sorted_ids(supersedes);
    let mut fragment = Fragment::empty();
    let body = fragment.put::<blobencodings::UTF8String, _>(body.into());
    let references: Vec<TextHandle> = references
        .into_iter()
        .map(|value| fragment.put::<blobencodings::UTF8String, _>(value))
        .collect();
    let record = if let Some(note) = note {
        entity! { ExclusiveId::force_ref(&note) @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: body,
            board::by?: by.as_ref(),
            board::tag*: tags.iter().map(String::as_str),
            board::reference*: references.iter(),
            metadata::supersedes*: supersedes.iter(),
            metadata::created_at: created_at,
        }
    } else {
        entity! {
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: body,
            board::by?: by.as_ref(),
            board::tag*: tags.iter().map(String::as_str),
            board::reference*: references.iter(),
            metadata::supersedes*: supersedes.iter(),
            metadata::created_at: created_at,
        }
    };
    let note = record.root().expect("note record exports one root");
    fragment += record;
    Ok((fragment, note))
}

/// Explicit-id constructors for migrations and fixtures which must replay a
/// preserved identity. Ordinary authoring must use [`goal_fragment`] and
/// [`note_fragment`], whose intrinsic roots make exact retries idempotent.
///
/// Readers deliberately do not distinguish records produced here from records
/// produced by the intrinsic constructors, and never recompute or compare an
/// id. The identifier substitution law is load-bearing: changing only an
/// entity id may affect idempotence, never meaning.
pub mod replay {
    use super::*;

    pub fn goal_fragment(
        goal: Id,
        title: impl Into<String>,
        tags: Vec<String>,
        parent: Option<Id>,
        created_at: IntervalValue,
    ) -> Result<Fragment> {
        super::goal_fragment_impl(Some(goal), title, tags, parent, created_at)
            .map(|(fragment, _)| fragment)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn note_fragment(
        note: Id,
        goal: Id,
        body: impl Into<String>,
        tags: Vec<String>,
        references: Vec<String>,
        supersedes: Vec<Id>,
        by: Option<Id>,
        created_at: IntervalValue,
    ) -> Result<Fragment> {
        super::note_fragment_impl(
            Some(note),
            goal,
            body,
            tags,
            references,
            supersedes,
            by,
            created_at,
        )
        .map(|(fragment, _)| fragment)
    }
}

pub fn goal_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(
        goal: Id,
        pattern!(facts, [{ ?goal @ metadata::tag: &KIND_GOAL_ID }])
    )
    .collect()
}

pub fn note_ids<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    find!(
        note: Id,
        pattern!(facts, [{ ?note @
            metadata::tag: &KIND_NOTE_ID,
            board::task: _?goal,
            board::note: _?body,
        }])
    )
    .collect()
}

/// One intrinsic priority snapshot: goal `goal`'s place in the priority
/// order, ranking over the priority snapshots `over`.
///
/// The identity core is the kind, the goal (`board::priority_of`), every
/// snapshot it ranks over (`board::over`) and the creation time, so the id is
/// derived from the ids it ranks over. A snapshot can therefore only name
/// snapshots that already exist, and no sequence of calls to this constructor
/// builds a cycle. That is a property of well-behaved writers only: a hand
/// written entity can still close one, and [`priority_reading`] reads it.
///
/// Re-prioritising a goal writes a new snapshot of it; which one is current is
/// the `(priority_of, created_at)` register, latest `(created_at, id)` wins,
/// exactly the register Goals reads for status. A snapshot with no `over`
/// is a bottom priority: the goal is ranked, and ranks over nothing.
pub fn priority_snapshot_fragment(
    goal: Id,
    over: impl IntoIterator<Item = Id>,
    created_at: IntervalValue,
) -> (Fragment, Id) {
    let over = sorted_ids(over);
    let record = entity! {
        metadata::tag: &KIND_PRIORITY_ID,
        board::priority_of: &goal,
        board::over*: over.iter(),
        metadata::created_at: created_at,
    };
    let snapshot = record.root().expect("priority snapshot exports one root");
    (record, snapshot)
}

/// What one view's priority snapshots say, read the same way on every read.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PriorityReading {
    /// Goal-level `(higher, lower)` edges read from current snapshots.
    pub edges: BTreeSet<(Id, Id)>,
    /// Each goal's current snapshots under its register: one, unless the
    /// data holds a snapshot no intrinsic writer produces.
    pub current: BTreeMap<Id, BTreeSet<Id>>,
    /// Advisory notes about such data, sorted; never a refusal.
    pub notes: Vec<String>,
}

/// Read the goal-level priority edges from the priority snapshots.
///
/// Edges are read from snapshots, never from goal labels: projecting every
/// `over` link onto its goals would invent orders nobody asserted (B1 over
/// A0, then A2 over B1, is acyclic, but read as goals it says A > B > A).
///
/// For each goal G, each current snapshot P of G, and each snapshot Q that P
/// ranks over, with H a goal Q is a priority of (H not G):
/// - if Q is a current snapshot of H, G > H;
/// - if Q has been replaced, G > H still holds unless a current snapshot of H
///   reaches P through `over`: H then re-ranked itself above G knowing P, and
///   the older claim lapses (causal override). No writer cascade is needed.
///
/// Only direct links of current snapshots make edges; the order between
/// goals further down is whatever their own current snapshots say. A link to
/// a snapshot this view does not hold is ignored until it arrives.
///
/// Data no intrinsic writer produces is read, not refused, and noted:
/// a snapshot that reaches itself (a hand-built cycle) is read link by link
/// like any other; a goal with several current snapshots reads each; a
/// snapshot naming several goals is a snapshot of each. A goal-level cycle,
/// which two concurrent writers can produce honestly, is left for
/// [`priority_ranks`] to place in its final shared tier.
pub fn priority_reading<P: TriblePattern>(facts: &P) -> PriorityReading {
    read_priorities(facts, None)
}

/// The reading as it would be after `goal` gets a new snapshot ranking over
/// the current snapshots of `lowers` (a bottom snapshot for a lower goal that
/// has none), which is what the writer is about to commit. The hypothetical
/// snapshots carry fresh ids, which a reader never interprets.
pub fn priority_reading_after<P: TriblePattern>(
    facts: &P,
    goal: Id,
    lowers: impl IntoIterator<Item = Id>,
) -> PriorityReading {
    read_priorities(facts, Some((goal, lowers.into_iter().collect())))
}

fn read_priorities<P: TriblePattern>(
    facts: &P,
    write: Option<(Id, BTreeSet<Id>)>,
) -> PriorityReading {
    // Complete states only, as the status register's positive membership:
    // a snapshot with no creation time is in no register.
    let mut goals_of = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut snapshots_of = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (snapshot, goal) in find!(
        (snapshot: Id, goal: Id),
        pattern!(facts, [{ ?snapshot @
            metadata::tag: &KIND_PRIORITY_ID,
            board::priority_of: ?goal,
            metadata::created_at: _?at,
        }])
    ) {
        goals_of.entry(snapshot).or_default().insert(goal);
        snapshots_of.entry(goal).or_default().insert(snapshot);
    }
    let mut over = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (snapshot, lower) in find!(
        (snapshot: Id, lower: Id),
        pattern!(facts, [{ ?snapshot @
            metadata::tag: &KIND_PRIORITY_ID,
            board::over: ?lower,
        }])
    ) {
        over.entry(snapshot).or_default().insert(lower);
    }

    let register = StatedOrder::<_, inlineencodings::NsTAIInterval>::new(
        facts,
        board::priority_of.id(),
        metadata::created_at.id(),
    )
    .tiebreak_by_id();
    let mut current: BTreeMap<Id, BTreeSet<Id>> = snapshots_of
        .iter()
        .map(|(&goal, candidates)| (goal, resolve(&register, candidates.iter().copied())))
        .filter(|(_, winners)| !winners.is_empty())
        .collect();
    if let Some((goal, lowers)) = write {
        let mut ranked = BTreeSet::new();
        for lower in lowers {
            if let Some(lower_current) = current.get(&lower) {
                ranked.extend(lower_current.iter().copied());
            } else {
                let bottom = genid().id;
                goals_of.insert(bottom, BTreeSet::from([lower]));
                current.insert(lower, BTreeSet::from([bottom]));
                ranked.insert(bottom);
            }
        }
        let snapshot = genid().id;
        goals_of.insert(snapshot, BTreeSet::from([goal]));
        over.insert(snapshot, ranked);
        current.insert(goal, BTreeSet::from([snapshot]));
    }

    let reaches = |from: &BTreeSet<Id>, target: Id| -> bool {
        let mut visited = BTreeSet::new();
        let mut pending: Vec<Id> = from
            .iter()
            .flat_map(|start| over.get(start).into_iter().flatten().copied())
            .collect();
        while let Some(node) = pending.pop() {
            if node == target {
                return true;
            }
            if visited.insert(node) {
                pending.extend(over.get(&node).into_iter().flatten().copied());
            }
        }
        false
    };

    let mut edges = BTreeSet::new();
    for (&goal, snapshots) in &current {
        for &snapshot in snapshots {
            for &lower in over.get(&snapshot).into_iter().flatten() {
                for &lower_goal in goals_of.get(&lower).into_iter().flatten() {
                    if lower_goal == goal {
                        continue;
                    }
                    let lower_current = current.get(&lower_goal);
                    let holds = match lower_current {
                        Some(lower_current) if lower_current.contains(&lower) => true,
                        Some(lower_current) => !reaches(lower_current, snapshot),
                        None => true,
                    };
                    if holds {
                        edges.insert((goal, lower_goal));
                    }
                }
            }
        }
    }

    let mut notes = Vec::new();
    for &snapshot in goals_of.keys() {
        if reaches(&BTreeSet::from([snapshot]), snapshot) {
            notes.push(format!(
                "priority snapshot {snapshot:x} ranks over itself through a cycle no intrinsic writer builds; its links are read as written"
            ));
        }
    }
    for (snapshot, goals) in &goals_of {
        if goals.len() > 1 {
            notes.push(format!(
                "priority snapshot {snapshot:x} is a priority of {} goals ({}); it is read for each",
                goals.len(),
                fmt_id_list(goals),
            ));
        }
    }
    for (goal, snapshots) in &current {
        if snapshots.len() > 1 {
            notes.push(format!(
                "goal {goal:x} has {} current priority snapshots ({}); each is read",
                snapshots.len(),
                fmt_id_list(snapshots),
            ));
        }
    }
    PriorityReading {
        edges,
        current,
        notes,
    }
}

fn fmt_id_list(ids: &BTreeSet<Id>) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Active explicit priority edges: those the current priority snapshots
/// make ([`priority_reading`]).
///
/// The pairwise `prioritize`/`deprioritize` events of the earlier form stay
/// in the pile and are not read; a board that held them is re-prioritised
/// or migrated, never interpreted beside the snapshots.
pub fn active_priority_edges<P: TriblePattern>(facts: &P) -> BTreeSet<(Id, Id)> {
    priority_reading(facts).edges
}

/// Advisory notes about the priority order of `goals` under `edges`: the
/// snapshot reading's own notes, then one naming the goals left on a cycle,
/// which share the final tier. Empty for every order a well-behaved,
/// sequential writer produces.
pub fn priority_notes<P: TriblePattern>(
    facts: &P,
    goals: impl IntoIterator<Item = Id>,
    edges: &BTreeSet<(Id, Id)>,
) -> Vec<String> {
    let mut notes = priority_reading(facts).notes;
    let (_, cyclic) = priority_tiers(goals, edges);
    if !cyclic.is_empty() {
        notes.push(format!(
            "goals {} are on or below a priority cycle; they share the last priority tier",
            fmt_id_list(&cyclic),
        ));
    }
    notes
}
/// The note tag that says its author cannot tell what a goal does, and so
/// cannot judge how important it is: a request for an explanation. It ranks
/// nothing and moves no status.
pub const UNCLEAR_TAG: &str = "unclear";

/// The body of the note [`Goals::mark_unclear`] writes.
pub const UNCLEAR_NOTE: &str =
    "Unclear: I can't tell what this goal does, so I can't judge its importance. Please explain it in a note.";

/// Note tag written by [`Goals::mark_recheck`] when a player flags a goal that
/// may no longer apply. It ranks nothing and moves no status.
pub const RECHECK_TAG: &str = "recheck";

/// The body of the note [`Goals::mark_recheck`] writes.
pub const RECHECK_NOTE: &str =
    "Recheck: this goal may no longer apply. Please review whether it is still relevant and confirm or close it in a note.";

fn unanswered_tagged_goals<P: TriblePattern>(facts: &P, tag: &str) -> BTreeSet<Id> {
    let superseded: BTreeSet<Id> = find!(
        (newer: Id, old: Id),
        pattern!(facts, [{ ?newer @
            metadata::tag: &KIND_NOTE_ID,
            metadata::supersedes: ?old,
        }])
    )
    .map(|(_, old)| old)
    .collect();
    find!(
        (goal: Id, note: Id),
        pattern!(facts, [{ ?note @
            metadata::tag: &KIND_NOTE_ID,
            board::task: ?goal,
            board::tag: tag,
        }])
    )
    .filter(|(_, note)| !superseded.contains(note))
    .map(|(goal, _)| goal)
    .collect()
}

/// Goals with an unanswered unclear note: a note tagged [`UNCLEAR_TAG`] that
/// no other note supersedes.
///
/// Nothing is retracted. The answer is an ordinary note on the goal that
/// supersedes the unclear note (`goals note <goal> ... --supersedes
/// <note>`), which Goals readings already treat as replacing it; an
/// unrelated later note, such as a progress note, answers nothing. A new
/// unclear note makes the goal unclear again.
pub fn unclear_goals<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    unanswered_tagged_goals(facts, UNCLEAR_TAG)
}

/// Goals with an unanswered recheck note: a note tagged [`RECHECK_TAG`] that
/// no other note supersedes.
///
/// Mirrors [`unclear_goals`]: flagging a goal for review ranks nothing and
/// moves no status; superseding the recheck note returns it to the game.
pub fn recheck_goals<P: TriblePattern>(facts: &P) -> BTreeSet<Id> {
    unanswered_tagged_goals(facts, RECHECK_TAG)
}

/// The complete priority relation used by Goals views.
///
/// Explicit priority assertions are joined with the structural rule that a
/// child precedes its parent. Keeping this interpretation here makes every
/// presentation of the board read the same partial order.
pub fn goal_priority_edges<P: TriblePattern>(facts: &P) -> BTreeSet<(Id, Id)> {
    with_structure(facts, active_priority_edges(facts))
}

/// [`goal_priority_edges`] as it would be after the write
/// [`priority_reading_after`] describes.
pub fn goal_priority_edges_after<P: TriblePattern>(
    facts: &P,
    goal: Id,
    lowers: impl IntoIterator<Item = Id>,
) -> BTreeSet<(Id, Id)> {
    with_structure(facts, priority_reading_after(facts, goal, lowers).edges)
}

fn with_structure<P: TriblePattern>(
    facts: &P,
    mut edges: BTreeSet<(Id, Id)>,
) -> BTreeSet<(Id, Id)> {
    let goals = goal_ids(facts);
    for (child, parent) in find!(
        (child: Id, parent: Id),
        pattern!(facts, [{
            ?child @
                metadata::tag: &KIND_GOAL_ID,
                board::parent: ?parent,
        }])
    ) {
        if goals.contains(&parent) {
            edges.insert((child, parent));
        }
    }
    edges
}

/// Return whether adding `higher > lower` would close a priority cycle.
pub fn would_create_priority_cycle(edges: &BTreeSet<(Id, Id)>, higher: Id, lower: Id) -> bool {
    let mut visited = BTreeSet::new();
    let mut pending = vec![lower];
    while let Some(node) = pending.pop() {
        if node == higher {
            return true;
        }
        if !visited.insert(node) {
            continue;
        }
        pending.extend(
            edges
                .iter()
                .filter_map(|(from, to)| (*from == node).then_some(*to)),
        );
    }
    false
}

/// Assign topological priority tiers (lower is more important).
///
/// All currently maximal, mutually unordered goals share a tier, so callers
/// can use recency or another presentation concern as a genuine tie-breaker.
/// A malformed cyclic remainder shares one final tier instead of making a
/// read fail; writers still reject cycles with [`would_create_priority_cycle`].
pub fn priority_ranks(
    goal_ids: impl IntoIterator<Item = Id>,
    edges: &BTreeSet<(Id, Id)>,
) -> BTreeMap<Id, usize> {
    priority_tiers(goal_ids, edges).0
}

/// [`priority_ranks`], and the goals its final shared tier holds because
/// they are on or below a cycle (empty when the order is acyclic).
fn priority_tiers(
    goal_ids: impl IntoIterator<Item = Id>,
    edges: &BTreeSet<(Id, Id)>,
) -> (BTreeMap<Id, usize>, BTreeSet<Id>) {
    let goals: BTreeSet<Id> = goal_ids.into_iter().collect();
    let mut outgoing = BTreeMap::<Id, BTreeSet<Id>>::new();
    let mut incoming = goals
        .iter()
        .copied()
        .map(|goal| (goal, 0usize))
        .collect::<BTreeMap<_, _>>();

    for &(higher, lower) in edges {
        if goals.contains(&higher)
            && goals.contains(&lower)
            && outgoing.entry(higher).or_default().insert(lower)
        {
            *incoming.get_mut(&lower).expect("known priority goal") += 1;
        }
    }

    let mut frontier: BTreeSet<Id> = incoming
        .iter()
        .filter_map(|(&goal, &count)| (count == 0).then_some(goal))
        .collect();
    let mut ranks = BTreeMap::new();
    let mut rank = 0usize;
    while !frontier.is_empty() {
        let current = std::mem::take(&mut frontier);
        for goal in &current {
            ranks.insert(*goal, rank);
        }
        for goal in current {
            if let Some(lower_goals) = outgoing.get(&goal) {
                for lower in lower_goals {
                    let count = incoming.get_mut(lower).expect("known priority goal");
                    *count -= 1;
                    if *count == 0 {
                        frontier.insert(*lower);
                    }
                }
            }
        }
        rank += 1;
    }

    let mut cyclic = BTreeSet::new();
    for goal in goals {
        if let std::collections::btree_map::Entry::Vacant(entry) = ranks.entry(goal) {
            entry.insert(rank);
            cyclic.insert(goal);
        }
    }
    (ranks, cyclic)
}

pub fn read_text(reader: &impl BlobStoreGet, handle: TextHandle) -> Result<String> {
    let value: View<str> = reader.get(handle).context("load Goals text")?;
    Ok(value.to_string())
}

/// Read every Goals text that `facts` names through `reader`.
///
/// This is a writer confirming that what it just published is readable, at
/// its own write boundary, over its own facts. No reader calls it on a
/// collection: there a text that has not arrived is read, and reported, at
/// the point of use, and the rest of the view stays readable.
pub fn require_text_payloads(reader: &impl BlobStoreGet, facts: &TribleSet) -> Result<()> {
    let texts = [
        board::title.id(),
        board::note.id(),
        board::reference.id(),
        board::tag.id(),
        board::status.id(),
    ];
    for fact in facts {
        if texts.contains(fact.a()) {
            let handle = *fact.v::<inlineencodings::Handle<blobencodings::UTF8String>>();
            let _: View<str> = reader.get(handle).with_context(|| {
                format!("read Goals text payload {}", hex::encode_upper(handle.raw))
            })?;
        }
    }
    Ok(())
}

/// Materialize the complete WRITE-authorized Goals collection through an
/// already-open pile, for tests: the collection's facts, as they are.
/// Readers go through the stored indexes ([`materialize_indexed_collection`]).
#[cfg(test)]
pub(crate) fn materialize_collection(
    pile: &mut Pile,
    signer: &SigningKey,
) -> Result<(TribleSet, PileSnapshot)> {
    let collection = open_configured(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
    let store_snapshot = pile.snapshot().context("freeze Goals store snapshot")?;
    let facts = store_snapshot
        .collection(collection)
        .context("attach Goals collection")?
        .view::<TribleSet>()
        .context("read Goals collection")?;
    Ok((facts, store_snapshot))
}

/// Capture Goals facts and the positive status LWW index through one store
/// observation. An admitted producer first maintains the available mapping
/// inputs; other readers attach resident targets without publishing equations.
/// Missing source payloads do not block an already-readable target view.
pub async fn materialize_indexed_collection<S>(
    pile: &mut S,
    signer: &SigningKey,
) -> Result<GoalsSnapshot<S::Snapshot>>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let source = open_configured(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
    materialize_indexed_source(pile, source).await
}

/// Attach the resident Goals views: the fact archive carried over the
/// source and the status register.
///
/// A read attaches what the maintenance worker has carried and never
/// maintains. Under one-of-three roots every host key is admitted everywhere,
/// so a read that maintained when admitted paid the whole chain's catch-up on
/// every call: measured on sky, 2026-09-20, 49 seconds against 13.5 seconds
/// for the attach-only branch, and 956 seconds for the first read after a
/// write. A write ensures its own images before it returns, so its author
/// reads it back at once; a commit that arrived by sync and that nobody has
/// imaged yet waits for the worker, like one nobody has synced.
async fn materialize_indexed_source<S>(
    pile: &mut S,
    source: Collection<blobencodings::SimpleArchive>,
) -> Result<GoalsSnapshot<S::Snapshot>>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let succinct = pile.attach(source, simple_to_succinct())?;
    let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
    let status_target = status_register_for_source(pile, source)?;
    let store_snapshot = pile.snapshot().context("freeze resident Goals targets")?;
    let fact_archive = store_snapshot
        .read_facts(rank9)
        .context("read Goals fact collection")?;
    // Read the stored status register independently. Its maintenance may lag
    // the fact cover; a positive join uses only the winners actually present.
    let status = store_snapshot
        .attached(status_target)
        .context("observe Goals status register")?
        .view::<LwwIndex>()
        .context("read Goals status register")?
        .query()
        .context("prepare Goals status register query")?;
    Ok(GoalsSnapshot {
        facts: fact_archive,
        store_snapshot,
        status,
    })
}

/// Publish one complete Goals action through an already-open pile.
///
/// This is the commit and nothing else. The write path that calls it then
/// ensures the views derived from the Goals source, so the action is
/// readable through them before the command returns; a failure there is
/// reported as "committed, but ensuring failed", because the commit is
/// durable and must not be retried.
pub fn commit_collection<S>(
    pile: &mut S,
    signer: &SigningKey,
    fragment: Fragment,
) -> Result<CollectionCommit>
where
    S: CollectionStoreExt + SnapshotSource,
    S::Snapshot: BlobStoreGet + CollectionRead,
{
    let collection = open_configured(pile, DEFAULT_SCOPE_ID, signer.verifying_key())?;
    pile.commit(collection, signer, fragment)
        .context("commit Goals collection fragment")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hifitime::Epoch;
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
    use triblespace::core::repo::memoryrepo::MemoryRepo;

    fn at(value: i128) -> IntervalValue {
        let value = Epoch::from_unix_seconds(value as f64);
        (value, value).try_to_inline().unwrap()
    }

    /// What the maintenance worker does between reads: carry the source's
    /// commits through the chain and the status register.
    async fn carry(
        store: &mut MemoryRepo,
        source: Collection<blobencodings::SimpleArchive>,
        signer: &SigningKey,
    ) {
        let succinct = store.attach(source, simple_to_succinct()).unwrap();
        let rank9 = store.attach(source, raw_to_rank9(succinct)).unwrap();
        let status = status_register_for_source(store, source).unwrap();
        drop(store.maintain_attached(succinct, signer).await.unwrap());
        drop(store.maintain_attached(rank9, signer).await.unwrap());
        drop(store.maintain_attached(status, signer).await.unwrap());
    }

    /// An unmaintained register has no stored winners. The source remains
    /// named pending input until the host explicitly maintains its targets.
    #[test]
    fn an_unmaintained_status_register_waits_for_upkeep() {
        pollster::block_on(async {
            let owner = SigningKey::from_bytes(&[25; 32]);
            let mut store = MemoryRepo::for_host(owner.verifying_key());
            let source =
                crate::collection_names::open(&mut store, DEFAULT_SCOPE_ID, owner.verifying_key())
                    .unwrap();
            let (mut first, goal) = goal_fragment("first", vec![], None, at(1)).unwrap();
            first += status_fragment(goal, "doing", None, at(1)).unwrap();
            store.commit(source, &owner, first).unwrap();
            let resident = materialize_indexed_source(&mut store, source)
                .await
                .unwrap();
            let register = status_register_for_source(&mut store, source).unwrap();
            assert!(store
                .snapshot()
                .unwrap()
                .attached(register)
                .unwrap()
                .cover()
                .is_empty());
            assert!(crate::schemas::compass::latest_status_event(
                resident.facts(),
                resident.status_register(),
                goal,
            )
            .is_none());
            assert_eq!(
                store
                    .snapshot()
                    .unwrap()
                    .attached(register)
                    .unwrap()
                    .residual()
                    .len(),
                1
            );
            carry(&mut store, source, &owner).await;
            let current = materialize_indexed_source(&mut store, source)
                .await
                .unwrap();
            assert_eq!(
                crate::schemas::compass::latest_status_event(
                    current.facts(),
                    current.status_register(),
                    goal,
                )
                .unwrap()
                .1,
                crate::schemas::compass::text_handle("doing")
            );
        });
    }

    #[test]
    fn indexed_reads_attach_what_the_worker_carried_and_never_publish() {
        pollster::block_on(async {
            let owner = SigningKey::from_bytes(&[23; 32]);
            let reader = SigningKey::from_bytes(&[24; 32]);
            let mut store = MemoryRepo::for_host(owner.verifying_key());
            let source =
                crate::collection_names::open(&mut store, DEFAULT_SCOPE_ID, owner.verifying_key())
                    .unwrap();
            let (mut first, goal) = goal_fragment("earlier", vec![], None, at(1)).unwrap();
            first += status_fragment(goal, "todo", None, at(1)).unwrap();
            store.commit(source, &owner, first).unwrap();
            carry(&mut store, source, &owner).await;
            let warm = materialize_indexed_source(&mut store, source)
                .await
                .unwrap();
            assert_eq!(
                crate::schemas::compass::latest_status_event(
                    warm.facts(),
                    warm.status_register(),
                    goal,
                )
                .unwrap()
                .1,
                crate::schemas::compass::text_handle("todo"),
            );

            let (mut later, new_goal) = goal_fragment("later", vec![], None, at(2)).unwrap();
            later += status_fragment(new_goal, "todo", None, at(2)).unwrap();
            later += status_fragment(goal, "done", None, at(2)).unwrap();
            store.commit(source, &owner, later).unwrap();
            let before = store
                .snapshot()
                .unwrap()
                .records()
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();

            // Stored facts/status remain stable; pending input is not built by reads.
            for _signer in [&reader, &owner] {
                let resident = materialize_indexed_source(&mut store, source)
                    .await
                    .unwrap();
                assert_eq!(
                    find!(id: Id, pattern!(resident.facts(), [{ ?id @ metadata::tag: &KIND_GOAL_ID }]))
                        .collect::<BTreeSet<_>>(),
                    BTreeSet::from([goal]),
                );
                assert_eq!(
                    crate::schemas::compass::latest_status_event(
                        resident.facts(),
                        resident.status_register(),
                        goal,
                    )
                    .unwrap()
                    .1,
                    crate::schemas::compass::text_handle("todo"),
                );
                assert!(crate::schemas::compass::latest_status_event(
                    resident.facts(),
                    resident.status_register(),
                    new_goal,
                )
                .is_none());
                assert_eq!(
                    resident
                        .store_snapshot()
                        .records()
                        .unwrap()
                        .collect::<Result<Vec<_>, _>>()
                        .unwrap(),
                    before,
                    "a reader must not publish maintenance equations",
                );
            }

            carry(&mut store, source, &owner).await;
            let current = materialize_indexed_source(&mut store, source)
                .await
                .unwrap();
            assert_eq!(
                find!(id: Id, pattern!(current.facts(), [{ ?id @ metadata::tag: &KIND_GOAL_ID }]))
                    .collect::<BTreeSet<_>>(),
                BTreeSet::from([goal, new_goal]),
            );
            assert_eq!(
                crate::schemas::compass::latest_status_event(
                    current.facts(),
                    current.status_register(),
                    goal,
                )
                .unwrap()
                .1,
                crate::schemas::compass::text_handle("done"),
            );
        });
    }

    #[test]
    fn indexed_read_keeps_carried_targets_with_a_cold_new_source_member() {
        pollster::block_on(async {
            let owner = SigningKey::from_bytes(&[25; 32]);
            let mut store = MemoryRepo::for_host(owner.verifying_key());
            let source =
                crate::collection_names::open(&mut store, DEFAULT_SCOPE_ID, owner.verifying_key())
                    .unwrap();
            let (mut first, goal) = goal_fragment("resident goal", vec![], None, at(1)).unwrap();
            first += status_fragment(goal, "todo", None, at(1)).unwrap();
            store.commit(source, &owner, first).unwrap();
            carry(&mut store, source, &owner).await;

            let (mut later, new_goal) = goal_fragment("cold goal", vec![], None, at(2)).unwrap();
            later += status_fragment(new_goal, "todo", None, at(2)).unwrap();
            later += status_fragment(goal, "done", None, at(2)).unwrap();
            let mut remote = MemoryRepo::default();
            let arriving = remote.commit(source, &owner, later.clone()).unwrap();
            store
                .insert(triblespace::core::collection::CollectionRecord::Commit(
                    arriving,
                ))
                .unwrap();
            let cold =
                inlineencodings::Handle::<blobencodings::SimpleArchive>::from_hash(arriving.data());
            let before = store.snapshot().unwrap();
            assert!(!before.contains_blob(cold).unwrap());
            let records = before
                .records()
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap();

            let resident = materialize_indexed_source(&mut store, source)
                .await
                .unwrap();
            assert_eq!(goal_ids(resident.facts()), BTreeSet::from([goal]));
            assert_eq!(
                crate::schemas::compass::latest_status_event(
                    resident.facts(),
                    resident.status_register(),
                    goal,
                )
                .unwrap()
                .1,
                crate::schemas::compass::text_handle("todo"),
            );
            assert!(!resident.store_snapshot().contains_blob(cold).unwrap());
            assert_eq!(
                resident
                    .store_snapshot()
                    .records()
                    .unwrap()
                    .collect::<Result<Vec<_>, _>>()
                    .unwrap(),
                records,
                "a cold source member must not require a new read-side equation",
            );

            // Normal catch-up remains available once these exact bytes arrive
            // and the worker has carried them.
            assert_eq!(store.commit(source, &owner, later).unwrap(), arriving);
            carry(&mut store, source, &owner).await;
            let current = materialize_indexed_source(&mut store, source)
                .await
                .unwrap();
            assert_eq!(goal_ids(current.facts()), BTreeSet::from([goal, new_goal]));
            assert_eq!(
                crate::schemas::compass::latest_status_event(
                    current.facts(),
                    current.status_register(),
                    goal,
                )
                .unwrap()
                .1,
                crate::schemas::compass::text_handle("done"),
            );
        });
    }

    #[test]
    fn status_register_is_attached_to_its_source_and_carries_no_policy() {
        let mut store = MemoryRepo::default();
        let authority = SigningKey::from_bytes(&[13; 32]).verifying_key();
        let policy =
            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::delegable(authority));
        let source = store.collection("shared-compass", policy).unwrap();

        let register = status_register_for_source(&mut store, source).unwrap();
        let snapshot = store.snapshot().unwrap();
        let descriptor: TribleSet = snapshot.get(register.handle()).unwrap();

        assert_eq!(
            triblespace::core::collection::descriptor::parents(&descriptor).unwrap(),
            vec![source.handle()]
        );
        assert!(register.policy(&snapshot).is_err());
    }

    #[test]
    fn facts_ahead_of_status_register_do_not_admit_unknown_winners() {
        pollster::block_on(async {
            let signer = SigningKey::from_bytes(&[14; 32]);
            let goal = genid().id;
            let unseen_goal = genid().id;
            let initial = status_fragment(goal, "todo", None, at(1)).unwrap();
            let initial_id = initial.root().unwrap();
            let next = status_fragment(goal, "done", None, at(2)).unwrap();
            let next_id = next.root().unwrap();
            let unseen = status_fragment(unseen_goal, "doing", None, at(3)).unwrap();
            let unseen_id = unseen.root().unwrap();
            let mut store = MemoryRepo::for_host(signer.verifying_key());
            let source = store
                .collection(
                    "status-lag",
                    crate::collection_names::private_policy(signer.verifying_key()),
                )
                .unwrap();
            let target = status_register_for_source(&mut store, source).unwrap();
            store.commit(source, &signer, initial).unwrap();
            let ready = store.maintain_attached(target, &signer).await.unwrap();
            let lagging = ready
                .attached(target)
                .unwrap()
                .view::<LwwIndex>()
                .unwrap()
                .query()
                .unwrap();
            store.commit(source, &signer, next + unseen).unwrap();
            let snapshot = store.snapshot().unwrap();
            let facts = snapshot
                .collection(source)
                .unwrap()
                .view::<TribleSet>()
                .unwrap();
            assert_eq!(
                crate::schemas::compass::latest_status_event(&facts, &lagging, goal)
                    .unwrap()
                    .0,
                initial_id
            );
            assert_eq!(
                crate::schemas::compass::latest_status_event(&facts, &lagging, unseen_goal),
                None
            );

            let ready = store.maintain_attached(target, &signer).await.unwrap();
            let advanced = ready
                .attached(target)
                .unwrap()
                .view::<LwwIndex>()
                .unwrap()
                .query()
                .unwrap();
            assert_eq!(
                crate::schemas::compass::latest_status_event(&facts, &advanced, goal)
                    .unwrap()
                    .0,
                next_id
            );
            assert_eq!(
                crate::schemas::compass::latest_status_event(&facts, &advanced, unseen_goal)
                    .unwrap()
                    .0,
                unseen_id
            );
        });
    }

    /// Facts an open-world union can hold, each of which a reader of the whole
    /// collection once refused. Every one is now read: the view comes back and
    /// holds every fact that was committed.
    #[test]
    fn open_world_collection_facts_are_read_never_refused() {
        fn text(fragment: &mut Fragment, value: &str) -> TextHandle {
            fragment.put::<blobencodings::UTF8String, _>(value.to_owned())
        }
        let wide: IntervalValue = (Epoch::from_unix_seconds(1.0), Epoch::from_unix_seconds(2.0))
            .try_to_inline()
            .unwrap();
        let mut cases: Vec<(&str, Fragment)> = Vec::new();

        let goal = genid().id;
        let mut two_titles = Fragment::empty();
        let (alpha, beta) = (
            text(&mut two_titles, "alpha"),
            text(&mut two_titles, "beta"),
        );
        two_titles += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: alpha,
            metadata::created_at: at(1),
        };
        two_titles += entity! { ExclusiveId::force_ref(&goal) @ board::title: beta };
        cases.push(("a goal with two titles", two_titles));

        let goal = genid().id;
        let mut two_times = Fragment::empty();
        let title = text(&mut two_times, "twice created");
        two_times += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: at(1),
        };
        two_times += entity! { ExclusiveId::force_ref(&goal) @ metadata::created_at: at(2) };
        cases.push(("a goal with two creation times", two_times));

        let goal = genid().id;
        let mut two_parents = Fragment::empty();
        let title = text(&mut two_parents, "two parents");
        two_parents += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: at(1),
            board::parent: &genid().id,
        };
        two_parents += entity! { ExclusiveId::force_ref(&goal) @ board::parent: &genid().id };
        cases.push(("a goal with two parents", two_parents));

        let goal = genid().id;
        let mut interval = Fragment::empty();
        let title = text(&mut interval, "wide");
        interval += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: wide,
        };
        cases.push(("a goal created over an interval", interval));

        let goal = genid().id;
        let mut extra = Fragment::empty();
        let title = text(&mut extra, "carries a status");
        let doing = text(&mut extra, "doing");
        extra += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: at(1),
            board::status: doing,
        };
        cases.push(("a goal carrying a Goals attribute outside its core", extra));

        let entity = genid().id;
        let mut two_kinds = Fragment::empty();
        let title = text(&mut two_kinds, "goal and note");
        two_kinds += entity! { ExclusiveId::force_ref(&entity) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: at(1),
        };
        two_kinds += entity! { ExclusiveId::force_ref(&entity) @ metadata::tag: &KIND_NOTE_ID };
        cases.push(("an entity with two Goals kinds", two_kinds));

        let note = genid().id;
        let mut two_bodies = Fragment::empty();
        let (first, second) = (
            text(&mut two_bodies, "first"),
            text(&mut two_bodies, "second"),
        );
        two_bodies += entity! { ExclusiveId::force_ref(&note) @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &genid().id,
            board::note: first,
            metadata::created_at: at(1),
            board::by: &genid().id,
        };
        two_bodies += entity! { ExclusiveId::force_ref(&note) @
            board::note: second,
            board::task: &genid().id,
            board::by: &genid().id,
        };
        cases.push(("a note with two bodies, goals and authors", two_bodies));

        let note = genid().id;
        let mut no_body = Fragment::empty();
        no_body += entity! { ExclusiveId::force_ref(&note) @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &genid().id,
            metadata::created_at: at(1),
        };
        cases.push(("a note whose body has not arrived", no_body));

        let event = genid().id;
        let mut two_words = Fragment::empty();
        let (todo, done) = (text(&mut two_words, "todo"), text(&mut two_words, "done"));
        two_words += entity! { ExclusiveId::force_ref(&event) @
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &genid().id,
            board::status: todo,
            metadata::created_at: at(1),
        };
        two_words += entity! { ExclusiveId::force_ref(&event) @
            board::status: done,
            board::status_of: &genid().id,
            metadata::created_at: at(2),
        };
        cases.push(("a status event with two words, goals and times", two_words));

        let event = genid().id;
        let goal = genid().id;
        let mut reflexive = entity! { ExclusiveId::force_ref(&event) @
            metadata::tag: &crate::schemas::compass::KIND_PRIORITIZE_ID,
            board::higher: &goal,
            board::lower: &goal,
            metadata::created_at: at(1),
        };
        reflexive += entity! { ExclusiveId::force_ref(&event) @ board::higher: &genid().id };
        cases.push((
            "a priority event relating a goal to itself, twice higher",
            reflexive,
        ));

        let goal = genid().id;
        let mut absent = Fragment::empty();
        let title = text(&mut absent, "title not resident");
        absent += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: at(1),
        };
        absent.blobs_mut().keep([]);
        cases.push(("a goal whose title text is not resident", absent));

        let mut refused = Vec::new();
        for (case, fragment) in cases {
            let file = tempfile::NamedTempFile::new().unwrap();
            let signer = SigningKey::from_bytes(&[31; 32]);
            let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
            let expected = fragment.facts().clone();
            commit_collection(&mut pile, &signer, fragment).unwrap();
            match materialize_collection(&mut pile, &signer) {
                Ok((facts, _)) => assert!(
                    expected.difference(&facts).is_empty(),
                    "{case}: the view lost committed facts"
                ),
                Err(error) => refused.push(format!("{case}: {error:#}")),
            }
            pile.close().unwrap();
        }
        assert!(refused.is_empty(), "refused:\n{}", refused.join("\n"));
    }

    #[test]
    fn priority_ranks_are_partial_order_tiers() {
        let highest = Id::new([1; 16]).unwrap();
        let middle = Id::new([2; 16]).unwrap();
        let lowest = Id::new([3; 16]).unwrap();
        let unrelated = Id::new([4; 16]).unwrap();
        let edges = BTreeSet::from([(highest, middle), (middle, lowest)]);

        let ranks = priority_ranks([highest, middle, lowest, unrelated], &edges);

        assert_eq!(ranks[&highest], 0);
        assert_eq!(ranks[&unrelated], 0);
        assert_eq!(ranks[&middle], 1);
        assert_eq!(ranks[&lowest], 2);
    }

    #[test]
    fn goal_priority_edges_include_child_before_parent() {
        let parent = Id::new([1; 16]).unwrap();
        let child = Id::new([2; 16]).unwrap();
        let mut facts = TribleSet::new();
        facts += entity! { ExclusiveId::force_ref(&parent) @ metadata::tag: &KIND_GOAL_ID };
        facts += entity! { ExclusiveId::force_ref(&child) @
            metadata::tag: &KIND_GOAL_ID,
            board::parent: &parent,
        };

        assert!(goal_priority_edges(&facts).contains(&(child, parent)));
    }

    #[test]
    fn priority_cycle_check_follows_transitive_edges() {
        let high = Id::new([1; 16]).unwrap();
        let middle = Id::new([2; 16]).unwrap();
        let low = Id::new([3; 16]).unwrap();
        let edges = BTreeSet::from([(high, middle), (middle, low)]);

        assert!(would_create_priority_cycle(&edges, low, high));
        assert!(!would_create_priority_cycle(&edges, high, low));
    }

    #[test]
    fn exact_status_replay_has_one_intrinsic_identity() {
        let goal = genid().id;
        let first = status_fragment(goal, "Doing", None, at(11)).unwrap();
        let second = status_fragment(goal, "doing", None, at(11)).unwrap();
        assert_eq!(first.root(), second.root());
        assert_eq!(first.facts(), second.facts());
    }

    #[test]
    fn exact_goal_and_note_retries_converge() {
        let (first_goal, first_goal_id) =
            goal_fragment("same", vec!["one".into()], None, at(4)).unwrap();
        let (second_goal, second_goal_id) =
            goal_fragment("same", vec!["one".into()], None, at(4)).unwrap();
        assert_eq!(first_goal.root(), Some(first_goal_id));
        assert_eq!(second_goal.root(), Some(second_goal_id));
        assert_eq!(first_goal_id, second_goal_id);
        assert_eq!(first_goal, second_goal);

        let (first_note, first_note_id) = note_fragment(
            first_goal_id,
            "same",
            vec!["one".into()],
            vec!["wiki:abc".into()],
            vec![],
            None,
            at(5),
        )
        .unwrap();
        let (second_note, second_note_id) = note_fragment(
            second_goal_id,
            "same",
            vec!["one".into()],
            vec!["wiki:abc".into()],
            vec![],
            None,
            at(5),
        )
        .unwrap();
        assert_eq!(first_note.root(), Some(first_note_id));
        assert_eq!(second_note.root(), Some(second_note_id));
        assert_eq!(first_note_id, second_note_id);
        assert_eq!(first_note, second_note);
    }

    #[test]
    fn creation_time_distinguishes_repeated_goal_and_note_occurrences() {
        let (_, first_goal) = goal_fragment("same", vec![], None, at(4)).unwrap();
        let (_, second_goal) = goal_fragment("same", vec![], None, at(5)).unwrap();
        assert_ne!(first_goal, second_goal);

        let (_, first_note) =
            note_fragment(first_goal, "same", vec![], vec![], vec![], None, at(6)).unwrap();
        let (_, second_note) =
            note_fragment(first_goal, "same", vec![], vec![], vec![], None, at(7)).unwrap();
        assert_ne!(first_note, second_note);
    }

    #[test]
    fn extrinsic_goal_and_note_ids_are_substitutable_in_queries() {
        let goal = genid().id;
        let note = genid().id;
        let mut records =
            replay::goal_fragment(goal, "preserved", vec!["legacy".into()], None, at(4)).unwrap();
        records += replay::note_fragment(
            note,
            goal,
            "preserved note",
            vec![],
            vec![],
            vec![],
            None,
            at(5),
        )
        .unwrap();

        assert_eq!(goal_ids(records.facts()), BTreeSet::from([goal]));
        assert_eq!(note_ids(records.facts()), BTreeSet::from([note]));
        assert_eq!(
            find!(task: Id, pattern!(records.facts(), [{ note @ board::task: ?task }]))
                .collect::<Vec<_>>(),
            vec![goal]
        );
    }

    fn snapshot(goal: Id, over: &[Id], time: i128) -> (Fragment, Id) {
        priority_snapshot_fragment(goal, over.iter().copied(), at(time))
    }

    /// The same facts inserted in the opposite order.
    fn reversed(fragments: &[Fragment]) -> (TribleSet, TribleSet) {
        let mut forward = TribleSet::new();
        let mut backward = TribleSet::new();
        for fragment in fragments {
            forward += fragment.clone();
        }
        for fragment in fragments.iter().rev() {
            backward += fragment.clone();
        }
        (forward, backward)
    }

    /// A snapshot's id is derived from the ids it ranks over, so a writer
    /// using the intrinsic constructor can only name snapshots that exist
    /// already: however it builds, no snapshot reaches itself.
    #[test]
    fn a_writer_built_priority_chain_is_acyclic_by_construction() {
        let (a, b, c) = (genid().id, genid().id, genid().id);
        let (c0_record, c0) = snapshot(c, &[], 1);
        let (b1_record, b1) = snapshot(b, &[c0], 2);
        let (a2_record, a2) = snapshot(a, &[b1, c0], 3);
        assert_eq!(snapshot(a, &[c0, b1], 3).1, a2, "exact replay converges");
        assert_ne!(snapshot(a, &[b1], 3).1, a2, "the over-set is identity");
        let mut facts = TribleSet::new();
        for record in [c0_record, b1_record, a2_record] {
            facts += record;
        }
        let reading = priority_reading(&facts);
        assert_eq!(reading.edges, BTreeSet::from([(a, b), (a, c), (b, c)]));
        assert!(reading.notes.is_empty(), "{:?}", reading.notes);

        // Many re-prioritisations, each over snapshots that already exist.
        let goals: Vec<Id> = (0..5).map(|_| genid().id).collect();
        let mut built: Vec<Id> = Vec::new();
        let mut facts = TribleSet::new();
        for step in 0..40usize {
            let goal = goals[step % goals.len()];
            let over: Vec<Id> = built
                .iter()
                .enumerate()
                .filter(|(index, _)| (index * 7 + step) % 3 == 0)
                .map(|(_, id)| *id)
                .collect();
            let (record, id) = snapshot(goal, &over, step as i128);
            facts += record;
            built.push(id);
        }
        let reading = priority_reading(&facts);
        assert!(
            !reading
                .notes
                .iter()
                .any(|note| note.contains("ranks over itself")),
            "{:?}",
            reading.notes
        );
    }

    /// A buggy or hand-written pair of snapshots that rank over each other is
    /// read link by link, the same whatever order it arrived in, and noted.
    #[test]
    fn a_hand_built_cyclic_snapshot_pair_is_read_deterministically() {
        let (a, b) = (Id::new([1; 16]).unwrap(), Id::new([2; 16]).unwrap());
        let (p, q) = (Id::new([3; 16]).unwrap(), Id::new([4; 16]).unwrap());
        let first = entity! { ExclusiveId::force_ref(&p) @
            metadata::tag: &KIND_PRIORITY_ID,
            board::priority_of: &a,
            board::over: &q,
            metadata::created_at: at(1),
        };
        let second = entity! { ExclusiveId::force_ref(&q) @
            metadata::tag: &KIND_PRIORITY_ID,
            board::priority_of: &b,
            board::over: &p,
            metadata::created_at: at(1),
        };
        let (forward, backward) = reversed(&[first, second]);
        let reading = priority_reading(&forward);
        assert_eq!(reading, priority_reading(&backward));
        assert_eq!(reading.edges, BTreeSet::from([(a, b), (b, a)]));
        assert!(reading
            .notes
            .iter()
            .any(|note| note.contains(&format!("{p:x} ranks over itself"))));
        assert!(reading
            .notes
            .iter()
            .any(|note| note.contains(&format!("{q:x} ranks over itself"))));
        let edges = goal_priority_edges(&forward);
        let notes = priority_notes(&forward, [a, b], &edges);
        assert!(notes.iter().any(|note| note.contains("priority cycle")));
        let ranks = priority_ranks([a, b], &edges);
        assert_eq!(ranks[&a], ranks[&b]);
    }

    /// Astra's case: B1 ranks over A0, then A2 ranks over B1. The snapshot
    /// graph is acyclic; projecting it onto goal labels would invent
    /// A > B > A. Read from the current snapshots it says only A > B.
    #[test]
    fn current_snapshots_do_not_project_into_a_goal_cycle_nobody_asserted() {
        let (a, b) = (genid().id, genid().id);
        let (a0_record, a0) = snapshot(a, &[], 1);
        let (b1_record, b1) = snapshot(b, &[a0], 2);
        let (a2_record, a2) = snapshot(a, &[b1], 3);
        let (forward, backward) = reversed(&[a0_record, b1_record, a2_record]);
        let reading = priority_reading(&forward);
        assert_eq!(reading, priority_reading(&backward));
        assert_eq!(reading.edges, BTreeSet::from([(a, b)]));
        assert_eq!(reading.current[&a], BTreeSet::from([a2]));
        assert_eq!(reading.current[&b], BTreeSet::from([b1]));
        let edges = goal_priority_edges(&forward);
        assert!(priority_notes(&forward, [a, b], &edges).is_empty());
    }

    /// Re-prioritising writes a new snapshot; the register's latest
    /// `(created_at, id)` is current, and an equal time falls to the id.
    #[test]
    fn reprioritisation_goes_through_the_priority_register() {
        let (a, b, c) = (genid().id, genid().id, genid().id);
        let (b0_record, b0) = snapshot(b, &[], 1);
        let (c0_record, c0) = snapshot(c, &[], 1);
        let (a1_record, _) = snapshot(a, &[b0], 2);
        let (a2_record, a2) = snapshot(a, &[c0], 3);
        let (forward, backward) = reversed(&[b0_record, c0_record, a1_record, a2_record]);
        let reading = priority_reading(&forward);
        assert_eq!(reading, priority_reading(&backward));
        assert_eq!(reading.current[&a], BTreeSet::from([a2]));
        assert_eq!(reading.edges, BTreeSet::from([(a, c)]));

        let (over_b, over_b_id) = snapshot(a, &[b0], 4);
        let (over_c, over_c_id) = snapshot(a, &[c0], 4);
        let mut tied = forward.clone();
        tied += over_b;
        tied += over_c;
        let reading = priority_reading(&tied);
        let winner = over_b_id.max(over_c_id);
        assert_eq!(reading.current[&a], BTreeSet::from([winner]));
        let expected = if winner == over_b_id { (a, b) } else { (a, c) };
        assert_eq!(reading.edges, BTreeSet::from([expected]));
    }

    /// Sequential (2b): A over B, then B re-ranked over A's CURRENT snapshot.
    /// A's link is to B's replaced snapshot and B's current one reaches A's,
    /// so A > B lapses: B > A only, no cycle.
    #[test]
    fn re_ranking_over_the_current_snapshot_lapses_the_older_claim() {
        let (a, b) = (genid().id, genid().id);
        let (b0_record, b0) = snapshot(b, &[], 1);
        let (a1_record, a1) = snapshot(a, &[b0], 2);
        let (b2_record, _) = snapshot(b, &[a1], 3);
        let facts = reversed(&[b0_record, a1_record, b2_record]).0;
        assert_eq!(priority_reading(&facts).edges, BTreeSet::from([(b, a)]));
        let edges = goal_priority_edges(&facts);
        assert!(priority_notes(&facts, [a, b], &edges).is_empty());
    }

    /// (2b): B re-prioritised over an unrelated C does not reach A, so A's
    /// claim over B's replaced snapshot still holds.
    #[test]
    fn re_prioritising_over_an_unrelated_goal_keeps_the_older_claim() {
        let (a, b, c) = (genid().id, genid().id, genid().id);
        let (b0_record, b0) = snapshot(b, &[], 1);
        let (c0_record, c0) = snapshot(c, &[], 1);
        let (a1_record, _) = snapshot(a, &[b0], 2);
        let (b2_record, _) = snapshot(b, &[c0], 3);
        let facts = reversed(&[b0_record, c0_record, a1_record, b2_record]).0;
        assert_eq!(
            priority_reading(&facts).edges,
            BTreeSet::from([(a, b), (b, c)])
        );
    }

    /// Two writers, neither having seen the other's new snapshot, write A
    /// over B and B over A, each over the other's OLD snapshot. Neither
    /// override applies, so the board holds a goal-level cycle both of them
    /// asserted: read deterministically and noted, never refused.
    #[test]
    fn concurrent_mutual_rankings_are_a_noted_cycle_not_a_refusal() {
        let (a, b) = (genid().id, genid().id);
        let (a0_record, a0) = snapshot(a, &[], 1);
        let (b0_record, b0) = snapshot(b, &[], 1);
        let (a1_record, _) = snapshot(a, &[b0], 2);
        let (b1_record, _) = snapshot(b, &[a0], 2);
        let (forward, backward) = reversed(&[a0_record, b0_record, a1_record, b1_record]);
        let reading = priority_reading(&forward);
        assert_eq!(reading, priority_reading(&backward));
        assert_eq!(reading.edges, BTreeSet::from([(a, b), (b, a)]));
        let edges = goal_priority_edges(&forward);
        let notes = priority_notes(&forward, [a, b], &edges);
        assert_eq!(notes, priority_notes(&backward, [a, b], &edges));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains("priority cycle"), "{notes:?}");
        let ranks = priority_ranks([a, b], &edges);
        assert_eq!(ranks[&a], ranks[&b]);
    }

    /// The pairwise events written before snapshots existed stay in the
    /// pile and are not read: only snapshots make priority edges. A link to
    /// a snapshot this view does not hold is ignored until it arrives.
    #[test]
    fn pairwise_priority_events_are_not_read() {
        let (a, b, c) = (genid().id, genid().id, genid().id);
        let mut facts = TribleSet::new();
        facts += entity! {
            metadata::tag: &crate::schemas::compass::KIND_PRIORITIZE_ID,
            board::higher: &a,
            board::lower: &c,
            metadata::created_at: at(1),
        };
        let (b0_record, b0) = snapshot(b, &[], 1);
        facts += b0_record;
        facts += snapshot(a, &[b0, genid().id], 2).0;
        assert_eq!(priority_reading(&facts).edges, BTreeSet::from([(a, b)]));
        assert_eq!(active_priority_edges(&facts), BTreeSet::from([(a, b)]));
    }
}
