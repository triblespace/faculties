//! The Goals board and its priority order, read from any fact source.
//!
//! Everything here is a function of facts, a status register and a text
//! reader. Nothing opens a store, so the hosted tool and a guest faculty
//! loaded at runtime can compile this one file. Keep it that way: its only
//! crate-internal import is the schema in `schemas/compass.rs`.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;

use anybytes::View;
use anyhow::{bail, Context, Result};
use triblespace::core::metadata;
use triblespace::core::query::register::{resolve, StatedOrder};
use triblespace::core::query::{ContainsConstraint, TriblePattern};
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::*;

use crate::schemas::compass::{
    board, interval_key, latest_status_event, text_handle, IntervalValue, TextHandle,
    DEFAULT_STATUSES, KIND_GOAL_ID, KIND_NOTE_ID, KIND_PRIORITY_ID, KIND_STATUS_ID,
};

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

/// A rendered board and the advisory notes about it.
///
/// `notes` is empty for every board a well-behaved, sequential writer
/// produces over a complete read. It speaks of priority data such writers do
/// not make (a cycle, a snapshot that ranks over itself), and of foundations
/// the read could not load; the board is read regardless.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Board {
    pub text: String,
    pub notes: Vec<String>,
}

pub(crate) fn normalize_status(status: String) -> String {
    status.trim().to_lowercase()
}

pub(crate) fn validate_label(label: &str, value: &str) -> Result<()> {
    if value.as_bytes().iter().any(|b| *b == 0) {
        bail!("{label} contains NUL bytes: {value}");
    }
    Ok(())
}

/// All goal IDs.
pub(crate) fn all_goal_ids<P: TriblePattern>(space: &P) -> Vec<Id> {
    find!(id: Id, pattern!(space, [{ ?id @ metadata::tag: &KIND_GOAL_ID }])).collect()
}

/// Every distinct title of a goal, sorted by text.
///
/// The schema cannot express cardinality, so a goal may hold several titles
/// (two writers, a merge). Each is read; none is chosen over another. A goal
/// whose title has not arrived has none.
pub(crate) fn task_titles<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    task_id: Id,
) -> Result<Vec<String>> {
    let mut titles: Vec<String> =
        find!(h: TextHandle, pattern!(space, [{ task_id @ board::title: ?h }]))
            .map(|handle| read_text(reader, handle))
            .collect::<Result<_>>()?;
    titles.sort();
    titles.dedup();
    Ok(titles)
}

/// A goal's titles as one line: each distinct title, sorted, joined by
/// " / ". One title reads as itself, and no title as the empty string.
pub(crate) fn task_title<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    task_id: Id,
) -> Result<String> {
    Ok(task_titles(reader, space, task_id)?.join(" / "))
}

/// The text of a status or tag word. A word whose handle is that of one of
/// `known` (the default statuses, and whatever a filter named) takes that text
/// without fetching its blob; any other is read.
pub(crate) fn word(
    reader: &impl BlobStoreGet,
    handle: TextHandle,
    known: &[&str],
) -> Result<String> {
    match known.iter().find(|word| text_handle(word) == handle) {
        Some(word) => Ok((*word).to_owned()),
        None => read_text(reader, handle),
    }
}

pub(crate) fn task_tags<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    task_id: Id,
    known: &[&str],
) -> Result<Vec<String>> {
    let mut tags: Vec<String> = find!(
        tag: TextHandle,
        pattern!(space, [{ task_id @ metadata::tag: &KIND_GOAL_ID, board::tag: ?tag }])
    )
    .map(|tag| word(reader, tag, known))
    .collect::<Result<_>>()?;
    tags.sort();
    tags.dedup();
    Ok(tags)
}

/// Every parent a goal names, in id order. A parent need not be present.
pub(crate) fn task_parents<P: TriblePattern>(space: &P, task_id: Id) -> Vec<Id> {
    let mut parents: Vec<Id> =
        find!(p: Id, pattern!(space, [{ task_id @ board::parent: ?p }])).collect();
    parents.sort();
    parents.dedup();
    parents
}

