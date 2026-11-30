//! A named zooid's brief, as part of what it is now: its lineage of briefs.
//!
//! A zooid begins with a brief, and that first brief is its identity core
//! ([`super::spawn_core`]): it stays the zooid's for good, and readable. A
//! zooid named with `--name` can be given another brief later, as an ordinary
//! step in its lineage (JP, 20 Nov: a zooid is defined by its current state
//! and the lineage of its previous states, not by its initial setup). Each
//! such step is a brief revision: its core holds the zooid, the brief and the
//! revisions it follows, so recording the same brief again over the same
//! heads names the same revision, and two writers who record different briefs
//! over the same heads write two revisions that both stay visible. Who
//! recorded it, when and why annotate it.
//!
//! What the zooid's brief is now: the brief of its newest head, a revision no
//! other revision of it follows, or its first brief when it has none. Several
//! heads are two observations, never an error and never a refusal: the one
//! recorded latest is current, and on equal times the larger brief hash. A
//! head with no readable time sorts before any time. The next revision
//! recorded here follows every head it saw, which joins them again.
//!
//! A zooid whose name is its brief's hash (two proquints, with or without a
//! colony prefix) is named by that brief: another brief would be another
//! zooid, so it takes none. A run keeps the brief it started with; the next
//! run of the zooid, by hand or by `zooid next-context`, starts from its
//! brief now, and records which brief that was.

use std::collections::BTreeSet;
use std::fmt::Write as _;

use anyhow::{anyhow, bail, Result};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

use super::operations::{ids, join, observe_scope, read_text};
use super::{IntervalValue, Spawn, TextHandle};
use crate::relations::Relations;
use crate::schemas::archive::archive as archive_attrs;
use crate::schemas::spawn::{spawn as attrs, DEFAULT_SCOPE_ID, KIND_BRIEF, KIND_SPAWN};
use crate::storage::FactArchive;

/// What one brief revision says.
#[derive(Clone, Debug)]
pub struct BriefFacts {
    pub zooid: Id,
    /// The brief, verbatim.
    pub brief: String,
    /// The revisions it follows: every head its writer saw.
    pub follows: Vec<Id>,
    /// Who recorded it. Like everything below, an annotation.
    pub author: Option<Id>,
    pub recorded_at: Option<IntervalValue>,
    pub reason: Option<String>,
}

/// A brief revision: zooid, brief and what it follows as its intrinsic core,
/// the rest as annotations. Returns the fragment, the id and the brief's
/// handle. An empty brief refuses.
pub fn brief_fragment(revision: &BriefFacts) -> Result<(Fragment, Id, TextHandle)> {
    if revision.brief.trim().is_empty() {
        bail!("the brief is empty");
    }
    let mut fragment = Fragment::empty();
    let brief = fragment.put::<UTF8String, _>(revision.brief.clone());
    let follows = revision.follows.clone();
    let core = entity! { _ @
        metadata::tag: KIND_BRIEF,
        attrs::zooid: revision.zooid,
        attrs::brief: brief,
        attrs::follows*: follows,
    };
    let id = core
        .root()
        .expect("a brief revision has one intrinsic root");
    fragment += core;
    let reason = revision
        .reason
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    fragment += entity! { ExclusiveId::force_ref(&id) @
        archive_attrs::author?: revision.author,
        metadata::created_at?: revision.recorded_at,
        attrs::reason?: reason,
    };
    Ok((fragment, id, brief))
}

/// Every brief revision of `zooid`.
fn revisions<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    find!(
        revision: Id,
        pattern!(facts, [{ ?revision @ metadata::tag: KIND_BRIEF, attrs::zooid: zooid }])
    )
    .collect()
}

/// The brief revisions of `zooid` that no other revision of it follows.
pub fn brief_heads<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    let followed: BTreeSet<Id> = find!(
        (later: Id, earlier: Id),
        pattern!(facts, [{ ?later @
            metadata::tag: KIND_BRIEF,
            attrs::zooid: zooid,
            attrs::follows: ?earlier,
        }])
    )
    .filter(|(later, earlier)| later != earlier)
    .map(|(_, earlier)| earlier)
    .collect();
    revisions(facts, zooid)
        .difference(&followed)
        .copied()
        .collect()
}

/// One brief revision as an observation holds it. Every field is a list,
/// for a merge can hold several values and a partial replica none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BriefRevision {
    pub id: Id,
    pub brief: Vec<TextHandle>,
    pub follows: Vec<Id>,
    pub author: Vec<Id>,
    pub recorded_at: Vec<IntervalValue>,
    pub reason: Vec<String>,
}

impl BriefRevision {
    /// Its sort key for "recorded latest": its latest readable time in TAI
    /// nanoseconds, `i128::MIN` when none is readable.
    fn latest(&self) -> i128 {
        self.recorded_at
            .iter()
            .filter_map(|at| {
                at.try_from_inline::<(hifitime::Epoch, hifitime::Epoch)>()
                    .ok()
            })
            .map(|(from, _)| from.to_tai_duration().total_nanoseconds())
            .max()
            .unwrap_or(i128::MIN)
    }
}

