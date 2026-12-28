//! Where and how a zooid lives: the declaration, its one writer, its reader.
//!
//! A declaration is a fact about a zooid, not a message to a host. Its core
//! holds the zooid, one place (a host, any host, or at rest), the model it
//! binds when it binds one, and the declarations it follows, so two
//! declarations that follow the same one and differ are two entities and
//! both stay visible. What a zooid declares now is its heads: the
//! declarations about it that no other declaration about it follows.
//!
//! [`placed`] says what one host should consider. Only one head, with one
//! place that is this host, whose zooid has one name and one archived tail
//! (or none), leads anywhere from here. Every other declared zooid is
//! returned with the reason nothing follows here: a rest, an open place,
//! another host, several heads, or a history that cannot say where it ends.
//! Nothing is started, answered or written, and whether the zooid already
//! runs is not asked: not starting it twice at once is for its owner on that
//! host. The tip it returns is what this
//! scope's archive held when it was read; the node checks it again under its
//! own WRITE before opening.
//!
//! The readers are open world. A second place or model on one declaration, a
//! place this build does not know, or any other fact beside it is shown.

pub use super::rights::{allows_tool, Access, Rights};
use std::collections::BTreeSet;
use std::fmt::Write as _;

use anyhow::{anyhow, bail, Result};
use triblespace::core::collection::CollectionHandle;
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

use super::occurrence::{
    occurrence_fragment, occurrence_id, occurrences_of, Disposition, Occurrence, OccurrenceFacts,
};
use super::operations::{ids, join, observe_scope, read_text, stored_names};
use super::{
    host_text, Briefing, CoverWish, HostKey, IntervalValue, Launched, Provider, Spawn, SpawnView,
    TextHandle,
};
use crate::relations::Relations;
use crate::schemas::archive::archive as archive_attrs;
use crate::schemas::spawn::{
    spawn as attrs, DEFAULT_SCOPE_ID, KIND_DECLARATION, KIND_OCCURRENCE, KIND_RUN, KIND_SPAWN,
    PLACE_ANY_HOST, PLACE_AT_REST, TAG_ADDRESSED_ONLY, TAG_DESPAWN, TAG_SCHEDULED,
};
use crate::storage::{FactArchive, Storage};
use std::path::PathBuf;

/// Where a zooid lives.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Place {
    /// On the host with this node key.
    Host(HostKey),
    /// On whichever host takes it up.
    AnyHost,
    /// Nowhere: it exists and rests.
    Rest,
}

impl Place {
    fn host(self) -> Option<HostKey> {
        match self {
            Place::Host(host) => Some(host),
            Place::AnyHost | Place::Rest => None,
        }
    }

    fn open(self) -> Option<Id> {
        match self {
            Place::Host(_) => None,
            Place::AnyHost => Some(PLACE_ANY_HOST),
            Place::Rest => Some(PLACE_AT_REST),
        }
    }
}

/// A host key from 64 hex digits.
pub fn parse_host(text: &str) -> Result<HostKey> {
    let raw: [u8; 32] = hex::decode(text.trim())
        .ok()
        .and_then(|bytes| bytes.try_into().ok())
        .ok_or_else(|| anyhow!("host {text:?} is not a node key (64 hex digits)"))?;
    Ok(Inline::new(raw))
}

/// What one declaration says.
#[derive(Clone, Debug)]
pub struct DeclarationFacts {
    pub zooid: Id,
    pub place: Place,
    /// The immutable model specification it binds, when it binds one.
    pub model_spec: Option<Id>,
    /// The declarations it follows.
    pub follows: Vec<Id>,
    /// How its contexts start where a harness starts them: provider,
    /// effort, portable working directory. In its core.
    pub launch: LaunchWish,
    /// The cover share and window its contexts ask for. In its core.
    pub cover: super::CoverWish,
    /// Who recorded it. Like everything below, an annotation.
    pub author: Option<Id>,
    pub declared_at: Option<IntervalValue>,
    pub host_label: Option<String>,
    pub model_label: Option<String>,
    pub reason: Option<String>,
    /// A despawn: the zooid at rest because its purpose is fulfilled
    /// ([`TAG_DESPAWN`]). Only a declaration at rest is one.
    pub despawn: bool,
    /// The despawn's optional report.
    pub report: Option<String>,
}

/// A declaration: zooid, place, bound model and what it follows as its
/// intrinsic core, the rest as annotations. Returns the fragment and the id.
pub fn declaration_fragment(declaration: &DeclarationFacts) -> (Fragment, Id) {
    let follows = declaration.follows.clone();
    let launch = &declaration.launch;
    let provider = launch.provider.map(|provider| provider.name().to_owned());
    let handle = |text: &Option<String>| text.as_deref().map(super::text_handle);
    let empty = Rights::default();
    let rights = launch.rights.as_ref().unwrap_or(&empty);
    let core = entity! { _ @
        metadata::tag?: launch.rights.is_some().then_some(crate::schemas::spawn::TAG_SCOPED),
        attrs::may_read*: rights.read.iter().copied(),
        attrs::may_write*: rights.write.iter().copied(),
        attrs::may_delegate*: rights.delegate.iter().copied(),
        metadata::tag: KIND_DECLARATION,
        metadata::tag?: launch.addressed_only.then_some(TAG_ADDRESSED_ONLY),
        metadata::tag?: launch.scheduled.then_some(TAG_SCHEDULED),
        attrs::zooid: declaration.zooid,
        attrs::host?: declaration.place.host(),
        attrs::place?: declaration.place.open(),
        attrs::model_spec?: declaration.model_spec,
        attrs::follows*: follows,
        attrs::provider?: handle(&provider),
        attrs::effort?: handle(&launch.effort),
        attrs::relative_workdir?: handle(&launch.relative_workdir),
        attrs::cover_percent?: declaration.cover.percent,
        attrs::window?: declaration.cover.window,
    };
    let id = core.root().expect("a declaration has one intrinsic root");
    let mut fragment = Fragment::empty();
    fragment += core;
    for text in [&provider, &launch.effort, &launch.relative_workdir]
        .into_iter()
        .flatten()
    {
        fragment.put::<UTF8String, _>(text.clone());
    }
    let mut text = |text: &Option<String>| {
        text.as_ref()
            .map(|text| fragment.put::<UTF8String, _>(text.clone()))
    };
    let host_label = text(&declaration.host_label);
    let model_label = text(&declaration.model_label);
    let reason = text(&declaration.reason);
    let report = text(&declaration.report);
    let despawn = (declaration.despawn && declaration.place == Place::Rest).then_some(TAG_DESPAWN);
    fragment += entity! { ExclusiveId::force_ref(&id) @
        archive_attrs::author?: declaration.author,
        metadata::created_at?: declaration.declared_at,
        attrs::host_label?: host_label,
        attrs::model?: model_label,
        attrs::reason?: reason,
        metadata::tag?: despawn,
        attrs::report?: report,
    };
    (fragment, id)
}

/// The declaration a run made true, annotating the run. A run's end, clean or
/// not, completes no declaration: it stands until another follows it, and a
/// later run goes on from the tail the history has then.
pub fn realises_fragment(run: Id, declaration: Id) -> Fragment {
    entity! { ExclusiveId::force_ref(&run) @ attrs::realises: declaration }
}

/// Every declaration about `zooid`.
fn declared<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    find!(
        declaration: Id,
        pattern!(facts, [{ ?declaration @
            metadata::tag: KIND_DECLARATION,
            attrs::zooid: zooid,
        }])
    )
    .collect()
}

/// What `zooid` declares now: the declarations about it that no other
/// declaration about it follows.
pub fn heads<P: TriblePattern>(facts: &P, zooid: Id) -> BTreeSet<Id> {
    let followed: BTreeSet<Id> = find!(
        (later: Id, earlier: Id),
        pattern!(facts, [{ ?later @
            metadata::tag: KIND_DECLARATION,
            attrs::zooid: zooid,
            attrs::follows: ?earlier,
        }])
    )
    .filter(|(later, earlier)| later != earlier)
    .map(|(_, earlier)| earlier)
    .collect();
    declared(facts, zooid)
        .difference(&followed)
        .copied()
        .collect()
}

/// The declarations under which the zooid has been living since it was last
/// placed from rest: `head`, and every declaration it follows back to, not
/// across, a rest. A move or a changed launch follows the declaration before
/// it, so contexts realising that one count as the zooid's; a placement after
/// a rest (a despawn, anyone's rest) begins anew.
pub(super) fn since_rest<P: TriblePattern>(facts: &P, head: Id) -> BTreeSet<Id> {
    let mut lineage = BTreeSet::new();
    let mut todo = vec![head];
    while let Some(id) = todo.pop() {
        if !lineage.insert(id) {
            continue;
        }
        for earlier in find!(earlier: Id, pattern!(facts, [{ id @ attrs::follows: ?earlier }])) {
            if !exists!(pattern!(facts, [{ earlier @ attrs::place: PLACE_AT_REST }])) {
                todo.push(earlier);
            }
        }
    }
    lineage
}

/// One declaration as an observation holds it. Every field is a list, for a
/// merge can hold several values and a partial replica none.
#[derive(Clone, Debug, PartialEq)]
pub struct Declaration {
    pub rights: Option<Rights>,
    pub id: Id,
    pub zooid: Vec<Id>,
    pub host: Vec<HostKey>,
    /// `PLACE_*`, or a place this build does not know.
    pub place: Vec<Id>,
    pub model_spec: Vec<Id>,
    pub follows: Vec<Id>,
    /// The provider, effort and portable working directory it asks for (from
    /// 2026-12-01; older declarations ask none).
    pub provider: Vec<String>,
    pub effort: Vec<String>,
    pub relative_workdir: Vec<String>,
    pub scheduled: bool,
    pub addressed_only: bool,
    /// The cover share and context window it asks for (from 2026-12-12;
    /// older declarations ask none).
    pub cover_percent: Vec<f64>,
    pub window: Vec<u64>,
    pub author: Vec<Id>,
    pub declared_at: Vec<IntervalValue>,
    pub host_label: Vec<String>,
    pub model_label: Vec<String>,
    pub reason: Vec<String>,
    /// Tagged a despawn ([`TAG_DESPAWN`]).
    pub despawn: bool,
    /// The despawn's report, when it gave one.
    pub report: Vec<String>,
}

impl Declaration {
    /// A despawn at rest, declared at or after `since`: the despawn that
    /// ends a context which started then.
    pub fn despawned_since(&self, since: hifitime::Epoch) -> bool {
        self.despawn
            && matches!(self.single_place(), Ok(Place::Rest))
            && self.declared_at.iter().any(|at| {
                at.try_from_inline::<(hifitime::Epoch, hifitime::Epoch)>()
                    .is_ok_and(|(from, _)| from >= since)
            })
    }

    /// Its one place. Several, none, or one this build does not know is an
    /// error saying which.
    pub fn single_place(&self) -> Result<Place> {
        match (self.host.as_slice(), self.place.as_slice()) {
            ([host], []) => Ok(Place::Host(*host)),
            ([], [place]) if *place == PLACE_ANY_HOST => Ok(Place::AnyHost),
            ([], [place]) if *place == PLACE_AT_REST => Ok(Place::Rest),
            ([], []) => bail!("declaration {:x} names no place", self.id),
            ([], [place]) => bail!(
                "declaration {:x} names a place this build does not know ({place:x})",
                self.id
            ),
            _ => bail!(
                "declaration {:x} names several places: {}",
                self.id,
                self.describe_place()
            ),
        }
    }

    /// Whether this says exactly that place, that bound model, that launch
    /// and that cover wish.
    fn says(
        &self,
        place: Place,
        model_spec: Option<Id>,
        launch: &LaunchWish,
        cover: &super::CoverWish,
    ) -> bool {
        let one = |value: &Option<String>| value.iter().cloned().collect::<Vec<_>>();
        self.rights == launch.rights
            && self.single_place().is_ok_and(|own| own == place)
            && self.model_spec == model_spec.into_iter().collect::<Vec<_>>()
            && self.provider == one(&launch.provider.map(|p| p.name().to_owned()))
            && self.effort == one(&launch.effort)
            && self.relative_workdir == one(&launch.relative_workdir)
            && self.scheduled == launch.scheduled
            && self.addressed_only == launch.addressed_only
            && self
                .cover_percent
                .iter()
                .map(|percent| percent.to_bits())
                .eq(cover.percent.iter().map(|percent| percent.to_bits()))
            && self.window == cover.window.into_iter().collect::<Vec<_>>()
    }

    /// The cover wish it asks for, at most one value each: several values of
    /// one field (a merge of two writers) are an error saying which.
    pub fn cover(&self) -> Result<super::CoverWish> {
        let percent = match self.cover_percent.as_slice() {
            [] => None,
            [percent] => Some(*percent),
            several => bail!(
                "declaration {:x} asks for {} cover percents",
                self.id,
                several.len()
            ),
        };
        let window = match self.window.as_slice() {
            [] => None,
            [window] => Some(*window),
            several => bail!(
                "declaration {:x} asks for {} context windows",
                self.id,
                several.len()
            ),
        };
        Ok(super::CoverWish { percent, window })
    }

    /// The launch it asks for, one value each: several values of one field
    /// (a merge of two writers) are an error saying which.
    pub fn launch(&self) -> Result<LaunchWish> {
        let one = |what: &str, values: &[String]| -> Result<Option<String>> {
            match values {
                [] => Ok(None),
                [value] => Ok(Some(value.clone())),
                several => bail!(
                    "declaration {:x} asks for several {what}: {}",
                    self.id,
                    join(several)
                ),
            }
        };
        Ok(LaunchWish {
            rights: self.rights.clone(),
            scheduled: self.scheduled,
            addressed_only: self.addressed_only,
            provider: one("providers", &self.provider)?
                .map(|name| Provider::parse(&name))
                .transpose()?,
            effort: one("efforts", &self.effort)?,
            relative_workdir: one("relative working directories", &self.relative_workdir)?,
        })
    }

    /// Its place or places, in words.
    pub fn describe_place(&self) -> String {
        let mut places: Vec<String> = self
            .host
            .iter()
            .map(|host| match self.host_label.as_slice() {
                [] => format!("host {}", host_text(*host)),
                labels => format!("host {} ({})", host_text(*host), join(labels)),
            })
            .collect();
        places.extend(self.place.iter().map(|place| match *place {
            PLACE_ANY_HOST => "any host".to_owned(),
            PLACE_AT_REST => "at rest".to_owned(),
            other => format!("place {other:x}, unknown here"),
        }));
        join(&places)
    }
}

pub(super) fn declaration_view<R: BlobStoreGet + ?Sized>(
    facts: &impl TriblePattern,
    reader: &R,
    id: Id,
) -> Declaration {
    let texts = |handles: Vec<TextHandle>| -> Vec<String> {
        handles
            .into_iter()
            .map(|handle| read_text(reader, handle).unwrap_or_else(|| super::handle_text(handle)))
            .collect()
    };
    Declaration {
        rights: Rights::read_from(facts, id),
        addressed_only: exists!(pattern!(facts, [{ id @ metadata::tag: TAG_ADDRESSED_ONLY }])),
        scheduled: exists!(pattern!(facts, [{ id @ metadata::tag: TAG_SCHEDULED }])),
        id,
        zooid: find!(id_: Id, pattern!(facts, [{ id @ attrs::zooid: ?id_ }])).collect(),
        host: find!(host: HostKey, pattern!(facts, [{ id @ attrs::host: ?host }])).collect(),
        place: find!(place: Id, pattern!(facts, [{ id @ attrs::place: ?place }])).collect(),
        model_spec: find!(spec: Id, pattern!(facts, [{ id @ attrs::model_spec: ?spec }])).collect(),
        follows: find!(to: Id, pattern!(facts, [{ id @ attrs::follows: ?to }])).collect(),
        provider: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::provider: ?text }])).collect(),
        ),
        effort: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::effort: ?text }])).collect(),
        ),
        relative_workdir: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::relative_workdir: ?text }]))
                .collect(),
        ),
        cover_percent: find!(
            percent: f64,
            pattern!(facts, [{ id @ attrs::cover_percent: ?percent }])
        )
        .collect(),
        window: find!(window: u64, pattern!(facts, [{ id @ attrs::window: ?window }])).collect(),
        author: find!(who: Id, pattern!(facts, [{ id @ archive_attrs::author: ?who }])).collect(),
        declared_at: find!(
            at: IntervalValue,
            pattern!(facts, [{ id @ metadata::created_at: ?at }])
        )
        .collect(),
        host_label: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::host_label: ?text }])).collect(),
        ),
        model_label: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::model: ?text }])).collect(),
        ),
        reason: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::reason: ?text }])).collect(),
        ),
        despawn: exists!(pattern!(facts, [{ id @ metadata::tag: TAG_DESPAWN }])),
        report: texts(
            find!(text: TextHandle, pattern!(facts, [{ id @ attrs::report: ?text }])).collect(),
        ),
    }
}

