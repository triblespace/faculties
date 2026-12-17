//! Occurrences: the due turns of a standing zooid.
//!
//! A zooid that already stands needs no second declaration to get a new
//! context each day, and an unchanged spawn writes nothing. What a schedule
//! (a timer) owns is its turns: each due slot submits one occurrence, whose
//! intrinsic core is the zooid and the slot, so a retry of the same slot names
//! the same occurrence and the next slot names a new one. The declaration it
//! was submitted under, and a host-local working directory with the host it
//! belongs to, annotate it. The declaration decides nothing: a due turn is
//! the zooid's and moves with it, to whichever host its standing declaration
//! places it on. Only a host-local directory binds a turn to a host.
//!
//! Three facts stay apart. Submitted: the occurrence exists. Started: a run
//! names it ([`attrs::occurrence`]). Completed: that run's settlement (its
//! end time and exit). Nothing else is written about an occurrence, and
//! nothing answers it.
//!
//! One context of a zooid at a time: a slot that comes due while a context
//! runs stays pending, and a later slot supersedes it. Of a zooid's
//! occurrences that no run names, only the newest is pending; every older one
//! is superseded. A scheduled declaration takes an ordinary initial turn
//! and returns. Its later occurrences can then start new one-turn runs
//! without a new declaration. Set the `scheduled` field on `zooid_spawn` or pass
//! `--scheduled` to `zooid spawn` for Claude or Codex (including an auto choice of either).
//! The disposition and supersession are read, never written, so a reader on any host sees
//! the same disposition from the same facts.

use std::collections::BTreeSet;
use std::path::{Component, Path};

use anyhow::{bail, Result};
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

use super::operations::read_text;
use super::{host_text, HostKey, IntervalValue, TextHandle};
use crate::schemas::archive::archive as archive_attrs;
use crate::schemas::spawn::{spawn as attrs, KIND_OCCURRENCE, KIND_RUN};
use crate::storage::FactArchive;

/// What one occurrence says.
#[derive(Clone, Debug)]
pub struct OccurrenceFacts {
    pub zooid: Id,
    /// The schedule's name for the due turn, e.g.
    /// `nightly-care/wiki/2026-12-02`.
    pub slot: String,
    /// The declaration it was submitted under. Like everything below, an
    /// annotation.
    pub under: Option<Id>,
    /// A host-local working directory, and the host it belongs to.
    pub local: Option<(HostKey, String)>,
    pub author: Option<Id>,
    pub submitted_at: Option<IntervalValue>,
    pub reason: Option<String>,
}

/// The occurrence of `zooid` for `slot`: the id its core derives.
pub fn occurrence_id(zooid: Id, slot: &str) -> Id {
    occurrence_core(zooid, slot)
        .root()
        .expect("an occurrence has one intrinsic root")
}

fn occurrence_core(zooid: Id, slot: &str) -> Fragment {
    let slot = super::text_handle(slot);
    entity! { _ @
        metadata::tag: KIND_OCCURRENCE,
        attrs::zooid: zooid,
        attrs::slot: slot,
    }
}

/// An occurrence: kind, zooid and slot as its intrinsic core, the rest as
/// annotations. Returns the fragment and the id.
pub fn occurrence_fragment(occurrence: &OccurrenceFacts) -> (Fragment, Id) {
    let core = occurrence_core(occurrence.zooid, &occurrence.slot);
    let id = core.root().expect("an occurrence has one intrinsic root");
    let mut fragment = Fragment::empty();
    fragment += core;
    fragment.put::<UTF8String, _>(occurrence.slot.clone());
    let reason = occurrence
        .reason
        .as_ref()
        .map(|text| fragment.put::<UTF8String, _>(text.clone()));
    let (host, workdir) = match &occurrence.local {
        Some((host, workdir)) => (
            Some(*host),
            Some(fragment.put::<UTF8String, _>(workdir.clone())),
        ),
        None => (None, None),
    };
    fragment += entity! { ExclusiveId::force_ref(&id) @
        attrs::under?: occurrence.under,
        attrs::host?: host,
        attrs::workdir?: workdir,
        archive_attrs::author?: occurrence.author,
        metadata::created_at?: occurrence.submitted_at,
        attrs::reason?: reason,
    };
    (fragment, id)
}