fn revision_view<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    id: Id,
) -> BriefRevision {
    BriefRevision {
        id,
        brief: find!(text: TextHandle, pattern!(facts, [{ id @ attrs::brief: ?text }])).collect(),
        follows: find!(to: Id, pattern!(facts, [{ id @ attrs::follows: ?to }])).collect(),
        author: find!(who: Id, pattern!(facts, [{ id @ archive_attrs::author: ?who }])).collect(),
        recorded_at: find!(
            at: IntervalValue,
            pattern!(facts, [{ id @ metadata::created_at: ?at }])
        )
        .collect(),
        reason: find!(text: TextHandle, pattern!(facts, [{ id @ attrs::reason: ?text }]))
            .map(|handle| read_text(reader, handle).unwrap_or_else(|| super::handle_text(handle)))
            .collect(),
    }
}

/// A zooid's briefs as a view holds them.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Briefed {
    /// The brief it began with: its identity core.
    pub first: TextHandle,
    /// Its brief now ([`current`]).
    pub current: TextHandle,
    /// That brief's text, when it is here.
    pub current_text: Option<String>,
    /// The revision `current` came from; `None` when it is still `first`.
    pub current_from: Option<Id>,
    /// Its brief revisions that nothing follows, each with its briefs.
    pub heads: Vec<BriefRevision>,
    /// Earlier revisions, each followed by another.
    pub followed: usize,
}

impl Briefed {
    /// Whether its brief has changed since it began.
    pub fn changed(&self) -> bool {
        self.current != self.first
    }

    /// The head `current` came from, when one did.
    pub fn current_head(&self) -> Option<&BriefRevision> {
        let from = self.current_from?;
        self.heads.iter().find(|head| head.id == from)
    }

    pub(super) fn show(&self, out: &mut String) {
        let Some(head) = self.current_head() else {
            return;
        };
        let by = if head.author.is_empty() {
            "an unrecorded writer".to_owned()
        } else {
            ids(&head.author)
        };
        let at = if head.recorded_at.is_empty() {
            "an unrecorded time".to_owned()
        } else {
            join(
                &head
                    .recorded_at
                    .iter()
                    .map(|at| crate::care::format_time(*at))
                    .collect::<Vec<_>>(),
            )
        };
        writeln!(
            out,
            "brief now: {} (changed {at} by {by}, revision {:x}; {} earlier revision(s))",
            super::handle_text(self.current),
            head.id,
            self.followed
        )
        .unwrap();
        for why in &head.reason {
            writeln!(out, "  why: {why}").unwrap();
        }
        if self.heads.len() > 1 {
            writeln!(
                out,
                "  {} brief revisions stand and none follows the others; the one recorded \
                 latest is current: {}",
                self.heads.len(),
                self.heads
                    .iter()
                    .map(|head| format!("{:x}", head.id))
                    .collect::<Vec<_>>()
                    .join(", ")
            )
            .unwrap();
        }
    }
}

/// The brief a set of heads makes current: the (time, brief hash) largest
/// over every brief of every head, `first` when there are none.
pub fn current<'a>(
    first: TextHandle,
    heads: impl IntoIterator<Item = &'a BriefRevision>,
) -> (TextHandle, Option<Id>) {
    heads
        .into_iter()
        .flat_map(|head| head.brief.iter().map(move |brief| (head, *brief)))
        .max_by(|(a, a_brief), (b, b_brief)| {
            (a.latest(), a_brief.raw, a.id).cmp(&(b.latest(), b_brief.raw, b.id))
        })
        .map(|(head, brief)| (brief, Some(head.id)))
        .unwrap_or((first, None))
}

pub(super) fn briefed_view<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    zooid: Id,
    first: TextHandle,
) -> Briefed {
    let heads: Vec<BriefRevision> = brief_heads(facts, zooid)
        .into_iter()
        .map(|id| revision_view(facts, reader, id))
        .collect();
    let (current, current_from) = current(first, &heads);
    Briefed {
        first,
        current,
        current_text: read_text(reader, current),
        current_from,
        followed: revisions(facts, zooid).len() - heads.len(),
        heads,
    }
}

/// Whether `name` is the name its first brief hashes to: that brief's two
/// proquints, alone or after a colony prefix. Such a zooid is named by its
/// brief and takes no other.
pub fn named_by_brief(name: &str, first: TextHandle) -> bool {
    let hashed = super::name_for(first);
    name == hashed || name.ends_with(&format!("-{hashed}"))
}

/// What to record as a zooid's brief.
#[derive(Clone, Debug)]
pub struct BriefRequest {
    /// The zooid's name.
    pub name: String,
    /// The new brief, verbatim.
    pub brief: String,
    pub reason: Option<String>,
    /// The persona recording it (label or id).
    pub persona: String,
}

/// What a `zooid brief` call recorded.
#[derive(Clone, Debug)]
pub struct Briefing {
    /// The revision recorded, or the one that already said it.
    pub revision: Option<Id>,
    pub brief: TextHandle,
    /// The heads the new revision follows.
    pub follows: Vec<Id>,
    /// The brief already was the zooid's brief now: nothing was written.
    pub already: bool,
}