/// A zooid's declarations as a view holds them.
#[derive(Clone, Debug, PartialEq)]
pub struct Declared {
    /// What it declares now.
    pub heads: Vec<Declaration>,
    /// Earlier declarations, each followed by another.
    pub followed: usize,
}

pub(crate) fn declared_view<R: BlobStoreGet + ?Sized>(
    facts: &impl TriblePattern,
    reader: &R,
    zooid: Id,
) -> Declared {
    let heads = heads(facts, zooid);
    Declared {
        followed: declared(facts, zooid).len() - heads.len(),
        heads: heads
            .into_iter()
            .map(|id| declaration_view(facts, reader, id))
            .collect(),
    }
}

impl Declared {
    pub(super) fn show(&self, out: &mut String) {
        if self.heads.is_empty() && self.followed > 0 {
            writeln!(
                out,
                "declares nothing now: each of its {} declaration(s) is followed by another",
                self.followed
            )
            .unwrap();
        }
        if self.heads.len() > 1 {
            writeln!(
                out,
                "{} declarations stand, none following the others; nothing follows from them \
                 until one does",
                self.heads.len()
            )
            .unwrap();
        }
        for head in &self.heads {
            let despawned = if head.despawn { "despawned, " } else { "" };
            write!(
                out,
                "declares: {despawned}{} (declaration {:x}",
                head.describe_place(),
                head.id
            )
            .unwrap();
            for at in &head.declared_at {
                write!(out, ", {}", crate::care::format_time(*at)).unwrap();
            }
            if !head.author.is_empty() {
                write!(out, ", by {}", ids(&head.author)).unwrap();
            }
            writeln!(out, ")").unwrap();
            if let Some(rights) = &head.rights {
                writeln!(
                    out,
                    "  workspace roots: {} read, {} write, {} delegate",
                    rights.read.len(),
                    rights.write.len(),
                    rights.delegate.len()
                )
                .unwrap();
            }
            if !head.model_spec.is_empty() {
                writeln!(out, "  binds model: {}", ids(&head.model_spec)).unwrap();
            }
            if !head.model_label.is_empty() {
                writeln!(out, "  model label: {}", join(&head.model_label)).unwrap();
            }
            for (what, values) in [
                ("provider", &head.provider),
                ("effort", &head.effort),
                ("relative_workdir", &head.relative_workdir),
            ] {
                if !values.is_empty() {
                    writeln!(out, "  asks {what}: {}", join(values)).unwrap();
                }
            }
            if head.scheduled {
                writeln!(out, "  scheduled: one turn per run").unwrap();
            }
            if !head.cover_percent.is_empty() {
                let percents: Vec<String> = head
                    .cover_percent
                    .iter()
                    .map(|percent| format!("{percent}%"))
                    .collect();
                writeln!(out, "  asks cover: {}", join(&percents)).unwrap();
            }
            if !head.window.is_empty() {
                let windows: Vec<String> = head
                    .window
                    .iter()
                    .map(|window| window.to_string())
                    .collect();
                writeln!(out, "  asks window: {}", join(&windows)).unwrap();
            }
            for why in &head.reason {
                writeln!(out, "  why: {why}").unwrap();
            }
            match head.report.as_slice() {
                [] if head.despawn => writeln!(out, "  no report").unwrap(),
                [] => {}
                reports => {
                    for report in reports {
                        writeln!(out, "  --- despawn report").unwrap();
                        for line in report.lines() {
                            writeln!(out, "  {line}").unwrap();
                        }
                    }
                }
            }
        }
    }

    /// The head that despawned the zooid at or after `since`, if one did.
    pub fn despawned_since(&self, since: hifitime::Epoch) -> Option<&Declaration> {
        self.heads.iter().find(|head| head.despawned_since(since))
    }
}

/// What one host should consider about one declared zooid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Standing {
    /// Its one head places it here, and its history says where it goes on.
    Here(Placement),
    /// Nothing follows on this host, and why.
    Nothing { reason: String },
}

/// A zooid placed on this host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Placement {
    /// The declaration a run that makes it true names ([`realises_fragment`]).
    pub declaration: Id,
    pub zooid: Id,
    /// Its one stored name, which its archived contexts carry.
    pub name: String,
    /// The immutable model specification it binds. `None` leaves the choice
    /// to the node, which records what it used.
    pub model_spec: Option<Id>,
    /// The archived node its history ended at in this scope, or `None` for a
    /// beginning. An observation: check it again before opening.
    pub tip: Option<Id>,
    /// How its declaration asks its contexts to start (provider, effort,
    /// portable working directory); each absent field is the host's to choose.
    pub launch: LaunchWish,
    /// Its one pending occurrence, when a schedule submitted a due turn no
    /// run has realised yet ([`super::occurrence`]): realise it with
    /// [`RealiseRequest::occurrence`]. Older ones are superseded. It is
    /// pending whatever declaration it was submitted under: a due turn is the
    /// zooid's, and moves with it.
    pub pending: Option<Id>,
    /// Why the pending occurrence cannot start on this host, when it cannot:
    /// it carries another host's working directory. Realising the zooid here
    /// is then refused, whether the occurrence is named or taken up by
    /// default, and nothing starts in its place; it stays pending until a
    /// later slot supersedes it.
    pub pending_refusal: Option<Refusal>,
}

impl Placement {
    /// Whether a model with this specification may live as this zooid. A
    /// label never decides it.
    pub fn admits(&self, model_spec: Id) -> bool {
        self.model_spec.is_none_or(|bound| bound == model_spec)
    }
}

/// One declared zooid, its heads, and what follows from them on a host.
#[derive(Clone, Debug, PartialEq)]
pub struct DeclaredZooid {
    pub zooid: Id,
    /// Every stored name here, sorted.
    pub names: Vec<String>,
    pub heads: Vec<Declaration>,
    pub standing: Standing,
}

/// What a host should consider, and the collections it was read from.
#[derive(Clone, Debug)]
pub struct Placed {
    /// The Spawn collection the declarations were read from.
    pub spawn: CollectionHandle,
    /// The Archive collection the tips were read from; `None` when no zooid
    /// is placed on this host, so no archive was read.
    pub archive: Option<CollectionHandle>,
    /// Every declared zooid, by id.
    pub zooids: Vec<DeclaredZooid>,
    /// Non-model zooids placed here whose standing declaration is already
    /// settled by past runs in this Spawn observation (realised since last
    /// rest, no pending occurrence, every recorded run ended, latest run not
    /// `lost`, and no next context due). Kept on [`Placed`] rather than inside
    /// [`Placement`] so a run never alters the declarative placement record.
    settled: BTreeSet<Id>,
}

impl Placed {
    /// The zooids placed on this host.
    pub fn here(&self) -> impl Iterator<Item = &Placement> {
        self.zooids
            .iter()
            .filter_map(|zooid| match &zooid.standing {
                Standing::Here(placement) => Some(placement),
                Standing::Nothing { .. } => None,
            })
    }

    /// Whether `zooid`'s standing placement here is already settled by past
    /// runs and needs no hosted `realise` probe on this pass.
    pub fn is_settled(&self, zooid: Id) -> bool {
        self.settled.contains(&zooid)
    }
}

/// What the declarations alone say `host` should consider for `zooid`: a
/// placement here with its tip still unread, or why nothing follows.
fn placed_here<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    heads: &[Declaration],
    zooid: Id,
    host: HostKey,
) -> Result<Placement> {
    let head = match heads {
        [head] => head,
        [] => bail!("every declaration is followed by another"),
        several => bail!(
            "{} declarations stand and none follows the others: {}",
            several.len(),
            several
                .iter()
                .map(|head| format!("{:x} ({})", head.id, head.describe_place()))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    };
    match head.single_place()? {
        Place::Host(own) if own == host => {}
        Place::Host(_) => bail!("it lives elsewhere: {}", head.describe_place()),
        Place::AnyHost => bail!("it leaves the host open, and no host takes it up from here"),
        Place::Rest => bail!("it is at rest"),
    }
    if head.zooid.len() != 1 {
        bail!(
            "declaration {:x} speaks about several zooids: {}",
            head.id,
            ids(&head.zooid)
        );
    }
    let model_spec = match head.model_spec.as_slice() {
        [] => None,
        [one] => Some(*one),
        several => bail!(
            "declaration {:x} binds several models: {}",
            head.id,
            ids(several)
        ),
    };
    // Its archived contexts carry the name, so a history is one zooid's only
    // where the name is.
    let (names, missing) = stored_names(facts, reader, zooid);
    if let Some(handle) = missing.first() {
        bail!("its name is not here yet ({})", super::handle_text(*handle));
    }
    let name = match names.as_slice() {
        [one] => one.clone(),
        [] => bail!("it has no name here"),
        several => bail!("it has several names: {}", several.join(", ")),
    };
    let handle = super::text_handle(&name);
    let sharing: BTreeSet<Id> = find!(
        other: Id,
        pattern!(facts, [{ ?other @ metadata::tag: KIND_SPAWN, attrs::name: handle }])
    )
    .filter(|other| *other != zooid)
    .collect();
    if !sharing.is_empty() {
        bail!(
            "it shares the name {name} with {}",
            ids(&sharing.into_iter().collect::<Vec<_>>())
        );
    }
    let launch = head.launch()?;
    // A pending turn is the zooid's, whatever declaration it was submitted
    // under; one this host cannot run is shown with why.
    let occurrences = occurrences_of(facts, reader, zooid);
    let pending = super::occurrence::pending(&occurrences);
    let pending_refusal = pending.and_then(|occurrence| occurrence_refusal(occurrence, host));
    let pending = pending.map(|occurrence| occurrence.id);
    Ok(Placement {
        declaration: head.id,
        zooid,
        name,
        model_spec,
        tip: None,
        launch,
        pending,
        pending_refusal,
    })
}

/// Native/local placements continue an Archive `context::zooid` history and
/// need `Placement.tip` plus fork detection. Hosted harness providers without
/// a bound local model never read `Placement.tip` or write native Archive
/// contexts, so skipping `Archive` keeps hosted-only watches free of colony-wide
/// Archive invalidation churn.
fn needs_archive_tip(placement: &Placement) -> bool {
    placement.model_spec.is_some()
        || matches!(
            placement.launch.provider,
            None | Some(super::Provider::Local)
        )
}

fn is_settled_in<R: BlobStoreGet + ?Sized>(
    facts: &FactArchive,
    reader: &R,
    zooid: Id,
    declaration: Id,
    host: HostKey,
) -> bool {
    let lineage = since_rest(facts, declaration);
    let realised = find!(
        (run: Id, realised: Id),
        pattern!(facts, [{ ?run @
            metadata::tag: KIND_RUN,
            attrs::of: zooid,
            attrs::realises: ?realised,
        }])
    )
    .any(|(_, realised)| lineage.contains(&realised));
    if !realised {
        return false;
    }
    let briefs: Vec<super::TextHandle> = find!(
        brief: super::TextHandle,
        pattern!(facts, [{ zooid @ metadata::tag: KIND_SPAWN, attrs::brief: ?brief }])
    )
    .collect();
    let [brief] = briefs.as_slice() else {
        return false;
    };
    let Ok(view) = super::operations::spawn_view(facts, reader, zooid, *brief) else {
        return false;
    };
    let Some(previous) = view.runs.last() else {
        return false;
    };
    if !view.runs.iter().all(|run| run.ended()) {
        return false;
    }
    if previous.result.iter().any(|res| res == "lost") {
        return false;
    }
    if previous.parent_owned
        && super::operations::next_context_due(&view, previous.id, host).is_ok()
    {
        return false;
    }
    true
}

/// [`placed`], returning the observed snapshot, host identity, and exact
/// `StoreDependencies` (collections, proofs, locators, and every blob read or
/// missed across Spawn and Archive) for change-guarded callers.
pub fn placed_observed(
    storage: &Storage,
    host: HostKey,
) -> Result<(
    Placed,
    crate::storage::FacultySnapshot,
    crate::storage::Host,
    triblespace::core::repo::StoreDependencies,
)> {
    use triblespace::core::collection::observed_store::ObservedStore;
    let ((spawn, mut zooids, ended, settled, mut archive), sampled_spawn, host_id, mut deps) =
        super::operations::observe_scope_watched(
            storage,
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, spawn| {
                let declared: BTreeSet<Id> = find!(
                    zooid: Id,
                    pattern!(facts, [{ _?declaration @
                        metadata::tag: KIND_DECLARATION,
                        attrs::zooid: ?zooid,
                    }])
                )
                .collect();
                let mut settled = BTreeSet::new();
                let mut zooids = declared
                    .into_iter()
                    .map(|zooid| {
                        let heads = declared_view(facts, reader, zooid).heads;
                        let standing = match placed_here(facts, reader, &heads, zooid, host) {
                            Ok(placement) => {
                                if placement.pending.is_none()
                                    && placement.pending_refusal.is_none()
                                    && placement.model_spec.is_none()
                                    && is_settled_in(
                                        facts,
                                        reader,
                                        zooid,
                                        placement.declaration,
                                        host,
                                    )
                                {
                                    settled.insert(zooid);
                                }
                                Standing::Here(placement)
                            }
                            Err(why) => Standing::Nothing {
                                reason: format!("{why:#}"),
                            },
                        };
                        DeclaredZooid {
                            zooid,
                            names: stored_names(facts, reader, zooid).0,
                            heads,
                            standing,
                        }
                    })
                    .collect::<Vec<_>>();
                // Only unsettled zooids placed on this host that need an
                // archive tip consult `predecessor_ends`.
                let mut ended: std::collections::BTreeMap<Id, Vec<Id>> =
                    std::collections::BTreeMap::new();
                for zooid in &zooids {
                    if !settled.contains(&zooid.zooid)
                        && matches!(&zooid.standing, Standing::Here(placement) if needs_archive_tip(placement))
                    {
                        ended.insert(
                            zooid.zooid,
                            super::operations::predecessor_ends(facts, zooid.zooid),
                        );
                    }
                }
                let archive_is_spawn = storage
                    .collection_routes()
                    .and_then(|routes| routes.get(&crate::schemas::blockdag::DEFAULT_SCOPE_ID))
                    .copied()
                    == Some(spawn);
                let mut archive = None;
                if archive_is_spawn && !ended.is_empty() {
                    for zooid in &mut zooids {
                        if settled.contains(&zooid.zooid) {
                            continue;
                        }
                        let Standing::Here(placement) = &mut zooid.standing else {
                            continue;
                        };
                        if !needs_archive_tip(placement) {
                            continue;
                        }
                        let ends = ended.get(&zooid.zooid).map(Vec::as_slice).unwrap_or(&[]);
                        match super::continuation::zooid_tail_past(facts, &placement.name, ends) {
                            Ok(tip) => placement.tip = tip,
                            Err(why) => {
                                zooid.standing = Standing::Nothing {
                                    reason: format!("{why:#}"),
                                }
                            }
                        }
                    }
                    archive = Some(spawn);
                }
                Ok((spawn, zooids, ended, settled, archive))
            },
        )?;
    if archive.is_none() && !ended.is_empty() {
        let (archive_handle, _sampled_archive, _archive_host, archive_deps) =
            super::operations::observe_scope_watched(
                storage,
                crate::schemas::blockdag::DEFAULT_SCOPE_ID,
                "Archive",
                |facts, _, archive| {
                    for zooid in &mut zooids {
                        if settled.contains(&zooid.zooid) {
                            continue;
                        }
                        let Standing::Here(placement) = &mut zooid.standing else {
                            continue;
                        };
                        if !needs_archive_tip(placement) {
                            continue;
                        }
                        let ended = ended.get(&zooid.zooid).map(Vec::as_slice).unwrap_or(&[]);
                        match super::continuation::zooid_tail_past(facts, &placement.name, ended) {
                            Ok(tip) => placement.tip = tip,
                            Err(why) => {
                                zooid.standing = Standing::Nothing {
                                    reason: format!("{why:#}"),
                                }
                            }
                        }
                    }
                    Ok(archive)
                },
            )?;
        archive = Some(archive_handle);
        deps.records.union(archive_deps.records);
        deps.blobs.union(archive_deps.blobs);
        deps.locators.union(archive_deps.locators);
        deps.capability_proofs |= archive_deps.capability_proofs;
        deps.all_records |= archive_deps.all_records;
        deps.all_blobs |= archive_deps.all_blobs;
    }
    Ok((
        Placed {
            spawn,
            archive,
            zooids,
            settled,
        },
        sampled_spawn,
        host_id,
        deps,
    ))
}

/// What `host` should consider, read from the Spawn and Archive collections
/// `storage` is scoped to: every declared zooid, with a placement where its
/// one head names this host and its history has one end or none. Writes no
/// fact. The Archive is read only when some zooid is placed here, and after
/// the declarations: both are observations, not one snapshot.
pub fn placed(storage: &Storage, host: HostKey) -> Result<Placed> {
    placed_observed(storage, host).map(|(placed, _, _, _)| placed)
}

/// Where [`Spawn::declare`] places the zooid.
#[derive(Clone, Copy, Debug)]
pub enum PlaceWish {
    /// The host this store signs as.
    Here,
    At(Place),
}

impl PlaceWish {
    /// Exactly one of the four ways to say it.
    pub fn one_of(here: bool, host: Option<&str>, any_host: bool, rest: bool) -> Result<Self> {
        match (here, host, any_host, rest) {
            (true, None, false, false) => Ok(PlaceWish::Here),
            (false, Some(host), false, false) => Ok(PlaceWish::At(Place::Host(parse_host(host)?))),
            (false, None, true, false) => Ok(PlaceWish::At(Place::AnyHost)),
            (false, None, false, true) => Ok(PlaceWish::At(Place::Rest)),
            _ => bail!("name exactly one place: here, a host key, any host, or rest"),
        }
    }
}

/// What to declare.
#[derive(Clone, Debug)]
pub struct DeclareRequest {
    /// The zooid's name.
    pub name: String,
    pub place: PlaceWish,
    pub model_spec: Option<Id>,
    pub model_label: Option<String>,
    pub reason: Option<String>,
    /// The persona recording it (label or id).
    pub persona: String,
}

/// What a declare call recorded.
#[derive(Clone, Debug)]
pub struct Declaring {
    pub declaration: Id,
    pub place: Place,
    /// The heads the new declaration follows.
    pub follows: Vec<Id>,
    /// The one visible head already said this, so nothing was written.
    pub already: bool,
}

impl Declaring {
    pub(super) fn line(&self, name: &str) -> String {
        let place = match self.place {
            Place::Host(host) => format!("on host {}", host_text(host)),
            Place::AnyHost => "on any host".to_owned(),
            Place::Rest => "at rest".to_owned(),
        };
        if self.already {
            return format!(
                "{name} already declares that it lives {place} (declaration {:x}); nothing written",
                self.declaration
            );
        }
        match self.follows.as_slice() {
            [] => format!(
                "{name} declares that it lives {place} (declaration {:x}, its first here)",
                self.declaration
            ),
            follows => format!(
                "{name} declares that it lives {place} (declaration {:x}, following {})",
                self.declaration,
                ids(follows)
            ),
        }
    }
}

/// What to despawn, and who says so.
#[derive(Clone, Debug)]
pub struct DespawnRequest {
    /// The zooid's name.
    pub name: String,
    /// The persona saying it (label or id). The zooid itself or a spawner
    /// of one of its runs despawns it; anyone else puts it at rest.
    pub persona: String,
    /// The optional report: the zooid's or its spawner's only.
    pub report: Option<String>,
    /// Why, in words.
    pub reason: Option<String>,
}

/// What a despawn recorded.
#[derive(Clone, Debug)]
pub struct Despawning {
    pub declaration: Id,
    /// Its own goodbye or its spawner's, tagged a despawn; otherwise a
    /// plain rest someone else recorded.
    pub despawn: bool,
    /// The heads the despawn follows.
    pub follows: Vec<Id>,
    /// It carries a report.
    pub report: bool,
    /// The one visible head already was a despawn: nothing was written.
    pub already: bool,
}

impl Despawning {
    pub(super) fn line(&self, name: &str) -> String {
        if self.already {
            let state = if self.despawn {
                "has already despawned"
            } else {
                "is already at rest"
            };
            return format!(
                "{name} {state} (declaration {:x}); nothing written",
                self.declaration
            );
        }
        if !self.despawn {
            return format!(
                "{name} is at rest (declaration {:x}), put there by someone who is neither it nor \
                 its spawner, so it is no despawn. Its context ends at its turn's end, and no \
                 next context starts",
                self.declaration
            );
        }
        format!(
            "{name} despawned (declaration {:x}, at rest, {}). Its context ends at its turn's end, \
             and no next context starts",
            self.declaration,
            if self.report {
                "with its report"
            } else {
                "no report"
            }
        )
    }
}

/// How a declaration says the zooid lives, beside its place: the model it
/// binds, a label to show, and why. The default binds nothing and leaves
/// the choice to the node.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct DeclareWish {
    pub model_spec: Option<Id>,
    pub model_label: Option<String>,
    pub reason: Option<String>,
    /// How its contexts start where a harness starts them.
    pub launch: LaunchWish,
    /// The cover share and context window its contexts ask for.
    pub cover: super::CoverWish,
}

