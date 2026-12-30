//! The colony peer by peer: which zooids each host runs, how recently each
//! was heard, and what the records cannot say.
//!
//! Like [`super::colony`], nothing here is authored state. [`peers_view`] is
//! one pure projection over facts a caller already holds: the routed Spawn
//! facts, the routed swarm health facts with their maintained
//! `(node, created_at)` register, optionally the Message facts, and the
//! node the caller itself runs as.
//!
//! Two names for a host exist and nothing stored binds them:
//!
//! - Spawn names a host by its placement name, a retained Ed25519 key
//!   ([`super::HostKey`]); declarations and the runs a node parents carry it.
//! - Swarm health names an observer by its endpoint: a legacy key, or on a
//!   switched node the handle of its typed key.
//!
//! On a switched node the two differ (goal 7df30368). This view binds an
//! observer to a placement name only on evidence, and says which:
//!
//! - the caller's own node, whose key gives both ([`LocalNode`]);
//! - a legacy observer, whose endpoint is its placement name;
//! - a keyed observer whose anchor carries the placement name its own
//!   reporter recorded (`spawn::host`), a reported association that grants
//!   nothing.
//!
//! Every other observer is listed by its endpoint, unbound, never matched by
//! guess, and so is one that reports several placement names.
//!
//! A zooid's liveness is its news path's latest record in swarm health: a
//! beat or accepted delivery (heard), a deferred delivery (degraded), an exit,
//! or nothing for longer than Orient's silence threshold (silent). An open run
//! (no end record) is a different fact: old runs that never recorded an end
//! stay open for ever, so an open run alone never reads as running. A resident
//! persona outlives its runs, so a record older than the open run's start is
//! an earlier run's, and never makes the open one look heard.
//!
//! Only zooids this workspace's Spawn names are shown, and of swarm health
//! only report times and news-path records: a report's conditions name
//! collections, possibly of other workspaces, and are never read here.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::time::Duration;

use hifitime::Epoch;
use triblespace::core::collection::lww_register::LwwQuery;
use triblespace::core::metadata;
use triblespace::core::repo::BlobStoreGet;
use triblespace::prelude::*;

use super::declaration::Place;
use super::operations::{spawns_in, RunView, SpawnView};
use super::{HostKey, IntervalValue, TextHandle};
use crate::schemas::orient::{
    KIND_NEWS_PATH_BEAT, KIND_NEWS_PATH_DELIVERED, KIND_NEWS_PATH_EXIT, KIND_NEWS_PATH_RETRY,
};
use crate::schemas::spawn::spawn as spawn_attrs;
use crate::schemas::swarm_health::{self as health, attrs as health_attrs};
use crate::schemas::HealthEndpoint;
use crate::storage::FactArchive;
use anybytes::View;

/// A news path whose latest beat or acceptance is older than this reads as
/// silent: Orient's own threshold (`NEWS_PATH_MAX_AGE`), so this view and
/// Orient's news agree on what silence is.
pub const NEWS_PATH_SILENT_AFTER: Duration = Duration::from_secs(20 * 60);

/// The node the caller runs as, by both of its names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LocalNode {
    /// Its placement name; `None` on a typed-only node, which has none.
    pub place: Option<HostKey>,
    /// The endpoint its health reports carry.
    pub endpoint: HealthEndpoint,
}

/// How a zooid's run lives, from its recorded provider and unit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Residence {
    /// A provider harness (claude, codex, agy, mistral) the node starts and
    /// feeds.
    Hosted(String),
    /// A model the node runs itself (provider `local`), such as a Drive
    /// resident.
    Embedded,
    /// No provider recorded, or one this build does not know.
    Unknown(String),
}

/// A news path's latest record, as Orient reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Liveness {
    /// A beat or an accepted delivery within the silence threshold.
    Heard { at: Epoch, accepted: bool },
    /// A deferred delivery is the latest record.
    Degraded { at: Epoch },
    /// The latest beat or acceptance is older than the threshold.
    Silent { since: Epoch },
    /// The latest record is an exit of the path.
    Exited { at: Epoch },
    /// The latest record is older than the open run's start: it speaks of an
    /// earlier run, and nothing is heard of this one.
    Earlier { at: Epoch },
    /// No news-path record names this persona here.
    NoRecord,
    /// Something here cannot be read, or the record is in the future.
    Unknown(String),
}

impl Liveness {
    /// When the persona was last heard of, if a record says.
    pub fn at(&self) -> Option<Epoch> {
        match self {
            Self::Heard { at, .. } | Self::Degraded { at } | Self::Exited { at } => Some(*at),
            Self::Silent { since } => Some(*since),
            Self::Earlier { .. } | Self::NoRecord | Self::Unknown(_) => None,
        }
    }
}

/// Where a zooid's evidence places it on its peer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// Its newest run has no end, and this host's node parents it (or, when
    /// the run records no host, this is the host it declares).
    OpenRun,
    /// It declares this host now, and its newest run has ended.
    DeclaredNoOpenRun,
    /// A run here has no end, but it is not the zooid's newest run, or the
    /// zooid rests now: an unended record of older history, not a live run.
    /// No liveness is read for it, since its persona's news may be a newer
    /// run's.
    UnendedHistory,
}

/// One zooid on one peer.
#[derive(Clone, Debug)]
pub struct PeerZooid {
    pub name: String,
    pub persona: Option<Id>,
    /// The run this line is about, when one is.
    pub run: Option<Id>,
    pub started: Option<IntervalValue>,
    pub standing: Standing,
    pub residence: Residence,
    pub liveness: Liveness,
    /// Its newest outgoing message, when Message is readable.
    pub last_message: Option<IntervalValue>,
    /// When the open run is on another host than the one it declares, that
    /// declared host's label or key.
    pub declared_elsewhere: Option<String>,
    /// The open run records no host: it is listed under the host it
    /// declares, which is not evidence of where it runs.
    pub host_unrecorded: bool,
}

/// What binds an observer to a placement name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Binding {
    /// The caller's own node: its key gives both names.
    OwnNode,
    /// A legacy observer: its endpoint is its placement name.
    LegacyKey,
    /// The observer's own reporter recorded this placement name beside it.
    Reported,
}

