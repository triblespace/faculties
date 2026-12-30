//! Peer-silence observer and consumer for the workspace's stored Avalanche rule.
//!
//! Each node already publishes periodic health observations into `SWARM_HEALTH`.
//! This module turns an observing host's watch configuration into declarative
//! observations (`observed_peer`, `latest_report`, `silence_deadline`) inside
//! `RULES` once a peer's latest report reaches its deadline (deferring writes
//! while peers keep reporting fresh so superseded healthy heartbeats incur zero
//! `RULES` writes and zero stale rule publications). The node's existing
//! `CollectionDriver` evaluates `peer_silence.rules` against
//! `CLOCK_ELAPSED(?deadline, ?deadline)` and wakes at `next_deadline()`.
//!
//! A concluded alert means "deadline passed since report R" — a monotone fact
//! that stays true even if a newer report arrived before expiry. Before raising
//! or clearing an alert, the consumer re-reads the current complete
//! `SWARM_HEALTH` view (its stored `Rank9` and `LwwRegisterBlob` attachments,
//! pure read-only) and never infers silence from an incomplete read.
//!
//! Open warnings and recoveries are derived directly from the durable demand
//! `Message`s written by `spawn.demand` (and their `SPAWN` placement tags),
//! keyed by `(host, alert)` via [`warning_event_id`] and [`recovery_event_id`].
//! There are no mirror `RAISED`/`RECOVERED` writes to `RULES` and no two-phase
//! interruption window between warning/recovery delivery and rule state.

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{bail, ensure, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::lww_register::{
    LwwIndex, LwwRegisterBlob, REGISTER_COORDINATES_MAPPING_V1,
};
use triblespace::core::collection::{
    attached_to, AttachedSnapshot, Collection, CollectionAttachment, CollectionSnapshotExt, Cover,
};
use triblespace::core::metadata;
use triblespace::core::query::register::{sole, ObservationOrder, Resolution};
use triblespace::core::reactive::{collection::schema as environment, text};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::schemas::archive::archive as author;
use crate::schemas::message::{DEFAULT_SCOPE_ID as MESSAGE, KIND_MESSAGE_ID};
use crate::schemas::rules::KEYED_PEER_SILENCE_REVISION;
use crate::schemas::rules::{
    rules, DEFAULT_SCOPE_ID as RULES, ENVIRONMENT_ANCHOR, KIND_PEER_SILENCE_RECOVERY,
    KIND_PEER_SILENCE_WARNING, KIND_PEER_SILENCE_WATCH, PEER_SILENCE_REVISION,
};
use crate::schemas::spawn::{spawn as placement, DEFAULT_SCOPE_ID as SPAWN, KIND_SPAWN};
use crate::schemas::swarm_health::{
    self as health_schema, attrs as health_attrs, DEFAULT_SCOPE_ID as SWARM_HEALTH,
};
use crate::schemas::HealthEndpoint;
use crate::spawn::{HostKey, Spawn};
use crate::storage::{self, AcquiringReader, Storage};
use triblespace::core::capability::keyed::Principal;

#[derive(Clone, PartialEq, Eq)]
struct WatchConfig {
    brief: crate::spawn::TextHandle,
    spawner: Id,
    host: HostKey,
    seconds: u64,
    peers: BTreeSet<HealthEndpoint>,
}

/// One watched peer that is currently past its silence deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SilentPeer {
    pub peer: HealthEndpoint,
    pub report: Id,
    pub reported_at: Epoch,
    pub deadline_ns: i128,
    pub age_seconds: i64,
    pub open_alert: Option<Id>,
}

/// Current status of this host's installed peer-silence watch.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct WatchStatus {
    pub installed: bool,
    pub silent: Vec<SilentPeer>,
    pub never_reported: Vec<HealthEndpoint>,
}

/// Deterministic `demand_event` ID for a host's silence warning on `alert`.
pub fn warning_event_id(host: HostKey, alert: Id) -> Id {
    entity! {
        metadata::tag: KIND_PEER_SILENCE_WARNING,
        placement::host: host,
        rules::raised_alert: alert,
    }
    .root()
    .expect("warning event root")
}

/// Deterministic `demand_event` ID for a host's recovery notice clearing `alert`.
/// Derived from `(host, alert)` alone — never from which fresh report arrived —
/// so retry across different fresh reports deduplicates cleanly.
pub fn recovery_event_id(host: HostKey, alert: Id) -> Id {
    entity! {
        metadata::tag: KIND_PEER_SILENCE_RECOVERY,
        placement::host: host,
        rules::raised_alert: alert,
    }
    .root()
    .expect("recovery event root")
}

fn zooid_for_brief(brief: crate::spawn::TextHandle) -> Id {
    entity! { _ @
        metadata::tag: KIND_SPAWN,
        placement::brief: brief,
    }
    .root()
    .expect("spawn core root")
}

fn environment_reading(facts: &impl TriblePattern) -> Result<Option<Id>> {
    super::environment_reading(facts, "peer-silence watch disabled")
}

fn active_watch(
    facts: &impl TriblePattern,
    host: HostKey,
) -> Result<Option<(Id, WatchConfig, Epoch)>> {
    let candidates = find!(id: Id, pattern!(facts, [
        { ?id @ metadata::tag: KIND_PEER_SILENCE_WATCH, placement::host: host }
    ]));
    let id = match sole(
        &ObservationOrder::new(facts, metadata::supersedes.id()),
        candidates,
    ) {
        Resolution::Empty => return Ok(None),
        Resolution::Sole(id) => id,
        Resolution::Fork(_) => bail!(
            "forked peer-silence watch configuration for host {}",
            hex::encode(host.raw)
        ),
    };
    let mut rows = find!(
        (brief: crate::spawn::TextHandle, spawner: Id, seconds: u64, at: (Epoch, Epoch)),
        pattern!(facts, [{ id @
            placement::brief: ?brief,
            author::author: ?spawner,
            rules::peer_silence_seconds: ?seconds,
            metadata::created_at: ?at,
        }])
    );
    let Some((brief, spawner, seconds, (at, _))) = rows.next() else {
        bail!("incomplete peer-silence watch configuration {id:x}");
    };
    ensure!(
        seconds > 0 && rows.next().is_none(),
        "ambiguous or zero peer-silence watch configuration {id:x}"
    );
    let peers: BTreeSet<HealthEndpoint> = find!(
        peer: HostKey,
        pattern!(facts, [{ id @ rules::watched_peer: ?peer }])
    )
    .map(HealthEndpoint::Legacy)
    .chain(
        find!(peer: Principal, pattern!(facts, [{ id @ rules::watched_peer_key: ?peer }]))
            .map(HealthEndpoint::Keyed),
    )
    .collect();
    Ok(Some((
        id,
        WatchConfig {
            brief,
            spawner,
            host,
            seconds,
            peers,
        },
        at,
    )))
}

/// Parse `src/rules/peer_silence.rules` with exact encoding-derived attribute IDs.
pub fn program() -> Result<Fragment> {
    let header: String = [
        ("observed_peer", rules::observed_peer.id()),
        ("observed_peer_key", rules::observed_peer_key.id()),
        ("latest_report", rules::latest_report.id()),
        ("silence_deadline", rules::silence_deadline.id()),
        ("silent_peer", rules::silent_peer.id()),
        ("silent_peer_key", rules::silent_peer_key.id()),
        ("silent_after", rules::silent_after.id()),
        ("alerted_in", rules::alerted_in.id()),
    ]
    .into_iter()
    .map(|(name, id)| format!("alias {name} = id\"{id:x}\";\n"))
    .collect();
    text::parse(
        format!("{header}{}", include_str!("peer_silence.rules"))
            .into_bytes()
            .into(),
    )
    .context("parse peer_silence.rules")
}

/// Install or update this host's peer-silence watch in `RULES`.
///
/// Selects both endpoint revisions in `ENVIRONMENT_ANCHOR` when needed
/// (inheriting predecessor `created_at` and all `rules::idle` attributes so
/// `idle`'s activation clock is preserved and concurrent first installs
/// converge without forking), and publishes a per-host
/// `KIND_PEER_SILENCE_WATCH` register entry. Passing an empty `peers` slice
/// disarms peer-silence alerts on this host without disturbing other hosts or
/// `rules::idle`.
pub fn install(
    storage: &Storage,
    brief: &str,
    spawner: &str,
    host: HostKey,
    seconds: u64,
    peers: &[HealthEndpoint],
) -> Result<()> {
    ensure!(seconds > 0, "peer-silence interval must be positive");
    let watched: BTreeSet<HealthEndpoint> = peers.iter().copied().collect();
    ensure!(
        !watched.contains(&HealthEndpoint::Legacy(host)),
        "a host cannot watch itself for peer silence"
    );
    let (_, _, brief_handle) = crate::spawn::spawn_core(brief)?;
    let author = crate::relations::Relations::with_storage(storage.clone())
        .person_state(spawner)?
        .filter(|person| !person.retired)
        .context("peer-silence spawner must be an active Relations person")?
        .person;
    let desired = WatchConfig {
        brief: brief_handle,
        spawner: author,
        host,
        seconds,
        peers: watched,
    };
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let local: HostKey = node
            .place()
            .context("peer-silence requires a named placement host")?
            .to_inline();
        ensure!(local == host, "install on the designated host");
        if let storage::Author::Keyed(handle) = node.author() {
            ensure!(
                !desired.peers.contains(&HealthEndpoint::Keyed(handle)),
                "a host cannot watch itself for peer silence"
            );
        }
        let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
        let facts = super::prepare_and_read_complete(writer, runtime, root)?;

        let programs = [PEER_SILENCE_REVISION, KEYED_PEER_SILENCE_REVISION];
        let env_merge = super::merge_environment_reading(&facts, &programs, None);
        let previous_watch = active_watch(&facts, host)?;
        let watch_unchanged = previous_watch
            .as_ref()
            .is_some_and(|(_, current, _)| *current == desired);
        if env_merge.is_none() && watch_unchanged {
            return Ok(());
        }

        let mut fragment = Fragment::empty();
        let now_point = crate::clock::point_now()?;
        if let Some(merged_env) = env_merge {
            fragment += program()?;
            fragment += merged_env;
        }
        if !watch_unchanged {
            fragment.put::<blobencodings::UTF8String, _>(brief.to_owned());
            let prev_watch_id = previous_watch.map(|(id, _, _)| id);
            let mut legacy = Vec::new();
            let mut keyed = Vec::new();
            for peer in &desired.peers {
                match *peer {
                    HealthEndpoint::Legacy(key) => legacy.push(key),
                    HealthEndpoint::Keyed(handle) => keyed.push(handle),
                }
            }
            fragment += entity! {
                metadata::tag: KIND_PEER_SILENCE_WATCH,
                placement::host: desired.host,
                placement::brief: desired.brief,
                author::author: desired.spawner,
                rules::peer_silence_seconds: desired.seconds,
                rules::watched_peer*: legacy,
                rules::watched_peer_key*: keyed,
                metadata::supersedes?: prev_watch_id,
                metadata::created_at: now_point,
            };
        }
        writer.commit(root, fragment)?;
        writer.ensure_downstream(root)?;
        writer.store().flush()?;
        Ok(())
    })
}