impl DeclareWish {
    fn check_scheduled(&self) -> Result<()> {
        if self.launch.scheduled {
            if self.model_spec.is_some() {
                bail!("scheduled runs require a hosted provider, not an embedded model");
            }
            if self.launch.provider.is_some_and(|provider| {
                !matches!(
                    provider,
                    Provider::Claude | Provider::Codex | Provider::Auto
                )
            }) {
                bail!("scheduled runs require claude, codex or auto");
            }
        }
        Ok(())
    }
}

/// How a declaration asks its contexts to start where a provider harness
/// starts them: the provider (`auto` included), the effort, and a portable
/// relative working directory, a relative path the realising host resolves under its own
/// workdir root. In the declaration's core, so two declarations asking
/// differently stay two. Each absent field leaves the host's default (the
/// zooid's latest run's, then the built-in one), as older declarations do.
/// The host supplies the login, the executable and its own policy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LaunchWish {
    pub rights: Option<Rights>,
    /// A hosted context returns after one turn and leaves the declaration standing.
    pub scheduled: bool,
    pub addressed_only: bool,
    pub provider: Option<Provider>,
    pub effort: Option<String>,
    pub relative_workdir: Option<String>,
}

impl LaunchWish {
    /// Asks nothing.
    pub fn is_empty(&self) -> bool {
        !self.scheduled
            && !self.addressed_only
            && self.provider.is_none()
            && self.effort.is_none()
            && self.relative_workdir.is_none()
    }

    /// The same wish, its effort trimmed and its relative working directory normalised, or
    /// why it cannot be declared.
    pub fn checked(&self) -> Result<Self> {
        let effort = match self.effort.as_deref().map(str::trim) {
            Some("") => bail!("the effort is empty"),
            other => other.map(str::to_owned),
        };
        Ok(LaunchWish {
            rights: self.rights.clone(),
            scheduled: self.scheduled,
            addressed_only: self.addressed_only,
            provider: self.provider,
            effort,
            relative_workdir: self
                .relative_workdir
                .as_deref()
                .map(super::occurrence::portable_workdir)
                .transpose()?,
        })
    }
}

impl Spawn {
    /// Record where and how a zooid lives, following every head visible
    /// here. Starts, stops and asks nothing. A single head that already says
    /// it stands, and nothing is written.
    pub fn declare(&self, request: &DeclareRequest) -> Result<Declaring> {
        let author = self.active_persona(&request.persona)?;
        let (place, host_label) = self.resolve_place(request.place)?;
        let view = self.show(&request.name)?;
        self.declare_zooid(
            view.id,
            place,
            host_label,
            &DeclareWish {
                model_spec: request.model_spec,
                model_label: request.model_label.clone(),
                reason: request.reason.clone(),
                launch: LaunchWish::default(),
                cover: super::CoverWish::default(),
            },
            author,
        )
    }

    /// An active persona's id, or why it is none.
    pub(super) fn active_persona(&self, persona: &str) -> Result<Id> {
        match Relations::with_storage(self.storage().clone()).person_state(persona)? {
            Some(state) if !state.retired => Ok(state.person),
            Some(_) => bail!("persona {persona} is retired"),
            None => bail!("no persona matches {persona}"),
        }
    }

    /// The place a wish names, and this host's readable name when it is
    /// this host.
    pub(super) fn resolve_place(&self, wish: PlaceWish) -> Result<(Place, Option<String>)> {
        Ok(match wish {
            PlaceWish::Here => (Place::Host(self.local_host()?), own_host_label()),
            PlaceWish::At(Place::Host(host)) if host == self.local_host()? => {
                (Place::Host(host), own_host_label())
            }
            PlaceWish::At(place) => (place, None),
        })
    }

    // A trusted node may deliberately replace a ceiling in place, e.g.
    // after adding a workspace root. Neither a move, an omission nor a
    // run acting with the same node signer is such an instruction.
    fn declaration_rights(
        &self,
        request: Option<Rights>,
        heads: &[Declaration],
        place: Place,
    ) -> Result<Option<Rights>> {
        if request.is_some()
            && self.storage().collection_routes().is_some()
            && self.storage().run_scope().is_none()
            && matches!(heads, [head] if head.single_place().ok() == Some(place))
        {
            return Ok(request);
        }
        Rights::inherit(request, heads)
    }

    /// Declare that the zooid `zooid` lives `place`, following every head
    /// about it visible here, recorded by `author`. A single head that
    /// already says that place and bound model stands, and nothing is
    /// written.
    pub(super) fn declare_zooid(
        &self,
        zooid: Id,
        place: Place,
        host_label: Option<String>,
        wish: &DeclareWish,
        author: Id,
    ) -> Result<Declaring> {
        wish.check_scheduled()?;
        if place == Place::Rest && (wish.model_spec.is_some() || wish.model_label.is_some()) {
            bail!("a zooid at rest binds no model");
        }
        if place == Place::Rest && !wish.launch.is_empty() {
            bail!("a zooid at rest asks for no provider, effort or working directory");
        }
        if place == Place::Rest && (wish.cover.percent.is_some() || wish.cover.window.is_some()) {
            bail!("a zooid at rest asks for no cover or window");
        }
        if wish.cover.window.is_some() && wish.cover.percent.is_none() {
            bail!("--window requires --cover");
        }
        if let Some(percent) = wish.cover.percent {
            super::cover::check_percent(percent)?;
        }
        if wish.cover.window == Some(0) {
            bail!("--window 0 is not a context window");
        }
        let mut launch = wish.launch.checked()?;
        let declared = observe_scope(
            self.storage(),
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| Ok(declared_view(facts, reader, zooid)),
        )?;
        launch.rights = self.declaration_rights(launch.rights, &declared.heads, place)?;
        if launch.rights.is_none()
            && self.storage().selected_workspace().is_some()
            && place != Place::Rest
        {
            launch.rights = Some(Rights::primary(self.storage())?);
        }
        if let Some(rights) = &launch.rights {
            rights.check_node(self.storage())?;
        }
        if let [head] = declared.heads.as_slice() {
            let head_author_retired = if head.author.is_empty() || head.author == [author] {
                false
            } else {
                let relations = Relations::with_storage(self.storage().clone());
                head.author.iter().any(|prev| {
                    matches!(
                        relations.person_state(&format!("{prev:x}")),
                        Ok(Some(state)) if state.retired
                    )
                })
            };
            if !head_author_retired && head.says(place, wish.model_spec, &launch, &wish.cover) {
                return Ok(Declaring {
                    declaration: head.id,
                    place,
                    follows: head.follows.clone(),
                    already: true,
                });
            }
        }
        let follows: Vec<Id> = declared.heads.iter().map(|head| head.id).collect();
        let (fragment, declaration) = declaration_fragment(&DeclarationFacts {
            zooid,
            place,
            model_spec: wish.model_spec,
            follows: follows.clone(),
            launch,
            cover: wish.cover,
            author: Some(author),
            declared_at: Some(crate::clock::point_now()?),
            host_label,
            model_label: wish.model_label.clone(),
            reason: wish.reason.clone(),
            despawn: false,
            report: None,
        });
        self.publish(fragment)?;
        Ok(Declaring {
            declaration,
            place,
            follows,
            already: false,
        })
    }

    /// `zooid despawn`: the zooid's own goodbye, or its spawner's for it,
    /// or anyone else putting it at rest. It records the durable stop, a
    /// declaration at rest following every head here; said by the zooid's
    /// own persona or a spawner of one of its runs it is tagged a despawn
    /// ([`TAG_DESPAWN`]) and may carry a report, which is never required.
    /// Said by anyone else it is a plain rest, with no report (no strict
    /// ownership: a colleague may rest a zooid, saying why). The running
    /// context, if any, ends at its next turn's end (a fed resident's input
    /// closes), and no next context starts. A single head that already says
    /// the same, asked again with no report or reason, writes nothing.
    pub fn despawn(&self, request: &DespawnRequest) -> Result<Despawning> {
        let author = self.active_persona(&request.persona)?;
        let view = self.show(&request.name)?;
        let own = view.runs.iter().any(|run| run.persona.contains(&author));
        // Whoever spawned it: started one of its runs, or recorded one of its
        // placements (spawning is declaring).
        let spawned = view.runs.iter().any(|run| run.spawner.contains(&author))
            || self.placed_by(view.id, author)?;
        let despawn = own || spawned;
        let report = request
            .report
            .as_ref()
            .filter(|text| !text.trim().is_empty())
            .cloned();
        if !despawn && report.is_some() {
            bail!(
                "{} is neither {} nor the spawner of any of its runs: it can put it at rest, \
                 but a report is the zooid's or its spawner's. Say why with --why instead",
                request.persona,
                request.name
            );
        }
        let reason = request
            .reason
            .as_ref()
            .filter(|text| !text.trim().is_empty())
            .cloned();
        let rest = LaunchWish {
            rights: Rights::inherit(None, &view.declared.heads)?,
            ..Default::default()
        };
        if let [head] = view.declared.heads.as_slice() {
            if head.despawn == despawn
                && report.is_none()
                && reason.is_none()
                && head.says(Place::Rest, None, &rest, &super::CoverWish::default())
            {
                return Ok(Despawning {
                    declaration: head.id,
                    despawn,
                    follows: head.follows.clone(),
                    report: false,
                    already: true,
                });
            }
        }
        let follows: Vec<Id> = view.declared.heads.iter().map(|head| head.id).collect();
        let (fragment, declaration) = declaration_fragment(&DeclarationFacts {
            zooid: view.id,
            place: Place::Rest,
            model_spec: None,
            follows: follows.clone(),
            launch: rest,
            cover: super::CoverWish::default(),
            author: Some(author),
            declared_at: Some(crate::clock::point_now()?),
            host_label: None,
            model_label: None,
            reason,
            despawn,
            report: report.clone(),
        });
        self.publish(fragment)?;
        Ok(Despawning {
            declaration,
            despawn,
            follows,
            report: report.is_some(),
            already: false,
        })
    }

    /// The despawn that ended `name`'s context which started at `since`, when
    /// one stands: a head at rest tagged a despawn and declared since then.
    pub fn despawned_since(&self, name: &str, since: hifitime::Epoch) -> Result<Option<Id>> {
        Ok(self
            .show(name)?
            .declared
            .despawned_since(since)
            .map(|head| head.id))
    }

    /// The declaration that places `zooid` on this host, when its one
    /// standing declaration does: what a run that declares nothing itself
    /// (a next context) realises.
    pub(super) fn standing_here(&self, zooid: Id) -> Result<Option<(Id, bool)>> {
        let host = self.local_host()?;
        let declared = observe_scope(
            self.storage(),
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| Ok(declared_view(facts, reader, zooid)),
        )?;
        Ok(match declared.heads.as_slice() {
            [head] if matches!(head.single_place(), Ok(Place::Host(own)) if own == host) => {
                Some((head.id, head.scheduled))
            }
            _ => None,
        })
    }

    /// A declaration at rest about `zooid` (a despawn, or anyone's rest)
    /// declared at or after `since`, if one is: the context that began then
    /// was ended on purpose, and a later context starts fresh rather than
    /// resuming it. A rest with no readable time is not counted.
    pub(super) fn rested_since(&self, zooid: Id, since: hifitime::Epoch) -> Result<Option<Id>> {
        observe_scope(self.storage(), DEFAULT_SCOPE_ID, "Spawn", |facts, _, _| {
            Ok(find!(
                (declaration: Id, at: IntervalValue),
                pattern!(facts, [{ ?declaration @
                    metadata::tag: KIND_DECLARATION,
                    attrs::zooid: zooid,
                    attrs::place: PLACE_AT_REST,
                    metadata::created_at: ?at,
                }])
            )
            .find(|(_, at)| {
                at.try_from_inline::<(hifitime::Epoch, hifitime::Epoch)>()
                    .is_ok_and(|(from, _)| from >= since)
            })
            .map(|(declaration, _)| declaration))
        })
    }

    /// Whether `author` recorded a declaration placing `zooid` somewhere
    /// (not at rest): one who spawned it.
    fn placed_by(&self, zooid: Id, author: Id) -> Result<bool> {
        observe_scope(
            self.storage(),
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| {
                Ok(declared(facts, zooid).into_iter().any(|id| {
                    let declaration = declaration_view(facts, reader, id);
                    declaration.author.contains(&author)
                        && !matches!(declaration.single_place(), Ok(Place::Rest))
                }))
            },
        )
    }