impl Briefing {
    pub(super) fn line(&self, name: &str) -> String {
        let brief = super::handle_text(self.brief);
        if self.already {
            return format!("{brief} already is {name}'s brief; nothing written");
        }
        let revision = self
            .revision
            .map(|id| format!("{id:x}"))
            .unwrap_or_default();
        let follows = match self.follows.as_slice() {
            [] => "its first".to_owned(),
            follows => format!("following {}", ids(follows)),
        };
        format!(
            "{name}'s brief is now {brief} (revision {revision}, {follows}). Its next run starts \
             from it; a run already going keeps the brief it started with"
        )
    }
}

impl Spawn {
    /// `zooid brief`: record a new brief for a named zooid, following every
    /// brief revision of it here. Starts, stops and asks nothing; its first
    /// brief stays its identity and stays readable. A zooid named by its
    /// brief's hash refuses. A brief that already is its brief now, with one
    /// head or none, writes nothing.
    pub fn rebrief(&self, request: &BriefRequest) -> Result<Briefing> {
        let author =
            match Relations::with_storage(self.storage().clone()).person_state(&request.persona)? {
                Some(state) if !state.retired => state.person,
                Some(_) => bail!("persona {} is retired", request.persona),
                None => bail!("no persona matches {}", request.persona),
            };
        if request.brief.trim().is_empty() {
            bail!("the brief is empty");
        }
        let view = self.show(&request.name)?;
        if named_by_brief(&view.name, view.brief) {
            bail!(
                "{} is named by its brief's hash: that brief is what it is, so it takes no other. \
                 Spawn the new brief as its own zooid, or name one with --name",
                view.name
            );
        }
        let handle = super::text_handle(&request.brief);
        if view.briefed.heads.len() <= 1 && view.briefed.current == handle {
            return Ok(Briefing {
                revision: view.briefed.current_from,
                brief: handle,
                follows: view
                    .briefed
                    .current_head()
                    .map(|head| head.follows.clone())
                    .unwrap_or_default(),
                already: true,
            });
        }
        let follows: Vec<Id> = view.briefed.heads.iter().map(|head| head.id).collect();
        let (fragment, revision, brief) = brief_fragment(&BriefFacts {
            zooid: view.id,
            brief: request.brief.clone(),
            follows: follows.clone(),
            author: Some(author),
            recorded_at: Some(crate::clock::point_now()?),
            reason: request
                .reason
                .as_ref()
                .filter(|text| !text.trim().is_empty())
                .cloned(),
        })?;
        self.publish(fragment)?;
        Ok(Briefing {
            revision: Some(revision),
            brief,
            follows,
            already: false,
        })
    }

    /// The zooid a launch of `brief` runs, when the brief is not its first:
    /// the zooid named `given` whose brief now is `brief`. `None` when none
    /// is, and the brief's own zooid ([`super::spawn_core`]) is the one.
    pub(super) fn rebriefed_zooid(
        &self,
        brief: TextHandle,
        given: Option<&str>,
    ) -> Result<Option<Id>> {
        let Some(given) = given else {
            return Ok(None);
        };
        let name = super::text_handle(given.trim());
        observe_scope(
            self.storage(),
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| {
                let found: Vec<(Id, TextHandle)> = find!(
                    (zooid: Id, first: TextHandle),
                    pattern!(facts, [{ ?zooid @
                        metadata::tag: KIND_SPAWN,
                        attrs::name: name,
                        attrs::brief: ?first,
                    }])
                )
                .collect();
                Ok(match found.as_slice() {
                    [(zooid, first)] if *first != brief => {
                        let briefed = briefed_view(facts, reader, *zooid, *first);
                        (briefed.current == brief).then_some(*zooid)
                    }
                    _ => None,
                })
            },
        )
    }

    /// A launch runs the zooid's brief now: refuse one that hands it any
    /// other, such as its first brief after it was given another.
    pub(super) fn require_current_brief(
        &self,
        zooid: Id,
        name: &str,
        brief: TextHandle,
    ) -> Result<()> {
        let briefed = observe_scope(
            self.storage(),
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| {
                let first = find!(
                    first: TextHandle,
                    pattern!(facts, [{ zooid @ metadata::tag: KIND_SPAWN, attrs::brief: ?first }])
                )
                .next();
                Ok(first.map(|first| briefed_view(facts, reader, zooid, first)))
            },
        )?;
        match briefed {
            Some(briefed) if briefed.current != brief => Err(anyhow!(
                "{name}'s brief is now {} (revision {}), not {}: a run starts from a zooid's \
                 brief now. Run it with that brief, or record this one first with `zooid brief \
                 {name} --brief FILE`",
                super::handle_text(briefed.current),
                briefed
                    .current_from
                    .map(|id| format!("{id:x}"))
                    .unwrap_or_else(|| "its first".to_owned()),
                super::handle_text(brief)
            )),
            _ => Ok(()),
        }
    }
}