/// When a goal was created: the earliest of its creation times that decodes.
pub(crate) fn task_created_at<P: TriblePattern>(space: &P, task_id: Id) -> Option<IntervalValue> {
    find!(s: IntervalValue, pattern!(space, [{ task_id @ metadata::created_at: ?s }]))
        .filter_map(|at| Some((interval_key(at)?, at)))
        .min_by_key(|(key, at)| (*key, at.raw))
        .map(|(_, at)| at)
}

pub(crate) fn render_board<'a, P, R>(
    reader: &impl BlobStoreGet,
    space: &'a P,
    status_register: R,
    status_filter: &[String],
    tag_filter: &[String],
    show_done: bool,
) -> Result<String>
where
    P: TriblePattern,
    R: ContainsConstraint<'a, inlineencodings::GenId, Constraint: Send + Sync + 'a> + Copy,
{
    Ok(read_board(
        reader,
        space,
        status_register,
        status_filter,
        tag_filter,
        show_done,
    )?
    .text)
}

fn read_word_cached(
    reader: &impl BlobStoreGet,
    cache: &mut HashMap<TextHandle, String>,
    handle: TextHandle,
) -> Result<String> {
    if let Some(cached) = cache.get(&handle) {
        return Ok(cached.clone());
    }
    let decoded = read_text(reader, handle)?;
    cache.insert(handle, decoded.clone());
    Ok(decoded)
}