    /// Every declaration standing for `zooid`.
    pub(super) fn standing_heads(&self, zooid: Id) -> Result<Vec<Id>> {
        observe_scope(self.storage(), DEFAULT_SCOPE_ID, "Spawn", |facts, _, _| {
            Ok(heads(facts, zooid).into_iter().collect())
        })
    }

    /// A run of `zooid` that realises `declaration`, or a declaration it
    /// follows since the zooid was last at rest ([`since_rest`]), if one
    /// does: the zooid has lived under this placement already.
    pub(super) fn realised_by(&self, zooid: Id, declaration: Id) -> Result<Option<Id>> {
        observe_scope(self.storage(), DEFAULT_SCOPE_ID, "Spawn", |facts, _, _| {
            let lineage = since_rest(facts, declaration);
            Ok(find!(
                (run: Id, realised: Id),
                pattern!(facts, [{ ?run @
                    metadata::tag: KIND_RUN,
                    attrs::of: zooid,
                    attrs::realises: ?realised,
                }])
            )
            .filter(|(_, realised)| lineage.contains(realised))
            .map(|(run, _)| run)
            .min())
        })
    }

    /// This host's placement name (`Place::Host`): the node's legacy key, or
    /// on a switched node the public half of its retained `self.ed25519.key`.
    /// It is a stable name for existing declarations and host-local paths,
    /// bound to this node by its own key directory. No authority follows
    /// from it: it is kept apart from the node's /38 identity, its status
    /// and health, and every author check, and the typed handle is never
    /// cast to it. A typed-only node has no placement name; naming hosts by
    /// typed handle is goal 7df30368.
    pub fn local_host(&self) -> Result<HostKey> {
        let node = self.storage().node_key()?.id();
        node.place().map(|key| key.to_inline()).ok_or_else(|| {
            anyhow::anyhow!(
                "this node has a typed key and no retained legacy key, so it has no placement \
                 name; naming hosts by typed handle is goal 7df30368"
            )
        })
    }

    /// [`placed`], in this Spawn's own storage.
    pub fn placed(&self, host: HostKey) -> Result<Placed> {
        placed(self.storage(), host)
    }

    /// [`placed_observed`], in this Spawn's own storage.
    pub fn placed_observed(
        &self,
        host: HostKey,
    ) -> Result<(
        Placed,
        crate::storage::FacultySnapshot,
        crate::storage::Host,
        triblespace::core::repo::StoreDependencies,
    )> {
        placed_observed(self.storage(), host)
    }
}

/// `zooid spawn`: declare a zooid. It starts nothing.
#[derive(Clone, Debug)]
pub struct SpawnRequest {
    /// The brief, verbatim. Without `name` it names the zooid, so it is
    /// needed then; the zooid `name` addresses keeps its brief now without
    /// one, and records a different one as a step in its lineage
    /// ([`Spawn::rebrief`]).
    pub brief: Option<String>,
    /// Someone already here, by their name: a zooid that exists, or an
    /// active persona of that label that becomes a zooid under it. Any other
    /// name refuses: a new zooid's name comes from its brief.
    pub name: Option<String>,
    /// Where it lives. [`PlaceWish::Here`] is the same placement as this
    /// host's key given explicitly.
    pub place: PlaceWish,
    /// The model it binds, a label, and why.
    pub declare: DeclareWish,
    /// The spawning persona: who records the declaration and any brief
    /// revision, and whose colony prefix a new hash-named zooid takes.
    pub spawner: String,
    /// A due turn to submit under the declaration that stands after the
    /// spawn: one occurrence per slot ([`super::occurrence`]).
    pub occurrence: Option<OccurrenceWish>,
}

/// One due turn of a standing zooid, as its schedule submits it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OccurrenceWish {
    /// The schedule's name for the turn: the same slot names the same
    /// occurrence, so a retry submits nothing new.
    pub slot: String,
    /// A working directory on this host, for this occurrence only: an
    /// absolute path, valid only while the zooid is placed here.
    pub workdir: Option<PathBuf>,
    pub reason: Option<String>,
}

#[cfg(test)]
thread_local! {
    /// Test seam: taken and run once, right after [`Spawn::submit`]'s write
    /// step (or its finding that the slot was already there) and before it
    /// reads the disposition back. A test lands a concurrent write here; the
    /// read that follows meets it through the real storage layer.
    pub(crate) static AFTER_SUBMIT_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// A strictly pre-write read inside [`Spawn::spawn`], [`Spawn::realise`],
/// [`Spawn::next_context`], [`Spawn::run`], or [`Spawn::commit`] could not
/// complete because a foundation it selects is not readable yet (a typed
/// [`crate::storage::IncompleteAttachedRead`], kept as this error's
/// source). Because that read came before anything the call wrote, the
/// caller may safely prepare indexes and ask again. Any read after a write
/// has been published (or inside [`Spawn::spawn`] after its first persona
/// read) keeps its own unattested error.
#[derive(Debug)]
pub struct PendingBeforeWrite {
    /// What was being read.
    pub stage: &'static str,
}

pub(crate) fn attest_prewrite_incomplete(
    error: anyhow::Error,
    wrote: bool,
    stage: &'static str,
) -> anyhow::Error {
    if !wrote
        && error
            .downcast_ref::<crate::storage::IncompleteAttachedRead>()
            .is_some()
        && error.downcast_ref::<PendingBeforeWrite>().is_none()
    {
        error.context(PendingBeforeWrite { stage })
    } else {
        error
    }
}

impl std::fmt::Display for PendingBeforeWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "pending before this call wrote anything ({})",
            self.stage
        )
    }
}

impl std::error::Error for PendingBeforeWrite {}

#[cfg(test)]
thread_local! {
    /// Test seam: taken and run once, right after [`Spawn::spawn`] has read
    /// the spawner's persona and before its next read.
    pub(crate) static AFTER_PERSONA_READ: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

/// What a submission recorded, or found already there.
#[derive(Clone, Debug)]
pub struct Submitted {
    pub occurrence: Id,
    pub slot: String,
    /// The declaration it was submitted under.
    pub under: Id,
    /// The slot was submitted before: nothing was written.
    pub already: bool,
    /// What became of it, read after the submission. `None`: the
    /// disposition was not observed yet. A submission this call wrote whose
    /// read-back found the collection not yet fully indexed here returns
    /// `None` rather than failing, so the caller still learns its occurrence
    /// id; a later read gives the disposition.
    pub disposition: Option<Disposition>,
}

impl Submitted {
    pub(super) fn line(&self, name: &str) -> String {
        let state = match &self.disposition {
            Some(Disposition::Pending) => "pending".to_owned(),
            None => "disposition not observed yet".to_owned(),
            Some(Disposition::Superseded { by }) => {
                format!("superseded by {by:x}; it will not start")
            }
            Some(Disposition::Started { runs, finished }) => format!(
                "started by run {}{}",
                ids(runs),
                if *finished { ", ended" } else { "" }
            ),
        };
        format!(
            "{name} occurrence {:x} for slot {}: {} ({state})",
            self.occurrence,
            self.slot,
            if self.already {
                "already submitted, nothing written".to_owned()
            } else {
                format!("submitted under declaration {:x}", self.under)
            }
        )
    }
}

/// What a spawn recorded.
#[derive(Clone, Debug)]
pub struct Spawned {
    pub name: String,
    /// The zooid's id.
    pub zooid: Id,
    /// The brief revision recorded first, when the brief changed.
    pub briefing: Option<Briefing>,
    pub declaring: Declaring,
    /// The note a goal spawn added to its goal.
    pub goal_note: Option<Id>,
    /// The occurrence submitted under the declaration, when one was asked.
    pub submitted: Option<Submitted>,
    /// What went wrong after the declaration stood.
    pub warnings: Vec<String>,
}

/// A host's request to start a context under the zooid's standing declaration.
/// The working directory comes from the request, the occurrence, the
/// declaration or the latest run, in that order.
#[derive(Clone, Debug)]
pub struct RealiseRequest {
    pub name: String,
    /// Where the context begins, on this host.
    pub workdir: Option<PathBuf>,
    pub effort: Option<String>,
    pub provider: Option<Provider>,
    pub cover: CoverWish,
    /// Tags the run, as `--resident` always did. Nothing reads it.
    pub resident: bool,
    /// Who is messaged when the context ends: label, alias or id. Default:
    /// the latest run's spawner if still active, else the declaration's author.
    pub spawner: Option<String>,
    /// The declaration the caller observed placing the zooid here: when
    /// another stands now, it is refused ([`Refusal::Changed`]). A node that
    /// read the placement first passes it, so a successor placement it has
    /// not seen yet is never started on its behalf.
    pub declaration: Option<Id>,
    /// Refuse when a run already realises the standing declaration, or one
    /// it follows since the zooid was last at rest
    /// ([`Refusal::AlreadyRealised`]): a node's repeated ticks, a restart or
    /// a move then never start a second initial context after one ended. A
    /// context ending at its limit starts its next one by itself (`zooid
    /// next-context`), never through here.
    pub first_only: bool,
    /// The occurrence to realise: one due turn its schedule submitted
    /// ([`Placement::pending`]). It is refused once a run names it, when a
    /// later occurrence superseded it, or when it carries another host's
    /// working directory. The declaration it was submitted under does not
    /// matter: a due turn is the zooid's, which lives by its standing
    /// declaration. `None` takes up the zooid's one pending occurrence, when
    /// it has one, and is refused, starting nothing, when that one cannot
    /// start here.
    /// With an occurrence, `first_only` is not asked: a standing zooid's
    /// later turns realise the same declaration again.
    pub occurrence: Option<Id>,
    /// Where this host resolves a declaration's portable working directory. Default:
    /// `$ZOOID_WORKDIR_ROOT`, else `$HOME`.
    pub workdir_root: Option<PathBuf>,
}

/// What a realisation did.
#[derive(Clone, Debug)]
pub enum Realised {
    /// A context started; [`Launched::realises`] names the declaration.
    Started(Box<Launched>),
    /// Nothing was started or written, and why.
    Refused(Refusal),
}

/// Why [`Spawn::realise`] started nothing. None of these is a failure: each
/// says the declaration is not this host's to realise now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// Its declarations do not place it on this host: another host, any
    /// host, several standing, none, or one this build cannot read.
    NotPlacedHere(String),
    /// Its one standing declaration is at rest: despawned by itself or its
    /// spawner (`despawn`), or rested by someone else.
    AtRest { despawn: bool },
    /// It binds this model, which a provider harness cannot run: only a
    /// native runtime that has it can realise it.
    BindsModel(Id),
    /// A context of it runs here already.
    AlreadyRunning { unit: String, state: String },
    /// Another declaration stands than the one the caller expected.
    Changed { expected: Id, standing: Vec<Id> },
    /// Asked for a first context only, and this run already realises the
    /// standing declaration, or one it follows since the zooid was last at
    /// rest: a move or a changed launch is the same zooid living on.
    AlreadyRealised { run: Id },
    /// The occurrence asked for is started already: these runs name it.
    OccurrenceStarted { occurrence: Id, runs: Vec<Id> },
    /// The occurrence asked for was superseded by a later one.
    Superseded { occurrence: Id, by: Id },
}

/// A [`Refusal`] found under the zooid's lock, inside the launch, after the
/// first look said yes: carried as the launch's error and returned by
/// [`Spawn::realise`] as a refusal.
#[derive(Debug)]
pub struct Refused(pub Refusal);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0.line("the zooid"))
    }
}

impl std::error::Error for Refused {}

impl Refusal {
    pub fn line(&self, name: &str) -> String {
        match self {
            Refusal::NotPlacedHere(why) => {
                format!("{name} is not placed on this host ({why}); nothing started")
            }
            Refusal::AtRest { despawn: true } => {
                format!("{name} has despawned; nothing started. `zooid spawn` places it again")
            }
            Refusal::AtRest { despawn: false } => {
                format!("{name} is at rest; nothing started. `zooid spawn` places it again")
            }
            Refusal::BindsModel(spec) => format!(
                "{name} binds model {spec:x}, which a provider harness cannot run; nothing \
                 started. A native runtime with that model realises it"
            ),
            Refusal::AlreadyRunning { unit, state } => {
                format!("{name} already runs here (unit {unit} is {state}); nothing started")
            }
            Refusal::Changed { expected, standing } => format!(
                "{name}'s declaration {expected:x} no longer stands (now: {}); nothing started",
                if standing.is_empty() {
                    "none".to_owned()
                } else {
                    ids(standing)
                }
            ),
            Refusal::AlreadyRealised { run } => format!(
                "{name} has lived since it was last placed from rest (run {run:x} realises its \
                 standing declaration or one it follows); nothing is due, nothing started"
            ),
            Refusal::OccurrenceStarted { occurrence, runs } => format!(
                "{name}'s occurrence {occurrence:x} is started already (run {}); nothing started",
                ids(runs)
            ),
            Refusal::Superseded { occurrence, by } => format!(
                "{name}'s occurrence {occurrence:x} is superseded by {by:x}; nothing started"
            ),
        }
    }
}

impl Spawned {
    /// The declaration that stands for the zooid after the spawn.
    pub fn declaration(&self) -> Id {
        self.declaring.declaration
    }
}

/// An automatic schedule can use only the placement it was explicitly given.
/// A move, a fork or a rest disarms it. Never re-declare on a timer.
pub(crate) fn standing_on(
    storage: &Storage,
    zooid: Id,
    expected: Id,
    host: HostKey,
) -> Result<Option<Declaring>> {
    observe_scope(storage, DEFAULT_SCOPE_ID, "Spawn", |facts, reader, _| {
        let declared = declared_view(facts, reader, zooid);
        let [head] = declared.heads.as_slice() else {
            return Ok(None);
        };
        Ok((head.id == expected
            && head.zooid == [zooid]
            && matches!(head.single_place(), Ok(Place::Host(h)) if h == host))
        .then(|| Declaring {
            declaration: head.id,
            place: Place::Host(host),
            follows: head.follows.clone(),
            already: true,
        }))
    })
}

impl Spawn {
    /// `zooid spawn`. Spawning a zooid is declaring it (JP, 29 and 30 Nov:
    /// "spawn doesn't start a local process it just needs to be a zooid
    /// declaration that the substrate schedules somewhere"): its brief, and
    /// where and how it lives. It starts nothing, here included, and leaves a
    /// running context alone. A brief that differs from an existing named
    /// zooid's is recorded first, as `zooid brief` records it; a new zooid's
    /// own facts (its brief and its name) are recorded with its first
    /// declaration. A name addresses someone already here and never names
    /// someone new: a zooid that exists, or an active persona of that label
    /// that becomes a zooid under it. Any other name refuses, and nothing is
    /// written. Here is this host's key, the same placement as naming it.
    /// Moving a zooid is spawning it again with another place; putting it
    /// at rest is [`Spawn::despawn`]; starting a context for a declaration
    /// placed on this host is [`Spawn::realise`].
    pub fn spawn(&self, request: &SpawnRequest) -> Result<Spawned> {
        // The persona read is the first thing this call does and is
        // read-only: a typed pend here is attested as before any write, so a
        // caller may ask again. Only this read: later ones may follow a
        // rebrief, a name or a declaration this call already published.
        let spawner = self.active_persona(&request.spawner).map_err(|error| {
            if error
                .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                .is_some()
            {
                error.context(PendingBeforeWrite {
                    stage: "reading the spawner's persona",
                })
            } else {
                error
            }
        })?;
        #[cfg(test)]
        if let Some(seam) = AFTER_PERSONA_READ.with(|seam| seam.borrow_mut().take()) {
            seam();
        }
        request.declare.check_scheduled()?;
        if let Some(rights) = &request.declare.launch.rights {
            rights.check_node(self.storage())?;
        }
        let (place, host_label) = self.resolve_place(request.place)?;
        if place == Place::Rest {
            bail!("spawning places a zooid somewhere; `zooid despawn` puts one at rest");
        }
        // A name addresses someone already here: a zooid that exists, or an
        // active persona of that label becoming a zooid under its own name. A
        // new zooid's name comes from its brief. Any other name refuses
        // before anything is written.
        let existing = match &request.name {
            Some(name) => self.existing(name)?,
            None => None,
        };
        if let (Some(name), None) = (&request.name, &existing) {
            if !self.active_persona_labelled(name)? {
                return Err(super::no_zooid_named(name));
            }
            super::require_zooid_name(name)?;
        }
        // The brief: the one given, or an existing zooid's brief now.
        let brief = match (&request.brief, &existing) {
            (Some(brief), _) => {
                if brief.trim().is_empty() {
                    bail!("the brief is empty");
                }
                brief.clone()
            }
            (None, Some(view)) => view.briefed.current_text.clone().ok_or_else(|| {
                anyhow!(
                    "its brief {} is not here",
                    super::handle_text(view.briefed.current)
                )
            })?,
            (None, None) => match &request.name {
                Some(name) => bail!(
                    "{name} is a persona here but not a zooid yet: becoming one needs its \
                     brief (--brief)"
                ),
                None => bail!("a new zooid is named by its brief: pass --brief"),
            },
        };
        if let Some(view) = &existing {
            self.declaration_rights(
                request.declare.launch.rights.clone(),
                &view.declared.heads,
                place,
            )?;
        }
        let briefing = match (&existing, &request.brief) {
            (Some(view), Some(_)) if super::text_handle(&brief) != view.briefed.current => {
                Some(self.rebrief(&super::BriefRequest {
                    name: view.name.clone(),
                    brief: brief.clone(),
                    reason: request.declare.reason.clone(),
                    persona: request.spawner.clone(),
                })?)
            }
            _ => None,
        };
        let (zooid, name) = match &existing {
            Some(view) => (view.id, view.name.clone()),
            None => {
                let (mut fragment, zooid, brief_handle) = super::spawn_core(&brief)?;
                let naming = self.naming(zooid, brief_handle, spawner, request.name.as_deref())?;
                if naming.fresh {
                    fragment += super::name_fragment(zooid, &naming.name, naming.origin);
                }
                self.publish(fragment)?;
                (zooid, naming.name)
            }
        };
        let declaring = self.declare_zooid(zooid, place, host_label, &request.declare, spawner)?;
        let submitted = match &request.occurrence {
            Some(wish) => Some(self.submit(zooid, &declaring, wish, spawner)?),
            None => None,
        };
        Ok(Spawned {
            name,
            zooid,
            briefing,
            declaring,
            goal_note: None,
            submitted,
            warnings: Vec::new(),
        })
    }