/// One swarm health observer and its newest report.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Observer {
    pub endpoint: HealthEndpoint,
    pub reported: Epoch,
    /// Whether the report is within the reader's maximum age.
    pub fresh: bool,
    /// Every placement name its reporter recorded beside it, sorted.
    pub reported_places: Vec<HostKey>,
}

/// One host as Spawn names it.
#[derive(Clone, Debug)]
pub struct Peer {
    pub host: HostKey,
    /// Every label any declaration gave this host, sorted.
    pub labels: Vec<String>,
    /// The caller's own host.
    pub this_host: bool,
    /// The health observers bound to it, each with what binds it, newest
    /// report first. Empty when none is known to be this host's.
    pub observers: Vec<(Observer, Binding)>,
    pub zooids: Vec<PeerZooid>,
}

impl Peer {
    /// The newest news-path record of a zooid whose current run this host's
    /// node is recorded to parent, with that zooid. A zooid only declared
    /// here, or whose run records no host, is no evidence from this host.
    pub fn last_heard(&self) -> Option<(Epoch, &str)> {
        self.zooids
            .iter()
            .filter(|zooid| zooid.standing == Standing::OpenRun && !zooid.host_unrecorded)
            .filter_map(|zooid| Some((zooid.liveness.at()?, zooid.name.as_str())))
            .max_by_key(|(at, _)| *at)
    }

    /// Its label, or its key's first twelve hex digits.
    pub fn name(&self) -> String {
        match self.labels.as_slice() {
            [] => format!("host {}", &super::host_text(self.host)[..12]),
            labels => labels.join(" / "),
        }
    }
}

/// The colony peer by peer.
#[derive(Clone, Debug)]
pub struct PeersView {
    pub observed_at: Epoch,
    pub local: Option<LocalNode>,
    pub peers: Vec<Peer>,
    /// Zooids placed on any host, or whose place cannot be read as one.
    pub unplaced: Vec<PeerZooid>,
    /// Health observers not bound to a placement name, newest report first.
    pub observers: Vec<Observer>,
    /// What could not be read, in words.
    pub unreadable: Vec<String>,
}

/// The inputs [`peers_view`] reads; each can be unavailable on its own.
#[derive(Clone, Copy)]
pub struct PeerRoles<'a> {
    pub spawn: Result<&'a FactArchive, &'a str>,
    /// Swarm health facts and their `(node, created_at)` register.
    pub health: Result<(&'a FactArchive, &'a LwwQuery), &'a str>,
    pub message: Result<&'a FactArchive, &'a str>,
}

fn start(value: Option<IntervalValue>) -> Option<Epoch> {
    value
        .and_then(|value| value.try_from_inline::<(Epoch, Epoch)>().ok())
        .map(|(from, _)| from)
}

fn residence(run: &RunView) -> Residence {
    match run.provider.as_slice() {
        [provider] => match provider.as_str() {
            "local" => Residence::Embedded,
            "claude" | "codex" | "agy" | "mistral" => Residence::Hosted(provider.clone()),
            other => Residence::Unknown(format!("provider {other}")),
        },
        [] => Residence::Unknown("no provider recorded".to_owned()),
        several => Residence::Unknown(format!("providers {}", several.join(", "))),
    }
}

/// The latest news-path record of `persona`, read as Orient reads it.
/// `since` is the open run's start: an older record is an earlier run's.
fn liveness(
    health: &FactArchive,
    latest: &LwwQuery,
    persona: Id,
    since: Option<Epoch>,
    now: Epoch,
) -> Liveness {
    let Some(record) = latest.winner(persona) else {
        return if latest.contains(persona) {
            Liveness::Unknown("its latest health records are concurrent".to_owned())
        } else {
            Liveness::NoRecord
        };
    };
    let tagged = |kind: Id| exists!(pattern!(health, [{ record @ metadata::tag: &kind }]));
    let Some(at) = find!(
        at: (Epoch, Epoch),
        pattern!(health, [{ record @ metadata::created_at: ?at }])
    )
    .map(|at| at.1)
    .max() else {
        return Liveness::Unknown("its latest health record has no time here".to_owned());
    };
    if now < at {
        return Liveness::Unknown("its latest news-path record is in the future".to_owned());
    }
    if since.is_some_and(|since| at < since) {
        return Liveness::Earlier { at };
    }
    let silent_after =
        hifitime::Duration::from_total_nanoseconds(NEWS_PATH_SILENT_AFTER.as_nanos() as i128);
    if tagged(KIND_NEWS_PATH_EXIT) {
        Liveness::Exited { at }
    } else if tagged(KIND_NEWS_PATH_RETRY) {
        // A deferral turns into silence once its next try is overdue by the
        // threshold, as Orient reads it.
        let next = find!(
            next: (Epoch, Epoch),
            pattern!(health, [{ record @ metadata::expires_at: ?next }])
        )
        .map(|next| next.1)
        .max();
        match next {
            Some(next) if now >= next + silent_after => Liveness::Silent { since: at },
            _ => Liveness::Degraded { at },
        }
    } else if tagged(KIND_NEWS_PATH_BEAT) || tagged(KIND_NEWS_PATH_DELIVERED) {
        if now >= at + silent_after {
            Liveness::Silent { since: at }
        } else {
            Liveness::Heard {
                at,
                accepted: tagged(KIND_NEWS_PATH_DELIVERED),
            }
        }
    } else {
        // The register is shared with observer reports; a persona's winner
        // that is none of the four kinds is nothing this view can read.
        Liveness::Unknown("its latest health record is not a news-path record".to_owned())
    }
}

