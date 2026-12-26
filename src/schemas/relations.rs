//! Relations schemas: legacy anchor facts and canonical snapshot records.
//!
//! The live faculty and its current consumers still read the historical
//! anchor-shaped attributes in [`relations`]. New authored state is modelled
//! by the intrinsic [`profile`], [`lifecycle`], [`group`], and [`identity`]
//! snapshot records consumed by [`crate::relations`]. Keeping both schemas
//! explicit preserves published fact identity without hiding migration policy
//! inside the algebra.

use std::collections::{HashMap, HashSet};
use triblespace::core::metadata;
use triblespace::macros::{find, id_hex, pattern};
use triblespace::prelude::*;

/// Stable extrinsic scope of the authored Relations collection.
///
/// Minted with `trible genid` on 2026-08-08.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("A36AB53B3F9B4D52AC6BD473C1F8C4F1");

pub const KIND_PERSON_ID: Id = id_hex!("D8ADDE47121F4E7868017463EC860726");

/// A group is an addressable party (like a person) whose membership is a
/// set of `group::member` edges. Sending a message to a group id delivers
/// to every member; a watcher wakes if a message is addressed to it OR to
/// any explicitly created group it belongs to.
pub const KIND_GROUP: Id = id_hex!("2CEE877C6C996CE66B4572CE8863DF04");
/// A group marked as a colony: its addressable label is the prefix of the
/// names new task zooids get when their spawner belongs to it (`zooid
/// spawn`). The mark is a second `metadata::tag` on the group's anchor, so
/// any colony can mark its own group; nothing names a colony in code.
/// Minted with `trible genid` on 2026-11-21.
pub const KIND_COLONY: Id = id_hex!("5F55CC32689703641BC0F9BD08A6521D");

/// Intrinsic full-state person profile snapshot.
/// Minted with `trible genid` on 2026-08-08.
pub const KIND_PERSON_PROFILE: Id = id_hex!("BEFF639D71F2AF70BC01E0DBE99C0304");
/// Intrinsic person active/retired lifecycle snapshot.
/// Minted with `trible genid` on 2026-08-08.
pub const KIND_PERSON_LIFECYCLE: Id = id_hex!("717DCED8539A871037AFFC7893F6FF9F");
/// Intrinsic full-state group snapshot.
/// Minted with `trible genid` on 2026-08-08.
pub const KIND_GROUP_SNAPSHOT: Id = id_hex!("A42E379E89D2F3A52EEA7A40771B51BF");
/// Intrinsic same-person/distinct-person verdict snapshot.
/// Minted with `trible genid` on 2026-08-08.
pub const KIND_IDENTITY_VERDICT: Id = id_hex!("4BEAD16C2FDBBDEB7BA37B464594E1CE");

/// An organisation is an addressable Relations entry beside persons and
/// groups: a company, bank, programme operator, chamber or public body. It is
/// described by its own intrinsic profile and lifecycle snapshot tracks, which
/// reuse the person profile and lifecycle attributes where they mean the same
/// thing. A group is an addressable member set for messaging; an organisation
/// is a party in the world, so the two kinds stay apart.
/// Minted with `trible genid` on 2026-11-16.
pub const KIND_ORGANISATION: Id = id_hex!("05AF2D04B026CCC832B787FE43EB6301");
/// Intrinsic full-state organisation profile snapshot (`profile::of` names
/// the organisation anchor).
/// Minted with `trible genid` on 2026-11-16.
pub const KIND_ORGANISATION_PROFILE: Id = id_hex!("143316ED50AED8C0B08BE55D86D785FB");
/// Intrinsic organisation active/retired lifecycle snapshot (`lifecycle::of`
/// names the organisation anchor).
/// Minted with `trible genid` on 2026-11-16.
pub const KIND_ORGANISATION_LIFECYCLE: Id = id_hex!("988C281689D3E96E8CEADBB3C2331BF9");
/// A tie: one labelled, directed claim that a Relations entry (person or
/// organisation) stands in a relation to another, such as "works at" or
/// "is subsidiary of". Its intrinsic identity core is exactly
/// {KIND_TIE, subject, relation, object, role?}; sources, validity
/// (`metadata::started_at` / `metadata::finished_at`), `created_at` and
/// `author` annotate that id and accumulate. See [`tie`].
/// Minted with `trible genid` on 2026-11-16.
pub const KIND_TIE: Id = id_hex!("815FFAA5359E559F0BC3D6D34282FA4A");

