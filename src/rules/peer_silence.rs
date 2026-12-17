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
use triblespace::core::collection::lww_register::{register_coordinates, LwwIndex};
use triblespace::core::collection::{CollectionSnapshotExt, CollectionStoreExt, Cover};
use triblespace::core::metadata;
use triblespace::core::query::register::{sole, ObservationOrder, Resolution};
use triblespace::core::reactive::{collection::schema as environment, text};
use triblespace::core::repo::{SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::schemas::archive::archive as author;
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
            fragment += entity! {
                environment::reading_of: ENVIRONMENT_ANCHOR,
                environment::selects*: revisions,
                metadata::supersedes?: previous_env,
                metadata::created_at: now_point,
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

fn deadline_ns(reported_at: Epoch, installed_at: Epoch, seconds: u64) -> i128 {
    nanos(reported_at.max(installed_at)) + i128::from(seconds) * 1_000_000_000
}

/// Complete latest `swarm_health` report per endpoint from the maintained
/// `Rank9` + `LwwRegisterBlob` attachments. Refuses partial/lagging reads with
/// [`storage::IncompleteAttachedRead`] so silence is never inferred from
/// incomplete observations.
fn latest_peer_reports(storage: &Storage) -> Result<BTreeMap<HostKey, (Id, Epoch)>> {
    storage.with_store(|store, signer, runtime| {
        let key = signer.verifying_key();
        let source = storage.open_collection_read(store, SWARM_HEALTH, key, runtime)?;
        let (_, rank9) = storage::attach_fact_indexes(store, source)?;
        let latest_target = store
            .attach(
                source,
                register_coordinates(health_attrs::node.id(), metadata::created_at.id()),
            )
            .map_err(|error| anyhow::anyhow!("attach swarm_health latest register: {error}"))?;
        let reader = AcquiringReader::new(
            store
                .snapshot()
                .context("freeze swarm_health facts and latest register")?,
            runtime.clone(),
        );
        let (facts, unread_facts) = storage::acquire_facts_read(&reader, rank9)?.into_parts();
        let selected_latest = reader.attached_acquiring(latest_target)?;
        let latest = selected_latest.view::<LwwIndex>()?;
        let unread_latest = selected_latest.residual();
        for unread in [&unread_facts, unread_latest] {
            if !unread.is_empty() {
                return Err(storage::IncompleteAttachedRead {
                    unread: unread.clone(),
                }
                .into());
            }
        }
        let latest = latest.query()?;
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

/// Unrecovered `KIND_PEER_SILENCE_RAISED` alerts recorded by `host` in `RULES`,
/// returning `(raised_alert_id, report_id)` pairs per peer.
fn open_raised_alerts(facts: &TribleSet, host: HostKey) -> BTreeMap<HostKey, Vec<(Id, Id)>> {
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
    let mut open: BTreeMap<HostKey, Vec<(Id, Id)>> = BTreeMap::new();
    for (peer, alert, report) in find!(
        (peer: HostKey, alert: Id, report: Id),
        pattern!(facts, [{ _?raised @
            metadata::tag: KIND_PEER_SILENCE_RAISED,
            placement::host: host,
            rules::silent_peer: ?peer,
            rules::raised_alert: ?alert,
            rules::latest_report: ?report,
        }])
    ) {
        if !recovered.contains(&(peer, alert)) {
            open.entry(peer).or_default().push((alert, report));
        }
    }
    for alerts in open.values_mut() {
        alerts.sort();
        alerts.dedup();
    }
    open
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
                .and_then(|alerts| alerts.first().map(|(alert, _)| *alert));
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
            if now_ns < deadline {
                if let Some(open_alerts) = open.get(&peer) {
                    for &(open_alert, stale_report) in open_alerts {
                        if stale_report != report {
                            recover_candidates.push((peer, open_alert, report, reported_at));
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
                    existing_open.is_some_and(|alerts| alerts.iter().any(|(a, _)| *a == alert));
                let other_open =
                    existing_open.is_some_and(|alerts| alerts.iter().any(|(a, _)| *a != alert));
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
                if !already_raised_this {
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
                    };
                    let raised_id = rec.root().expect("raised record root");
                    rec += entity! { ExclusiveId::force_ref(&raised_id) @
                        metadata::created_at: now_point,
                    };
                    commit_rules(storage, rec)?;
                    wrote_rules = true;
                }
                spawn.demand(
                    &brief_text,
                    watch.spawner,
                    host,
                    alert,
                    &body,
                    now_point,
                    &[],
                )?;
            }

            for (peer, open_alert, fresh_report, fresh_at) in recover_candidates {
                let still_fresh = current.get(&peer).is_some_and(|&(cur_report, cur_at)| {
                    cur_report == fresh_report
                        && now_ns < deadline_ns(cur_at, installed_at, watch.seconds)
                });
                if !still_fresh {
                    continue;
                }
                let mut rec = entity! {
                    metadata::tag: KIND_PEER_SILENCE_RECOVERED,
                    placement::host: host,
                    rules::raised_alert: open_alert,
                    rules::silent_peer: peer,
                    rules::recovered_by: fresh_report,
                };
                let recovery_id = rec.root().expect("recovery record root");
                rec += entity! { ExclusiveId::force_ref(&recovery_id) @
                    metadata::created_at: now_point,
                };
                let age_secs =
                    i64::try_from(now_ns.saturating_sub(nanos(fresh_at)).max(0) / 1_000_000_000)
                        .unwrap_or(0);
                let peer_hex = hex::encode(peer.raw);
                let short_peer = &peer_hex[..12];
                let body = format!(
                    "Peer [{short_peer}] ({peer_hex}) is reporting fresh again \
                     (health report {fresh_report:x}, {age_secs}s old), clearing silence alert {open_alert:x}. \
                     Recovery event {recovery_id:x}."
                );
                spawn.demand(
                    &brief_text,
                    watch.spawner,
                    host,
                    recovery_id,
                    &body,
                    now_point,
                    &[],
                )?;
                commit_rules(storage, rec)?;
                wrote_rules = true;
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
    use triblespace::core::collection::private_policy;
    use triblespace::core::reactive::analysis::{analyze as analyze_rules, TerminationVerdict};
    use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
    use triblespace::core::repo::pile::Pile;
    use triblespace_net::health_record::{Component, Condition, Recorder, State};

    use crate::relations::{ProfileInput, Relations};
    use crate::schemas::message::{
        local as msg_attrs, DEFAULT_SCOPE_ID as MESSAGE, KIND_MESSAGE_ID,
    };
    use crate::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS;
    use crate::schemas::spawn::{spawn as spawn_attrs, DEFAULT_SCOPE_ID as SPAWN};
    use crate::spawn::{LaunchConfig, Spawn};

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
}
