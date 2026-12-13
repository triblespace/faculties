//! A pairwise priority game over open goals.
//!
//! The widget shows two open goals (status `todo`, `doing` or `blocked`) and
//! asks which matters more. An answer is handed to the host as a
//! `higher > lower` request; the host performs it as an ordinary Goals
//! priority write (`Goals::prioritize`), with its own storage and identity.
//! "Can't compare" records nothing. "Unclear" says the reader cannot tell
//! what one goal does, so cannot judge it: the host writes an attributed
//! note tagged `unclear` (`Goals::mark_unclear`), which ranks
//! nothing and moves no status, and the game moves on. A goal stays out of
//! the game while an unclear note on it is unanswered
//! ([`crate::goals::unclear_goals`]); a note that supersedes it, the
//! explanation, brings it back. Clicking or keyboard-activating either goal
//! chooses it; its "details" button opens its status, parents and notes inside
//! the card without voting, read from the same view. The widget reads only the immutable
//! [`DatasetView`] it is given and keeps session-local UI state: the pairs
//! already offered, the current pair, the goals whose details are open, and
//! a small seeded generator.
//!
//! Pairs are chosen by [`choose_pair`]: two open goals with no priority path
//! between them (explicit priorities plus the child-before-parent rule),
//! preferring two in the same priority layer, then goals that take part in
//! no explicit priority yet, with a uniform random choice among the best.

use std::collections::{BTreeSet, HashMap, HashSet};

use triblespace::core::id::Id;
use triblespace::core::inline::encodings::hash::Handle;
use triblespace::core::inline::Inline;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::BlobStoreGet;
use triblespace::macros::{find, pattern};
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::View;
use GORBIE::prelude::CardCtx;

use crate::goals::operations::goal_reading_in;
use crate::schemas::compass::{board, latest_status_event, KIND_GOAL_ID, KIND_NOTE_ID};
use crate::widgets::storage::{DatasetRevision, DatasetView};

type TextHandle = Inline<Handle<UTF8String>>;

/// Statuses a goal can be played in.
const OPEN_STATUSES: [&str; 3] = ["todo", "doing", "blocked"];

/// One answer the game hands to its host as a write.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GameWrite {
    /// Rank `higher` over `lower`.
    Prioritize { higher: Id, lower: Id },
    /// The reader cannot tell what this goal does; ask for an explanation.
    Unclear(Id),
    /// The goal may no longer apply; flag it for review without closing or ranking it.
    Recheck(Id),
}

/// What the reader did with the pair on screen.
enum Answer {
    Write(GameWrite),
    Skip,
}

/// Session-local state of the priority game.
pub struct PriorityGame {
    rng: u64,
    revision: Option<DatasetRevision>,
    /// Open goals of the observed revision, recomputed only when it changes.
    open: BTreeSet<Id>,
    /// The pair on screen, in display order.
    pair: Option<(Id, Id)>,
    /// Pairs answered, refused or skipped this session, smaller id first.
    seen: HashSet<(Id, Id)>,
    /// Goals of the current pair whose details are open.
    details: BTreeSet<Id>,
    message: Option<String>,
}

impl Default for PriorityGame {
    fn default() -> Self {
        let seed = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos() as u64)
            .unwrap_or(0x5EED);
        Self::with_seed(seed)
    }
}

impl PriorityGame {
    /// A game whose pair choices replay exactly for the same seed and data.
    pub fn with_seed(seed: u64) -> Self {
        Self {
            rng: seed,
            revision: None,
            open: BTreeSet::new(),
            pair: None,
            seen: HashSet::new(),
            details: BTreeSet::new(),
            message: None,
        }
    }