fn render_board_with_priorities<'a, P, R>(
    reader: &impl BlobStoreGet,
    space: &'a P,
    status_register: R,
    status_filter: &[String],
    tag_filter: &[String],
    show_done: bool,
) -> Result<Board>
where
    P: TriblePattern,
    R: ContainsConstraint<'a, inlineencodings::GenId, Constraint: Send + Sync + 'a> + Copy,
{
    let goal_ids = goal_ids(space);
    let prio_reading = priority_reading(space);
    let mut edges = prio_reading.edges;
    let mut parents_by_goal: HashMap<Id, Vec<Id>> = HashMap::new();
    for (child, parent) in find!(
        (child: Id, parent: Id),
        pattern!(space, [{ ?child @ board::parent: ?parent }])
    ) {
        if !goal_ids.contains(&child) {
            continue;
        }
        parents_by_goal.entry(child).or_default().push(parent);
        if goal_ids.contains(&parent) {
            edges.insert((child, parent));
        }
    }
    let (priority_ranks, cyclic) = priority_tiers(goal_ids.iter().copied(), &edges);
    let mut priority_notes = prio_reading.notes;
    if !cyclic.is_empty() {
        priority_notes.push(format!(
            "goals {} are on or below a priority cycle; they share the last priority tier",
            fmt_id_list(&cyclic),
        ));
    }

    let todo_handle = text_handle("todo");
    let done_handle = text_handle("done");
    let status_filter_handles: Vec<TextHandle> =
        status_filter.iter().map(|s| text_handle(s)).collect();
    let tag_filter_handles: Vec<TextHandle> = tag_filter.iter().map(|t| text_handle(t)).collect();

    // One bulk query for every goal's current status event (exact same
    // `(decoded_lower, status.raw)` tie-break as `latest_status_event`).
    let mut latest_by_goal: HashMap<Id, ((Option<i128>, [u8; 32]), TextHandle, IntervalValue)> =
        HashMap::new();
    for (goal, _event, status, at) in find!(
        (goal: Id, _event: Id, status: TextHandle, at: IntervalValue),
        and!(
            pattern!(space, [{ ?_event @
                metadata::tag: &KIND_STATUS_ID,
                board::status_of: ?goal,
                board::status: ?status,
                metadata::created_at: ?at,
            }]),
            status_register.has(_event),
        )
    ) {
        let decoded: Option<(i128, i128)> = at.try_from_inline().ok();
        let key = (decoded.map(|(lower, _)| lower), status.raw);
        match latest_by_goal.entry(goal) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((key, status, at));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if key >= entry.get().0 {
                    entry.insert((key, status, at));
                }
            }
        }
    }

    // One bulk query for all goal tags; filter by content handle before any blob fetch.
    let mut tag_handles_by_goal: HashMap<Id, BTreeSet<TextHandle>> = HashMap::new();
    for (goal, tag) in find!(
        (goal: Id, tag: TextHandle),
        pattern!(space, [{ ?goal @ board::tag: ?tag }])
    ) {
        if goal_ids.contains(&goal) {
            tag_handles_by_goal.entry(goal).or_default().insert(tag);
        }
    }

    let mut active_goals: Vec<(Id, TextHandle, Option<IntervalValue>)> = Vec::new();
    let mut active_set: HashSet<Id> = HashSet::new();
    for &task_id in &goal_ids {
        let latest = latest_by_goal.get(&task_id).copied();
        let status_handle = latest.map(|(_, status, _)| status).unwrap_or(todo_handle);
        if status_filter_handles.is_empty() {
            if !show_done && status_handle == done_handle {
                continue;
            }
        } else if !status_filter_handles.contains(&status_handle) {
            continue;
        }
        if !tag_filter_handles.is_empty() {
            let Some(tags) = tag_handles_by_goal.get(&task_id) else {
                continue;
            };
            if !tag_filter_handles
                .iter()
                .any(|wanted| tags.contains(wanted))
            {
                continue;
            }
        }
        active_set.insert(task_id);
        active_goals.push((task_id, status_handle, latest.map(|(_, _, at)| at)));
    }

    if active_goals.is_empty() {
        return Ok(Board {
            text: "No goals yet.\n".to_owned(),
            notes: priority_notes,
        });
    }

    // Anchor title, creation timestamp, and note-count queries on `active_set`
    // directly inside the join so shared multi-faculty collections (such as a
    // unified workspace pile) never scan unrelated `metadata::created_at` facts.
    let mut title_handles_by_goal: HashMap<Id, BTreeSet<TextHandle>> = HashMap::new();
    for (goal, handle) in find!(
        (goal: Id, handle: TextHandle),
        and!(
            active_set.has(goal),
            pattern!(space, [{ ?goal @ board::title: ?handle }])
        )
    ) {
        title_handles_by_goal
            .entry(goal)
            .or_default()
            .insert(handle);
    }

    let mut created_at_by_goal: HashMap<Id, (i128, IntervalValue)> = HashMap::new();
    for (goal, at) in find!(
        (goal: Id, at: IntervalValue),
        and!(
            active_set.has(goal),
            pattern!(space, [{ ?goal @ metadata::created_at: ?at }])
        )
    ) {
        let Some(key) = interval_key(at) else {
            continue;
        };
        match created_at_by_goal.entry(goal) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert((key, at));
            }
            std::collections::hash_map::Entry::Occupied(mut entry) => {
                if (key, at.raw) < (entry.get().0, entry.get().1.raw) {
                    entry.insert((key, at));
                }
            }
        }
    }

    let mut notes_by_goal: HashMap<Id, HashSet<Id>> = HashMap::new();
    for (goal, note) in find!(
        (goal: Id, note: Id),
        and!(
            active_set.has(goal),
            pattern!(space, [{ ?note @ metadata::tag: &KIND_NOTE_ID, board::task: ?goal, board::note: _?body }])
        )
    ) {
        notes_by_goal.entry(goal).or_default().insert(note);
    }

    let mut word_cache: HashMap<TextHandle, String> = HashMap::new();
    for w in DEFAULT_STATUSES {
        word_cache.insert(text_handle(w), w.to_owned());
    }
    for w in status_filter {
        word_cache.insert(text_handle(w), w.clone());
    }
    for w in tag_filter {
        word_cache.insert(text_handle(w), w.clone());
    }

    let mut columns: HashMap<String, Vec<TaskRow>> = HashMap::new();
    for (task_id, status_handle, status_at) in active_goals {
        let status = read_word_cached(reader, &mut word_cache, status_handle)?;
        let mut tags: Vec<String> = match tag_handles_by_goal.get(&task_id) {
            Some(handles) => handles
                .iter()
                .map(|&handle| read_word_cached(reader, &mut word_cache, handle))
                .collect::<Result<_>>()?,
            None => Vec::new(),
        };
        tags.sort();
        tags.dedup();

        let mut titles: Vec<String> = match title_handles_by_goal.get(&task_id) {
            Some(handles) => handles
                .iter()
                .map(|&handle| read_text(reader, handle))
                .collect::<Result<_>>()?,
            None => Vec::new(),
        };
        titles.sort();
        titles.dedup();
        let title = titles.join(" / ");

        let created_key = created_at_by_goal.get(&task_id).map(|(key, _)| *key);
        let notes = notes_by_goal.get(&task_id).map_or(0, HashSet::len);
        let mut parents = parents_by_goal.remove(&task_id).unwrap_or_default();
        parents.sort();
        parents.dedup();

        let sort_key = status_at
            .and_then(interval_key)
            .or(created_key)
            .unwrap_or(0);
        columns.entry(status).or_default().push(TaskRow {
            id: task_id,
            id_hex: format!("{task_id:x}"),
            title,
            tags,
            sort_key,
            note_count: notes,
            parents,
        });
    }

    let mut ordered_statuses = Vec::new();
    for status in DEFAULT_STATUSES {
        if columns.contains_key(status) {
            ordered_statuses.push(status.to_string());
        }
    }
    let mut extras: Vec<String> = columns
        .keys()
        .filter(|s| !DEFAULT_STATUSES.contains(&s.as_str()))
        .cloned()
        .collect();
    extras.sort();
    ordered_statuses.extend(extras);

    let mut output = String::new();
    for status in ordered_statuses {
        let rows = columns.remove(&status).unwrap_or_default();
        writeln!(output)?;
        writeln!(output, "== {} ({}) ==", status.to_uppercase(), rows.len())?;
        let ordered = order_rows(rows, &priority_ranks);
        for (row, depth) in ordered {
            let indent = "  ".repeat(depth);
            writeln!(
                output,
                "{}- [{}] {}{}{}",
                indent,
                row.id_hex,
                row.title,
                row.tag_suffix(),
                row.note_suffix()
            )?;
        }
    }
    writeln!(output)?;
    Ok(Board {
        text: output,
        notes: priority_notes,
    })
}