    /// Submit one due turn of `zooid` under the declaration `declaring`
    /// stands for, recorded by `author`. The same slot names the same
    /// occurrence: one already there is returned and nothing is written,
    /// whatever its annotations say. A host-local working directory is
    /// allowed only while the zooid is placed on this host.
    pub(crate) fn submit(
        &self,
        zooid: Id,
        declaring: &Declaring,
        wish: &OccurrenceWish,
        author: impl Into<Option<Id>>,
    ) -> Result<Submitted> {
        let slot = super::occurrence::slot_text(&wish.slot)?;
        if declaring.place == Place::Rest {
            bail!("a zooid at rest has no turns: `zooid spawn` places it again");
        }
        let local = match &wish.workdir {
            None => None,
            Some(workdir) => {
                if !workdir.is_absolute() {
                    bail!(
                        "an occurrence's working directory is a path on this host and must be \
                         absolute ({}); a portable one is the declaration's --relative-workdir",
                        workdir.display()
                    );
                }
                let host = self.local_host()?;
                if declaring.place != Place::Host(host) {
                    bail!(
                        "an occurrence's working directory is this host's, and the zooid is not \
                         placed here: its declaration {:x} says it lives {}",
                        declaring.declaration,
                        match declaring.place {
                            Place::Host(other) => format!("on host {}", host_text(other)),
                            Place::AnyHost => "on any host".to_owned(),
                            Place::Rest => "at rest".to_owned(),
                        }
                    );
                }
                let text = workdir.to_str().ok_or_else(|| {
                    anyhow!("working directory {} is not UTF-8", workdir.display())
                })?;
                Some((host, text.to_owned()))
            }
        };
        let id = occurrence_id(zooid, &slot);
        let exists = |this: &Self| -> Result<bool> {
            observe_scope(this.storage(), DEFAULT_SCOPE_ID, "Spawn", |facts, _, _| {
                Ok(exists!(
                    pattern!(facts, [{ id @ metadata::tag: KIND_OCCURRENCE }])
                ))
            })
        };
        let already = exists(self)?;
        if !already {
            let (fragment, written) = occurrence_fragment(&OccurrenceFacts {
                zooid,
                slot: slot.clone(),
                under: Some(declaring.declaration),
                local,
                author: author.into(),
                submitted_at: Some(crate::clock::point_now()?),
                reason: wish.reason.clone(),
            });
            debug_assert_eq!(written, id);
            self.publish(fragment)?;
        }
        #[cfg(test)]
        if let Some(seam) = AFTER_SUBMIT_WRITE.with(|seam| seam.borrow_mut().take()) {
            seam();
        }
        // The disposition is read back only to inform the caller. Once this
        // call's own publish has succeeded, a read-back that is merely
        // incomplete (the index here has not caught up yet) must not turn a
        // written occurrence into a failure the caller cannot tell from
        // "nothing was written": it answers the id with the disposition not
        // observed yet. Any other read error, and any read when nothing was
        // written here, fails as before.
        let disposition = match self.occurrences(zooid) {
            Ok(occurrences) => occurrences
                .into_iter()
                .find(|occurrence| occurrence.id == id)
                .map(|occurrence| occurrence.disposition),
            Err(error)
                if !already
                    && error
                        .downcast_ref::<crate::storage::IncompleteAttachedRead>()
                        .is_some() =>
            {
                None
            }
            Err(error) => return Err(error),
        };
        Ok(Submitted {
            occurrence: id,
            slot,
            under: declaring.declaration,
            already,
            disposition,
        })
    }

    /// Every occurrence of `zooid`, oldest submission first.
    pub fn occurrences(&self, zooid: Id) -> Result<Vec<Occurrence>> {
        observe_scope(
            self.storage(),
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| Ok(occurrences_of(facts, reader, zooid)),
        )
    }

    /// Start a context from the current brief when the standing declaration
    /// places this zooid on this host. The run records that declaration.
    /// A managed host can request this directly through the library.
    /// A [`Refusal`] starts and writes nothing. An unreadable store, unknown
    /// zooid or launch failure returns `Err`.
    pub fn realise(&self, request: &RealiseRequest) -> Result<Realised> {
        let prepared = (|| -> Result<std::result::Result<(super::RunRequest, Option<(Id, Vec<Id>, String)>), Refusal>> {
            let host = self.local_host()?;
            let view = self.show(&request.name)?;
            if let Some(expected) = request.declaration {
                let standing: Vec<Id> = view.declared.heads.iter().map(|head| head.id).collect();
                if standing != [expected] {
                    return Ok(Err(Refusal::Changed { expected, standing }));
                }
            }
            let head = match view.declared.heads.as_slice() {
                [head] => head,
                [] => {
                    return Ok(Err(Refusal::NotPlacedHere(
                        "it declares nothing".to_owned(),
                    )));
                }
                several => {
                    return Ok(Err(Refusal::NotPlacedHere(format!(
                        "{} declarations stand and none follows the others",
                        several.len()
                    ))));
                }
            };
            match head.single_place() {
                Ok(Place::Host(own)) if own == host => {}
                Ok(Place::Rest) => {
                    return Ok(Err(Refusal::AtRest {
                        despawn: head.despawn,
                    }));
                }
                Ok(_) => {
                    return Ok(Err(Refusal::NotPlacedHere(format!(
                        "it declares {} (declaration {:x})",
                        head.describe_place(),
                        head.id
                    ))));
                }
                Err(why) => {
                    return Ok(Err(Refusal::NotPlacedHere(format!("{why:#}"))));
                }
            }
            match head.model_spec.as_slice() {
                [] => {}
                [spec] => return Ok(Err(Refusal::BindsModel(*spec))),
                several => {
                    return Ok(Err(Refusal::NotPlacedHere(format!(
                        "declaration {:x} binds {} models",
                        head.id,
                        several.len()
                    ))));
                }
            }
            let launch = match head.launch() {
                Ok(launch) => launch,
                Err(why) => {
                    return Ok(Err(Refusal::NotPlacedHere(format!("{why:#}"))));
                }
            };
            // The standalone local command has no per-run tool dispatcher.
            // It can only represent the full primary workspace, never a subset
            // or additional connections. Verify the actual publication here too.
            if !self.has_scoped_transport()
                && (launch.rights.is_some() || self.storage().selected_workspace().is_some())
            {
                if request.provider.or(launch.provider) != Some(Provider::Local) {
                    bail!("scoped declaration requires a node-owned tool transport");
                }
                let placed = self.placed(host)?;
                let placement = placed
                    .here()
                    .find(|p| p.declaration == head.id && p.zooid == view.id)
                    .ok_or_else(|| anyhow!("placement changed before local launch"))?;
                let primary = Rights::primary(self.storage())?;
                if launch.rights.as_ref().is_some_and(|r| r != &primary)
                    || Rights::for_placement(self.storage(), placement)? != primary
                {
                    bail!("standalone local command requires verified full primary rights");
                }
            }
            let occurrence = match request.occurrence {
                // A due turn waiting for the zooid is what any start of it
                // realises: a node that asks for a first context, or someone by
                // hand, takes it up rather than starting beside it. One this host
                // cannot run refuses the start: a fresh context in its place
                // would answer a turn it never ran.
                None => super::occurrence::pending(&view.occurrences),
                Some(id) => {
                    let Some(occurrence) = view.occurrences.iter().find(|o| o.id == id) else {
                        bail!("occurrence {id:x} is not {}'s", view.name);
                    };
                    Some(occurrence)
                }
            };
            if let Some(refusal) = occurrence.and_then(|o| occurrence_refusal(o, host)) {
                return Ok(Err(refusal));
            }
            let unit = super::unit_for(&view.name);
            let state = self.unit_state(&unit)?;
            if super::operations::is_running(&state) {
                // One context at a time: the occurrence stays pending.
                return Ok(Err(Refusal::AlreadyRunning { unit, state }));
            }
            // Nothing due: a first context only for a zooid that has not lived
            // since it was last placed from rest. A move continues the zooid; it
            // never mints a fresh first context of one that already lived.
            if request.first_only && occurrence.is_none() {
                if let Some(run) = self.realised_by(view.id, head.id)? {
                    return Ok(Err(Refusal::AlreadyRealised { run }));
                }
            }
            let local_workdir = match occurrence.map(|o| o.workdir_on(host)).transpose() {
                Ok(workdir) => workdir.flatten(),
                // occurrence_refusal said yes; a merge between the two reads
                // still refuses rather than starts.
                Err(why) => {
                    return Ok(Err(Refusal::NotPlacedHere(format!("{why:#}"))));
                }
            };
            let brief = view.briefed.current_text.clone().ok_or_else(|| {
                anyhow!(
                    "its brief {} is not here",
                    super::handle_text(view.briefed.current)
                )
            })?;
            let latest = view.runs.last();
            let one = |values: &[String]| match values {
                [value] => Some(value.clone()),
                _ => None,
            };
            // The caller's own, then the occurrence's directory on this host,
            // then the declaration's portable working directory under this host's root,
            // then the latest run's.
            let made = |dir: PathBuf| -> Result<PathBuf> {
                std::fs::create_dir_all(&dir)
                    .map_err(|e| anyhow!("working directory {}: {e}", dir.display()))?;
                Ok(dir)
            };
            let workdir = match (
                &request.workdir,
                local_workdir,
                &launch.relative_workdir,
                latest.and_then(|run| one(&run.workdir)),
            ) {
                (Some(workdir), ..) => workdir.clone(),
                (None, Some(workdir), ..) => made(PathBuf::from(workdir))?,
                (None, None, Some(relative_workdir), _) => {
                    made(workdir_root(request.workdir_root.as_deref())?.join(relative_workdir))?
                }
                (None, None, None, Some(workdir)) => PathBuf::from(workdir),
                (None, None, None, None) => bail!(
                    "a context of {} needs a working directory from the host or --relative-workdir on its \
                     declaration: {}",
                    view.name,
                    if latest.is_some() {
                        "its latest run records none, or several"
                    } else {
                        "it has never run"
                    }
                ),
            };
            let effort = request
                .effort
                .clone()
                .or_else(|| launch.effort.clone())
                .or_else(|| latest.and_then(|run| one(&run.effort)))
                .unwrap_or_else(|| "high".to_owned());
            let provider = match (
                request.provider,
                launch.provider,
                latest.and_then(|run| one(&run.provider)),
            ) {
                (Some(provider), ..) => provider,
                (None, Some(provider), _) => provider,
                (None, None, Some(name)) => Provider::parse(&name)?,
                (None, None, None) => Provider::Claude,
            };
            let (provider, account) = if launch.addressed_only && provider == Provider::Auto {
                let choice = self.demand_offer(&view, head.id)?;
                (choice.provider, choice.account)
            } else if launch.scheduled && provider == Provider::Auto {
                let choice = self.scheduled_auto_offer()?;
                (choice.provider, choice.account)
            } else {
                (provider, None)
            };
            let mut declared_cover = head.cover()?;
            // A host overriding the declared provider needs its own capacity.
            // An explicit cover on this realisation still takes precedence.
            if launch.provider.is_some_and(|declared| declared != provider) {
                declared_cover.window = None;
            }
            let cover = match (
                request.cover.percent.is_some() || request.cover.window.is_some(),
                declared_cover.percent.is_some() || declared_cover.window.is_some(),
                latest,
            ) {
                (true, _, _) => request.cover,
                (false, true, _) => declared_cover,
                (false, false, Some(run)) => super::operations::inherited_cover(run, provider)?,
                (false, false, None) => super::CoverWish::default(),
            };
            let relations = Relations::with_storage(self.storage().clone());
            let is_active = |id: Id| -> Result<bool> {
                Ok(relations
                    .person_state(&format!("{id:x}"))?
                    .is_some_and(|state| !state.retired))
            };
            let spawner = match (&request.spawner, latest.map(|run| run.spawner.as_slice())) {
                (Some(spawner), _) => spawner.clone(),
                (None, Some([spawner])) => {
                    if is_active(*spawner)? {
                        relations.label(*spawner)?
                    } else if let [author] = head.author.as_slice() {
                        if is_active(*author)? {
                            relations.label(*author)?
                        } else {
                            relations.label(*spawner)?
                        }
                    } else {
                        relations.label(*spawner)?
                    }
                }
                _ => match head.author.as_slice() {
                    [author] => relations.label(*author)?,
                    _ => bail!(
                        "who {} messages when its context ends is unknown: its latest run names no \
                         one spawner and its declaration no one author. Pass --spawner",
                        view.name
                    ),
                },
            };
            // A zooid born of a goal notes each realisation on it, as a goal
            // launch always did.
            let goal = match view.goal.as_slice() {
                [goal] => {
                    let reading = crate::goals::Goals::with_storage(self.storage().clone())
                        .reading(&format!("{goal:x}"))?;
                    let about = super::goal_brief(&reading, None).about;
                    Some((*goal, view.goal_revision.clone(), about))
                }
                _ => None,
            };
            Ok(Ok((
                super::RunRequest {
                    brief,
                    workdir,
                    effort,
                    spawner,
                    provider,
                    cover,
                    zooid: super::ZooidWish {
                        name: Some(view.name.clone()),
                        resident: request.resident,
                        previous_context: None,
                        declare: None,
                        realising: Some(head.id),
                        first_only: request.first_only && occurrence.is_none(),
                        occurrence: occurrence.map(|o| o.id),
                        provider_switch: None,
                        account,
                    },
                },
                goal,
            )))
        })()
        .map_err(|error| attest_prewrite_incomplete(error, false, "reading a declaration to realise"))?;
        let (run_request, goal) = match prepared {
            Ok(ready) => ready,
            Err(refusal) => return Ok(Realised::Refused(refusal)),
        };
        let launched = match self.run_for_goal(&run_request, goal) {
            Ok(launched) => launched,
            Err(error) => match error.downcast::<Refused>() {
                Ok(Refused(refusal)) => return Ok(Realised::Refused(refusal)),
                Err(error) => return Err(error),
            },
        };
        Ok(Realised::Started(Box::new(launched)))
    }

    /// The zooid named `name`, or `None` when no zooid has that name here.
    fn existing(&self, name: &str) -> Result<Option<SpawnView>> {
        let handle = super::text_handle(name.trim());
        let named = observe_scope(self.storage(), DEFAULT_SCOPE_ID, "Spawn", |facts, _, _| {
            Ok(find!(
                zooid: Id,
                pattern!(facts, [{ ?zooid @ metadata::tag: KIND_SPAWN, attrs::name: handle }])
            )
            .next()
            .is_some())
        })?;
        if !named {
            return Ok(None);
        }
        self.show(name).map(Some)
    }
}