/// Soft-retirement events. Retiring a relation is monotonic (append-only):
/// we never delete the person entity — instead we append a small event
/// entity tagged `KIND_RETIRE_ID` pointing at the person via
/// `relations::subject`, carrying a `metadata::created_at` timestamp.
/// `unretire`/`restore` appends a `KIND_UNRETIRE_ID` event the same way.
/// A person's current state is the latest event by timestamp (retire vs
/// unretire — exactly like compass prioritize/deprioritize). Default views
/// exclude retired relations; `--all`/`--retired` reveal them. This keeps
/// the active roster clean (real people + live agents) without ever losing
/// the imported cruft, which stays fully recoverable in the pile.
pub const KIND_RETIRE_ID: Id = id_hex!("CB9251505F663A9232C632CC9E68863A");
pub const KIND_UNRETIRE_ID: Id = id_hex!("D2D4AFCAD74CBD193B2EB7FE94AE27E9");

pub mod group {
    use super::*;
    attributes! {
        // Membership edge: group -> member (a person/window id). Repeated.
        // On a snapshot entity this is the FULL member set at that version.
        "EF5B6F8429FA30D503BA8B8F3ABD5FD9" unsafe as member: inlineencodings::GenId;
        // Anchor edge: snapshot -> its stable group anchor id. The current
        // group state is the snapshot of an anchor that nothing supersedes
        // (via `metadata::supersedes`). Name + members live on the snapshot,
        // so both version on rename/add/remove.
        "D944552B560826095BCEAFDAACE6DF66" unsafe as snapshot_of: inlineencodings::GenId;
    }
}

type IntervalValue = Inline<inlineencodings::NsTAIInterval>;
pub type TextHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

/// Attributes of an intrinsic, full-state person profile snapshot.
pub mod profile {
    use super::*;

    attributes! {
        /// Stable anchor described by this snapshot: a person under
        /// `KIND_PERSON_PROFILE`, an organisation under
        /// `KIND_ORGANISATION_PROFILE`.
        /// Minted with `trible genid` on 2026-08-08.
        "6BB0306AA13B62F7E5490AEB255430E3" unsafe as of: inlineencodings::GenId;

        /// Exact aliases in this profile snapshot.
        /// Minted with `trible genid` on 2026-08-08.
        "8663728605F1212E3B454D0E7F09FB76" unsafe as alias: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Exact affinity/relationship labels in this profile snapshot.
        /// Minted with `trible genid` on 2026-08-08.
        "96101F2E1A20978BEBD12BB97D6E84F6" unsafe as affinity: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Tenant-scoped external Teams identifiers.
        /// Minted with `trible genid` on 2026-08-08.
        "9DBA8FAEF649E33919BC708F943F0C2D" unsafe as teams_user_id: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Exact email-address set.
        /// Minted with `trible genid` on 2026-08-08.
        "962F91429CE0432204B12E9A041E56A8" unsafe as email: inlineencodings::Handle<blobencodings::UTF8String>;
        /// Exact phone-number set.
        /// Minted with `trible genid` on 2026-08-08.
        "140A6AAD3F1845694F33B00D97B9AF40" unsafe as phone: inlineencodings::Handle<blobencodings::UTF8String>;

        // These UTF8String attributes retain their already-published meaning;
        // only their subject moves from the mutable anchor to a sealed profile.
        "F0AD0BBFAC4C4C899637573DC965622E" unsafe as first_name: inlineencodings::Handle<blobencodings::UTF8String>;
        "764DD765142B3F4725B614BD3B9118EC" unsafe as last_name: inlineencodings::Handle<blobencodings::UTF8String>;
        "DC0916CB5F640984EFE359A33105CA9A" unsafe as display_name: inlineencodings::Handle<blobencodings::UTF8String>;
        "E3D486BD7C9C088D908DF1B9E1F4D925" unsafe as company: inlineencodings::Handle<blobencodings::UTF8String>;
        "173B771D35FEE90B83F2731DD3C59EF8" unsafe as position: inlineencodings::Handle<blobencodings::UTF8String>;
        "5A71C103E026FC1AC01E35EDAC274A5C" unsafe as profile_url: inlineencodings::Handle<blobencodings::UTF8String>;
    }
}

/// Attributes of a tie between two Relations entries.
///
/// The identity core of a tie is `metadata::tag: KIND_TIE` plus `subject`,
/// `relation`, `object` and the optional `role`: writing the same claim twice
/// yields the same entity. Everything else annotates the tie id and may
/// accumulate: `relations::source` (URL or note, repeated),
/// `metadata::started_at` / `metadata::finished_at` (validity; ending a tie is
/// a `finished_at` annotation, never a deletion), `metadata::created_at`, and
/// `author`.
pub mod tie {
    use super::*;

