//! Where a zooid's own history ends, so its next local run can continue it.
//!
//! A native runtime annotates each context it lives with the zooid's name
//! (`context::zooid`) and each occurrence with the context it was observed in
//! (`context::in_context`). A zooid's continuation is read from those alone:
//! its contexts, the nodes observed in each, the one node of each that no
//! other node of that context follows, and of those the newest, the one no
//! later context of the same zooid continues or descends from. A context
//! continues a tail either as a whole (`context::continues`, a zooid picked
//! up by another process) or through its opening node (`node::continues`, a
//! replacement window in the same process).
//!
//! Nothing is guessed. A context with no node, a context with two tails, or
//! two contexts whose tails neither continue nor descend from each other
//! refuses, naming them: a resume from the wrong one would wake the zooid
//! into someone else's moment, or into an older one of its own.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};
use triblespace::core::query::intersectionconstraint::and;
use triblespace::core::query::sortedsliceconstraint::SortedSlice;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

use crate::schemas::archive_v3::{context, node, occurrence, witness};

/// The archived node the zooid `name`'s history ends at, or `None` when no
/// context names it.
pub fn zooid_tail<P: TriblePattern>(facts: &P, name: &str) -> Result<Option<Id>> {
    zooid_tail_past(facts, name, &[])
}

