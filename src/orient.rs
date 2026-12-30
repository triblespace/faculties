//! Orient's grow-only presentation ledger.
//!
//! Source faculties define which events deserve attention. Orient records only
//! the irreducible observer state: whether one recipient has already been
//! presented one exact event. New receipts belong to the signing zooid's private
//! collection and name the recipient persona they were presented to, because
//! several personas may share one signing key. A receipt naming no persona
//! (written before recipients were named, or imported from the legacy mixed
//! ledger) cannot say whom it was for, so it counts for every persona of its
//! signer: that keeps every existing history from being presented again.
//! Store snapshots and collection covers are local
//! continuation tokens, not durable facts, and therefore do not live here.

use std::collections::BTreeSet;

use triblespace::core::metadata;
use triblespace::macros::{entity, find, pattern};
use triblespace::prelude::*;

use crate::schemas::orient::{presentation, KIND_PRESENTED};

#[cfg(all(test, unix))]
mod claimed_tests;
pub mod cli;
pub mod delivery;
pub mod ledger;
pub mod mcp;
mod operations;
#[cfg(all(test, unix))]
pub(crate) mod owner_tests;
#[cfg(all(test, unix))]
mod process_tests;
pub use operations::{
    AttentionItem, BaselineReceipt, FrozenWakeSupplemental, NewsForm, Next, NextCompletion,
    NextKind, Orient, PendingNext, PreparedReport, PresentationClaim, ReceiptRouteWithdrawn,
    ShowOptions, WaitOptions, WakeOptions, WakePairsOptions, WakeTint,
    render_frozen_wake_supplemental,
};

/// The journal's default character budget for `orient wake`.
pub const WAKE_CHARS: usize = 800_000;

/// Receipt facts for a key-private source collection. Event identity is stable
/// across retries; observation times annotate that identity, never qualify the
/// derived ID set. The collection descriptor identifies the signing zooid and
/// `recipient` the persona the events were presented to, so one recipient's
/// receipt is a different entity from another's and never stands in for it.
pub fn receipt_fragment(
    recipient: Id,
    events: impl IntoIterator<Item = Id>,
    created_at: Inline<inlineencodings::NsTAIInterval>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    for event in events {
        let receipt = entity! {
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &recipient,
            presentation::event: &event,
        };
        let id = receipt.root().expect("one receipt entity");
        fragment += receipt;
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: &created_at };
    }
    fragment
}

/// Receipts for due occurrences of standing intentions.
///
/// A habit's due event is an intention and an instant, not a record with an id
/// of its own, so the receipt cites both rather than a derived identity. The
/// pair is what a reader joins on, and joining is the point: an id that has to
/// be computed before it can be looked up is a hash-join, and only a set of ids
/// ever made one necessary here.
pub fn habit_receipt_fragment(
    recipient: Id,
    due: impl IntoIterator<Item = (Id, Inline<inlineencodings::NsTAIInterval>)>,
    created_at: Inline<inlineencodings::NsTAIInterval>,
) -> Fragment {
    let mut fragment = Fragment::empty();
    for (habit, due_at) in due {
        let receipt = entity! {
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &recipient,
            presentation::habit: &habit,
            presentation::due_at: &due_at,
        };
        let id = receipt.root().expect("one habit receipt entity");
        fragment += receipt;
        fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: &created_at };
    }
    fragment
}

fn presented_record(persona: Id, event: Id) -> Fragment {
    entity! {
        metadata::tag: &KIND_PRESENTED,
        presentation::persona: &persona,
        presentation::event: &event,
    }
}

/// Legacy mixed-persona receipt facts, retained for explicit imports.
/// Build intrinsic grow-only facts saying that `persona` was presented each
/// supplied event.
///
/// Repeating a pair produces the same entity and is therefore idempotent.
/// Presentation is deliberately distinct from a source faculty's native
/// "read", "handled", or "acknowledged" state.
pub fn presented_fragment(persona: Id, events: impl IntoIterator<Item = Id>) -> Fragment {
    let mut fragment = Fragment::empty();
    for event in events {
        fragment += presented_record(persona, event);
    }
    fragment
}