#[derive(Debug, Clone)]
struct TaskRow {
    id: Id,
    id_hex: String,
    title: String,
    tags: Vec<String>,
    sort_key: i128,
    note_count: usize,
    /// Every parent the goal names, in id order; it nests under the first
    /// one the board also shows.
    parents: Vec<Id>,
}

impl TaskRow {
    fn tag_suffix(&self) -> String {
        if self.tags.is_empty() {
            String::new()
        } else {
            format!(
                " {}",
                self.tags
                    .iter()
                    .map(|t| format!("#{t}"))
                    .collect::<Vec<_>>()
                    .join(" ")
            )
        }
    }

    fn note_suffix(&self) -> String {
        if self.note_count == 0 {
            String::new()
        } else if self.note_count == 1 {
            " (1 note)".to_string()
        } else {
            format!(" ({} notes)", self.note_count)
        }
    }
}

fn order_rows(rows: Vec<TaskRow>, ranks: &BTreeMap<Id, usize>) -> Vec<(TaskRow, usize)> {
    let mut by_id: HashMap<Id, TaskRow> = HashMap::new();
    for row in rows {
        by_id.insert(row.id, row);
    }
    let ids: HashSet<Id> = by_id.keys().copied().collect();
    let mut children: HashMap<Id, Vec<Id>> = HashMap::new();
    let mut roots = Vec::new();

    for (id, row) in &by_id {
        if let Some(parent) = row.parents.iter().find(|parent| ids.contains(*parent)) {
            children.entry(*parent).or_default().push(*id);
            continue;
        }
        roots.push(*id);
    }

    let sort_ids = |items: &mut Vec<Id>| {
        items.sort_by(|a, b| {
            let a_rank = ranks.get(a).copied().unwrap_or(usize::MAX);
            let b_rank = ranks.get(b).copied().unwrap_or(usize::MAX);
            match a_rank.cmp(&b_rank) {
                std::cmp::Ordering::Equal => {
                    // Fall back to timestamp (most recent first)
                    let a_key = by_id.get(a).map(|row| row.sort_key).unwrap_or(0);
                    let b_key = by_id.get(b).map(|row| row.sort_key).unwrap_or(0);
                    b_key.cmp(&a_key).then_with(|| a.cmp(b))
                }
                other => other,
            }
        });
    };

    sort_ids(&mut roots);
    for kids in children.values_mut() {
        sort_ids(kids);
    }

    let mut ordered = Vec::new();
    let mut visited = HashSet::new();

    fn walk(
        id: Id,
        depth: usize,
        by_id: &HashMap<Id, TaskRow>,
        children: &HashMap<Id, Vec<Id>>,
        visited: &mut HashSet<Id>,
        out: &mut Vec<(TaskRow, usize)>,
    ) {
        if !visited.insert(id) {
            return;
        }
        let Some(row) = by_id.get(&id) else {
            return;
        };
        out.push((row.clone(), depth));
        if let Some(kids) = children.get(&id) {
            for kid in kids {
                walk(*kid, depth + 1, by_id, children, visited, out);
            }
        }
    }

    for root in roots {
        walk(root, 0, &by_id, &children, &mut visited, &mut ordered);
    }

    // Whatever no root reached sits on a parent cycle, which opaque ids can
    // form; it is shown from its smallest id, so the order is the same on
    // every read.
    let mut rest: Vec<Id> = by_id.keys().copied().collect();
    rest.sort();
    for id in rest {
        if !visited.contains(&id) {
            walk(id, 0, &by_id, &children, &mut visited, &mut ordered);
        }
    }

    ordered
}