    attributes! {
        /// The entry the claim is about (person or organisation anchor).
        /// Anchor minted with `trible genid` on 2026-11-16.
        "D7CA017BA6369F110379E1320B1AA61D" as subject: inlineencodings::GenId;
        /// The relation label, read from subject to object ("works at").
        /// Anchor minted with `trible genid` on 2026-11-16.
        "7278FD19BD137641D5D94FA86C4F6FF7" as relation: inlineencodings::Handle<blobencodings::UTF8String>;
        /// The entry the subject is related to (person or organisation anchor).
        /// Anchor minted with `trible genid` on 2026-11-16.
        "40346386D20D0A57678D3DD04D3303F0" as object: inlineencodings::GenId;
        /// The role the subject holds in this tie ("Geschäftsführerin").
        /// Anchor minted with `trible genid` on 2026-11-16.
        "A2EC40FBF0E4278A68D424B327E0D50A" as role: inlineencodings::Handle<blobencodings::UTF8String>;
    }

    /// The shared author relation (a Relations person id), declared once in
    /// the archive schema. Cooperative attribution only.
    pub use crate::schemas::archive::archive::author;
}

/// Independent registers for a tie's two dates. A revision carries its
/// replacement dates (none for withdrawal) and the heads it observed.
/// A plain date is the corresponding predecessor-free revision, so a
/// previously unseen date that arrives after a correction still shows up.
pub mod validity {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use triblespace::core::query::TriblePattern;

    attributes! {
        /// Tie whose start is revised. Minted with `trible genid`.
        "BE5B1DBD84857534D989A6DE0B7933FC" as since_of: inlineencodings::GenId;
        /// Tie whose end is revised. Minted with `trible genid`.
        "59B6DDCF410BCDEC835BFF493DFF41A7" as until_of: inlineencodings::GenId;
    }

    #[derive(Clone, Copy)]
    pub enum Bound {
        Since,
        Until,
    }

    impl Bound {
        fn dates(self, facts: &impl TriblePattern, id: Id) -> Vec<IntervalValue> {
            let mut dates: Vec<_> = match self {
                Self::Since => {
                    find!(v: IntervalValue, pattern!(facts, [{ id @ metadata::started_at: ?v }]))
                        .collect()
                }
                Self::Until => {
                    find!(v: IntervalValue, pattern!(facts, [{ id @ metadata::finished_at: ?v }]))
                        .collect()
                }
            };
            dates.sort_unstable_by_key(|v| v.raw);
            dates.dedup();
            dates
        }

        fn record(self, tie: Id, dates: &[IntervalValue], after: &BTreeSet<Id>) -> Fragment {
            match self {
                Self::Since => entity! {
                    since_of: &tie,
                    metadata::started_at*: dates.iter(),
                    metadata::supersedes*: after.iter(),
                },
                Self::Until => entity! {
                    until_of: &tie,
                    metadata::finished_at*: dates.iter(),
                    metadata::supersedes*: after.iter(),
                },
            }
        }

        fn revisions(self, facts: &impl TriblePattern, tie: Id) -> BTreeSet<Id> {
            match self {
                Self::Since => find!(id: Id, pattern!(facts, [{ ?id @ since_of: tie }])).collect(),
                Self::Until => find!(id: Id, pattern!(facts, [{ ?id @ until_of: tie }])).collect(),
            }
        }

        pub fn heads(
            self,
            facts: &impl TriblePattern,
            tie: Id,
        ) -> BTreeMap<Id, Vec<IntervalValue>> {
            // Only successors for this exact tie and bound can retire a
            // head. Fetch values only for surviving revisions.
            let ids = self.revisions(facts, tie);
            let mut retired = BTreeSet::new();
            for &id in &ids {
                retired
                    .extend(find!(old: Id, pattern!(facts, [{ id @ metadata::supersedes: ?old }])));
            }
            let mut heads = BTreeMap::new();
            for date in self.dates(facts, tie) {
                let root = self.record(tie, &[date], &BTreeSet::new()).root().unwrap();
                if !retired.contains(&root) {
                    heads.insert(root, vec![date]);
                }
            }
            for &id in ids.difference(&retired) {
                heads.insert(id, self.dates(facts, id));
            }
            heads
        }

        pub fn current(self, facts: &impl TriblePattern, tie: Id) -> Vec<IntervalValue> {
            let mut dates: Vec<_> = self.heads(facts, tie).into_values().flatten().collect();
            dates.sort_unstable_by_key(|v| v.raw);
            dates.dedup();
            dates
        }

        /// Ordinary appends keep accumulating dates. Once revised, a new
        /// observation can also reassert a date that was withdrawn earlier.
        pub fn append(self, facts: &impl TriblePattern, tie: Id, date: IntervalValue) -> Fragment {
            if self.revisions(facts, tie).is_empty() {
                return match self {
                    Self::Since => {
                        entity! { ExclusiveId::force_ref(&tie) @ metadata::started_at: date }
                    }
                    Self::Until => {
                        entity! { ExclusiveId::force_ref(&tie) @ metadata::finished_at: date }
                    }
                };
            }
            // Extend each alternative separately. Only an explicit correction
            // may reconcile a fork, and an append must not drop an old date.
            let mut fragment = Fragment::empty();
            for (id, mut dates) in self.heads(facts, tie) {
                if dates.contains(&date) {
                    continue;
                }
                dates.push(date);
                fragment += self.record(tie, &dates, &BTreeSet::from([id]));
            }
            fragment
        }