/// [`zooid_tail`] for a zooid whose next contexts began where `ended` say,
/// oldest first: each is the tail its predecessor's history had when a next
/// context started ([`crate::schemas::spawn::spawn::predecessor_end`], read
/// by Spawn). A next context starts fresh, so its own history does not descend
/// from that end; the end is behind it all the same, and not a second tail.
/// Only when the newest context has archived nothing is its predecessor's end,
/// the latest recorded, still where the history ends.
pub fn zooid_tail_past<P: TriblePattern>(
    facts: &P,
    name: &str,
    ended: &[Id],
) -> Result<Option<Id>> {
    let handle: Inline<triblespace::prelude::inlineencodings::Handle<UTF8String>> =
        name.to_owned().to_blob().get_handle();
    let contexts = sorted_ids(find!(
        context: Id,
        pattern!(facts, [{ ?context @ context::zooid: handle }])
    ));
    if contexts.is_empty() {
        return Ok(None);
    }

    // Resumed native contexts re-present the same content-addressed witnesses
    // and nodes across every restart. Batch each hop once across all contexts
    // so shared witnesses and nodes are probed once instead of once per restart,
    // while still checking every context individually for emptiness or forks.
    let ctx_slice = SortedSlice::new_unchecked(&contexts);
    let ctx_occs: Vec<(Id, Id)> = find!(
        (ctx: Id, occ: Id),
        and!(
            ctx_slice.has(ctx),
            pattern!(facts, [{ ?occ @ context::in_context: ?ctx }])
        )
    )
    .collect();
    let all_occs = sorted_ids(ctx_occs.iter().map(|&(_, occ)| occ));
    let occ_wits: Vec<(Id, Id)> = if all_occs.is_empty() {
        Vec::new()
    } else {
        let occ_slice = SortedSlice::new_unchecked(&all_occs);
        find!(
            (occ: Id, wit: Id),
            and!(
                occ_slice.has(occ),
                pattern!(facts, [{ ?occ @ occurrence::of: ?wit }])
            )
        )
        .collect()
    };
    let all_wits = sorted_ids(occ_wits.iter().map(|&(_, wit)| wit));
    let wit_nodes: Vec<(Id, Id)> = if all_wits.is_empty() {
        Vec::new()
    } else {
        let wit_slice = SortedSlice::new_unchecked(&all_wits);
        find!(
            (wit: Id, node: Id),
            and!(
                wit_slice.has(wit),
                pattern!(facts, [{ ?wit @ witness::projects_to: ?node }])
            )
        )
        .collect()
    };
    let all_nodes = sorted_ids(wit_nodes.iter().map(|&(_, node)| node));
    let (node_cont, node_prev): (Vec<(Id, Id)>, Vec<(Id, Id)>) = if all_nodes.is_empty() {
        (Vec::new(), Vec::new())
    } else {
        let node_slice = SortedSlice::new_unchecked(&all_nodes);
        let cont = find!(
            (later: Id, tail: Id),
            and!(
                node_slice.has(later),
                pattern!(facts, [{ ?later @ node::continues: ?tail }])
            )
        )
        .collect();
        let prev = find!(
            (later: Id, earlier: Id),
            and!(
                node_slice.has(later),
                pattern!(facts, [{ ?later @ node::previous: ?earlier }])
            )
        )
        .collect();
        (cont, prev)
    };

    // Ephemeral scratch adjacency maps for this one lookup.
    let mut ctx_to_occs: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for (ctx, occ) in ctx_occs {
        ctx_to_occs.entry(ctx).or_default().push(occ);
    }
    let mut occ_to_wits: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for (occ, wit) in occ_wits {
        occ_to_wits.entry(occ).or_default().push(wit);
    }
    let mut wit_to_nodes: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for (wit, node) in wit_nodes {
        wit_to_nodes.entry(wit).or_default().push(node);
    }
    let mut node_to_prev: BTreeMap<Id, Vec<Id>> = BTreeMap::new();
    for (later, earlier) in node_prev {
        node_to_prev.entry(later).or_default().push(earlier);
    }

    // Each context's one tail, and the tails its nodes say they continue (a
    // replacement window's opening node carries `node::continues`).
    let mut tails: BTreeMap<Id, Id> = BTreeMap::new();
    let mut continued: BTreeSet<Id> = node_cont.into_iter().map(|(_, tail)| tail).collect();
    let mut empty = Vec::new();
    let mut forked = Vec::new();
    for &ctx in &contexts {
        let mut held = BTreeSet::new();
        if let Some(occs) = ctx_to_occs.get(&ctx) {
            for occ in occs {
                if let Some(wits) = occ_to_wits.get(occ) {
                    for wit in wits {
                        if let Some(nodes) = wit_to_nodes.get(wit) {
                            held.extend(nodes.iter().copied());
                        }
                    }
                }
            }
        }
        if held.is_empty() {
            empty.push(ctx);
            continue;
        }
        // A successor outside this context must not hide its tail.
        let mut followed = BTreeSet::new();
        for &later in &held {
            if let Some(earliers) = node_to_prev.get(&later) {
                followed.extend(earliers.iter().copied());
            }
        }
        let ends: Vec<_> = held
            .into_iter()
            .filter(|id| !followed.contains(id))
            .collect();
        match ends.as_slice() {
            [tail] => {
                tails.insert(ctx, *tail);
            }
            _ => forked.push(format!("context {ctx:x} ends at {}", hexes(&ends))),
        }
    }
    if !empty.is_empty() {
        bail!(
            "zooid {name}: context(s) {} name it but hold no archived node",
            hexes(&empty)
        );
    }
    if !forked.is_empty() {
        bail!("zooid {name}: {}", forked.join("; "));
    }

    // A context is behind when another of the zooid's contexts continues its
    // tail (a resumed process: `context::continues`; a replacement window:
    // `node::continues` on its opening node), or ends at a node descending
    // from it. Contexts that share a tail are one history.
    let distinct: BTreeSet<Id> = tails.values().copied().collect();
    // A resumed context whose content-addressed opening re-presents the exact
    // chain ending at `tail` before its first new turn has not moved past
    // `tail` yet; its own `context::continues` must not hide `tail`.
    for (ctx, tail) in find!(
        (ctx: Id, tail: Id),
        and!(
            ctx_slice.has(ctx),
            pattern!(facts, [{ ?ctx @ context::continues: ?tail }])
        )
    ) {
        if tails.get(&ctx).copied() != Some(tail) {
            continued.insert(tail);
        }
    }
    let newest: Vec<Id> = distinct
        .iter()
        .copied()
        .filter(|&tail| !continued.contains(&tail) && !has_later_tail(facts, tail, &distinct))
        .collect();
    // A tail a later context began after is behind, unless nothing of that
    // context is archived yet: then the latest such end is where it stands.
    let live: Vec<Id> = newest
        .iter()
        .copied()
        .filter(|tail| !ended.contains(tail))
        .collect();
    let newest = if live.is_empty() {
        ended
            .iter()
            .rev()
            .find(|tail| newest.contains(tail))
            .map(|tail| vec![*tail])
            .unwrap_or(newest)
    } else {
        live
    };
    match newest.as_slice() {
        [tail] => Ok(Some(*tail)),
        [] => bail!(
            "zooid {name}: every tail ({}) is continued by another of its contexts; \
             its history has no end",
            hexes(&distinct.into_iter().collect::<Vec<_>>())
        ),
        _ => {
            let by_tail: Vec<String> = newest
                .iter()
                .map(|tail| {
                    let ctxs: Vec<Id> = tails
                        .iter()
                        .filter(|(_, t)| *t == tail)
                        .map(|(ctx, _)| *ctx)
                        .collect();
                    format!("{tail:x} (context {})", hexes(&ctxs))
                })
                .collect();
            bail!(
                "zooid {name}: its history diverges into tails {}; none continues the others",
                by_tail.join(", ")
            )
        }
    }
}

