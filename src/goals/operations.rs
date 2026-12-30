//! Callable Goals operations over maintained immutable observations.
//!
//! Inputs are literal native values. CLI paths/pipes and MCP argument decoding
//! belong to their explicit frontends, never to these operations.

#[cfg(test)]
use super::read::render_board;
use super::read::{
    all_goal_ids, board_statuses, checked_status, heads_label, read_board, read_priority_layers,
    read_text, task_created_at,
    task_parents, task_tags, task_title, task_titles, word, Board,
};
#[cfg(test)]
use crate::collection_names::{open_configured, open_exact_in};
use crate::schemas::compass::{
    board, interval_key, IntervalValue, DEFAULT_SCOPE_ID as GOALS_SCOPE_ID,
    KIND_GOAL_ID, KIND_NOTE_ID, KIND_STATUS_ID, KNOWN_STATUSES,
};
use crate::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE_ID;
#[cfg(test)]
use crate::storage::FactRead;
use crate::storage::{self, AcquiringReader, FactArchive, FacultySnapshot, NodeKey, Storage};
use crate::{clock, goals, relations};
use anyhow::{bail, Context, Result};
use hifitime::Epoch;
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::metadata;
use triblespace::core::query::rangeconstraint::value_range;
#[cfg(test)]
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::prelude::*;
use triblespace_paths::{PathExpr, PathIndex, Step};

type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

/// Pile-backed Goals functionality, independent of either frontend.
/// Each operation observes a fresh maintained snapshot through its storage handle.
#[derive(Clone, Debug)]
pub struct Goals {
    storage: Storage,
}

#[derive(Clone, Copy, Debug)]
pub struct AddOptions<'a> {
    pub status: &'a str,
    pub parent: Option<&'a str>,
    pub tags: &'a [String],
    pub note: Option<&'a str>,
    /// Cooperative authorship claim, not authorization; never inferred from
    /// the process environment. A label or full id resolves through Relations.
    pub persona: Option<&'a str>,
}

impl Default for AddOptions<'_> {
    fn default() -> Self {
        Self {
            status: "curious",
            parent: None,
            tags: &[],
            note: None,
            persona: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct ListOptions<'a> {
    pub statuses: &'a [String],
    pub tags: &'a [String],
    pub all: bool,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct NoteOptions<'a> {
    pub tags: &'a [String],
    pub references: &'a [String],
    pub supersedes: &'a [String],
    pub persona: Option<&'a str>,
}

/// Identifiers of the complete action published by one add operation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddedGoal {
    pub goal: Id,
    pub status_event: Id,
    pub note: Option<Id>,
    /// `@label` tokens in the title or note that named no Relations person
    /// or group. The write succeeded; nobody was addressed by these.
    pub unresolved_mentions: Vec<String>,
    /// What the reads behind the write could not load
    /// ([`storage::unread_foundations_note`]); the write is stored.
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct MovedGoal {
    pub goal: Id,
    pub event: Id,
    pub status: String,
    /// What the read that resolved the goal could not load.
    pub notes: Vec<String>,
}

/// The tags one tag operation asserted on a goal.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TaggedGoal {
    pub goal: Id,
    /// The canonical tags this operation newly asserted, sorted.
    pub added: Vec<String>,
    /// Requested tags the goal already held; nothing was written for them.
    pub held: Vec<String>,
    /// What the read that found the goal could not load: a tag held only
    /// there is asserted again, which changes nothing.
    pub notes: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct AddedNote {
    pub goal: Id,
    pub note: Id,
    /// `@label` tokens in the note that named no Relations person or group.
    /// The write succeeded; nobody was addressed by these.
    pub unresolved_mentions: Vec<String>,
    /// What the reads behind the write could not load.
    pub notes: Vec<String>,
}

/// One goal as a structured reading, for a caller that renders its own text
/// from it (`zooid goal`). Lists hold what the facts hold: the schema does not
/// constrain cardinality, so a goal may have several titles.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoalReading {
    pub goal: Id,
    /// Every distinct title, sorted.
    pub titles: Vec<String>,
    /// The status heads, each event with its word, in event order: one
    /// for an ordinary goal, several when moves were concurrent, none when
    /// the goal has no status yet.
    pub heads: Vec<(Id, String)>,
    /// The parent chain upward, nearest first: each step follows the first
    /// parent in id order, and stops at a cycle or a parent not in view.
    pub ancestors: Vec<(Id, String)>,
    /// The goal's notes that no other note supersedes, oldest first.
    pub notes: Vec<GoalNote>,
}

/// One goal's current status word and tags, for a caller applying its own
/// predicate (the rules sensors). No title or note text is acquired.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoalState {
    pub goal: Id,
    /// The words of the status heads: one for an ordinary goal, several
    /// for concurrent moves, none before the first status.
    pub statuses: Vec<String>,
    /// Every tag, sorted.
    pub tags: Vec<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GoalNote {
    pub id: Id,
    /// The note's time as Goals prints it.
    pub at: String,
    pub by: Vec<Id>,
    pub text: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PriorityChange {
    pub higher: Id,
    pub lower: Id,
    /// The new priority snapshot of `higher`.
    pub event: Id,
    pub active: bool,
    pub higher_title: String,
    pub lower_title: String,
}

impl Goals {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(Storage::new(pile, key))
    }

    pub fn with_storage(storage: Storage) -> Self {
        Self { storage }
    }

    fn storage(&self) -> GoalsStorage<'_> {
        GoalsStorage {
            storage: &self.storage,
        }
    }

    pub fn add(&self, title: &str, options: AddOptions<'_>) -> Result<AddedGoal> {
        add_goal(
            self.storage(),
            title.to_owned(),
            options.status.to_owned(),
            options.parent.map(str::to_owned),
            options.tags.to_vec(),
            options.note.map(str::to_owned),
            options.persona,
        )
    }

    /// Render only the selected goals; hidden goals' text is not acquired.
    pub fn list(&self, options: ListOptions<'_>) -> Result<String> {
        self.board(options).map(|board| board.text)
    }

    /// [`Self::list`], with the advisory notes a frontend delivers beside it.
    pub fn board(&self, options: ListOptions<'_>) -> Result<Board> {
        board(
            self.storage(),
            options.statuses.to_vec(),
            options.tags.to_vec(),
            options.all,
        )
    }

    /// Every attributed status move and note with `created_at` at or after
    /// `since`, as (start of `created_at`, actor, goal, is_note). Events
    /// without `board::by` are not attributed and are not returned.
    pub fn activity(&self, since: Epoch) -> Result<Vec<(Epoch, Id, Id, bool)>> {
        let min = clock::point(since)?;
        let max = IntervalValue::new([255; 32]);
        self.storage()
            .with_view(|space, _reader| {
                let moves = find!(
                    (event: Id, goal: Id, actor: Id, at: (Epoch, Epoch)),
                    temp!((payload), and!(
                        pattern!(space, [{ ?event @
                            metadata::tag: &KIND_STATUS_ID,
                            board::status_of: ?goal,
                            board::status: ?payload,
                            board::by: ?actor,
                            metadata::created_at: ?at,
                        }]),
                        value_range(at, min, max),
                    ))
                )
                .map(|(event, goal, actor, at)| (event, at.0, actor, goal, false));
                let notes = find!(
                    (event: Id, goal: Id, actor: Id, at: (Epoch, Epoch)),
                    temp!((payload), and!(
                        pattern!(space, [{ ?event @
                            metadata::tag: &KIND_NOTE_ID,
                            board::task: ?goal,
                            board::note: ?payload,
                            board::by: ?actor,
                            metadata::created_at: ?at,
                        }]),
                        value_range(at, min, max),
                    ))
                )
                .map(|(event, goal, actor, at)| (event, at.0, actor, goal, true));
                // An event joined through several words/times can repeat; count
                // each event once.
                let mut seen = HashSet::new();
                Ok(moves
                    .chain(notes)
                    .filter(|(event, ..)| seen.insert(*event))
                    .map(|(_, at, actor, goal, note)| (at, actor, goal, note))
                    .collect())
            })
    }

    /// Last dated activity on each committed goal or any descendant, in one
    /// complete observation, for the idle rule. Committed includes goals
    /// recorded as `doing` before the lanes. A goal with a standing blocker
    /// note waits on that blocker and is left out; superseding its last
    /// blocker is a note event, so the goal returns with a fresh activity
    /// event and the rule can ask once more after a quiet interval. Each
    /// committed descendant is its own candidate, so a blocked step does not
    /// hide an unblocked sibling. A note that supersedes a note on a member
    /// counts on that member even when it hangs on another goal, so a
    /// blocker released from elsewhere still restarts the clock. Tag-only
    /// annotations have no event clock.
    pub(crate) fn committed_activity(&self) -> Result<Vec<(Id, Epoch, Id)>> {
        self.storage()
            .with_view(|space, _| Self::committed_activity_in(space))
    }

    pub(crate) fn committed_activity_in(space: &FactArchive) -> Result<Vec<(Id, Epoch, Id)>> {
        let paths = parent_paths(space)?;
        let blocked = goals::read::blocked_goals(space);
        let heads = crate::schemas::compass::all_status_heads(space);
        let mut rows = Vec::new();
        // Any committed head counts, so a fork with a commitment in it is
        // asked about too, which is how someone comes to see the fork.
        for (&goal, goal_heads) in &heads {
            let words: Vec<TextHandle> = goal_heads.iter().map(|(_, word, _)| *word).collect();
            if blocked.contains(&goal)
                || !goals::read::in_lane(&words, "committed")
                || !exists!(pattern!(space, [{ goal @ metadata::tag: KIND_GOAL_ID }]))
            {
                continue;
            }
            let root: Inline<inlineencodings::GenId> = goal.to_inline();
            let creations = find!((member: Id, at: (Epoch, Epoch)), and!(
                or!(member.is(root), paths.constraint(member, root)),
                pattern!(space, [{ ?member @
                    metadata::tag: KIND_GOAL_ID, metadata::created_at: ?at,
                }]),
            ));
            let changes = find!((event: Id, at: (Epoch, Epoch)), temp!((member), and!(
                or!(member.is(root), paths.constraint(member, root)),
                pattern!(space, [{ ?event @ metadata::created_at: ?at }]),
                or!(
                    pattern!(space, [{ ?event @ metadata::tag: KIND_STATUS_ID, board::status_of: ?member }]),
                    pattern!(space, [{ ?event @ metadata::tag: KIND_NOTE_ID, board::task: ?member }]),
                    pattern!(space, [{ ?event @ metadata::tag: crate::schemas::compass::KIND_PRIORITY_ID, board::priority_of: ?member }]),
                ),
            )));
            // A note that supersedes a note on a member is an event on that
            // member, wherever the superseding note hangs: releasing a blocker
            // from another goal restarts this subtree's clock too.
            let releases = find!((event: Id, at: (Epoch, Epoch)), temp!((member, old), and!(
                or!(member.is(root), paths.constraint(member, root)),
                pattern!(space, [
                    { ?old @ metadata::tag: KIND_NOTE_ID, board::task: ?member },
                    { ?event @
                        metadata::tag: KIND_NOTE_ID,
                        metadata::supersedes: ?old,
                        metadata::created_at: ?at,
                    },
                ]),
            )));
            if let Some((at, event)) = creations.chain(changes).chain(releases)
                .map(|(event, (at, _))| (at, event)).max()
            {
                rows.push((goal, at, event));
            }
        }
        // In goal order, whatever order the heads map yields.
        rows.sort_by_key(|(goal, _, _)| *goal);
        Ok(rows)
    }

    /// Offer a pair without writing a vote or keeping a second board.
    pub fn priority_pair(&self, seed: u64, skip: &[[String; 2]]) -> Result<Board> {
        let seen = super::game::priority_pair_skips(skip)?;
        let (text, notes) = self.storage().with_view_read(|facts, reader| {
            super::game::priority_pair(reader, facts, seed, &seen)
        })?;
        Ok(Board { text, notes })
    }

    /// Show priority layers and direct relations across status columns.
    /// Filters select displayed goals, never remove ordering evidence.
    pub fn priorities(&self, options: ListOptions<'_>) -> Result<Board> {
        let statuses = board_statuses(options.statuses.to_vec())?;
        let storage = self.storage();
        let (mut board, unread) = storage.with_view_read(|space, reader| {
            read_priority_layers(
                reader,
                space,
                &statuses,
                options.tags,
                options.all,
            )
        })?;
        board.notes.extend(unread);
        Ok(board)
    }

    /// Link the status history written before the status DAG: once, by hand,
    /// by the owner. Per goal, the status events without the DAG tag are
    /// ordered as the old last-write-wins register ordered them (raw
    /// `created_at` bytes, then event id), and each names the one before it
    /// in `metadata::supersedes`. Nothing else is written: tagged events are
    /// never touched, so a fork among them is never linearised, and a link
    /// already present is not written again, so a retry writes nothing. The
    /// read must be complete. A goal whose old states cannot be ordered as
    /// the old register ordered them is reported and left untouched.
    pub fn link_legacy_status(&self) -> Result<LegacyStatusLinks> {
        self.storage().update(
            None,
            &[],
            |space, _reader, _by, _| Ok(legacy_status_links(space)),
            |(report, links)| {
                let change = (!links.is_empty()).then(|| {
                    let mut change = Fragment::empty();
                    for (newer, older) in &links {
                        change += entity! { ExclusiveId::force_ref(newer) @
                            metadata::supersedes: older,
                        };
                    }
                    change
                });
                Ok((change, report))
            },
        )
    }

    /// What [`Self::link_legacy_status`] would write, writing nothing: not
    /// even an index attachment. It reads the selected Goals collection's
    /// stored canonical index and refuses, naming them, when that index
    /// does not cover every admitted foundation.
    pub fn preview_legacy_status_links(&self) -> Result<LegacyStatusLinks> {
        let storage = self.storage();
        let handle = storage
            .storage
            .collection_handle(GOALS_SCOPE_ID)?
            .context("no Goals collection is selected")?;
        storage.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let snapshot = writer.store().snapshot().context("freeze Goals snapshot")?;
            let source = crate::collection_names::open_workspace_read_as(&snapshot, &node, handle)?;
            let reader = AcquiringReader::new(snapshot, runtime.clone());
            let facts = storage::stored_canonical_facts_complete(&reader, source)?;
            Ok(legacy_status_links(&facts).0)
        })
    }

    pub fn move_goal(&self, id: &str, status: &str, persona: Option<&str>) -> Result<MovedGoal> {
        move_goal(self.storage(), id.to_owned(), status.to_owned(), persona)
    }

    /// Assert more tags on an existing goal. A tag is the same `board::tag`
    /// fact `add` writes, published later beside the goal's core: an
    /// open-world addition, never an edit, and there is no way to take one
    /// back. The fact sits on the goal itself, which has no author slot, so
    /// the only authorship is the publishing commit's signer. Tags the goal
    /// already holds are not written again; all held is a genuine no-op.
    pub fn tag(&self, id: &str, tags: &[String]) -> Result<TaggedGoal> {
        tag_goal(self.storage(), id.to_owned(), tags.to_vec())
    }

    /// The body is literal prose, including any leading `@` characters.
    pub fn note(&self, id: &str, body: &str, options: NoteOptions<'_>) -> Result<AddedNote> {
        add_note(
            self.storage(),
            id.to_owned(),
            body.to_owned(),
            options.tags.to_vec(),
            options.references.to_vec(),
            options.supersedes.to_vec(),
            options.persona,
        )
    }

    /// Say that the goal is unclear to `persona`: an ordinary attributed
    /// note tagged [`goals::UNCLEAR_TAG`] asking for an explanation. It
    /// writes no priority and no status; [`goals::unclear_goals`] reads it
    /// until a note on the goal supersedes it.
    pub fn mark_unclear(&self, id: &str, persona: Option<&str>) -> Result<AddedNote> {
        self.mark_tagged_review(id, goals::UNCLEAR_NOTE, goals::UNCLEAR_TAG, persona)
    }

    /// Flag the goal for recheck by `persona`: an ordinary attributed note
    /// tagged [`goals::RECHECK_TAG`] asking whether the goal still applies.
    /// It writes no priority and moves no status; [`goals::recheck_goals`]
    /// reads it until a note on the goal supersedes it.
    pub fn mark_recheck(&self, id: &str, persona: Option<&str>) -> Result<AddedNote> {
        self.mark_tagged_review(id, goals::RECHECK_NOTE, goals::RECHECK_TAG, persona)
    }

    fn mark_tagged_review(
        &self,
        id: &str,
        body: &'static str,
        tag: &'static str,
        persona: Option<&str>,
    ) -> Result<AddedNote> {
        let id = id.to_owned();
        let (mut added, notes) = self.storage().update_with(
            GoalsRead::Resident,
            persona,
            &[],
            |space, _reader, by_id, _mentions| Ok((resolve_task_id(&id, space)?, by_id)),
            |(goal, by_id)| {
                author_tagged_review_note(goal, body, tag, by_id)
                    .map(|(fragment, note)| (Some(fragment), note))
            },
        )?;
        added.notes = notes;
        Ok(added)
    }

    /// Every goal's current status and tags, read from one frozen view.
    pub fn goal_states(&self) -> Result<Vec<GoalState>> {
        self.storage().with_view(|space, reader| {
            goal_states_in(reader, space)
        })
    }

    /// One goal as text, with a note for anything the read could not load.
    pub fn show(&self, id: &str) -> Result<Board> {
        show(self.storage(), id.to_owned())
    }

    /// One goal's title, status, parent chain and current notes.
    pub fn reading(&self, id: &str) -> Result<GoalReading> {
        let id = id.to_owned();
        self.storage().with_view(|space, reader| {
            let goal = resolve_task_id(&id, space)?;
            goal_reading(reader, space, goal)
        })
    }

    pub fn prioritize(
        &self,
        higher: &str,
        lower: &str,
        persona: Option<&str>,
    ) -> Result<PriorityChange> {
        prioritize(self.storage(), higher.to_owned(), lower.to_owned(), persona)
    }

    pub fn deprioritize(
        &self,
        higher: &str,
        lower: &str,
        persona: Option<&str>,
    ) -> Result<PriorityChange> {
        deprioritize(self.storage(), higher.to_owned(), lower.to_owned(), persona)
    }

    pub fn resolve(&self, prefix: &str) -> Result<Id> {
        resolve(self.storage(), prefix.to_owned())
    }
}

/// What [`Goals::link_legacy_status`] found and wrote.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct LegacyStatusLinks {
    /// Goals with at least one status state written before the DAG.
    pub goals: usize,
    /// Status states written before the DAG.
    pub events: usize,
    /// Goals whose legacy line now ends at the old winner alone.
    pub verified: usize,
    /// Links this run wrote.
    pub written: usize,
    /// Links already present, not written again.
    pub held: usize,
    /// Goals left untouched because their legacy states cannot be put in
    /// one order the old register would have used, with the reason.
    pub unorderable: Vec<(Id, String)>,
}