    /// Render the game. `write` hands one answer to the host; `Err` is a
    /// refused write and is shown before the next pair.
    pub fn render(
        &mut self,
        ctx: &mut CardCtx<'_>,
        dataset: DatasetView<'_>,
        mut write: impl FnMut(GameWrite) -> Result<(), String>,
    ) {
        if self.revision != Some(dataset.revision) {
            self.revision = Some(dataset.revision);
            self.open = playable_goals(dataset);
            let open = &self.open;
            let still_open = self.pair.is_some_and(|(a, b)| {
                open.contains(&a)
                    && open.contains(&b)
                    && !comparable(&crate::goals::goal_priority_edges(dataset.facts), a, b)
            });
            if !still_open {
                self.pair = None;
            }
        }
        if self.pair.is_none() {
            self.next_pair(dataset);
        }

        let mut answer: Option<Answer> = None;
        ctx.section("Priority game", |ctx| {
            let ui = ctx.ui_mut();
            if let Some(message) = self.message.as_ref() {
                ui.label(egui::RichText::new(message).small().monospace());
            }
            let Some((left, right)) = self.pair else {
                ui.label("No two open goals left to compare.");
                return;
            };
            ui.label(egui::RichText::new("Which matters more?").strong());
            let parent_id = ui.id();
            let details = &mut self.details;
            ui.columns(2, |columns| {
                for (column, (goal, other)) in
                    columns.iter_mut().zip([(left, right), (right, left)])
                {
                    let open = details.contains(&goal);
                    if goal_card(column, dataset, goal, parent_id, open) {
                        answer = Some(Answer::Write(GameWrite::Prioritize {
                            higher: goal,
                            lower: other,
                        }));
                    }
                    column.horizontal(|ui| {
                        let details_label = if open { "hide details" } else { "details" };
                        if ui
                            .button(details_label)
                            .on_hover_text(if open {
                                "Hide status, parents and notes without voting."
                            } else {
                                "Show status, parents and notes without voting."
                            })
                            .clicked()
                            && !details.remove(&goal)
                        {
                            details.insert(goal);
                        }
                        if ui
                            .button("unclear")
                            .on_hover_text(
                                "I can't tell what this goal does. Records no ranking; \
                                 asks for an explanation in a note.",
                            )
                            .clicked()
                        {
                            answer = Some(Answer::Write(GameWrite::Unclear(goal)));
                        }
                        if ui
                            .button("recheck")
                            .on_hover_text(
                                "This goal may no longer apply. Records no ranking and does \
                                 not close it; flags it for review in a note.",
                            )
                            .clicked()
                        {
                            answer = Some(Answer::Write(GameWrite::Recheck(goal)));
                        }
                    });
                }
            });
            if ui.button("can't compare").clicked() {
                answer = Some(Answer::Skip);
            }
        });

        let Some(answer) = answer else {
            return;
        };
        let (left, right) = self.pair.take().expect("answered pair is on screen");
        self.seen.insert(pair_key(left, right));
        self.message = Some(match answer {
            Answer::Skip => "Skipped.".to_owned(),
            Answer::Write(answer) => match (write(answer), answer) {
                (Err(error), _) => format!("Not recorded: {error}"),
                (Ok(()), GameWrite::Prioritize { higher, lower }) => {
                    format!("{} over {}", title(dataset, higher), title(dataset, lower))
                }
                // A host may only queue the write; the next observed
                // revision decides whether the goal leaves the game.
                (Ok(()), GameWrite::Unclear(goal)) => {
                    format!("Unclear sent: {}", title(dataset, goal))
                }
                (Ok(()), GameWrite::Recheck(goal)) => {
                    format!("Recheck sent: {}", title(dataset, goal))
                }
            },
        });
        self.next_pair(dataset);
    }

    fn next_pair(&mut self, dataset: DatasetView<'_>) {
        self.details.clear();
        self.pair = choose_pair(dataset.facts, &self.open, &self.seen, &mut self.rng);
    }
}

/// Open goals that are not waiting for an explanation or recheck review.
fn playable_goals(dataset: DatasetView<'_>) -> BTreeSet<Id> {
    let unclear = crate::goals::unclear_goals(dataset.facts);
    let recheck = crate::goals::recheck_goals(dataset.facts);
    let mut open = open_goals(dataset);
    open.retain(|goal| !unclear.contains(goal) && !recheck.contains(goal));
    open
}

/// Goals whose current status, read like the board reads it, is open. A goal
/// without a status event is `todo`.
fn open_goals(dataset: DatasetView<'_>) -> BTreeSet<Id> {
    let Some(register) = dataset.lww_register(board::status_of.id(), metadata::created_at.id())
    else {
        return BTreeSet::new();
    };
    find!(
        goal: Id,
        pattern!(dataset.facts, [{ ?goal @
            metadata::tag: &KIND_GOAL_ID,
            board::title: _?title,
        }])
    )
    .filter(
        |&goal| match latest_status_event(dataset.facts, register, goal) {
            None => true,
            Some((_, status, _)) => dataset
                .reader
                .get::<View<str>, UTF8String>(status)
                .is_ok_and(|status| OPEN_STATUSES.contains(&status.as_ref())),
        },
    )
    .collect()
}