        pub fn correct<E>(
            self,
            facts: &impl TriblePattern,
            tie: Id,
            action: &str,
            parse: impl FnOnce(&str) -> Result<IntervalValue, E>,
        ) -> Result<Fragment, E> {
            let dates = match action {
                "withdraw" => Vec::new(),
                "restore" => self.dates(facts, tie),
                value => vec![parse(value)?],
            };
            Ok(self.record(tie, &dates, &self.heads(facts, tie).into_keys().collect()))
        }
    }

    /// One commit for both fields. Provenance annotates each revision
    /// independently of its identity and accumulates on the tie as usual.
    pub fn correction<E>(
        facts: &impl TriblePattern,
        tie: Id,
        changes: [Option<&str>; 2],
        sources: &[String],
        author: Option<Id>,
        now: IntervalValue,
        parse: fn(&str) -> Result<IntervalValue, E>,
    ) -> Result<Fragment, E> {
        let provenance = |id: Id| {
            entity! { ExclusiveId::force_ref(&id) @
                relations::source*: sources.iter().map(String::as_str),
                tie::author?: author.as_ref(),
                metadata::created_at: now,
            }
        };
        let mut fragment = provenance(tie);
        for (bound, action) in [Bound::Since, Bound::Until].into_iter().zip(changes) {
            if let Some(action) = action {
                let revision = bound.correct(facts, tie, action, parse)?;
                fragment += provenance(revision.root().unwrap());
                fragment += revision;
            }
        }
        Ok(fragment)
    }

    pub fn render(
        facts: &impl TriblePattern,
        tie: Id,
        format: fn(IntervalValue) -> String,
    ) -> String {
        use std::fmt::Write as _;
        let mut output = String::new();
        for (field, bound) in [("since", Bound::Since), ("until", Bound::Until)] {
            if bound.revisions(facts, tie).is_empty() {
                for date in bound.dates(facts, tie) {
                    let _ = writeln!(output, "  {field}: {}", format(date));
                }
                continue;
            }
            let heads = bound.heads(facts, tie);
            if heads.len() > 1 {
                let _ = writeln!(output, "  {field} conflict: {} heads", heads.len());
                for (id, dates) in heads {
                    let values = dates.into_iter().map(format).collect::<Vec<_>>();
                    let value = if values.is_empty() {
                        "withdrawn".to_owned()
                    } else {
                        values.join(", ")
                    };
                    let _ = writeln!(output, "    {id:x}: {value}");
                }
            } else {
                for date in heads.into_values().flatten() {
                    let _ = writeln!(output, "  {field}: {}", format(date));
                }
            }
        }
        output
    }
}

/// Attributes of an intrinsic person lifecycle snapshot.
pub mod lifecycle {
    use super::*;

    attributes! {
        /// Stable anchor governed by this lifecycle snapshot: a person under
        /// `KIND_PERSON_LIFECYCLE`, an organisation under
        /// `KIND_ORGANISATION_LIFECYCLE`.
        /// Minted with `trible genid` on 2026-08-08.
        "36E4966DA6704AA84C44A3E4E8DEB70F" unsafe as of: inlineencodings::GenId;
        /// Explicit active/retired state; false means active.
        /// Minted with `trible genid` on 2026-08-08.
        "639BD621C86B6B6C39F08D6E97026988" unsafe as retired: inlineencodings::Boolean;
    }
}

/// Attributes of an intrinsic identity-verdict snapshot.
pub mod identity {
    use super::*;

    attributes! {
        /// Canonically lower person anchor of the adjudicated pair.
        /// Minted with `trible genid` on 2026-08-08.
        "31B34A0C3B2129DA19ECEF84961E92EC" unsafe as low: inlineencodings::GenId;
        /// Canonically higher person anchor of the adjudicated pair.
        /// Minted with `trible genid` on 2026-08-08.
        "86B8EF9DA613C443C27A1A9519222CBE" unsafe as high: inlineencodings::GenId;
        /// True means same person; false means explicitly distinct.
        /// Minted with `trible genid` on 2026-08-08.
        "EFBE40002918177DCBAAEC2D20D223FD" unsafe as same: inlineencodings::Boolean;
    }
}