/// The links the legacy migration would write over `space`, and its report.
///
/// The old register's states were every entity naming a goal through
/// `board::status_of` with a `created_at`; it ordered them by the raw
/// `created_at` bytes, then the state id, and refused a state with two
/// different times. Per goal, the states without the DAG tag are those
/// states. A goal is linked only when every one of them is a status event
/// with a word and exactly one time, and when the links already among them
/// agree with that order; anything else is reported and left as it is,
/// never reversed or guessed around.
fn legacy_status_links<P: TriblePattern>(space: &P) -> (LegacyStatusLinks, Vec<(Id, Id)>) {
    let dag = |event: Id| {
        exists!(pattern!(space, [{ event @ metadata::tag: &crate::schemas::compass::KIND_STATUS_DAG_ID }]))
    };
    let mut times: BTreeMap<Id, BTreeMap<Id, BTreeSet<[u8; 32]>>> = BTreeMap::new();
    for (goal, event, at) in find!(
        (goal: Id, event: Id, at: IntervalValue),
        pattern!(space, [{ ?event @
            board::status_of: ?goal,
            metadata::created_at: ?at,
        }])
    ) {
        if !dag(event) {
            times.entry(goal).or_default().entry(event).or_default().insert(at.raw);
        }
    }
    // The old register refused a state naming two goals (a conflicting
    // identity); every goal such a state names is left as it is.
    let mut goals_of: BTreeMap<Id, BTreeSet<Id>> = BTreeMap::new();
    for (goal, events) in &times {
        for event in events.keys() {
            goals_of.entry(*event).or_default().insert(*goal);
        }
    }
    let mut report = LegacyStatusLinks::default();
    let mut links = Vec::new();
    'goals: for (goal, events) in times {
        report.goals += 1;
        report.events += events.len();
        let mut line: Vec<([u8; 32], Id)> = Vec::new();
        for (&event, at) in &events {
            if goals_of[&event].len() > 1 {
                report.unorderable.push((goal, format!("state {event:x} names {} goals", goals_of[&event].len())));
                continue 'goals;
            }
            if at.len() != 1 {
                report.unorderable.push((goal, format!("state {event:x} has {} times", at.len())));
                continue 'goals;
            }
            let typed = exists!(pattern!(space, [{ event @ metadata::tag: &KIND_STATUS_ID }]))
                && find!(w: TextHandle, pattern!(space, [{ event @ board::status: ?w }]))
                    .next()
                    .is_some();
            if !typed {
                report.unorderable.push((goal, format!("state {event:x} is not a status event with a word")));
                continue 'goals;
            }
            line.push((*at.iter().next().expect("one time"), event));
        }
        line.sort();
        let position: BTreeMap<Id, usize> =
            line.iter().enumerate().map(|(index, (_, event))| (*event, index)).collect();
        // Links already among these states must point back along the line.
        for (&newer, &newer_at) in &position {
            for older in find!(older: Id, pattern!(space, [{ newer @ metadata::supersedes: ?older }])) {
                if let Some(&at) = position.get(&older) {
                    if at >= newer_at {
                        report.unorderable.push((
                            goal,
                            format!("existing link {newer:x} -> {older:x} disagrees with the old order"),
                        ));
                        continue 'goals;
                    }
                }
            }
        }
        let mut retired: BTreeSet<Id> = BTreeSet::new();
        for &newer in position.keys() {
            for older in find!(older: Id, pattern!(space, [{ newer @ metadata::supersedes: ?older }])) {
                if position.contains_key(&older) {
                    retired.insert(older);
                }
            }
        }
        let mut goal_links = Vec::new();
        for pair in line.windows(2) {
            let (older, newer) = (pair[0].1, pair[1].1);
            if exists!(pattern!(space, [{ newer @ metadata::supersedes: &older }])) {
                report.held += 1;
            } else {
                goal_links.push((newer, older));
            }
            retired.insert(older);
        }
        // With every link pointing back along the line, the line's last state
        // is its only head; checked rather than assumed.
        let heads: Vec<Id> = position.keys().filter(|e| !retired.contains(*e)).copied().collect();
        let last = line.last().map(|(_, event)| *event);
        if last.is_some_and(|last| heads == [last]) {
            report.verified += 1;
            report.written += goal_links.len();
            links.extend(goal_links);
        } else {
            report.unorderable.push((goal, format!("legacy heads {heads:x?} after linking")));
        }
    }
    (report, links)
}

/// [`Goals::goal_states`] over facts a caller already holds, such as the
/// viewer's routed Goals dataset.
pub fn goal_states_in<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
) -> Result<Vec<GoalState>> {
    let heads = crate::schemas::compass::all_status_heads(space);
    all_goal_ids(space)
        .into_iter()
        .map(|goal| {
            let statuses = heads
                .get(&goal)
                .map(Vec::as_slice)
                .unwrap_or(&[])
                .iter()
                .map(|(_, status, _)| word(reader, *status, &KNOWN_STATUSES))
                .collect::<Result<_>>()?;
            let tags = task_tags(reader, space, goal, &[])?;
            Ok(GoalState {
                goal,
                statuses,
                tags,
            })
        })
        .collect()
}

/// [`Goals::reading`] of one goal id over facts a caller already holds.
pub fn goal_reading_in<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    goal: Id,
) -> Result<GoalReading> {
    goal_reading(reader, space, goal)
}

// ── on-demand board queries ───────────────────────────────────────────
// All data stays in the maintained Succinct view; query it directly instead
// of pre-materializing Rust catalogs.

/// Query helpers that operate directly on one immutable fact view + workspace.

/// The lower bound of an interval as text, if the value decodes.
fn format_interval(interval: IntervalValue) -> Option<String> {
    let (lower, _): (Epoch, Epoch) = interval.try_from_inline().ok()?;
    Some(format!("{}", lower))
}

fn fmt_ids(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| fmt_id(*id))
        .collect::<Vec<_>>()
        .join(", ")
}

fn fmt_id(id: Id) -> String {
    format!("{id:x}")
}

/// Extract `[text](faculty:<hex>)` markdown link references from text.
/// Returns (faculty, hex_string) pairs.
fn extract_references(text: &str) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    let mut rest = text;
    while let Some(paren) = rest.find("](") {
        let after = &rest[paren + 2..];
        let Some(end) = after.find(')') else {
            break;
        };
        let link = &after[..end];
        if let Some(colon) = link.find(':') {
            let faculty = &link[..colon];
            let hex: String = link[colon + 1..]
                .chars()
                .take_while(|c| c.is_ascii_hexdigit())
                .collect();
            if hex.len() >= 4
                && !faculty.is_empty()
                && faculty
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                refs.push((faculty.to_string(), hex));
            }
        }
        rest = &after[end + 1..];
    }
    refs.sort();
    refs.dedup();
    refs
}

fn extract_reference_values(text: &str) -> Vec<String> {
    extract_references(text)
        .into_iter()
        .map(|(faculty, hex)| format!("{faculty}:{hex}"))
        .collect()
}

/// What each `@label` of one write resolved to through Relations, keyed by
/// [`relations::lookup_key`] and keeping the spelling the author used. A label
/// that resolves to nothing keeps an empty set, so the write can name it in a
/// warning and still succeed.
#[derive(Clone, Debug, Default)]
struct Mentions(BTreeMap<String, (String, BTreeSet<Id>)>);

impl Mentions {
    /// Every anchor the `@label` tokens of `text` resolved to.
    fn targets(&self, text: &str) -> Vec<Id> {
        goals::mention_labels(text)
            .iter()
            .filter_map(|label| self.0.get(&relations::lookup_key(label)))
            .flat_map(|(_, targets)| targets.iter().copied())
            .collect()
    }

    fn unresolved(&self) -> Vec<String> {
        self.0
            .values()
            .filter(|(_, targets)| targets.is_empty())
            .map(|(label, _)| label.clone())
            .collect()
    }
}

#[derive(Clone, Copy)]
struct GoalsStorage<'a> {
    storage: &'a Storage,
}

impl GoalsStorage<'_> {
    /// Prepare a pure read against fixed facts/status and an acquiring blob
    /// reader, refused when a foundation of either cannot be loaded. Only
    /// for an answer absence would invalidate: whether someone has been
    /// active, the states a rule decides on. Printing and other effects
    /// belong after this returns.
    fn with_view<T>(
        &self,
        f: impl FnMut(&FactArchive, &AcquiringReader<FacultySnapshot>) -> Result<T>,
    ) -> Result<T> {
        self.with_view_mode(true, f).map(|(value, _)| value)
    }

    /// [`Self::with_view`] over what this observation could load, with a
    /// note for each of the facts and the status register that left
    /// something out: every board and lookup.
    fn with_view_read<T>(
        &self,
        f: impl FnMut(&FactArchive, &AcquiringReader<FacultySnapshot>) -> Result<T>,
    ) -> Result<(T, Vec<String>)> {
        self.with_view_mode(false, f)
    }

    fn with_view_mode<T>(
        &self,
        complete: bool,
        mut f: impl FnMut(&FactArchive, &AcquiringReader<FacultySnapshot>) -> Result<T>,
    ) -> Result<(T, Vec<String>)> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            let source =
                self.storage
                    .open_collection_read_as(pile, GOALS_SCOPE_ID, &node, runtime)?;
            let succinct = pile.attach(source, simple_to_succinct())?;
            let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
            let reader = AcquiringReader::new(
                pile.snapshot().context("freeze Goals facts")?,
                runtime.clone(),
            );
            let (facts, unread_facts) = storage::acquire_facts_read(&reader, rank9)?.into_parts();
            if complete && !unread_facts.is_empty() {
                return Err(storage::IncompleteAttachedRead {
                    unread: unread_facts,
                }
                .into());
            }
            let notes: Vec<String> = storage::unread_foundations_note("Goals", &unread_facts)
                .into_iter()
                .collect();
            let value = f(&facts, &reader).map_err(|error| with_notes(error, &notes))?;
            Ok((value, notes))
        })
    }

    /// Prepare reads against one frozen, complete view, then author and
    /// publish once: refused when a foundation cannot be loaded. Only for a
    /// write that supersedes what it saw (a priority snapshot replaces the
    /// higher goal's current one). The author runs outside retries, so event
    /// clocks and publication cannot be repeated by a missing attachment.
    /// `None` is a genuine no-op.
    fn update<P, T>(
        &self,
        persona: Option<&str>,
        mentions: &[String],
        prepare: impl FnMut(
            &FactArchive,
            &AcquiringReader<FacultySnapshot>,
            Option<Id>,
            &Mentions,
        ) -> Result<P>,
        author: impl FnOnce(P) -> Result<(Option<Fragment>, T)>,
    ) -> Result<T> {
        self.update_with(GoalsRead::Complete, persona, mentions, prepare, author)
            .map(|(value, _)| value)
    }

    /// [`Self::update`] prepared as `read` asks: [`GoalsRead::Resident`] for
    /// an append (a goal, a status, a tag, a note), over what the observation
    /// could load, with a note for each collection that left something out;
    /// [`GoalsRead::Skip`] reads no Goals facts at all, for a write that names
    /// no goal.
    fn update_with<P, T>(
        &self,
        read: GoalsRead,
        persona: Option<&str>,
        mentions: &[String],
        mut prepare: impl FnMut(
            &FactArchive,
            &AcquiringReader<FacultySnapshot>,
            Option<Id>,
            &Mentions,
        ) -> Result<P>,
        author: impl FnOnce(P) -> Result<(Option<Fragment>, T)>,
    ) -> Result<(T, Vec<String>)> {
        self.storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let pile = writer.store();
            // Register every representation and attach the resident views
            // through one query snapshot for this action; the write authors,
            // commits, then attaches the source's frontier so the write is
            // readable through the attached views. Reads never maintain.
            let goals_source =
                self.storage
                    .open_collection_read_as(pile, GOALS_SCOPE_ID, &node, runtime)?;
            let goals_succinct = pile
                .attach(goals_source, simple_to_succinct())
                .context("register Goals Succinct collection")?;
            let goals_rank9 = pile
                .attach(goals_source, raw_to_rank9(goals_succinct))
                .context("register Goals Rank9 collection")?;
            let relations_rank9 = if persona.is_some() || !mentions.is_empty() {
                let source = self.storage.open_collection_read_as(
                    pile,
                    RELATIONS_SCOPE_ID,
                    &node,
                    runtime,
                )?;
                let succinct = pile
                    .attach(source, simple_to_succinct())
                    .context("register Relations Succinct collection")?;
                let rank9 = pile
                    .attach(source, raw_to_rank9(succinct))
                    .context("register Relations Rank9 collection")?;
                Some(rank9)
            } else {
                None
            };

            // Attach every view through one immutable store boundary, so
            // validation and persona resolution cannot mix collection
            // watermarks.
            let reader = AcquiringReader::new(
                pile.snapshot().context("freeze Goals/Relations snapshot")?,
                runtime.clone(),
            );
            // No read refuses for being behind other nodes. There is no
            // globally consistent state to be behind of: another node holds
            // commits this one has never seen, so "stands for every admitted
            // commit" is a closed-world claim. Status moves name the heads
            // they saw, so a stale writer forks visibly instead of
            // overtaking. `Complete` refuses only foundations this node
            // holds but could not read here; `Resident` reads what loaded.
            // Every write ensures its own images after it commits.
            let complete = matches!(read, GoalsRead::Complete);
            let mut notes = Vec::new();
            let mut read_facts = |rank9, label: &str| -> Result<FactArchive> {
                let (facts, unread) = storage::acquire_facts_read(&reader, rank9)?.into_parts();
                if complete && !unread.is_empty() {
                    return Err(storage::IncompleteAttachedRead { unread }.into());
                }
                notes.extend(storage::unread_foundations_note(label, &unread));
                Ok(facts)
            };
            let facts = match read {
                GoalsRead::Skip => FactArchive::new(vec![
                    triblespace::core::blob::encodings::succinctarchive::SuccinctArchive::from(
                        &TribleSet::new(),
                    ),
                ]),
                _ => read_facts(goals_rank9, "Goals").context("read Goals fact collection")?,
            };
            let relations = relations_rank9
                .map(|rank9| {
                    read_facts(rank9, "Relations")
                        .context("read Relations fact collection for Goals persona and mentions")
                })
                .transpose()?;
            let by = match (persona, &relations) {
                (Some(persona), Some(relations)) => {
                    Some(resolve_persona_id(relations, &reader, persona)?)
                }
                _ => None,
            };
            let mut resolved = Mentions::default();
            if let Some(relations) = &relations {
                for label in mentions {
                    let key = relations::lookup_key(label);
                    if resolved.0.contains_key(&key) {
                        continue;
                    }
                    let targets = relations::mention_targets(&reader, relations, label)?;
                    resolved.0.insert(key, (label.clone(), targets));
                }
            }
            let prepared = prepare(&facts, &reader, by, &resolved)
                .map_err(|error| with_notes(error, &notes))?;
            let (fragment, value) = author(prepared)?;
            if let Some(fragment) = fragment {
                writer
                    .commit_command(goals_source, fragment, "Goals", "goals list", runtime)
                    .context("commit Goals collection fragment")?;
                runtime
                    .block_on(writer.ensure_downstream_report(goals_source))
                    .map(drop)
                    .context(
                        "Goals fragment was committed, but ensuring its derived views failed",
                    )?;
            }
            Ok((value, notes))
        })
    }
}

/// Which Goals facts an update prepares over.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum GoalsRead {
    /// Every foundation, or refuse.
    Complete,
    /// What this observation could load.
    Resident,
    /// None: the write names no goal.
    Skip,
}

/// `error`, with the notes of what its read could not load: a goal or note
/// not found may be in one of them.
fn with_notes(error: anyhow::Error, notes: &[String]) -> anyhow::Error {
    notes
        .iter()
        .fold(error, |error, note| error.context(note.clone()))
}

/// A task's status heads: each word with its time, in event order.
fn task_status_heads<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    task_id: Id,
) -> Result<Vec<(String, IntervalValue)>> {
    crate::schemas::compass::status_heads(space, task_id)
        .into_iter()
        .map(|(_, status, at)| Ok((word(reader, status, &KNOWN_STATUSES)?, at)))
        .collect()
}

/// Parse a full 32-char hex ID. Returns a helpful error pointing to `goals resolve` on failure.
fn resolve_task_id<P: TriblePattern>(input: &str, space: &P) -> Result<Id> {
    crate::resolve_id_prefix(input, all_goal_ids(space))
}

fn resolve_note_id<P: TriblePattern>(input: &str, space: &P) -> Result<Id> {
    let trimmed = input.trim();
    if trimmed.len() != 32 {
        bail!("supersedes requires a full 32-char note id: '{trimmed}'");
    }
    let note_id =
        Id::from_hex(trimmed).ok_or_else(|| anyhow::anyhow!("invalid note id '{trimmed}'"))?;
    // A note is a note whether or not the goal it names is in this view.
    if !goals::note_ids(space).contains(&note_id) {
        bail!("supersedes target is not an existing note: '{trimmed}'");
    }
    Ok(note_id)
}

fn parent_paths<P: TriblePattern>(space: &P) -> Result<PathIndex> {
    let parent_plus = PathExpr::from(Step::Forward(board::parent.id().into()))
        .plus()
        .compile();
    let edges: TribleSet = find!(
        (child: Id, parent: Id),
        pattern!(space, [{ ?child @ board::parent: ?parent }])
    )
    .map(|(child, parent)| {
        let parent: Inline<inlineencodings::GenId> = parent.to_inline();
        Trible::force(&child, &board::parent.id(), &parent)
    })
    .collect();
    PathIndex::from_tribles(parent_plus, edges.iter())
        .map_err(|error| anyhow::anyhow!("materialize goal-parent ancestry: {error}"))
}

/// Check if `to` is an ancestor of `from` (or `from` itself) in the parent tree.
fn is_ancestor(paths: &PathIndex, from: Id, to: Id) -> bool {
    if from == to {
        return true;
    }
    let from: Inline<inlineencodings::GenId> = from.to_inline();
    let to: Inline<inlineencodings::GenId> = to.to_inline();
    paths.contains(&from.raw, &to.raw)
}

/// Every persona an event names as its author, in id order.
fn event_actors<P: TriblePattern>(space: &P, event_id: Id) -> Vec<Id> {
    let mut actors: Vec<Id> =
        find!(by: Id, pattern!(space, [{ event_id @ board::by: ?by }])).collect();
    actors.sort();
    actors.dedup();
    actors
}

fn note_tags<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    note_id: Id,
) -> Result<Vec<String>> {
    let mut tags: Vec<String> =
        find!(tag: TextHandle, pattern!(space, [{ note_id @ board::tag: ?tag }]))
            .map(|tag| read_text(reader, tag))
            .collect::<Result<_>>()?;
    tags.sort();
    tags.dedup();
    Ok(tags)
}

fn note_references<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    note_id: Id,
) -> Result<Vec<String>> {
    let mut references: Vec<String> = find!(
        handle: TextHandle,
        pattern!(space, [{ note_id @ board::reference: ?handle }])
    )
    .map(|handle| read_text(reader, handle))
    .collect::<Result<_>>()?;
    references.sort();
    references.dedup();
    Ok(references)
}

fn note_supersedes<P: TriblePattern>(space: &P, note_id: Id) -> Vec<Id> {
    let mut predecessors: Vec<Id> = find!(
        predecessor: Id,
        pattern!(space, [{ note_id @ metadata::supersedes: ?predecessor }])
    )
    .collect();
    predecessors.sort();
    predecessors.dedup();
    predecessors
}

#[derive(Debug)]
struct NoteRow {
    id: Id,
    text: String,
    sort_key: i128,
    at: String,
    by: Vec<Id>,
    tags: Vec<String>,
    references: Vec<String>,
    supersedes: Vec<Id>,
}

/// Resolve one active Relations person for attribution. The flag remains a
/// cooperative authorship claim, but it cannot name an unknown or retired
/// anchor.
fn resolve_persona_id<P: TriblePattern>(
    space: &P,
    reader: &impl BlobStoreGet,
    input: &str,
) -> Result<Id> {
    relations::resolve_person(reader, space, input, false)?.require_unique("persona", input)
}