/// Exact event identities in a legacy mixed-persona receipt collection.
pub fn presented_events(facts: &TribleSet, persona: Id) -> BTreeSet<Id> {
    find!(
        event: Id,
        pattern!(facts, [{
            _?presentation @
            metadata::tag: &KIND_PRESENTED,
            presentation::persona: &persona,
            presentation::event: ?event,
        }])
    )
    .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn receipt_time_annotates_identity_without_qualifying_membership() {
        let event = Id::new([8; 16]).unwrap();
        let recipient = Id::new([9; 16]).unwrap();
        let first_time = crate::clock::point(hifitime::Epoch::from_unix_seconds(10.0)).unwrap();
        let next_time = crate::clock::point(hifitime::Epoch::from_unix_seconds(20.0)).unwrap();
        let first = receipt_fragment(recipient, [event], first_time);
        let next = receipt_fragment(recipient, [event, event], next_time);
        let subjects = |facts: &TribleSet| {
            find!(id: Id, pattern!(facts, [{ ?id @ presentation::event: &event }]))
                .collect::<BTreeSet<_>>()
        };
        let identities = subjects(first.facts());
        assert_eq!(identities.len(), 1);
        assert_eq!(identities, subjects(next.facts()));
        let mut both = first;
        both += next;
        let receipt = *identities.first().unwrap();
        let times: BTreeSet<Inline<inlineencodings::NsTAIInterval>> = find!(
            at: Inline<inlineencodings::NsTAIInterval>,
            pattern!(both.facts(), [{ receipt @ metadata::created_at: ?at }])
        )
        .collect();
        assert_eq!(times, BTreeSet::from([first_time, next_time]));
        let named: BTreeSet<Id> = find!(
            persona: Id,
            pattern!(both.facts(), [{ receipt @ presentation::persona: ?persona }])
        )
        .collect();
        assert_eq!(named, BTreeSet::from([recipient]));
    }

    #[test]
    fn two_recipients_receipts_for_one_event_are_different_entities() {
        let event = Id::new([8; 16]).unwrap();
        let at = crate::clock::point(hifitime::Epoch::from_unix_seconds(10.0)).unwrap();
        let first = receipt_fragment(Id::new([1; 16]).unwrap(), [event], at);
        let second = receipt_fragment(Id::new([2; 16]).unwrap(), [event], at);
        let subjects = |facts: &TribleSet| {
            find!(id: Id, pattern!(facts, [{ ?id @ presentation::event: &event }]))
                .collect::<BTreeSet<_>>()
        };
        let (first_ids, second_ids) = (subjects(first.facts()), subjects(second.facts()));
        let mut both = first;
        both += second;
        assert_eq!((first_ids.len(), second_ids.len()), (1, 1));
        assert_eq!(subjects(both.facts()).len(), 2);
    }

    #[test]
    fn presentation_atoms_are_intrinsic_and_idempotent() {
        let persona = Id::new([1; 16]).unwrap();
        let first = Id::new([2; 16]).unwrap();
        let second = Id::new([3; 16]).unwrap();

        let once = presented_fragment(persona, [first, second]);
        let mut repeated = presented_fragment(persona, [second, first]);
        repeated += presented_fragment(persona, [first, first]);

        assert_eq!(once.facts(), repeated.facts());
        assert_eq!(
            presented_events(once.facts(), persona),
            BTreeSet::from([first, second]),
        );
    }

    #[test]
    fn presentation_is_scoped_to_the_exact_persona() {
        let first_persona = Id::new([1; 16]).unwrap();
        let second_persona = Id::new([2; 16]).unwrap();
        let shared_event = Id::new([3; 16]).unwrap();
        let private_event = Id::new([4; 16]).unwrap();

        let mut facts = presented_fragment(first_persona, [shared_event, private_event]);
        facts += presented_fragment(second_persona, [shared_event]);

        assert_eq!(
            presented_events(facts.facts(), first_persona),
            BTreeSet::from([shared_event, private_event]),
        );
        assert_eq!(
            presented_events(facts.facts(), second_persona),
            BTreeSet::from([shared_event]),
        );
    }

    #[test]
    fn unrelated_open_world_facts_are_ignored() {
        let persona = Id::new([1; 16]).unwrap();
        let event = Id::new([2; 16]).unwrap();
        let unrelated = Id::new([3; 16]).unwrap();
        let mut facts = presented_fragment(persona, [event]);
        facts += entity! {
            metadata::tag: &unrelated,
        };

        assert_eq!(
            presented_events(facts.facts(), persona),
            BTreeSet::from([event]),
        );
    }
}
