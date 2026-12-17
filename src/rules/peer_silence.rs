//! Peer-silence observer and consumer for the workspace's stored Avalanche rule.
//!
//! Each node already publishes periodic health observations into `SWARM_HEALTH`.
//! This module turns an observing host's watch configuration into declarative
//! observations (`observed_peer`, `latest_report`, `silence_deadline`) inside
//! `RULES`. The node's existing `CollectionDriver` evaluates `peer_silence.rules`
//! against `CLOCK_ELAPSED(?deadline, ?deadline)` and wakes at `next_deadline()`
//! with zero per-tick writes.
//!
//! A concluded alert means "deadline passed since report R" — a monotone fact
//! that stays true even if a newer report arrived before expiry. Before raising
//! or clearing an alert, the consumer re-reads the current complete
//! `SWARM_HEALTH` view (its maintained `Rank9` and `LwwRegisterBlob` indexes)
//! and never infers silence from an incomplete read. When a watched peer is
//! still silent, the observing host records an explicit `KIND_PEER_SILENCE_RAISED`
//! observation and wakes its configured fixed-brief zooid via `spawn.demand`;
//! when a previously alerted peer reports fresh again, it records
//! `KIND_PEER_SILENCE_RECOVERED` and notifies that same recipient once.

use std::collections::{BTreeMap, BTreeSet};

use anybytes::View;
use anyhow::{bail, ensure, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::lww_register::{
    LwwIndex, LwwRegisterBlob, REGISTER_COORDINATES_MAPPING_V1,
};
use triblespace::core::collection::{
    attached_to, AttachedSnapshot, Collection, CollectionAttachment, CollectionSnapshotExt,
    CollectionStoreExt, Cover,
};
use triblespace::core::metadata;
use triblespace::core::query::register::{sole, ObservationOrder, Resolution};
use triblespace::core::reactive::{collection::schema as environment, text};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::schemas::archive::archive as author;
use crate::schemas::message::{DEFAULT_SCOPE_ID as MESSAGE, KIND_MESSAGE_ID};
use crate::schemas::rules::{
    rules, DEFAULT_SCOPE_ID as RULES, ENVIRONMENT_ANCHOR, KIND_PEER_SILENCE_RAISED,
    KIND_PEER_SILENCE_RECOVERED, KIND_PEER_SILENCE_WATCH, PEER_SILENCE_REVISION,
};
use crate::schemas::spawn::spawn as placement;
use crate::schemas::swarm_health::{
    self as health_schema, attrs as health_attrs, DEFAULT_SCOPE_ID as SWARM_HEALTH,
};
use crate::spawn::{HostKey, Spawn};
use crate::storage::{self, AcquiringReader, Storage};

#[derive(Clone, PartialEq, Eq)]
struct WatchConfig {
    brief: crate::spawn::TextHandle,
    spawner: Id,
    host: HostKey,
    seconds: u64,
    peers: BTreeSet<HostKey>,
}

/// One watched peer that is currently past its silence deadline.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SilentPeer {
    pub peer: HostKey,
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
    pub never_reported: Vec<HostKey>,
}

fn environment_reading(facts: &TribleSet) -> Result<Option<Id>> {
    let candidates = find!(id: Id, pattern!(facts, [
        { ?id @ environment::reading_of: ENVIRONMENT_ANCHOR }
    ]));
    match sole(
        &ObservationOrder::new(facts, metadata::supersedes.id()),
        candidates,
    ) {
        Resolution::Empty => Ok(None),
        Resolution::Sole(id) => Ok(Some(id)),
        Resolution::Fork(_) => bail!("forked Rules reading, peer-silence watch disabled"),
    }
}