/// The canonical content-sealed fragment for one group snapshot. Its root IS
/// the snapshot id: any change to the anchor, name handle, member set, or
/// predecessor set yields a different id. Minting, on-read validation, and
/// tests all go through this ONE shape so they can never disagree — the
/// snapshot's identity is its own ledger. Sets are normalized (sorted +
/// deduped) so member/predecessor order never perturbs the id.
pub fn group_snapshot_fragment(
    anchor: Id,
    name: TextHandle,
    members: &[Id],
    predecessors: &[Id],
) -> Fragment {
    let mut members = members.to_vec();
    members.sort();
    members.dedup();
    let mut preds = predecessors.to_vec();
    preds.sort();
    preds.dedup();
    entity! { _ @
        group::snapshot_of: &anchor,
        metadata::name: name,
        group::member*: members.iter(),
        metadata::supersedes*: preds.iter(),
    }
}

fn interval_key(interval: IntervalValue) -> i128 {
    let (lower, _): (i128, i128) = interval.try_from_inline().unwrap();
    lower
}

/// A group's head resolution over its intrinsic snapshot DAG.
///
/// Head resolution is non-monotonic ("nothing supersedes it"), so it is
/// computed at the periphery over the append-only DAG — never a stored
/// pointer, never a monotonic pattern (the engine cannot express negation),
/// and NEVER a timestamp tie-break. Snapshots are intrinsic/content-sealed
/// (id = hash of {anchor, name handle, sorted members, sorted predecessor
/// heads}), so cycles and rogue snapshots are structurally impossible; any
/// that appear are `Invalid`. Callers that require one current composition
/// stop on `Forked`/`Invalid` until one intrinsic child supersedes every head.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum GroupHead {
    /// No snapshots for this anchor yet.
    Missing,
    /// Exactly one un-superseded, content-canonical head.
    Unique(Id),
    /// Concurrent divergence: more than one un-superseded head (sorted ids).
    Forked(Vec<Id>),
    /// A malformed/extrinsic snapshot, a missing predecessor, or a cycle.
    Invalid(String),
}

/// Whether `snapshot` is content-canonical: its id must equal the intrinsic
/// root of {anchor, name handle, sorted members, sorted predecessor heads}.
/// `label_norm` and `created_at` are derived/exhaust and excluded from the
/// sealed identity. Guards against rogue or extrinsic snapshots.
fn snapshot_is_canonical(space: &TribleSet, snapshot: Id) -> bool {
    let anchors: HashSet<Id> =
        find!(a: Id, pattern!(space, [{ snapshot @ group::snapshot_of: ?a }])).collect();
    let names: Vec<TextHandle> =
        find!(h: TextHandle, pattern!(space, [{ snapshot @ metadata::name: ?h }])).collect();
    if anchors.len() != 1 || names.len() != 1 {
        return false;
    }
    let anchor = *anchors.iter().next().unwrap();
    let members: Vec<Id> =
        find!(m: Id, pattern!(space, [{ snapshot @ group::member: ?m }])).collect();
    let preds: Vec<Id> =
        find!(p: Id, pattern!(space, [{ snapshot @ metadata::supersedes: ?p }])).collect();
    group_snapshot_fragment(anchor, names[0], &members, &preds).root() == Some(snapshot)
}

/// Resolve the current head of a group `anchor` as a typed result. Fails
/// closed (`Invalid`) on any non-canonical snapshot, missing predecessor, or
/// cycle; reports `Forked` when concurrent edits leave more than one head.
pub fn resolve_group_head(space: &TribleSet, anchor: Id) -> GroupHead {
    let snapshots: HashSet<Id> =
        find!(s: Id, pattern!(space, [{ ?s @ group::snapshot_of: anchor }])).collect();
    if snapshots.is_empty() {
        return GroupHead::Missing;
    }
    for &s in &snapshots {
        if !snapshot_is_canonical(space, s) {
            return GroupHead::Invalid(format!("snapshot {s:x} is not content-canonical"));
        }
    }
    let superseded: HashSet<Id> = find!(
        old: Id,
        pattern!(space, [{ _?newer @ group::snapshot_of: anchor, metadata::supersedes: ?old }])
    )
    .collect();
    for &old in &superseded {
        if !snapshots.contains(&old) {
            return GroupHead::Invalid(format!("supersedes a missing predecessor {old:x}"));
        }
    }
    let mut heads: Vec<Id> = snapshots.difference(&superseded).copied().collect();
    heads.sort();
    match heads.as_slice() {
        // Intrinsic ids make supersedes cycles structurally impossible, so an
        // empty head set can only mean a corrupt all-superseded cycle.
        [] => GroupHead::Invalid("no un-superseded head (cycle)".to_string()),
        [one] => GroupHead::Unique(*one),
        _ => GroupHead::Forked(heads),
    }
}