/// Status filter words as the board compares them.
pub fn board_statuses(filter: Vec<String>) -> Result<Vec<String>> {
    let filter: Vec<String> = filter.into_iter().map(normalize_status).collect();
    for status in &filter {
        validate_label("status", status)?;
    }
    Ok(filter)
}

/// The goals board, with the advisory notes about its priority order.
///
/// `status_filter` holds words [`board_statuses`] returned.
pub fn read_board<'a, P, R>(
    reader: &impl BlobStoreGet,
    space: &'a P,
    status_register: R,
    status_filter: &[String],
    tag_filter: &[String],
    show_done: bool,
) -> Result<Board>
where
    P: TriblePattern,
    R: ContainsConstraint<'a, inlineencodings::GenId, Constraint: Send + Sync + 'a> + Copy,
{
    render_board_with_priorities(
        reader,
        space,
        status_register,
        status_filter,
        tag_filter,
        show_done,
    )
}

/// The note tag that says its author cannot tell what a goal does, and so
/// cannot judge how important it is: a request for an explanation. It ranks
/// nothing and moves no status.
pub const UNCLEAR_TAG: &str = "unclear";

/// Note tag written when a player flags a goal that may no longer apply.
/// It ranks nothing and moves no status.
pub const RECHECK_TAG: &str = "recheck";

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

/// The priority game's pool: open goals (`todo`, `doing`, `blocked`, or no
/// status yet) with a title, except those awaiting explanation or review.
/// Status handles are compared as the board does, without loading every
/// goal's status text or title.
pub fn playable_goals<'a, P, R>(facts: &'a P, register: R) -> BTreeSet<Id>
where
    P: TriblePattern,
    R: ContainsConstraint<'a, inlineencodings::GenId, Constraint: Send + Sync + 'a> + Copy,
{
    let unclear = unclear_goals(facts);
    let recheck = recheck_goals(facts);
    let open = ["todo", "doing", "blocked"].map(text_handle);
    find!(goal: Id, pattern!(facts, [{ ?goal @
        metadata::tag: &KIND_GOAL_ID,
        board::title: _?title,
    }]))
    .filter(|&goal| {
        !unclear.contains(&goal)
            && !recheck.contains(&goal)
            && latest_status_event(facts, register, goal)
                .is_none_or(|(_, status, _)| open.contains(&status))
    })
    .collect()
}

/// One key for a pair, whichever way round it was offered.
pub fn pair_key(a: Id, b: Id) -> (Id, Id) {
    if a <= b {
        (a, b)
    } else {
        (b, a)
    }
}

/// splitmix64: small, seedable, and enough for a tie-break.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

/// Every goal reachable from each of `starts` through `edges`.
pub fn reachable(edges: &BTreeSet<(Id, Id)>, starts: &BTreeSet<Id>) -> HashMap<Id, HashSet<Id>> {
    let mut lower = HashMap::<Id, Vec<Id>>::new();
    for &(higher, below) in edges {
        lower.entry(higher).or_default().push(below);
    }
    starts
        .iter()
        .map(|&start| {
            let mut seen = HashSet::new();
            let mut pending = lower.get(&start).cloned().unwrap_or_default();
            while let Some(goal) = pending.pop() {
                if seen.insert(goal) {
                    pending.extend(lower.get(&goal).into_iter().flatten().copied());
                }
            }
            (start, seen)
        })
        .collect()
}