fn nanos(epoch: Epoch) -> i128 {
    epoch.to_tai_duration().total_nanoseconds()
}

/// Raising deadline: gives a newly installed/edited watch one full interval of
/// grace before firing on pre-existing reports.
fn deadline_ns(reported_at: Epoch, installed_at: Epoch, seconds: u64) -> i128 {
    nanos(reported_at.max(installed_at)) + i128::from(seconds) * 1_000_000_000
}

/// Recovery freshness bound: depends on the report's own timestamp alone, never
/// on watch install/edit grace, so editing a watch cannot falsely recover a
/// still-stale backlog report.
fn report_fresh_until_ns(reported_at: Epoch, seconds: u64) -> i128 {
    nanos(reported_at) + i128::from(seconds) * 1_000_000_000
}

/// Complete latest `swarm_health` report per endpoint from existing stored
/// `Rank9` + `LwwRegisterBlob` attachments. Pure read-only: registers no
/// descriptors and writes zero bytes to the pile. Refuses partial/lagging reads
/// with [`storage::IncompleteAttachedRead`] so silence is never inferred from
/// incomplete observations.
fn latest_peer_reports(storage: &Storage) -> Result<BTreeMap<HealthEndpoint, (Id, Epoch)>> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let source =
            storage.open_collection_read_as(writer.store(), SWARM_HEALTH, &node, runtime)?;
        let reader = AcquiringReader::new(
            writer
                .store()
                .snapshot()
                .context("freeze swarm_health facts and latest register")?,
            runtime.clone(),
        );
        let facts = storage::stored_facts_complete(&reader, source)?;
        latest_peer_reports_in(&reader, source, &facts)
    })
}

fn latest_peer_reports_in<R: triblespace::core::repo::StoreRead + Clone>(
    reader: &R,
    source: super::Root,
    facts: &crate::storage::FactArchive,
) -> Result<BTreeMap<HealthEndpoint, (Id, Epoch)>> {
    let expected_coords = (health_attrs::node.id(), metadata::created_at.id());
    let empty_parent = Fragment::empty();
    let mut best_latest: Option<AttachedSnapshot<_, LwwRegisterBlob>> = None;
    for attached in attached_to(reader, source.handle())
        .map_err(|error| anyhow::anyhow!("list swarm_health attachments: {error}"))?
    {
        if attached.algorithm != Some(REGISTER_COORDINATES_MAPPING_V1) {
            continue;
        }
        let Ok(col) = Collection::<LwwRegisterBlob>::open(reader, attached.handle) else {
            continue;
        };
        let Ok(desc_facts) =
            reader.get::<TribleSet, blobencodings::SimpleArchive>(attached.handle)
        else {
            continue;
        };
        let desc = Fragment::new([], desc_facts);
        if LwwRegisterBlob::bind(&empty_parent, &desc).ok() != Some(expected_coords) {
            continue;
        }
        let selected = reader
            .attached_acquiring(col)
            .context("select stored swarm_health latest register")?;
        if best_latest
            .as_ref()
            .is_none_or(|best| selected.residual().len() < best.residual().len())
        {
            best_latest = Some(selected);
        }
    }
    let Some(selected_latest) = best_latest else {
        let unread = source
            .admitted(reader)
            .context("resolve swarm_health admitted foundations")?;
        if unread.is_empty() {
            return Ok(BTreeMap::new());
        }
        return Err(storage::IncompleteAttachedRead { unread }.into());
    };
    if !selected_latest.residual().is_empty() {
        return Err(storage::IncompleteAttachedRead {
            unread: selected_latest.residual().clone(),
        }
        .into());
    }
    let latest = selected_latest.view::<LwwIndex>()?.query()?;
    let mut by_peer: BTreeMap<HealthEndpoint, (Id, Epoch)> = BTreeMap::new();
    macro_rules! reports {
        ($attr:ident, $ty:ty, $kind:ident) => {
            find!(
                (report: Id, node: Id, endpoint: $ty, created: (Epoch, Epoch)),
                and!(
                    latest.has(report),
                    pattern!(facts, [
                        { ?report @
                            metadata::tag: &health_schema::KIND_REPORT,
                            health_attrs::node: ?node,
                            metadata::created_at: ?created,
                        },
                        { ?node @ health_attrs::$attr: ?endpoint },
                    ])
                )
            ).map(|(report, _, endpoint, created)| (report, HealthEndpoint::$kind(endpoint), created))
        };
    }
    for (report, endpoint, created) in
        reports!(endpoint, HostKey, Legacy).chain(reports!(endpoint_key, Principal, Keyed))
    {
        let reported_at = created.1;
        match by_peer.get(&endpoint) {
            Some((prev_report, prev_at))
                if (*prev_at, *prev_report) >= (reported_at, report) => {}
            _ => {
                by_peer.insert(endpoint, (report, reported_at));
            }
        }
    }
    Ok(by_peer)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct TrackedWarning {
    alert: Id,
    report: Id,
    brief: crate::spawn::TextHandle,
    spawner: Id,
    zooid: Id,
    placement_applied: bool,
}

#[derive(Default)]
struct WarningLedger {
    /// Warnings whose durable warning `Message` exists in `MESSAGE` and whose
    /// recovery `Message` does not yet exist.
    open: BTreeMap<HealthEndpoint, Vec<TrackedWarning>>,
    /// Recoveries whose durable recovery `Message` exists in `MESSAGE` (so the
    /// warning is closed for new outages) but whose `SPAWN` placement step was
    /// interrupted before tagging `demand_event: recovery_event_id`.
    pending_recovery_placement: BTreeMap<HealthEndpoint, Vec<TrackedWarning>>,
}

/// Derive open warnings and interrupted recovery placements directly from
/// durable `MESSAGE` + `SPAWN` facts joined with `RULES` watches for `host`.
/// Pure read-only: writes zero bytes and requires no `RAISED`/`RECOVERED`
/// mirror records in `RULES`.
fn read_warning_ledger(
    storage: &Storage,
    rules_facts: &impl TriblePattern,
    host: HostKey,
    include_spawn: bool,
) -> Result<WarningLedger> {
    let has_message = storage
        .collection_routes()
        .is_none_or(|routes| routes.contains_key(&MESSAGE));
    if !has_message {
        return Ok(WarningLedger::default());
    }
    let (messages, spawn_facts) = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let msg_root = storage.open_collection_read_as(writer.store(), MESSAGE, &node, runtime)?;
        let spawn_root = if include_spawn {
            Some(storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?)
        } else {
            None
        };
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let messages = if include_spawn {
            storage::stored_canonical_facts_complete(&reader, msg_root)?
        } else {
            storage::stored_canonical_facts_view(&reader, msg_root)?
        };
        let spawn_facts = match spawn_root {
            Some(root) => Some(super::related_facts(&reader, root, msg_root, &messages)?),
            None => None,
        };
        Ok((messages, spawn_facts))
    })?;
    read_warning_ledger_from(rules_facts, &messages, spawn_facts.as_ref(), host)
}

fn read_warning_ledger_from(
    rules_facts: &impl TriblePattern,
    messages: &crate::storage::FactArchive,
    spawn_facts: Option<&crate::storage::FactArchive>,
    host: HostKey,
) -> Result<WarningLedger> {
    let mut ledger = WarningLedger::default();
    let mut seen: BTreeSet<(HealthEndpoint, Id, Id)> = BTreeSet::new();
    macro_rules! warnings {
        ($attr:ident, $ty:ty, $kind:ident) => {
            find!(
                (
                    peer: $ty,
                    alert: Id,
                    report: Id,
                    brief: crate::spawn::TextHandle,
                    spawner: Id
                ),
                temp!((watch_id, tick), pattern!(rules_facts, [
                    { ?watch_id @
                        metadata::tag: KIND_PEER_SILENCE_WATCH,
                        placement::host: host,
                        placement::brief: ?brief,
                        author::author: ?spawner,
                    },
                    { ?tick @ rules::observed_under: ?watch_id },
                    { ?alert @
                        rules::$attr: ?peer,
                        rules::silent_after: ?report,
                        rules::alerted_in: ?tick,
                    },
                ]))
            ).map(|(peer, alert, report, brief, spawner)| (HealthEndpoint::$kind(peer), alert, report, brief, spawner))
        };
    }
    for (peer, alert, report, brief, spawner) in
        warnings!(silent_peer, HostKey, Legacy).chain(warnings!(silent_peer_key, Principal, Keyed))
    {
        let zooid = zooid_for_brief(brief);
        if !seen.insert((peer, alert, zooid)) {
            continue;
        }
        let w_ev = warning_event_id(host, alert);
        let warn_sent = exists!(pattern!(&messages, [{ _?m @
            metadata::tag: KIND_MESSAGE_ID,
            placement::demand_event: w_ev,
            placement::zooid: zooid,
        }]));
        if !warn_sent {
            continue;
        }
        let r_ev = recovery_event_id(host, alert);
        let rec_sent = exists!(pattern!(&messages, [{ _?m @
            metadata::tag: KIND_MESSAGE_ID,
            placement::demand_event: r_ev,
            placement::zooid: zooid,
        }]));
        if !rec_sent {
            let placement_applied = spawn_facts.is_none_or(|sf| {
                crate::spawn::demand::applied_declarations(sf, zooid, w_ev)
                    .next()
                    .is_some()
            });
            ledger.open.entry(peer).or_default().push(TrackedWarning {
                alert,
                report,
                brief,
                spawner,
                zooid,
                placement_applied,
            });
        } else if let Some(sf) = spawn_facts {
            let rec_applied = crate::spawn::demand::applied_declarations(sf, zooid, r_ev)
                .next()
                .is_some();
            if !rec_applied {
                ledger
                    .pending_recovery_placement
                    .entry(peer)
                    .or_default()
                    .push(TrackedWarning {
                        alert,
                        report,
                        brief,
                        spawner,
                        zooid,
                        placement_applied: false,
                    });
            }
        }
    }
    for rows in ledger
        .open
        .values_mut()
        .chain(ledger.pending_recovery_placement.values_mut())
    {
        rows.sort();
        rows.dedup();
    }
    Ok(ledger)
}