fn active_watch(facts: &TribleSet, host: HostKey) -> Result<Option<(Id, WatchConfig, Epoch)>> {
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
    let peers: BTreeSet<HostKey> = find!(
        peer: HostKey,
        pattern!(facts, [{ id @ rules::watched_peer: ?peer }])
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
        ("latest_report", rules::latest_report.id()),
        ("silence_deadline", rules::silence_deadline.id()),
        ("silent_peer", rules::silent_peer.id()),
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
/// Selects `PEER_SILENCE_REVISION` in `ENVIRONMENT_ANCHOR` once if absent
/// (preserving all existing revisions and `rules::idle` attributes on the
/// reading), and publishes a per-host `KIND_PEER_SILENCE_WATCH` register entry.
/// Passing an empty `peers` slice disarms peer-silence alerts on this host
/// without disturbing other hosts or `rules::idle`.
pub fn install(
    storage: &Storage,
    brief: &str,
    spawner: &str,
    host: HostKey,
    seconds: u64,
    peers: &[HostKey],
) -> Result<()> {
    ensure!(seconds > 0, "peer-silence interval must be positive");
    let watched: BTreeSet<HostKey> = peers.iter().copied().collect();
    ensure!(
        !watched.contains(&host),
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
    storage.with_store(|store, signer, runtime| {
        let local: HostKey = signer.verifying_key().to_inline();
        ensure!(local == host, "install on the designated host");
        let root = storage.open_collection_write(store, RULES, signer.verifying_key(), runtime)?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let facts: TribleSet = reader.collection_acquiring(root)?.view()?;

        let previous_env = environment_reading(&facts)?;
        let rule_selected = previous_env.is_some_and(|env_id| {
            exists!(pattern!(&facts, [
                { env_id @ environment::selects: PEER_SILENCE_REVISION }
            ]))
        });
        let previous_watch = active_watch(&facts, host)?;
        let watch_unchanged = previous_watch
            .as_ref()
            .is_some_and(|(_, current, _)| *current == desired);
        if rule_selected && watch_unchanged {
            return Ok(());
        }

        let mut fragment = Fragment::empty();
        let now_point = crate::clock::point_now()?;
        if !rule_selected {
            fragment += program()?;
            let mut revisions = vec![PEER_SILENCE_REVISION];
            let mut prev_created_at: Option<Inline<inlineencodings::NsTAIInterval>> = None;
            let mut prev_zooid = None;
            let mut prev_under = None;
            let mut prev_brief = None;
            let mut prev_spawner = None;
            let mut prev_host = None;
            let mut prev_idle_seconds = None;
            if let Some(env_id) = previous_env {
                revisions.extend(find!(
                    rev: Id,
                    pattern!(&facts, [{ env_id @ environment::selects: ?rev }])
                ));
                prev_created_at = find!(
                    at: Inline<inlineencodings::NsTAIInterval>,
                    pattern!(&facts, [{ env_id @ metadata::created_at: ?at }])
                )
                .next();
                prev_zooid =
                    find!(z: Id, pattern!(&facts, [{ env_id @ placement::zooid: ?z }])).next();
                prev_under =
                    find!(u: Id, pattern!(&facts, [{ env_id @ placement::under: ?u }])).next();
                prev_brief = find!(
                    b: crate::spawn::TextHandle,
                    pattern!(&facts, [{ env_id @ placement::brief: ?b }])
                )
                .next();
                prev_spawner =
                    find!(a: Id, pattern!(&facts, [{ env_id @ author::author: ?a }])).next();
                prev_host = find!(
                    h: HostKey,
                    pattern!(&facts, [{ env_id @ placement::host: ?h }])
                )
                .next();
                prev_idle_seconds = find!(
                    s: u64,
                    pattern!(&facts, [{ env_id @ rules::idle_seconds: ?s }])
                )
                .next();
            }
            // Inherit the predecessor reading's created_at (or omit it when no
            // predecessor exists) so idle's activation clock is never reset and
            // concurrent first installs converge on the same shared reading ID.
            fragment += entity! {
                environment::reading_of: ENVIRONMENT_ANCHOR,
                environment::selects*: revisions,
                metadata::supersedes?: previous_env,
                metadata::created_at?: prev_created_at,
                placement::zooid?: prev_zooid,
                placement::under?: prev_under,
                placement::brief?: prev_brief,
                author::author?: prev_spawner,
                placement::host?: prev_host,
                rules::idle_seconds?: prev_idle_seconds,
            };
        }
        if !watch_unchanged {
            fragment.put::<blobencodings::UTF8String, _>(brief.to_owned());
            let prev_watch_id = previous_watch.map(|(id, _, _)| id);
            let watched_vec: Vec<HostKey> = desired.peers.iter().copied().collect();
            fragment += entity! {
                metadata::tag: KIND_PEER_SILENCE_WATCH,
                placement::host: desired.host,
                placement::brief: desired.brief,
                author::author: desired.spawner,
                rules::peer_silence_seconds: desired.seconds,
                rules::watched_peer*: watched_vec,
                metadata::supersedes?: prev_watch_id,
                metadata::created_at: now_point,
            };
        }
        store.commit(root, signer, fragment)?;
        store.flush()?;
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
fn latest_peer_reports(storage: &Storage) -> Result<BTreeMap<HostKey, (Id, Epoch)>> {
    storage.with_store(|store, signer, runtime| {
        let key = signer.verifying_key();
        let source = storage.open_collection_read(store, SWARM_HEALTH, key, runtime)?;
        let reader = AcquiringReader::new(
            store
                .snapshot()
                .context("freeze swarm_health facts and latest register")?,
            runtime.clone(),
        );
        let facts = storage::stored_facts_complete(&reader, source)?;
        let expected_coords = (health_attrs::node.id(), metadata::created_at.id());
        let empty_parent = Fragment::empty();
        let mut best_latest: Option<AttachedSnapshot<_, LwwRegisterBlob>> = None;
        for attached in attached_to(&reader, source.handle())
            .map_err(|error| anyhow::anyhow!("list swarm_health attachments: {error}"))?
        {
            if attached.algorithm != Some(REGISTER_COORDINATES_MAPPING_V1) {
                continue;
            }
            let Ok(col) = Collection::<LwwRegisterBlob>::open(&reader, attached.handle) else {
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
                .admitted(&reader)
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
        let mut by_peer: BTreeMap<HostKey, (Id, Epoch)> = BTreeMap::new();
        for (report, _node, endpoint, created) in find!(
            (report: Id, node: Id, endpoint: HostKey, created: (Epoch, Epoch)),
            and!(
                latest.has(report),
                pattern!(&facts, [
                    { ?report @
                        metadata::tag: &health_schema::KIND_REPORT,
                        health_attrs::node: ?node,
                        metadata::created_at: ?created,
                    },
                    { ?node @ health_attrs::endpoint: ?endpoint },
                ])
            )
        ) {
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
    })
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct OpenRaised {
    alert: Id,
    report: Id,
    brief: crate::spawn::TextHandle,
    spawner: Id,
}

/// Unrecovered `KIND_PEER_SILENCE_RAISED` alerts recorded by `host` in `RULES`,
/// retaining the exact monitor `(brief, spawner)` that was warned.
fn open_raised_alerts(facts: &TribleSet, host: HostKey) -> BTreeMap<HostKey, Vec<OpenRaised>> {
    let mut recovered: BTreeSet<(HostKey, Id)> = BTreeSet::new();
    for (peer, alert) in find!(
        (peer: HostKey, alert: Id),
        pattern!(facts, [{ _?rec @
            metadata::tag: KIND_PEER_SILENCE_RECOVERED,
            placement::host: host,
            rules::silent_peer: ?peer,
            rules::raised_alert: ?alert,
        }])
    ) {
        recovered.insert((peer, alert));
    }
    let mut open: BTreeMap<HostKey, Vec<OpenRaised>> = BTreeMap::new();
    for (peer, alert, report, brief, spawner) in find!(
        (
            peer: HostKey,
            alert: Id,
            report: Id,
            brief: crate::spawn::TextHandle,
            spawner: Id
        ),
        pattern!(facts, [{ _?raised @
            metadata::tag: KIND_PEER_SILENCE_RAISED,
            placement::host: host,
            rules::silent_peer: ?peer,
            rules::raised_alert: ?alert,
            rules::latest_report: ?report,
            placement::brief: ?brief,
            author::author: ?spawner,
        }])
    ) {
        if !recovered.contains(&(peer, alert)) {
            open.entry(peer).or_default().push(OpenRaised {
                alert,
                report,
                brief,
                spawner,
            });
        }
    }
    for alerts in open.values_mut() {
        alerts.sort();
        alerts.dedup();
    }
    open
}

fn demand_message_exists(storage: &Storage, event: Id, zooid: Id) -> Result<bool> {
    storage.with_store(|store, signer, runtime| {
        let root = storage.open_collection_read(store, MESSAGE, signer.verifying_key(), runtime)?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let messages: TribleSet = reader.collection_acquiring(root)?.view()?;
        Ok(exists!(pattern!(&messages, [{ _?id @
            metadata::tag: KIND_MESSAGE_ID,
            placement::demand_event: event,
            placement::zooid: zooid,
        }])))
    })
}

fn read_rules_text(storage: &Storage, handle: crate::spawn::TextHandle) -> Result<String> {
    storage.with_store(|store, signer, runtime| {
        let _ = storage.open_collection_read(store, RULES, signer.verifying_key(), runtime)?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        Ok(reader
            .get::<View<str>, blobencodings::UTF8String>(handle)?
            .to_string())
    })
}

fn routes_ready(storage: &Storage) -> bool {
    storage
        .collection_routes()
        .is_none_or(|routes| routes.contains_key(&RULES) && routes.contains_key(&SWARM_HEALTH))
}

/// Current silent peers for this host's installed watch. Recheck before acting;
/// no historical conclusion is authority by itself.
pub fn list(storage: &Storage, now: Epoch) -> Result<WatchStatus> {
    if !routes_ready(storage) {
        return Ok(WatchStatus::default());
    }
    let loaded = storage.with_store(|store, signer, runtime| {
        let key = signer.verifying_key();
        let host: HostKey = key.to_inline();
        let root = storage.open_collection_read(store, RULES, key, runtime)?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let facts: TribleSet = reader.collection_acquiring(root)?.view()?;
        let watch = active_watch(&facts, host)?;
        Ok((host, facts, watch))
    })?;
    let (host, facts, Some((_, watch, installed_at))) = loaded else {
        return Ok(WatchStatus::default());
    };
    if watch.peers.is_empty() {
        return Ok(WatchStatus {
            installed: true,
            ..WatchStatus::default()
        });
    }
    let reports = latest_peer_reports(storage)?;
    let open = open_raised_alerts(&facts, host);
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
            let open_alert = open
                .get(&peer)
                .and_then(|alerts| alerts.first().map(|raised| raised.alert));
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
/// rollback recheck deadline survive an observation.
#[derive(Default)]
pub struct Observer {
    seen: Option<(Frame, Option<Frame>)>,
    spawn_frame: Option<Frame>,
    recheck_at: Option<i128>,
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
            .is_err()
            .then(|| std::time::Instant::now() + std::time::Duration::from_secs(30));
        result
    }

    fn step(&mut self, spawn: &Spawn, host: HostKey, now: Epoch) -> Result<()> {
        let storage = spawn.storage();
        if !routes_ready(storage) {
            return Ok(());
        }
        let changed = storage.with_store(|store, signer, runtime| {
            let key = signer.verifying_key();
            let local: HostKey = key.to_inline();
            if local != host {
                return Ok(None);
            }
            let root = storage.open_collection_read(store, RULES, key, runtime)?;
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let selected = reader.collection_acquiring(root)?;
            let frame = selected.cover().clone();
            let same = self.seen.as_ref().filter(|(old, _)| *old == frame);
            if matches!(same, Some((_, None))) {
                return Ok(None);
            }
            let mut frame_for = |scope| -> Result<Frame> {
                let col = storage.open_collection_read(store, scope, key, runtime)?;
                Ok(reader.collection_acquiring(col)?.cover().clone())
            };
            let mut health = None;
            if let Some((_, Some(old))) = same {
                let current = frame_for(SWARM_HEALTH)?;
                if *old == current && self.recheck_at.is_none_or(|at| nanos(now) < at) {
                    match &self.spawn_frame {
                        None => return Ok(None),
                        Some(previous) => {
                            if &frame_for(crate::schemas::spawn::DEFAULT_SCOPE_ID)? == previous {
                                return Ok(None);
                            }
                        }
                    }
                }
                health = Some(current);
            }
            let facts: TribleSet = selected.view()?;
            let env_selected = environment_reading(&facts)?.is_some_and(|env_id| {
                exists!(pattern!(&facts, [
                    { env_id @ environment::selects: PEER_SILENCE_REVISION }
                ]))
            });
            let Some((watch_id, watch, installed_at)) = active_watch(&facts, host)? else {
                self.seen = Some((frame, None));
                return Ok(None);
            };
            if !env_selected || watch.peers.is_empty() {
                self.seen = Some((frame, None));
                return Ok(None);
            }
            let health = match health {
                Some(frame) => frame,
                None => frame_for(SWARM_HEALTH)?,
            };
            let brief_text = reader
                .get::<View<str>, blobencodings::UTF8String>(watch.brief)?
                .to_string();
            let placement = Some(frame_for(crate::schemas::spawn::DEFAULT_SCOPE_ID)?);
            Ok(Some((
                frame,
                health,
                facts,
                watch_id,
                watch,
                installed_at,
                brief_text,
                placement,
            )))
        })?;
        let Some((frame, health, facts, watch_id, watch, installed_at, brief_text, placement)) =
            changed
        else {
            return Ok(());
        };

        let reports = latest_peer_reports(storage)?;
        let open = open_raised_alerts(&facts, host);
        let now_ns = nanos(now);
        let mut sensed = Fragment::empty();
        let mut raise_candidates = Vec::new();
        let mut recover_candidates = Vec::new();
        let mut recheck_at: Option<i128> = None;

        for &peer in &watch.peers {
            let Some(&(report, reported_at)) = reports.get(&peer) else {
                continue;
            };
            let deadline = deadline_ns(reported_at, installed_at, watch.seconds);
            let time: Inline<inlineencodings::NsTAIInterval> = (deadline, deadline)
                .try_to_inline()
                .expect("point interval");
            let observed = find!(tick: Id, pattern!(&facts, [{ ?tick @
                rules::observed_under: watch_id,
                rules::observed_peer: peer,
                rules::latest_report: report,
                rules::silence_deadline: time,
            }]))
            .next();
            if let Some(tick) = observed {
                if let Some(alert) = find!(alert: Id, pattern!(&facts, [{ ?alert @
                    rules::silent_peer: peer,
                    rules::silent_after: report,
                    rules::alerted_in: tick,
                }]))
                .next()
                {
                    if now_ns >= deadline {
                        raise_candidates.push((peer, report, reported_at, deadline, alert));
                    } else {
                        recheck_at = Some(recheck_at.map_or(deadline, |t| t.min(deadline)));
                    }
                }
            } else {
                sensed += entity! {
                    rules::observed_under: watch_id,
                    rules::observed_peer: peer,
                    rules::latest_report: report,
                    rules::silence_deadline: time,
                };
            }
            if now_ns < report_fresh_until_ns(reported_at, watch.seconds) {
                if let Some(open_alerts) = open.get(&peer) {
                    for &raised in open_alerts {
                        if raised.report != report {
                            recover_candidates.push((peer, raised, report, reported_at));
                        }
                    }
                }
            }
        }

        let mut wrote_rules = false;
        if !sensed.facts().is_empty() {
            commit_rules(storage, sensed)?;
            wrote_rules = true;
        }

        if !raise_candidates.is_empty() || !recover_candidates.is_empty() {
            // Re-read current SWARM_HEALTH completely before acting on any
            // historical conclusion (Sol's 10:00 -> 10:05 -> 10:11 rule).
            let current = latest_peer_reports(storage)?;
            let now_point: Inline<inlineencodings::NsTAIInterval> =
                (now_ns, now_ns).try_to_inline().expect("point interval");

            let (_, watch_zooid, _) = crate::spawn::spawn_core(&brief_text)?;
            for (peer, report, reported_at, deadline, alert) in raise_candidates {
                let still_silent = current.get(&peer).is_some_and(|&(cur_report, cur_at)| {
                    cur_report == report
                        && deadline_ns(cur_at, installed_at, watch.seconds) <= now_ns
                });
                if !still_silent {
                    continue;
                }
                let existing_open = open.get(&peer);
                let already_raised_this =
                    existing_open.is_some_and(|alerts| alerts.iter().any(|r| r.alert == alert));
                let other_open =
                    existing_open.is_some_and(|alerts| alerts.iter().any(|r| r.alert != alert));
                if other_open && !already_raised_this {
                    // Peer already has an open unrecovered alert on this host;
                    // do not re-page on late-arriving still-stale sync backlog.
                    continue;
                }
                let age_secs =
                    i64::try_from(now_ns.saturating_sub(nanos(reported_at)) / 1_000_000_000)
                        .unwrap_or(i64::MAX);
                let peer_hex = hex::encode(peer.raw);
                let short_peer = &peer_hex[..12];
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
                    alert,
                    &body,
                    now_point,
                    &[],
                )?;
                // Only mark RAISED once a demand Message for this monitor
                // actually exists; foreign/forked placement returns Ok(())
                // without publishing a message and must not suppress alerts.
                if !already_raised_this && demand_message_exists(storage, alert, watch_zooid)? {
                    let deadline_val: Inline<inlineencodings::NsTAIInterval> = (deadline, deadline)
                        .try_to_inline()
                        .expect("point interval");
                    let mut rec = entity! {
                        metadata::tag: KIND_PEER_SILENCE_RAISED,
                        placement::host: host,
                        rules::raised_alert: alert,
                        rules::silent_peer: peer,
                        rules::latest_report: report,
                        rules::silence_deadline: deadline_val,
                        placement::brief: watch.brief,
                        author::author: watch.spawner,
                    };
                    let raised_id = rec.root().expect("raised record root");
                    rec += entity! { ExclusiveId::force_ref(&raised_id) @
                        metadata::created_at: now_point,
                    };
                    commit_rules(storage, rec)?;
                    wrote_rules = true;
                }
            }

            for (peer, raised, fresh_report, fresh_at) in recover_candidates {
                let still_fresh = current.get(&peer).is_some_and(|&(cur_report, cur_at)| {
                    cur_report == fresh_report
                        && now_ns < report_fresh_until_ns(cur_at, watch.seconds)
                });
                if !still_fresh {
                    continue;
                }
                // Recovery identity derives from the originally addressed alert
                // alone (not the fresh report), so a crash before RECOVERED
                // commits followed by a newer fresh report deduplicates cleanly.
                let mut rec = entity! {
                    metadata::tag: KIND_PEER_SILENCE_RECOVERED,
                    placement::host: host,
                    rules::raised_alert: raised.alert,
                    rules::silent_peer: peer,
                };
                let recovery_id = rec.root().expect("recovery record root");
                rec += entity! { ExclusiveId::force_ref(&recovery_id) @
                    rules::recovered_by: fresh_report,
                    metadata::created_at: now_point,
                };
                let open_brief_text = if raised.brief == watch.brief {
                    brief_text.clone()
                } else {
                    read_rules_text(storage, raised.brief)?
                };
                let (_, open_zooid, _) = crate::spawn::spawn_core(&open_brief_text)?;
                let age_secs =
                    i64::try_from(now_ns.saturating_sub(nanos(fresh_at)).max(0) / 1_000_000_000)
                        .unwrap_or(0);
                let peer_hex = hex::encode(peer.raw);
                let short_peer = &peer_hex[..12];
                let body = format!(
                    "Peer [{short_peer}] ({peer_hex}) is reporting fresh again \
                     (health report {fresh_report:x}, {age_secs}s old), clearing silence alert {:x}. \
                     Recovery event {recovery_id:x}.",
                    raised.alert
                );
                spawn.demand(
                    &open_brief_text,
                    raised.spawner,
                    host,
                    recovery_id,
                    &body,
                    now_point,
                    &[],
                )?;
                if demand_message_exists(storage, recovery_id, open_zooid)? {
                    commit_rules(storage, rec)?;
                    wrote_rules = true;
                }
            }
        }

        self.spawn_frame = placement;
        self.seen = if wrote_rules {
            None
        } else {
            Some((frame, Some(health)))
        };
        self.recheck_at = recheck_at;
        Ok(())
    }
}

fn commit_rules(storage: &Storage, fragment: Fragment) -> Result<()> {
    storage.with_store(|store, signer, runtime| {
        let root = storage.open_collection_write(store, RULES, signer.verifying_key(), runtime)?;
        store.commit(root, signer, fragment)?;
        store.flush()?;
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
                    label: "liora-agy".into(),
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

    fn publish_peer_report(
        storage: &Storage,
        peer_signer: &SigningKey,
        at: Epoch,
        maintain: bool,
    ) -> Id {
        let mut recorder = Recorder::new(peer_signer.verifying_key());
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
                store.flush()?;
                Ok(step.commits.len())
            })
            .unwrap()
    }

    fn demand_messages(storage: &Storage) -> Vec<(Id, String)> {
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
                for (event, body_handle) in find!(
                    (event: Id, body: Inline<inlineencodings::Handle<blobencodings::UTF8String>>),
                    pattern!(&facts, [{ _?m @
                        metadata::tag: KIND_MESSAGE_ID,
                        spawn_attrs::demand_event: ?event,
                        msg_attrs::body: ?body,
                    }])
                ) {
                    let body = reader
                        .get::<View<str>, blobencodings::UTF8String>(body_handle)?
                        .to_string();
                    rows.push((event, body));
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
        let analysis = analyze_rules(frag.facts(), [PEER_SILENCE_REVISION]).unwrap();
        assert!(matches!(
            analysis.termination,
            TerminationVerdict::WeaklyAcyclic { .. }
        ));
    }

    #[test]
    fn install_preserves_idle_and_refuses_self_watch_or_zero_seconds() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 11);
        let peer: HostKey = SigningKey::from_bytes(&[22; 32])
            .verifying_key()
            .to_inline();

        // Reject zero seconds and self-watch.
        assert!(install(&storage, "watch brief", "liora-agy", host, 0, &[peer]).is_err());
        assert!(install(&storage, "watch brief", "liora-agy", host, 360, &[host]).is_err());

        // Install idle first, then peer_silence: both must remain active.
        crate::rules::idle::install_brief(&storage, "idle brief", "liora-agy", host, 3600).unwrap();
        install(
            &storage,
            "peer watch brief",
            "liora-agy",
            host,
            360,
            &[peer],
        )
        .unwrap();

        let facts = rules_facts(&storage);
        let env_id = environment_reading(&facts).unwrap().unwrap();
        assert!(exists!(pattern!(&facts, [
            { env_id @ environment::selects: crate::schemas::rules::IDLE_REVISION },
            { env_id @ environment::selects: PEER_SILENCE_REVISION },
        ])));
        // Idle's list still works cleanly after peer_silence superseded ENVIRONMENT_ANCHOR.
        assert!(crate::rules::idle::list(&storage, epoch_at_secs(1000)).is_ok());

        // Reconfiguring peer_silence does NOT supersede ENVIRONMENT_ANCHOR again.
        let peer2: HostKey = SigningKey::from_bytes(&[33; 32])
            .verifying_key()
            .to_inline();
        install(
            &storage,
            "peer watch brief",
            "liora-agy",
            host,
            180,
            &[peer, peer2],
        )
        .unwrap();
        let facts2 = rules_facts(&storage);
        assert_eq!(environment_reading(&facts2).unwrap().unwrap(), env_id);
        let (_, watch, _) = active_watch(&facts2, host).unwrap().unwrap();
        assert_eq!(watch.seconds, 180);
        assert_eq!(watch.peers.len(), 2);

        // Installing idle again preserves PEER_SILENCE_REVISION and the peer watch.
        crate::rules::idle::install_brief(&storage, "idle brief", "liora-agy", host, 1800).unwrap();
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
    fn silence_replacement_dedup_recovery_rollback_and_incomplete_read() {
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 41);
        let peer_signer = SigningKey::from_bytes(&[52; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();
        let retired_signer = SigningKey::from_bytes(&[99; 32]);

        // Pre-existing 86-day-old report from an unwatched retired peer must be ignored.
        let _retired_report =
            publish_peer_report(&storage, &retired_signer, epoch_at_secs(10), true);

        install(
            &storage,
            "peer monitor brief",
            "liora-agy",
            host,
            60,
            &[peer],
        )
        .unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        // 1. Sol's 10:00 -> 10:05 -> 10:11 replacement case.
        // R1 at t0 (deadline t0 + 60); R2 arrives at t0 + 50 (deadline t0 + 110).
        let _r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();

        let r2 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 50), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 51)).unwrap();

        // At t0 + 60, CLOCK_ELAPSED fires on R1's observation.
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert!(
            demand_messages(&storage).is_empty(),
            "replaced report R1 must not raise an alert when R2 is fresh"
        );
        assert!(list(&storage, epoch_at_secs(t0 + 60))
            .unwrap()
            .silent
            .is_empty());

        // 2. At t0 + 110, R2 really goes silent!
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 110)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 110)).unwrap();
        let msgs = demand_messages(&storage);
        assert_eq!(msgs.len(), 1, "expected exactly one silence demand");
        assert!(msgs[0].1.contains(&format!("{r2:x}")), "{}", msgs[0].1);
        let listed = list(&storage, epoch_at_secs(t0 + 110)).unwrap();
        assert_eq!(listed.silent.len(), 1);
        assert_eq!(listed.silent[0].peer, peer);
        assert_eq!(listed.silent[0].report, r2);
        assert!(listed.silent[0].open_alert.is_some());

        // 3. Cold restart of Observer must NOT duplicate alert or message.
        let mut restarted = Observer::default();
        restarted
            .observe(&spawn, host, epoch_at_secs(t0 + 115))
            .unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        // 4. Late-arriving still-stale report R2b (at t0 + 55, deadline t0 + 115 <= t0 + 120)
        // must NOT spam a second alert while the peer is still down.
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

        // 5. Recovery: peer reports fresh R3 at t0 + 130 (deadline t0 + 190 > t0 + 130).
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

        // Cold restart after recovery must NOT duplicate recovery.
        let mut after_recovery = Observer::default();
        after_recovery
            .observe(&spawn, host, epoch_at_secs(t0 + 135))
            .unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);

        // 6. Clock rollback: R3's deadline passes at t0 + 190 in driver, then
        // observer runs with clock rolled back to t0 + 180 -> must NOT raise!
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 190)), 1);
        after_recovery
            .observe(&spawn, host, epoch_at_secs(t0 + 180))
            .unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            2,
            "clock rollback before deadline must suppress raising"
        );
        // Once clock genuinely reaches t0 + 190, it raises cleanly!
        after_recovery
            .observe(&spawn, host, epoch_at_secs(t0 + 190))
            .unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            3,
            "recheck_at must fire once clock reaches deadline"
        );

        // 7. Incomplete SWARM_HEALTH read (unmaintained commit) must fail loudly
        // and defer rather than infer silence.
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

    #[test]
    fn first_install_preserves_idle_deadline_and_concurrent_first_installs_converge() {
        // 1. Astra #1a: installing peer_silence must NOT reset idle's activation clock.
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 61);
        let peer: HostKey = SigningKey::from_bytes(&[62; 32])
            .verifying_key()
            .to_inline();

        let goal = Goals::with_storage(storage.clone())
            .add(
                "idle clock check",
                AddOptions {
                    status: "doing",
                    persona: Some("liora-agy"),
                    ..Default::default()
                },
            )
            .unwrap();
        crate::rules::idle::install_brief(&storage, "idle brief", "liora-agy", host, 60).unwrap();
        let idle_env_id = environment_reading(&rules_facts(&storage))
            .unwrap()
            .unwrap();
        let idle_at: (Epoch, Epoch) = find!(
            at: (Epoch, Epoch),
            pattern!(&rules_facts(&storage), [{ idle_env_id @ metadata::created_at: ?at }])
        )
        .next()
        .unwrap();
        let due_at = epoch_at_secs(idle_at.0.to_tai_seconds().ceil() as i64 + 61);

        // Sleep 1s so wall clock advances past idle's created_at, then install peer_silence.
        std::thread::sleep(Duration::from_secs(1));
        install(&storage, "peer brief", "liora-agy", host, 60, &[peer]).unwrap();

        // The new ENVIRONMENT_ANCHOR reading must inherit idle's original created_at,
        // so the goal is still due at due_at (not shifted forward by the peer install).
        let quiet = crate::rules::idle::list(&storage, due_at).unwrap();
        assert!(
            quiet.contains(&goal.goal),
            "peer_silence install must not push idle deadline forward"
        );

        // 2. Astra #1b (no predecessor): two hosts concurrently first-installing
        // into separate piles with no predecessor mint the exact same shared reading ID.
        let d1 = tempfile::tempdir().unwrap();
        let d2 = tempfile::tempdir().unwrap();
        let (s1, _, _, h1) = setup_workspace(&d1, 63);
        let (s2, _, _, h2) = setup_workspace(&d2, 64);
        install(&s1, "brief host 1", "liora-agy", h1, 60, &[h2]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        install(&s2, "brief host 2", "liora-agy", h2, 120, &[h1]).unwrap();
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

        // 3. Astra #1b (shared predecessor): two hosts first-installing on top of
        // the exact same idle ENVIRONMENT_ANCHOR reading converge without forking.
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
                    label: "liora-agy".into(),
                    affinities: vec!["zooid".into()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
        crate::rules::idle::install_brief(&st1, "shared idle", "liora-agy", hk1, 3600).unwrap();
        std::fs::copy(&p1, &p2).unwrap();
        let st2 = Storage::new(p2, Some(k2)).with_collections(routes);
        st2.with_store(|store, signer, runtime| {
            let root =
                st2.open_collection_read(store, RELATIONS, signer.verifying_key(), runtime)?;
            runtime.block_on(storage::ensure_downstream(store, root, signer))?;
            store.flush()?;
            Ok(())
        })
        .unwrap();

        install(&st1, "peer watch 1", "liora-agy", hk1, 60, &[hk2]).unwrap();
        std::thread::sleep(Duration::from_millis(20));
        install(&st2, "peer watch 2", "liora-agy", hk2, 90, &[hk1]).unwrap();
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
        // Astra #2: stale A at t0 raises at t0+60; stale backlog B at t0+10 arrives
        // at t0+180; editing watch at t0+240 must NOT make B look fresh at t0+241.
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 71);
        let peer_signer = SigningKey::from_bytes(&[72; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();

        install(&storage, "monitor A", "liora-agy", host, 60, &[peer]).unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        let _a = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        // Late still-stale report B (t0 + 10) arrives at t0 + 180.
        let _b = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 10), true);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 180)).unwrap();
        assert_eq!(demand_messages(&storage).len(), 1);

        // Edit the watch (bumping installed_at to now).
        install(&storage, "monitor A", "liora-agy", host, 61, &[peer]).unwrap();
        let (_, _, edited_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let check_t = (edited_at.to_tai_seconds().ceil() as i64 + 1).max(t0 + 241);
        obs.observe(&spawn, host, epoch_at_secs(check_t)).unwrap();
        assert_eq!(
            demand_messages(&storage).len(),
            1,
            "editing watch must not treat stale backlog report B as fresh recovery"
        );
        assert!(
            open_raised_alerts(&rules_facts(&storage), host).contains_key(&peer),
            "open alert must remain open after watch edit with only stale backlog"
        );

        // A genuinely fresh report C at check_t clears the open alert cleanly.
        let _c = publish_peer_report(&storage, &peer_signer, epoch_at_secs(check_t), true);
        obs.observe(&spawn, host, epoch_at_secs(check_t + 1))
            .unwrap();
        assert_eq!(demand_messages(&storage).len(), 2);
        assert!(!open_raised_alerts(&rules_facts(&storage), host).contains_key(&peer));
    }

    #[test]
    fn list_is_purely_read_only_and_appends_zero_pile_bytes() {
        // Astra #3: rules_peer_silence_list must write zero bytes and register no descriptors.
        let dir = tempfile::tempdir().unwrap();
        let (storage, _spawn, _signer, host) = setup_workspace(&dir, 81);
        let peer_signer = SigningKey::from_bytes(&[82; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();
        let pile_path = dir.path().join("test.pile");

        install(&storage, "ro monitor", "liora-agy", host, 60, &[peer]).unwrap();

        // Case 1: empty SWARM_HEALTH (zero attachments registered on SWARM_HEALTH).
        let before_empty = std::fs::read(&pile_path).unwrap();
        let status_empty = list(&storage, epoch_at_secs(10_000)).unwrap();
        let after_empty = std::fs::read(&pile_path).unwrap();
        assert_eq!(
            before_empty, after_empty,
            "list() mutated pile on empty SWARM_HEALTH"
        );
        assert!(status_empty.installed);
        assert_eq!(status_empty.never_reported, vec![peer]);

        // Case 2: populated maintained SWARM_HEALTH.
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
    fn recovery_targets_originally_warned_monitor_and_deduplicates_across_fresh_samples() {
        // Pisib #2 + #3: warn Monitor A, edit watch to Monitor B, then recover ->
        // Monitor A (NOT B) receives recovery. And if recovery demand succeeded on
        // fresh R_fresh1 before RECOVERED committed, resuming with a different fresh
        // R_fresh2 computes the same recovery_id and emits ZERO duplicate message.
        let dir = tempfile::tempdir().unwrap();
        let (storage, spawn, _signer, host) = setup_workspace(&dir, 91);
        let peer_signer = SigningKey::from_bytes(&[92; 32]);
        let peer: HostKey = peer_signer.verifying_key().to_inline();

        let brief_a = "monitor A brief";
        let brief_b = "monitor B brief";
        let (_, zooid_a, _) = crate::spawn::spawn_core(brief_a).unwrap();
        let (_, zooid_b, _) = crate::spawn::spawn_core(brief_b).unwrap();

        install(&storage, brief_a, "liora-agy", host, 60, &[peer]).unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        let _r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();

        let msgs = demand_messages_with_recipient(&storage);
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0].1, zooid_a);
        let alert_a = msgs[0].0;

        // Change watch brief from Monitor A to Monitor B while alert_a is open.
        install(&storage, brief_b, "liora-agy", host, 60, &[peer]).unwrap();

        // Simulate crash after recovery spawn.demand (with R_fresh1) committed its
        // Message, BEFORE KIND_PEER_SILENCE_RECOVERED was committed to RULES.
        let r_fresh1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 70), true);
        let rec_core = entity! {
            metadata::tag: KIND_PEER_SILENCE_RECOVERED,
            placement::host: host,
            rules::raised_alert: alert_a,
            rules::silent_peer: peer,
        };
        let expected_recovery_id = rec_core.root().unwrap();
        let author_id = Relations::with_storage(storage.clone())
            .person_state("liora-agy")
            .unwrap()
            .unwrap()
            .person;
        let now_pt: Inline<inlineencodings::NsTAIInterval> =
            (nanos(epoch_at_secs(t0 + 71)), nanos(epoch_at_secs(t0 + 71)))
                .try_to_inline()
                .unwrap();
        spawn
            .demand(
                brief_a,
                author_id,
                host,
                expected_recovery_id,
                &format!("Simulated pre-crash recovery for {r_fresh1:x}"),
                now_pt,
                &[],
            )
            .unwrap();
        assert_eq!(demand_messages_with_recipient(&storage).len(), 2);

        // Now a DIFFERENT fresh report R_fresh2 arrives before Observer resumes.
        let _r_fresh2 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0 + 80), true);
        let mut resumed = Observer::default();
        resumed
            .observe(&spawn, host, epoch_at_secs(t0 + 81))
            .unwrap();

        let final_msgs = demand_messages_with_recipient(&storage);
        assert_eq!(
            final_msgs.len(),
            2,
            "resuming with a different fresh report must not emit a duplicate recovery message"
        );
        assert!(
            final_msgs.iter().all(|(_, z, _)| *z == zooid_a),
            "Monitor B must never receive an unexplained recovery for Monitor A's alert"
        );
        assert!(
            final_msgs.iter().all(|(_, z, _)| *z != zooid_b),
            "Monitor B received unexpected message"
        );
        assert!(
            !open_raised_alerts(&rules_facts(&storage), host).contains_key(&peer),
            "RECOVERED must now be committed in RULES"
        );
    }

    #[test]
    fn foreign_placement_does_not_record_raised_or_suppress_later_warning() {
        // Pisib #1 + #2: when the monitor zooid is placed on a foreign host,
        // spawn.demand returns Ok(()) without publishing a Message. Observer must
        // NOT commit RAISED (so it does not suppress alerts once placement frees).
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

        // Place the zooid on a foreign host first.
        spawn
            .spawn(&SpawnRequest {
                brief: Some(brief.into()),
                name: None,
                place: PlaceWish::At(Place::Host(foreign_host)),
                declare: DeclareWish::default(),
                spawner: "liora-agy".into(),
                occurrence: None,
            })
            .unwrap();

        install(&storage, brief, "liora-agy", host, 60, &[peer]).unwrap();
        let (_, _, installed_at) = active_watch(&rules_facts(&storage), host).unwrap().unwrap();
        let t0 = installed_at.to_tai_seconds().ceil() as i64 + 10;

        let _r1 = publish_peer_report(&storage, &peer_signer, epoch_at_secs(t0), true);
        let mut obs = Observer::default();
        obs.observe(&spawn, host, epoch_at_secs(t0 + 1)).unwrap();
        assert_eq!(poll_rules_driver(&storage, epoch_at_secs(t0 + 60)), 1);
        obs.observe(&spawn, host, epoch_at_secs(t0 + 60)).unwrap();

        assert!(demand_messages(&storage).is_empty());
        assert!(
            open_raised_alerts(&rules_facts(&storage), host).is_empty(),
            "foreign placement returning Ok(()) without Message must not record RAISED"
        );

        // Rest the zooid so this host becomes eligible, then a newer still-stale
        // report arrives -> warning is NOT suppressed and delivers cleanly.
        spawn
            .despawn(&DespawnRequest {
                name,
                persona: "liora-agy".into(),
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
        assert!(open_raised_alerts(&rules_facts(&storage), host).contains_key(&peer));
    }
}