/// Choose the next pair of open goals to compare, or `None` when every pair
/// is already ordered or was offered this session.
///
/// Candidates are pairs with no priority path between them under
/// [`goal_priority_edges`]. Among them, a pair in one priority layer ranks
/// first, then the number of its goals that take part in no explicit
/// priority; ties are broken uniformly by `rng`, which also picks the
/// display order.
pub fn choose_pair<P: TriblePattern>(
    facts: &P,
    open: &BTreeSet<Id>,
    seen: &HashSet<(Id, Id)>,
    rng: &mut u64,
) -> Option<(Id, Id)> {
    let edges = goal_priority_edges(facts);
    let ranked: HashSet<Id> = active_priority_edges(facts)
        .into_iter()
        .flat_map(|(higher, lower)| [higher, lower])
        .collect();
    let layers = priority_ranks(open.iter().copied(), &edges);
    let reach = reachable(&edges, open);

    let goals: Vec<Id> = open.iter().copied().collect();
    let mut best: Option<((bool, u8), (Id, Id))> = None;
    let mut ties = 0u64;
    for (index, &a) in goals.iter().enumerate() {
        for &b in &goals[index + 1..] {
            if seen.contains(&pair_key(a, b)) || reach[&a].contains(&b) || reach[&b].contains(&a) {
                continue;
            }
            let score = (
                layers.get(&a) == layers.get(&b),
                u8::from(!ranked.contains(&a)) + u8::from(!ranked.contains(&b)),
            );
            match best {
                Some((current, _)) if score < current => {}
                Some((current, _)) if score == current => {
                    // Reservoir sampling: each tied pair is kept with equal
                    // probability without collecting them.
                    ties += 1;
                    if next_random(rng) % ties == 0 {
                        best = Some((score, (a, b)));
                    }
                }
                _ => {
                    ties = 1;
                    best = Some((score, (a, b)));
                }
            }
        }
    }
    best.map(|(_, (a, b))| {
        if next_random(rng) & 1 == 0 {
            (a, b)
        } else {
            (b, a)
        }
    })
}

/// The pairs a `goals_priority_pair` request asks to skip, keyed either way
/// round. Each entry is two full goal IDs.
pub fn priority_pair_skips(skip: &[[String; 2]]) -> Result<HashSet<(Id, Id)>> {
    let parse = |s: &str| Id::from_hex(s).context("expected a full goal id in skip");
    skip.iter()
        .map(|[a, b]| Ok(pair_key(parse(a)?, parse(b)?)))
        .collect()
}

/// `goals_priority_pair`'s answer: the two goals [`choose_pair`] offers from
/// [`playable_goals`] for `seed`, one `[id] (status) title` line each, or the
/// number of playable goals when no unskipped incomparable pair is left.
pub fn priority_pair<'a, P, R>(
    reader: &impl BlobStoreGet,
    facts: &'a P,
    register: R,
    seed: u64,
    seen: &HashSet<(Id, Id)>,
) -> Result<String>
where
    P: TriblePattern,
    R: ContainsConstraint<'a, inlineencodings::GenId, Constraint: Send + Sync + 'a> + Copy,
{
    let open = playable_goals(facts, register);
    let mut rng = seed;
    let mut text = String::new();
    if let Some((a, b)) = choose_pair(facts, &open, seen, &mut rng) {
        for goal in [a, b] {
            let status = latest_status_event(facts, register, goal)
                .map(|(_, status, _)| word(reader, status, &DEFAULT_STATUSES))
                .transpose()?
                .unwrap_or_else(|| "todo".to_owned());
            writeln!(
                text,
                "[{goal:x}] ({status}) {}",
                task_title(reader, facts, goal)?
            )?;
        }
    } else {
        writeln!(
            text,
            "No unskipped incomparable pair among {} playable goals in this view.",
            open.len()
        )?;
    }
    Ok(text)
}
