//! Compass schema: goals, statuses, notes, and priority relations.
//!
//! The module keeps the name `compass`: every attribute publishes its module path,
//! so the `goals` faculty reads the same schema under its first name.
//!
//! Used by the Compass faculty and by viewers that read Compass boards from a
//! pile. Status names are intentionally open-ended; the defaults only define
//! the lanes presented first by clients.

use triblespace::core::metadata;
use triblespace::core::query::intersectionconstraint::and;
use triblespace::core::query::ContainsConstraint;
use triblespace::macros::{find, id_hex, pattern};
use triblespace::prelude::*;

/// Stable scope of the authored Compass collection.
///
/// Minted with `trible genid` on 2026-08-08. The id first appeared in the
/// earlier Compass collection experiment; retaining it here preserves the
/// collection's identity while deliberately discarding that experiment's
/// snapshot-DAG ontology.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("B9566CF892C55CCB0E58411E1B18CD7F");

pub const KIND_GOAL_LABEL: &str = "goal";
pub const KIND_STATUS_LABEL: &str = "status";
pub const KIND_NOTE_LABEL: &str = "note";
pub const KIND_PRIORITIZE_LABEL: &str = "prioritize";
pub const KIND_DEPRIORITIZE_LABEL: &str = "deprioritize";
pub const KIND_PRIORITY_LABEL: &str = "priority";

pub const KIND_GOAL_ID: Id = id_hex!("83476541420F46402A6A9911F46FBA3B");
pub const KIND_STATUS_ID: Id = id_hex!("89602B3277495F4E214D4A417C8CF260");
pub const KIND_NOTE_ID: Id = id_hex!("D4E49A6F02A14E66B62076AE4C01715F");
pub const KIND_PRIORITIZE_ID: Id = id_hex!("6907A81922DA6DF79966616EA60DEC70");
pub const KIND_DEPRIORITIZE_ID: Id = id_hex!("86C4621538FB0E30CD63BB7A3B847E8B");
/// A priority snapshot: one goal's place in the priority order at one time.
/// Minted with `trible genid` on 2026-11-04.
pub const KIND_PRIORITY_ID: Id = id_hex!("8FF1AEF220E2451F1F5FC90C5306F57D");

pub const KIND_SPECS: [(Id, &str); 6] = [
    (KIND_GOAL_ID, KIND_GOAL_LABEL),
    (KIND_STATUS_ID, KIND_STATUS_LABEL),
    (KIND_NOTE_ID, KIND_NOTE_LABEL),
    (KIND_PRIORITIZE_ID, KIND_PRIORITIZE_LABEL),
    (KIND_DEPRIORITIZE_ID, KIND_DEPRIORITIZE_LABEL),
    (KIND_PRIORITY_ID, KIND_PRIORITY_LABEL),
];

pub const DEFAULT_STATUSES: [&str; 4] = ["todo", "doing", "blocked", "done"];

pub mod board {
    use super::*;