fn read_rules_text(storage: &Storage, handle: crate::spawn::TextHandle) -> Result<String> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let _ = storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        Ok(reader
            .get::<View<str>, blobencodings::UTF8String>(handle)?
            .to_string())
    })
}

fn routes_ready_for_list(storage: &Storage) -> bool {
    storage
        .collection_routes()
        .is_none_or(|routes| routes.contains_key(&RULES) && routes.contains_key(&SWARM_HEALTH))
}

fn routes_ready_for_observer(storage: &Storage) -> bool {
    storage.collection_routes().is_none_or(|routes| {
        routes.contains_key(&RULES)
            && routes.contains_key(&SWARM_HEALTH)
            && routes.contains_key(&MESSAGE)
            && routes.contains_key(&SPAWN)
    })
}

/// Current silent peers for this host's installed watch. Pure read-only;
/// recheck before acting, as no historical conclusion is authority by itself.
pub fn list(storage: &Storage, now: Epoch) -> Result<WatchStatus> {
    if !routes_ready_for_list(storage) {
        return Ok(WatchStatus::default());
    }
    let loaded = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let Some(host) = node.place().map(|key| key.to_inline()) else {
            return Ok(None);
        };
        let root = storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let facts = storage::stored_canonical_facts_view(&reader, root)?;
        let watch = active_watch(&facts, host)?;
        Ok(Some((host, facts, watch)))
    })?;
    let Some((host, facts, Some((_, watch, installed_at)))) = loaded else {
        return Ok(WatchStatus::default());
    };
    if watch.peers.is_empty() {
        return Ok(WatchStatus {
            installed: true,
            ..WatchStatus::default()
        });
    }
    let reports = latest_peer_reports(storage)?;
    let ledger = read_warning_ledger(storage, &facts, host, false)?;
    let now_ns = nanos(now);
    let mut status = WatchStatus {
        installed: true,
        silent: Vec::new(),
        never_reported: Vec::new(),
    };
    for &peer in &watch.peers {
        let Some(&(report, reported_at)) = reports.get(&peer) else {
            status.never_reported.push(peer);
            continue;
        };
        let deadline = deadline_ns(reported_at, installed_at, watch.seconds);
        if deadline <= now_ns {
            let age_ns = now_ns.saturating_sub(nanos(reported_at));
            let age_seconds = i64::try_from(age_ns / 1_000_000_000).unwrap_or(i64::MAX);
            let open_alert = ledger
                .open
                .get(&peer)
                .and_then(|alerts| alerts.first().map(|w| w.alert));
            status.silent.push(SilentPeer {
                peer,
                report,
                reported_at,
                deadline_ns: deadline,
                age_seconds,
                open_alert,
            });
        }
    }
    Ok(status)
}

type Frame = Cover<blobencodings::SimpleArchive>;

/// Keep one per placement worker. Only PATCH-backed source covers and the next
/// deadline recheck timestamp survive an observation.
#[derive(Default)]
pub struct Observer {
    seen: Option<(Frame, Option<(Frame, Frame, Frame)>)>,
    recheck_at: Option<i128>,
    watch: crate::storage::ScopeWatch,
    watched_at: Option<i128>,
    retry: Option<std::time::Instant>,
}

impl Observer {
    /// Called beside `rules::idle::Observer` before normal placement. Errors
    /// back off independently of the supplied wall clock so incomplete reads
    /// cannot busy-loop.
    pub fn observe(&mut self, spawn: &Spawn, host: HostKey, now: Epoch) -> Result<()> {
        if self.retry.is_some_and(|at| std::time::Instant::now() < at) {
            return Ok(());
        }
        let result = self.step(spawn, host, now);
        self.retry = result
            .as_ref()
            .err()
            .filter(|err| {
                !err.chain()
                    .any(|c| c.is::<crate::storage::IncompleteAttachedRead>())
            })
            .map(|_| std::time::Instant::now() + std::time::Duration::from_secs(30));
        result
    }

    fn step(&mut self, spawn: &Spawn, host: HostKey, now: Epoch) -> Result<()> {
        let storage = spawn.storage();
        if !routes_ready_for_observer(storage) {
            return Ok(());
        }
        let now_ns = nanos(now);
        let changed = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            if node.place().map(|key| key.to_inline()) != Some(host) {
                return Ok(None);
            }
            let key = node.host();
            let sampled = writer.store().snapshot()?;
            if self.watched_at.is_some_and(|at| now_ns >= at)
                && self.recheck_at.is_none_or(|at| now_ns < at)
                && self.watch.is_unchanged(&sampled, key)
            {
                return Ok(None);
            }
            self.watch.clear();
            self.watched_at = None;
            let observed =
                triblespace::core::collection::observed_store::ObservedStore::new(sampled.clone());
            let root = storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
            let reader = AcquiringReader::new(observed.clone(), runtime.clone());
            let selected = reader.collection_acquiring(root)?;
            let rules_frame = selected.cover().clone();
            let same = self.seen.as_ref().filter(|(old, _)| *old == rules_frame);
            if matches!(same, Some((_, None))) {
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            }
            let mut frame_for = |scope| -> Result<Frame> {
                let col = storage.open_collection_read_as(writer.store(), scope, &node, runtime)?;
                if col.handle() == root.handle() {
                    Ok(rules_frame.clone())
                } else {
                    Ok(reader.collection_acquiring(col)?.cover().clone())
                }
            };
            let mut frames = None;
            if let Some((_, Some((old_health, old_msg, old_spawn)))) = same {
                let cur_health = frame_for(SWARM_HEALTH)?;
                let cur_msg = frame_for(MESSAGE)?;
                let cur_spawn = frame_for(SPAWN)?;
                if *old_health == cur_health
                    && *old_msg == cur_msg
                    && *old_spawn == cur_spawn
                    && self.recheck_at.is_none_or(|at| now_ns < at)
                {
                    self.watch
                        .record_dependencies(sampled, key, observed.dependencies());
                    self.watched_at = Some(now_ns);
                    return Ok(None);
                }
                frames = Some((cur_health, cur_msg, cur_spawn));
            }
            let facts = storage::stored_canonical_facts_complete(&reader, root)?;
            let env_selected = environment_reading(&facts)?.is_some_and(|env_id| {
                exists!(pattern!(&facts, [
                    { env_id @ environment::selects: PEER_SILENCE_REVISION }
                ]))
            });
            let Some((watch_id, watch, installed_at)) = active_watch(&facts, host)? else {
                self.seen = Some((rules_frame, None));
                self.recheck_at = None;
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            };
            if !env_selected || watch.peers.is_empty() {
                self.seen = Some((rules_frame, None));
                self.recheck_at = None;
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            }
            let (health_frame, msg_frame, spawn_frame) = match frames {
                Some(triple) => triple,
                None => (
                    frame_for(SWARM_HEALTH)?,
                    frame_for(MESSAGE)?,
                    frame_for(SPAWN)?,
                ),
            };
            let brief_text = reader
                .get::<View<str>, blobencodings::UTF8String>(watch.brief)?
                .to_string();
            // Reuse `facts` when SWARM_HEALTH / MESSAGE / SPAWN share `root`
            // (unified `D_private`) on a plain snapshot reader so `observed`
            // keeps its exact scope-local watch dependencies.
            let plain_reader = AcquiringReader::new(sampled.clone(), runtime.clone());
            let health_root =
                storage.open_collection_read_as(writer.store(), SWARM_HEALTH, &node, runtime)?;
            let health_facts = if health_root.handle() == root.handle() {
                facts.clone()
            } else {
                storage::stored_facts_complete(&plain_reader, health_root)?
            };
            let reports = latest_peer_reports_in(&plain_reader, health_root, &health_facts)?;
            let msg_root =
                storage.open_collection_read_as(writer.store(), MESSAGE, &node, runtime)?;
            let spawn_root =
                storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
            let msg_facts = super::related_facts(&plain_reader, msg_root, root, &facts)?;
            let spawn_facts = super::related_facts(&plain_reader, spawn_root, root, &facts)?;
            let ledger = read_warning_ledger_from(&facts, &msg_facts, Some(&spawn_facts), host)?;
            Ok(Some((
                rules_frame,
                health_frame,
                msg_frame,
                spawn_frame,
                facts,
                watch_id,
                watch,
                installed_at,
                brief_text,
                reports,
                ledger,
            )))
        })?;
        let Some((
            rules_frame,
            health_frame,
            msg_frame,
            spawn_frame,
            facts,
            watch_id,
            watch,
            installed_at,
            brief_text,
            reports,
            ledger,
        )) = changed
        else {
            return Ok(());
        };
        let now_ns = nanos(now);
        let mut sensed = Fragment::empty();
        let mut raise_candidates = Vec::new();
        let mut recover_candidates = Vec::new();
        let mut pending_placements: Vec<(HealthEndpoint, TrackedWarning, Id)> = Vec::new();
        let mut recheck_at: Option<i128> = None;

        // Complete any already-written demand Message whose SPAWN placement
        // was interrupted, regardless of whether the peer is currently fresh or
        // stale again (Astra dcaf20e6). `spawn.demand` matches the existing
        // Message and preserves protection against any later explicit rest.
        for (&peer, warnings) in &ledger.pending_recovery_placement {
            for &warning in warnings {
                pending_placements.push((peer, warning, recovery_event_id(host, warning.alert)));
            }
        }
        for (&peer, warnings) in &ledger.open {
            for &warning in warnings {
                if !warning.placement_applied {
                    pending_placements.push((peer, warning, warning_event_id(host, warning.alert)));
                }
            }
        }

        for &peer in &watch.peers {
            let Some(&(report, reported_at)) = reports.get(&peer) else {
                continue;
            };
            let deadline = deadline_ns(reported_at, installed_at, watch.seconds);
            if now_ns < deadline {
                // Defer writing the monotone silence-deadline tick until the
                // current report actually reaches its deadline. A healthy peer
                // that publishes a newer report before `deadline` never writes
                // a tick or triggers a stale rule publication, and a clock
                // rollback below `deadline` suppresses raising until recheck.
                recheck_at = Some(recheck_at.map_or(deadline, |t| t.min(deadline)));
            } else {
                let time: Inline<inlineencodings::NsTAIInterval> = (deadline, deadline)
                    .try_to_inline()
                    .expect("point interval");
                // The keyed rule uses its own typed predicates. Keep old ticks
                // and alert cores usable through a rolling upgrade.
                macro_rules! sense {
                    ($key:ident, $observed:ident, $silent:ident) => {{
                        let observed = find!(tick: Id, pattern!(&facts, [{ ?tick @
                            rules::observed_under: watch_id,
                            rules::$observed: $key,
                            rules::latest_report: report,
                            rules::silence_deadline: time,
                        }])).next();
                        if let Some(tick) = observed {
                            find!(alert: Id, pattern!(&facts, [{ ?alert @
                                rules::$silent: $key,
                                rules::silent_after: report,
                                rules::alerted_in: tick,
                            }])).next()
                        } else {
                            sensed += entity! {
                                rules::observed_under: watch_id,
                                rules::$observed: $key,
                                rules::latest_report: report,
                                rules::silence_deadline: time,
                            };
                            None
                        }
                    }};
                }
                let alert = match peer {
                    HealthEndpoint::Legacy(key) => sense!(key, observed_peer, silent_peer),
                    HealthEndpoint::Keyed(key) => sense!(key, observed_peer_key, silent_peer_key),
                };
                if let Some(alert) = alert {
                    raise_candidates.push((peer, report, reported_at, alert));
                }
            }
            if now_ns < report_fresh_until_ns(reported_at, watch.seconds) {
                for warning in ledger.open.get(&peer).into_iter().flatten() {
                    if warning.report != report {
                        recover_candidates.push((peer, *warning, report, reported_at));
                    }
                }
            }
        }

        let mut mutated = false;
        if !sensed.facts().is_empty() {
            commit_rules(storage, sensed)?;
            mutated = true;
        }

        let now_point: Inline<inlineencodings::NsTAIInterval> =
            (now_ns, now_ns).try_to_inline().expect("point interval");
        for (_peer, warning, event_id) in pending_placements {
            let open_brief_text = if warning.brief == watch.brief {
                brief_text.clone()
            } else {
                read_rules_text(storage, warning.brief)?
            };
            spawn.demand(
                &open_brief_text,
                warning.spawner,
                host,
                event_id,
                "",
                now_point,
                &[],
            )?;
            mutated = true;
        }

        if !raise_candidates.is_empty() || !recover_candidates.is_empty() {
            // Re-read current SWARM_HEALTH completely before acting on any
            // historical conclusion (Sol's 10:00 -> 10:05 -> 10:11 rule).
            let current = latest_peer_reports(storage)?;

            for (peer, report, reported_at, alert) in raise_candidates {
                let still_silent = current.get(&peer).is_some_and(|&(cur_report, cur_at)| {
                    cur_report == report
                        && deadline_ns(cur_at, installed_at, watch.seconds) <= now_ns
                });
                if !still_silent {
                    continue;
                }
                if ledger.open.get(&peer).is_some_and(|rows| !rows.is_empty()) {
                    // This peer already has an open warning Message in MESSAGE;
                    // do not author a second warning (any interrupted placement
                    // for it was already retried above).
                    continue;
                }
                let w_ev = warning_event_id(host, alert);
                let age_secs =
                    i64::try_from(now_ns.saturating_sub(nanos(reported_at)) / 1_000_000_000)
                        .unwrap_or(i64::MAX);
                let peer_hex = peer.to_string();
                let short_peer = peer.short_label();
                let body = format!(
                    "Peer [{short_peer}] ({peer_hex}) has been silent for {age_secs}s \
                     (threshold {}s; last health report {report:x}). \
                     Read rules_peer_silence_list to check current status before acting. \
                     Silence alert {alert:x}.",
                    watch.seconds
                );
                spawn.demand(
                    &brief_text,
                    watch.spawner,
                    host,
                    w_ev,
                    &body,
                    now_point,
                    &[],
                )?;
                mutated = true;
            }

            for (peer, warning, fresh_report, fresh_at) in recover_candidates {
                let still_fresh = current.get(&peer).is_some_and(|&(cur_report, cur_at)| {
                    cur_report == fresh_report
                        && now_ns < report_fresh_until_ns(cur_at, watch.seconds)
                });
                if !still_fresh {
                    continue;
                }
                let r_ev = recovery_event_id(host, warning.alert);
                let open_brief_text = if warning.brief == watch.brief {
                    brief_text.clone()
                } else {
                    read_rules_text(storage, warning.brief)?
                };
                let age_secs =
                    i64::try_from(now_ns.saturating_sub(nanos(fresh_at)).max(0) / 1_000_000_000)
                        .unwrap_or(0);
                let peer_hex = peer.to_string();
                let short_peer = peer.short_label();
                let body = format!(
                    "Peer [{short_peer}] ({peer_hex}) is reporting fresh again \
                     (health report {fresh_report:x}, {age_secs}s old), clearing silence alert {:x}. \
                     Recovery event {r_ev:x}.",
                    warning.alert
                );
                spawn.demand(
                    &open_brief_text,
                    warning.spawner,
                    host,
                    r_ev,
                    &body,
                    now_point,
                    &[],
                )?;
                mutated = true;
            }
        }

        self.seen = if mutated {
            None
        } else {
            Some((rules_frame, Some((health_frame, msg_frame, spawn_frame))))
        };
        self.recheck_at = recheck_at;
        Ok(())
    }
}