fn add_goal(
    storage: GoalsStorage<'_>,
    title: String,
    status: String,
    parent: Option<String>,
    tags: Vec<String>,
    note: Option<String>,
    persona: Option<&str>,
) -> Result<AddedGoal> {
    let status = checked_status(&[], &status)?;
    let tags = goals::canonical_tags(tags)?;
    let mut labels = goals::mention_labels(&title);
    labels.extend(
        note.as_deref()
            .map(goals::mention_labels)
            .unwrap_or_default(),
    );
    // A goal without a parent names no other goal, so nothing of Goals is
    // read: adding one never waits on a foundation that is away.
    let read = if parent.is_some() {
        GoalsRead::Resident
    } else {
        GoalsRead::Skip
    };
    let (mut added, notes) = storage.update_with(
        read,
        persona,
        &labels,
        |space, _reader, by_id, mentions| {
            let parent_id = parent
                .as_deref()
                .map(|parent| resolve_task_id(parent, space))
                .transpose()?;
            Ok((parent_id, by_id, mentions.clone()))
        },
        |(parent_id, by_id, mentions)| {
            let now = clock::point_now()?;
            let mut change = goals::kind_catalog_fragment();
            let title_mentions = mentions.targets(&title);
            let (goal, task_ref) = goals::goal_fragment(title, tags, parent_id, now)?;
            change += goal;
            change += goals::mention_fragment(task_ref, &title_mentions);
            let status = goals::status_fragment(task_ref, status, &[], by_id, now)?;
            let status_event = status.root().expect("status event exports one root");
            change += status;

            let mut note_ref = None;
            if let Some(note) = note {
                let references = extract_reference_values(&note);
                let note_mentions = mentions.targets(&note);
                let (record, note_id) =
                    goals::note_fragment(task_ref, note, vec![], references, vec![], by_id, now)?;
                change += record;
                change += goals::mention_fragment(note_id, &note_mentions);
                note_ref = Some(note_id);
            }
            Ok((
                Some(change),
                AddedGoal {
                    goal: task_ref,
                    status_event,
                    note: note_ref,
                    unresolved_mentions: mentions.unresolved(),
                    notes: Vec::new(),
                },
            ))
        },
    )?;
    added.notes = notes;
    Ok(added)
}

#[cfg(test)]
fn list(
    storage: GoalsStorage<'_>,
    status_filter: Vec<String>,
    tag_filter: Vec<String>,
    show_done: bool,
) -> Result<String> {
    board(storage, status_filter, tag_filter, show_done).map(|board| board.text)
}

fn board(
    storage: GoalsStorage<'_>,
    status_filter: Vec<String>,
    tag_filter: Vec<String>,
    show_done: bool,
) -> Result<Board> {
    let status_filter = board_statuses(status_filter)?;
    let (mut board, unread) = storage.with_view_read(|space, reader| {
        read_board(
            reader,
            space,
            &status_filter,
            &tag_filter,
            show_done,
        )
    })?;
    board.notes.extend(unread);
    Ok(board)
}

fn move_goal(
    storage: GoalsStorage<'_>,
    id: String,
    status: String,
    persona: Option<&str>,
) -> Result<MovedGoal> {
    // The move names every head this observation sees and is judged against
    // each. A head the observation missed is not overtaken: the new event
    // stands beside it as a second head, which every reader shows.
    let (mut moved, notes) = storage.update_with(
        GoalsRead::Resident,
        persona,
        &[],
        |space, _reader, by_id, _| {
            let task_id = resolve_task_id(&id, space)?;
            let heads = crate::schemas::compass::status_heads(space, task_id);
            let words: Vec<TextHandle> = heads.iter().map(|(_, word, _)| *word).collect();
            let status = checked_status(&words, &status)?;
            let observed: Vec<Id> = heads.iter().map(|(event, _, _)| *event).collect();
            Ok((task_id, by_id, status, observed))
        },
        |(task_id, by_id, status, observed)| {
            let mut change = goals::kind_catalog_fragment();
            let rendered_status = status.clone();
            let record =
                goals::status_fragment(task_id, status, &observed, by_id, clock::point_now()?)?;
            let event = record.root().expect("status event exports one root");
            change += record;
            Ok((
                Some(change),
                MovedGoal {
                    goal: task_id,
                    event,
                    status: rendered_status,
                    notes: Vec::new(),
                },
            ))
        },
    )?;
    moved.notes = notes;
    Ok(moved)
}

fn tag_goal(storage: GoalsStorage<'_>, id: String, tags: Vec<String>) -> Result<TaggedGoal> {
    let tags = goals::canonical_tags(tags)?;
    if tags.is_empty() {
        bail!("at least one tag is required");
    }
    let (mut tagged, notes) = storage.update_with(
        GoalsRead::Resident,
        None,
        &[],
        |space, _reader, _by, _| {
            let goal = resolve_task_id(&id, space)?;
            // A full id resolves without a lookup; a tag must name a goal
            // this view holds, never mint a stray entity.
            if !exists!(pattern!(space, [{ goal @ metadata::tag: &KIND_GOAL_ID }])) {
                bail!("no goal {goal:x} in this view; tags are added to existing goals only");
            }
            let (held, added): (Vec<String>, Vec<String>) = tags
                .iter()
                .cloned()
                .partition(|tag| exists!(pattern!(space, [{ goal @ board::tag: tag.as_str() }])));
            Ok((goal, added, held))
        },
        |(goal, added, held)| {
            let change = (!added.is_empty()).then(|| {
                let mut change = goals::kind_catalog_fragment();
                change += goals::tag_fragment(goal, &added);
                change
            });
            Ok((
                change,
                TaggedGoal {
                    goal,
                    added,
                    held,
                    notes: Vec::new(),
                },
            ))
        },
    )?;
    tagged.notes = notes;
    Ok(tagged)
}

fn add_note(
    storage: GoalsStorage<'_>,
    id: String,
    note: String,
    tags: Vec<String>,
    mut references: Vec<String>,
    supersedes: Vec<String>,
    persona: Option<&str>,
) -> Result<AddedNote> {
    let tags = goals::canonical_tags(tags)?;
    if let Some(reference) = references
        .iter()
        .find(|reference| reference.trim().is_empty())
    {
        bail!("reference must not be empty: {reference:?}");
    }
    references.extend(extract_reference_values(&note));
    references.sort();
    references.dedup();

    let labels = goals::mention_labels(&note);
    let (mut added, notes) = storage.update_with(
        GoalsRead::Resident,
        persona,
        &labels,
        |space, _reader, by_id, mentions| {
            let task_id = resolve_task_id(&id, space)?;
            let superseded_ids: Vec<Id> = supersedes
                .iter()
                .map(|input| resolve_note_id(input, space))
                .collect::<Result<_>>()?;
            Ok((task_id, superseded_ids, by_id, mentions.clone()))
        },
        |(task_id, superseded_ids, by_id, mentions)| {
            let now = clock::point_now()?;
            let mut change = goals::kind_catalog_fragment();
            let note_mentions = mentions.targets(&note);
            let (record, note_id) =
                goals::note_fragment(task_id, note, tags, references, superseded_ids, by_id, now)?;
            change += record;
            change += goals::mention_fragment(note_id, &note_mentions);
            Ok((
                Some(change),
                AddedNote {
                    goal: task_id,
                    note: note_id,
                    unresolved_mentions: mentions.unresolved(),
                    notes: Vec::new(),
                },
            ))
        },
    )?;
    added.notes = notes;
    Ok(added)
}

fn render_goal<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    task_id: Id,
) -> Result<String> {
    let mut output = String::new();
    writeln!(output, "Goal {:x}", task_id)?;
    // One line per title; a goal whose title has not arrived has none.
    for title in task_titles(reader, space, task_id)? {
        writeln!(output, "Title: {}", title)?;
    }
    if let Some(created) = task_created_at(space, task_id).and_then(format_interval) {
        writeln!(output, "Created: {}", created)?;
    }

    let heads = task_status_heads(reader, space, task_id)?;
    let words: Vec<String> = heads.iter().map(|(word, _)| word.clone()).collect();
    match heads.as_slice() {
        [] => {}
        [(_, at)] => match format_interval(*at) {
            Some(at) => writeln!(output, "Status: {} (since {})", heads_label(&words), at)?,
            None => writeln!(output, "Status: {}", heads_label(&words))?,
        },
        _ => writeln!(
            output,
            "Status: {} (concurrent; a move from here supersedes every head)",
            heads_label(&words)
        )?,
    }
    let blockers = goals::read::standing_blockers(space, task_id);
    if !blockers.is_empty() {
        let ids: Vec<String> = blockers.iter().map(|note| format!("{note:x}")).collect();
        writeln!(
            output,
            "Blocked by: {} (a note that supersedes each clears it)",
            ids.join(", ")
        )?;
    }

    let tags = task_tags(reader, space, task_id, &[])?;
    if !tags.is_empty() {
        writeln!(output, "Tags: {}", tags.join(", "))?;
    }

    for parent_id in task_parents(space, task_id) {
        let parent_hex = fmt_id(parent_id);
        let parent_title = task_title(reader, space, parent_id)?;
        if parent_title.is_empty() {
            writeln!(output, "Parent: {parent_hex}")?;
        } else {
            writeln!(output, "Parent: {parent_title} ({parent_hex})")?;
        }
    }

    // Status history for this task: one row per complete reading of each
    // event, ordered by time, then event id, then word. A row whose time does
    // not decode is skipped.
    let mut history: Vec<(i128, Id, String, String, Vec<Id>)> = Vec::new();
    for (event, status, at) in find!(
        (event: Id, status: TextHandle, at: IntervalValue),
        pattern!(space, [{
            ?event @
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &task_id,
            board::status: ?status,
            metadata::created_at: ?at,
        }])
    ) {
        let (Some(key), Some(at)) = (interval_key(at), format_interval(at)) else {
            continue;
        };
        history.push((
            key,
            event,
            word(reader, status, &KNOWN_STATUSES)?,
            at,
            event_actors(space, event),
        ));
    }
    if !history.is_empty() {
        history.sort();
        writeln!(output)?;
        writeln!(output, "Status history:")?;
        for (_, _, status, at, by) in &history {
            if by.is_empty() {
                writeln!(output, "- {at} {status}")?;
            } else {
                writeln!(output, "- {at} {status} by {}", fmt_ids(by))?;
            }
        }
    }

    // Notes for this task: one row per complete reading of each note (a note
    // with two bodies shows both under its one id), ordered by time, then
    // note id, then text. A row whose time does not decode is skipped.
    let mut notes: Vec<NoteRow> = Vec::new();
    for (note_id, handle, at) in find!(
        (note_id: Id, note_handle: TextHandle, at: IntervalValue),
        pattern!(space, [{
            ?note_id @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &task_id,
            board::note: ?note_handle,
            metadata::created_at: ?at,
        }])
    ) {
        let (Some(sort_key), Some(at)) = (interval_key(at), format_interval(at)) else {
            continue;
        };
        notes.push(NoteRow {
            id: note_id,
            text: read_text(reader, handle)?,
            sort_key,
            at,
            by: event_actors(space, note_id),
            tags: note_tags(reader, space, note_id)?,
            references: note_references(reader, space, note_id)?,
            supersedes: note_supersedes(space, note_id),
        });
    }
    if !notes.is_empty() {
        notes.sort_by(|a, b| (a.sort_key, a.id, &a.text).cmp(&(b.sort_key, b.id, &b.text)));
        writeln!(output)?;
        writeln!(output, "Notes:")?;
        for note in &notes {
            if note.by.is_empty() {
                writeln!(output, "- [{}] {}", fmt_id(note.id), note.at)?;
            } else {
                writeln!(
                    output,
                    "- [{}] {} by {}",
                    fmt_id(note.id),
                    note.at,
                    fmt_ids(&note.by)
                )?;
            }
            if note.text.is_empty() {
                writeln!(output, "  (empty)")?;
            } else {
                for line in note.text.lines() {
                    writeln!(output, "  {line}")?;
                }
            }
            if !note.tags.is_empty() {
                writeln!(
                    output,
                    "  tags: {}",
                    note.tags
                        .iter()
                        .map(|tag| format!("#{tag}"))
                        .collect::<Vec<_>>()
                        .join(" ")
                )?;
            }
            if !note.references.is_empty() {
                writeln!(output, "  refs: {}", note.references.join(", "))?;
            }
            if !note.supersedes.is_empty() {
                writeln!(
                    output,
                    "  supersedes: {}",
                    note.supersedes
                        .iter()
                        .map(|id| fmt_id(*id))
                        .collect::<Vec<_>>()
                        .join(", ")
                )?;
            }
        }

        let mut all_refs = Vec::new();
        for note in &notes {
            all_refs.extend(extract_references(&note.text));
        }
        all_refs.sort();
        all_refs.dedup();
        if !all_refs.is_empty() {
            writeln!(output)?;
            writeln!(output, "References:")?;
            for (faculty, hex) in &all_refs {
                writeln!(output, "  ⇢ {faculty}:{hex}")?;
            }
        }
    }
    Ok(output)
}

fn goal_reading<P: TriblePattern>(
    reader: &impl BlobStoreGet,
    space: &P,
    goal: Id,
) -> Result<GoalReading> {
    let heads = crate::schemas::compass::status_heads(space, goal)
        .into_iter()
        .map(|(event, status, _)| Ok((event, word(reader, status, &KNOWN_STATUSES)?)))
        .collect::<Result<Vec<_>>>()?;
    let mut ancestors = Vec::new();
    let mut seen = HashSet::from([goal]);
    let mut at = goal;
    while let Some(parent) = task_parents(space, at).into_iter().next() {
        if !seen.insert(parent) {
            break;
        }
        let title = task_title(reader, space, parent)?;
        if title.is_empty() {
            break;
        }
        ancestors.push((parent, title));
        at = parent;
    }
    let superseded: HashSet<Id> = find!(
        (newer: Id, old: Id),
        pattern!(space, [{ ?newer @ metadata::supersedes: ?old }])
    )
    .map(|(_, old)| old)
    .collect();
    let mut notes: Vec<(i128, GoalNote)> = Vec::new();
    for (note, handle, at) in find!(
        (note: Id, note_handle: TextHandle, at: IntervalValue),
        pattern!(space, [{
            ?note @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: ?note_handle,
            metadata::created_at: ?at,
        }])
    ) {
        if superseded.contains(&note) {
            continue;
        }
        let (Some(key), Some(at)) = (interval_key(at), format_interval(at)) else {
            continue;
        };
        notes.push((
            key,
            GoalNote {
                id: note,
                at,
                by: event_actors(space, note),
                text: read_text(reader, handle)?,
            },
        ));
    }
    notes.sort_by(|(a, x), (b, y)| (a, x.id, &x.text).cmp(&(b, y.id, &y.text)));
    Ok(GoalReading {
        goal,
        titles: task_titles(reader, space, goal)?,
        heads,
        ancestors,
        notes: notes.into_iter().map(|(_, note)| note).collect(),
    })
}

fn show(storage: GoalsStorage<'_>, id: String) -> Result<Board> {
    let (text, notes) = storage.with_view_read(|space, reader| {
        let task_id = resolve_task_id(&id, space)?;
        render_goal(reader, space, task_id)
    })?;
    Ok(Board { text, notes })
}

fn prioritize(
    storage: GoalsStorage<'_>,
    higher_input: String,
    lower_input: String,
    persona: Option<&str>,
) -> Result<PriorityChange> {
    storage.update(
        persona,
        &[],
        |space, reader, by_id, _| {
            prepare_priority(space, reader, &higher_input, &lower_input, by_id)
        },
        author_prepared_priority,
    )
}

// Operation-local plan, consumed exactly once by the author.
type PreparedPriority = (Id, Id, String, String, PriorityPlan, Option<Id>);

fn prepare_priority(
    space: &FactArchive,
    reader: &impl BlobStoreGet,
    higher_input: &str,
    lower_input: &str,
    by_id: Option<Id>,
) -> Result<PreparedPriority> {
    let higher_id = resolve_task_id(&higher_input, space)?;
    let lower_id = resolve_task_id(&lower_input, space)?;

    if higher_id == lower_id {
        bail!("cannot prioritize a goal over itself");
    }

    // The order as it would read after this write, child before
    // parent included. Ranking B over A while A > B is a flip: B's
    // new snapshot reaches A's current one, so A's claim over B's
    // replaced snapshot lapses and no cycle is left. A write is
    // refused only when a cycle through the higher goal would remain:
    // a parent ranked over its own descendant, or a cycle closed
    // through a claim the new snapshot does not reach.
    let plan = priority_plan(space, higher_id, Some(lower_id), None);
    let edges = goals::goal_priority_edges_after(space, higher_id, plan.over.keys().copied());
    let on_cycle = edges.iter().any(|&(from, to)| {
        from == higher_id && goals::would_create_priority_cycle(&edges, higher_id, to)
    });
    if on_cycle {
        let paths = parent_paths(space)?;
        if is_ancestor(&paths, higher_id, lower_id) || is_ancestor(&paths, lower_id, higher_id) {
            bail!("children are implicitly prioritized over their parents");
        }
        bail!("would create a priority cycle");
    }

    Ok((
        higher_id,
        lower_id,
        task_title(reader, space, higher_id)?,
        task_title(reader, space, lower_id)?,
        plan,
        by_id,
    ))
}

fn author_prepared_priority(
    (higher_id, lower_id, higher_title, lower_title, plan, by_id): PreparedPriority,
) -> Result<(Option<Fragment>, PriorityChange)> {
    let mut change = goals::kind_catalog_fragment();
    let (record, event) = author_priority(plan, higher_id, clock::point_now()?, by_id);
    change += record;
    Ok((
        Some(change),
        PriorityChange {
            higher: higher_id,
            lower: lower_id,
            event,
            active: true,
            higher_title,
            lower_title,
        },
    ))
}