    attributes! {
        "EE18CEC15C18438A2FAB670E2E46E00C" unsafe as title: inlineencodings::Handle<blobencodings::UTF8String>;
        // TODO: migrate to metadata::tag (GenId) — tags should be entities with
        // their own ID + metadata::name, not inline strings. See wiki.rs TagIndex
        // for the correct pattern. A text tag is a legacy design mistake.
        "5FF4941DCC3F6C35E9B3FD57216F69ED" as tag: inlineencodings::Handle<blobencodings::UTF8String>;
        "9D2B6EBDA67E9BB6BE6215959D182041" unsafe as parent: inlineencodings::GenId;

        "C1EAAA039DA7F486E4A54CC87D42E72C" unsafe as task: inlineencodings::GenId;
        // The register a status event is a state OF: "the status of goal G".
        //
        // Distinct from `task`, which says only *belongs to this goal* and is
        // shared with notes and priority events. A register needs an identity
        // — "these are versions of the same thing" — and `task` is not one:
        // a note and a status event both hang off the goal and are not
        // versions of each other, so ordering them together by timestamp let
        // a note retire a status on 778 of 2939 live goals. Minted with
        // `trible genid` on 2026-08-19.
        "9EB26577A63788E805B2C2F7792EF307" as status_of: inlineencodings::GenId;
        "61C44E0F8A73443ED592A713151E99A4" as status: inlineencodings::Handle<blobencodings::UTF8String>;
        // Optional acting persona (relations person id) on status and note
        // events. This is attribution only; it has no workflow semantics.
        "34718CDC13D0E3D8750DB58105390AB3" unsafe as by: inlineencodings::GenId;
        "47351DF00B3DDA96CB305157CD53D781" unsafe as note: inlineencodings::Handle<blobencodings::UTF8String>;
        // Opaque, exact references attached to a note. Repeated handles keep
        // the ledger queryable without assigning any interpretation here.
        "FD59B704D0F1D06AF14102ADCB5F6FF0" unsafe as reference: inlineencodings::Handle<blobencodings::UTF8String>;
        // A Relations person or group an `@label` in a goal title or note
        // body addressed, resolved when Compass wrote it. Repeated, and an
        // annotation beside the entity's core: it never enters the goal or
        // note identity. Orient reads it as a directed mention. Minted with
        // `trible genid` on 2026-10-16.
        "8D328575788173EDF8D4CA9373B5BB6F" as mention: inlineencodings::GenId;
        "B88842D9D00361A0F2728C478C79D75C" unsafe as higher: inlineencodings::GenId;
        "18F3446C9E9281A248D370A56395A3F0" unsafe as lower: inlineencodings::GenId;
        // The register a priority snapshot is a state OF: "the priority of
        // goal G", as `status_of` is for status. Re-prioritising a goal
        // writes a new snapshot; the register's latest `(created_at, id)`
        // is the goal's current one. Minted with `trible genid` on
        // 2026-11-04.
        "EE948F80ADFC868B199CB08CD5CABB8E" as priority_of: inlineencodings::GenId;
        // Repeated: a priority snapshot this snapshot ranks over. It is
        // part of the snapshot's identity core, so a snapshot can only
        // name snapshots that already exist, and a writer using the
        // intrinsic constructor cannot close a cycle. Minted with
        // `trible genid` on 2026-11-04.
        "BB7B76202D661BC6B637F220DAA4CD55" as over: inlineencodings::GenId;
    }
}

pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;
pub type IntervalValue = Inline<inlineencodings::NsTAIInterval>;

/// The lower bound of an interval in TAI nanoseconds, if the value decodes.
///
/// Queries are types: a stored value that does not decode as an interval (an
/// inverted pair) is not a time this reader can order by, so every caller
/// skips the row that carries it instead of panicking. A wider interval is
/// read at its lower bound, the earliest moment it admits.
pub fn interval_key(interval: IntervalValue) -> Option<i128> {
    let (lower, _): (i128, i128) = interval.try_from_inline().ok()?;
    Some(lower)
}

/// The content handle of `value` as text, which is how a status or tag word
/// is compared against a stored one without reading the stored blob.
pub fn text_handle(value: &str) -> Inline<inlineencodings::Handle<blobencodings::UTF8String>> {
    value.to_owned().to_blob().get_handle()
}

/// Deterministic latest status event for one goal.
///
/// `register` is the maintained LWW index for `board::status_of` ordered by
/// `metadata::created_at`. Positive membership joins only known complete
/// winners, so facts ahead of the index cannot surface unseen events. Its
/// `(created_at, event-id)` total order leaves one winning event per register.
///
/// The schema cannot express cardinality, so that one event may still carry
/// several words or times. Its reading is then the row with the latest time
/// that decodes (a time that does not decode ranks below every one that
/// does), and among equal times the greatest word handle: the same on every
/// read, whatever order the index yields rows in.
///
/// Only membership is asked of `register`, so a reader that reaches the index
/// another way than through [`LwwQuery`] reads the same current event.
///
/// [`LwwQuery`]: triblespace::core::collection::lww_register::LwwQuery
pub fn latest_status_event<'a, P, R>(
    space: &'a P,
    register: R,
    goal_id: Id,
) -> Option<(
    Id,
    Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
    IntervalValue,
)>
where
    P: TriblePattern,
    R: ContainsConstraint<'a, inlineencodings::GenId, Constraint: Send + Sync + 'a>,
{
    let current = find!(
        (event: Id, status: Inline<inlineencodings::Handle<blobencodings::UTF8String>>, at: IntervalValue),
        and!(
            pattern!(space, [{ ?event @
                metadata::tag: &KIND_STATUS_ID,
                board::status_of: &goal_id,
                board::status: ?status,
                metadata::created_at: ?at,
            }]),
            register.has(event),
        )
    )
    .max_by_key(|(_, status, at)| {
        let decoded: Option<(i128, i128)> = at.try_from_inline().ok();
        (decoded.map(|(lower, _)| lower), status.raw)
    });
    current
}