fn sorted_ids(values: impl Iterator<Item = Id>) -> Vec<Id> {
    let mut ids: Vec<_> = values.collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// A tip is behind iff a different tip can be reached by following
/// `previous` in reverse. A fresh tip usually has no successors at all.
/// Intermediate nodes need not belong to one of the named contexts.
fn has_later_tail<P: TriblePattern>(facts: &P, tail: Id, tails: &BTreeSet<Id>) -> bool {
    if tails.len() < 2 {
        return false;
    }
    let mut seen = BTreeSet::from([tail]);
    let mut frontier = vec![tail];
    while let Some(earlier) = frontier.pop() {
        for later in find!(later: Id, pattern!(facts, [{ ?later @ node::previous: earlier }])) {
            if seen.insert(later) {
                if tails.contains(&later) {
                    return true;
                }
                frontier.push(later);
            }
        }
    }
    false
}

fn hexes(ids: &[Id]) -> String {
    ids.iter()
        .map(|id| format!("{id:x}"))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use triblespace::core::id::ExclusiveId;
    use triblespace::macros::id_hex;

    const SOURCE: Id = id_hex!("0E6F3C2B8D7A41C59F0B2E7D6A5C4B31");

    /// A scratch archive: chains of nodes, each observed once in a context.
    #[derive(Default)]
    pub(crate) struct Archive {
        pub(crate) facts: Fragment,
        count: usize,
    }

    impl Archive {
        /// One more observation of an existing `node` in `ctx`, as a context
        /// that re-presents the same moment converges on the same node and
        /// occurrence.
        pub(crate) fn observe(&mut self, node: Id, ctx: Id) {
            let witness = crate::archive_v3::witness(SOURCE, node).unwrap();
            let witness_id = witness.root().unwrap();
            let occurrence = crate::archive_v3::occurrence(witness_id, Default::default()).unwrap();
            let occurrence_id = occurrence.root().unwrap();
            self.facts += entity! { ExclusiveId::force_ref(&occurrence_id) @
            context::in_context: ctx };
        }

        /// A node after `previous`, observed in `ctx`.
        pub(crate) fn node(&mut self, previous: Option<Id>, ctx: Id) -> Id {
            self.count += 1;
            let node = crate::archive_v3::node(
                previous,
                crate::archive_v3::sense(&format!("moment {}", self.count)),
            )
            .unwrap();
            let node_id = node.root().unwrap();
            let witness = crate::archive_v3::witness(SOURCE, node_id).unwrap();
            let witness_id = witness.root().unwrap();
            let occurrence = crate::archive_v3::occurrence(witness_id, Default::default()).unwrap();
            let occurrence_id = occurrence.root().unwrap();
            self.facts += node;
            self.facts += witness;
            self.facts += occurrence;
            self.facts += entity! { ExclusiveId::force_ref(&occurrence_id) @
            context::in_context: ctx };
            node_id
        }

        /// `len` nodes in a row from `previous`; the last one.
        pub(crate) fn chain(&mut self, previous: Option<Id>, ctx: Id, len: usize) -> Id {
            (0..len)
                .fold(previous, |tail, _| Some(self.node(tail, ctx)))
                .unwrap()
        }

        pub(crate) fn named(&mut self, ctx: Id, name: &str) {
            let handle = self.facts.put::<UTF8String, _>(name.to_owned());
            self.facts += entity! { ExclusiveId::force_ref(&ctx) @ context::zooid: handle };
        }

        pub(crate) fn continues(&mut self, ctx: Id, tail: Id) {
            self.facts += entity! { ExclusiveId::force_ref(&ctx) @ context::continues: tail };
        }

        pub(crate) fn tail(&self, name: &str) -> Result<Option<Id>> {
            zooid_tail(&TribleSet::from(self.facts.clone()), name)
        }
    }

    pub(crate) fn ctx() -> Id {
        *triblespace::core::id::fucid()
    }

    #[test]
    fn a_zooid_continues_its_newest_tail_and_never_another_zooids() {
        let mut archive = Archive::default();
        // A lives twice: its second context continues the first's tail with
        // a fresh chain, as a resumed Drive epoch does.
        let (a1, a2) = (ctx(), ctx());
        archive.named(a1, "zooid-a");
        let first = archive.chain(None, a1, 3);
        archive.named(a2, "zooid-a");
        archive.continues(a2, first);
        let second = archive.chain(None, a2, 4);
        // B lives once, later, and its chain is longer.
        let b = ctx();
        archive.named(b, "zooid-b");
        let b_tail = archive.chain(None, b, 6);
        // A context nobody named.
        let anonymous = ctx();
        archive.chain(None, anonymous, 2);

        assert_eq!(archive.tail("zooid-a").unwrap(), Some(second));
        assert_eq!(archive.tail("zooid-b").unwrap(), Some(b_tail));
        assert_eq!(archive.tail("zooid-unknown").unwrap(), None);
        // A name is matched exactly, not by prefix.
        assert_eq!(archive.tail("zooid").unwrap(), None);
    }

    #[test]
    fn a_tail_that_descends_from_another_contexts_is_the_newer_one() {
        // Two contexts that share a prefix of nodes (a re-presented system
        // body converges on the same nodes) and the later one goes further.
        let mut archive = Archive::default();
        let (early, late) = (ctx(), ctx());
        archive.named(early, "zooid-a");
        archive.named(late, "zooid-a");
        let root = archive.node(None, early);
        let shared = archive.node(Some(root), early);
        archive.observe(root, late);
        archive.observe(shared, late);
        let tail = archive.chain(Some(shared), late, 2);
        assert_eq!(archive.tail("zooid-a").unwrap(), Some(tail));
    }

    #[test]
    fn a_replacement_window_continues_through_its_opening_node() {
        // In one process a window is replaced: the new context opens at a
        // fresh root whose node::continues names the old tail.
        let mut archive = Archive::default();
        let (old, new) = (ctx(), ctx());
        archive.named(old, "zooid-a");
        let before = archive.chain(None, old, 3);
        archive.named(new, "zooid-a");
        let opens = archive.node(None, new);
        archive.facts += crate::archive_v3::annotate_node(
            opens,
            &crate::archive_v3::NodeAnnotations {
                continues: vec![before],
                ..Default::default()
            },
        );
        let after = archive.chain(Some(opens), new, 2);
        assert_eq!(archive.tail("zooid-a").unwrap(), Some(after));
    }

    #[test]
    fn a_next_contexts_fresh_history_continues_past_its_predecessors_end() {
        let facts = |archive: &Archive| TribleSet::from(archive.facts.clone());
        let mut archive = Archive::default();
        let (one, two, three) = (ctx(), ctx(), ctx());
        archive.named(one, "zooid-a");
        let first = archive.chain(None, one, 3);
        // The second context began after `first`, and has archived nothing yet:
        // its predecessor's end is still where the history stands.
        assert_eq!(
            zooid_tail_past(&facts(&archive), "zooid-a", &[first]).unwrap(),
            Some(first)
        );
        // It lives a fresh history, unrelated to the first's.
        archive.named(two, "zooid-a");
        let second = archive.chain(None, two, 2);
        assert!(
            archive.tail("zooid-a").is_err(),
            "without the end, two tails"
        );
        assert_eq!(
            zooid_tail_past(&facts(&archive), "zooid-a", &[first]).unwrap(),
            Some(second)
        );
        // A third context after the second: nothing archived, then its own.
        assert_eq!(
            zooid_tail_past(&facts(&archive), "zooid-a", &[first, second]).unwrap(),
            Some(second)
        );
        archive.named(three, "zooid-a");
        let third = archive.chain(None, three, 2);
        assert_eq!(
            zooid_tail_past(&facts(&archive), "zooid-a", &[first, second]).unwrap(),
            Some(third)
        );
        // A real fork inside the newest context still refuses, naming both.
        let stray = ctx();
        archive.named(stray, "zooid-a");
        let fork = archive.chain(None, stray, 1);
        let error = format!(
            "{:#}",
            zooid_tail_past(&facts(&archive), "zooid-a", &[first, second]).unwrap_err()
        );
        assert!(error.contains("diverges"), "{error}");
        assert!(error.contains(&format!("{third:x}")) && error.contains(&format!("{fork:x}")));
        assert!(!error.contains(&format!("{first:x}")), "{error}");
    }

    #[test]
    fn only_a_path_to_another_named_tail_hides_a_tail() {
        let mut archive = Archive::default();
        let (one, other, two) = (ctx(), ctx(), ctx());
        archive.named(one, "a");
        archive.named(other, "b");
        let first = archive.chain(None, one, 2);
        let middle = archive.chain(Some(first), other, 2);
        // An unrelated successor does not change the answer.
        assert_eq!(archive.tail("a").unwrap(), Some(first));
        archive.named(two, "a");
        let last = archive.node(Some(middle), two);
        assert_eq!(archive.tail("a").unwrap(), Some(last));
        assert_eq!(archive.tail("b").unwrap(), Some(middle));
    }

    #[test]
    fn unrelated_successors_and_cycles_do_not_hide_a_divergence() {
        let mut archive = Archive::default();
        let (one, other, two) = (ctx(), ctx(), ctx());
        archive.named(one, "a");
        archive.named(two, "a");
        let first = archive.node(None, one);
        let second = archive.node(None, two);
        let outside = archive.node(Some(first), other);
        // A cycle outside the two contexts leads back to the same candidate.
        // Only reaching a different candidate could disqualify it.
        archive.facts += entity! { ExclusiveId::force_ref(&first) @ node::previous: outside };
        let err = archive.tail("a").unwrap_err().to_string();
        assert!(err.contains("diverges"), "{err}");
        assert!(err.contains(&format!("{first:x}")) && err.contains(&format!("{second:x}")));
    }

    #[test]
    fn continuation_follows_all_paths_across_overlapping_segments() {
        use triblespace::core::blob::encodings::succinctarchive::SuccinctArchive;
        let mut archive = Archive::default();
        let context = ctx();
        archive.named(context, "a");
        let (o, w1, w2, left, right) = (ctx(), ctx(), ctx(), ctx(), ctx());
        let segment = |f: Fragment| SuccinctArchive::from(&TribleSet::from(f));
        let membership =
            segment(entity! { ExclusiveId::force_ref(&o) @ context::in_context: context });
        let links = segment(
            entity! { ExclusiveId::force_ref(&o) @ occurrence::of: w1, occurrence::of: w2 },
        );
        let first = segment(entity! { ExclusiveId::force_ref(&w1) @ witness::projects_to: left });
        let same = segment(entity! { ExclusiveId::force_ref(&w2) @ witness::projects_to: left });
        let facts = crate::storage::FactArchive::new(vec![
            segment(archive.facts),
            membership,
            links,
            first.clone(),
            first,
            same,
        ]);
        assert_eq!(zooid_tail(&facts, "a").unwrap(), Some(left));
        let fork = segment(entity! { ExclusiveId::force_ref(&w2) @ witness::projects_to: right });
        let error = zooid_tail(&facts.with_segments([fork]), "a")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains(&format!("{left:x}")) && error.contains(&format!("{right:x}")),
            "{error}"
        );
    }

    #[test]
    fn divergent_tails_refuse_naming_both() {
        let mut archive = Archive::default();
        let (one, two) = (ctx(), ctx());
        archive.named(one, "zooid-a");
        archive.named(two, "zooid-a");
        let left = archive.chain(None, one, 2);
        let right = archive.chain(None, two, 2);
        let error = format!("{:#}", archive.tail("zooid-a").unwrap_err());
        assert!(error.contains("diverges"), "{error}");
        assert!(error.contains(&format!("{left:x}")), "{error}");
        assert!(error.contains(&format!("{right:x}")), "{error}");
    }

    #[test]
    fn a_context_continued_from_before_its_tail_is_a_divergence() {
        // A second context resumes from the middle of the first: the first's
        // later turns and the second's are two histories.
        let mut archive = Archive::default();
        let (one, two) = (ctx(), ctx());
        archive.named(one, "zooid-a");
        let middle = archive.chain(None, one, 2);
        archive.chain(Some(middle), one, 2);
        archive.named(two, "zooid-a");
        archive.continues(two, middle);
        archive.chain(None, two, 2);
        let error = format!("{:#}", archive.tail("zooid-a").unwrap_err());
        assert!(error.contains("diverges"), "{error}");
    }

    #[test]
    fn a_context_with_two_tails_or_no_node_refuses_naming_it() {
        let mut archive = Archive::default();
        let forked = ctx();
        archive.named(forked, "zooid-a");
        let root = archive.node(None, forked);
        let left = archive.node(Some(root), forked);
        let right = archive.node(Some(root), forked);
        let error = format!("{:#}", archive.tail("zooid-a").unwrap_err());
        assert!(
            error.contains(&format!("context {forked:x} ends at")),
            "{error}"
        );
        assert!(error.contains(&format!("{left:x}")) && error.contains(&format!("{right:x}")));

        let mut archive = Archive::default();
        let hollow = ctx();
        archive.named(hollow, "zooid-b");
        let error = format!("{:#}", archive.tail("zooid-b").unwrap_err());
        assert!(error.contains(&format!("{hollow:x}")), "{error}");
        assert!(error.contains("hold no archived node"), "{error}");
    }

    #[test]
    fn a_resumed_context_ending_at_its_own_continued_tail_keeps_that_tail() {
        let mut archive = Archive::default();
        let (one, two) = (ctx(), ctx());
        archive.named(one, "zooid-a");
        let root = archive.node(None, one);
        let tail = archive.node(Some(root), one);

        // Before `two` writes its first new turn, re-presenting the exact same
        // content-addressed chain gives `two` the same tail it continues.
        archive.named(two, "zooid-a");
        archive.continues(two, tail);
        archive.observe(root, two);
        archive.observe(tail, two);
        assert_eq!(archive.tail("zooid-a").unwrap(), Some(tail));

        // As soon as `two` advances to a newer node, `tail` becomes behind.
        let newer = archive.node(Some(tail), two);
        assert_eq!(archive.tail("zooid-a").unwrap(), Some(newer));
    }

    #[test]
    fn mutual_continuation_cycle_between_distinct_tails_still_refuses() {
        let mut archive = Archive::default();
        let (one, two) = (ctx(), ctx());
        archive.named(one, "zooid-a");
        archive.named(two, "zooid-a");
        let tail_one = archive.chain(None, one, 2);
        let tail_two = archive.chain(None, two, 2);
        archive.continues(one, tail_two);
        archive.continues(two, tail_one);
        let error = format!("{:#}", archive.tail("zooid-a").unwrap_err());
        assert!(
            error.contains("is continued by another of its contexts"),
            "{error}"
        );
    }

    #[test]
    fn batched_multi_context_re_presentation_preserves_tail_empty_and_fork_checks() {
        use crate::storage::FactArchive;
        use triblespace::core::blob::encodings::succinctarchive::{
            OrderedUniverse, SuccinctArchive,
        };

        let mut archive = Archive::default();
        let (c1, c2, c3) = (ctx(), ctx(), ctx());
        archive.named(c1, "zooid-batch");
        let n1 = archive.node(None, c1);
        let n2 = archive.node(Some(n1), c1);

        // c2 continues n2, re-presents n1 and n2, and appends n3.
        archive.named(c2, "zooid-batch");
        archive.continues(c2, n2);
        archive.observe(n1, c2);
        archive.observe(n2, c2);
        let n3 = archive.node(Some(n2), c2);

        // c3 continues n3, re-presents n1..n3, and appends n4.
        archive.named(c3, "zooid-batch");
        archive.continues(c3, n3);
        archive.observe(n1, c3);
        archive.observe(n2, c3);
        archive.observe(n3, c3);
        let n4 = archive.node(Some(n3), c3);

        // Stripe facts across 4 SuccinctArchive segments to exercise multi-shard batching.
        let mut shards = vec![TribleSet::new(); 4];
        for (idx, trible) in archive.facts.iter().enumerate() {
            shards[idx % 4].insert(trible);
        }
        let multi = FactArchive::new(
            shards
                .iter()
                .map(SuccinctArchive::<OrderedUniverse>::from)
                .collect::<Vec<_>>(),
        );
        assert_eq!(zooid_tail(&multi, "zooid-batch").unwrap(), Some(n4));

        // Adding an empty fourth context must still refuse loudly.
        let c4 = ctx();
        archive.named(c4, "zooid-batch");
        let err = format!("{:#}", archive.tail("zooid-batch").unwrap_err());
        assert!(err.contains("hold no archived node"), "{err}");

        // Giving c4 two unlinked nodes must refuse as a forked context.
        let f1 = archive.node(None, c4);
        let f2 = archive.node(None, c4);
        let err = format!("{:#}", archive.tail("zooid-batch").unwrap_err());
        assert!(
            err.contains(&format!("{f1:x}")) && err.contains(&format!("{f2:x}")),
            "{err}"
        );
    }
}