/// Every swarm health observer's newest report.
fn observers(
    health: &FactArchive,
    latest: &LwwQuery,
    now: Epoch,
    max_age: Duration,
) -> BTreeMap<HealthEndpoint, Observer> {
    let max_age = hifitime::Duration::from_total_nanoseconds(max_age.as_nanos() as i128);
    let legacy = find!(
        (report: Id, endpoint: HostKey, created: (Epoch, Epoch)),
        and!(latest.has(report), pattern!(health, [
            { ?report @ metadata::tag: &health::KIND_REPORT, health_attrs::node: _?node,
              metadata::created_at: ?created },
            { _?node @ health_attrs::endpoint: ?endpoint },
        ]))
    )
    .map(|(_, endpoint, created)| (HealthEndpoint::Legacy(endpoint), created.1));
    let keyed = find!(
        (report: Id, endpoint: triblespace::core::capability::keyed::Principal,
         created: (Epoch, Epoch)),
        and!(latest.has(report), pattern!(health, [
            { ?report @ metadata::tag: &health::KIND_REPORT, health_attrs::node: _?node,
              metadata::created_at: ?created },
            { _?node @ health_attrs::endpoint_key: ?endpoint },
        ]))
    )
    .map(|(_, endpoint, created)| (HealthEndpoint::Keyed(endpoint), created.1));
    let mut places: BTreeMap<HealthEndpoint, BTreeSet<HostKey>> = BTreeMap::new();
    for (endpoint, place) in find!(
        (endpoint: triblespace::core::capability::keyed::Principal, place: HostKey),
        pattern!(health, [{ _?node @
            health_attrs::endpoint_key: ?endpoint,
            spawn_attrs::host: ?place,
        }])
    ) {
        places
            .entry(HealthEndpoint::Keyed(endpoint))
            .or_default()
            .insert(place);
    }
    let mut by_endpoint: BTreeMap<HealthEndpoint, Observer> = BTreeMap::new();
    for (endpoint, reported) in legacy.chain(keyed) {
        let fresh = reported <= now && now < reported + max_age;
        let observer = Observer {
            endpoint,
            reported,
            fresh,
            reported_places: places
                .get(&endpoint)
                .map(|places| places.iter().copied().collect())
                .unwrap_or_default(),
        };
        match by_endpoint.get(&endpoint) {
            Some(seen) if seen.reported >= reported => {}
            _ => {
                by_endpoint.insert(endpoint, observer);
            }
        }
    }
    by_endpoint
}

/// Every label a declaration gave each host. Only declarations: a label on a
/// past host request is history and names nothing here.
fn host_labels<R: BlobStoreGet + ?Sized>(
    spawn: &FactArchive,
    reader: &R,
) -> BTreeMap<HostKey, BTreeSet<String>> {
    let mut labels: BTreeMap<HostKey, BTreeSet<String>> = BTreeMap::new();
    for (host, label) in find!(
        (host: HostKey, label: TextHandle),
        pattern!(spawn, [{ _?declaration @
            metadata::tag: &crate::schemas::spawn::KIND_DECLARATION,
            spawn_attrs::host: ?host,
            spawn_attrs::host_label: ?label,
        }])
    ) {
        if let Ok(text) = reader.get::<View<str>, _>(label) {
            let text = text.as_ref().trim();
            if !text.is_empty() {
                labels.entry(host).or_default().insert(text.to_owned());
            }
        }
    }
    labels
}