/// Convenience: the `Unique` head snapshot id, or `None` for
/// Missing/Forked/Invalid. Prefer [`resolve_group_head`] where the anomaly
/// must be handled explicitly (writes, gates).
pub fn head_snapshot_of(space: &TribleSet, anchor: Id) -> Option<Id> {
    match resolve_group_head(space, anchor) {
        GroupHead::Unique(head) => Some(head),
        _ => None,
    }
}

/// Current members of a group `anchor` = the members of its UNIQUE head
/// snapshot. Missing/Forked/Invalid resolves to no members here; callers that
/// must fail closed use [`resolve_group_head`] to see the anomaly.
pub fn head_members(space: &TribleSet, anchor: Id) -> HashSet<Id> {
    match resolve_group_head(space, anchor) {
        GroupHead::Unique(head) => {
            find!(m: Id, pattern!(space, [{ head @ group::member: ?m }])).collect()
        }
        _ => HashSet::new(),
    }
}

/// The (anchor, sorted members) a specific group `snapshot` commits to, or
/// `None` when it is not a content-canonical snapshot in `space`. Unlike
/// [`head_members`] this resolves an EXACT historical snapshot id, not the
/// anchor's current head. Consumers can therefore cite the real historical
/// composition even after the group moves on.
pub fn snapshot_composition(space: &TribleSet, snapshot: Id) -> Option<(Id, Vec<Id>)> {
    if !snapshot_is_canonical(space, snapshot) {
        return None;
    }
    let anchor = find!(a: Id, pattern!(space, [{ snapshot @ group::snapshot_of: ?a }]))
        .next()
        .expect("canonical snapshot has exactly one anchor");
    let mut members: Vec<Id> =
        find!(m: Id, pattern!(space, [{ snapshot @ group::member: ?m }])).collect();
    members.sort();
    members.dedup();
    Some((anchor, members))
}

/// Return every directly-addressable group whose CURRENT membership (its head
/// snapshot) contains `member`.
///
/// Message readers use this alongside the member's own id so broadcast
/// delivery, unread state, and watcher wakeups all share the same recipient
/// semantics.
pub fn groups_for_member(space: &TribleSet, member: Id) -> HashSet<Id> {
    find!(
        anchor: Id,
        pattern!(space, [{ ?anchor @ metadata::tag: &KIND_GROUP }])
    )
    .filter(|&anchor| head_members(space, anchor).contains(&member))
    .collect()
}

/// People whose latest retirement event says retired.
pub fn retired_person_ids(space: &TribleSet) -> HashSet<Id> {
    let mut latest: HashMap<Id, (i128, bool)> = HashMap::new();
    for (person, at) in find!(
        (person: Id, at: IntervalValue),
        pattern!(space, [{ _?evt @
            metadata::tag: &KIND_RETIRE_ID,
            relations::subject: ?person,
            metadata::created_at: ?at,
        }])
    ) {
        let key = interval_key(at);
        latest
            .entry(person)
            .and_modify(|(current, retired)| {
                if key >= *current {
                    *current = key;
                    *retired = true;
                }
            })
            .or_insert((key, true));
    }
    for (person, at) in find!(
        (person: Id, at: IntervalValue),
        pattern!(space, [{ _?evt @
            metadata::tag: &KIND_UNRETIRE_ID,
            relations::subject: ?person,
            metadata::created_at: ?at,
        }])
    ) {
        let key = interval_key(at);
        latest
            .entry(person)
            .and_modify(|(current, retired)| {
                if key > *current {
                    *current = key;
                    *retired = false;
                }
            })
            .or_insert((key, false));
    }
    latest
        .into_iter()
        .filter_map(|(id, (_, retired))| retired.then_some(id))
        .collect()
}

/// IDs of people that currently exist and are not soft-retired.
pub fn active_person_ids(space: &TribleSet) -> HashSet<Id> {
    let retired = retired_person_ids(space);
    person_ids(space)
        .into_iter()
        .filter(|id| !retired.contains(id))
        .collect()
}

/// Every relations person, including soft-retired identities.
pub fn person_ids(space: &TribleSet) -> HashSet<Id> {
    find!(id: Id, pattern!(space, [{ ?id @ metadata::tag: &KIND_PERSON_ID }])).collect()
}