/// The same priority operation over a host's borrowed native pile and exact route.
/// No storage is opened and no persona is inferred. The host revalidates its
/// workspace before entry and cancels stale intent at the final publication gate.
pub async fn prioritize_in(
    pile: &mut triblespace::core::repo::pile::Pile,
    signer: &NodeKey,
    collection: triblespace::core::collection::CollectionHandle,
    higher: Id,
    lower: Id,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<PriorityChange> {
    let snapshot = pile.snapshot()?;
    let source =
        crate::collection_names::open_workspace_read_as(&snapshot, &signer.id(), collection)?;
    let succinct = pile.attach(source, simple_to_succinct())?;
    let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
    let reader = pile.snapshot()?;
    let facts = storage::acquire_facts(&reader, rank9)?;
    let prepared = prepare_priority(&facts, &reader, &fmt_id(higher), &fmt_id(lower), None)?;
    let (fragment, value) = author_prepared_priority(prepared)?;
    if let Some(fragment) = fragment {
        publish_goals(pile, source, signer, fragment, before_commit).await?;
    }
    Ok(value)
}

/// The note [`Goals::mark_unclear`], [`mark_unclear_in`], [`Goals::mark_recheck`]
/// and [`mark_recheck_in`] write: a fixed request body with one tag, attributed to `by`.
fn author_tagged_review_note(
    goal: Id,
    body: &str,
    tag: &str,
    by: Option<Id>,
) -> Result<(Fragment, AddedNote)> {
    let mut change = goals::kind_catalog_fragment();
    let (record, note) = goals::note_fragment(
        goal,
        body,
        vec![tag.to_owned()],
        Vec::new(),
        Vec::new(),
        by,
        clock::point_now()?,
    )?;
    change += record;
    Ok((
        change,
        AddedNote {
            goal,
            note,
            unresolved_mentions: Vec::new(),
            notes: Vec::new(),
        },
    ))
}

async fn publish_tagged_review_note_in(
    pile: &mut triblespace::core::repo::pile::Pile,
    signer: &NodeKey,
    collection: triblespace::core::collection::CollectionHandle,
    goal: Id,
    body: &str,
    tag: &str,
    by: Option<Id>,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<AddedNote> {
    let snapshot = pile.snapshot()?;
    let source =
        crate::collection_names::open_workspace_read_as(&snapshot, &signer.id(), collection)?;
    let succinct = pile.attach(source, simple_to_succinct())?;
    let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
    let reader = pile.snapshot()?;
    let facts = storage::acquire_facts(&reader, rank9)?;
    let goal = resolve_task_id(&fmt_id(goal), &facts)?;
    let (fragment, note) = author_tagged_review_note(goal, body, tag, by)?;
    publish_goals(pile, source, signer, fragment, before_commit).await?;
    Ok(note)
}

/// [`Goals::mark_unclear`] over a host's borrowed native pile and exact
/// route, as [`prioritize_in`] is for a priority. No storage is opened and no
/// persona is inferred: `by` is the Relations person the host already knows to
/// be acting, or `None`, leaving the commit's signer as the only authorship.
/// The host revalidates its workspace before entry and cancels stale intent at
/// the final publication gate.
pub async fn mark_unclear_in(
    pile: &mut triblespace::core::repo::pile::Pile,
    signer: &NodeKey,
    collection: triblespace::core::collection::CollectionHandle,
    goal: Id,
    by: Option<Id>,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<AddedNote> {
    publish_tagged_review_note_in(
        pile,
        signer,
        collection,
        goal,
        goals::UNCLEAR_NOTE,
        goals::UNCLEAR_TAG,
        by,
        before_commit,
    )
    .await
}

/// [`Goals::mark_recheck`] over a host's borrowed native pile and exact route.
/// Writes an attributed [`goals::RECHECK_TAG`] note with no priority edge and
/// no status change.
pub async fn mark_recheck_in(
    pile: &mut triblespace::core::repo::pile::Pile,
    signer: &NodeKey,
    collection: triblespace::core::collection::CollectionHandle,
    goal: Id,
    by: Option<Id>,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<AddedNote> {
    publish_tagged_review_note_in(
        pile,
        signer,
        collection,
        goal,
        goals::RECHECK_NOTE,
        goals::RECHECK_TAG,
        by,
        before_commit,
    )
    .await
}

async fn publish_goals(
    pile: &mut triblespace::core::repo::pile::Pile,
    source: triblespace::core::collection::Collection<blobencodings::SimpleArchive>,
    signer: &NodeKey,
    fragment: Fragment,
    before_commit: impl FnOnce() -> Result<()>,
) -> Result<()> {
    if let NodeKey::Legacy(key) = signer {
        crate::collection_names::open_workspace_write_in(
            &pile.snapshot()?,
            key.verifying_key(),
            source.handle(),
        )?;
    }
    let mut writer = storage::Authored::new(pile, signer);
    writer
        .commit_after(source, fragment, before_commit)
        .context("commit Goals collection fragment")?;
    writer
        .ensure_downstream_report(source)
        .await
        .map(drop)
        .context("Goals fragment was committed, but ensuring its derived views failed")
}

/// What one priority write says about `goal`: the goals its new snapshot
/// ranks over, each with its current snapshots (none yet: the write mints a
/// bottom one).
struct PriorityPlan {
    over: BTreeMap<Id, BTreeSet<Id>>,
}

/// Plan a new priority snapshot of `goal`: every goal it is explicitly above
/// now, with `add` and without `remove`.
///
/// The new snapshot ranks over each of those goals' CURRENT snapshots, so a
/// claim a goal kept over an older snapshot of another is refreshed, and a
/// claim that has lapsed (the other goal re-ranked itself above this one) is
/// not revived by being copied.
fn priority_plan<P: TriblePattern>(
    space: &P,
    goal: Id,
    add: Option<Id>,
    remove: Option<Id>,
) -> PriorityPlan {
    let reading = goals::priority_reading(space);
    let mut lowers: BTreeSet<Id> = reading
        .edges
        .iter()
        .filter(|(higher, lower)| *higher == goal && *lower != goal)
        .map(|(_, lower)| *lower)
        .collect();
    lowers.extend(add);
    if let Some(remove) = remove {
        lowers.remove(&remove);
    }
    PriorityPlan {
        over: lowers
            .into_iter()
            .map(|lower| {
                let current = reading.current.get(&lower).cloned().unwrap_or_default();
                (lower, current)
            })
            .collect(),
    }
}

/// The facts of a planned priority write, and the new snapshot's id.
fn author_priority(
    plan: PriorityPlan,
    goal: Id,
    at: IntervalValue,
    by: Option<Id>,
) -> (Fragment, Id) {
    let mut fragment = Fragment::empty();
    let mut over = BTreeSet::new();
    for (lower, current) in plan.over {
        if current.is_empty() {
            let (bottom, snapshot) = goals::priority_snapshot_fragment(lower, [], at);
            fragment += bottom;
            fragment += entity! { ExclusiveId::force_ref(&snapshot) @ board::by?: by.as_ref() };
            over.insert(snapshot);
        } else {
            over.extend(current);
        }
    }
    let (record, snapshot) = goals::priority_snapshot_fragment(goal, over, at);
    fragment += record;
    // Authorship annotates the snapshot; it never changes the identity core.
    fragment += entity! { ExclusiveId::force_ref(&snapshot) @ board::by?: by.as_ref() };
    (fragment, snapshot)
}

fn deprioritize(
    storage: GoalsStorage<'_>,
    higher_input: String,
    lower_input: String,
    persona: Option<&str>,
) -> Result<PriorityChange> {
    storage.update(
        persona,
        &[],
        |space, reader, by_id, _| {
            let higher_id = resolve_task_id(&higher_input, space)?;
            let lower_id = resolve_task_id(&lower_input, space)?;

            let edges = goals::active_priority_edges(space);
            if !edges.contains(&(higher_id, lower_id)) {
                bail!("no active priority relationship between these goals");
            }

            Ok((
                higher_id,
                lower_id,
                task_title(reader, space, higher_id)?,
                task_title(reader, space, lower_id)?,
                priority_plan(space, higher_id, None, Some(lower_id)),
                by_id,
            ))
        },
        |(higher_id, lower_id, higher_title, lower_title, plan, by_id)| {
            let mut change = goals::kind_catalog_fragment();
            let (record, event) = author_priority(plan, higher_id, clock::point_now()?, by_id);
            change += record;
            Ok((
                Some(change),
                PriorityChange {
                    higher: higher_id,
                    lower: lower_id,
                    event,
                    active: false,
                    higher_title,
                    lower_title,
                },
            ))
        },
    )
}

fn resolve(storage: GoalsStorage<'_>, prefix: String) -> Result<Id> {
    storage.with_view(|space, _reader| resolve_task_id(&prefix, space))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::initialize_signer;
    use anybytes::Bytes;
    use ed25519_dalek::SigningKey;
    use std::convert::Infallible;
    use std::future::{ready, Future};
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::blob::MemoryBlobStoreSnapshot;
    use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
    use triblespace::core::repo::pile::ReadError;
    use triblespace::core::repo::MissingBlob;

    type BlobHandle = Inline<inlineencodings::Handle<UnknownBlob>>;

    #[test]
    fn borrowed_priority_uses_the_shared_plan_and_cancels_before_publication() {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::repo::pile::Pile;
        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[22; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let source = pile
            .collection(
                "priority fixture",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(signer.verifying_key()),
                ),
            )
            .unwrap();
        let mut fragment = Fragment::empty();
        let higher = plain_goal(&mut fragment, "higher", 1.0);
        let lower = plain_goal(&mut fragment, "lower", 1.0);
        pile.commit(source, &signer, fragment).unwrap();
        let pending = pollster::block_on(prioritize_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            higher,
            lower,
            || panic!("pending input must not reach publication"),
        ))
        .unwrap_err();
        assert!(pending
            .downcast_ref::<storage::IncompleteAttachedRead>()
            .is_some());
        storage::carry_facts(&mut pile, source, &signer);
        let count = |pile: &mut Pile| {
            pile.snapshot()
                .unwrap()
                .records()
                .unwrap()
                .map(|record| record.unwrap())
                .filter(|record| {
                    matches!(
                        record,
                        triblespace::core::collection::CollectionRecord::Commit(_)
                    )
                })
                .count()
        };
        let before = count(&mut pile);
        assert!(pollster::block_on(prioritize_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            higher,
            lower,
            || bail!("cancelled fixture")
        ))
        .is_err());
        assert_eq!(count(&mut pile), before);
        let change = pollster::block_on(prioritize_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            higher,
            lower,
            || Ok(()),
        ))
        .unwrap();
        assert_eq!(
            (change.higher, change.lower, change.active),
            (higher, lower, true)
        );
        assert_eq!(count(&mut pile), before + 1);
        assert!(pollster::block_on(prioritize_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            higher,
            higher,
            || panic!("self-priority reached publication")
        ))
        .is_err());
        let denied = SigningKey::from_bytes(&[23; 32]);
        assert!(pollster::block_on(prioritize_in(
            &mut pile,
            &NodeKey::Legacy(denied.clone()),
            source.handle(),
            lower,
            higher,
            || panic!("denied writer reached publication")
        ))
        .is_err());
        assert_eq!(count(&mut pile), before + 1);
        pile.close().unwrap();
    }

    #[test]
    fn borrowed_unclear_note_stays_unclear_until_a_note_supersedes_it_and_cancels_before_publication(
    ) {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::repo::pile::Pile;
        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[24; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let source = pile
            .collection(
                "unclear fixture",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(signer.verifying_key()),
                ),
            )
            .unwrap();
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "puzzling", 1.0);
        let other = plain_goal(&mut fragment, "plain", 1.0);
        pile.commit(source, &signer, fragment).unwrap();
        let pending = pollster::block_on(mark_unclear_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            goal,
            None,
            || panic!("pending input must not reach publication"),
        ))
        .unwrap_err();
        assert!(pending
            .downcast_ref::<storage::IncompleteAttachedRead>()
            .is_some());
        storage::carry_facts(&mut pile, source, &signer);
        let count = |pile: &mut Pile| {
            pile.snapshot()
                .unwrap()
                .records()
                .unwrap()
                .map(|record| record.unwrap())
                .filter(|record| {
                    matches!(
                        record,
                        triblespace::core::collection::CollectionRecord::Commit(_)
                    )
                })
                .count()
        };
        let facts = |pile: &mut Pile| {
            let snapshot = pile.snapshot().unwrap();
            let read = crate::collection_names::open_workspace_read_in(
                &snapshot,
                signer.verifying_key(),
                source.handle(),
            )
            .unwrap();
            let succinct = pile.attach(read, simple_to_succinct()).unwrap();
            let rank9 = pile.attach(read, raw_to_rank9(succinct)).unwrap();
            storage::acquire_facts(&pile.snapshot().unwrap(), rank9).unwrap()
        };
        let before = count(&mut pile);
        assert!(pollster::block_on(mark_unclear_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            goal,
            None,
            || bail!("cancelled fixture")
        ))
        .is_err());
        assert_eq!(count(&mut pile), before);

        let added = pollster::block_on(mark_unclear_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            goal,
            None,
            || Ok(()),
        ))
        .unwrap();
        assert_eq!(added.goal, goal);
        assert_eq!(count(&mut pile), before + 1);
        let read = facts(&mut pile);
        assert_eq!(goals::unclear_goals(&read), BTreeSet::from([goal]));
        // Unclear is a note: no priority edge and no status was written.
        assert!(goals::active_priority_edges(&read).is_empty());
        assert_eq!(
            find!(event: Id, pattern!(&read, [{ ?event @ metadata::tag: &KIND_STATUS_ID }]))
                .count(),
            0
        );

        // An unrelated later note, such as progress, answers nothing.
        let (progress, _) = goals::note_fragment(
            goal,
            "Worked on it.",
            vec![],
            vec![],
            vec![],
            None,
            point(4.0e9),
        )
        .unwrap();
        // These later notes model ordinary Goals writes, whose publication
        // boundary maintains stored views before returning.
        pollster::block_on(publish_goals(
            &mut pile,
            source,
            &NodeKey::Legacy(signer.clone()),
            progress,
            || Ok(()),
        ))
        .unwrap();
        assert_eq!(
            goals::unclear_goals(&facts(&mut pile)),
            BTreeSet::from([goal])
        );
        // The explanation supersedes the unclear note and clears it.
        let (explanation, _) = goals::note_fragment(
            goal,
            "It tracks the puzzle.",
            vec![],
            vec![],
            vec![added.note],
            None,
            point(4.1e9),
        )
        .unwrap();
        pollster::block_on(publish_goals(
            &mut pile,
            source,
            &NodeKey::Legacy(signer.clone()),
            explanation,
            || Ok(()),
        ))
        .unwrap();
        assert!(goals::unclear_goals(&facts(&mut pile)).is_empty());

        assert!(pollster::block_on(mark_unclear_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            other,
            None,
            || Ok(())
        ))
        .is_ok());
        let denied = SigningKey::from_bytes(&[25; 32]);
        assert!(pollster::block_on(mark_unclear_in(
            &mut pile,
            &NodeKey::Legacy(denied.clone()),
            source.handle(),
            goal,
            None,
            || panic!("denied writer reached publication")
        ))
        .is_err());
        assert_eq!(
            goals::unclear_goals(&facts(&mut pile)),
            BTreeSet::from([other])
        );
        pile.close().unwrap();
    }

    #[test]
    fn mark_recheck_in_writes_attributed_note_without_changing_status_or_priority() {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::repo::pile::Pile;
        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[26; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let source = pile
            .collection(
                "recheck fixture",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(signer.verifying_key()),
                ),
            )
            .unwrap();
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "maybe obsolete goal", 1.0);
        pile.commit(source, &signer, fragment).unwrap();
        storage::carry_facts(&mut pile, source, &signer);

        let facts = |pile: &mut Pile| {
            let snapshot = pile.snapshot().unwrap();
            let read = crate::collection_names::open_workspace_read_in(
                &snapshot,
                signer.verifying_key(),
                source.handle(),
            )
            .unwrap();
            let succinct = pile.attach(read, simple_to_succinct()).unwrap();
            let rank9 = pile.attach(read, raw_to_rank9(succinct)).unwrap();
            storage::acquire_facts(&pile.snapshot().unwrap(), rank9).unwrap()
        };

        assert!(goals::recheck_goals(&facts(&mut pile)).is_empty());
        let person = *genid();
        let added = pollster::block_on(mark_recheck_in(
            &mut pile,
            &NodeKey::Legacy(signer.clone()),
            source.handle(),
            goal,
            Some(person),
            || Ok(()),
        ))
        .unwrap();

        let read = facts(&mut pile);
        assert_eq!(goals::recheck_goals(&read), BTreeSet::from([goal]));
        assert!(goals::unclear_goals(&read).is_empty());
        assert!(goals::active_priority_edges(&read).is_empty());
        assert!(find!(
            ev: Id,
            pattern!(&read, [{ ?ev @ board::task: &goal, board::status: _?s }])
        )
        .next()
        .is_none());

        let (review, _) = goals::note_fragment(
            goal,
            "Checked: still needed.",
            vec![],
            vec![],
            vec![added.note],
            None,
            point(2e9),
        )
        .unwrap();
        pollster::block_on(publish_goals(
            &mut pile,
            source,
            &NodeKey::Legacy(signer.clone()),
            review,
            || Ok(()),
        ))
        .unwrap();
        assert!(goals::recheck_goals(&facts(&mut pile)).is_empty());
        pile.close().unwrap();
    }

    /// A real resident-only pile with an exact-handle remote byte fixture.
    struct AcquiringPile {
        pile: Pile,
        remote: MemoryBlobStoreSnapshot,
        requested: Vec<BlobHandle>,
        arriving: Option<(Collection<SimpleArchive>, SigningKey, Fragment)>,
        _file: tempfile::NamedTempFile,
    }

    impl AcquiringPile {
        fn new(mut remote: MemoryBlobStore, host: ed25519_dalek::VerifyingKey) -> Self {
            let file = tempfile::NamedTempFile::new().unwrap();
            Self {
                pile: Pile::open_as(file.path(), host).unwrap(),
                remote: remote.snapshot().unwrap(),
                requested: Vec::new(),
                arriving: None,
                _file: file,
            }
        }
    }

    impl SnapshotSource for AcquiringPile {
        type Snapshot = PileSnapshot;
        type SnapshotError = ReadError;

        fn snapshot(&mut self) -> Result<PileSnapshot, ReadError> {
            self.pile.snapshot()
        }
    }

    impl AsyncBlobStoreAcquire for AcquiringPile {
        type AcquireError = Infallible;

        fn acquire(
            &mut self,
            handle: BlobHandle,
        ) -> impl Future<Output = Result<Option<Bytes>, Infallible>> + Send {
            let resident = self.pile.snapshot().unwrap();
            if resident.contains_blob(handle).unwrap() {
                return ready(Ok(Some(resident.get(handle).unwrap())));
            }
            self.requested.push(handle);
            if let Some((collection, signer, fragment)) = self.arriving.take() {
                self.pile.commit(collection, &signer, fragment).unwrap();
            }
            if !self.remote.contains_blob(handle).unwrap() {
                return ready(Ok(None));
            }
            let bytes: Bytes = self.remote.get(handle).unwrap();
            let cached: BlobHandle = self.pile.put(bytes.clone()).unwrap();
            assert_eq!(cached, handle);
            ready(Ok(Some(bytes)))
        }
    }

    /// What the maintenance worker does between a write and a read: carry
    /// the source's commits through the chain. Reads attach what was carried
    /// and never maintain.
    fn carry(pile: &mut Pile, source: Collection<SimpleArchive>, signer: &SigningKey) {
        let succinct = pile.attach(source, simple_to_succinct()).unwrap();
        let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
        pollster::block_on(async {
            drop(pile.maintain_attached(succinct, signer).await.unwrap());
            drop(pile.maintain_attached(rank9, signer).await.unwrap());
        });
    }

    fn carry_storage(storage: GoalsStorage<'_>) {
        storage
            .storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, GOALS_SCOPE_ID, signer.verifying_key())?;
                carry(pile, source, signer);
                Ok(())
            })
            .unwrap();
    }

    fn sparse_view(
        mut fragment: Fragment,
    ) -> (
        AcquiringPile,
        goals::GoalsSnapshot,
        Collection<SimpleArchive>,
        SigningKey,
    ) {
        let signer = SigningKey::from_bytes(&[7; 32]);
        let mut store = AcquiringPile::new(fragment.blobs().clone(), signer.verifying_key());
        fragment.blobs_mut().keep([]);
        let source =
            crate::collection_names::open(&mut store.pile, GOALS_SCOPE_ID, signer.verifying_key())
                .unwrap();
        store.pile.commit(source, &signer, fragment).unwrap();
        carry(&mut store.pile, source, &signer);
        let view = pollster::block_on(goals::materialize_indexed_collection(
            &mut store.pile,
            &signer,
        ))
        .unwrap();
        (store, view, source, signer)
    }

    #[test]
    fn configured_descriptor_read_acquires_descriptor_and_name_only() {
        let mut remote = MemoryRepo::default();
        let signer = SigningKey::from_bytes(&[8; 32]);
        let source =
            crate::collection_names::open(&mut remote, GOALS_SCOPE_ID, signer.verifying_key())
                .unwrap();
        let descriptor: TribleSet = remote.snapshot().unwrap().get(source.handle()).unwrap();
        let name = triblespace::core::collection::descriptor::name(&descriptor)
            .unwrap()
            .unwrap();
        let mut store = AcquiringPile::new(remote.into_inner().blobs, signer.verifying_key());
        let before = store.snapshot().unwrap();

        let opened = pollster::block_on(storage::read(&mut store, &before, |reader| {
            open_exact_in(reader, GOALS_SCOPE_ID, source.handle())
        }))
        .unwrap();

        assert_eq!(opened, source);
        assert_eq!(
            store.requested,
            vec![source.handle().transmute(), name.transmute()]
        );
        assert!(!before.contains_blob(source.handle()).unwrap());
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
    }

    #[test]
    fn missing_title_and_reference_keep_the_typed_missing_blob_error() {
        let at: IntervalValue = (Epoch::from_tai_seconds(0.0), Epoch::from_tai_seconds(0.0))
            .try_to_inline()
            .unwrap();
        let (mut fragment, goal) = goals::goal_fragment("selected goal", vec![], None, at).unwrap();
        let (note, note_id) = goals::note_fragment(
            goal,
            "selected note",
            vec![],
            vec!["git:DEADBEEF".to_owned()],
            vec![],
            None,
            at,
        )
        .unwrap();
        fragment += note;
        let title = find!(handle: TextHandle, pattern!(fragment.facts(), [{ goal @ board::title: ?handle }]))
            .next().unwrap();
        let reference = find!(handle: TextHandle, pattern!(fragment.facts(), [{ note_id @ board::reference: ?handle }]))
            .next().unwrap();
        let (_, view, _, _) = sparse_view(fragment);

        let missing_title = task_title(view.store_snapshot(), view.facts(), goal).unwrap_err();
        let missing_reference =
            note_references(view.store_snapshot(), view.facts(), note_id).unwrap_err();
        for (error, expected) in [(missing_title, title), (missing_reference, reference)] {
            assert_eq!(
                error
                    .chain()
                    .find_map(|source| source.downcast_ref::<MissingBlob>())
                    .unwrap()
                    .handle,
                expected.transmute()
            );
        }
        // An absent title fact retains its existing open-world meaning.
        assert_eq!(
            task_title(view.store_snapshot(), &TribleSet::new(), goal).unwrap(),
            ""
        );
    }

    #[test]
    fn board_fetches_only_titles_surviving_status_and_tag_filters() {
        let at: IntervalValue = (Epoch::from_tai_seconds(0.0), Epoch::from_tai_seconds(0.0))
            .try_to_inline()
            .unwrap();
        let (mut fragment, selected) =
            goals::goal_fragment("selected goal", vec!["shown".to_owned()], None, at).unwrap();
        fragment += goals::status_fragment(selected, "committed", &[], None, at).unwrap();
        let (hidden, _) =
            goals::goal_fragment("other tag goal", vec!["other".to_owned()], None, at).unwrap();
        fragment += hidden;
        let (done, done_id) =
            goals::goal_fragment("done goal", vec!["shown".to_owned()], None, at).unwrap();
        fragment += done;
        fragment += goals::status_fragment(done_id, "achieved", &[], None, at).unwrap();
        fragment += goals::note_fragment(
            selected,
            "note not needed by list",
            vec![],
            vec!["git:DEADBEEF".to_owned()],
            vec![],
            None,
            at,
        )
        .unwrap()
        .0;
        let title = find!(handle: TextHandle, pattern!(fragment.facts(), [{ selected @ board::title: ?handle }]))
            .next().unwrap();
        let (mut store, view, _, _) = sparse_view(fragment);

        let output =
            pollster::block_on(storage::read(&mut store, view.store_snapshot(), |reader| {
                render_board(
                    reader,
                    view.facts(),
                    &[],
                    &["shown".to_owned()],
                    false,
                )
            }))
            .unwrap();

        assert!(output.contains("selected goal"));
        assert!(output.contains("COMMITTED (1)"));
        assert!(!output.contains("other tag goal"));
        assert!(!output.contains("done goal"));
        assert_eq!(store.requested, vec![title.transmute()]);
        assert!(!view.store_snapshot().contains_blob(title).unwrap());
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
    }

    #[test]
    fn priorities_do_not_acquire_hidden_relation_endpoint_titles() {
        let (mut fragment, parent) =
            goals::goal_fragment("hidden parent", vec![], None, point(1.0)).unwrap();
        let (child, selected) = goals::goal_fragment(
            "selected child",
            vec!["shown".to_owned()],
            Some(parent),
            point(2.0),
        )
        .unwrap();
        fragment += child;
        let title = find!(handle: TextHandle,
            pattern!(fragment.facts(), [{ selected @ board::title: ?handle }]))
        .next()
        .unwrap();
        let (mut store, view, _, _) = sparse_view(fragment);
        let output =
            pollster::block_on(storage::read(&mut store, view.store_snapshot(), |reader| {
                read_priority_layers(
                    reader,
                    view.facts(),
                    &[],
                    &["shown".to_owned()],
                    false,
                )
            }))
            .unwrap();
        assert!(output.text.contains("selected child"));
        assert!(!output.text.contains("hidden parent"));
        assert!(output.text.contains(&format!(
            "[{selected:x}] selected child > [{parent:x}]* (child-before-parent)"
        )));
        assert_eq!(store.requested, vec![title.transmute()]);
    }

    #[test]
    fn show_fetches_selected_goal_parent_note_and_reference_only() {
        let at: IntervalValue = (Epoch::from_tai_seconds(0.0), Epoch::from_tai_seconds(0.0))
            .try_to_inline()
            .unwrap();
        let (mut fragment, parent) = goals::goal_fragment("parent goal", vec![], None, at).unwrap();
        let (child, goal) =
            goals::goal_fragment("selected goal", vec![], Some(parent), at).unwrap();
        fragment += child;
        let (note, note_id) = goals::note_fragment(
            goal,
            "selected note",
            vec!["review".to_owned()],
            vec!["git:DEADBEEF".to_owned()],
            vec![],
            None,
            at,
        )
        .unwrap();
        fragment += note;
        let (unrelated, unrelated_goal) =
            goals::goal_fragment("unrelated goal", vec![], None, at).unwrap();
        fragment += unrelated;
        fragment += goals::note_fragment(
            unrelated_goal,
            "unrelated note",
            vec![],
            vec![],
            vec![],
            None,
            at,
        )
        .unwrap()
        .0;
        let mut expected: Vec<BlobHandle> = find!(handle: TextHandle,
            pattern!(fragment.facts(), [{ goal @ board::title: ?handle }]))
        .map(|handle| handle.transmute())
        .collect();
        expected.extend(
            find!(handle: TextHandle,
            pattern!(fragment.facts(), [{ parent @ board::title: ?handle }]))
            .map(|handle| handle.transmute()),
        );
        expected.extend(
            find!(handle: TextHandle,
            pattern!(fragment.facts(), [{ note_id @ board::note: ?handle }]))
            .map(|handle| handle.transmute()),
        );
        // The note's tag is shown, and a tag is text read from its blob.
        expected.extend(
            find!(handle: TextHandle,
            pattern!(fragment.facts(), [{ note_id @ board::tag: ?handle }]))
            .map(|handle| handle.transmute()),
        );
        expected.extend(
            find!(handle: TextHandle,
            pattern!(fragment.facts(), [{ note_id @ board::reference: ?handle }]))
            .map(|handle| handle.transmute()),
        );
        let (mut store, view, _, _) = sparse_view(fragment);

        let output =
            pollster::block_on(storage::read(&mut store, view.store_snapshot(), |reader| {
                render_goal(reader, view.facts(), goal)
            }))
            .unwrap();

        assert!(output.contains("Title: selected goal"));
        assert!(output.contains("Parent: parent goal"));
        assert!(output.contains("selected note"));
        assert!(output.contains("refs: git:DEADBEEF"));
        assert!(!output.contains("unrelated"));
        assert_eq!(store.requested, expected);
        assert_eq!(store.snapshot().unwrap().wants().unwrap().count(), 0);
    }

    #[test]
    fn unavailable_note_or_reference_fails_the_whole_prepared_show() {
        let at: IntervalValue = (Epoch::from_tai_seconds(0.0), Epoch::from_tai_seconds(0.0))
            .try_to_inline()
            .unwrap();
        let (mut fragment, goal) = goals::goal_fragment("selected goal", vec![], None, at).unwrap();
        let (note, note_id) = goals::note_fragment(
            goal,
            "selected note",
            vec![],
            vec!["git:DEADBEEF".to_owned()],
            vec![],
            None,
            at,
        )
        .unwrap();
        fragment += note;
        let title = find!(handle: TextHandle, pattern!(fragment.facts(), [{ goal @ board::title: ?handle }]))
            .next().unwrap();
        let body = find!(handle: TextHandle, pattern!(fragment.facts(), [{ note_id @ board::note: ?handle }]))
            .next().unwrap();
        let reference = find!(handle: TextHandle, pattern!(fragment.facts(), [{ note_id @ board::reference: ?handle }]))
            .next().unwrap();

        for missing in [body, reference] {
            let (mut store, view, _, _) = sparse_view(fragment.clone());
            let mut remote = fragment.blobs().clone();
            remote.keep(
                [title, body, reference]
                    .into_iter()
                    .filter(|handle| *handle != missing)
                    .map(|handle| handle.transmute()),
            );
            store.remote = remote.snapshot().unwrap();
            let error =
                pollster::block_on(storage::read(&mut store, view.store_snapshot(), |reader| {
                    render_goal(reader, view.facts(), goal)
                }))
                .unwrap_err();
            assert_eq!(
                error
                    .chain()
                    .find_map(|source| source.downcast_ref::<MissingBlob>())
                    .unwrap()
                    .handle,
                missing.transmute()
            );
            assert_eq!(store.requested.last(), Some(&missing.transmute()));
        }
    }

    #[test]
    fn render_retry_keeps_frozen_facts_status_and_support() {
        let at: IntervalValue = (Epoch::from_tai_seconds(0.0), Epoch::from_tai_seconds(0.0))
            .try_to_inline()
            .unwrap();
        let later: IntervalValue = (Epoch::from_tai_seconds(1.0), Epoch::from_tai_seconds(1.0))
            .try_to_inline()
            .unwrap();
        let (mut fragment, goal) = goals::goal_fragment("original goal", vec![], None, at).unwrap();
        let first = goals::status_fragment(goal, "curious", &[], None, at).unwrap();
        let first_id = first.root().unwrap();
        fragment += first;
        let (mut store, view, source, signer) = sparse_view(fragment);
        let original_support = source.admitted(view.store_snapshot()).unwrap();
        let (mut arrival, arrived_goal) =
            goals::goal_fragment("later goal", vec![], None, later).unwrap();
        arrival += goals::status_fragment(goal, "achieved", &[first_id], None, later).unwrap();
        store.arriving = Some((source, signer, arrival));

        let output =
            pollster::block_on(storage::read(&mut store, view.store_snapshot(), |reader| {
                render_board(
                    reader,
                    view.facts(),
                    &[],
                    &[],
                    false,
                )
            }))
            .unwrap();

        assert!(output.contains("original goal"));
        assert!(output.contains("CURIOUS (1)"));
        assert!(!output.contains("later goal"));
        assert!(!goals::goal_ids(view.facts()).contains(&arrived_goal));
        assert_eq!(
            source.admitted(view.store_snapshot()).unwrap(),
            original_support
        );
        assert_eq!(original_support.len(), 1);
        assert_eq!(store.requested.len(), 1);
        let after = store.snapshot().unwrap();
        assert_eq!(source.admitted(&after).unwrap().len(), 2);
        assert_eq!(after.wants().unwrap().count(), 0);
    }

    #[test]
    fn parent_paths_preserve_reflexive_and_transitive_ancestry() {
        let root = Id::new([1; 16]).unwrap();
        let child = Id::new([2; 16]).unwrap();
        let grandchild = Id::new([3; 16]).unwrap();
        let unrelated = Id::new([4; 16]).unwrap();
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&child) @ board::parent: &root };
        space += entity! { ExclusiveId::force_ref(&grandchild) @ board::parent: &child };

        let paths = parent_paths(&space).unwrap();
        assert!(is_ancestor(&paths, grandchild, root));
        assert!(is_ancestor(&paths, child, root));
        assert!(is_ancestor(&paths, root, root));
        assert!(!is_ancestor(&paths, root, grandchild));
        assert!(!is_ancestor(&paths, grandchild, unrelated));
    }

    #[test]
    fn inline_references_are_exact_sorted_and_deduplicated() {
        assert_eq!(
            extract_reference_values(
                "[wiki](wiki:ABcd1234) [again](wiki:ABcd1234) [git](git:DEADBEEF)"
            ),
            ["git:DEADBEEF", "wiki:ABcd1234"]
        );
    }

    #[test]
    fn dangling_markdown_link_is_not_a_reference_or_a_panic() {
        assert!(extract_reference_values("unfinished ](").is_empty());
    }

    #[test]
    fn successive_actions_advance_the_views_a_reader_prepares() {
        let directory = tempfile::tempdir().unwrap();
        let pile_path = directory.path().join("eager-compass.pile");
        let key = directory.path().join("eager-compass.key");
        std::fs::File::create(&pile_path).unwrap();
        initialize_signer(&pile_path, Some(&key)).unwrap();
        let storage = Storage::new(pile_path.clone(), Some(key));
        let (succinct, rank9) = storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, GOALS_SCOPE_ID, signer.verifying_key())?;
                let succinct = pile.attach(source, simple_to_succinct())?;
                let rank9 = pile.attach(source, raw_to_rank9(succinct))?;
                Ok((succinct, rank9))
            })
            .unwrap();
        // The reader prepares the pre-named targets; publication only commits.
        let observe = || {
            storage
                .with_pile(|pile, signer| {
                    let snapshot = pollster::block_on(async {
                        drop(pile.maintain_attached(succinct, signer).await?);
                        pile.maintain_attached(rank9, signer).await
                    })?;
                    Ok(snapshot.read_facts(rank9)?)
                })
                .unwrap()
        };
        let words = |facts: &FactArchive, goal: Id| -> Vec<TextHandle> {
            crate::schemas::compass::status_heads(facts, goal)
                .into_iter()
                .map(|(_, word, _)| word)
                .collect()
        };
        let faculty = Goals::with_storage(storage.clone());
        let added = faculty.add("eager goal", AddOptions::default()).unwrap();
        let first_facts = observe();
        assert!(goals::goal_ids(&first_facts).contains(&added.goal));
        assert_eq!(
            words(&first_facts, added.goal),
            [crate::schemas::compass::text_handle("curious")]
        );
        faculty
            .move_goal(&format!("{:x}", added.goal), "committed", None)
            .unwrap();
        let facts = observe();
        assert_eq!(
            words(&facts, added.goal),
            [crate::schemas::compass::text_handle("committed")]
        );
        assert_eq!(
            words(&first_facts, added.goal),
            [crate::schemas::compass::text_handle("curious")],
            "previously selected views remain immutable"
        );
    }

    #[test]
    fn switched_viewer_reads_history_but_only_publishes_to_the_active_goals_route() -> Result<()> {
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("viewer.pile");
        let key = dir.path().join("self.key");
        std::fs::File::create(&path)?;
        initialize_signer(&path, Some(&key))?;
        let storage = Storage::new(path.clone(), Some(key.clone()));
        let faculty = Goals::with_storage(storage.clone());
        let route = || {
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                Ok(storage
                    .open_collection_read_as(writer.store(), GOALS_SCOPE_ID, &node, runtime)?
                    .handle())
            })
        };
        let old_goal = faculty.add("old", AddOptions::default())?.goal;
        let old = route()?;
        std::fs::rename(
            &key,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let higher = faculty.add("higher", AddOptions::default())?.goal;
        let lower = faculty.add("lower", AddOptions::default())?.goal;
        let current = route()?;
        let signer = NodeKey::load(&path, Some(&key))?;
        let NodeKey::Keyed(node) = &signer else {
            panic!("expected switched key")
        };
        let mut pile =
            storage::open_pile_strict_as_switched(&path, node.place().unwrap(), node.handle())?;
        #[cfg(feature = "widgets")]
        for (root, expected) in [(old, old_goal), (current, higher)] {
            use crate::widgets::storage::{SourceKey, WorkspaceObservation};
            let routes = [(GOALS_SCOPE_ID, root)].into_iter().collect();
            let view = pollster::block_on(WorkspaceObservation::observe_tracked_as(
                &mut pile,
                &signer,
                &routes,
                Default::default(),
            ))
            .map_err(anyhow::Error::msg)?;
            let dataset = view
                .loaded_context()
                .dataset(SourceKey::Goals)
                .expect("Goals visible");
            assert!(all_goal_ids(dataset.facts).contains(&expected));
        }
        let denied = pollster::block_on(mark_unclear_in(
            &mut pile,
            &signer,
            old,
            old_goal,
            None,
            || panic!("denied writer reached publication"),
        ))
        .unwrap_err();
        assert!(
            denied
                .downcast_ref::<storage::KeyedWriteRefused>()
                .is_some(),
            "{denied:#}"
        );
        let cancelled = pollster::block_on(mark_recheck_in(
            &mut pile,
            &signer,
            current,
            higher,
            None,
            || bail!("cancelled fixture"),
        ))
        .unwrap_err();
        assert_eq!(cancelled.root_cause().to_string(), "cancelled fixture");
        assert_eq!(pile.snapshot()?.keyed_commits(current)?.len(), 2);
        let change = pollster::block_on(prioritize_in(
            &mut pile,
            &signer,
            current,
            higher,
            lower,
            || Ok(()),
        ))?;
        assert!(change.active);
        pollster::block_on(mark_unclear_in(
            &mut pile,
            &signer,
            current,
            higher,
            None,
            || Ok(()),
        ))?;
        pollster::block_on(mark_recheck_in(
            &mut pile,
            &signer,
            current,
            lower,
            None,
            || Ok(()),
        ))?;
        let snapshot = pile.snapshot()?;
        assert!(snapshot.keyed_commits(old)?.is_empty());
        let commits = snapshot.keyed_commits(current)?;
        assert_eq!(commits.len(), 5);
        assert!(commits
            .iter()
            .all(|commit| commit.public_key() == node.handle()));
        drop(snapshot);
        pile.close()?;
        for goal in [higher, lower] {
            let read = faculty.reading(&fmt_id(goal))?;
            assert_eq!(read.heads.len(), 1);
            assert_eq!(read.heads[0].1, "curious");
            assert_eq!(read.notes.len(), 1);
        }
        Ok(())
    }

    #[test]
    fn switched_goals_keep_status_and_note_authorship_without_writing_the_old_route() -> Result<()>
    {
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("goals.pile");
        let key = dir.path().join("self.key");
        std::fs::File::create(&pile)?;
        initialize_signer(&pile, Some(&key))?;
        let storage = Storage::new(pile, Some(key.clone()));
        let faculty = Goals::with_storage(storage.clone());
        let source = || {
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                Ok(storage
                    .open_collection_read_as(writer.store(), GOALS_SCOPE_ID, &node, runtime)?
                    .handle())
            })
        };
        let old_goal = fmt_id(faculty.add("before", AddOptions::default())?.goal);
        let old = source()?;
        std::fs::rename(
            &key,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let legacy = Goals::with_storage(
            storage
                .clone()
                .with_collections([(GOALS_SCOPE_ID, old)].into_iter().collect()),
        );
        assert_eq!(legacy.reading(&old_goal)?.titles, ["before"]);
        let err = legacy.move_goal(&old_goal, "committed", None).unwrap_err();
        assert!(
            err.downcast_ref::<storage::KeyedWriteRefused>().is_some(),
            "{err:#}"
        );
        assert_eq!(legacy.reading(&old_goal)?.heads.len(), 1);
        assert_eq!(legacy.reading(&old_goal)?.heads[0].1, "curious");

        let person = relations::Relations::with_storage(storage.clone())
            .add(
                relations::ProfileInput {
                    label: "Ada".into(),
                    ..Default::default()
                },
                None,
                &[],
            )?
            .person;
        let goal = fmt_id(faculty.add("after", AddOptions::default())?.goal);
        assert_eq!(faculty.reading(&goal)?.heads.len(), 1);
        assert_eq!(faculty.reading(&goal)?.heads[0].1, "curious");
        let moved = faculty.move_goal(&goal, "committed", Some("Ada"))?;
        let note = faculty.note(
            &goal,
            "progress",
            NoteOptions {
                persona: Some("Ada"),
                ..Default::default()
            },
        )?;
        let read = faculty.reading(&goal)?;
        assert_eq!(read.heads, [(moved.event, "committed".to_owned())]);
        assert_eq!(read.notes.len(), 1);
        assert_eq!(read.notes[0].id, note.note);
        assert_eq!(read.notes[0].by, [person]);
        let current = source()?;
        assert_ne!(old, current);
        storage.with_authored(|writer, _| {
            let storage::Author::Keyed(author) = writer.author() else {
                panic!("expected switched key")
            };
            let snapshot = writer.store().snapshot()?;
            let commits = snapshot.keyed_commits(current)?;
            assert_eq!(commits.len(), 3);
            assert!(commits.iter().all(|commit| commit.public_key() == author));
            Ok(())
        })
    }

    #[test]
    fn native_actions_accumulate_and_reads_do_not_write() {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("compass.pile");
        let key = directory.path().join("compass.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage_handle = Storage::new(pile.clone(), Some(key.clone()));
        let storage = GoalsStorage {
            storage: &storage_handle,
        };

        add_goal(
            storage,
            "A native goal".to_owned(),
            "curious".to_owned(),
            None,
            vec!["test".to_owned()],
            Some("first note".to_owned()),
            None,
        )
        .unwrap();
        let goal = storage
            .with_view(|facts, _| Ok(*goals::goal_ids(facts).iter().next().unwrap()))
            .unwrap();
        let heads = |facts: &FactArchive| -> Vec<TextHandle> {
            crate::schemas::compass::status_heads(facts, goal)
                .into_iter()
                .map(|(_, word, _)| word)
                .collect()
        };

        // Goals preserves unrelated open-world facts. Multiple values on
        // the order attribute alone are not a status event and must not
        // disturb the goal's status.
        let unrelated = ufoid();
        let first: IntervalValue = {
            let value = Epoch::from_unix_seconds(1.0);
            (value, value).try_to_inline().unwrap()
        };
        let second: IntervalValue = {
            let value = Epoch::from_unix_seconds(2.0);
            (value, value).try_to_inline().unwrap()
        };
        let mut fragment = entity! { &unrelated @ metadata::created_at: first };
        fragment += entity! { &unrelated @ metadata::created_at: second };
        storage
            .storage
            .with_store(|pile, signer, _runtime| {
                goals::commit_collection(pile, signer, fragment)?;
                Ok(())
            })
            .unwrap();
        // A raw commit is the worker's to carry; no faculty write ensured it.
        carry_storage(storage);
        storage
            .with_view(|facts, _| {
                assert_eq!(
                    heads(facts),
                    [crate::schemas::compass::text_handle("curious")]
                );
                Ok(())
            })
            .unwrap();

        let before = std::fs::metadata(&pile).unwrap().len();
        list(storage, vec![], vec![], true).unwrap();
        assert_eq!(std::fs::metadata(&pile).unwrap().len(), before);

        move_goal(storage, format!("{goal:x}"), "committed".to_owned(), None).unwrap();
        storage
            .with_view(|facts, _| {
                assert_eq!(
                    heads(facts),
                    [crate::schemas::compass::text_handle("committed")]
                );
                Ok(())
            })
            .unwrap();
    }

    /// A real pile whose Goals collection holds `fragment` as one raw
    /// commit, carried by the worker, so reads see exactly those facts.
    fn raw_pile(fragment: Fragment) -> (tempfile::TempDir, Storage) {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("open-compass.pile");
        let key = directory.path().join("open-compass.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::new(pile, Some(key));
        let handle = GoalsStorage { storage: &storage };
        handle
            .storage
            .with_store(|pile, signer, _runtime| {
                goals::commit_collection(pile, signer, fragment)?;
                Ok(())
            })
            .unwrap();
        carry_storage(handle);
        (directory, storage)
    }

    fn point(seconds: f64) -> IntervalValue {
        clock::point(Epoch::from_unix_seconds(seconds)).unwrap()
    }

    /// The word of the goal's one status head; a fork or no status fails.
    fn sole_head(faculty: &Goals, goal: &str) -> String {
        let read = faculty.reading(goal).unwrap();
        assert_eq!(read.heads.len(), 1, "{:?}", read.heads);
        read.heads[0].1.clone()
    }

    fn text(fragment: &mut Fragment, value: &str) -> TextHandle {
        fragment.put::<blobencodings::UTF8String, _>(value.to_owned())
    }

    fn plain_goal(fragment: &mut Fragment, title: &str, seconds: f64) -> Id {
        let (goal, id) = goals::goal_fragment(title, vec![], None, point(seconds)).unwrap();
        *fragment += goal;
        id
    }

    #[test]
    fn activity_returns_attributed_moves_and_notes_since_the_cutoff_once_each() {
        let actor = genid().id;
        let other = genid().id;
        let mut fragment = Fragment::empty();
        let first = plain_goal(&mut fragment, "first", 1.0);
        let second = plain_goal(&mut fragment, "second", 1.0);
        // One line of moves on `first`, each naming the one before it.
        let mut seen: Vec<Id> = Vec::new();
        for (word, by, at) in [
            // Unattributed: never counted, whenever it happened.
            ("curious", None, 2.0),
            // Before the cutoff.
            ("committed", Some(actor), 99.0),
            // At the cutoff.
            ("maintenance", Some(actor), 100.0),
            // Unattributed again.
            ("committed", None, 200.0),
        ] {
            let event = goals::status_fragment(first, word, &seen, by, point(at)).unwrap();
            seen = vec![event.root().unwrap()];
            fragment += event;
        }
        // After the cutoff.
        fragment +=
            goals::status_fragment(second, "committed", &[], Some(other), point(90_000.0)).unwrap();
        for (goal, by, at) in [
            (first, Some(actor), 150.0),
            (second, Some(other), 90_100.0),
            (second, None, 90_200.0),
            (first, Some(actor), 50.0),
        ] {
            fragment += goals::note_fragment(goal, "body", vec![], vec![], vec![], by, point(at))
                .unwrap()
                .0;
        }
        // A priority event carries board::by but is neither a move nor a note.
        fragment += entity! {
            metadata::tag: &crate::schemas::compass::KIND_PRIORITY_ID,
            board::task: &first,
            board::by: &actor,
            metadata::created_at: point(500.0),
        };
        let (_directory, storage) = raw_pile(fragment);
        let goals = Goals::with_storage(storage);
        let mut found: Vec<(f64, Id, Id, bool)> = goals
            .activity(Epoch::from_unix_seconds(100.0))
            .unwrap()
            .into_iter()
            .map(|(at, actor, goal, note)| (at.to_unix_seconds(), actor, goal, note))
            .collect();
        found.sort_by(|a, b| a.0.total_cmp(&b.0));
        assert_eq!(
            found,
            vec![
                (100.0, actor, first, false),
                (150.0, actor, first, true),
                (90_000.0, other, second, false),
                (90_100.0, other, second, true),
            ]
        );
        assert!(goals
            .activity(Epoch::from_unix_seconds(90_100.000001))
            .unwrap()
            .is_empty());
    }

    /// Old words stay as they were written and read in their lane; legacy
    /// blocked and custom words keep visible columns of their own.
    #[test]
    fn legacy_status_words_read_in_their_lanes_without_rewriting_facts() {
        let mut fragment = Fragment::empty();
        let todo = plain_goal(&mut fragment, "old todo", 1.0);
        let doing = plain_goal(&mut fragment, "old doing", 1.0);
        let done = plain_goal(&mut fragment, "old done", 1.0);
        let cancelled = plain_goal(&mut fragment, "old cancelled", 1.0);
        let blocked = plain_goal(&mut fragment, "old blocked", 1.0);
        let custom = plain_goal(&mut fragment, "custom word", 1.0);
        let fresh = plain_goal(&mut fragment, "new committed", 1.0);
        let unset = plain_goal(&mut fragment, "no status yet", 1.0);
        for (goal, word) in [
            (todo, "todo"),
            (doing, "doing"),
            (done, "done"),
            (cancelled, "cancelled"),
            (blocked, "blocked"),
        ] {
            fragment += goals::legacy_status_fragment(goal, word, None, point(2.0)).unwrap();
        }
        for (goal, word) in [(custom, "someday"), (fresh, "committed")] {
            fragment += goals::status_fragment(goal, word, &[], None, point(2.0)).unwrap();
        }
        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);

        let board = faculty.list(ListOptions::default()).unwrap();
        let curious = board.find("== CURIOUS (2) ==").expect(&board);
        let committed = board.find("== COMMITTED (2) ==").expect(&board);
        let legacy = board.find("== BLOCKED (LEGACY STATUS) (1) ==").expect(&board);
        let extra = board.find("== SOMEDAY (1) ==").expect(&board);
        assert!(curious < committed && committed < legacy && legacy < extra, "{board}");
        for goal in [todo, unset] {
            let at = board.find(&format!("[{goal:x}]")).unwrap();
            assert!(curious < at && at < committed, "{board}");
        }
        for goal in [doing, fresh] {
            let at = board.find(&format!("[{goal:x}]")).unwrap();
            assert!(committed < at && at < legacy, "{board}");
        }
        // Achieved and abandoned are settled: hidden unless asked.
        assert!(!board.contains("old done") && !board.contains("old cancelled"), "{board}");
        let all = faculty
            .list(ListOptions {
                all: true,
                ..Default::default()
            })
            .unwrap();
        assert!(all.contains("== ACHIEVED (1) ==") && all.contains("== ABANDONED (1) =="), "{all}");

        // An old filter word still selects its whole lane.
        for word in ["doing", "committed"] {
            let filtered = faculty
                .list(ListOptions {
                    statuses: &[word.to_owned()],
                    ..Default::default()
                })
                .unwrap();
            assert!(filtered.contains("old doing") && filtered.contains("new committed"));
            assert!(!filtered.contains("old todo"), "{filtered}");
        }
        let priorities = faculty
            .priorities(ListOptions {
                statuses: &["done".to_owned()],
                ..Default::default()
            })
            .unwrap()
            .text;
        assert!(priorities.contains("old done (achieved (recorded as done))"), "{priorities}");

        // Show names the lane and the recorded word; history keeps the word.
        let shown = faculty.show(&format!("{doing:x}")).unwrap().text;
        assert!(shown.contains("Status: committed (recorded as doing)"), "{shown}");
        assert!(shown.contains(" doing\n"), "{shown}");
        let shown = faculty.show(&format!("{blocked:x}")).unwrap().text;
        assert!(shown.contains("Status: blocked (legacy status)"), "{shown}");
        let read = faculty.reading(&format!("{doing:x}")).unwrap();
        assert_eq!(read.heads.len(), 1);
        assert_eq!(read.heads[0].1, "doing");
    }

    #[test]
    fn writes_speak_lanes_and_a_commitment_never_returns_to_curious() {
        let mut fragment = Fragment::empty();
        let legacy = plain_goal(&mut fragment, "old doing", 1.0);
        fragment += goals::legacy_status_fragment(legacy, "doing", None, point(2.0)).unwrap();
        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);
        let legacy = format!("{legacy:x}");

        let goal = fmt_id(faculty.add("fresh", AddOptions::default()).unwrap().goal);
        assert_eq!(sole_head(&faculty, &goal), "curious");
        for (word, hint) in [
            ("todo", "now `curious`"),
            ("doing", "now `committed`"),
            ("done", "now `achieved`"),
            ("cancelled", "now `abandoned`"),
            ("blocked", "note tagged `blocked`"),
        ] {
            let error = faculty.move_goal(&goal, word, None).unwrap_err();
            assert!(format!("{error:#}").contains(hint), "{word}: {error:#}");
            let error = faculty
                .add(
                    "refused",
                    AddOptions {
                        status: word,
                        ..Default::default()
                    },
                )
                .unwrap_err();
            assert!(format!("{error:#}").contains(hint), "{word}: {error:#}");
        }
        assert_eq!(sole_head(&faculty, &goal), "curious");

        // Curious to committed, and committed stays put.
        faculty.move_goal(&goal, " Committed ", None).unwrap();
        for target in [&goal, &legacy] {
            let error = faculty.move_goal(target, "curious", None).unwrap_err();
            assert!(format!("{error:#}").contains("does not go back to curious"), "{error:#}");
        }
        assert_eq!(sole_head(&faculty, &goal), "committed");
        assert_eq!(sole_head(&faculty, &legacy), "doing");

        // Every other move is open, custom words included.
        for word in ["maintenance", "committed", "achieved", "curious", "abandoned", "someday"] {
            assert_eq!(faculty.move_goal(&goal, word, None).unwrap().status, word);
        }
        faculty.move_goal(&legacy, "achieved", None).unwrap();
    }

    /// The event ids of a goal's status heads in `facts`, in event order.
    fn head_events<P: TriblePattern>(facts: &P, goal: Id) -> Vec<Id> {
        crate::schemas::compass::status_heads(facts, goal)
            .into_iter()
            .map(|(event, _, _)| event)
            .collect()
    }

    /// Every `metadata::supersedes` link the Goals view holds.
    fn supersedes_links(faculty: &Goals) -> BTreeSet<(Id, Id)> {
        faculty
            .storage()
            .with_view(|facts, _| {
                Ok(find!(
                    (newer: Id, older: Id),
                    pattern!(facts, [{ ?newer @ metadata::supersedes: ?older }])
                )
                .collect())
            })
            .unwrap()
    }

    /// Two writers who saw the same head each supersede it, so the goal has
    /// two heads. Every reading shows both and none picks a winner; the next
    /// move through Goals sees both and supersedes both.
    #[test]
    fn a_stale_writer_fork_is_shown_whole_and_the_next_move_supersedes_both_heads() {
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "forked goal", 1.0);
        let head = goals::status_fragment(goal, "curious", &[], None, point(2.0)).unwrap();
        let head_id = head.root().unwrap();
        fragment += head;
        let committed =
            goals::status_fragment(goal, "committed", &[head_id], None, point(3.0)).unwrap();
        let committed_id = committed.root().unwrap();
        fragment += committed;
        // The stale writer saw the same head and, later by its clock, kept
        // the goal curious.
        let stale = goals::status_fragment(goal, "curious", &[head_id], None, point(4.0)).unwrap();
        let stale_id = stale.root().unwrap();
        fragment += stale;
        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);
        let hex = fmt_id(goal);

        // Heads come back in event id order, and the label follows it.
        let mut heads = vec![
            (committed_id, "committed".to_owned()),
            (stale_id, "curious".to_owned()),
        ];
        heads.sort();
        let label = format!("{} | {}", heads[0].1, heads[1].1);
        assert_eq!(faculty.reading(&hex).unwrap().heads, heads);
        let state = faculty
            .goal_states()
            .unwrap()
            .into_iter()
            .find(|state| state.goal == goal)
            .unwrap();
        assert_eq!(
            state.statuses,
            heads.iter().map(|(_, word)| word.clone()).collect::<Vec<_>>()
        );

        let board = faculty.list(ListOptions::default()).unwrap();
        assert!(board.contains("== CONCURRENT STATUSES (1) =="), "{board}");
        assert!(board.contains(&format!("- [{hex}] forked goal ({label})\n")), "{board}");
        assert!(!board.contains("== CURIOUS") && !board.contains("== COMMITTED"), "{board}");
        let shown = faculty.show(&hex).unwrap().text;
        assert!(
            shown.contains(&format!(
                "Status: {label} (concurrent; a move from here supersedes every head)\n"
            )),
            "{shown}"
        );
        for lane in ["committed", "curious"] {
            let filtered = faculty
                .list(ListOptions {
                    statuses: &[lane.to_owned()],
                    ..Default::default()
                })
                .unwrap();
            assert!(filtered.contains("forked goal"), "{lane}: {filtered}");
        }
        let filtered = faculty
            .list(ListOptions {
                statuses: &["maintenance".to_owned()],
                ..Default::default()
            })
            .unwrap();
        assert!(!filtered.contains("forked goal"), "{filtered}");
        let active: Vec<Id> = faculty
            .committed_activity()
            .unwrap()
            .into_iter()
            .map(|(goal, _, _)| goal)
            .collect();
        assert_eq!(active, [goal]);

        // One committed head is enough to refuse the way back to curious.
        let error = faculty.move_goal(&hex, "curious", None).unwrap_err();
        assert!(format!("{error:#}").contains("does not go back to curious"), "{error:#}");
        let moved = faculty.move_goal(&hex, "achieved", None).unwrap();
        let event = moved.event;
        let superseded: BTreeSet<Id> = faculty
            .storage()
            .with_view(|facts, _| {
                Ok(find!(older: Id, pattern!(facts, [{ event @ metadata::supersedes: ?older }]))
                    .collect())
            })
            .unwrap();
        assert_eq!(superseded, BTreeSet::from([committed_id, stale_id]));
        assert_eq!(
            faculty.reading(&hex).unwrap().heads,
            [(event, "achieved".to_owned())]
        );
        assert!(faculty.committed_activity().unwrap().is_empty());
    }

    /// A head is retired by a link, never by the clock: an event that names
    /// the head it saw replaces it even when its own clock reads earlier.
    #[test]
    fn a_move_that_saw_the_head_replaces_it_whatever_its_clock_says() {
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "skewed goal", 1.0);
        let head = goals::status_fragment(goal, "curious", &[], None, point(10.0)).unwrap();
        let head_id = head.root().unwrap();
        fragment += head;
        let skewed =
            goals::status_fragment(goal, "committed", &[head_id], None, point(5.0)).unwrap();
        let skewed_id = skewed.root().unwrap();
        fragment += skewed;
        assert_eq!(head_events(fragment.facts(), goal), [skewed_id]);
        let all = crate::schemas::compass::all_status_heads(fragment.facts());
        assert_eq!(all[&goal].len(), 1);
        assert_eq!(all[&goal][0].0, skewed_id);

        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);
        let hex = fmt_id(goal);
        assert_eq!(
            faculty.reading(&hex).unwrap().heads,
            [(skewed_id, "committed".to_owned())]
        );
        let board = faculty.list(ListOptions::default()).unwrap();
        assert!(board.contains("== COMMITTED (1) =="), "{board}");
        assert!(!board.contains("CONCURRENT"), "{board}");
    }

    /// Only a complete status event of the same goal retires a status event:
    /// a note's supersedes, a status event of another goal, and an observer
    /// without a word or without a time all leave the head standing.
    #[test]
    fn only_a_complete_status_event_of_the_same_goal_retires_a_head() {
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "kept goal", 1.0);
        let other = plain_goal(&mut fragment, "other goal", 1.0);
        let head = goals::status_fragment(goal, "committed", &[], None, point(2.0)).unwrap();
        let head_id = head.root().unwrap();
        fragment += head;
        fragment += goals::note_fragment(
            goal,
            "a note naming the status",
            vec![],
            vec![],
            vec![head_id],
            None,
            point(3.0),
        )
        .unwrap()
        .0;
        let elsewhere =
            goals::status_fragment(other, "achieved", &[head_id], None, point(4.0)).unwrap();
        let elsewhere_id = elsewhere.root().unwrap();
        fragment += elsewhere;
        let tags = [KIND_STATUS_ID, crate::schemas::compass::KIND_STATUS_DAG_ID];
        let wordless = genid().id;
        fragment += entity! { ExclusiveId::force_ref(&wordless) @
            metadata::tag*: tags.iter(),
            board::status_of: &goal,
            metadata::created_at: point(5.0),
            metadata::supersedes: &head_id,
        };
        let abandoned = text(&mut fragment, "abandoned");
        let timeless = genid().id;
        fragment += entity! { ExclusiveId::force_ref(&timeless) @
            metadata::tag*: tags.iter(),
            board::status_of: &goal,
            board::status: abandoned,
            metadata::supersedes: &head_id,
        };
        assert_eq!(head_events(fragment.facts(), goal), [head_id]);
        assert_eq!(head_events(fragment.facts(), other), [elsewhere_id]);
        let all = crate::schemas::compass::all_status_heads(fragment.facts());
        let ids = |goal: Id| all[&goal].iter().map(|(event, _, _)| *event).collect::<Vec<_>>();
        assert_eq!(ids(goal), [head_id]);
        assert_eq!(ids(other), [elsewhere_id]);

        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);
        assert_eq!(
            faculty.reading(&fmt_id(goal)).unwrap().heads,
            [(head_id, "committed".to_owned())]
        );
        assert_eq!(
            faculty.reading(&fmt_id(other)).unwrap().heads,
            [(elsewhere_id, "achieved".to_owned())]
        );
        let board = faculty.list(ListOptions::default()).unwrap();
        assert!(board.contains("== COMMITTED (1) =="), "{board}");
        assert!(!board.contains("CONCURRENT"), "{board}");
    }

    /// A state naming two goals was a conflicting identity the old register
    /// refused: both goals are left untouched, and still read normally.
    #[test]
    fn a_legacy_state_naming_two_goals_leaves_both_unlinked() {
        let mut fragment = Fragment::empty();
        let left = plain_goal(&mut fragment, "left", 0.5);
        let right = plain_goal(&mut fragment, "right", 0.5);
        let earlier = goals::legacy_status_fragment(left, "todo", None, point(1.0)).unwrap();
        let earlier_id = earlier.root().unwrap();
        fragment += earlier;
        let shared = goals::legacy_status_fragment(left, "doing", None, point(2.0)).unwrap();
        let shared_id = shared.root().unwrap();
        fragment += shared;
        fragment += entity! { ExclusiveId::force_ref(&shared_id) @ board::status_of: &right };
        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);
        let report = faculty.link_legacy_status().unwrap();
        assert_eq!(report.written, 0, "{report:?}");
        let unorderable: BTreeSet<Id> = report.unorderable.iter().map(|(goal, _)| *goal).collect();
        assert_eq!(unorderable, BTreeSet::from([left, right]), "{report:?}");
        // Both still read: two unlinked heads on the left, one on the right.
        assert_eq!(faculty.reading(&format!("{left:x}")).unwrap().heads.len(), 2);
        let right_heads = faculty.reading(&format!("{right:x}")).unwrap().heads;
        assert_eq!(right_heads, vec![(shared_id, "doing".to_owned())]);
        let _ = earlier_id;
    }

    /// The preview writes nothing at all: on a cold collection with no
    /// stored index it refuses, naming what is not covered, and once the
    /// index is current it reports exactly what applying would write.
    #[test]
    fn the_legacy_preview_writes_nothing() {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("cold.pile");
        let key = directory.path().join("cold.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::new(pile.clone(), Some(key));
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "old", 0.5);
        fragment += goals::legacy_status_fragment(goal, "todo", None, point(1.0)).unwrap();
        fragment += goals::legacy_status_fragment(goal, "doing", None, point(2.0)).unwrap();
        storage
            .with_store(|pile, signer, _runtime| {
                goals::commit_collection(pile, signer, fragment)?;
                Ok(())
            })
            .unwrap();
        // The owner always selects an exact collection; bind the one just
        // written, as a workspace route would.
        let handle = storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                Ok(storage
                    .open_collection_read_as(writer.store(), GOALS_SCOPE_ID, &node, runtime)?
                    .handle())
            })
            .unwrap();
        let storage = storage.with_collections([(GOALS_SCOPE_ID, handle)].into_iter().collect());
        let faculty = Goals::with_storage(storage.clone());
        let size = || std::fs::metadata(&pile).unwrap().len();
        let cold = size();
        let error = faculty.preview_legacy_status_links().unwrap_err();
        assert!(
            error.downcast_ref::<storage::IncompleteAttachedRead>().is_some()
                || format!("{error:#}").contains("index"),
            "{error:#}"
        );
        assert_eq!(size(), cold, "a refused preview wrote to the pile");
        carry_storage(GoalsStorage { storage: &storage });
        let warm = size();
        let preview = faculty.preview_legacy_status_links().unwrap();
        assert_eq!(size(), warm, "a preview wrote to the pile");
        assert_eq!((preview.goals, preview.written, preview.verified), (1, 1, 1));
        let applied = faculty.link_legacy_status().unwrap();
        assert_eq!(applied, preview);
        let after = size();
        let retry = faculty.preview_legacy_status_links().unwrap();
        assert_eq!((retry.written, retry.held), (0, 1));
        assert_eq!(size(), after);
    }

    /// The legacy migration links each goal's pre-DAG status events in the
    /// order the old register used, so the one head it leaves is the old
    /// winner, computed here by triblespace's own register. A retry writes
    /// nothing. DAG events are never linked, so a fork among them stays a
    /// fork, and a goal whose old states cannot be put in that order is
    /// reported and left alone.
    #[test]
    fn legacy_status_links_leave_the_old_register_winner_as_the_only_head() {
        use triblespace::core::collection::lww_register::{derive_element, LwwIndex};
        let legacy = |fragment: &mut Fragment, goal: Id, word: &str, at: f64| -> Id {
            let event = goals::legacy_status_fragment(goal, word, None, point(at)).unwrap();
            let id = event.root().unwrap();
            *fragment += event;
            id
        };
        let dag = |fragment: &mut Fragment, goal: Id, word: &str, seen: &[Id], at: f64| -> Id {
            let event = goals::status_fragment(goal, word, seen, None, point(at)).unwrap();
            let id = event.root().unwrap();
            *fragment += event;
            id
        };
        let mut fragment = Fragment::empty();
        // Three old moves, written here out of order.
        let line = plain_goal(&mut fragment, "line", 0.5);
        let line3 = legacy(&mut fragment, line, "done", 3.0);
        let line1 = legacy(&mut fragment, line, "todo", 1.0);
        let line2 = legacy(&mut fragment, line, "doing", 2.0);
        // Two old moves at the same instant: the register broke the tie by id.
        let tie = plain_goal(&mut fragment, "tie", 0.5);
        let tie_a = legacy(&mut fragment, tie, "doing", 5.0);
        let tie_b = legacy(&mut fragment, tie, "cancelled", 5.0);
        // Two DAG writers after the old moves, each saw the last one.
        let forked = plain_goal(&mut fragment, "forked", 0.5);
        let forked1 = legacy(&mut fragment, forked, "todo", 1.0);
        let forked2 = legacy(&mut fragment, forked, "doing", 2.0);
        let fork_a = dag(&mut fragment, forked, "achieved", &[forked2], 3.0);
        let fork_b = dag(&mut fragment, forked, "abandoned", &[forked2], 4.0);
        // A later DAG writer that saw no head.
        let late = plain_goal(&mut fragment, "late", 0.5);
        let late_legacy = legacy(&mut fragment, late, "todo", 1.0);
        let late_dag = dag(&mut fragment, late, "committed", &[], 2.0);
        // An old link against the old order: A@1 supersedes B@2.
        let against = plain_goal(&mut fragment, "against", 0.5);
        let against_b = legacy(&mut fragment, against, "doing", 2.0);
        let against_a = legacy(&mut fragment, against, "todo", 1.0);
        fragment += entity! { ExclusiveId::force_ref(&against_a) @
            metadata::supersedes: &against_b,
        };
        // An old state with a time and no word.
        let wordless = plain_goal(&mut fragment, "wordless", 0.5);
        legacy(&mut fragment, wordless, "todo", 1.0);
        let bare = genid().id;
        fragment += entity! { ExclusiveId::force_ref(&bare) @
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &wordless,
            metadata::created_at: point(2.0),
        };

        // The old winners, as the register triblespace maintained computes
        // them over these facts: the one state it holds current per goal.
        let element = derive_element(
            &fragment.facts().clone().to_blob(),
            board::status_of.id(),
            metadata::created_at.id(),
        )
        .unwrap();
        let register = LwwIndex::decode(&element).unwrap().query().unwrap();
        let old_winner = |events: &[Id]| -> Id {
            let current: Vec<Id> = events
                .iter()
                .copied()
                .filter(|event| register.contains(*event))
                .collect();
            assert_eq!(current.len(), 1, "{current:x?}");
            current[0]
        };
        let line_winner = old_winner(&[line1, line2, line3]);
        let tie_winner = old_winner(&[tie_a, tie_b]);
        let tie_loser = if tie_winner == tie_a { tie_b } else { tie_a };

        let (directory, storage) = raw_pile(fragment);
        let pile = directory.path().join("open-compass.pile");
        let faculty = Goals::with_storage(storage);
        let heads = |goal: Id| -> BTreeSet<Id> {
            faculty
                .reading(&fmt_id(goal))
                .unwrap()
                .heads
                .into_iter()
                .map(|(event, _)| event)
                .collect()
        };
        // Unlinked, every old state is a head of its own.
        assert_eq!(heads(line), BTreeSet::from([line1, line2, line3]));
        assert_eq!(heads(tie), BTreeSet::from([tie_a, tie_b]));
        let before = supersedes_links(&faculty);

        let report = faculty.link_legacy_status().unwrap();
        assert_eq!(
            (report.goals, report.events, report.verified, report.written, report.held),
            (6, 12, 4, 4, 0),
            "{report:?}"
        );
        let unorderable: BTreeMap<Id, String> = report.unorderable.iter().cloned().collect();
        assert_eq!(
            unorderable.keys().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([against, wordless]),
            "{report:?}"
        );
        assert!(unorderable[&against].contains("disagrees with the old order"), "{report:?}");
        assert!(unorderable[&wordless].contains("with a word"), "{report:?}");

        assert_eq!(heads(line), BTreeSet::from([line_winner]));
        assert_eq!(heads(tie), BTreeSet::from([tie_winner]));
        assert_eq!(heads(forked), BTreeSet::from([fork_a, fork_b]));
        assert_eq!(heads(late), BTreeSet::from([late_legacy, late_dag]));
        assert_eq!(heads(against), BTreeSet::from([against_a]));
        // Exactly the old lines were linked: nothing into or out of a DAG
        // event, and nothing on a goal it could not order.
        let written: BTreeSet<(Id, Id)> =
            supersedes_links(&faculty).difference(&before).copied().collect();
        assert_eq!(
            written,
            BTreeSet::from([
                (line2, line1),
                (line3, line2),
                (tie_winner, tie_loser),
                (forked2, forked1),
            ])
        );

        // A retry finds every link held and writes nothing at all.
        let size = std::fs::metadata(&pile).unwrap().len();
        let again = faculty.link_legacy_status().unwrap();
        assert_eq!(
            (again.verified, again.written, again.held, again.unorderable.len()),
            (4, 0, 4, 2),
            "{again:?}"
        );
        assert_eq!(std::fs::metadata(&pile).unwrap().len(), size);
        assert_eq!(heads(line), BTreeSet::from([line_winner]));
    }

    /// A blocker is a note tagged `blocked`. It marks the goal everywhere it
    /// is read and leaves the lane alone; a superseding note clears it.
    #[test]
    fn a_blocker_note_marks_the_goal_until_a_note_supersedes_it() {
        let (_directory, storage) = raw_pile(Fragment::empty());
        let faculty = Goals::with_storage(storage);
        let goal = fmt_id(faculty.add("waits", AddOptions::default()).unwrap().goal);
        faculty.move_goal(&goal, "committed", None).unwrap();
        let blocker = faculty
            .note(
                &goal,
                "waits on the signing cutover",
                NoteOptions {
                    tags: &["blocked".to_owned()],
                    ..Default::default()
                },
            )
            .unwrap()
            .note;
        let board = faculty.list(ListOptions::default()).unwrap();
        assert!(board.contains("== COMMITTED (1) =="), "{board}");
        assert!(board.contains("waits (1 note) [blocked]"), "{board}");
        let shown = faculty.show(&goal).unwrap().text;
        assert!(shown.contains(&format!("Blocked by: {blocker:x}")), "{shown}");
        for word in ["blocked", "committed"] {
            let filtered = faculty
                .list(ListOptions {
                    statuses: &[word.to_owned()],
                    ..Default::default()
                })
                .unwrap();
            assert!(filtered.contains("waits"), "{word}: {filtered}");
        }
        assert!(faculty
            .priorities(ListOptions::default())
            .unwrap()
            .text
            .contains("waits (committed, blocked)"));

        let blocker_hex = format!("{blocker:x}");
        faculty
            .note(
                &goal,
                "signing landed",
                NoteOptions {
                    supersedes: std::slice::from_ref(&blocker_hex),
                    ..Default::default()
                },
            )
            .unwrap();
        let board = faculty.list(ListOptions::default()).unwrap();
        assert!(!board.contains("[blocked]"), "{board}");
        assert!(!faculty.show(&goal).unwrap().text.contains("Blocked by"));
        let filtered = faculty
            .list(ListOptions {
                statuses: &["blocked".to_owned()],
                ..Default::default()
            })
            .unwrap();
        assert!(!filtered.contains("waits"), "{filtered}");
    }

    /// The idle rule's candidates: committed goals, legacy doing included,
    /// keyed by their last subtree event. A standing blocker keeps its goal
    /// out without hiding a sibling; clearing the last blocker brings it back
    /// with the clearing note as a fresh event.
    #[test]
    fn idle_candidates_follow_commitments_and_their_blockers() {
        let mut fragment = Fragment::empty();
        let legacy = plain_goal(&mut fragment, "old doing", 1.0);
        fragment += goals::legacy_status_fragment(legacy, "doing", None, point(2.0)).unwrap();
        let curious = plain_goal(&mut fragment, "old todo", 1.0);
        fragment += goals::legacy_status_fragment(curious, "todo", None, point(2.0)).unwrap();
        let (_directory, storage) = raw_pile(fragment);
        let faculty = Goals::with_storage(storage);
        let parent = faculty.add("parent", AddOptions::default()).unwrap().goal;
        let parent_hex = fmt_id(parent);
        let child = |title: &str| {
            faculty
                .add(
                    title,
                    AddOptions {
                        status: "committed",
                        parent: Some(&parent_hex),
                        ..Default::default()
                    },
                )
                .unwrap()
                .goal
        };
        let waiting = child("waiting step");
        let moving = child("moving step");
        faculty.move_goal(&parent_hex, "committed", None).unwrap();
        let candidates = || -> BTreeMap<Id, Id> {
            faculty
                .committed_activity()
                .unwrap()
                .into_iter()
                .map(|(goal, _, event)| (goal, event))
                .collect()
        };
        let before = candidates();
        assert_eq!(
            before.keys().copied().collect::<BTreeSet<_>>(),
            BTreeSet::from([legacy, parent, waiting, moving])
        );

        let blocker = faculty
            .note(
                &fmt_id(waiting),
                "waits on review",
                NoteOptions {
                    tags: &["blocked".to_owned()],
                    ..Default::default()
                },
            )
            .unwrap()
            .note;
        let blocked = candidates();
        assert!(!blocked.contains_key(&waiting), "{blocked:?}");
        // The sibling and the parent stay; the parent's subtree saw the note.
        assert_eq!(blocked[&moving], before[&moving]);
        assert_eq!(blocked[&parent], blocker);

        // Time alone changes nothing: the same reading, the same events.
        assert_eq!(candidates(), blocked);

        let cleared = faculty
            .note(
                &fmt_id(waiting),
                "review done",
                NoteOptions {
                    supersedes: &[fmt_id(blocker)],
                    ..Default::default()
                },
            )
            .unwrap()
            .note;
        let after = candidates();
        assert_eq!(after[&waiting], cleared);
        assert_ne!(after[&waiting], before[&waiting]);
        assert_eq!(after[&parent], cleared);
    }

    /// A blocker superseded by a note on an unrelated goal.
    /// The release still counts on the blocked goal, and with two blockers
    /// the goal waits for the last.
    #[test]
    fn a_blocker_released_from_another_goal_restarts_the_clock_and_waits_for_the_last() {
        let (_directory, storage) = raw_pile(Fragment::empty());
        let faculty = Goals::with_storage(storage);
        let add_committed = |title: &str| {
            fmt_id(
                faculty
                    .add(
                        title,
                        AddOptions {
                            status: "committed",
                            ..Default::default()
                        },
                    )
                    .unwrap()
                    .goal,
            )
        };
        let waiting = add_committed("waiting");
        let elsewhere = add_committed("elsewhere");
        let block = |body: &str| {
            faculty
                .note(
                    &waiting,
                    body,
                    NoteOptions {
                        tags: &["blocked".to_owned()],
                        ..Default::default()
                    },
                )
                .unwrap()
                .note
        };
        let first = block("waits on signing");
        let second = block("waits on review");
        let waiting_id = Id::from_hex(&waiting).unwrap();
        let candidates = || -> BTreeMap<Id, Id> {
            faculty
                .committed_activity()
                .unwrap()
                .into_iter()
                .map(|(goal, _, event)| (goal, event))
                .collect()
        };
        assert!(!candidates().contains_key(&waiting_id));

        let release = |of: Id| {
            faculty
                .note(
                    &elsewhere,
                    "released from another goal",
                    NoteOptions {
                        supersedes: &[fmt_id(of)],
                        ..Default::default()
                    },
                )
                .unwrap()
                .note
        };
        let one = release(first);
        // One blocker still stands.
        assert!(!candidates().contains_key(&waiting_id));
        let last = release(second);
        let after = candidates();
        assert_eq!(after[&waiting_id], last, "{after:?}");
        assert_ne!(after[&waiting_id], one);
        assert!(!faculty.list(ListOptions::default()).unwrap().contains("[blocked]"));
    }

    #[test]
    fn a_goal_with_two_titles_and_two_parents_lists_and_shows_both() {
        let mut fragment = Fragment::empty();
        let first_parent = plain_goal(&mut fragment, "first parent", 1.0);
        let second_parent = plain_goal(&mut fragment, "second parent", 2.0);
        let goal = genid().id;
        let (beta, alpha) = (text(&mut fragment, "beta"), text(&mut fragment, "alpha"));
        fragment += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: beta,
            board::parent: &first_parent,
            metadata::created_at: point(3.0),
        };
        fragment += entity! { ExclusiveId::force_ref(&goal) @
            board::title: alpha,
            board::parent: &second_parent,
            metadata::created_at: point(4.0),
        };
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        let board = list(handle, vec![], vec![], false).unwrap();
        assert_eq!(board, list(handle, vec![], vec![], false).unwrap());
        assert!(
            board.contains(&format!("  - [{goal:x}] alpha / beta\n")),
            "{board}"
        );
        assert_eq!(board.matches(&format!("[{goal:x}]")).count(), 1, "{board}");

        let shown = show(handle, format!("{goal:x}")).unwrap().text;
        assert_eq!(shown, show(handle, format!("{goal:x}")).unwrap().text);
        assert!(shown.contains("Title: alpha\nTitle: beta\n"), "{shown}");
        let (low, high) = if first_parent < second_parent {
            (first_parent, second_parent)
        } else {
            (second_parent, first_parent)
        };
        let parent_line = |id: Id| {
            let title = if id == first_parent {
                "first parent"
            } else {
                "second parent"
            };
            format!("Parent: {title} ({id:x})\n")
        };
        assert!(
            shown.contains(&format!("{}{}", parent_line(low), parent_line(high))),
            "{shown}"
        );
        // The earliest creation time is the one shown.
        let (earliest, _): (Epoch, Epoch) = point(3.0).try_from_inline().unwrap();
        assert!(shown.contains(&format!("Created: {earliest}\n")), "{shown}");
    }

    /// A note with two bodies is one note: the board counts it once, and
    /// `show` prints each body as its own reading under the one id.
    #[test]
    fn a_note_with_two_bodies_is_counted_once_and_shows_both() {
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "noted goal", 1.0);
        let note = genid().id;
        let (second, first) = (
            text(&mut fragment, "second body"),
            text(&mut fragment, "first body"),
        );
        fragment += entity! { ExclusiveId::force_ref(&note) @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: second,
            metadata::created_at: point(2.0),
        };
        fragment += entity! { ExclusiveId::force_ref(&note) @ board::note: first };
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        let board = list(handle, vec![], vec![], false).unwrap();
        assert!(board.contains("noted goal (1 note)\n"), "{board}");
        let shown = show(handle, format!("{goal:x}")).unwrap().text;
        let first_at = shown.find("  first body\n").expect("first body shown");
        let second_at = shown.find("  second body\n").expect("second body shown");
        assert!(first_at < second_at, "{shown}");
        assert_eq!(
            shown.matches(&format!("- [{note:x}]")).count(),
            2,
            "{shown}"
        );
    }

    /// A goal whose title has not arrived is still a goal: `show` prints
    /// what is known instead of calling it missing.
    #[test]
    fn a_goal_without_a_title_still_shows() {
        let goal = genid().id;
        let fragment = entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            metadata::created_at: point(1.0),
        };
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };
        let shown = show(handle, format!("{goal:x}")).unwrap().text;
        assert!(
            shown.starts_with(&format!("Goal {goal:x}\nCreated: ")),
            "{shown}"
        );
        assert!(list(handle, vec![], vec![], false)
            .unwrap()
            .contains(&format!("[{goal:x}]")));
    }

    /// Queries are types: a time that does not decode (an inverted interval)
    /// is not one this reader can order by, so the board and `show` skip it
    /// instead of panicking.
    #[test]
    fn times_that_do_not_decode_are_skipped_not_panicked() {
        let mut raw = point(2_000.0).raw;
        raw[16..].copy_from_slice(&point(1_000.0).raw[16..]);
        let inverted = IntervalValue::new(raw);
        let decoded: Result<(i128, i128), _> = inverted.try_from_inline();
        assert!(decoded.is_err());

        let mut fragment = Fragment::empty();
        let other = plain_goal(&mut fragment, "ordinary goal", 1.0);
        let goal = genid().id;
        let title = text(&mut fragment, "inverted goal");
        fragment += entity! { ExclusiveId::force_ref(&goal) @
            metadata::tag: &KIND_GOAL_ID,
            board::title: title,
            metadata::created_at: inverted,
        };
        let body = text(&mut fragment, "inverted note");
        fragment += entity! {
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: body,
            metadata::created_at: inverted,
        };
        let doing = text(&mut fragment, "doing");
        fragment += entity! {
            metadata::tag: &KIND_STATUS_ID,
            board::status_of: &other,
            board::status: doing,
            metadata::created_at: inverted,
        };
        fragment += entity! {
            metadata::tag: &crate::schemas::compass::KIND_PRIORITIZE_ID,
            board::higher: &goal,
            board::lower: &other,
            metadata::created_at: inverted,
        };
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        let board = list(handle, vec![], vec![], false).unwrap();
        assert!(board.contains("inverted goal (1 note)"), "{board}");
        assert!(board.contains("ordinary goal"), "{board}");
        let shown = show(handle, format!("{goal:x}")).unwrap().text;
        assert!(!shown.contains("Created:"), "{shown}");
        assert!(!shown.contains("inverted note"), "{shown}");
        show(handle, format!("{other:x}")).unwrap();
    }

    /// A note or status event may name a goal this view does not hold yet;
    /// it waits, and the board reads the goals it does hold.
    #[test]
    fn events_naming_an_absent_goal_do_not_break_the_board() {
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "present goal", 1.0);
        let absent = genid().id;
        fragment += goals::note_fragment(
            absent,
            "early note",
            vec![],
            vec![],
            vec![],
            None,
            point(2.0),
        )
        .unwrap()
        .0;
        fragment += goals::status_fragment(absent, "committed", &[], None, point(2.0)).unwrap();
        let (bottom, bottom_id) = goals::priority_snapshot_fragment(goal, [], point(2.0));
        fragment += bottom;
        fragment += goals::priority_snapshot_fragment(absent, [bottom_id], point(2.0)).0;
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        assert_eq!(
            list(handle, vec![], vec![], false).unwrap(),
            format!("\n== CURIOUS (1) ==\n- [{goal:x}] present goal\n\n")
        );
        show(handle, format!("{goal:x}")).unwrap();
    }

    /// Superseding names a note, and a note is a note whether or not the goal
    /// it hangs off has arrived here yet.
    #[test]
    fn a_note_whose_goal_is_absent_can_still_be_superseded() {
        let mut fragment = Fragment::empty();
        let goal = plain_goal(&mut fragment, "present goal", 1.0);
        let (early, early_id) = goals::note_fragment(
            genid().id,
            "note on an absent goal",
            vec![],
            vec![],
            vec![],
            None,
            point(2.0),
        )
        .unwrap();
        fragment += early;
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        let added = add_note(
            handle,
            format!("{goal:x}"),
            "supersedes the early note".to_owned(),
            vec![],
            vec![],
            vec![format!("{early_id:x}")],
            None,
        )
        .unwrap();
        let shown = show(handle, format!("{goal:x}")).unwrap().text;
        assert!(shown.contains(&format!("[{:x}]", added.note)), "{shown}");
        assert!(
            shown.contains(&format!("supersedes: {early_id:x}")),
            "{shown}"
        );
    }

    /// The over-set of a priority snapshot, sorted.
    fn over_set<P: TriblePattern>(facts: &P, snapshot: Id) -> BTreeSet<Id> {
        find!(
            lower: Id,
            pattern!(facts, [{ snapshot @ board::over: ?lower }])
        )
        .collect()
    }

    /// A pairwise priority event as Goals wrote them before snapshots.
    fn pairwise(fragment: &mut Fragment, higher: Id, lower: Id, seconds: f64) {
        *fragment += entity! {
            metadata::tag: &crate::schemas::compass::KIND_PRIORITIZE_ID,
            board::higher: &higher,
            board::lower: &lower,
            metadata::created_at: point(seconds),
        };
    }

    /// `prioritize` writes a priority snapshot over the current snapshots of
    /// every goal the higher goal is above, plus the new one; `deprioritize`
    /// writes one without the lower goal. A pairwise event in the pile is
    /// neither read nor carried over, nor retracted.
    #[test]
    fn prioritize_writes_a_snapshot_and_leaves_pairwise_events_unread() {
        let mut fragment = Fragment::empty();
        let a = plain_goal(&mut fragment, "alpha", 1.0);
        let b = plain_goal(&mut fragment, "beta", 2.0);
        let x = plain_goal(&mut fragment, "chi", 3.0);
        pairwise(&mut fragment, a, x, 4.0);
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        let change = prioritize(handle, format!("{a:x}"), format!("{b:x}"), None).unwrap();
        assert!(change.active);
        let second = prioritize(handle, format!("{a:x}"), format!("{x:x}"), None).unwrap();
        handle
            .with_view(|facts, _| {
                assert!(!exists!(pattern!(facts, [{ _?event @
                    metadata::tag: &crate::schemas::compass::KIND_DEPRIORITIZE_ID,
                }])));
                let reading = goals::priority_reading(facts);
                assert_eq!(reading.current[&a], BTreeSet::from([second.event]));
                let mut expected = reading.current[&b].clone();
                expected.extend(reading.current[&x].iter().copied());
                assert_eq!(over_set(facts, second.event), expected);
                assert_eq!(
                    goals::active_priority_edges(facts),
                    BTreeSet::from([(a, b), (a, x)])
                );
                Ok(())
            })
            .unwrap();

        let removed = deprioritize(handle, format!("{a:x}"), format!("{x:x}"), None).unwrap();
        assert!(!removed.active);
        handle
            .with_view(|facts, _| {
                let reading = goals::priority_reading(facts);
                assert_eq!(reading.current[&a], BTreeSet::from([removed.event]));
                assert_eq!(over_set(facts, removed.event), reading.current[&b].clone());
                assert_eq!(
                    goals::active_priority_edges(facts),
                    BTreeSet::from([(a, b)])
                );
                Ok(())
            })
            .unwrap();
        assert!(deprioritize(handle, format!("{a:x}"), format!("{x:x}"), None).is_err());

        let board = board(handle, vec![], vec![], false).unwrap();
        assert!(board.notes.is_empty(), "{:?}", board.notes);
        let alpha = board.text.find("alpha").unwrap();
        assert!(alpha < board.text.find("beta").unwrap(), "{}", board.text);
    }

    /// A board whose only priority data is pairwise events shows no priority
    /// relation: the goals are in recency order, as with no priorities.
    #[test]
    fn a_pairwise_only_board_shows_no_priority_relation() {
        let mut fragment = Fragment::empty();
        let older = plain_goal(&mut fragment, "older", 1.0);
        let newer = plain_goal(&mut fragment, "newer", 2.0);
        pairwise(&mut fragment, older, newer, 3.0);
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };
        assert_eq!(
            board(handle, vec![], vec![], false).unwrap(),
            Board {
                text: format!("\n== CURIOUS (2) ==\n- [{newer:x}] newer\n- [{older:x}] older\n\n"),
                notes: vec![],
            }
        );
        handle
            .with_view(|facts, _| {
                assert!(goals::active_priority_edges(facts).is_empty());
                Ok(())
            })
            .unwrap();
    }

    /// `prioritize B A` while A > B is a flip, not a cycle: B's new snapshot
    /// ranks over A's current one, so A's claim over B's replaced snapshot
    /// lapses and the board reads B > A only.
    #[test]
    fn prioritize_flips_an_existing_order() {
        let mut fragment = Fragment::empty();
        let b = plain_goal(&mut fragment, "beta", 1.0);
        let a = plain_goal(&mut fragment, "alpha", 2.0);
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        prioritize(handle, format!("{a:x}"), format!("{b:x}"), None).unwrap();
        let flipped = prioritize(handle, format!("{b:x}"), format!("{a:x}"), None).unwrap();
        assert_eq!((flipped.higher, flipped.lower), (b, a));
        handle
            .with_view(|facts, _| {
                assert_eq!(
                    goals::active_priority_edges(facts),
                    BTreeSet::from([(b, a)])
                );
                Ok(())
            })
            .unwrap();
        let board = board(handle, vec![], vec![], false).unwrap();
        assert!(board.notes.is_empty(), "{:?}", board.notes);
        assert!(
            board.text.find("beta").unwrap() < board.text.find("alpha").unwrap(),
            "{}",
            board.text
        );
        // Flipping back is a flip too.
        prioritize(handle, format!("{a:x}"), format!("{b:x}"), None).unwrap();
        handle
            .with_view(|facts, _| {
                assert_eq!(
                    goals::active_priority_edges(facts),
                    BTreeSet::from([(a, b)])
                );
                Ok(())
            })
            .unwrap();
    }

    /// A flip lapses only claims over the flipped goal's replaced snapshot
    /// that its new snapshot reaches. A cycle closed through a claim it does
    /// not reach would still be on the board after the write, so the write
    /// is refused; so is ranking a parent over its own child.
    #[test]
    fn a_write_that_would_leave_a_cycle_is_still_refused() {
        let mut fragment = Fragment::empty();
        let a = plain_goal(&mut fragment, "alpha", 1.0);
        let b = plain_goal(&mut fragment, "beta", 2.0);
        let c = plain_goal(&mut fragment, "gamma", 3.0);
        let (b0, b0_id) = goals::priority_snapshot_fragment(b, [], point(4.0));
        let (c0, c0_id) = goals::priority_snapshot_fragment(c, [], point(4.0));
        fragment += b0;
        fragment += c0;
        // A over C's first snapshot; C, re-prioritised later, over B.
        fragment += goals::priority_snapshot_fragment(a, [c0_id], point(5.0)).0;
        fragment += goals::priority_snapshot_fragment(c, [b0_id], point(6.0)).0;
        let (child_record, child) =
            goals::goal_fragment("child", vec![], Some(a), point(7.0)).unwrap();
        fragment += child_record;
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };
        handle
            .with_view(|facts, _| {
                assert_eq!(
                    goals::active_priority_edges(facts),
                    BTreeSet::from([(a, c), (c, b)])
                );
                Ok(())
            })
            .unwrap();

        let refused = prioritize(handle, format!("{b:x}"), format!("{a:x}"), None).unwrap_err();
        assert!(
            format!("{refused:#}").contains("priority cycle"),
            "{refused:#}"
        );
        let refused = prioritize(handle, format!("{a:x}"), format!("{child:x}"), None).unwrap_err();
        assert!(
            format!("{refused:#}").contains("children are implicitly prioritized"),
            "{refused:#}"
        );
    }

    /// Concurrent mutual rankings reach the board as a cycle: it is listed,
    /// the same on every read, with a note beside it, never refused.
    #[test]
    fn a_priority_cycle_on_the_board_is_listed_and_noted() {
        let mut fragment = Fragment::empty();
        let a = plain_goal(&mut fragment, "alpha", 1.0);
        let b = plain_goal(&mut fragment, "beta", 2.0);
        let (a0, a0_id) = goals::priority_snapshot_fragment(a, [], point(3.0));
        let (b0, b0_id) = goals::priority_snapshot_fragment(b, [], point(3.0));
        fragment += a0;
        fragment += b0;
        fragment += goals::priority_snapshot_fragment(a, [b0_id], point(4.0)).0;
        fragment += goals::priority_snapshot_fragment(b, [a0_id], point(4.0)).0;
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };

        let first = board(handle, vec![], vec![], false).unwrap();
        assert_eq!(first, board(handle, vec![], vec![], false).unwrap());
        assert!(first.text.contains("alpha") && first.text.contains("beta"));
        assert_eq!(first.notes.len(), 1, "{:?}", first.notes);
        assert!(
            first.notes[0].contains("priority cycle"),
            "{:?}",
            first.notes
        );
        let priorities = Goals::with_storage(storage)
            .priorities(ListOptions::default())
            .unwrap();
        assert_eq!(priorities.notes, first.notes);
        assert!(priorities.text.contains(&format!("[{a:x}] alpha")));
        assert!(priorities.text.contains(&format!("[{b:x}] beta")));
        assert!(priorities
            .text
            .contains(&format!("[{a:x}] alpha > [{b:x}] beta (explicit)")));
        assert!(priorities
            .text
            .contains(&format!("[{b:x}] beta > [{a:x}] alpha (explicit)")));
    }

    #[test]
    fn priority_authorship_annotates_every_new_snapshot_without_changing_identity() {
        let higher = genid().id;
        let lower = genid().id;
        let actor = genid().id;
        let plan = || PriorityPlan {
            over: BTreeMap::from([(lower, BTreeSet::new())]),
        };
        let (plain, plain_id) = author_priority(plan(), higher, point(1.0), None);
        let (authored, authored_id) = author_priority(plan(), higher, point(1.0), Some(actor));
        assert_eq!(plain_id, authored_id);
        let plain_reading = goals::priority_reading(plain.facts());
        assert_eq!(plain_reading, goals::priority_reading(authored.facts()));
        for snapshots in plain_reading.current.values() {
            for &snapshot in snapshots {
                assert!(exists!(
                    pattern!(authored.facts(), [{ snapshot @ board::by: &actor }])
                ));
            }
        }
        assert!(!exists!(
            pattern!(plain.facts(), [{ _?snapshot @ board::by: _?actor }])
        ));
    }

    /// Where no priorities are involved the board is exactly what it was,
    /// and carries no note.
    #[test]
    fn a_board_without_priorities_is_unchanged_and_unnoted() {
        let mut fragment = Fragment::empty();
        let first = plain_goal(&mut fragment, "first", 1.0);
        let second = plain_goal(&mut fragment, "second", 2.0);
        let (_directory, storage) = raw_pile(fragment);
        let handle = GoalsStorage { storage: &storage };
        assert_eq!(
            board(handle, vec![], vec![], false).unwrap(),
            Board {
                text: format!("\n== CURIOUS (2) ==\n- [{second:x}] second\n- [{first:x}] first\n\n"),
                notes: vec![],
            }
        );
    }

    /// A Goals pile whose collection holds `resident`, then one more
    /// foundation put there by `plant` through the raw pile.
    fn goals_with_residual(
        plant: impl FnOnce(
            &mut triblespace::core::repo::pile::Pile,
            triblespace::core::collection::Collection<SimpleArchive>,
            &SigningKey,
        ) -> Result<Inline<inlineencodings::Handle<SimpleArchive>>>,
    ) -> (
        tempfile::TempDir,
        Storage,
        Id,
        Inline<inlineencodings::Handle<SimpleArchive>>,
    ) {
        let mut fragment = Fragment::empty();
        let resident = plain_goal(&mut fragment, "resident goal", 1.0);
        let (directory, storage) = raw_pile(fragment);
        let planted = storage
            .with_pile(|pile, signer| {
                let source = open_configured(pile, GOALS_SCOPE_ID, signer.verifying_key())?;
                plant(pile, source, signer)
            })
            .unwrap();
        (directory, storage, resident, planted)
    }

    /// 26 November 2026: one foundation stranded on another host and every
    /// Goals command refused. Appends now go on, the board and a goal are
    /// shown from what is here with a note naming what is not, and only an
    /// answer absence would invalidate (activity, a priority snapshot that
    /// replaces the one it saw) still refuses.
    #[test]
    fn goals_go_on_while_a_foundation_is_away() {
        let (_directory, storage, resident, away) = goals_with_residual(|pile, source, signer| {
            let mut fragment = Fragment::empty();
            plain_goal(&mut fragment, "away goal", 2.0);
            crate::storage::residual_fixture::strand(pile, source, signer, fragment)
        });
        let away_hex = hex::encode(away.raw);
        let named = |notes: &[String]| notes.iter().any(|note| note.contains(&away_hex));
        let goals = Goals::with_storage(storage);
        let resident_hex = format!("{resident:x}");

        // (a) Appends are stored; those that resolved a goal say what their
        // read could not load. A goal without a parent reads no Goals facts.
        let added = goals.add("added meanwhile", AddOptions::default()).unwrap();
        assert!(added.notes.is_empty(), "{:?}", added.notes);
        let child = goals
            .add(
                "child meanwhile",
                AddOptions {
                    parent: Some(&resident_hex),
                    ..AddOptions::default()
                },
            )
            .unwrap();
        assert!(named(&child.notes), "{:?}", child.notes);
        let moved = goals.move_goal(&resident_hex, "committed", None).unwrap();
        assert!(named(&moved.notes), "{:?}", moved.notes);
        let noted = goals
            .note(&resident_hex, "still writable", NoteOptions::default())
            .unwrap();
        assert!(named(&noted.notes), "{:?}", noted.notes);
        let tagged = goals.tag(&resident_hex, &["outage".to_owned()]).unwrap();
        assert!(named(&tagged.notes), "{:?}", tagged.notes);

        // (b) The board shows what is here, and says what is not.
        let board = goals.board(ListOptions::default()).unwrap();
        for title in ["resident goal", "added meanwhile", "child meanwhile"] {
            assert!(board.text.contains(title), "{}", board.text);
        }
        assert!(!board.text.contains("away goal"), "{}", board.text);
        assert!(named(&board.notes), "{:?}", board.notes);
        let mut parts = Vec::new();
        super::super::render::board(
            &board,
            &mut crate::out::Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
        assert!(parts.iter().any(|part| matches!(
            part,
            crate::out::Part::Note { text } if text.contains(&away_hex)
        )));
        let shown = goals.show(&resident_hex).unwrap();
        assert!(shown.text.contains("resident goal"), "{}", shown.text);
        assert!(named(&shown.notes), "{:?}", shown.notes);
        let priorities = goals.priorities(ListOptions::default()).unwrap();
        assert!(named(&priorities.notes), "{:?}", priorities.notes);
        // A goal not found may be the one away, and the error says so. (A
        // full id resolves without a lookup, so ask by a prefix.)
        let error = goals.show("fffffff").unwrap_err();
        assert!(format!("{error:#}").contains(&away_hex), "{error:#}");

        // Absence still refuses where it would change the answer.
        let error = goals.committed_activity().unwrap_err();
        assert!(
            error
                .downcast_ref::<storage::IncompleteAttachedRead>()
                .is_some(),
            "{error:#}"
        );
        let error = goals
            .prioritize(&resident_hex, &format!("{:x}", added.goal), None)
            .unwrap_err();
        assert!(
            error
                .downcast_ref::<storage::IncompleteAttachedRead>()
                .is_some(),
            "{error:#}"
        );
    }

    /// Pending raw input and malformed selected cover remain distinct.
    #[test]
    fn goals_name_raw_pending_but_reject_malformed_selected_attachments() {
        let (_directory, storage, resident, _) =
            goals_with_residual(crate::storage::residual_fixture::malformed);
        let goals = Goals::with_storage(storage.clone());
        assert!(!goals
            .board(ListOptions::default())
            .unwrap()
            .notes
            .is_empty());
        crate::storage::residual_fixture::malformed_attachment_in(&storage, GOALS_SCOPE_ID);
        let error = goals.board(ListOptions::default()).unwrap_err();
        assert!(
            error
                .downcast_ref::<storage::IncompleteAttachedRead>()
                .is_none(),
            "a fault is not a gap: {error:#}"
        );
        assert!(goals.show(&format!("{resident:x}")).is_err());
    }
}