/// The colony peer by peer: see the module documentation. `max_age` is the
/// reader's maximum age for an observer's report.
pub fn peers_view<R: BlobStoreGet + ?Sized>(
    roles: PeerRoles<'_>,
    reader: &R,
    now: Epoch,
    local: Option<LocalNode>,
    max_age: Duration,
) -> PeersView {
    let mut unreadable = Vec::new();
    if let Err(why) = roles.spawn {
        unreadable.push(format!("Spawn: {why}"));
    }
    if let Err(why) = roles.health {
        unreadable.push(format!(
            "Swarm health: {why}; liveness and observers are unknown"
        ));
    }
    let spawns: Vec<SpawnView> = match roles.spawn {
        Ok(facts) => spawns_in(facts, reader).unwrap_or_else(|error| {
            unreadable.push(format!("Spawn runs: {error:#}"));
            Vec::new()
        }),
        Err(_) => Vec::new(),
    };
    let labels = match roles.spawn {
        Ok(facts) => host_labels(facts, reader),
        Err(_) => BTreeMap::new(),
    };
    let mut observed = match roles.health {
        Ok((facts, latest)) => observers(facts, latest, now, max_age),
        Err(_) => BTreeMap::new(),
    };
    let live = |persona: Option<Id>, since: Option<Epoch>| -> Liveness {
        match (roles.health, persona) {
            (Ok((facts, latest)), Some(persona)) => liveness(facts, latest, persona, since, now),
            (Err(why), _) => Liveness::Unknown(format!("swarm health {why}")),
            (Ok(_), None) => Liveness::Unknown("no persona recorded for its run".to_owned()),
        }
    };
    let spoke = |persona: Option<Id>| -> Option<IntervalValue> {
        let messages = roles.message.ok()?;
        let persona = persona?;
        crate::message::operations::outbox(messages, &[persona])
            .iter()
            .map(|envelope| envelope.4)
            .max_by_key(|at| start(Some(*at)))
    };
    let host_name = |host: HostKey| -> String {
        match labels.get(&host) {
            Some(names) if !names.is_empty() => {
                names.iter().cloned().collect::<Vec<_>>().join(" / ")
            }
            _ => format!("host {}", &super::host_text(host)[..12]),
        }
    };

    let mut by_host: BTreeMap<HostKey, Vec<PeerZooid>> = BTreeMap::new();
    let mut unplaced = Vec::new();
    for view in &spawns {
        // Its newest run is its current one, and only while it has no end.
        // Any other run with no end is older history, whatever its news.
        let newest = view.runs.iter().max_by_key(|run| start(run.started));
        let current = newest.filter(|run| !run.ended());
        let persona = newest.and_then(|run| run.persona.first().copied());
        // Its one place now, when its declarations say one.
        let place = match view.declared.heads.as_slice() {
            [head] => head.single_place().ok(),
            _ => None,
        };
        let line = |run: Option<&RunView>, standing: Standing| {
            let who = run.and_then(|run| run.persona.first().copied()).or(persona);
            let liveness = match standing {
                Standing::UnendedHistory => Liveness::Unknown(
                    "not read for an older run: its persona's news may be a newer run's".to_owned(),
                ),
                // No run is open, so any news is an ended run's, possibly on
                // another host.
                Standing::DeclaredNoOpenRun => Liveness::Unknown(
                    "not read without an open run: its news would be an ended run's".to_owned(),
                ),
                // Only what was heard since its newest run started counts.
                _ => live(who, newest.and_then(|run| start(run.started))),
            };
            PeerZooid {
                name: view.name.clone(),
                persona: who,
                run: run.map(|run| run.id),
                started: run.and_then(|run| run.started),
                standing,
                residence: run
                    .or(newest)
                    .map(residence)
                    .unwrap_or_else(|| Residence::Unknown("no run recorded".to_owned())),
                liveness,
                last_message: spoke(who),
                declared_elsewhere: None,
                host_unrecorded: false,
            }
        };
        for run in view.runs.iter().filter(|run| !run.ended()) {
            if current.is_some_and(|current| current.id == run.id) {
                continue;
            }
            if let [host] = run.parent_host.as_slice() {
                by_host
                    .entry(*host)
                    .or_default()
                    .push(line(Some(run), Standing::UnendedHistory));
            }
        }
        let declared = match place {
            Some(Place::Host(declared)) => Some(declared),
            Some(Place::AnyHost) => None,
            Some(Place::Rest) | None => {
                // At rest, or no one place: its newest run, unended, is
                // history too; with several declarations, say so.
                match current {
                    Some(run) => {
                        if let [host] = run.parent_host.as_slice() {
                            by_host
                                .entry(*host)
                                .or_default()
                                .push(line(Some(run), Standing::UnendedHistory));
                        }
                    }
                    None if place.is_none() && !view.declared.heads.is_empty() => {
                        let mut zooid = line(None, Standing::DeclaredNoOpenRun);
                        zooid.liveness = Liveness::Unknown(format!(
                            "its {} declarations name no single place",
                            view.declared.heads.len()
                        ));
                        unplaced.push(zooid);
                    }
                    None => {}
                }
                continue;
            }
        };
        match current {
            Some(run) => match (run.parent_host.as_slice(), declared) {
                ([host], _) => {
                    let mut zooid = line(Some(run), Standing::OpenRun);
                    if declared.is_some_and(|declared| declared != *host) {
                        zooid.declared_elsewhere = declared.map(host_name);
                    }
                    by_host.entry(*host).or_default().push(zooid);
                }
                ([], Some(declared)) => {
                    let mut zooid = line(Some(run), Standing::OpenRun);
                    zooid.host_unrecorded = true;
                    by_host.entry(declared).or_default().push(zooid);
                }
                (hosts, _) => {
                    let mut zooid = line(Some(run), Standing::OpenRun);
                    zooid.host_unrecorded = hosts.is_empty();
                    if hosts.len() > 1 {
                        zooid.liveness =
                            Liveness::Unknown(format!("its run names {} hosts", hosts.len()));
                    }
                    unplaced.push(zooid);
                }
            },
            None => match declared {
                Some(declared) => by_host
                    .entry(declared)
                    .or_default()
                    .push(line(newest, Standing::DeclaredNoOpenRun)),
                None => unplaced.push(line(newest, Standing::DeclaredNoOpenRun)),
            },
        }
    }

    // Bind observers to placement names on evidence only; the rest stay
    // listed by endpoint.
    let local_place = local.and_then(|local| local.place);
    let mut bound: BTreeMap<HostKey, Vec<(Observer, Binding)>> = BTreeMap::new();
    if let (Some(local), Some(place)) = (local, local_place) {
        if let Some(observer) = observed.remove(&local.endpoint) {
            bound
                .entry(place)
                .or_default()
                .push((observer, Binding::OwnNode));
        }
    }
    let endpoints: Vec<HealthEndpoint> = observed.keys().copied().collect();
    for endpoint in endpoints {
        let binding = match (&endpoint, observed[&endpoint].reported_places.as_slice()) {
            (HealthEndpoint::Legacy(key), _) => Some((*key, Binding::LegacyKey)),
            (HealthEndpoint::Keyed(_), [place]) => Some((*place, Binding::Reported)),
            _ => None,
        };
        if let Some((place, binding)) = binding {
            let observer = observed.remove(&endpoint).expect("listed above");
            bound.entry(place).or_default().push((observer, binding));
        }
    }
    for place in local_place.iter().chain(bound.keys()) {
        by_host.entry(*place).or_default();
    }
    let mut peers: Vec<Peer> = by_host
        .into_iter()
        .map(|(host, mut zooids)| {
            zooids.sort_by(|a, b| {
                (&a.standing, std::cmp::Reverse(a.liveness.at()), &a.name).cmp(&(
                    &b.standing,
                    std::cmp::Reverse(b.liveness.at()),
                    &b.name,
                ))
            });
            let this_host = Some(host) == local_place;
            Peer {
                host,
                labels: labels
                    .get(&host)
                    .map(|labels| labels.iter().cloned().collect())
                    .unwrap_or_default(),
                this_host,
                observers: {
                    let mut observers = bound.remove(&host).unwrap_or_default();
                    observers.sort_by_key(|(observer, _)| std::cmp::Reverse(observer.reported));
                    observers
                },
                zooids,
            }
        })
        .collect();
    peers.sort_by(|a, b| (!a.this_host, a.name()).cmp(&(!b.this_host, b.name())));
    let mut observers: Vec<Observer> = observed.into_values().collect();
    observers.sort_by_key(|observer| std::cmp::Reverse(observer.reported));
    PeersView {
        observed_at: now,
        local,
        peers,
        unplaced,
        observers,
        unreadable,
    }
}

impl PartialOrd for Standing {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Standing {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        let rank = |standing: &Standing| match standing {
            Standing::OpenRun => 0,
            Standing::DeclaredNoOpenRun => 1,
            Standing::UnendedHistory => 2,
        };
        rank(self).cmp(&rank(other))
    }
}

/// An age in words, from `then` to `now`.
pub fn age(now: Epoch, then: Epoch) -> String {
    if then > now {
        return "in the future".to_owned();
    }
    let seconds = (now - then).to_seconds().max(0.0) as u64;
    match seconds {
        0..60 => format!("{seconds} s ago"),
        60..3600 => format!("{} min ago", seconds / 60),
        3600..172_800 => format!("{} h ago", seconds / 3600),
        _ => format!("{} days ago", seconds / 86_400),
    }
}

/// A zooid's liveness in words.
pub fn liveness_text(liveness: &Liveness, now: Epoch) -> String {
    match liveness {
        Liveness::Heard { at, accepted: true } => {
            format!("heard {}: news path accepted a delivery", age(now, *at))
        }
        Liveness::Heard { at, accepted: false } => {
            format!("heard {}: news path beat", age(now, *at))
        }
        Liveness::Degraded { at } => {
            format!("degraded: a delivery to it was deferred {}", age(now, *at))
        }
        Liveness::Silent { since } => format!("silent: news path last beat {}", age(now, *since)),
        Liveness::Exited { at } => format!("news path exited {}", age(now, *at)),
        Liveness::Earlier { at } => format!(
            "nothing heard since this run started: the latest news-path record ({}) is an earlier run's",
            age(now, *at)
        ),
        Liveness::NoRecord => "no news-path record here: liveness unknown".to_owned(),
        Liveness::Unknown(why) => format!("liveness unknown: {why}"),
    }
}