pub mod relations {
    use super::*;
    attributes! {
        "F0AD0BBFAC4C4C899637573DC965622E" unsafe as first_name: inlineencodings::Handle<blobencodings::UTF8String>;
        "764DD765142B3F4725B614BD3B9118EC" unsafe as last_name: inlineencodings::Handle<blobencodings::UTF8String>;
        "DC0916CB5F640984EFE359A33105CA9A" unsafe as display_name: inlineencodings::Handle<blobencodings::UTF8String>;
        // Generic contact facts (enrich every person, any source — booth leads,
        // mail senders, LinkedIn connections). LinkedIn-specific data stays in
        // the linkedin faculty; these are first-class here.
        "E3D486BD7C9C088D908DF1B9E1F4D925" unsafe as company: inlineencodings::Handle<blobencodings::UTF8String>;
        "173B771D35FEE90B83F2731DD3C59EF8" unsafe as position: inlineencodings::Handle<blobencodings::UTF8String>;
        "5A71C103E026FC1AC01E35EDAC274A5C" unsafe as profile_url: inlineencodings::Handle<blobencodings::UTF8String>;
        // Provenance: where this person came from ("linkedin" | "mail" | "summit" | …).
        "686FD344CD64C3F9C981C4028B1B6B9E" as source: inlineencodings::Handle<blobencodings::UTF8String>;
        // Identity resolution (non-destructive). Append-only stores can't
        // merge entities irreversibly, so a person's true identity is the
        // connected component under `same_as`. Imports auto-assert `same_as`
        // only on deterministic keys (matching email / profile_url); a
        // name-only collision is recorded as a `review_candidate` edge for an
        // agent to adjudicate with common-sense reasoning, recording the
        // verdict as `same_as` or `distinct_from` (both correctable via
        // supersede). All three point person → person.
        "0FCF3A17B2EBE7243BDDD791B901E2D6" unsafe as same_as: inlineencodings::GenId;
        "A89DC2F250432322D429D0E51316B6F3" unsafe as distinct_from: inlineencodings::GenId;
        "EB09A042DE6AA778D05C1EF795C434EE" unsafe as review_candidate: inlineencodings::GenId;
        // Subject of a retire/unretire event: retirement-event -> person.
        // See KIND_RETIRE_ID / KIND_UNRETIRE_ID above.
        "C9D3F48C660DADBDBFA32F30F595415A" unsafe as subject: inlineencodings::GenId;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::macros::entity;

    /// Mint a content-canonical snapshot through the same authority the
    /// on-read validator uses, returning its intrinsic id and the facts.
    fn snap(anchor: Id, name: &str, members: &[Id], preds: &[Id]) -> (Id, TribleSet) {
        let handle = name.to_string().to_blob().get_handle();
        let fragment = group_snapshot_fragment(anchor, handle, members, preds);
        let id = fragment.root().expect("intrinsic snapshot");
        let mut set = TribleSet::new();
        set += fragment;
        (id, set)
    }

    #[test]
    fn groups_for_member_requires_membership_and_group_kind() {
        let member = ufoid().id;
        let other_member = ufoid().id;
        let first_group = ufoid().id;
        let second_group = ufoid().id;
        let non_group = ufoid().id;
        let mut space = TribleSet::new();

        // Anchors carry only the KIND_GROUP tag; members live on the head snapshot.
        space += entity! { ExclusiveId::force_ref(&first_group) @ metadata::tag: &KIND_GROUP };
        let (_first_snap, facts) = snap(first_group, "first", &[member], &[]);
        space += facts;
        space += entity! { ExclusiveId::force_ref(&second_group) @ metadata::tag: &KIND_GROUP };
        let (_second_snap, facts) = snap(second_group, "second", &[member, other_member], &[]);
        space += facts;
        // Not a group (no KIND_GROUP tag) even though its snapshot lists the member.
        let (_non_snap, facts) = snap(non_group, "non", &[member], &[]);
        space += facts;

        assert_eq!(
            groups_for_member(&space, member),
            HashSet::from([first_group, second_group])
        );
        assert_eq!(
            groups_for_member(&space, other_member),
            HashSet::from([second_group])
        );
    }

    #[test]
    fn head_members_follows_the_unsuperseded_snapshot() {
        let anchor = ufoid().id;
        let m1 = ufoid().id;
        let m2 = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        // s0 = {m1, m2}; s1 supersedes s0 with m2 removed (a `remove`).
        let (s0, facts) = snap(anchor, "roster", &[m1, m2], &[]);
        space += facts;
        let (s1, facts) = snap(anchor, "roster", &[m1], &[s0]);
        space += facts;
        // Head = s1 (nothing supersedes it); current members = {m1}, not {m1, m2}.
        assert_eq!(head_snapshot_of(&space, anchor), Some(s1));
        assert_eq!(head_members(&space, anchor), HashSet::from([m1]));
        assert!(!head_members(&space, anchor).contains(&m2));
        assert_eq!(groups_for_member(&space, m1), HashSet::from([anchor]));
        assert!(groups_for_member(&space, m2).is_empty());
    }

    #[test]
    fn snapshot_composition_reads_exact_historical_members_not_the_head() {
        let anchor = ufoid().id;
        let m1 = ufoid().id;
        let m2 = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        let (s0, facts) = snap(anchor, "roster", &[m1, m2], &[]);
        space += facts;
        let (s1, facts) = snap(anchor, "roster", &[m1], &[s0]);
        space += facts;
        // The OLD snapshot still resolves to its exact composition {m1, m2},
        // even though the current head is s1 = {m1}.
        assert_eq!(
            snapshot_composition(&space, s0),
            Some((anchor, sorted_pair(m1, m2)))
        );
        assert_eq!(snapshot_composition(&space, s1), Some((anchor, vec![m1])));
        // A non-snapshot id is not a canonical composition.
        assert_eq!(snapshot_composition(&space, ufoid().id), None);
    }

    fn sorted_pair(a: Id, b: Id) -> Vec<Id> {
        let mut v = vec![a, b];
        v.sort();
        v
    }

    #[test]
    fn concurrent_identical_migration_dedups_to_one_head() {
        let anchor = ufoid().id;
        let m1 = ufoid().id;
        let m2 = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        // Two replicas migrate the same legacy group identically. Intrinsic ids
        // make both snapshot-0s the SAME id, so the merged union dedups to one
        // head — concurrent identical migration converges, never forks.
        let (s_a, fa) = snap(anchor, "roster", &[m1, m2], &[]);
        let (s_b, fb) = snap(anchor, "roster", &[m1, m2], &[]);
        assert_eq!(s_a, s_b);
        space += fa;
        space += fb;
        assert_eq!(resolve_group_head(&space, anchor), GroupHead::Unique(s_a));
        assert_eq!(head_members(&space, anchor), HashSet::from([m1, m2]));
    }

    #[test]
    fn concurrent_divergent_migration_resolves_to_forked_and_fails_closed() {
        let anchor = ufoid().id;
        let m1 = ufoid().id;
        let m2 = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        // Two replicas migrate the same anchor with DIFFERENT members and no
        // predecessor: two un-superseded heads => Forked. Readers fail closed.
        let (s_a, fa) = snap(anchor, "roster", &[m1], &[]);
        let (s_b, fb) = snap(anchor, "roster", &[m1, m2], &[]);
        assert_ne!(s_a, s_b);
        space += fa;
        space += fb;
        let mut expected = vec![s_a, s_b];
        expected.sort();
        assert_eq!(
            resolve_group_head(&space, anchor),
            GroupHead::Forked(expected)
        );
        assert!(head_members(&space, anchor).is_empty());
        assert!(groups_for_member(&space, m1).is_empty());
    }

    #[test]
    fn empty_group_snapshot_is_unique_with_no_members() {
        let anchor = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        let (s0, f0) = snap(anchor, "empty", &[], &[]);
        space += f0;
        assert_eq!(resolve_group_head(&space, anchor), GroupHead::Unique(s0));
        assert!(head_members(&space, anchor).is_empty());
    }

    #[test]
    fn a_rebuilt_reconciliation_snapshot_heals_a_fork() {
        let anchor = ufoid().id;
        let m1 = ufoid().id;
        let m2 = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        let (s_a, fa) = snap(anchor, "roster", &[m1], &[]);
        let (s_b, fb) = snap(anchor, "roster", &[m1, m2], &[]);
        space += fa;
        space += fb;
        // One intrinsic child superseding EVERY fork head reconciles it to Unique.
        let (child, fc) = snap(anchor, "roster", &[m1, m2], &[s_a, s_b]);
        space += fc;
        assert_eq!(resolve_group_head(&space, anchor), GroupHead::Unique(child));
        assert_eq!(head_members(&space, anchor), HashSet::from([m1, m2]));
    }

    #[test]
    fn superseding_a_missing_predecessor_is_invalid_not_a_silent_head() {
        let anchor = ufoid().id;
        let m1 = ufoid().id;
        let missing = ufoid().id;
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&anchor) @ metadata::tag: &KIND_GROUP };
        // A snapshot claims to supersede a predecessor that isn't present.
        let (_child, fc) = snap(anchor, "roster", &[m1], &[missing]);
        space += fc;
        assert!(matches!(
            resolve_group_head(&space, anchor),
            GroupHead::Invalid(_)
        ));
        assert!(head_members(&space, anchor).is_empty());
    }

    #[test]
    fn retirement_removes_future_assignment_without_erasing_identity() {
        let person = ufoid().id;
        let retirement = ufoid();
        let epoch = hifitime::Epoch::from_gregorian_utc(2026, 7, 13, 12, 0, 0, 0);
        let at: IntervalValue = (epoch, epoch).try_to_inline().unwrap();
        let mut space = TribleSet::new();
        space += entity! { ExclusiveId::force_ref(&person) @
            metadata::tag: &KIND_PERSON_ID,
        };
        space += entity! { &retirement @
            metadata::tag: &KIND_RETIRE_ID,
            relations::subject: &person,
            metadata::created_at: at,
        };

        assert!(person_ids(&space).contains(&person));
        assert!(!active_person_ids(&space).contains(&person));
    }
}