fn pair_key(a: Id, b: Id) -> (Id, Id) {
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
fn reachable(edges: &BTreeSet<(Id, Id)>, starts: &BTreeSet<Id>) -> HashMap<Id, HashSet<Id>> {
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

/// Whether a priority path joins `a` and `b` in either direction.
fn comparable(edges: &BTreeSet<(Id, Id)>, a: Id, b: Id) -> bool {
    let pair = BTreeSet::from([a, b]);
    let reach = reachable(edges, &pair);
    reach[&a].contains(&b) || reach[&b].contains(&a)
}

/// Choose the next pair of open goals to compare, or `None` when every pair
/// is already ordered or was offered this session.
///
/// Candidates are pairs with no priority path between them under
/// [`crate::goals::goal_priority_edges`]. Among them, a pair in one
/// priority layer ranks first, then the number of its goals that take part in
/// no explicit priority; ties are broken uniformly by `rng`, which also picks
/// the display order.
pub fn choose_pair<P: TriblePattern>(
    facts: &P,
    open: &BTreeSet<Id>,
    seen: &HashSet<(Id, Id)>,
    rng: &mut u64,
) -> Option<(Id, Id)> {
    let edges = crate::goals::goal_priority_edges(facts);
    let ranked: HashSet<Id> = crate::goals::active_priority_edges(facts)
        .into_iter()
        .flat_map(|(higher, lower)| [higher, lower])
        .collect();
    let layers = crate::goals::priority_ranks(open.iter().copied(), &edges);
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

fn text(dataset: DatasetView<'_>, handle: TextHandle) -> Option<String> {
    dataset
        .reader
        .get::<View<str>, UTF8String>(handle)
        .ok()
        .map(|text| text.as_ref().to_owned())
}

fn title(dataset: DatasetView<'_>, goal: Id) -> String {
    find!(
        handle: TextHandle,
        pattern!(dataset.facts, [{ goal @
            metadata::tag: &KIND_GOAL_ID,
            board::title: ?handle,
        }])
    )
    .filter_map(|handle| text(dataset, handle))
    .max()
    .unwrap_or_else(|| format!("{goal:x}"))
}

fn goal_choice_id(parent: egui::Id, goal: Id) -> egui::Id {
    parent.with(("priority_goal_choice", goal))
}

fn goal_card(
    ui: &mut egui::Ui,
    dataset: DatasetView<'_>,
    goal: Id,
    parent_id: egui::Id,
    open: bool,
) -> bool {
    let facts = dataset.facts;
    let status = dataset
        .lww_register(board::status_of.id(), metadata::created_at.id())
        .and_then(|register| latest_status_event(facts, register, goal))
        .and_then(|(_, status, _)| text(dataset, status))
        .unwrap_or_else(|| "todo".to_owned());
    let mut tags: Vec<String> = find!(
        tag: TextHandle,
        pattern!(facts, [{ goal @
            metadata::tag: &KIND_GOAL_ID,
            board::tag: ?tag,
        }])
    )
    .filter_map(|tag| text(dataset, tag))
    .collect();
    tags.sort();
    tags.dedup();
    let note = find!(
        (note: TextHandle, at: (i128, i128)),
        pattern!(facts, [{ _?event @
            metadata::tag: &KIND_NOTE_ID,
            board::task: &goal,
            board::note: ?note,
            metadata::created_at: ?at,
        }])
    )
    .max_by_key(|(note, at)| (at.0, note.raw))
    .and_then(|(note, _)| text(dataset, note))
    .and_then(|note| {
        note.lines()
            .find(|line| !line.trim().is_empty())
            .map(str::to_owned)
    });

    let mut prepared = egui::Frame::group(ui.style()).begin(ui);
    {
        let ui = &mut prepared.content_ui;
        ui.set_width(ui.available_width());
        ui.style_mut().interaction.selectable_labels = false;
        ui.label(egui::RichText::new(title(dataset, goal)).strong());
        ui.label(
            egui::RichText::new(format!("{status} · {}", &format!("{goal:x}")[..8]))
                .small()
                .monospace(),
        );
        if !tags.is_empty() {
            ui.label(egui::RichText::new(tags.join(" ")).small());
        }
        if open {
            goal_details(ui, dataset, goal);
        } else if let Some(note) = note {
            ui.label(egui::RichText::new(note).small().italics());
        }
    }
    let rect = prepared.allocate_space(ui).rect;
    let response = ui
        .interact(rect, goal_choice_id(parent_id, goal), egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .on_hover_text("Choose this goal");
    if response.hovered() || response.has_focus() {
        let visuals = ui.style().interact(&response);
        prepared.frame.fill = visuals.weak_bg_fill;
        prepared.frame.stroke = visuals.bg_stroke;
    }
    prepared.paint(ui);
    response.clicked()
}

/// The goal's full id, parent chain and current notes, newest first: the
/// reading `goals show` prints, from the view the game already holds.
fn goal_details(ui: &mut egui::Ui, dataset: DatasetView<'_>, goal: Id) {
    ui.separator();
    ui.label(egui::RichText::new(format!("{goal:x}")).small().monospace());
    let Some(register) = dataset.lww_register(board::status_of.id(), metadata::created_at.id())
    else {
        ui.label(egui::RichText::new("Details are unavailable in this view.").small());
        return;
    };
    let reading = match goal_reading_in(dataset.reader, dataset.facts, register, goal) {
        Ok(reading) => reading,
        Err(error) => {
            ui.label(egui::RichText::new(format!("Details unreadable: {error:#}")).small());
            return;
        }
    };
    for (parent, parent_title) in &reading.ancestors {
        ui.label(
            egui::RichText::new(format!(
                "under {parent_title} · {}",
                &format!("{parent:x}")[..8]
            ))
            .small(),
        );
    }
    if reading.notes.is_empty() {
        ui.label(egui::RichText::new("No notes yet.").small().italics());
    }
    for note in reading.notes.iter().rev() {
        ui.label(egui::RichText::new(&note.at).small().monospace().weak());
        ui.add(
            egui::Label::new(egui::RichText::new(&note.text).small())
                .wrap_mode(egui::TextWrapMode::Wrap),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::{goal_fragment, priority_snapshot_fragment};
    use hifitime::Epoch;
    use triblespace::prelude::*;

    fn point(seconds: f64) -> Inline<inlineencodings::NsTAIInterval> {
        crate::clock::point(Epoch::from_unix_seconds(seconds)).unwrap()
    }

    fn goal(fragment: &mut Fragment, title: &str, parent: Option<Id>) -> Id {
        let (goal, id) = goal_fragment(title, vec![], parent, point(1.0)).unwrap();
        *fragment += goal;
        id
    }

    /// `higher` ranks over a fresh bottom snapshot of `lower`.
    fn rank(fragment: &mut Fragment, higher: Id, lower: Id) {
        let (bottom, snapshot) = priority_snapshot_fragment(lower, [], point(2.0));
        *fragment += bottom;
        let (over, _) = priority_snapshot_fragment(higher, [snapshot], point(3.0));
        *fragment += over;
    }

    #[test]
    fn ordered_pairs_are_never_offered() {
        let mut fragment = Fragment::empty();
        let a = goal(&mut fragment, "a", None);
        let b = goal(&mut fragment, "b", None);
        let c = goal(&mut fragment, "c", None);
        rank(&mut fragment, a, b);
        // Only (a, c) and (b, c) are unordered.
        let open = BTreeSet::from([a, b, c]);
        let facts = fragment.facts();
        for seed in 0..64 {
            let pair = choose_pair(facts, &open, &HashSet::new(), &mut { seed }).unwrap();
            assert_ne!(pair_key(pair.0, pair.1), pair_key(a, b), "seed {seed}");
        }
    }

    #[test]
    fn unranked_goals_in_one_layer_are_preferred() {
        let mut fragment = Fragment::empty();
        let a = goal(&mut fragment, "a", None);
        let b = goal(&mut fragment, "b", None);
        let c = goal(&mut fragment, "c", None);
        let d = goal(&mut fragment, "d", None);
        rank(&mut fragment, a, b);
        let open = BTreeSet::from([a, b, c, d]);
        let facts = fragment.facts();
        // c and d are both unranked and share a's top layer.
        for seed in 0..64 {
            let pair = choose_pair(facts, &open, &HashSet::new(), &mut { seed }).unwrap();
            assert_eq!(pair_key(pair.0, pair.1), pair_key(c, d), "seed {seed}");
        }
    }

    #[test]
    fn skipped_pairs_and_parent_chains_are_excluded() {
        let mut fragment = Fragment::empty();
        let parent = goal(&mut fragment, "parent", None);
        let child = goal(&mut fragment, "child", Some(parent));
        let other = goal(&mut fragment, "other", None);
        let open = BTreeSet::from([parent, child, other]);
        let facts = fragment.facts();
        let mut seen = HashSet::new();
        let mut rng = 7;
        let mut offered = Vec::new();
        while let Some((a, b)) = choose_pair(facts, &open, &seen, &mut rng) {
            assert!(seen.insert(pair_key(a, b)), "offered twice");
            offered.push(pair_key(a, b));
        }
        offered.sort();
        let mut expected = vec![pair_key(parent, other), pair_key(child, other)];
        expected.sort();
        assert_eq!(offered, expected);
    }

    #[test]
    fn the_same_seed_replays_the_same_choice() {
        let mut fragment = Fragment::empty();
        let open: BTreeSet<Id> = (0..6)
            .map(|index| goal(&mut fragment, &format!("g{index}"), None))
            .collect();
        let facts = fragment.facts();
        let first = choose_pair(facts, &open, &HashSet::new(), &mut 42);
        assert_eq!(first, choose_pair(facts, &open, &HashSet::new(), &mut 42));
    }

    fn observed_two_goals() -> (
        tempfile::NamedTempFile,
        triblespace::core::repo::pile::Pile,
        crate::widgets::storage::WorkspaceObservation,
        Id,
        Id,
    ) {
        use ed25519_dalek::SigningKey;
        use triblespace::core::collection::{
            AdmissionPolicy, Collection, CollectionPolicy, CollectionStoreExt,
        };
        use triblespace::core::repo::pile::Pile;

        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[19; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let policy = CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open);
        let collection = pile.collection("goals", policy).unwrap();

        let mut fragment = Fragment::empty();
        let alpha = goal(&mut fragment, "Alpha priority target", None);
        let beta = goal(&mut fragment, "Beta priority target", None);
        let note_frag = crate::goals::note_fragment(
            alpha,
            "Alpha detail body text",
            vec![],
            vec![],
            vec![],
            None,
            point(2.0),
        )
        .unwrap()
        .0;
        fragment += note_frag;
        pile.commit(collection, &signer, fragment).unwrap();
        pollster::block_on(crate::storage::ensure_downstream(
            &mut pile, collection, &signer,
        ))
        .unwrap();
        let routes: crate::storage::CollectionRoutes = [(
            crate::schemas::compass::DEFAULT_SCOPE_ID,
            collection.handle(),
        )]
        .into_iter()
        .collect();
        let observed = pollster::block_on(crate::widgets::storage::WorkspaceObservation::observe(
            &mut pile, &signer, &routes,
        ))
        .unwrap();
        (file, pile, observed, alpha, beta)
    }

    fn collect_texts(shapes: &[egui::epaint::ClippedShape]) -> Vec<(String, egui::Rect)> {
        fn walk(shape: &egui::Shape, out: &mut Vec<(String, egui::Rect)>) {
            match shape {
                egui::Shape::Text(text) => {
                    let rect = egui::Rect::from_min_size(text.pos, text.galley.size());
                    out.push((text.galley.text().to_owned(), rect));
                }
                egui::Shape::Vec(children) => {
                    for child in children {
                        walk(child, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for cs in shapes {
            walk(&cs.shape, &mut out);
        }
        out
    }

    fn run_game_frame(
        ctx: &egui::Context,
        notebook: &mut GORBIE::Notebook,
        now: &mut f64,
        events: Vec<egui::Event>,
    ) -> egui::FullOutput {
        *now += 0.25;
        ctx.run_ui(
            egui::RawInput {
                time: Some(*now),
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1000.0, 900.0),
                )),
                events,
                ..Default::default()
            },
            |ui| notebook.show(ui, None),
        )
    }

    fn click_pos(
        ctx: &egui::Context,
        notebook: &mut GORBIE::Notebook,
        now: &mut f64,
        pos: egui::Pos2,
    ) -> egui::FullOutput {
        let _ = run_game_frame(
            ctx,
            notebook,
            now,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        let _ = run_game_frame(
            ctx,
            notebook,
            now,
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: egui::Modifiers::NONE,
                },
            ],
        );
        run_game_frame(ctx, notebook, now, vec![egui::Event::PointerMoved(pos)])
    }

    fn press_key(
        ctx: &egui::Context,
        notebook: &mut GORBIE::Notebook,
        now: &mut f64,
        key: egui::Key,
    ) -> egui::FullOutput {
        let _ = run_game_frame(
            ctx,
            notebook,
            now,
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        let _ = run_game_frame(
            ctx,
            notebook,
            now,
            vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: false,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        run_game_frame(ctx, notebook, now, vec![])
    }

    fn setup_game_notebook(
        observed: std::sync::Arc<crate::widgets::storage::WorkspaceObservation>,
        seed: u64,
    ) -> (
        egui::Context,
        GORBIE::Notebook,
        std::sync::Arc<std::sync::Mutex<Vec<GameWrite>>>,
        std::sync::Arc<std::sync::Mutex<Option<(Id, Id)>>>,
        std::sync::Arc<std::sync::Mutex<Option<egui::Id>>>,
    ) {
        let ctx = egui::Context::default();
        ctx.style_mut(|style| style.animation_time = 0.0);
        let writes = std::sync::Arc::new(std::sync::Mutex::new(Vec::<GameWrite>::new()));
        let pair_slot = std::sync::Arc::new(std::sync::Mutex::new(None::<(Id, Id)>));
        let card_ui_id = std::sync::Arc::new(std::sync::Mutex::new(None::<egui::Id>));
        let w = writes.clone();
        let p = pair_slot.clone();
        let u = card_ui_id.clone();
        let notebook = GORBIE::NotebookConfig::new("priority-game-ui-test")
            .without_editor()
            .embedded(&ctx, move |nb| {
                let obs = observed.clone();
                let w = w.clone();
                let p = p.clone();
                let u = u.clone();
                nb.state(
                    "priority-game",
                    move || PriorityGame::with_seed(seed),
                    move |ctx, game| {
                        ctx.set_default_section_open(true);
                        let view = obs
                            .loaded_context()
                            .dataset(crate::widgets::SourceKey::Goals)
                            .unwrap();
                        game.render(ctx, view, |write| {
                            w.lock().unwrap().push(write);
                            Ok(())
                        });
                        *p.lock().unwrap() = game.pair;
                        *u.lock().unwrap() = Some(ctx.ui_mut().id());
                    },
                );
            });
        (ctx, notebook, writes, pair_slot, card_ui_id)
    }

    #[test]
    fn clicking_either_goal_card_records_priority_and_removes_this_one_buttons() {
        let (_file, pile, observed, alpha, beta) = observed_two_goals();
        let observed = std::sync::Arc::new(observed);

        // 1. Clicking left goal card records Prioritize { higher: left, lower: right },
        //    no "this one" button exists, and "details" toggles without voting.
        {
            let (ctx, mut nb, writes, pair_slot, _) = setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let out = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (left, right) = pair_slot.lock().unwrap().expect("pair offered");
            assert_eq!(BTreeSet::from([left, right]), BTreeSet::from([alpha, beta]));

            let texts = collect_texts(&out.shapes);
            assert!(
                !texts
                    .iter()
                    .any(|(t, _)| t.trim().eq_ignore_ascii_case("this one")),
                "\"this one\" buttons must be removed; saw texts: {texts:?}"
            );

            // Toggle details without voting.
            let details_rect = texts
                .iter()
                .find(|(t, _)| t.trim().eq_ignore_ascii_case("details"))
                .expect("details button must be present")
                .1;
            let out_details = click_pos(&ctx, &mut nb, &mut now, details_rect.center());
            assert!(
                writes.lock().unwrap().is_empty(),
                "opening details must not record a vote"
            );
            let detail_texts = collect_texts(&out_details.shapes);
            let left_hex = format!("{left:x}");
            assert!(
                detail_texts.iter().any(|(t, _)| t.contains(&left_hex)),
                "opening details must show the goal's full id"
            );

            // Hide details without voting.
            let hide_rect = detail_texts
                .iter()
                .find(|(t, _)| t.trim().eq_ignore_ascii_case("hide details"))
                .expect("hide details button must appear while open")
                .1;
            let out_hidden = click_pos(&ctx, &mut nb, &mut now, hide_rect.center());
            assert!(
                writes.lock().unwrap().is_empty(),
                "hiding details must not record a vote"
            );

            // Click the left goal title directly to choose it.
            let left_title = if left == alpha {
                "Alpha priority target"
            } else {
                "Beta priority target"
            };
            let hidden_texts = collect_texts(&out_hidden.shapes);
            let left_rect = hidden_texts
                .iter()
                .find(|(t, _)| t.contains(left_title))
                .expect("left goal title must be rendered")
                .1;
            let _ = click_pos(&ctx, &mut nb, &mut now, left_rect.center());
            assert_eq!(
                *writes.lock().unwrap(),
                vec![GameWrite::Prioritize {
                    higher: left,
                    lower: right,
                }],
                "clicking the left goal card must prioritize left over right"
            );
        }

        // 2. Clicking the right goal card records Prioritize { higher: right, lower: left }.
        {
            let (ctx, mut nb, writes, pair_slot, _) = setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let out = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (left, right) = pair_slot.lock().unwrap().expect("pair offered");
            let right_title = if right == alpha {
                "Alpha priority target"
            } else {
                "Beta priority target"
            };
            let right_rect = collect_texts(&out.shapes)
                .into_iter()
                .find(|(t, _)| t.contains(right_title))
                .expect("right goal title must be rendered")
                .1;
            let _ = click_pos(&ctx, &mut nb, &mut now, right_rect.center());
            assert_eq!(
                *writes.lock().unwrap(),
                vec![GameWrite::Prioritize {
                    higher: right,
                    lower: left,
                }],
                "clicking the right goal card must prioritize right over left"
            );
        }

        drop(observed);
        pile.close().unwrap();
    }

    #[test]
    fn keyboard_activating_either_goal_card_records_priority_and_unclear_skip_still_work() {
        let (_file, pile, observed, _alpha, _beta) = observed_two_goals();
        let observed = std::sync::Arc::new(observed);

        // 1. Focus left goal card via Tab and activate with Enter.
        {
            let (ctx, mut nb, writes, pair_slot, card_ui_id) =
                setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (left, right) = pair_slot.lock().unwrap().expect("pair offered");
            let parent_id = card_ui_id.lock().unwrap().expect("card ui id");
            let mut reached = false;
            for _ in 0..16 {
                let _ = press_key(&ctx, &mut nb, &mut now, egui::Key::Tab);
                if ctx.memory(|m| m.focused()) == Some(goal_choice_id(parent_id, left)) {
                    reached = true;
                    break;
                }
            }
            assert!(reached, "Tab navigation must reach the left goal card");
            let _ = press_key(&ctx, &mut nb, &mut now, egui::Key::Enter);
            assert_eq!(
                *writes.lock().unwrap(),
                vec![GameWrite::Prioritize {
                    higher: left,
                    lower: right,
                }],
                "pressing Enter on focused left goal card must prioritize left over right"
            );
        }

        // 2. Focus right goal card via Tab and activate with Space.
        {
            let (ctx, mut nb, writes, pair_slot, card_ui_id) =
                setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (left, right) = pair_slot.lock().unwrap().expect("pair offered");
            let parent_id = card_ui_id.lock().unwrap().expect("card ui id");
            let mut reached = false;
            for _ in 0..20 {
                let _ = press_key(&ctx, &mut nb, &mut now, egui::Key::Tab);
                if ctx.memory(|m| m.focused()) == Some(goal_choice_id(parent_id, right)) {
                    reached = true;
                    break;
                }
            }
            assert!(reached, "Tab navigation must reach the right goal card");
            let _ = press_key(&ctx, &mut nb, &mut now, egui::Key::Space);
            assert_eq!(
                *writes.lock().unwrap(),
                vec![GameWrite::Prioritize {
                    higher: right,
                    lower: left,
                }],
                "pressing Space on focused right goal card must prioritize right over left"
            );
        }

        // 3. Clicking "unclear" records Unclear without prioritizing, and "can't compare" skips.
        {
            let (ctx, mut nb, writes, pair_slot, _) = setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let out = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (left, _) = pair_slot.lock().unwrap().expect("pair offered");
            let unclear_rect = collect_texts(&out.shapes)
                .into_iter()
                .find(|(t, _)| t.trim().eq_ignore_ascii_case("unclear"))
                .expect("unclear button must be present")
                .1;
            let _ = click_pos(&ctx, &mut nb, &mut now, unclear_rect.center());
            assert_eq!(*writes.lock().unwrap(), vec![GameWrite::Unclear(left)]);
        }
        {
            let (ctx, mut nb, writes, pair_slot, _) = setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let out = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            assert!(pair_slot.lock().unwrap().is_some());
            let skip_rect = collect_texts(&out.shapes)
                .into_iter()
                .find(|(t, _)| t.trim().eq_ignore_ascii_case("can't compare"))
                .expect("can't compare button must be present")
                .1;
            let _ = click_pos(&ctx, &mut nb, &mut now, skip_rect.center());
            assert!(writes.lock().unwrap().is_empty());
            assert!(pair_slot.lock().unwrap().is_none());
        }

        drop(observed);
        pile.close().unwrap();
    }

    #[test]
    fn recheck_button_is_shown_for_both_goals_and_never_casts_a_priority_vote() {
        let (_file, pile, observed, _alpha, _beta) = observed_two_goals();
        let observed = std::sync::Arc::new(observed);

        // 1. Clicking left goal's Recheck button emits only GameWrite::Recheck(left).
        {
            let (ctx, mut nb, writes, pair_slot, _) = setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let out = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (left, _right) = pair_slot.lock().unwrap().expect("pair offered");

            let mut recheck_rects: Vec<egui::Rect> = collect_texts(&out.shapes)
                .into_iter()
                .filter(|(t, _)| t.trim().eq_ignore_ascii_case("recheck"))
                .map(|(_, rect)| rect)
                .collect();
            recheck_rects.sort_by(|a, b| a.min.x.total_cmp(&b.min.x));
            assert_eq!(
                recheck_rects.len(),
                2,
                "both goals in the comparison pair must show a Recheck button"
            );

            let _ = click_pos(&ctx, &mut nb, &mut now, recheck_rects[0].center());
            assert_eq!(
                *writes.lock().unwrap(),
                vec![GameWrite::Recheck(left)],
                "clicking left Recheck must emit only GameWrite::Recheck(left)"
            );
        }

        // 2. Clicking right goal's Recheck button emits only GameWrite::Recheck(right).
        {
            let (ctx, mut nb, writes, pair_slot, _) = setup_game_notebook(observed.clone(), 7);
            let mut now = 0.0;
            let _ = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let out = run_game_frame(&ctx, &mut nb, &mut now, vec![]);
            let (_left, right) = pair_slot.lock().unwrap().expect("pair offered");

            let mut recheck_rects: Vec<egui::Rect> = collect_texts(&out.shapes)
                .into_iter()
                .filter(|(t, _)| t.trim().eq_ignore_ascii_case("recheck"))
                .map(|(_, rect)| rect)
                .collect();
            recheck_rects.sort_by(|a, b| a.min.x.total_cmp(&b.min.x));
            assert_eq!(recheck_rects.len(), 2);

            let _ = click_pos(&ctx, &mut nb, &mut now, recheck_rects[1].center());
            assert_eq!(
                *writes.lock().unwrap(),
                vec![GameWrite::Recheck(right)],
                "clicking right Recheck must emit only GameWrite::Recheck(right)"
            );
        }

        drop(observed);
        pile.close().unwrap();
    }

    #[test]
    fn recheck_tagged_goal_leaves_playable_goals_until_superseded() {
        use ed25519_dalek::SigningKey;
        use triblespace::core::collection::{
            AdmissionPolicy, CollectionPolicy, CollectionStoreExt,
        };
        use triblespace::core::repo::pile::Pile;

        let file = tempfile::NamedTempFile::new().unwrap();
        let signer = SigningKey::from_bytes(&[23; 32]);
        let mut pile = Pile::open_as(file.path(), signer.verifying_key()).unwrap();
        let policy = CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open);
        let collection = pile.collection("goals", policy).unwrap();

        let mut fragment = Fragment::empty();
        let alpha = goal(&mut fragment, "Maybe stale goal", None);
        let beta = goal(&mut fragment, "Active goal", None);
        let (recheck_frag, recheck_note) = crate::goals::note_fragment(
            alpha,
            "Recheck: this goal may no longer apply.",
            vec!["recheck".to_owned()],
            vec![],
            vec![],
            None,
            point(2.0),
        )
        .unwrap();
        fragment += recheck_frag;
        pile.commit(collection, &signer, fragment).unwrap();
        pollster::block_on(crate::storage::ensure_downstream(
            &mut pile, collection, &signer,
        ))
        .unwrap();
        let routes: crate::storage::CollectionRoutes = [(
            crate::schemas::compass::DEFAULT_SCOPE_ID,
            collection.handle(),
        )]
        .into_iter()
        .collect();

        {
            let observed = pollster::block_on(
                crate::widgets::storage::WorkspaceObservation::observe(&mut pile, &signer, &routes),
            )
            .unwrap();
            let view = observed
                .loaded_context()
                .dataset(crate::widgets::storage::SourceKey::Goals)
                .unwrap();
            assert_eq!(
                playable_goals(view),
                BTreeSet::from([beta]),
                "a goal with an unanswered recheck note must stay out of the game"
            );
        }

        let (reply_frag, _) = crate::goals::note_fragment(
            alpha,
            "Confirmed still relevant.",
            vec![],
            vec![],
            vec![recheck_note],
            None,
            point(3.0),
        )
        .unwrap();
        pile.commit(collection, &signer, reply_frag).unwrap();
        pollster::block_on(crate::storage::ensure_downstream(
            &mut pile, collection, &signer,
        ))
        .unwrap();

        {
            let observed = pollster::block_on(
                crate::widgets::storage::WorkspaceObservation::observe(&mut pile, &signer, &routes),
            )
            .unwrap();
            let view = observed
                .loaded_context()
                .dataset(crate::widgets::storage::SourceKey::Goals)
                .unwrap();
            assert_eq!(
                playable_goals(view),
                BTreeSet::from([alpha, beta]),
                "superseding the recheck note must return the goal to the game"
            );
        }

        pile.close().unwrap();
    }
}