/// The occurrence a run realised, annotating the run.
pub fn started_fragment(run: Id, occurrence: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&run) @ attrs::occurrence: occurrence }
}

/// What became of an occurrence, read from the facts alone.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Disposition {
    /// No run names it, and no later occurrence of its zooid exists: the
    /// next context of the zooid that a host starts realises it.
    Pending,
    /// No run names it, and a later occurrence of its zooid exists: it will
    /// not start. The newest one is `by`.
    Superseded { by: Id },
    /// A run names it. `finished` says whether settlement recorded that
    /// run's end; several runs are shown as they are.
    Started { runs: Vec<Id>, finished: bool },
}

/// One occurrence as an observation holds it. Every field after `id` is a
/// list, for a merge can hold several values and a partial replica none.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Occurrence {
    pub id: Id,
    pub slot: Vec<String>,
    pub under: Vec<Id>,
    pub host: Vec<HostKey>,
    pub workdir: Vec<String>,
    pub author: Vec<Id>,
    pub submitted_at: Vec<IntervalValue>,
    pub reason: Vec<String>,
    pub disposition: Disposition,
}

impl Occurrence {
    /// Its slot in words.
    pub fn slot_text(&self) -> String {
        super::operations::join(&self.slot)
    }

    /// The host-local working directory it carries for `host`: `Ok(None)`
    /// when it carries none, an error when it belongs to another host or
    /// says several things.
    pub fn workdir_on(&self, host: HostKey) -> Result<Option<String>> {
        match (self.host.as_slice(), self.workdir.as_slice()) {
            ([], []) => Ok(None),
            ([own], [workdir]) if *own == host => Ok(Some(workdir.clone())),
            ([own], [_]) => bail!(
                "occurrence {:x}'s working directory belongs to host {}",
                self.id,
                host_text(*own)
            ),
            (hosts, workdirs) => bail!(
                "occurrence {:x} names {} host(s) and {} working director(ies); it needs one of each",
                self.id,
                hosts.len(),
                workdirs.len()
            ),
        }
    }

