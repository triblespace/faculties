//! Hosted and guest Goals tools share the picker in [`super::read`].
//! The caller owns the skipped pairs and tie-break seed.

pub use super::read::{choose_pair, pair_key, playable_goals, priority_pair, priority_pair_skips};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::goals::{goal_fragment, priority_snapshot_fragment};
    use hifitime::Epoch;
    use std::collections::{BTreeSet, HashSet};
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

    #[test]
    fn recheck_excludes_a_goal_until_superseded() {
        let mut fragment = Fragment::empty();
        let alpha = goal(&mut fragment, "Maybe stale goal", None);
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
        assert_eq!(crate::goals::recheck_goals(fragment.facts()), BTreeSet::from([alpha]));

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
        fragment += reply_frag;
        assert!(crate::goals::recheck_goals(fragment.facts()).is_empty());
    }
}
