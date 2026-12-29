//! Priority game shared by the viewer and hosted Goals tools.
//! The caller owns the session (seen pairs and tie-break seed).

use std::collections::{BTreeSet, HashMap, HashSet};
use triblespace::core::collection::lww_register::LwwQuery;
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::prelude::*;

use crate::schemas::compass::{KIND_GOAL_ID, board, latest_status_event, text_handle};

/// Exclude goals awaiting explanation or review. Compare status handles as
/// the board does, without loading every goal's status text or title.
pub fn playable_goals<P: TriblePattern>(facts: &P, register: &LwwQuery) -> BTreeSet<Id> {
    let unclear = super::unclear_goals(facts);
    let recheck = super::recheck_goals(facts);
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

pub(crate) fn pair_key(a: Id, b: Id) -> (Id, Id) {
    if a <= b { (a, b) } else { (b, a) }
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
#[cfg(feature = "widgets")]
pub(crate) fn comparable(edges: &BTreeSet<(Id, Id)>, a: Id, b: Id) -> bool {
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