    /// One line for `zooid show`.
    pub fn line(&self) -> String {
        let state = match &self.disposition {
            Disposition::Pending => "pending: the next context started here realises it".to_owned(),
            Disposition::Superseded { by } => format!("superseded by {by:x}; it will not start"),
            Disposition::Started { runs, finished } => format!(
                "started by run {}{}",
                super::operations::ids(runs),
                if *finished {
                    ", ended"
                } else {
                    ", not settled yet"
                }
            ),
        };
        let mut line = format!(
            "occurrence {:x} slot {}: {state}",
            self.id,
            self.slot_text()
        );
        if !self.workdir.is_empty() {
            line.push_str(&format!(
                "; directory {} on {}",
                super::operations::join(&self.workdir),
                self.host
                    .iter()
                    .map(|host| host_text(*host))
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        if !self.under.is_empty() {
            line.push_str(&format!(
                "; under declaration {}",
                super::operations::ids(&self.under)
            ));
        }
        line
    }
}

/// Every occurrence of `zooid`, oldest submission first, each with its
/// disposition.
pub(super) fn occurrences_of<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    zooid: Id,
) -> Vec<Occurrence> {
    let texts = |handles: Vec<TextHandle>| -> Vec<String> {
        handles
            .into_iter()
            .map(|handle| read_text(reader, handle).unwrap_or_else(|| super::handle_text(handle)))
            .collect()
    };
    let ids: BTreeSet<Id> = find!(
        occurrence: Id,
        pattern!(facts, [{ ?occurrence @
            metadata::tag: KIND_OCCURRENCE,
            attrs::zooid: zooid,
        }])
    )
    .collect();
    let mut occurrences: Vec<(i128, Occurrence)> = ids
        .into_iter()
        .map(|id| {
            let submitted_at: Vec<IntervalValue> = find!(
                at: IntervalValue,
                pattern!(facts, [{ id @ metadata::created_at: ?at }])
            )
            .collect();
            let runs: Vec<Id> = find!(
                run: Id,
                pattern!(facts, [{ ?run @ metadata::tag: KIND_RUN, attrs::occurrence: id }])
            )
            .collect();
            let finished = !runs.is_empty()
                && runs.iter().all(|&run| {
                    find!(
                        at: IntervalValue,
                        pattern!(facts, [{ run @ metadata::finished_at: ?at }])
                    )
                    .next()
                    .is_some()
                });
            let occurrence = Occurrence {
                id,
                slot: texts(
                    find!(text: TextHandle, pattern!(facts, [{ id @ attrs::slot: ?text }]))
                        .collect(),
                ),
                under: find!(d: Id, pattern!(facts, [{ id @ attrs::under: ?d }])).collect(),
                host: find!(host: HostKey, pattern!(facts, [{ id @ attrs::host: ?host }]))
                    .collect(),
                workdir: texts(
                    find!(text: TextHandle, pattern!(facts, [{ id @ attrs::workdir: ?text }]))
                        .collect(),
                ),
                author: find!(who: Id, pattern!(facts, [{ id @ archive_attrs::author: ?who }]))
                    .collect(),
                reason: texts(
                    find!(text: TextHandle, pattern!(facts, [{ id @ attrs::reason: ?text }]))
                        .collect(),
                ),
                disposition: if runs.is_empty() {
                    Disposition::Pending
                } else {
                    Disposition::Started { runs, finished }
                },
                submitted_at,
            };
            (
                super::operations::earliest(&occurrence.submitted_at),
                occurrence,
            )
        })
        .collect();
    // Oldest submission first; one with no readable time sorts first rather
    // than hiding, and the id breaks ties.
    occurrences.sort_by_key(|(at, occurrence)| (*at, occurrence.id));
    let mut occurrences: Vec<Occurrence> = occurrences
        .into_iter()
        .map(|(_, occurrence)| occurrence)
        .collect();
    if let Some(newest) = occurrences.last().map(|occurrence| occurrence.id) {
        let count = occurrences.len();
        for occurrence in &mut occurrences[..count - 1] {
            if occurrence.disposition == Disposition::Pending {
                occurrence.disposition = Disposition::Superseded { by: newest };
            }
        }
    }
    occurrences
}

/// The one pending occurrence among `occurrences`, if one is.
pub fn pending(occurrences: &[Occurrence]) -> Option<&Occurrence> {
    occurrences
        .iter()
        .find(|occurrence| occurrence.disposition == Disposition::Pending)
}

/// A portable working directory: a relative path of plain names, resolved by each
/// host under its own workdir root. Returned normalised with `/`.
pub fn portable_workdir(text: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        bail!("the relative working directory is empty");
    }
    let mut parts = Vec::new();
    for component in Path::new(text).components() {
        match component {
            Component::Normal(part) => match part.to_str() {
                Some(part) => parts.push(part.to_owned()),
                None => bail!("relative working directory {text:?} is not UTF-8"),
            },
            Component::CurDir => {}
            _ => bail!(
                "relative working directory {text:?} must be a relative path of plain names (no `/` at its \
                 start, no `..`): each host resolves it under its own workdir root. A \
                 directory on one host is an occurrence's (`--slot-workdir`)"
            ),
        }
    }
    if parts.is_empty() {
        bail!("relative working directory {text:?} names no directory");
    }
    Ok(parts.join("/"))
}

/// A slot's text, checked: one line, not empty.
pub fn slot_text(text: &str) -> Result<String> {
    let text = text.trim();
    if text.is_empty() {
        bail!("the slot is empty");
    }
    if text.contains('\n') {
        bail!("a slot is one line");
    }
    Ok(text.to_owned())
}