/// How it lives, in words.
pub fn residence_text(residence: &Residence) -> String {
    match residence {
        Residence::Hosted(provider) => format!("hosted ({provider})"),
        Residence::Embedded => "embedded (local model)".to_owned(),
        Residence::Unknown(why) => format!("residence unknown: {why}"),
    }
}

/// Where it stands on its peer, in words.
pub fn standing_text(standing: &Standing) -> &'static str {
    match standing {
        Standing::OpenRun => "open run",
        Standing::DeclaredNoOpenRun => "declared here, no open run",
        Standing::UnendedHistory => "unended older run, not its current one",
    }
}

/// What binds an observer to its peer, in words.
pub fn binding_text(binding: Binding) -> &'static str {
    match binding {
        Binding::OwnNode => "this node's own key",
        Binding::LegacyKey => "its legacy key is this placement name",
        Binding::Reported => "its reporter recorded this placement name",
    }
}

/// How the time beside a line reads: an open run's start is when it began
/// running; without one, it is only when its last run started.
pub fn started_word(standing: &Standing) -> &'static str {
    match standing {
        Standing::OpenRun | Standing::UnendedHistory => "since",
        Standing::DeclaredNoOpenRun => "last run started",
    }
}

/// An observer's report in words.
pub fn observer_text(observer: &Observer, now: Epoch) -> String {
    format!(
        "node {}: report {}, {}",
        observer.endpoint.short_label(),
        age(now, observer.reported),
        if observer.reported > now {
            "unknown (report in the future)"
        } else if observer.fresh {
            "fresh"
        } else {
            "stale: current health unknown"
        }
    )
}

fn zooid_text(out: &mut String, zooid: &PeerZooid, now: Epoch) {
    let mut line = format!(
        "  {}  {}  {}",
        zooid.name,
        residence_text(&zooid.residence),
        standing_text(&zooid.standing)
    );
    if let Some(started) = zooid.started {
        write!(
            line,
            " {} {}",
            started_word(&zooid.standing),
            crate::care::format_time(started)
        )
        .unwrap();
    }
    write!(line, "  {}", liveness_text(&zooid.liveness, now)).unwrap();
    if let Some(at) = zooid.last_message {
        write!(line, "  last message {}", crate::care::format_time(at)).unwrap();
    }
    if let Some(declared) = &zooid.declared_elsewhere {
        write!(line, "  (declares {declared})").unwrap();
    }
    if zooid.host_unrecorded {
        write!(line, "  (its run records no host)").unwrap();
    }
    writeln!(out, "{line}").unwrap();
}