/// Why `occurrence` is not `host`'s to start, or `None` when it is pending
/// and this host can run it. The declaration it was submitted under is an
/// annotation and decides nothing: a due turn is the zooid's, and whether the
/// zooid lives here is its standing declaration's to say.
pub(super) fn occurrence_refusal(occurrence: &Occurrence, host: HostKey) -> Option<Refusal> {
    match &occurrence.disposition {
        Disposition::Started { runs, .. } => {
            return Some(Refusal::OccurrenceStarted {
                occurrence: occurrence.id,
                runs: runs.clone(),
            });
        }
        Disposition::Superseded { by } => {
            return Some(Refusal::Superseded {
                occurrence: occurrence.id,
                by: *by,
            });
        }
        Disposition::Pending => {}
    }
    // A host-local working directory is the only part of a turn bound to a
    // host.
    occurrence
        .workdir_on(host)
        .err()
        .map(|why| Refusal::NotPlacedHere(format!("{why:#}")))
}

/// Where this host resolves a portable working directory: `root`, else
/// `$ZOOID_WORKDIR_ROOT`, else `$HOME`.
pub fn workdir_root(root: Option<&std::path::Path>) -> Result<PathBuf> {
    if let Some(root) = root {
        return Ok(root.to_owned());
    }
    for var in ["ZOOID_WORKDIR_ROOT", "HOME"] {
        if let Some(value) = std::env::var_os(var).filter(|value| !value.is_empty()) {
            return Ok(PathBuf::from(value));
        }
    }
    bail!("no workdir root: set ZOOID_WORKDIR_ROOT or HOME")
}