fn commit_rules(storage: &Storage, fragment: Fragment) -> Result<()> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
        writer.commit(root, fragment)?;
        writer.ensure_downstream(root)?;
        writer.store().flush()?;
        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use ed25519_dalek::SigningKey;
    use triblespace::core::collection::lww_register::register_coordinates;
    use triblespace::core::collection::private_policy;
    use triblespace::core::collection::CollectionStoreExt;
    use triblespace::core::reactive::analysis::{analyze as analyze_rules, TerminationVerdict};
    use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
    use triblespace::core::repo::pile::Pile;
    use triblespace_net::health_record::{Component, Condition, Recorder, State};

    use crate::goals::{AddOptions, Goals};
    use crate::relations::{ProfileInput, Relations};
    use crate::schemas::message::{
        local as msg_attrs, DEFAULT_SCOPE_ID as MESSAGE, KIND_MESSAGE_ID,
    };
    use crate::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
    use crate::schemas::spawn::{spawn as spawn_attrs, DEFAULT_SCOPE_ID as SPAWN};
    use crate::spawn::{
        DeclareWish, DespawnRequest, LaunchConfig, Place, PlaceWish, Spawn, SpawnRequest,
    };

    const WATCHER: &str = "test-watcher";

    fn epoch_at_secs(secs: i64) -> Epoch {
        Epoch::from_tai_seconds(secs as f64)
    }

    fn setup_workspace(
        dir: &tempfile::TempDir,
        _host_seed: u8,
    ) -> (Storage, Spawn, SigningKey, HostKey) {
        let pile_path = dir.path().join("test.pile");
        let key_path = dir.path().join("host.key");
        let signer = triblespace::core::signing_key_file::init(&key_path).unwrap();
        let host: HostKey = signer.verifying_key().to_inline();
        let policy = private_policy(signer.verifying_key());

        std::fs::File::create(&pile_path).unwrap();
        let mut pile = Pile::open(&pile_path).unwrap();
        let mut routes = BTreeMap::new();
        for (name, scope) in [
            ("rules", RULES),
            ("swarm-health", SWARM_HEALTH),
            ("relations", RELATIONS),
            ("message", MESSAGE),
            ("spawn", SPAWN),
            ("goals", crate::schemas::compass::DEFAULT_SCOPE_ID),
            ("orient-receipts", crate::schemas::orient::RECEIPTS_SCOPE_ID),
        ] {
            let col = pile.collection(name, policy.clone()).unwrap();
            routes.insert(scope, col.handle());
        }
        pile.flush().unwrap();
        pile.close().unwrap();

        let storage = Storage::new(pile_path, Some(key_path)).with_collections(routes);
        Relations::with_storage(storage.clone())
            .add(
                ProfileInput {
                    label: WATCHER.into(),
                    affinities: vec!["zooid".into()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        let spawn = Spawn::new(storage.clone(), LaunchConfig::under_home(dir.path()));
        (storage, spawn, signer, host)
    }

    fn publish_report_with_recorder(
        storage: &Storage,
        mut recorder: Recorder,
        at: Epoch,
        maintain: bool,
    ) -> Id {
        let mut frag = recorder
            .record(
                at,
                [Condition {
                    component: Component::Host,
                    collection: None,
                    peer: None,
                    state: State::Current,
                    alert: false,
                }],
            )
            .unwrap();
        let report_id = find!(
            r: Id,
            pattern!(frag.facts(), [{ ?r @ metadata::tag: &health_schema::KIND_REPORT }])
        )
        .next()
        .expect("report entity id");
        frag += triblespace_net::health_record::vocabulary();
        storage
            .with_store(|store, signer, runtime| {
                let root = storage.open_collection_write(
                    store,
                    SWARM_HEALTH,
                    signer.verifying_key(),
                    runtime,
                )?;
                store.commit(root, signer, frag)?;
                if maintain {
                    let (succinct, rank9) = storage::attach_fact_indexes(store, root)?;
                    let latest = store.attach(
                        root,
                        register_coordinates(health_attrs::node.id(), metadata::created_at.id()),
                    )?;
                    runtime.block_on(async {
                        storage::tolerate_own_lag(store.maintain_attached(succinct, signer).await)?;
                        storage::tolerate_own_lag(store.maintain_attached(rank9, signer).await)?;
                        storage::tolerate_own_lag(store.maintain_attached(latest, signer).await)?;
                        Ok::<(), anyhow::Error>(())
                    })?;
                }
                store.flush()?;
                Ok(())
            })
            .unwrap();
        report_id
    }

    fn publish_peer_report(
        storage: &Storage,
        peer_signer: &SigningKey,
        at: Epoch,
        maintain: bool,
    ) -> Id {
        publish_report_with_recorder(
            storage,
            Recorder::new(peer_signer.verifying_key()),
            at,
            maintain,
        )
    }

    fn publish_keyed_peer_report(
        storage: &Storage,
        peer_key: Principal,
        at: Epoch,
        maintain: bool,
    ) -> Id {
        publish_report_with_recorder(storage, Recorder::new_keyed(peer_key), at, maintain)
    }

    fn maintain_swarm_health(storage: &Storage) {
        storage
            .with_store(|store, signer, runtime| {
                let root = storage.open_collection_write(
                    store,
                    SWARM_HEALTH,
                    signer.verifying_key(),
                    runtime,
                )?;
                let (succinct, rank9) = storage::attach_fact_indexes(store, root)?;
                let latest = store.attach(
                    root,
                    register_coordinates(health_attrs::node.id(), metadata::created_at.id()),
                )?;
                runtime.block_on(async {
                    storage::tolerate_own_lag(store.maintain_attached(succinct, signer).await)?;
                    storage::tolerate_own_lag(store.maintain_attached(rank9, signer).await)?;
                    storage::tolerate_own_lag(store.maintain_attached(latest, signer).await)?;
                    Ok::<(), anyhow::Error>(())
                })?;
                store.flush()?;
                Ok(())
            })
            .unwrap();
    }

    fn sensed_ticks(storage: &Storage) -> Vec<(Id, Id)> {
        let facts = rules_facts(storage);
        let mut ticks: Vec<(Id, Id)> = find!(
            (tick: Id, report: Id),
            pattern!(&facts, [{ ?tick @
                rules::observed_under: _?watch,
                rules::latest_report: ?report,
                rules::silence_deadline: _?deadline,
            }])
        )
        .collect();
        ticks.sort();
        ticks
    }

    fn poll_rules_driver(storage: &Storage, at: Epoch) -> usize {
        storage
            .with_store(|store, signer, runtime| {
                let root =
                    storage.open_collection_write(store, RULES, signer.verifying_key(), runtime)?;
                let mut driver = CollectionDriver::new(
                    root,
                    ENVIRONMENT_ANCHOR,
                    signer.clone(),
                    Bounds {
                        firings: 64,
                        chunk: 32,
                        time: Duration::from_secs(5),
                    },
                );
                let step = driver.poll_at(store, nanos(at))?;
                runtime.block_on(storage::ensure_downstream(store, root, signer))?;
                store.flush()?;
                Ok(step.commits.len())
            })
            .unwrap()
    }

    fn demand_messages(storage: &Storage) -> Vec<(Id, String)> {
        demand_messages_with_recipient(storage)
            .into_iter()
            .map(|(ev, _, body)| (ev, body))
            .collect()
    }

    fn demand_messages_with_recipient(storage: &Storage) -> Vec<(Id, Id, String)> {
        storage
            .with_store(|store, signer, runtime| {
                let root = storage.open_collection_read(
                    store,
                    MESSAGE,
                    signer.verifying_key(),
                    runtime,
                )?;
                let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
                let facts: TribleSet = reader.collection_acquiring(root)?.view()?;
                let mut rows = Vec::new();
                for (event, zooid, body_handle) in find!(
                    (
                        event: Id,
                        zooid: Id,
                        body: Inline<inlineencodings::Handle<blobencodings::UTF8String>>
                    ),
                    pattern!(&facts, [{ _?m @
                        metadata::tag: KIND_MESSAGE_ID,
                        spawn_attrs::demand_event: ?event,
                        spawn_attrs::zooid: ?zooid,
                        msg_attrs::body: ?body,
                    }])
                ) {
                    let body = reader
                        .get::<View<str>, blobencodings::UTF8String>(body_handle)?
                        .to_string();
                    rows.push((event, zooid, body));
                }
                rows.sort();
                Ok(rows)
            })
            .unwrap()
    }

    fn rules_facts(storage: &Storage) -> TribleSet {
        storage
            .with_store(|store, signer, runtime| {
                let root =
                    storage.open_collection_read(store, RULES, signer.verifying_key(), runtime)?;
                let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
                Ok(reader.collection_acquiring(root)?.view()?)
            })
            .unwrap()
    }

    #[test]
    fn peer_silence_program_parses_and_is_weakly_acyclic() {
        let frag = program().unwrap();
        let analysis = analyze_rules(
            frag.facts(),
            [PEER_SILENCE_REVISION, KEYED_PEER_SILENCE_REVISION],
        )
        .unwrap();
        assert!(matches!(
            analysis.termination,
            TerminationVerdict::WeaklyAcyclic { .. }
        ));
    }

    #[test]
    fn observers_share_rank9_with_health_spawn_and_unrelated_facts() -> Result<()> {
        use crate::rules::{idle, schedule};

        let dir = tempfile::tempdir()?;
        let (storage, _, _, host) = setup_workspace(&dir, 11);
        let mut routes = storage.collection_routes().unwrap().clone();
        // Keep the spawner's Relations profile and route every role to it.
        let shared = routes[&RELATIONS];
        routes.values_mut().for_each(|root| *root = shared);
        let storage = storage.with_collections(routes);
        let spawn = Spawn::new(storage.clone(), LaunchConfig::under_home(dir.path()));
        let peer = SigningKey::from_bytes(&[22; 32]);
        let endpoint = HealthEndpoint::Legacy(peer.verifying_key().to_inline());
        let goal = Goals::with_storage(storage.clone()).add(
            "quiet work",
            AddOptions {
                status: "committed",
                persona: Some(WATCHER),
                ..Default::default()
            },
        )?;
        idle::install_brief(&storage, "idle brief", WATCHER, host, 60)?;
        install(&storage, "peer brief", WATCHER, host, 60, &[endpoint])?;
        let anchor = schedule::install(
            &storage,
            &schedule::ScheduleSpec {
                key: "shared".into(),
                cadence: "every 300s".parse()?,
                host,
                spawner: WATCHER.into(),
                name: None,
                brief: Some("scheduled brief".into()),
                provider: crate::spawn::Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: None,
            },
        )?;
        let now = crate::clock::now()?;
        let report = publish_peer_report(&storage, &peer, now, true);
        storage.with_store(|store, signer, runtime| {
            let root =
                storage.open_collection_read(store, RULES, signer.verifying_key(), runtime)?;
            // The test report publisher maintained health, but Goals also needs
            // its status register up to date on this same root.
            runtime.block_on(storage::ensure_downstream(store, root, signer))?;
            // Require a complete index here so fallback cannot mask a broken fixture.
            let indexed = storage::stored_facts_complete(&store.snapshot()?, root)?;
            assert!(environment_reading(&indexed)?.is_some());
            Ok(())
        })?;
        let later = now + hifitime::Duration::from_seconds(61.0);
        assert_eq!(idle::list(&storage, later)?, [goal.goal]);
        let status = list(&storage, later)?;
        assert_eq!(status.silent.len(), 1);
        assert_eq!(status.silent[0].report, report);
        let schedules = schedule::list(&storage, now)?;
        assert_eq!(schedules.len(), 1);
        assert_eq!(schedules[0].anchor, anchor);
        let mut watch = Observer::default();
        // Before the silence deadline, peer_silence defers tick publication and
        // retains the shared-collection frame with recheck_at armed.
        watch.observe(&spawn, host, now)?;
        assert!(matches!(watch.seen, Some((_, Some(_)))));
        assert!(watch.recheck_at.is_some());
        assert!(sensed_ticks(&storage).is_empty());
        // Once the deadline arrives, recheck_at wakes the observer, publishing
        // the observation invalidates the frame, and the next pass caches it.
        watch.observe(&spawn, host, later)?;
        assert!(watch.seen.is_none());
        watch.observe(&spawn, host, later)?;
        assert!(matches!(watch.seen, Some((_, Some(_)))));
        idle::Observer::default().observe(&spawn, host, now)?;
        schedule::Observer::default().observe(&spawn, host, now)?;
        crate::rules::read_scope(&storage, RULES, |facts, _| {
            assert!(exists!(pattern!(&facts, [
                { _?peer @ rules::latest_report: report },
                { _?idle @ rules::doing: goal.goal },
                { _?slot @ rules::scheduled_anchor: anchor },
            ])));
            Ok(())
        })?;

        // An unindexed occurrence committed after the index pass is NOT folded
        // transiently by ordinary reads, and causes the strict schedule observer
        // to refuse with IncompleteAttachedRead (suppressing duplicate retries)
        // until explicit bounded durable maintenance indexes it.
        let slot = &schedules[0];
        assert!(!schedule::list(&storage, slot.next_due_at)?[0].latest_due_submitted);
        storage.with_store(|store, signer, runtime| {
            let root =
                storage.open_collection_write(store, SPAWN, signer.verifying_key(), runtime)?;
            let occurrence = entity! {
                metadata::tag: crate::schemas::spawn::KIND_OCCURRENCE,
                spawn_attrs::zooid: slot.zooid,
                spawn_attrs::slot: slot.next_slot.as_str(),
            };
            store.commit(root, signer, occurrence)?;
            store.flush()?;
            let (_, residual) = storage::stored_facts_read(&store.snapshot()?, root)?;
            assert!(!residual.is_empty());
            Ok(())
        })?;
        // Ordinary read sees stored coverage only (no transient residual fold).
        assert!(!schedule::list(&storage, slot.next_due_at)?[0].latest_due_submitted);
        // Strict observer refuses with IncompleteAttachedRead instead of retrying.
        let err = schedule::Observer::default()
            .observe(&spawn, host, slot.next_due_at)
            .expect_err("unindexed occurrence must refuse strict schedule observer");
        assert!(err
            .downcast_ref::<storage::IncompleteAttachedRead>()
            .is_some());
        // After explicit bounded durable maintenance, the occurrence is durably
        // indexed and visible to ordinary reads.
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let root = storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
            let budget = triblespace::core::budget::Budget::SourceBytes(16 * 1024 * 1024);
            assert_eq!(
                writer.prepare_fact_indexes(root, budget)?,
                triblespace::core::budget::Progress::Complete
            );
            Ok(())
        })?;
        assert!(schedule::list(&storage, slot.next_due_at)?[0].latest_due_submitted);
        Ok(())
    }

    #[test]
    fn install_preserves_idle_and_refuses_self_watch_or_zero_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 11);
        let peer: HostKey = SigningKey::from_bytes(&[22; 32])
            .verifying_key()
            .to_inline();

        assert!(install(
            &storage,
            "watch brief",
            WATCHER,
            host,
            0,
            &[HealthEndpoint::Legacy(peer)]
        )
        .is_err());
        assert!(install(
            &storage,
            "watch brief",
            WATCHER,
            host,
            360,
            &[HealthEndpoint::Legacy(host)]
        )
        .is_err());

        crate::rules::idle::install_brief(&storage, "idle brief", WATCHER, host, 3600).unwrap();
        install(
            &storage,
            "peer watch brief",
            WATCHER,
            host,
            360,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();

        let facts = rules_facts(&storage);
        let env_id = environment_reading(&facts).unwrap().unwrap();
        assert!(exists!(pattern!(&facts, [
            { env_id @ environment::selects: crate::schemas::rules::IDLE_REVISION },
            { env_id @ environment::selects: PEER_SILENCE_REVISION },
        ])));
        assert!(crate::rules::idle::list(&storage, epoch_at_secs(1000)).is_ok());

        let peer2: HostKey = SigningKey::from_bytes(&[33; 32])
            .verifying_key()
            .to_inline();
        install(
            &storage,
            "peer watch brief",
            WATCHER,
            host,
            180,
            &[HealthEndpoint::Legacy(peer), HealthEndpoint::Legacy(peer2)],
        )
        .unwrap();
        let facts2 = rules_facts(&storage);
        assert_eq!(environment_reading(&facts2).unwrap().unwrap(), env_id);
        let (_, watch, _) = active_watch(&facts2, host).unwrap().unwrap();
        assert_eq!(watch.seconds, 180);
        assert_eq!(watch.peers.len(), 2);

        crate::rules::idle::install_brief(&storage, "idle brief", WATCHER, host, 1800).unwrap();
        let facts3 = rules_facts(&storage);
        let env3 = environment_reading(&facts3).unwrap().unwrap();
        assert!(exists!(pattern!(&facts3, [
            { env3 @ environment::selects: PEER_SILENCE_REVISION },
        ])));
        let (_, watch3, _) = active_watch(&facts3, host).unwrap().unwrap();
        assert_eq!(watch3.seconds, 180);
        assert_eq!(watch3.peers.len(), 2);
    }

    #[test]
    fn legacy_report_cannot_satisfy_keyed_watch_with_equal_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 42);
        let signer = SigningKey::from_bytes(&[53; 32]);
        let key: HostKey = signer.verifying_key().to_inline();
        let legacy = HealthEndpoint::Legacy(key);
        let keyed = HealthEndpoint::Keyed(Inline::new(key.raw));
        install(&storage, "both", WATCHER, host, 60, &[legacy, keyed]).unwrap();
        let (_, watch, at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        assert_eq!(watch.peers, BTreeSet::from([legacy, keyed]));
        let report = publish_peer_report(&storage, &signer, at, true);
        let status = list(
            &storage,
            epoch_at_secs(at.to_tai_seconds().ceil() as i64 + 61),
        )
        .unwrap();
        assert_eq!(status.never_reported, [keyed]);
        assert_eq!(status.silent.len(), 1);
        assert_eq!(status.silent[0].peer, legacy);
        assert_eq!(status.silent[0].report, report);
    }

    #[test]
    fn silence_replacement_dedup_recovery_rollback_and_incomplete_read() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 41);
        let peer_signer = SigningKey::from_bytes(&[52; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();
        let retired_signer = SigningKey::from_bytes(&[99; 32]);

        let _retired_report =
            publish_peer_report(&storage, &retired_signer, epoch_at_secs(10), true);

        install(
            &storage,
            "peer monitor brief",
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        // 1. Sol's 10:00 -> 10:05 -> 10:11 replacement case: superseded fresh
        // report R1 must incur zero tick writes and zero rule publications.
        let _r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        assert!(
            sensed_ticks(&storage).is_empty(),
            "fresh report R1 must not write a RULES tick before its deadline"
        );

        let r2 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 50), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 51)).unwrap();
        assert!(
            sensed_ticks(&storage).is_empty(),
            "fresh replacement R2 must not write a RULES tick before its deadline"
        );

        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 0);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert!(
            demand_messages(&storage).is_empty(),
            "replaced report R1 must not raise an alert when R2 is fresh"
        );
        assert!(list(&storage, epoch_at_secs(t0 + 60))
            .unwrap()
            .silent
            .is_empty());

        // 2. At t0 + 110, R2 really goes silent: recheck_at wakes obs to sense
        // R2, then the rule driver publishes the alert and obs raises.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 110)).unwrap();
        assert_eq!(sensed_ticks(&storage).len(), 1);
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 110)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 110)).unwrap();
        let msgs = demand_messages(&storage);
        assert_eq!(msgs.len(), 1, "expected exactly one silence demand");
        assert!(msgs[0].1.contains(&format!("{r2:x}")), "{}", msgs[0].1);
        let listed = list(&storage, epoch_at_secs(t0 + 110)).unwrap();
        assert_eq!(listed.silent.len(), 1);
        assert_eq!(listed.silent[0].peer, HealthEndpoint::Legacy(peer));
        assert_eq!(listed.silent[0].report, r2);
        assert!(listed.silent[0].open_alert.is_some());

        // 3. Cold restart of Observer must NOT duplicate alert or message.
        let mut restarted = Observer::default();
        restarted
            .observe(&spawn, host, epoch_at_secs(t0 + 115))
            .unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        // 4. Late-arriving still-stale report R2b must NOT spam a second alert.
        let _r2b = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 55), true);
        restarted
            .observe(&spawn, host, epoch_at_secs(t0 + 120))
            .unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 120)), 1);
        restarted
            .observe(&spawn, host, epoch_at_secs(t0 + 120))
            .unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            1,
            "late still-stale report during open outage must not re-page"
        );

        // 5. Recovery: peer reports fresh R3 at t0 + 130.
        let r3 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 130), true);
        restarted
            .observe(&spawn, host, epoch_at_secs(t0 + 130))
            .unwrap();
        let msgs = demand_messages(&storage);
        assert_eq!(
            msgs.len(),
            2,
            "expected one recovery demand after fresh report"
        );
        assert!(
            msgs.iter()
                .any(|(_, body)| body.contains("reporting fresh again")
                    && body.contains(&format!("{r3:x}"))),
            "{msgs:?}"
        );
        assert!(list(&storage, epoch_at_secs(t0 + 130))
            .unwrap()
            .silent
            .is_empty());

        let mut after_recovery = Observer::default();
        after_recovery
            .observe(&spawn, host, epoch_at_secs(t0 + 135))
            .unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);

        // 6. Clock rollback: R3's tick and alert are published at t0 + 190,
        // then observer runs with clock rolled back to t0 + 180 -> must NOT raise.
        Observer::default()
            .observe(&spawn, host, epoch_at_secs(t0 + 190))
            .unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 190)), 1);
        after_recovery
            .observe(&spawn, host, epoch_at_secs(t0 + 180))
            .unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            2,
            "clock rollback before deadline must suppress raising"
        );
        after_recovery
            .observe(&spawn, host, epoch_at_secs(t0 + 190))
            .unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            3,
            "recheck_at must fire once clock reaches deadline"
        );

        // 7. Incomplete SWARM_HEALTH read must refuse rather than infer silence.
        let _r4_unmaintained =
            publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 200), false);
        let mut fresh_obs = Observer::default();
        assert!(
            fresh_obs
                .observe(&spawn, host, epoch_at_secs(t0 + 260))
                .is_err(),
            "unmaintained SWARM_HEALTH commit must refuse as incomplete"
        );
        assert_eq!(demand_messages(&storage).len(), 3);
    }

    #[test]
    fn first_install_preserves_idle_deadline_and_concurrent_first_installs_converge() {
        // 1. Astra #1a / fb578eaa exact precision: idle installed at idle_at.0
        // with 60s timeout must be due at idle_at.0 + 60s exactly (and NOT due
        // 100ms earlier) even after peer_silence installs 1s later.
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 61);
        let peer: HostKey = SigningKey::from_bytes(&[62; 32])
            .verifying_key()
            .to_inline();

        let goal = Goals::with_storage(storage.clone())
            .add(
                "idle clock check",
                AddOptions {
                    status: "committed",
                    persona: Some(WATCHER),
                    ..Default::default()
                },
            )
            .unwrap();
        crate::rules::idle::install_brief(&storage, "idle brief", WATCHER, host, 60).unwrap();
        let idle_env_id = environment_reading(&rules_facts(&storage))
            .unwrap()
            .unwrap();
        let idle_at: (Epoch, Epoch) = find!(
            at: (Epoch, Epoch),
            pattern!(&rules_facts(&storage), [{ idle_env_id @ metadata::created_at: ?at }])
        )
        .next()
        .unwrap();

        std::thread::sleep(Duration::from_secs(1));
        install(
            &storage,
            "peer brief",
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();

        let just_before = idle_at.0 + hifitime::Duration::from_milliseconds(59_900.0);
        let exact_due = idle_at.0 + hifitime::Duration::from_seconds(60.0);
        assert!(
            !crate::rules::idle::list(&storage, just_before)
                .unwrap()
                .contains(&goal.goal),
            "goal must not be due 100ms before idle_at + 60s"
        );
        assert!(
            crate::rules::idle::list(&storage, exact_due)
                .unwrap()
                .contains(&goal.goal),
            "peer_silence install must not shift idle deadline past idle_at + 60s"
        );

        // 2. Astra #1b (no predecessor): concurrent first installs converge.
        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        let (s1, _, _, h1) = setup_workspace(&d1, 63);
        let (s2, _, _, h2) = setup_workspace(&d2, 64);
        install(
            &s1,
            "brief host 1",
            WATCHER,
            h1,
            60,
            &[HealthEndpoint::Legacy(h2)],
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        install(
            &s2,
            "brief host 2",
            WATCHER,
            h2,
            120,
            &[HealthEndpoint::Legacy(h1)],
        )
        .unwrap();
        let mut merged = rules_facts(&s1);
        merged += rules_facts(&s2);
        let sole_env = environment_reading(&merged).unwrap().unwrap();
        assert_eq!(
            sole_env,
            environment_reading(&rules_facts(&s1)).unwrap().unwrap()
        );
        assert_eq!(
            sole_env,
            environment_reading(&rules_facts(&s2)).unwrap().unwrap()
        );
        assert_eq!(active_watch(&merged, h1).unwrap().unwrap().1.seconds, 60);
        assert_eq!(active_watch(&merged, h2).unwrap().unwrap().1.seconds, 120);

        // 3. Astra #1b (shared predecessor): concurrent first installs converge.
        let p_dir = tempfile::tempdir().unwrap();
        let p1 = p_dir.path().join("h1.pile");
        let p2 = p_dir.path().join("h2.pile");
        let k1 = p_dir.path().join("h1.key");
        let k2 = p_dir.path().join("h2.key");
        let sk1 = triblespace::core::signing_key_file::init(&k1).unwrap();
        let sk2 = triblespace::core::signing_key_file::init(&k2).unwrap();
        let hk1: HostKey = sk1.verifying_key().to_inline();
        let hk2: HostKey = sk2.verifying_key().to_inline();
        let shared_policy = triblespace::core::collection::AdmissionPolicy::quorum(
            [sk1.verifying_key(), sk2.verifying_key()],
            1,
            None,
        )
        .unwrap();
        std::fs::File::create(&p1).unwrap();
        let mut pile = Pile::open(&p1).unwrap();
        let mut routes = BTreeMap::new();
        for (name, scope) in [
            ("rules", RULES),
            ("swarm-health", SWARM_HEALTH),
            ("relations", RELATIONS),
            ("message", MESSAGE),
            ("spawn", SPAWN),
            ("goals", crate::schemas::compass::DEFAULT_SCOPE_ID),
            ("orient-receipts", crate::schemas::orient::RECEIPTS_SCOPE_ID),
        ] {
            let col = pile
                .collection(
                    name,
                    triblespace::core::collection::CollectionPolicy::new(
                        shared_policy.clone(),
                        shared_policy.clone(),
                    ),
                )
                .unwrap();
            routes.insert(scope, col.handle());
        }
        pile.flush().unwrap();
        pile.close().unwrap();
        let st1 = Storage::new(p1.clone(), Some(k1)).with_collections(routes.clone());
        Relations::with_storage(st1.clone())
            .add(
                ProfileInput {
                    label: WATCHER.into(),
                    affinities: vec!["zooid".into()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        crate::rules::idle::install_brief(&st1, "shared idle", WATCHER, hk1, 3600).unwrap();
        std::fs::copy(&p1, &p2).unwrap();
        let st2 = Storage::new(p2, Some(k2)).with_collections(routes);
        st2.with_store(|store, signer, runtime| {
            for scope in [RELATIONS, RULES] {
                let root =
                    st2.open_collection_read(store, scope, signer.verifying_key(), runtime)?;
                runtime.block_on(storage::ensure_downstream(store, root, signer))?;
            }
            store.flush()?;
            Ok(())
        })
        .unwrap();

        install(
            &st1,
            "peer watch 1",
            WATCHER,
            hk1,
            60,
            &[HealthEndpoint::Legacy(hk2)],
        )
        .unwrap();
        std::thread::sleep(Duration::from_millis(20));
        install(
            &st2,
            "peer watch 2",
            WATCHER,
            hk2,
            90,
            &[HealthEndpoint::Legacy(hk1)],
        )
        .unwrap();
        let mut merged_pred = rules_facts(&st1);
        merged_pred += rules_facts(&st2);
        let sole_pred = environment_reading(&merged_pred).unwrap().unwrap();
        assert_eq!(
            sole_pred,
            environment_reading(&rules_facts(&st1)).unwrap().unwrap()
        );
        assert_eq!(
            sole_pred,
            environment_reading(&rules_facts(&st2)).unwrap().unwrap()
        );
        assert_eq!(
            active_watch(&merged_pred, hk1).unwrap().unwrap().1.seconds,
            60
        );
        assert_eq!(
            active_watch(&merged_pred, hk2).unwrap().unwrap().1.seconds,
            90
        );
    }

    #[test]
    fn watch_edit_does_not_falsely_recover_stale_backlog_report() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 71);
        let peer_signer = SigningKey::from_bytes(&[72; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();

        install(
            &storage,
            "monitor A",
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        let _a = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        let _b = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 10), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 180)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        install(
            &storage,
            "monitor A",
            WATCHER,
            host,
            61,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        let (_, _, edited_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let check_t = (edited_at.to_tai_seconds().ceil() as i64 + 1).max(t0 + 241);
        obs.observe(&spawn, host, epoch_at_secs(check_t)).unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            1,
            "editing watch must not treat stale backlog report B as fresh recovery"
        );
        assert!(
            read_warning_ledger(&storage, &rules_facts(&storage), host, false)
                .unwrap()
                .open
                .contains_key(&HealthEndpoint::Legacy(peer)),
            "open warning must remain open after watch edit with only stale backlog"
        );

        let _c = publish_peer_report(&storage, &peer_signer, epoch_at_secs(check_t), true);
        obs.observe(&spawn, host, epoch_at_secs(check_t + 1))
            .unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);
        assert!(
            !read_warning_ledger(&storage, &rules_facts(&storage), host, false)
                .unwrap()
                .open
                .contains_key(&HealthEndpoint::Legacy(peer))
        );
    }

    #[test]
    fn list_is_purely_read_only_and_appends_zero_pile_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 81);
        let peer_signer = SigningKey::from_bytes(&[82; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();
        let pile_path = dir.path().join("test.pile");

        install(
            &storage,
            "ro monitor",
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();

        let before_empty = std::fs::read(&pile_path).unwrap();
        let status_empty = list(&storage, epoch_at_secs(10_000)).unwrap();
        let after_empty = std::fs::read(&pile_path).unwrap();
        assert_eq!(
            before_empty, after_empty,
            "list() mutated pile on empty SWARM_HEALTH"
        );
        assert!(status_empty.installed);
        assert_eq!(
            status_empty.never_reported,
            vec![HealthEndpoint::Legacy(peer)]
        );

        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;
        let _r = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let before_pop = std::fs::read(&pile_path).unwrap();
        let status_pop = list(&storage, epoch_at_secs(t0 + 100)).unwrap();
        let after_pop = std::fs::read(&pile_path).unwrap();
        assert_eq!(
            before_pop, after_pop,
            "list() mutated pile on populated SWARM_HEALTH"
        );
        assert_eq!(status_pop.silent.len(), 1);
    }

    #[test]
    fn message_only_survives_brief_swap_recovery_interrupt_and_second_outage() {
        check_interrupted_recovery(false);
    }

    #[test]
    fn shared_message_and_spawn_recover_after_message_only() {
        check_interrupted_recovery(true);
    }

    fn check_interrupted_recovery(shared: bool) {
        // Covers Astra fb578eaa + 09a8de10 and Pisib + Tamog 27a098ea:
        // 1. Warning Message committed directly (no RAISED record exists), watch
        //    brief changed A -> B -> same stale report does NOT warn B.
        // 2. Monitor A placed at rest; interrupt_next_demand() interrupts
        //    recovery AFTER recovery Message commits and BEFORE placement ->
        //    storage closed & reopened with a DIFFERENT fresh report R_fresh2 ->
        //    Monitor A gets placed on host with EXACTLY ONE recovery Message
        //    total, and Monitor B receives zero messages.
        // 3. After recovery, R_fresh2 goes stale past the next silence deadline ->
        //    a SECOND warning is raised cleanly (not suppressed by earlier alert).
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 91);
        let (storage, spawn) = if shared {
            let mut routes = storage.collection_routes().unwrap().clone();
            routes.insert(MESSAGE, routes[&SPAWN]);
            let storage = storage.with_collections(routes);
            let spawn = Spawn::new(storage.clone(), LaunchConfig::under_home(dir.path()));
            (storage, spawn)
        } else {
            (storage, spawn)
        };
        let peer_signer = SigningKey::from_bytes(&[92; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();

        let brief_a = "monitor A brief";
        let brief_b = "monitor B brief";
        let (_, zooid_a, handle_a) = crate::spawn::spawn_core(brief_a).unwrap();
        let (_, zooid_b, _) = crate::spawn::spawn_core(brief_b).unwrap();
        let name_a = crate::spawn::name_for(handle_a);

        install(
            &storage,
            brief_a,
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        let _r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);

        // Issue warning directly via observer (writes only Message + Spawn; no RAISED in RULES).
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        let msgs = demand_messages_with_recipient(&storage);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1, zooid_a);

        // Swap watch brief A -> B while warning is open; re-observing the same
        // stale report must NOT warn Monitor B.
        install(
            &storage,
            brief_b,
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        let mut obs_after_swap = Observer::default();
        obs_after_swap
            .observe(&spawn, host, epoch_at_secs(t0 + 62))
            .unwrap();
        assert_eq!(
            demand_messages_with_recipient(&storage).len(),
            1,
            "changing brief A->B must not send a second warning to B"
        );

        // Rest Monitor A, then interrupt recovery AFTER its Message commits and
        // BEFORE its SPAWN placement commits (Astra 09a8de10).
        spawn
            .despawn(&DespawnRequest {
                name: name_a.clone(),
                persona: WATCHER.into(),
                reason: None,
                report: None,
            })
            .unwrap();
        let _r_fresh1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 70), true);
        crate::spawn::declaration::interrupt_next_demand();
        let err = obs_after_swap
            .observe(&spawn, host, epoch_at_secs(t0 + 71))
            .unwrap_err();
        assert!(
            err.to_string().contains("interrupted after demand message"),
            "{err:#}"
        );
        // Recovery Message committed (total 2), but Monitor A is still at Rest!
        assert_eq!(demand_messages_with_recipient(&storage).len(), 2);
        let view_interrupted = spawn.show(&name_a).unwrap();
        assert_eq!(
            view_interrupted.declared.heads[0].single_place().unwrap(),
            Place::Rest,
            "Monitor A should still be at Rest immediately after interrupted recovery"
        );

        // Close & reopen storage with a fresh Observer when R_fresh2 (at t0+80)
        // is ALREADY 61s old / stale at t0 + 141 (Astra dcaf20e6): completing
        // the already-written recovery demand placement must NOT depend on
        // current freshness!
        storage.close().unwrap();
        let _r_fresh2 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 80), true);
        let mut resumed = Observer::default();
        resumed
            .observe(&spawn, host, epoch_at_secs(t0 + 141))
            .unwrap();

        let final_msgs = demand_messages_with_recipient(&storage);
        assert_eq!(
            final_msgs.len(),
            2,
            "retrying interrupted recovery with a newer fresh report must emit zero duplicate Messages"
        );
        assert!(
            final_msgs.iter().all(|(_, z, _)| *z == zooid_a),
            "Monitor B must never receive an unexplained recovery"
        );
        assert!(final_msgs.iter().all(|(_, z, _)| *z != zooid_b));
        let view_resumed = spawn.show(&name_a).unwrap();
        assert_eq!(
            view_resumed.declared.heads[0].single_place().unwrap(),
            Place::Host(host),
            "retry must complete Monitor A's placement onto host"
        );

        // 3. Second outage (Pisib 27a098ea): let R_fresh2 go stale past its
        // silence deadline -> a new warning MUST be raised (not suppressed)!
        // Note: watch is now brief_b (installed around wall-clock now), so
        // advance past max(R_fresh2, watch_b_installed) + 60s.
        let (_, _, watch_b_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let next_due = (watch_b_at.to_tai_seconds().ceil() as i64).max(t0 + 80) + 65;
        resumed
            .observe(&spawn, host, epoch_at_secs(next_due))
            .unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(next_due)), 1);
        resumed
            .observe(&spawn, host, epoch_at_secs(next_due))
            .unwrap();
        let after_second = demand_messages_with_recipient(&storage);
        assert_eq!(
            after_second.len(),
            3,
            "second outage after recovery must raise a new warning, not be suppressed"
        );
        assert!(
            after_second.iter().any(|(_, z, _)| *z == zooid_b),
            "new outage under updated watch B must warn Monitor B"
        );
    }

    #[test]
    fn foreign_placement_does_not_suppress_later_warning() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 101);
        let peer_signer = SigningKey::from_bytes(&[102; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();
        let foreign_host: HostKey = SigningKey::from_bytes(&[103; 32])
            .verifying_key()
            .to_inline();
        let brief = "shared monitor brief";
        let (_, zooid, _) = crate::spawn::spawn_core(brief).unwrap();
        let name = crate::spawn::name_for(crate::spawn::text_handle(brief));

        spawn
            .spawn(&SpawnRequest {
                brief: Some(brief.into()),
                name: None,
                place: PlaceWish::At(Place::Host(foreign_host)),
                declare: DeclareWish::default(),
                spawner: WATCHER.into(),
                occurrence: None,
            })
            .unwrap();

        install(
            &storage,
            brief,
            WATCHER,
            host,
            60,
            &[HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        let _r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();

        assert!(demand_messages(&storage).is_empty());
        assert!(
            read_warning_ledger(&storage, &rules_facts(&storage), host, false)
                .unwrap()
                .open
                .is_empty(),
            "foreign placement returning Ok(()) without Message must not record an open warning"
        );

        spawn
            .despawn(&DespawnRequest {
                name,
                persona: WATCHER.into(),
                reason: None,
                report: None,
            })
            .unwrap();
        let _r2 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 5), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 70)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 70)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 70)).unwrap();

        let msgs = demand_messages_with_recipient(&storage);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1, zooid);
        assert!(
            read_warning_ledger(&storage, &rules_facts(&storage), host, false)
                .unwrap()
                .open
                .contains_key(&HealthEndpoint::Legacy(peer))
        );
    }

    #[test]
    fn deferred_sensing_multi_peer_earliest_wakeup_and_healthy_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 111);
        let peer_a_signer = SigningKey::from_bytes(&[112; 32]);
        let peer_a = HealthEndpoint::Legacy(peer_a_signer.verifying_key().to_inline());
        let peer_b_signer =
            triblespace::core::signing::Signer::ml_dsa_44_from_seed(&[113; 32]).unwrap();
        let peer_b_key = peer_b_signer.public_key().get_handle();
        let peer_b = HealthEndpoint::Keyed(peer_b_key);

        install(
            &storage,
            "multi-peer monitor",
            WATCHER,
            host,
            60,
            &[peer_a, peer_b],
        )
        .unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        // Peer B reports at t0 + 20 (deadline t0 + 80), then Peer A reports an
        // earlier timestamp t0 (deadline t0 + 60): recheck_at must move earlier
        // to min(t0 + 80, t0 + 60) = t0 + 60 with zero ticks written.
        let r_b1 = publish_keyed_peer_report(&storage, peer_b_key, epoch_at_secs(t0 + 20), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 21)).unwrap();
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 80))));
        assert!(sensed_ticks(&storage).is_empty());

        let r_a1 = publish_peer_report(&storage, &peer_a_signer, epoch_at_secs(t0), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 22)).unwrap();
        // Second call with unchanged frames arms self.watch and watched_at.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 23)).unwrap();
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 60))));
        assert!(sensed_ticks(&storage).is_empty());

        // Still before earliest deadline -> fast path skips, zero ticks, zero rules.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 59)).unwrap();
        assert!(sensed_ticks(&storage).is_empty());
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 100)), 0);

        // At t0 + 60, recheck_at wakes obs for Peer A ONLY; Peer B remains unsensed
        // and recheck_at advances to Peer B's deadline (t0 + 80).
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        let ticks = sensed_ticks(&storage);
        assert_eq!(ticks.len(), 1, "only Peer A should be sensed at t0 + 60");
        assert_eq!(ticks[0].1, r_a1);
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 80))));

        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        let msgs = demand_messages(&storage);
        assert_eq!(msgs.len(), 1, "only Peer A should raise at t0 + 60");
        assert!(msgs[0].1.contains(&format!("{r_a1:x}")), "{}", msgs[0].1);
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 80))));

        // Peer B publishes a healthy replacement r_b2 at t0 + 70 (deadline t0 + 130):
        // r_b1 never writes a tick and never triggers a rule publication at t0 + 80.
        let r_b2 = publish_keyed_peer_report(&storage, peer_b_key, epoch_at_secs(t0 + 70), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 71)).unwrap();
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 130))));
        assert_eq!(sensed_ticks(&storage).len(), 1);
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 80)), 0);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 80)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);
        assert!(
            sensed_ticks(&storage).iter().all(|(_, rep)| *rep != r_b1),
            "superseded healthy report r_b1 must never be sensed"
        );

        // At t0 + 130, Peer B goes silent while Peer A's alert is still open:
        // recheck_at wakes obs, senses r_b2, and raises Peer B without re-paging Peer A.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 130)).unwrap();
        let ticks_after = sensed_ticks(&storage);
        assert_eq!(ticks_after.len(), 2);
        assert!(ticks_after.iter().any(|(_, rep)| *rep == r_b2));
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 130)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 130)).unwrap();
        let msgs_after = demand_messages(&storage);
        assert_eq!(
            msgs_after.len(),
            2,
            "Peer B should raise without re-paging Peer A"
        );
        assert!(
            msgs_after
                .iter()
                .any(|(_, body)| body.contains(&format!("{r_b2:x}"))),
            "{msgs_after:?}"
        );
    }

    #[test]
    fn deferred_sensing_clock_rollback_and_incomplete_read_retry() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 121);
        let peer_signer = SigningKey::from_bytes(&[122; 32]);
        let peer = HealthEndpoint::Legacy(peer_signer.verifying_key().to_inline());

        install(&storage, "rollback monitor", WATCHER, host, 60, &[peer]).unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        // 1. Clock rollback BEFORE deadline while self.watch is armed.
        let r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 10)).unwrap();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 11)).unwrap();
        assert_eq!(obs.watched_at, Some(nanos(epoch_at_secs(t0 + 11))));
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 60))));

        // Roll back to t0 + 5: must not sense, must retain recheck_at = t0 + 60.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 5)).unwrap();
        assert_eq!(obs.watched_at, Some(nanos(epoch_at_secs(t0 + 5))));
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 60))));
        assert!(sensed_ticks(&storage).is_empty());

        // Advance to t0 + 59 -> still before deadline; at t0 + 60 -> senses and raises.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 59)).unwrap();
        assert!(sensed_ticks(&storage).is_empty());
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(sensed_ticks(&storage).len(), 1);
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        // 2. Recover with r2 at t0 + 70 (deadline t0 + 130), then simulate
        // tick + alert already published at t0 + 130 while obs rolls back to t0 + 120.
        let _r2 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 70), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 71)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 72)).unwrap();

        Observer::default()
            .observe(&spawn, host, epoch_at_secs(t0 + 130))
            .unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 130)), 1);

        // Rollback to t0 + 120 sees the new RULES frame with alert present,
        // suppresses raising, and keeps recheck_at = t0 + 130.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 120)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 130))));
        obs.observe(&spawn, host, epoch_at_secs(t0 + 125)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);

        // Reaching t0 + 130 wakes via recheck_at and raises the existing alert.
        obs.observe(&spawn, host, epoch_at_secs(t0 + 130)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 3);

        // 3. Earlier retry wakeup on IncompleteAttachedRead: recover with r3 at
        // t0 + 140 (deadline t0 + 200), then publish unmaintained r4 at t0 + 150.
        let _r3 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 140), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 141)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 4);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 142)).unwrap();
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 200))));

        let r4 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 150), false);
        let err = obs
            .observe(&spawn, host, epoch_at_secs(t0 + 151))
            .unwrap_err();
        assert!(
            err.chain()
                .any(|c| c.is::<crate::storage::IncompleteAttachedRead>()),
            "expected IncompleteAttachedRead, got {err:#}"
        );
        assert!(
            obs.retry.is_none(),
            "IncompleteAttachedRead must not arm the 30s error backoff"
        );

        // Once SWARM_HEALTH catches up, the immediate next observe() (still
        // well before t0 + 200) must retry right away and advance recheck_at to
        // r4's deadline t0 + 210 without sensing r3 at t0 + 200.
        maintain_swarm_health(&storage);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 152)).unwrap();
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 210))));
        obs.observe(&spawn, host, epoch_at_secs(t0 + 200)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 200)), 0);
        assert_eq!(demand_messages(&storage).len(), 4);

        // 4. Fresh report arriving after an alert already exists for r4 at t0 + 210
        // cancels raising via the fresh SWARM_HEALTH read.
        Observer::default()
            .observe(&spawn, host, epoch_at_secs(t0 + 210))
            .unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 210)), 1);
        let _r5 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 209), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 210)).unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            4,
            "fresh report r5 must suppress raising r4's alert"
        );
        assert_eq!(obs.recheck_at, Some(nanos(epoch_at_secs(t0 + 269))));
        let _ = (r1, r4);
    }
}