/// The peer view as text.
pub fn render_peers(view: &PeersView) -> String {
    let now = view.observed_at;
    let mut out = String::new();
    for why in &view.unreadable {
        writeln!(out, "unreadable: {why}").unwrap();
    }
    for peer in &view.peers {
        let this = if peer.this_host { " (this host)" } else { "" };
        writeln!(
            out,
            "\n{}{this}  placement {}",
            peer.name(),
            &super::host_text(peer.host)[..12]
        )
        .unwrap();
        for (observer, binding) in &peer.observers {
            writeln!(
                out,
                "  {} ({})",
                observer_text(observer, now),
                binding_text(*binding)
            )
            .unwrap();
        }
        if peer.observers.is_empty() {
            writeln!(
                out,
                "  node health unknown here: no health observer is known to be this host's"
            )
            .unwrap();
        }
        match peer.last_heard() {
            Some((at, name)) => writeln!(
                out,
                "  last heard {} (news path of {name})",
                age(now, at)
            )
            .unwrap(),
            None => writeln!(
                out,
                "  last heard: unknown (no news-path record of a run its node is recorded to parent)"
            )
                .unwrap(),
        }
        if peer.zooids.is_empty() {
            writeln!(out, "  no zooid is declared or open here").unwrap();
        }
        for zooid in &peer.zooids {
            zooid_text(&mut out, zooid, now);
        }
    }
    if !view.unplaced.is_empty() {
        writeln!(out, "\nany host, or no single place:").unwrap();
        for zooid in &view.unplaced {
            zooid_text(&mut out, zooid, now);
        }
    }
    if !view.observers.is_empty() {
        writeln!(out, "\nhealth observers not bound to a placement name:").unwrap();
        for observer in &view.observers {
            let several = if observer.reported_places.len() > 1 {
                format!(
                    " (its reporter recorded {} placement names)",
                    observer.reported_places.len()
                )
            } else {
                String::new()
            };
            writeln!(out, "  {}{several}", observer_text(observer, now)).unwrap();
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schemas::spawn::spawn as attrs;
    use crate::spawn::declaration::{declaration_fragment, DeclarationFacts};
    use crate::spawn::{run_fragment, settlement_fragment, spawn_fragment, Exit, RunFacts};
    use triblespace::core::blob::encodings::succinctarchive::{
        OrderedUniverse, SuccinctArchive, UnionArchive,
    };
    use triblespace::core::blob::MemoryBlobStore;
    use triblespace::core::collection::lww_register::{derive_element, LwwIndex};
    use triblespace::core::id::ExclusiveId;
    use triblespace::core::repo::SnapshotSource;

    const BASE: f64 = 1_800_000_000.0;

    fn epoch(seconds: i64) -> Epoch {
        Epoch::from_unix_seconds(BASE + seconds as f64)
    }

    fn at(seconds: i64) -> IntervalValue {
        crate::clock::point(epoch(seconds)).unwrap()
    }

    fn archive(facts: &TribleSet) -> FactArchive {
        UnionArchive::new(vec![SuccinctArchive::<OrderedUniverse>::from(facts)])
    }

    fn key(byte: u8) -> HostKey {
        Inline::new([byte; 32])
    }

    fn keyed(byte: u8) -> HealthEndpoint {
        HealthEndpoint::Keyed(Inline::new([byte; 32]))
    }

    /// Spawn and swarm health facts plus one blob store.
    #[derive(Default)]
    struct Fixture {
        spawn: TribleSet,
        health: TribleSet,
        blobs: MemoryBlobStore,
    }

    struct Zooid<'a> {
        brief: &'a str,
        place: Place,
        label: Option<&'a str>,
        /// Start, provider, unit, the host whose node parents it, end.
        runs: Vec<(i64, &'a str, &'a str, Option<HostKey>, Option<i64>)>,
    }

    impl Fixture {
        fn add_spawn(&mut self, fragment: Fragment) {
            let (facts, more) = fragment.into_facts_and_blobs();
            self.spawn += facts;
            self.blobs.union(more);
        }

        fn add_health(&mut self, fragment: Fragment) {
            let (facts, more) = fragment.into_facts_and_blobs();
            self.health += facts;
            self.blobs.union(more);
        }

        /// A zooid with one declaration and its runs; returns its name and
        /// persona.
        fn zooid(&mut self, zooid: Zooid<'_>) -> (String, Id) {
            let (fragment, spawn, _, name) = spawn_fragment(zooid.brief).unwrap();
            self.add_spawn(fragment);
            let (declared, _) = declaration_fragment(&DeclarationFacts {
                zooid: spawn,
                place: zooid.place,
                model_spec: None,
                follows: vec![],
                launch: Default::default(),
                cover: Default::default(),
                author: None,
                declared_at: Some(at(-7200)),
                host_label: zooid.label.map(str::to_owned),
                model_label: None,
                reason: None,
                despawn: false,
                report: None,
            });
            self.add_spawn(declared);
            let persona = *rngid();
            for (started, provider, unit, host, ended) in zooid.runs {
                let (fragment, run) = run_fragment(&RunFacts {
                    spawn,
                    previous_context: None,
                    started_at: at(started),
                    persona,
                    spawner: persona,
                    unit: unit.to_owned(),
                    workdir: "/fixture".into(),
                    effort: "high".into(),
                    prompt: zooid.brief.into(),
                    wake: None,
                    provider: provider.into(),
                    provider_reason: "fixture".into(),
                    account: None,
                    model: None,
                    model_unset: None,
                    untinted: None,
                    resumes: None,
                    cover: None,
                    resident: true,
                });
                self.add_spawn(fragment);
                if let Some(host) = host {
                    self.add_spawn(
                        entity! { ExclusiveId::force_ref(&run) @
                            metadata::tag: crate::schemas::spawn::TAG_PARENT_OWNED_RUN,
                            attrs::host: host,
                        }
                        .into(),
                    );
                }
                if let Some(ended) = ended {
                    let (fragment, _) = settlement_fragment(
                        run,
                        at(ended),
                        &Exit {
                            code: Some(0),
                            ..Default::default()
                        },
                        None,
                        None,
                        &Default::default(),
                    );
                    self.add_spawn(fragment);
                }
            }
            (name, persona)
        }

        /// One news-path record of `persona` of `kind`, at `seconds`.
        fn news(&mut self, persona: Id, kind: Id, seconds: i64) {
            let session = *rngid();
            self.add_health(
                entity! { _ @
                    metadata::tag: &kind,
                    health_attrs::node: &persona,
                    health_attrs::session: &session,
                    metadata::created_at: at(seconds),
                }
                .into(),
            );
        }

        /// One report of a keyed observer at `seconds`, and the placement
        /// name its reporter recorded, if any.
        fn report(&mut self, endpoint: u8, seconds: i64, place: Option<HostKey>) {
            let node = entity! { _ @
                health_attrs::endpoint_key: Inline::<_>::new([endpoint; 32]),
            };
            let anchor = node.root().unwrap();
            self.add_health(node);
            if let Some(place) = place {
                self.add_health(
                    entity! { ExclusiveId::force_ref(&anchor) @ attrs::host: place }.into(),
                );
            }
            let session = *rngid();
            self.add_health(
                entity! { _ @
                    metadata::tag: &health::KIND_REPORT,
                    health_attrs::node: &anchor,
                    health_attrs::session: &session,
                    metadata::created_at: at(seconds),
                }
                .into(),
            );
        }

        fn latest(&self) -> LwwQuery {
            let element = derive_element(
                &self.health.clone().to_blob(),
                health_attrs::node.id(),
                metadata::created_at.id(),
            )
            .unwrap();
            LwwIndex::decode(&element).unwrap().query().unwrap()
        }

        fn view(&mut self, health: bool, spawn: bool, local: Option<LocalNode>) -> PeersView {
            let spawn_facts = archive(&self.spawn);
            let health_facts = archive(&self.health);
            let latest = self.latest();
            let reader = self.blobs.snapshot().unwrap();
            let roles = PeerRoles {
                spawn: if spawn {
                    Ok(&spawn_facts)
                } else {
                    Err("withheld")
                },
                health: if health {
                    Ok((&health_facts, &latest))
                } else {
                    Err("withheld")
                },
                message: Err("withheld"),
            };
            peers_view(roles, &reader, epoch(0), local, Duration::from_secs(180))
        }
    }

    struct Colony {
        fixture: Fixture,
        local: LocalNode,
        names: BTreeMap<&'static str, String>,
    }

    const SKY: u8 = 0x15;
    const STARS: u8 = 0x96;

    /// Two hosts, a mixed set of zooids and three health observers, at
    /// time 0.
    fn colony() -> Colony {
        let mut fixture = Fixture::default();
        let mut names = BTreeMap::new();
        // Sky: a hosted zooid heard two minutes ago, after its run started.
        let (name, persona) = fixture.zooid(Zooid {
            brief: "heard on sky",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(-3600, "claude", "spawn-a.scope", Some(key(SKY)), None)],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -120);
        names.insert("heard", name);
        // Sky: declared, its only run ended; no open run.
        let (name, persona) = fixture.zooid(Zooid {
            brief: "declared on sky, ended",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(-9000, "codex", "spawn-d.scope", Some(key(SKY)), Some(-8000))],
        });
        fixture.news(persona, KIND_NEWS_PATH_DELIVERED, -8100);
        names.insert("ended", name);
        // Sky: at rest now, with an old run that never recorded an end and a
        // fresh-looking news path. History, not a live run, and never the
        // peer's last heard.
        let (name, persona) = fixture.zooid(Zooid {
            brief: "resting with an unended run",
            place: Place::Rest,
            label: None,
            runs: vec![(-90_000, "claude", "spawn-e.scope", Some(key(SKY)), None)],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -10);
        names.insert("history", name);
        // Stars: an embedded resident whose path accepted a delivery 30 min
        // ago: silent past Orient's threshold.
        let (name, persona) = fixture.zooid(Zooid {
            brief: "embedded on stars",
            place: Place::Host(key(STARS)),
            label: None,
            runs: vec![(-7200, "local", "", Some(key(STARS)), None)],
        });
        fixture.news(persona, KIND_NEWS_PATH_DELIVERED, -1800);
        names.insert("silent", name);
        // Stars: a resident whose new run started ten minutes ago; its
        // persona's latest beat is an hour old, from the run before.
        let (name, persona) = fixture.zooid(Zooid {
            brief: "restarted on stars",
            place: Place::Host(key(STARS)),
            label: Some("stars"),
            runs: vec![
                (-7200, "agy", "spawn-c.scope", Some(key(STARS)), Some(-3000)),
                (-600, "agy", "spawn-c.scope", Some(key(STARS)), None),
            ],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -3600);
        names.insert("earlier", name);
        // Health: this node fresh, Stars' observer stale with its reported
        // placement name, and a third observer nobody can place.
        fixture.report(0xA1, -45, None);
        fixture.report(0xB2, -600, Some(key(STARS)));
        fixture.report(0xC3, -20, None);
        Colony {
            fixture,
            local: LocalNode {
                place: Some(key(SKY)),
                endpoint: keyed(0xA1),
            },
            names,
        }
    }

    fn zooid<'a>(peer: &'a Peer, name: &str) -> &'a PeerZooid {
        peer.zooids
            .iter()
            .find(|zooid| zooid.name == name)
            .unwrap_or_else(|| panic!("{name} not on {}", peer.name()))
    }

    #[test]
    fn mixed_peers_group_zooids_by_host_and_read_liveness_honestly() {
        let mut colony = colony();
        let view = colony.fixture.view(true, true, Some(colony.local));
        assert!(view.unreadable.is_empty(), "{:?}", view.unreadable);
        assert_eq!(view.peers.len(), 2);
        let (sky, stars) = (&view.peers[0], &view.peers[1]);
        assert!(sky.this_host, "this host comes first");
        assert_eq!(sky.labels, ["sky"]);
        assert!(!stars.this_host);
        assert_eq!(stars.labels, ["stars"]);

        let heard = zooid(sky, &colony.names["heard"]);
        assert_eq!(heard.standing, Standing::OpenRun);
        assert_eq!(heard.residence, Residence::Hosted("claude".into()));
        assert_eq!(
            heard.liveness,
            Liveness::Heard {
                at: epoch(-120),
                accepted: false
            }
        );
        let ended = zooid(sky, &colony.names["ended"]);
        assert_eq!(ended.standing, Standing::DeclaredNoOpenRun);
        let history = zooid(sky, &colony.names["history"]);
        assert_eq!(history.standing, Standing::UnendedHistory);
        // The resting zooid's fresh beat is newer than the heard one's, and
        // still is not the peer's last heard.
        assert_eq!(
            sky.last_heard(),
            Some((epoch(-120), colony.names["heard"].as_str()))
        );

        let silent = zooid(stars, &colony.names["silent"]);
        assert_eq!(silent.residence, Residence::Embedded);
        assert_eq!(silent.standing, Standing::OpenRun);
        assert_eq!(
            silent.liveness,
            Liveness::Silent {
                since: epoch(-1800)
            }
        );
        let earlier = zooid(stars, &colony.names["earlier"]);
        assert_eq!(earlier.standing, Standing::OpenRun);
        assert_eq!(earlier.started, Some(at(-600)));
        assert_eq!(earlier.liveness, Liveness::Earlier { at: epoch(-3600) });
        assert_eq!(earlier.liveness.at(), None, "an earlier run never counts");
        assert_eq!(
            stars.last_heard(),
            Some((epoch(-1800), colony.names["silent"].as_str()))
        );

        // Observers: the own node by its key, Stars by what its reporter
        // recorded, and the third left unbound.
        assert_eq!(sky.observers.len(), 1);
        assert_eq!(sky.observers[0].1, Binding::OwnNode);
        assert!(sky.observers[0].0.fresh);
        assert_eq!(stars.observers.len(), 1);
        assert_eq!(stars.observers[0].1, Binding::Reported);
        assert!(
            !stars.observers[0].0.fresh,
            "a 10 minute old report is stale"
        );
        assert_eq!(view.observers.len(), 1);
        assert_eq!(view.observers[0].endpoint, keyed(0xC3));

        let text = render_peers(&view);
        for expected in [
            "sky (this host)",
            "stars",
            "hosted (claude)",
            "embedded (local model)",
            "heard 2 min ago",
            "silent: news path last beat 30 min ago",
            "nothing heard since this run started",
            "declared here, no open run last run started",
            "unended older run, not its current one",
            "this node's own key",
            "its reporter recorded this placement name",
            "stale: current health unknown",
            "health observers not bound to a placement name",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(!text.to_lowercase().contains("idle"), "{text}");
    }

    #[test]
    fn without_the_local_node_no_observer_is_bound_by_guess() {
        let mut colony = colony();
        let view = colony.fixture.view(true, true, None);
        let sky = view
            .peers
            .iter()
            .find(|peer| peer.labels == ["sky"])
            .unwrap();
        assert!(!sky.this_host);
        assert!(sky.observers.is_empty());
        // Stars is still bound by what its own reporter recorded.
        let stars = view
            .peers
            .iter()
            .find(|peer| peer.labels == ["stars"])
            .unwrap();
        assert_eq!(stars.observers[0].1, Binding::Reported);
        assert_eq!(view.observers.len(), 2);
        assert!(render_peers(&view).contains("node health unknown here"));
    }

    #[test]
    fn missing_health_leaves_every_liveness_unknown_and_keeps_the_hosts() {
        let mut colony = colony();
        let view = colony.fixture.view(false, true, Some(colony.local));
        assert!(view
            .unreadable
            .iter()
            .any(|why| why.contains("Swarm health")));
        assert!(view.observers.is_empty());
        assert_eq!(view.peers.len(), 2);
        for peer in &view.peers {
            assert!(peer.observers.is_empty());
            assert_eq!(peer.last_heard(), None);
            for zooid in &peer.zooids {
                assert!(
                    matches!(zooid.liveness, Liveness::Unknown(_)),
                    "{}: {:?}",
                    zooid.name,
                    zooid.liveness
                );
            }
        }
        let text = render_peers(&view);
        assert!(text.contains("liveness unknown"), "{text}");
        assert!(text.contains("last heard: unknown"), "{text}");
    }

    #[test]
    fn missing_spawn_still_shows_this_host_and_the_observers() {
        let mut colony = colony();
        let view = colony.fixture.view(true, false, Some(colony.local));
        assert!(view.unreadable.iter().any(|why| why.starts_with("Spawn")));
        // No Spawn: no zooids and no labels, but this host by its own key
        // and Stars by its reported placement name.
        assert_eq!(view.peers.len(), 2);
        assert!(view.peers.iter().all(|peer| peer.zooids.is_empty()));
        assert!(view.peers[0].this_host);
        assert_eq!(view.peers[0].observers[0].1, Binding::OwnNode);
    }

    #[test]
    fn an_older_unended_run_never_borrows_a_newer_runs_news() {
        // Astra's case: run A on sky never recorded an end; the newer run B
        // ended normally on stars; a beat came during B; the zooid declares
        // stars now.
        let mut fixture = Fixture::default();
        let (name, persona) = fixture.zooid(Zooid {
            brief: "moved to stars",
            place: Place::Host(key(STARS)),
            label: Some("stars"),
            runs: vec![
                (-7200, "claude", "spawn-a.scope", Some(key(SKY)), None),
                (
                    -3600,
                    "claude",
                    "spawn-b.scope",
                    Some(key(STARS)),
                    Some(-60),
                ),
            ],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -120);
        // A second zooid with two open runs: only the newest is current.
        let (twice, persona) = fixture.zooid(Zooid {
            brief: "two open runs",
            place: Place::Host(key(STARS)),
            label: Some("stars"),
            runs: vec![
                (-7200, "codex", "spawn-c.scope", Some(key(SKY)), None),
                (-600, "codex", "spawn-c.scope", Some(key(STARS)), None),
            ],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -30);
        // A third whose open run records no host.
        let (unrecorded, _) = fixture.zooid(Zooid {
            brief: "no host recorded",
            place: Place::Host(key(STARS)),
            label: Some("stars"),
            runs: vec![(-600, "claude", "spawn-u.scope", None, None)],
        });
        let view = fixture.view(true, true, None);
        let sky = view
            .peers
            .iter()
            .find(|peer| peer.host == key(SKY))
            .unwrap();
        let stars = view
            .peers
            .iter()
            .find(|peer| peer.host == key(STARS))
            .unwrap();
        let old = zooid(sky, &name);
        assert_eq!(old.standing, Standing::UnendedHistory);
        assert!(
            matches!(old.liveness, Liveness::Unknown(_)),
            "{:?}",
            old.liveness
        );
        assert_eq!(sky.last_heard(), None, "sky heard nothing of its own");
        let moved = zooid(stars, &name);
        assert_eq!(moved.standing, Standing::DeclaredNoOpenRun);
        let old = zooid(sky, &twice);
        assert_eq!(old.standing, Standing::UnendedHistory);
        let current = zooid(stars, &twice);
        assert_eq!(current.standing, Standing::OpenRun);
        assert_eq!(current.started, Some(at(-600)));
        assert!(matches!(current.liveness, Liveness::Heard { .. }));
        let unrecorded = zooid(stars, &unrecorded);
        assert!(unrecorded.host_unrecorded);
        assert!(render_peers(&view).contains("(its run records no host)"));
    }

    #[test]
    fn a_host_is_heard_only_through_runs_it_is_recorded_to_parent() {
        // Astra's second case: B ended on stars, the zooid now declares sky
        // with no new run, and B's beat is recent. Sky heard nothing.
        let mut fixture = Fixture::default();
        let (name, persona) = fixture.zooid(Zooid {
            brief: "declared on sky after ending on stars",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(
                -3600,
                "claude",
                "spawn-b.scope",
                Some(key(STARS)),
                Some(-60),
            )],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -90);
        // And a run that records no host, declared on sky, beating now.
        let (unrecorded, persona) = fixture.zooid(Zooid {
            brief: "beating with no host recorded",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(-600, "claude", "spawn-u.scope", None, None)],
        });
        fixture.news(persona, KIND_NEWS_PATH_BEAT, -10);
        let view = fixture.view(true, true, None);
        let sky = view
            .peers
            .iter()
            .find(|peer| peer.host == key(SKY))
            .unwrap();
        let declared = zooid(sky, &name);
        assert_eq!(declared.standing, Standing::DeclaredNoOpenRun);
        assert!(matches!(declared.liveness, Liveness::Unknown(_)));
        // The unrecorded run's own line may say it beat; the host is not
        // credited with it.
        assert!(matches!(
            zooid(sky, &unrecorded).liveness,
            Liveness::Heard { .. }
        ));
        assert_eq!(sky.last_heard(), None);
        assert!(render_peers(&view).contains("last heard: unknown"));
    }

    #[test]
    fn a_retry_reads_degraded_and_an_exit_reads_exited() {
        let mut fixture = Fixture::default();
        let (retrying, persona) = fixture.zooid(Zooid {
            brief: "retrying",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(-600, "claude", "spawn-r.scope", Some(key(SKY)), None)],
        });
        fixture.news(persona, KIND_NEWS_PATH_RETRY, -60);
        let (exited, persona) = fixture.zooid(Zooid {
            brief: "exited",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(-600, "codex", "spawn-x.scope", Some(key(SKY)), None)],
        });
        fixture.news(persona, KIND_NEWS_PATH_EXIT, -30);
        let (unheard, _) = fixture.zooid(Zooid {
            brief: "never beat",
            place: Place::Host(key(SKY)),
            label: Some("sky"),
            runs: vec![(-600, "claude", "spawn-n.scope", Some(key(SKY)), None)],
        });
        let view = fixture.view(true, true, None);
        let sky = &view.peers[0];
        assert_eq!(
            zooid(sky, &retrying).liveness,
            Liveness::Degraded { at: epoch(-60) }
        );
        assert_eq!(
            zooid(sky, &exited).liveness,
            Liveness::Exited { at: epoch(-30) }
        );
        assert_eq!(zooid(sky, &unheard).liveness, Liveness::NoRecord);
    }
}