/// This host's readable name, when it has one at hand.
fn own_host_label() -> Option<String> {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|name| name.trim().to_owned())
        .filter(|name| !name.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::spawn::continuation::tests::{ctx, Archive};
    use crate::spawn::operations::render_show;
    use crate::spawn::LaunchConfig;
    use crate::storage::initialize_signer;
    use hifitime::Epoch;

    struct Fixture {
        _directory: tempfile::TempDir,
        storage: Storage,
        spawn: Spawn,
        host: HostKey,
    }

    fn fixture() -> Fixture {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("spawn.pile");
        let key = directory.path().join("spawn.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::new(pile, Some(key));
        Relations::with_storage(storage.clone())
            .add(
                crate::relations::ProfileInput {
                    label: "agent-cc".to_owned(),
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        let spawn = Spawn::new(storage.clone(), LaunchConfig::under_home(directory.path()));
        let host = spawn.local_host().unwrap();
        Fixture {
            _directory: directory,
            storage,
            spawn,
            host,
        }
    }

    impl Fixture {
        /// A zooid that exists and has never run.
        fn zooid(&self, brief: &str) -> (Id, String) {
            let (facts, id, _, name) = super::super::spawn_fragment(brief).unwrap();
            self.spawn.publish(facts).unwrap();
            (id, name)
        }
        fn archive(&self, archive: Archive) {
            self.storage
                .with_store(|pile, signer, runtime| {
                    let collection = self.storage.open_collection_write(
                        pile,
                        crate::schemas::blockdag::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                        runtime,
                    )?;
                    pile.commit(collection, signer, archive.facts)?;
                    runtime
                        .block_on(crate::storage::ensure_downstream(pile, collection, signer))?;
                    Ok(())
                })
                .unwrap();
        }
        fn declare(&self, name: &str, place: PlaceWish) -> Declaring {
            self.spawn.declare(&request(name, place)).unwrap()
        }
        fn one(&self, host: HostKey) -> DeclaredZooid {
            let mut placed = self.spawn.placed(host).unwrap();
            assert_eq!(placed.zooids.len(), 1);
            placed.zooids.remove(0)
        }
        fn shown(&self, name: &str) -> String {
            render_show(&self.spawn.show(name).unwrap(), false)
        }
    }

    fn request(name: &str, place: PlaceWish) -> DeclareRequest {
        DeclareRequest {
            name: name.to_owned(),
            place,
            model_spec: None,
            model_label: None,
            reason: None,
            persona: "agent-cc".to_owned(),
        }
    }

    #[test]
    fn rights_follow_the_declaration_through_move_rest_and_resume() -> Result<()> {
        let f = fixture();
        let (zooid, name) = f.zooid("scope test");
        let primary = observe_scope(&f.storage, DEFAULT_SCOPE_ID, "Spawn", |_, _, handle| {
            Ok(handle)
        })?;
        let storage = f
            .storage
            .clone()
            .with_collections([(DEFAULT_SCOPE_ID, primary)].into());
        let read = Rights::requested(&storage, &["read".into()])?;
        let mut wish = DeclareWish::default();
        wish.launch.rights = Some(read.clone());
        let author = byte_id(4);
        let declare =
            |place, wish: &DeclareWish| f.spawn.declare_zooid(zooid, place, None, wish, author);
        let first = declare(Place::Host(f.host), &wish)?;
        let placement = f.spawn.placed(f.host)?.here().next().unwrap().clone();
        assert_eq!(Rights::for_placement(&storage, &placement)?, read);
        let mut forged = placement.clone();
        forged.launch.rights = Some(Rights::primary(&storage)?);
        assert!(Rights::for_placement(&storage, &forged).is_err());
        assert_eq!(
            declare(Place::Host(f.host), &DeclareWish::default())?.declaration,
            first.declaration
        );
        wish.launch.rights = Some(Rights::primary(&storage)?);
        assert!(declare(Place::Host(other_host()), &wish).is_err());
        declare(Place::Host(other_host()), &DeclareWish::default())?;
        declare(Place::Rest, &DeclareWish::default())?;
        declare(Place::Host(f.host), &DeclareWish::default())?;
        assert_eq!(
            f.spawn.show(&name)?.declared.heads[0].rights.as_ref(),
            Some(&read)
        );
        wish.launch.rights = Some(Rights::default());
        let empty = declare(Place::Host(f.host), &wish)?;
        assert!(!empty.already);
        let placement = f.spawn.placed(f.host)?.here().next().unwrap().clone();
        assert_eq!(placement.launch.rights, Some(Rights::default()));
        assert!(Rights::for_placement(&storage, &placement).is_err());
        Ok(())
    }

    #[test]
    fn explicit_empty_is_not_legacy_and_writes_need_delegation() -> Result<()> {
        let f = fixture();
        let (zooid, _) = f.zooid("legacy test");
        let (legacy, id) = far(zooid, Place::Host(f.host), None, &[]);
        f.spawn.publish(legacy)?;
        let primary = observe_scope(&f.storage, DEFAULT_SCOPE_ID, "Spawn", |_, _, handle| {
            Ok(handle)
        })?;
        let storage = f
            .storage
            .clone()
            .with_collections([(DEFAULT_SCOPE_ID, primary)].into());
        let placement = f.spawn.placed(f.host)?.here().next().unwrap().clone();
        assert_eq!(placement.launch.rights, None);
        let rights = Rights::for_placement(&storage, &placement)?;
        assert!(rights
            .access(&[(DEFAULT_SCOPE_ID, Inline::new([42; 32]))].into())
            .is_none());
        let reader = storage.with_run_scope(byte_id(1), byte_id(2), false);
        assert!(rights.check_node(&reader).is_err());
        assert!(!allows_tool(false, false, "zooid_spawn"));
        assert!(!allows_tool(true, false, "zooid_goal"));
        assert!(allows_tool(true, true, "zooid_spawn"));
        assert!(allows_tool(false, false, "goals_show"));
        assert!(!allows_tool(false, false, "goals_note"));
        assert!(allows_tool(true, false, "goals_note"));
        let mut wish = DeclareWish::default();
        wish.launch.rights = Some(Rights::default());
        let empty = f
            .spawn
            .declare_zooid(zooid, Place::Host(f.host), None, &wish, byte_id(4))?;
        assert_ne!(id, empty.declaration);
        Ok(())
    }

    #[test]
    fn actual_declarer_and_destination_each_bound_the_run() -> Result<()> {
        use triblespace::core::collection::{
            AdmissionPolicy, CollectionPolicy, CollectionStoreExt,
        };
        let f = fixture();
        let other = ed25519_dalek::SigningKey::from_bytes(&[43; 32]);
        let (source, private) = f.storage.with_store(|store, node, _| {
            let source = store.collection(
                "work",
                CollectionPolicy::new(
                    AdmissionPolicy::Open,
                    AdmissionPolicy::direct(other.verifying_key()),
                ),
            )?;
            let private = store.collection(
                "private",
                triblespace::core::collection::private_policy(node.verifying_key()),
            )?;
            Ok((source, private))
        })?;
        let storage = f
            .storage
            .clone()
            .with_collections([(DEFAULT_SCOPE_ID, source.handle())].into());
        let zooid = *genid();
        let mut rights = Rights::primary(&storage)?;
        rights.read.insert(private.handle());
        let publish = |rights: Rights, follows: Vec<Id>| -> Result<Placement> {
            let launch = LaunchWish {
                rights: Some(rights),
                ..Default::default()
            };
            let (fragment, declaration) = declaration_fragment(&DeclarationFacts {
                zooid,
                place: Place::Host(f.host),
                model_spec: None,
                follows,
                launch: launch.clone(),
                cover: Default::default(),
                author: Some(f.spawn.active_persona("agent-cc")?),
                declared_at: None,
                host_label: None,
                model_label: None,
                reason: None,
                despawn: false,
                report: None,
            });
            f.storage.with_store(|store, signer, runtime| {
                store.commit(source, &other, fragment)?;
                runtime.block_on(crate::storage::ensure_downstream(store, source, signer))?;
                Ok(())
            })?;
            Ok(Placement {
                declaration,
                zooid,
                name: "worker".into(),
                model_spec: None,
                tip: None,
                launch,
                pending: None,
                pending_refusal: None,
            })
        };
        // The executing node owns private. The actual work writer does not,
        // even though it named the same trusted persona in the annotation.
        let foreign = publish(rights, vec![])?;
        let error = Rights::for_placement(&storage, &foreign).unwrap_err();
        assert!(
            format!("{error:#}").contains("no single admitted"),
            "{error:#}"
        );
        // A genuine request for work alone is capped by the destination's
        // READ-only admission, even though the publisher can write there.
        let work = publish(Rights::primary(&storage)?, vec![foreign.declaration])?;
        let effective = Rights::for_placement(&storage, &work)?;
        assert_eq!(
            effective.access(storage.collection_routes().unwrap()),
            Some(Access {
                writable: false,
                delegate: false
            })
        );
        Ok(())
    }

    fn other_host() -> HostKey {
        Inline::new([42; 32])
    }

    fn byte_id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    /// A declaration as another replica wrote it.
    fn far(zooid: Id, place: Place, spec: Option<Id>, follows: &[Id]) -> (Fragment, Id) {
        declaration_fragment(&DeclarationFacts {
            zooid,
            place,
            model_spec: spec,
            follows: follows.to_vec(),
            launch: LaunchWish::default(),
            cover: super::CoverWish::default(),
            author: None,
            declared_at: None,
            host_label: None,
            model_label: None,
            reason: None,
            despawn: false,
            report: None,
        })
    }

    fn reason(zooid: &DeclaredZooid) -> &str {
        match &zooid.standing {
            Standing::Nothing { reason } => reason,
            here => panic!("something follows: {here:?}"),
        }
    }

    fn head_ids(zooid: &DeclaredZooid) -> BTreeSet<Id> {
        zooid.heads.iter().map(|head| head.id).collect()
    }

    #[test]
    fn a_placement_here_is_found_with_its_tip_and_nothing_follows_elsewhere() {
        let f = fixture();
        let (zooid, name) = f.zooid("Lives here.");
        let mut archive = Archive::default();
        let (lived, foreign) = (ctx(), ctx());
        archive.named(lived, &name);
        let tip = archive.chain(None, lived, 3);
        archive.named(foreign, "someone-else");
        archive.chain(None, foreign, 5);
        f.archive(archive);
        let declared = f
            .spawn
            .declare(&DeclareRequest {
                reason: Some("it is warm here".to_owned()),
                ..request(&name, PlaceWish::Here)
            })
            .unwrap();
        assert!(!declared.already && declared.follows.is_empty());

        let placed = f.spawn.placed(f.host).unwrap();
        assert_eq!(
            placed.here().collect::<Vec<_>>(),
            [&Placement {
                declaration: declared.declaration,
                zooid,
                name: name.clone(),
                model_spec: None,
                tip: Some(tip),
                launch: LaunchWish::default(),
                pending: None,
                pending_refusal: None,
            }]
        );
        // The collections it was read from, for the caller to bind.
        let collection = |scope| {
            f.storage
                .with_store(|pile, signer, runtime| {
                    Ok(f.storage
                        .open_collection_read(pile, scope, signer.verifying_key(), runtime)?
                        .handle())
                })
                .unwrap()
        };
        assert_eq!(placed.spawn, collection(DEFAULT_SCOPE_ID));
        assert_eq!(
            placed.archive,
            Some(collection(crate::schemas::blockdag::DEFAULT_SCOPE_ID))
        );

        let elsewhere = f.spawn.placed(other_host()).unwrap();
        assert_eq!(elsewhere.here().count(), 0);
        assert_eq!(elsewhere.archive, None);
        assert_eq!(
            head_ids(&elsewhere.zooids[0]),
            [declared.declaration].into()
        );
        assert!(reason(&elsewhere.zooids[0]).contains("lives elsewhere"));
        let shown = f.shown(&name);
        assert!(shown.contains(&host_text(f.host)), "{shown}");
        assert!(shown.contains("why: it is warm here"), "{shown}");
    }

    #[test]
    fn a_placed_zooid_with_no_history_is_a_beginning() {
        let f = fixture();
        let (_, name) = f.zooid("Has not lived yet.");
        f.declare(&name, PlaceWish::Here);
        let placed = f.spawn.placed(f.host).unwrap();
        assert_eq!(placed.here().map(|p| p.tip).collect::<Vec<_>>(), [None]);
    }

    #[test]
    fn a_rest_the_host_could_not_see_holds_whichever_order_they_arrive_in() {
        // The host saw the placement, then learned of the rest.
        let f = fixture();
        let (zooid, _) = f.zooid("Moves away.");
        let (placement, placement_id) = far(zooid, Place::Host(f.host), None, &[]);
        let (rest, rest_id) = far(zooid, Place::Rest, None, &[placement_id]);
        f.spawn.publish(placement.clone()).unwrap();
        assert_eq!(f.spawn.placed(f.host).unwrap().here().count(), 1);
        f.spawn.publish(rest).unwrap();
        let one = f.one(f.host);
        assert_eq!(head_ids(&one), [rest_id].into());
        assert!(reason(&one).contains("at rest"));
        // Nor does the placement come back by being published again.
        f.spawn.publish(placement).unwrap();
        assert!(reason(&f.one(f.host)).contains("at rest"));

        // The rest first, the placement it follows later.
        let f = fixture();
        let (zooid, _) = f.zooid("Moves away.");
        let (placement, placement_id) = far(zooid, Place::Host(f.host), None, &[]);
        let (rest, rest_id) = far(zooid, Place::Rest, None, &[placement_id]);
        f.spawn.publish(rest).unwrap();
        assert!(reason(&f.one(f.host)).contains("at rest"));
        f.spawn.publish(placement).unwrap();
        let one = f.one(f.host);
        assert_eq!(head_ids(&one), [rest_id].into());
        assert!(reason(&one).contains("at rest"));
    }

    #[test]
    fn a_concurrent_move_and_rest_are_two_heads_until_one_follows_both() {
        let f = fixture();
        let (zooid, name) = f.zooid("Torn.");
        let (first, first_id) = far(zooid, Place::Host(other_host()), None, &[]);
        let (moved, moved_id) = far(zooid, Place::Host(f.host), None, &[first_id]);
        let (rest, rest_id) = far(zooid, Place::Rest, None, &[first_id]);
        for facts in [first, moved, rest] {
            f.spawn.publish(facts).unwrap();
        }
        for host in [f.host, other_host()] {
            let one = f.one(host);
            assert_eq!(head_ids(&one), [moved_id, rest_id].into());
            assert!(reason(&one).contains("2 declarations stand"));
        }
        let shown = f.shown(&name);
        for expected in [format!("{moved_id:x}"), format!("{rest_id:x}")] {
            assert!(shown.contains(&expected), "missing {expected} in\n{shown}");
        }
        assert!(shown.contains("at rest") && shown.contains(&host_text(f.host)));
        assert!(!shown.contains(&format!("{first_id:x}")), "{shown}");

        // Saying again what one of two heads says is still worth saying.
        let settled = f.declare(&name, PlaceWish::Here);
        assert!(!settled.already);
        assert_eq!(
            settled.follows.iter().copied().collect::<BTreeSet<_>>(),
            [moved_id, rest_id].into()
        );
        assert_eq!(f.spawn.placed(f.host).unwrap().here().count(), 1);
    }

    #[test]
    fn declarations_that_follow_the_same_one_with_different_models_are_two() {
        let f = fixture();
        let (zooid, _) = f.zooid("Two models.");
        let (first, first_id) = far(zooid, Place::Rest, None, &[]);
        let place = Place::Host(f.host);
        let (left, left_id) = far(zooid, place, Some(byte_id(1)), &[first_id]);
        let (right, right_id) = far(zooid, place, Some(byte_id(2)), &[first_id]);
        let (unbound, unbound_id) = far(zooid, place, None, &[first_id]);
        let expected: BTreeSet<Id> = [left_id, right_id, unbound_id].into();
        assert_eq!(expected.len(), 3);
        for facts in [first, left, right, unbound] {
            f.spawn.publish(facts).unwrap();
        }
        let one = f.one(f.host);
        assert_eq!(head_ids(&one), expected);
        assert!(reason(&one).contains("3 declarations stand"));
    }

    #[test]
    fn what_annotates_a_declaration_is_not_part_of_it() {
        let plain = DeclarationFacts {
            zooid: byte_id(1),
            place: Place::AnyHost,
            model_spec: None,
            follows: vec![byte_id(9), byte_id(8)],
            launch: LaunchWish::default(),
            cover: super::CoverWish::default(),
            author: None,
            declared_at: None,
            host_label: None,
            model_label: None,
            reason: None,
            despawn: false,
            report: None,
        };
        let annotated = DeclarationFacts {
            follows: vec![byte_id(8), byte_id(9)],
            author: Some(byte_id(3)),
            declared_at: Some(crate::clock::point_now().unwrap()),
            host_label: Some("testhost".to_owned()),
            model_label: Some("a label".to_owned()),
            reason: Some("why".to_owned()),
            despawn: true,
            report: Some("done".to_owned()),
            ..plain.clone()
        };
        assert_eq!(
            declaration_fragment(&plain).1,
            declaration_fragment(&annotated).1
        );
    }

    #[test]
    fn a_zooid_that_declared_nothing_is_no_error_and_nothing_to_consider() {
        let f = fixture();
        let (_, name) = f.zooid("Never declared.");
        let placed = f.spawn.placed(f.host).unwrap();
        assert!(placed.zooids.is_empty() && placed.archive.is_none());
        assert!(!f.shown(&name).contains("declar"));
    }

    #[test]
    fn declaring_the_same_again_writes_nothing() {
        let f = fixture();
        let (_, name) = f.zooid("Says it twice.");
        let first = f.declare(&name, PlaceWish::Here);
        let before = f.spawn.show(&name).unwrap().declared;
        let again = f
            .spawn
            .declare(&DeclareRequest {
                reason: Some("again".to_owned()),
                model_label: Some("a label".to_owned()),
                ..request(&name, PlaceWish::At(Place::Host(f.host)))
            })
            .unwrap();
        assert!(again.already);
        assert_eq!(again.declaration, first.declaration);
        assert!(again.line(&name).contains("nothing written"));
        assert_eq!(f.spawn.show(&name).unwrap().declared, before);

        // Another model, or another place, is something else to say.
        let bound = f
            .spawn
            .declare(&DeclareRequest {
                model_spec: Some(byte_id(5)),
                ..request(&name, PlaceWish::Here)
            })
            .unwrap();
        assert!(!bound.already);
        assert_eq!(bound.follows, [first.declaration]);
        let rest = f.declare(&name, PlaceWish::At(Place::Rest));
        assert_eq!(rest.follows, [bound.declaration]);
        // And returning is new: it follows the rest.
        let back = f.declare(&name, PlaceWish::Here);
        assert!(!back.already && back.declaration != first.declaration);
        let declared = f.spawn.show(&name).unwrap().declared;
        assert_eq!((declared.heads.len(), declared.followed), (1, 3));
    }

    #[test]
    fn a_history_that_cannot_say_where_it_ends_is_returned_with_its_reason() {
        let f = fixture();
        let (_, name) = f.zooid("Lived twice at once.");
        let mut archive = Archive::default();
        let (left, right) = (ctx(), ctx());
        for context in [left, right] {
            archive.named(context, &name);
            archive.chain(None, context, 2);
        }
        f.archive(archive);
        let declared = f.declare(&name, PlaceWish::Here);
        let one = f.one(f.host);
        assert_eq!(head_ids(&one), [declared.declaration].into());
        assert!(reason(&one).contains("diverges"), "{}", reason(&one));
    }

    /// A standing local zooid in a next context: its predecessor's history and
    /// its own, fresh one share no ancestry, and the run that began the context
    /// recorded where the predecessor's ended. That end is behind, so the
    /// placement is found at the context's own tip, not refused as diverging.
    #[test]
    fn a_next_contexts_placement_is_at_its_own_tip_past_its_predecessors_end() {
        let f = fixture();
        let (zooid, name) = f.zooid("Lives again.");
        let mut archive = Archive::default();
        let (before, now) = (ctx(), ctx());
        archive.named(before, &name);
        let ended = archive.chain(None, before, 3);
        archive.named(now, &name);
        let tip = archive.chain(None, now, 2);
        f.archive(archive);
        let run = entity! { _ @
            metadata::tag: KIND_RUN,
            attrs::of: zooid,
            metadata::started_at: crate::clock::point(crate::clock::now().unwrap()).unwrap(),
        };
        let run_id = run.root().unwrap();
        let mut facts = Fragment::empty();
        facts += run;
        facts += entity! { ExclusiveId::force_ref(&run_id) @ attrs::predecessor_end: ended };
        f.spawn.publish(facts).unwrap();
        f.declare(&name, PlaceWish::Here);
        let placed = f.spawn.placed(f.host).unwrap();
        assert_eq!(
            placed.here().map(|p| p.tip).collect::<Vec<_>>(),
            [Some(tip)],
            "{:?}",
            placed
                .zooids
                .iter()
                .map(|z| &z.standing)
                .collect::<Vec<_>>()
        );
    }

    #[test]
    fn an_ambiguous_history_does_not_hide_a_neighbour() {
        let f = fixture();
        let (torn, torn_name) = f.zooid("Lived twice at once.");
        let (well, well_name) = f.zooid("Lived once.");
        let mut archive = Archive::default();
        for (name, contexts) in [(&torn_name, 2), (&well_name, 1)] {
            for _ in 0..contexts {
                let context = ctx();
                archive.named(context, name);
                archive.chain(None, context, 2);
            }
        }
        f.archive(archive);
        f.declare(&torn_name, PlaceWish::Here);
        f.declare(&well_name, PlaceWish::Here);
        let placed = f.spawn.placed(f.host).unwrap();
        assert_eq!(placed.here().map(|p| p.zooid).collect::<Vec<_>>(), [well]);
        assert!(placed
            .zooids
            .iter()
            .any(|z| z.zooid == torn && reason(z).contains("diverges")));
    }

    #[test]
    fn facts_this_reader_does_not_know_are_shown_and_never_an_error() {
        let unknown = byte_id(77);

        // Something it does not know beside a placement changes nothing.
        let f = fixture();
        let (_, name) = f.zooid("Carries more.");
        let id = f.declare(&name, PlaceWish::Here).declaration;
        f.spawn
            .publish(entity! { ExclusiveId::force_ref(&id) @
                metadata::tag: unknown,
                attrs::exit_code: 7u64,
            })
            .unwrap();
        assert_eq!(f.spawn.placed(f.host).unwrap().here().count(), 1);

        // A place it does not know beside the host is a second place.
        f.spawn
            .publish(entity! { ExclusiveId::force_ref(&id) @ attrs::place: unknown })
            .unwrap();
        let one = f.one(f.host);
        assert!(reason(&one).contains("several places"), "{}", reason(&one));
        let shown = f.shown(&name);
        assert!(
            shown.contains(&format!("place {unknown:x}")) && shown.contains(&host_text(f.host)),
            "{shown}"
        );

        // Two hosts by merge, two models by merge, an unknown place alone,
        // no place at all.
        let second = |facts: fn(Id, &Fixture) -> Fragment, expected: &str| {
            let f = fixture();
            let (zooid, name) = f.zooid("Merged.");
            f.spawn.publish(facts(zooid, &f)).unwrap();
            let one = f.one(f.host);
            assert!(reason(&one).contains(expected), "{}", reason(&one));
            assert!(f.shown(&name).contains("declares: "));
        };
        second(
            |zooid, f| {
                let (mut facts, id) = far(zooid, Place::Host(f.host), None, &[]);
                facts += entity! { ExclusiveId::force_ref(&id) @ attrs::host: other_host() };
                facts
            },
            "several places",
        );
        second(
            |zooid, f| {
                let (mut facts, id) = far(zooid, Place::Host(f.host), Some(byte_id(1)), &[]);
                facts += entity! { ExclusiveId::force_ref(&id) @ attrs::model_spec: byte_id(2) };
                facts
            },
            "several models",
        );
        second(
            |zooid, _| {
                entity! { _ @
                    metadata::tag: KIND_DECLARATION,
                    attrs::zooid: zooid,
                    attrs::place: byte_id(77),
                }
            },
            "does not know",
        );
        second(
            |zooid, _| entity! { _ @ metadata::tag: KIND_DECLARATION, attrs::zooid: zooid },
            "names no place",
        );
        second(
            |zooid, f| {
                let (mut facts, id) = far(zooid, Place::Host(f.host), None, &[]);
                facts += entity! { ExclusiveId::force_ref(&id) @ attrs::follows: id };
                let (rest, _) = far(zooid, Place::Rest, None, &[byte_id(50)]);
                facts += rest;
                facts
            },
            "2 declarations stand",
        );
    }

    #[test]
    fn a_declaration_is_followed_only_by_one_about_the_same_zooid() {
        let f = fixture();
        let (zooid, name) = f.zooid("Stays.");
        let (other, _) = f.zooid("Someone else.");
        let id = f.declare(&name, PlaceWish::Here).declaration;
        let (foreign, _) = far(other, Place::Rest, None, &[id]);
        f.spawn.publish(foreign).unwrap();
        let placed = f.spawn.placed(f.host).unwrap();
        assert_eq!(placed.here().map(|p| p.zooid).collect::<Vec<_>>(), [zooid]);
    }

    #[test]
    fn only_the_bound_model_matches_and_a_label_never_decides() {
        let f = fixture();
        let (_, name) = f.zooid("Binds a model.");
        let (bound, same_label) = (byte_id(1), byte_id(2));
        f.spawn
            .declare(&DeclareRequest {
                model_spec: Some(bound),
                model_label: Some("the-model".to_owned()),
                ..request(&name, PlaceWish::Here)
            })
            .unwrap();
        // Two local models are called `the-model`.
        let admitted = |f: &Fixture| -> Vec<Id> {
            let placed = f.spawn.placed(f.host).unwrap();
            let placement = placed.here().next().unwrap().clone();
            [bound, same_label]
                .into_iter()
                .filter(|spec| placement.admits(*spec))
                .collect()
        };
        assert_eq!(admitted(&f), [bound]);
        let shown = f.shown(&name);
        assert!(
            shown.contains(&format!("binds model: {bound:x}")),
            "{shown}"
        );
        assert!(shown.contains("model label: the-model"), "{shown}");

        // Without a binding the node chooses, whatever the label says.
        f.spawn
            .declare(&DeclareRequest {
                model_label: Some("the-model".to_owned()),
                ..request(&name, PlaceWish::Here)
            })
            .unwrap();
        assert_eq!(admitted(&f), [bound, same_label]);
    }

    #[test]
    fn a_run_that_names_its_declaration_leaves_the_declaration_as_it_is() {
        let f = fixture();
        let (zooid, name) = f.zooid("Lives.");
        f.declare(&name, PlaceWish::Here);
        let before = f.spawn.placed(f.host).unwrap().zooids;
        let declaration = before[0].heads[0].id;
        let run = entity! { _ @
            metadata::tag: KIND_RUN,
            attrs::of: zooid,
            metadata::started_at:
                crate::clock::point(Epoch::from_unix_seconds(1_800_000_000.0)).unwrap(),
        };
        let run_id = run.root().unwrap();
        let mut facts = run;
        facts += realises_fragment(run_id, declaration);
        facts += entity! { ExclusiveId::force_ref(&run_id) @
            metadata::finished_at:
                crate::clock::point(Epoch::from_unix_seconds(1_800_000_600.0)).unwrap(),
        };
        f.spawn.publish(facts).unwrap();
        assert_eq!(f.spawn.placed(f.host).unwrap().zooids, before);
        let view = f.spawn.show(&name).unwrap();
        assert_eq!(view.runs[0].realises, [declaration]);
        assert!(f
            .shown(&name)
            .contains(&format!("realises declaration: {declaration:x}")));
    }

    #[test]
    fn a_zooid_without_one_name_has_no_one_history_to_continue() {
        // Hosts named it apart.
        let f = fixture();
        let (zooid, name) = f.zooid("Named twice.");
        f.declare(&name, PlaceWish::Here);
        f.spawn
            .publish(super::super::name_fragment(zooid, "another-name", None))
            .unwrap();
        assert!(reason(&f.one(f.host)).contains("several names"));

        // Another zooid has the same name.
        let f = fixture();
        let (_, name) = f.zooid("Shares.");
        f.declare(&name, PlaceWish::Here);
        let (facts, twin, _) = super::super::spawn_core("Shares it.").unwrap();
        f.spawn.publish(facts).unwrap();
        f.spawn
            .publish(super::super::name_fragment(twin, &name, None))
            .unwrap();
        assert!(reason(&f.one(f.host)).contains("shares the name"));

        // The declaration arrived and the zooid's own facts did not.
        let f = fixture();
        f.spawn
            .publish(far(byte_id(3), Place::Host(f.host), None, &[]).0)
            .unwrap();
        assert!(reason(&f.one(f.host)).contains("no name here"));
    }

    #[test]
    fn mcp_spawn_declares_with_an_explicit_spawner_and_at_most_one_place() {
        use crate::mcp::{Faculty as _, InvalidArguments};
        let f = fixture();
        let (_, name) = f.zooid("Declares for itself.");
        let mcp = crate::spawn::mcp::Spawn::with_storage(f.storage.clone())
            .with_launch(LaunchConfig::under_home(f._directory.path()));
        let call = |tool: &str, arguments: serde_json::Value| -> Result<String> {
            let mut text = String::new();
            let mut emit = |part| {
                if let crate::out::Part::Text { text: part } = part {
                    text.push_str(&part);
                }
                Ok(())
            };
            mcp.call(
                tool,
                serde_json::to_vec(&arguments).unwrap().into(),
                &mut crate::out::Out::new(&mut emit),
            )?;
            Ok(text)
        };
        for bad in [
            serde_json::json!({"name": name, "any_host": true}),
            serde_json::json!({"name": name, "spawner": "agent-cc", "here": true, "any_host": true}),
            serde_json::json!({"name": name, "spawner": "agent-cc", "any_host": true, "rest": true}),
            serde_json::json!({"name": name, "spawner": "agent-cc", "any_host": true, "model_spec": "label"}),
        ] {
            let error = call("zooid_spawn", bad.clone()).unwrap_err();
            assert!(error.is::<InvalidArguments>(), "{bad}: {error:#}");
        }
        assert!(f.spawn.show(&name).unwrap().declared.heads.is_empty());
        // Spawning declares placement. The host owns the start.
        assert!(!mcp.tools().iter().any(|tool| tool.name == "zooid_realise"));
        let error = call("zooid_realise", serde_json::json!({})).unwrap_err();
        assert!(error.to_string().contains("no tool"), "{error:#}");
        assert!(call("zooid_declare", serde_json::json!({"name": name})).is_err());
        let said = call(
            "zooid_spawn",
            serde_json::json!({
                "name": name, "spawner": "agent-cc", "any_host": true,
                "model_spec": format!("{:x}", byte_id(4)), "why": "to live",
            }),
        )
        .unwrap();
        assert!(said.contains("its first here"), "{said}");
        assert!(
            said.contains(&format!("zooid_show (name: {name})")),
            "{said}"
        );
        assert!(!said.contains("zooid_realise"), "{said}");
        let view = f.spawn.show(&name).unwrap();
        let [head] = view.declared.heads.as_slice() else {
            panic!("{:?}", view.declared);
        };
        assert_eq!(head.single_place().unwrap(), Place::AnyHost);
        assert_eq!(head.model_spec, [byte_id(4)]);
        assert_eq!(head.reason, ["to live".to_owned()]);
        let author = Relations::with_storage(f.storage.clone())
            .person_state("agent-cc")
            .unwrap()
            .unwrap()
            .person;
        assert_eq!(head.author, [author]);
        assert!(view.runs.is_empty());

        for tool in mcp
            .tools()
            .iter()
            .filter(|t| matches!(t.name, "zooid_spawn" | "zooid_goal"))
        {
            assert!(tool.description.contains("zooid_show"), "{}", tool.name);
            assert!(!tool.description.contains("zooid_realise"), "{}", tool.name);
        }

        // The same status lookup works for an already submitted turn.
        let args = serde_json::json!({
            "brief": "Read the sample.", "spawner": "agent-cc",
            "scheduled": true, "provider": "codex", "slot": "sample/1",
        });
        let first = call("zooid_spawn", args.clone()).unwrap();
        let name = first.lines().next().unwrap();
        let retry = call("zooid_spawn", args).unwrap();
        assert_eq!(retry.lines().next(), Some(name));
        assert!(retry.contains("already declares"), "{retry}");
        assert!(retry.contains("already submitted"), "{retry}");
        assert!(retry.contains("zooid_show"), "{retry}");
        assert!(!retry.contains("nothing started"), "{retry}");
        let shown = call("zooid_show", serde_json::json!({"name": name})).unwrap();
        assert!(shown.contains("sample/1"), "{shown}");
        assert!(shown.contains("pending"), "{shown}");
    }

    /// The tools give no new zooid a name: `name` addresses a zooid that
    /// exists, and a new zooid's name comes from its brief.
    #[test]
    fn mcp_names_only_address_zooids_that_exist() {
        use crate::mcp::{Faculty as _, InvalidArguments};
        let f = fixture();
        let mcp = crate::spawn::mcp::Spawn::with_storage(f.storage.clone())
            .with_launch(LaunchConfig::under_home(f._directory.path()));
        let call = |tool: &str, arguments: serde_json::Value| -> Result<String> {
            let mut text = String::new();
            let mut emit = |part| {
                if let crate::out::Part::Text { text: part } = part {
                    text.push_str(&part);
                }
                Ok(())
            };
            mcp.call(
                tool,
                serde_json::to_vec(&arguments).unwrap().into(),
                &mut crate::out::Out::new(&mut emit),
            )?;
            Ok(text)
        };
        let error = call(
            "zooid_spawn",
            serde_json::json!({
                "brief": "A task that wanted a name of its own.",
                "name": "chosen-name", "spawner": "agent-cc",
            }),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("no zooid is named chosen-name"),
            "{error:#}"
        );
        assert!(f.spawn.show("chosen-name").is_err());
        assert!(f.spawn.list().unwrap().is_empty(), "nothing was written");
        // A goal's zooid is a new zooid: zooid_goal takes no name at all.
        let error = call(
            "zooid_goal",
            serde_json::json!({"goal": "04c5bb0d", "name": "chosen-name", "spawner": "agent-cc"}),
        )
        .unwrap_err();
        assert!(error.is::<InvalidArguments>(), "{error:#}");
        // An existing zooid is still spawned by its name.
        let (_, name) = f.zooid("Declared by name.");
        let said = call(
            "zooid_spawn",
            serde_json::json!({"name": name, "spawner": "agent-cc"}),
        )
        .unwrap();
        assert!(said.starts_with(&name), "{said}");
        // No description offers a chosen name for a new zooid.
        for tool in mcp.tools() {
            for text in [tool.description, tool.input_schema] {
                assert!(
                    !text.contains("instead of the brief's proquints"),
                    "{}: {text}",
                    tool.name
                );
            }
        }
    }

    #[test]
    fn declaring_refuses_what_it_cannot_record() {
        let f = fixture();
        let (_, name) = f.zooid("Refused.");
        let error =
            |request: &DeclareRequest| format!("{:#}", f.spawn.declare(request).unwrap_err());
        assert!(error(&DeclareRequest {
            persona: "nobody".to_owned(),
            ..request(&name, PlaceWish::Here)
        })
        .contains("nobody"));
        assert!(error(&DeclareRequest {
            model_spec: Some(byte_id(1)),
            ..request(&name, PlaceWish::At(Place::Rest))
        })
        .contains("binds no model"));
        assert!(error(&request("no-such-zooid", PlaceWish::Here)).contains("no-such-zooid"));
        assert!(f.spawn.placed(f.host).unwrap().zooids.is_empty());

        for (here, host, any_host, rest) in [
            (false, None, false, false),
            (true, None, true, false),
            (true, None, false, true),
            (false, Some("ab"), false, false),
            (true, Some("ab"), false, false),
        ] {
            assert!(PlaceWish::one_of(here, host, any_host, rest).is_err());
        }
        let key = host_text(f.host);
        assert!(matches!(
            PlaceWish::one_of(false, Some(&key), false, false),
            Ok(PlaceWish::At(Place::Host(host))) if host == f.host
        ));
    }

    #[test]
    fn placement_settled_distinguishes_finished_from_unended_parent_stopped_lost_and_pending() {
        let f = fixture();
        let (zooid, name) = f.zooid("Historical finished task.");
        let declared = f.spawn.declare(&request(&name, PlaceWish::Here)).unwrap();
        let is_settled = || f.spawn.placed(f.host).unwrap().is_settled(zooid);
        // 1. Fresh declaration with no run is not settled.
        assert!(!is_settled(), "unrealised declaration must not be settled");

        // 2. Unended run realising it is not settled.
        let run1 = id_hex!("a1000000000000000000000000000001");
        let start1: crate::spawn::IntervalValue = (
            hifitime::Epoch::from_unix_seconds(1_700_000_000.0),
            hifitime::Epoch::from_unix_seconds(1_700_000_000.0),
        )
            .try_to_inline()
            .unwrap();
        let end1: crate::spawn::IntervalValue = (
            hifitime::Epoch::from_unix_seconds(1_700_000_300.0),
            hifitime::Epoch::from_unix_seconds(1_700_000_300.0),
        )
            .try_to_inline()
            .unwrap();
        let mut start_frag = Fragment::empty();
        start_frag += entity! { ExclusiveId::force_ref(&run1) @
            metadata::tag: KIND_RUN,
            attrs::of: zooid,
            attrs::realises: declared.declaration,
            attrs::host: f.host,
            metadata::tag: crate::schemas::spawn::TAG_PARENT_OWNED_RUN,
            metadata::started_at: start1,
        };
        f.spawn.publish(start_frag).unwrap();
        assert!(!is_settled(), "unended run must not be settled");

        // 3. Clean normal exit (not parent_stopped, not lost, not limit) IS settled.
        let mut end_frag = Fragment::empty();
        end_frag += entity! { ExclusiveId::force_ref(&run1) @
            metadata::finished_at: end1,
            attrs::exit_code: 0u64,
        };
        f.spawn.publish(end_frag).unwrap();
        assert!(is_settled(), "cleanly ended run must be settled");

        // 4. Submitting a pending occurrence makes it NOT settled.
        f.spawn
            .submit(
                zooid,
                &declared,
                &crate::spawn::OccurrenceWish {
                    slot: "slot/1".to_owned(),
                    workdir: None,
                    reason: None,
                },
                None,
            )
            .unwrap();
        assert!(!is_settled(), "pending occurrence must not be settled");

        // 5. A parent_stopped run (host shutdown) is NOT settled because next_context_due is Ok.
        let (zooid_ps, name_ps) = f.zooid("Host-stopped standing zooid.");
        let decl_ps = f
            .spawn
            .declare(&request(&name_ps, PlaceWish::Here))
            .unwrap();
        let run_ps = id_hex!("a2000000000000000000000000000002");
        let mut ps_frag = Fragment::empty();
        ps_frag += entity! { ExclusiveId::force_ref(&run_ps) @
            metadata::tag: KIND_RUN,
            attrs::of: zooid_ps,
            attrs::realises: decl_ps.declaration,
            attrs::host: f.host,
            metadata::tag: crate::schemas::spawn::TAG_PARENT_OWNED_RUN,
            metadata::tag: crate::schemas::spawn::TAG_PARENT_STOPPED_RUN,
            metadata::started_at: start1,
            metadata::finished_at: end1,
            attrs::exit_code: 0u64,
        };
        f.spawn.publish(ps_frag).unwrap();
        let ps_settled = f.spawn.placed(f.host).unwrap().is_settled(zooid_ps);
        assert!(
            !ps_settled,
            "parent_stopped run due for next context must not be settled"
        );

        // 6. A lost run is NOT settled (must still trigger lost-run recovery/reporting).
        let (zooid_lost, name_lost) = f.zooid("Lost run zooid.");
        let decl_lost = f
            .spawn
            .declare(&request(&name_lost, PlaceWish::Here))
            .unwrap();
        let run_lost = id_hex!("a3000000000000000000000000000003");
        let mut lost_frag = Fragment::empty();
        lost_frag += entity! { ExclusiveId::force_ref(&run_lost) @
            metadata::tag: KIND_RUN,
            attrs::of: zooid_lost,
            attrs::realises: decl_lost.declaration,
            attrs::host: f.host,
            metadata::tag: crate::schemas::spawn::TAG_PARENT_OWNED_RUN,
            metadata::started_at: start1,
            metadata::finished_at: end1,
            attrs::result: "lost",
        };
        f.spawn.publish(lost_frag).unwrap();
        let lost_settled = f.spawn.placed(f.host).unwrap().is_settled(zooid_lost);
        assert!(!lost_settled, "lost run must not be settled");
    }

    #[test]
    fn trusted_node_replaces_same_place_ceiling_on_routed_storage_but_run_and_move_cannot(
    ) -> Result<()> {
        let f = fixture();
        let (zooid, name) = f.zooid("routed ceiling test");
        let primary = observe_scope(&f.storage, DEFAULT_SCOPE_ID, "Spawn", |_, _, handle| {
            Ok(handle)
        })?;
        // WorkspaceDispatch binds Storage via with_collections (selected_workspace() is None,
        // run_scope() is None).
        let routed = f
            .storage
            .clone()
            .with_collections([(DEFAULT_SCOPE_ID, primary)].into());
        assert!(routed.selected_workspace().is_none());
        assert!(routed.run_scope().is_none());
        let routed_spawn = Spawn::new(
            routed.clone(),
            LaunchConfig::under_home(f._directory.path()),
        );
        let author = byte_id(4);

        // Start with an explicit empty ceiling at this host (the Step A cross-host move shape).
        let mut empty_wish = DeclareWish::default();
        empty_wish.launch.rights = Some(Rights::default());
        routed_spawn.declare_zooid(zooid, Place::Host(f.host), None, &empty_wish, author)?;
        assert_eq!(
            routed_spawn.show(&name)?.declared.heads[0].rights.as_ref(),
            Some(&Rights::default())
        );

        // A cross-host move still cannot widen rights.
        let mut full_wish = DeclareWish::default();
        full_wish.launch.rights = Some(Rights::primary(&routed)?);
        let move_err = routed_spawn
            .declare_zooid(zooid, Place::Host(other_host()), None, &full_wish, author)
            .unwrap_err();
        assert!(
            move_err
                .to_string()
                .contains("redeclaration would expand workspace rights"),
            "{move_err:#}"
        );

        // A hosted run acting under run_scope still cannot widen rights even at the same place.
        let hosted_run = routed.clone().with_run_scope(byte_id(7), zooid, true);
        let hosted_spawn = Spawn::new(hosted_run, LaunchConfig::under_home(f._directory.path()));
        let run_err = hosted_spawn
            .declare_zooid(zooid, Place::Host(f.host), None, &full_wish, author)
            .unwrap_err();
        assert!(
            run_err
                .to_string()
                .contains("redeclaration would expand workspace rights"),
            "{run_err:#}"
        );

        // Omitting rights at the same place still inherits the existing empty ceiling.
        routed_spawn.declare_zooid(
            zooid,
            Place::Host(f.host),
            None,
            &DeclareWish::default(),
            author,
        )?;
        assert_eq!(
            routed_spawn.show(&name)?.declared.heads[0].rights.as_ref(),
            Some(&Rights::default())
        );

        // The trusted node caller (collection_routes present, run_scope absent) CAN replace the
        // single standing ceiling at the same place with an explicit request.
        routed_spawn.declare_zooid(zooid, Place::Host(f.host), None, &full_wish, author)?;
        let placement = f.spawn.placed(f.host)?.here().next().unwrap().clone();
        assert_eq!(
            Rights::for_placement(&routed, &placement)?,
            Rights::primary(&routed)?
        );
        Ok(())
    }

    #[test]
    fn hosted_only_placed_observed_skips_archive_and_ignores_archive_commits() {
        let f = fixture();
        // Pre-seed Archive so the later unrelated Archive commit does not also
        // create a brand-new collection/capability proof (which ScopeWatch
        // deliberately watches).
        f.archive(Archive::default());
        let (hosted_id, hosted_name) = f.zooid("Hosted zooid on agy.");
        f.spawn
            .spawn(&SpawnRequest {
                name: Some(hosted_name.clone()),
                brief: None,
                place: PlaceWish::Here,
                spawner: "agent-cc".to_owned(),
                occurrence: None,
                declare: DeclareWish {
                    launch: LaunchWish {
                        provider: Some(super::Provider::Agy),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            })
            .unwrap();

        // ScopeWatch compares snapshots from the same retained store handle
        // (as an Erlkönig owner runs), not separate one-shot PileFile opens.
        let retained = f.storage.retained();
        let retained_spawn = Spawn::new(
            retained.clone(),
            LaunchConfig::under_home(f._directory.path()),
        );
        let commit_archive = |archive: Archive| {
            retained
                .with_store(|pile, signer, runtime| {
                    let collection = retained.open_collection_write(
                        pile,
                        crate::schemas::blockdag::DEFAULT_SCOPE_ID,
                        signer.verifying_key(),
                        runtime,
                    )?;
                    pile.commit(collection, signer, archive.facts)?;
                    runtime
                        .block_on(crate::storage::ensure_downstream(pile, collection, signer))?;
                    Ok(())
                })
                .unwrap();
        };

        let (placed, snap1, host_id, deps) = retained_spawn.placed_observed(f.host).unwrap();
        assert_eq!(
            placed.here().map(|p| p.zooid).collect::<Vec<_>>(),
            [hosted_id]
        );
        assert!(
            placed.archive.is_none(),
            "hosted-only placement must not open Archive"
        );
        assert!(
            !deps.all_records && !deps.all_blobs,
            "hosted-only placement watch must stay scope-local"
        );
        let mut watch = crate::storage::ScopeWatch::default();
        watch.record_dependencies(snap1, host_id, deps);

        // Committing a new Archive node must NOT invalidate a hosted-only watch.
        let mut archive = Archive::default();
        let c = ctx();
        archive.named(c, "other-resident");
        archive.chain(None, c, 2);
        commit_archive(archive);
        let snap2 = retained
            .with_authored(|authored, _| Ok(authored.store().snapshot()?))
            .unwrap();
        assert!(
            watch.is_unchanged(&snap2, host_id),
            "unrelated Archive commit must not invalidate hosted-only placement watch"
        );

        // Positive control: adding a model-bound (or local) zooid opens Archive,
        // populates its tip, and invalidates the watch on subsequent Archive writes.
        let (local_id, local_name) = {
            let (facts, id, _, name) = super::super::spawn_fragment("Local resident.").unwrap();
            retained_spawn.publish(facts).unwrap();
            (id, name)
        };
        let mut local_arch = Archive::default();
        let lc = ctx();
        local_arch.named(lc, &local_name);
        let tip = local_arch.chain(None, lc, 2);
        commit_archive(local_arch);
        retained_spawn
            .spawn(&SpawnRequest {
                name: Some(local_name.clone()),
                brief: None,
                place: PlaceWish::Here,
                spawner: "agent-cc".to_owned(),
                occurrence: None,
                declare: DeclareWish {
                    model_spec: Some(byte_id(42)),
                    launch: LaunchWish {
                        provider: Some(super::Provider::Local),
                        ..Default::default()
                    },
                    ..Default::default()
                },
            })
            .unwrap();

        let (placed2, snap3, host_id2, deps2) = retained_spawn.placed_observed(f.host).unwrap();
        assert!(placed2.archive.is_some());
        let local_p = placed2.here().find(|p| p.zooid == local_id).unwrap();
        assert_eq!(local_p.tip, Some(tip));
        let mut watch2 = crate::storage::ScopeWatch::default();
        watch2.record_dependencies(snap3, host_id2, deps2);

        let mut next_arch = Archive::default();
        let nc = ctx();
        next_arch.named(nc, "another-writer");
        next_arch.chain(None, nc, 1);
        commit_archive(next_arch);
        let snap4 = retained
            .with_authored(|authored, _| Ok(authored.store().snapshot()?))
            .unwrap();
        assert!(
            !watch2.is_unchanged(&snap4, host_id2),
            "Archive commit must invalidate watch when a local/model-bound zooid is placed"
        );
        retained.close().unwrap();
    }
}

#[cfg(test)]
thread_local! { static INTERRUPT_DEMAND: std::cell::Cell<bool> = const {std::cell::Cell::new(false)}; }
#[cfg(test)]
pub(crate) fn interrupt_next_demand() {
    INTERRUPT_DEMAND.with(|s| s.set(true));
}
#[cfg(test)]
pub(super) fn interrupt_demand_publication() -> bool {
    INTERRUPT_DEMAND.with(|s| s.replace(false))
}
