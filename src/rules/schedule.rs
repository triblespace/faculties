//! Clock-driven scheduled-occurrence observer and consumer for the workspace's
//! stored Avalanche schedule rule (`src/rules/schedule.rules`).
//!
//! Each schedule is a per-`(host, key)` register in `RULES` describing when a
//! zooid's next recurring turn comes due (`daily HH:MM <IANA-TZ>` or
//! `every <duration>`) and what placement wish (`provider`, `effort`,
//! `relative_workdir`, `scheduled`, `brief`/`name`, `spawner`) carries it.
//!
//! The sensor writes ONE pending observation `(scheduled_anchor, scheduled_slot,
//! schedule_due_at)` for the next unsubmitted slot. The node's existing
//! `CollectionDriver` evaluates `schedule.rules` against
//! `CLOCK_ELAPSED(?due_at, ?due_at)` and sleeps until `next_deadline()` with
//! zero per-tick writes. Once the conclusion arrives and `now >= due_at`, the
//! consumer revalidates the active schedule head and placement eligibility,
//! declares/places the zooid on this host (defaulting to `provider: auto`),
//! submits the deterministic slot occurrence into `SPAWN`, and arms the next
//! upcoming slot observation.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;

use anybytes::View;
use anyhow::{anyhow, bail, ensure, Context, Result};
use chrono::{DateTime, LocalResult, NaiveDate, TimeZone, Utc};
use chrono_tz::Tz;
use hifitime::{Duration as HifiDuration, Epoch};
use triblespace::core::collection::{CollectionSnapshotExt, Cover};
use triblespace::core::metadata;
use triblespace::core::query::register::{sole, ObservationOrder, Resolution};
use triblespace::core::reactive::{collection::schema as environment, text};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::relations::Relations;
use crate::schemas::archive::archive as author;
use crate::schemas::message::DEFAULT_SCOPE_ID as MESSAGE;
use crate::schemas::rules::{
    rules, DEFAULT_SCOPE_ID as RULES, ENVIRONMENT_ANCHOR, KIND_SCHEDULE, KIND_SCHEDULE_ANCHOR,
    SCHEDULE_REVISION, TAG_SCHEDULE_DISABLED,
};
use crate::schemas::spawn::{
    spawn as placement, DEFAULT_SCOPE_ID as SPAWN, KIND_OCCURRENCE, KIND_SPAWN, TAG_SCHEDULED,
};
use crate::spawn::declaration::declared_view;
use crate::spawn::demand::DemandOptions;
use crate::spawn::{HostKey, LaunchWish, Place, Provider, Spawn, TextHandle};
use crate::storage::{AcquiringReader, Storage};

const NS_PER_SEC: i128 = 1_000_000_000;

/// Recurring wall-clock or fixed-interval cadence for a scheduled zooid.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Cadence {
    /// Once per calendar day at `hour:minute:00` in an IANA timezone (DST-aware).
    Daily { hour: u32, minute: u32, tz: Tz },
    /// Every `seconds` seconds (at least 1), anchored at the schedule revision's `created_at`.
    Every { seconds: u64 },
}

/// One concrete scheduled slot and the exact TAI instant when it comes due.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScheduleSlot {
    pub slot: String,
    pub due_at_ns: i128,
}

impl ScheduleSlot {
    pub fn due_epoch(&self) -> Epoch {
        Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(self.due_at_ns))
    }
}

impl fmt::Display for Cadence {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Daily { hour, minute, tz } => {
                write!(f, "daily {:02}:{:02} {}", hour, minute, tz.name())
            }
            Self::Every { seconds } => write!(f, "every {seconds}s"),
        }
    }
}

impl FromStr for Cadence {
    type Err = anyhow::Error;

    fn from_str(raw: &str) -> Result<Self> {
        let parts: Vec<&str> = raw.split_whitespace().collect();
        match parts.as_slice() {
            ["daily", hhmm, tz_str] => {
                let (h_str, m_str) = hhmm
                    .split_once(':')
                    .ok_or_else(|| anyhow!("daily time {hhmm:?} must be HH:MM"))?;
                ensure!(
                    !h_str.is_empty()
                        && h_str.len() <= 2
                        && m_str.len() == 2
                        && h_str.bytes().all(|b| b.is_ascii_digit())
                        && m_str.bytes().all(|b| b.is_ascii_digit()),
                    "daily time {hhmm:?} must be HH:MM (00:00..23:59)"
                );
                let hour: u32 = h_str.parse()?;
                let minute: u32 = m_str.parse()?;
                ensure!(hour < 24 && minute < 60, "daily time {hhmm:?} out of range");
                let tz: Tz = tz_str
                    .parse()
                    .map_err(|_| anyhow!("unknown IANA timezone {tz_str:?}"))?;
                Ok(Self::Daily { hour, minute, tz })
            }
            ["every", duration_str] => {
                let dur = humantime::parse_duration(duration_str)
                    .with_context(|| format!("invalid interval duration {duration_str:?}"))?;
                ensure!(
                    dur.subsec_nanos() == 0 && dur.as_secs() >= 1,
                    "interval cadence must be a whole number of seconds >= 1s (got {duration_str:?})"
                );
                Ok(Self::Every {
                    seconds: dur.as_secs(),
                })
            }
            _ => bail!(
                "invalid schedule cadence {raw:?}; expected \"daily HH:MM <IANA-TZ>\" or \"every <duration>\""
            ),
        }
    }
}

fn nanos(epoch: Epoch) -> i128 {
    epoch.to_tai_duration().total_nanoseconds()
}

fn epoch_to_utc(epoch: Epoch) -> Result<DateTime<Utc>> {
    let unix_ns = epoch.to_unix_duration().total_nanoseconds();
    let secs = i64::try_from(unix_ns.div_euclid(NS_PER_SEC)).context("epoch seconds out of i64")?;
    let sub_ns = u32::try_from(unix_ns.rem_euclid(NS_PER_SEC)).expect("remainder < 1e9");
    DateTime::<Utc>::from_timestamp(secs, sub_ns).context("epoch out of UTC range")
}

fn utc_to_epoch(dt: DateTime<Utc>) -> Epoch {
    let unix_ns = i128::from(dt.timestamp()) * NS_PER_SEC + i128::from(dt.timestamp_subsec_nanos());
    Epoch::from_unix_duration(HifiDuration::from_total_nanoseconds(unix_ns))
}

/// Resolve a local wall-clock `(date, hour, minute, 0)` in `tz` to a UTC instant.
///
/// - Unique local time -> exact instant.
/// - Fall-back ambiguity (clock repeated) -> earliest occurrence.
/// - Spring-forward gap (clock skipped) -> first representable minute after the gap.
fn resolve_local_time(date: NaiveDate, hour: u32, minute: u32, tz: Tz) -> Result<DateTime<Utc>> {
    let naive = date
        .and_hms_opt(hour, minute, 0)
        .context("valid hour and minute")?;
    match tz.from_local_datetime(&naive) {
        LocalResult::Single(dt) => Ok(dt.with_timezone(&Utc)),
        LocalResult::Ambiguous(earliest, _) => Ok(earliest.with_timezone(&Utc)),
        LocalResult::None => {
            for offset_mins in 1..=180i64 {
                let candidate = naive + chrono::Duration::minutes(offset_mins);
                match tz.from_local_datetime(&candidate) {
                    LocalResult::Single(dt) => return Ok(dt.with_timezone(&Utc)),
                    LocalResult::Ambiguous(earliest, _) => return Ok(earliest.with_timezone(&Utc)),
                    LocalResult::None => {}
                }
            }
            bail!(
                "could not resolve local time {naive} in timezone {}",
                tz.name()
            )
        }
    }
}

impl Cadence {
    /// The single most recent slot with `installed_at <= due_at <= now`, if any.
    ///
    /// Returns at most one slot so downtime across several days catches up the
    /// latest due slot once rather than backfilling every skipped day.
    pub fn latest_due_at_or_before(
        &self,
        key: &str,
        installed_at: Epoch,
        now: Epoch,
    ) -> Result<Option<ScheduleSlot>> {
        let installed_ns = nanos(installed_at);
        let now_ns = nanos(now);
        if now_ns < installed_ns {
            return Ok(None);
        }
        match *self {
            Self::Daily { hour, minute, tz } => {
                let local_now = epoch_to_utc(now)?.with_timezone(&tz);
                let today = local_now.date_naive();
                let dates = [today.pred_opt(), Some(today), today.succ_opt()];
                let mut best: Option<ScheduleSlot> = None;
                for date in dates.into_iter().flatten() {
                    let due_utc = resolve_local_time(date, hour, minute, tz)?;
                    let due_ns = nanos(utc_to_epoch(due_utc));
                    if due_ns >= installed_ns
                        && due_ns <= now_ns
                        && best.as_ref().is_none_or(|prev| due_ns > prev.due_at_ns)
                    {
                        best = Some(ScheduleSlot {
                            slot: format!("{key}/{}", date.format("%Y-%m-%d")),
                            due_at_ns: due_ns,
                        });
                    }
                }
                Ok(best)
            }
            Self::Every { seconds } => {
                let step_ns = i128::from(seconds) * NS_PER_SEC;
                let elapsed = now_ns - installed_ns;
                if elapsed < step_ns {
                    return Ok(None);
                }
                let k = elapsed / step_ns;
                let due_ns = installed_ns + k * step_ns;
                let due_epoch =
                    Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(due_ns));
                let due_utc = epoch_to_utc(due_epoch)?;
                Ok(Some(ScheduleSlot {
                    slot: format!("{key}/{}", due_utc.format("%Y-%m-%dT%H:%M:%SZ")),
                    due_at_ns: due_ns,
                }))
            }
        }
    }

    /// The earliest slot strictly after `now` (and at or after `installed_at`).
    pub fn next_due_after(
        &self,
        key: &str,
        installed_at: Epoch,
        now: Epoch,
    ) -> Result<ScheduleSlot> {
        let installed_ns = nanos(installed_at);
        let now_ns = nanos(now);
        let floor_epoch = if installed_ns > now_ns {
            installed_at
        } else {
            now
        };
        match *self {
            Self::Daily { hour, minute, tz } => {
                let local_base = epoch_to_utc(floor_epoch)?.with_timezone(&tz);
                let d0 = local_base.date_naive();
                let d_prev = d0.pred_opt();
                let d_next = d0.succ_opt();
                let d_next2 = d_next.and_then(|d| d.succ_opt());
                let mut best: Option<ScheduleSlot> = None;
                for date in [d_prev, Some(d0), d_next, d_next2].into_iter().flatten() {
                    let due_utc = resolve_local_time(date, hour, minute, tz)?;
                    let due_ns = nanos(utc_to_epoch(due_utc));
                    if due_ns > now_ns
                        && due_ns >= installed_ns
                        && best.as_ref().is_none_or(|prev| due_ns < prev.due_at_ns)
                    {
                        best = Some(ScheduleSlot {
                            slot: format!("{key}/{}", date.format("%Y-%m-%d")),
                            due_at_ns: due_ns,
                        });
                    }
                }
                best.context("no upcoming daily slot found within 2 days")
            }
            Self::Every { seconds } => {
                let step_ns = i128::from(seconds) * NS_PER_SEC;
                let k = if now_ns < installed_ns {
                    1
                } else {
                    (now_ns - installed_ns) / step_ns + 1
                };
                let due_ns = installed_ns + k * step_ns;
                let due_epoch =
                    Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(due_ns));
                let due_utc = epoch_to_utc(due_epoch)?;
                Ok(ScheduleSlot {
                    slot: format!("{key}/{}", due_utc.format("%Y-%m-%dT%H:%M:%SZ")),
                    due_at_ns: due_ns,
                })
            }
        }
    }
}

/// Validate a schedule key (used as the slot prefix, e.g. `morning-read` or `nightly-care/wiki`).
pub fn validate_key(raw: &str) -> Result<String> {
    let key = raw.trim();
    ensure!(!key.is_empty(), "schedule key is empty");
    ensure!(
        !key.chars().any(char::is_whitespace),
        "schedule key {key:?} must not contain whitespace"
    );
    ensure!(
        !key.starts_with('/') && !key.ends_with('/') && !key.contains("//"),
        "schedule key {key:?} must not start/end with `/` or contain `//`"
    );
    Ok(key.to_owned())
}

/// Deterministic anchor ID for one schedule `(host, key)`.
pub fn schedule_anchor(host: HostKey, key: &str) -> Id {
    let key_handle = crate::spawn::text_handle(key);
    entity! { _ @
        metadata::tag: KIND_SCHEDULE_ANCHOR,
        placement::host: host,
        metadata::name: key_handle,
    }
    .root()
    .expect("schedule anchor root")
}

/// Configuration for installing or updating a scheduled-occurrence rule on `host`.
#[derive(Clone, Debug)]
pub struct ScheduleSpec {
    pub key: String,
    pub cadence: Cadence,
    pub host: HostKey,
    pub spawner: String,
    pub name: Option<String>,
    pub brief: Option<String>,
    pub provider: Provider,
    pub effort: Option<String>,
    pub relative_workdir: Option<String>,
    pub scheduled: bool,
    pub reason: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct StoredConfig {
    anchor: Id,
    key: String,
    host: HostKey,
    cadence: Cadence,
    zooid: Id,
    spawner: Id,
    name: Option<String>,
    brief: Option<TextHandle>,
    provider: Provider,
    effort: Option<String>,
    relative_workdir: Option<String>,
    scheduled: bool,
    reason: Option<String>,
}

/// Read-only status of one active schedule on this host.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ScheduleStatus {
    pub anchor: Id,
    pub key: String,
    pub cadence: String,
    pub zooid: Id,
    pub name: Option<String>,
    pub provider: Provider,
    pub effort: Option<String>,
    pub relative_workdir: Option<String>,
    pub scheduled: bool,
    pub latest_due_slot: Option<String>,
    pub latest_due_submitted: bool,
    pub next_slot: String,
    pub next_due_at: Epoch,
}

fn environment_reading(facts: &impl TriblePattern) -> Result<Option<Id>> {
    super::environment_reading(facts, "scheduled occurrences disabled")
}

fn read_text<R: BlobStoreGet + ?Sized>(reader: &R, handle: TextHandle) -> Result<String> {
    Ok(reader
        .get::<View<str>, blobencodings::UTF8String>(handle)
        .map_err(|e| anyhow!("read schedule blob: {e}"))?
        .to_string())
}

fn resolve_head_for_anchor(
    facts: &impl TriblePattern,
    host: HostKey,
    anchor: Id,
) -> Result<Option<Id>> {
    let candidates = find!(id: Id, pattern!(facts, [{ ?id @
        metadata::tag: KIND_SCHEDULE,
        placement::host: host,
        rules::schedule_anchor: anchor,
    }]));
    match sole(
        &ObservationOrder::new(facts, metadata::supersedes.id()),
        candidates,
    ) {
        Resolution::Empty => Ok(None),
        Resolution::Sole(id) => Ok(Some(id)),
        Resolution::Fork(_) => bail!("forked schedule configuration for anchor {anchor:x}"),
    }
}

fn decode_schedule<R: BlobStoreGet + ?Sized>(
    facts: &impl TriblePattern,
    reader: &R,
    id: Id,
    host: HostKey,
    anchor: Id,
) -> Result<Option<(Id, StoredConfig, Epoch)>> {
    if exists!(pattern!(facts, [{ id @ metadata::tag: TAG_SCHEDULE_DISABLED }])) {
        return Ok(None);
    }
    let mut rows = find!(
        (
            key_h: TextHandle,
            cadence_h: TextHandle,
            zooid: Id,
            spawner: Id,
            provider_h: TextHandle,
            at: (Epoch, Epoch)
        ),
        pattern!(facts, [{ id @
            metadata::name: ?key_h,
            rules::schedule_cadence: ?cadence_h,
            placement::zooid: ?zooid,
            author::author: ?spawner,
            placement::provider: ?provider_h,
            metadata::created_at: ?at,
        }])
    );
    let Some((key_h, cadence_h, zooid, spawner, provider_h, (at, _))) = rows.next() else {
        bail!("incomplete schedule configuration {id:x}");
    };
    ensure!(
        rows.next().is_none(),
        "ambiguous schedule configuration {id:x}"
    );
    let key = read_text(reader, key_h)?;
    let cadence: Cadence = read_text(reader, cadence_h)?.parse()?;
    let provider = Provider::parse(&read_text(reader, provider_h)?)?;
    let name = find!(h: TextHandle, pattern!(facts, [{ id @ placement::name: ?h }]))
        .next()
        .map(|h| read_text(reader, h))
        .transpose()?;
    let brief = find!(h: TextHandle, pattern!(facts, [{ id @ placement::brief: ?h }])).next();
    let effort = find!(h: TextHandle, pattern!(facts, [{ id @ placement::effort: ?h }]))
        .next()
        .map(|h| read_text(reader, h))
        .transpose()?;
    let relative_workdir =
        find!(h: TextHandle, pattern!(facts, [{ id @ placement::relative_workdir: ?h }]))
            .next()
            .map(|h| read_text(reader, h))
            .transpose()?;
    let reason = find!(h: TextHandle, pattern!(facts, [{ id @ placement::reason: ?h }]))
        .next()
        .map(|h| read_text(reader, h))
        .transpose()?;
    let scheduled = exists!(pattern!(facts, [{ id @ metadata::tag: TAG_SCHEDULED }]));
    Ok(Some((
        id,
        StoredConfig {
            anchor,
            key,
            host,
            cadence,
            zooid,
            spawner,
            name,
            brief,
            provider,
            effort,
            relative_workdir,
            scheduled,
            reason,
        },
        at,
    )))
}

fn active_schedules<R: BlobStoreGet + ?Sized>(
    facts: &impl TriblePattern,
    reader: &R,
    host: HostKey,
) -> Result<Vec<(Id, StoredConfig, Epoch)>> {
    let anchors: BTreeSet<Id> = find!(anchor: Id, pattern!(facts, [{ _?id @
        metadata::tag: KIND_SCHEDULE,
        placement::host: host,
        rules::schedule_anchor: ?anchor,
    }]))
    .collect();
    let mut active = Vec::new();
    for anchor in anchors {
        if let Some(head_id) = resolve_head_for_anchor(facts, host, anchor)? {
            if let Some(entry) = decode_schedule(facts, reader, head_id, host, anchor)? {
                active.push(entry);
            }
        }
    }
    active.sort_by(|a, b| {
        a.1.key
            .cmp(&b.1.key)
            .then_with(|| a.1.anchor.cmp(&b.1.anchor))
    });
    Ok(active)
}

/// Parse `src/rules/schedule.rules` with exact encoding-derived attribute IDs.
pub fn program() -> Result<Fragment> {
    let header: String = [
        ("scheduled_anchor", rules::scheduled_anchor.id()),
        ("scheduled_slot", rules::scheduled_slot.id()),
        ("schedule_due_at", rules::schedule_due_at.id()),
        ("due_schedule", rules::due_schedule.id()),
        ("due_slot", rules::due_slot.id()),
        ("due_in", rules::due_in.id()),
    ]
    .into_iter()
    .map(|(name, id)| format!("alias {name} = id\"{id:x}\";\n"))
    .collect();
    text::parse(
        format!("{header}{}", include_str!("schedule.rules"))
            .into_bytes()
            .into(),
    )
    .context("parse schedule.rules")
}

/// Install or update a scheduled-occurrence rule on `spec.host`.
///
/// Selects `SCHEDULE_REVISION` in `ENVIRONMENT_ANCHOR` once if absent
/// (inheriting predecessor `created_at` and all `rules::idle` attributes so
/// `idle`'s activation clock is preserved and concurrent installs converge),
/// and publishes a per-`(host, key)` `KIND_SCHEDULE` register entry.
pub fn install(storage: &Storage, spec: &ScheduleSpec) -> Result<Id> {
    let key = validate_key(&spec.key)?;
    if let Some(effort) = &spec.effort {
        ensure!(
            crate::spawn::EFFORTS.contains(&effort.as_str()),
            "effort {:?} is not one of {}",
            effort,
            crate::spawn::EFFORTS.join(", ")
        );
    }
    let relative_workdir = spec
        .relative_workdir
        .as_deref()
        .map(crate::spawn::occurrence::portable_workdir)
        .transpose()?;
    // Validate scheduled + provider compatibility up front, matching `zooid_spawn`.
    if spec.scheduled {
        ensure!(
            matches!(
                spec.provider,
                Provider::Claude | Provider::Codex | Provider::Auto
            ),
            "scheduled one-shot runs require provider claude, codex, or auto (got {})",
            spec.provider.name()
        );
    }
    let relations = Relations::with_storage(storage.clone());
    let spawner_id = relations
        .person_state(&spec.spawner)?
        .filter(|person| !person.retired)
        .context("schedule spawner must be an active Relations person")?
        .person;

    // Resolve target zooid identity (named existing zooid, active persona becoming
    // a zooid with brief, or brief-named zooid).
    let (zooid, resolved_name, brief_handle, brief_text) = match (&spec.name, &spec.brief) {
        (Some(name), brief_opt) => {
            let trimmed = name.trim();
            ensure!(!trimmed.is_empty(), "schedule zooid name is empty");
            let name_h = crate::spawn::text_handle(trimmed);
            let existing: Vec<Id> = storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
                let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
                let facts = crate::storage::stored_canonical_facts_complete(&reader, root)?;
                Ok(find!(z: Id, pattern!(&facts, [{ ?z @
                    metadata::tag: KIND_SPAWN,
                    placement::name: name_h,
                }]))
                .collect())
            })?;
            match existing.as_slice() {
                [zooid_id] => {
                    let (bh, bt) = match brief_opt {
                        Some(text) => {
                            let (_, _, h) = crate::spawn::spawn_core(text)?;
                            (Some(h), Some(text.clone()))
                        }
                        None => (None, None),
                    };
                    (*zooid_id, Some(trimmed.to_owned()), bh, bt)
                }
                many if many.len() > 1 => {
                    bail!("several zooids share the name {trimmed:?}");
                }
                _ => {
                    let person = relations
                        .person_state(trimmed)?
                        .filter(|p| !p.retired)
                        .with_context(|| {
                            format!("unknown zooid or inactive persona {trimmed:?}")
                        })?;
                    let label = relations.label(person.person)?;
                    let brief = brief_opt
                        .as_deref()
                        .context("naming a persona that is not a zooid yet requires a brief")?;
                    let (_, zooid_id, h) = crate::spawn::spawn_core(brief)?;
                    (zooid_id, Some(label), Some(h), Some(brief.to_owned()))
                }
            }
        }
        (None, Some(brief)) => {
            let (_, zooid_id, h) = crate::spawn::spawn_core(brief)?;
            (zooid_id, None, Some(h), Some(brief.clone()))
        }
        (None, None) => bail!("schedule requires either `name` (existing zooid) or `brief`"),
    };

    let anchor = schedule_anchor(spec.host, &key);
    let desired = StoredConfig {
        anchor,
        key: key.clone(),
        host: spec.host,
        cadence: spec.cadence.clone(),
        zooid,
        spawner: spawner_id,
        name: resolved_name.clone(),
        brief: brief_handle,
        provider: spec.provider,
        effort: spec.effort.clone(),
        relative_workdir: relative_workdir.clone(),
        scheduled: spec.scheduled,
        reason: spec.reason.clone(),
    };

    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let local: HostKey = node
            .place()
            .context("schedule requires a named placement host")?
            .to_inline();
        ensure!(local == spec.host, "install on the designated host");
        let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
        let facts = super::prepare_and_read_complete(writer, runtime, root)?;
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());

        let env_merge = super::merge_environment_reading(&facts, &[SCHEDULE_REVISION], None);
        let prev_head_id = resolve_head_for_anchor(&facts, spec.host, anchor)?;
        let prev_active = prev_head_id
            .map(|id| decode_schedule(&facts, &reader, id, spec.host, anchor))
            .transpose()?
            .flatten();
        let config_unchanged = prev_active
            .as_ref()
            .is_some_and(|(_, current, _)| *current == desired);
        if env_merge.is_none() && config_unchanged {
            return Ok(anchor);
        }

        let mut fragment = Fragment::empty();
        let now_point = crate::clock::point_now()?;
        if let Some(merged_env) = env_merge {
            fragment += program()?;
            fragment += merged_env;
        }

        if !config_unchanged {
            let key_h = fragment.put::<blobencodings::UTF8String, _>(desired.key.clone());
            let cadence_h =
                fragment.put::<blobencodings::UTF8String, _>(desired.cadence.to_string());
            let provider_h =
                fragment.put::<blobencodings::UTF8String, _>(desired.provider.name().to_owned());
            let name_h = desired
                .name
                .as_ref()
                .map(|n| fragment.put::<blobencodings::UTF8String, _>(n.clone()));
            if let Some(text) = brief_text {
                fragment.put::<blobencodings::UTF8String, _>(text);
            }
            let effort_h = desired
                .effort
                .as_ref()
                .map(|e| fragment.put::<blobencodings::UTF8String, _>(e.clone()));
            let workdir_h = desired
                .relative_workdir
                .as_ref()
                .map(|w| fragment.put::<blobencodings::UTF8String, _>(w.clone()));
            let reason_h = desired
                .reason
                .as_ref()
                .map(|r| fragment.put::<blobencodings::UTF8String, _>(r.clone()));

            fragment += entity! {
                metadata::tag: KIND_SCHEDULE,
                metadata::tag?: desired.scheduled.then_some(TAG_SCHEDULED),
                rules::schedule_anchor: anchor,
                metadata::name: key_h,
                rules::schedule_cadence: cadence_h,
                placement::host: desired.host,
                placement::zooid: desired.zooid,
                author::author: desired.spawner,
                placement::provider: provider_h,
                placement::name?: name_h,
                placement::brief?: desired.brief,
                placement::effort?: effort_h,
                placement::relative_workdir?: workdir_h,
                placement::reason?: reason_h,
                metadata::supersedes?: prev_head_id,
                metadata::created_at: now_point,
            };
        }

        writer.commit(root, fragment)?;
        writer.ensure_downstream(root)?;
        writer.store().flush()?;
        Ok(anchor)
    })
}

/// Disable (disarm) an installed schedule by `key` on `host`.
///
/// Supersedes the schedule's register head with a `TAG_SCHEDULE_DISABLED` entry
/// without disturbing `ENVIRONMENT_ANCHOR` or any other schedules or rules.
/// Returns `true` if an active schedule was disabled, `false` if already absent/disabled.
pub fn disable(storage: &Storage, host: HostKey, key: &str) -> Result<bool> {
    let key = validate_key(key)?;
    let anchor = schedule_anchor(host, &key);
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let local: HostKey = node
            .place()
            .context("schedule requires a named placement host")?
            .to_inline();
        ensure!(local == host, "disable on the designated host");
        let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let facts = crate::storage::stored_canonical_facts_complete(&reader, root)?;
        let Some(prev_head_id) = resolve_head_for_anchor(&facts, host, anchor)? else {
            return Ok(false);
        };
        if exists!(pattern!(&facts, [{ prev_head_id @ metadata::tag: TAG_SCHEDULE_DISABLED }])) {
            return Ok(false);
        }
        let mut fragment = Fragment::empty();
        let key_h = fragment.put::<blobencodings::UTF8String, _>(key);
        fragment += entity! {
            metadata::tag: KIND_SCHEDULE,
            metadata::tag: TAG_SCHEDULE_DISABLED,
            rules::schedule_anchor: anchor,
            metadata::name: key_h,
            placement::host: host,
            metadata::supersedes: prev_head_id,
            metadata::created_at: crate::clock::point_now()?,
        };
        writer.commit(root, fragment)?;
        writer.ensure_downstream(root)?;
        writer.store().flush()?;
        Ok(true)
    })
}

fn routes_ready_for_list(storage: &Storage) -> bool {
    storage
        .collection_routes()
        .is_none_or(|routes| routes.contains_key(&RULES))
}

fn routes_ready_for_observer(storage: &Storage) -> bool {
    storage.collection_routes().is_none_or(|routes| {
        routes.contains_key(&RULES) && routes.contains_key(&SPAWN) && routes.contains_key(&MESSAGE)
    })
}

fn slot_submitted_in(spawn_facts: &impl TriblePattern, zooid: Id, slot: &str) -> bool {
    let slot_handle = crate::spawn::text_handle(slot);
    exists!(pattern!(spawn_facts, [{ _?occ @
        metadata::tag: KIND_OCCURRENCE,
        placement::zooid: zooid,
        placement::slot: slot_handle,
    }]))
}

/// True once `slot` has been satisfied either by a legacy direct occurrence or
/// by an applied Message-first `spawn::demand` conclusion (`?due` keyed on
/// `(due_schedule, due_slot)`). Checking the applied `demand_event` on `SPAWN`
/// means an interrupted handoff after committing the Message (before committing
/// `SPAWN`) still retries and completes placement without sending a duplicate
/// Message, while an already-applied date never re-fires even if the schedule's
/// deadline is edited on the same date.
fn due_satisfied_in(
    rules_facts: &impl TriblePattern,
    spawn_facts: &impl TriblePattern,
    anchor: Id,
    zooid: Id,
    slot: &str,
) -> bool {
    if slot_submitted_in(spawn_facts, zooid, slot) {
        return true;
    }
    let slot_h = crate::spawn::text_handle(slot);
    find!(due: Id, pattern!(rules_facts, [{ ?due @
        rules::due_schedule: anchor,
        rules::due_slot: slot_h,
    }]))
    .any(|due_id| {
        crate::spawn::demand::applied_declarations(spawn_facts, zooid, due_id)
            .next()
            .is_some()
    })
}

/// List every active schedule on this host with its next due slot. Pure read-only.
pub fn list(storage: &Storage, now: Epoch) -> Result<Vec<ScheduleStatus>> {
    if !routes_ready_for_list(storage) {
        return Ok(vec![]);
    }
    let has_spawn = storage
        .collection_routes()
        .is_none_or(|routes| routes.contains_key(&SPAWN));
    let (schedules, rules_facts, spawn_facts) = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let Some(place) = node.place() else {
            return Ok((
                vec![],
                crate::storage::empty_facts()?,
                crate::storage::empty_facts()?,
            ));
        };
        let host: HostKey = place.to_inline();
        let rules_root = storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
        let spawn_root = if has_spawn {
            Some(storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?)
        } else {
            None
        };
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let facts = crate::storage::stored_canonical_facts_view(&reader, rules_root)?;
        let active = active_schedules(&facts, &reader, host)?;
        let spawn_facts = match spawn_root {
            Some(root) => super::related_facts_read(&reader, root, rules_root, &facts)?,
            None => crate::storage::empty_facts()?,
        };
        Ok((active, facts, spawn_facts))
    })?;
    let mut out = Vec::with_capacity(schedules.len());
    for (_, cfg, installed_at) in schedules {
        let latest_due = cfg
            .cadence
            .latest_due_at_or_before(&cfg.key, installed_at, now)?;
        let (latest_due_slot, latest_due_submitted) = match latest_due {
            Some(due) => {
                let submitted =
                    due_satisfied_in(&rules_facts, &spawn_facts, cfg.anchor, cfg.zooid, &due.slot);
                (Some(due.slot), submitted)
            }
            None => (None, false),
        };
        let next = cfg.cadence.next_due_after(&cfg.key, installed_at, now)?;
        let next_due_at = next.due_epoch();
        out.push(ScheduleStatus {
            anchor: cfg.anchor,
            key: cfg.key,
            cadence: cfg.cadence.to_string(),
            zooid: cfg.zooid,
            name: cfg.name,
            provider: cfg.provider,
            effort: cfg.effort,
            relative_workdir: cfg.relative_workdir,
            scheduled: cfg.scheduled,
            latest_due_slot,
            latest_due_submitted,
            next_slot: next.slot,
            next_due_at,
        });
    }
    Ok(out)
}

fn observation_fragment(config_id: Id, anchor: Id, slot: &ScheduleSlot) -> Fragment {
    let time: Inline<inlineencodings::NsTAIInterval> = (slot.due_at_ns, slot.due_at_ns)
        .try_to_inline()
        .expect("point interval");
    let mut fragment = Fragment::empty();
    let slot_h = fragment.put::<blobencodings::UTF8String, _>(slot.slot.clone());
    fragment += entity! {
        rules::observed_under: config_id,
        rules::scheduled_anchor: anchor,
        rules::scheduled_slot: slot_h,
        rules::schedule_due_at: time,
    };
    fragment
}

fn find_observation(
    facts: &impl TriblePattern,
    config_id: Id,
    anchor: Id,
    slot: &ScheduleSlot,
) -> Option<Id> {
    let time: Inline<inlineencodings::NsTAIInterval> = (slot.due_at_ns, slot.due_at_ns)
        .try_to_inline()
        .expect("point interval");
    let slot_h = crate::spawn::text_handle(&slot.slot);
    find!(obs: Id, pattern!(facts, [{ ?obs @
        rules::observed_under: config_id,
        rules::scheduled_anchor: anchor,
        rules::scheduled_slot: slot_h,
        rules::schedule_due_at: time,
    }]))
    .next()
}

fn find_conclusion(
    facts: &impl TriblePattern,
    anchor: Id,
    slot: &str,
    observation: Id,
) -> Option<Id> {
    let slot_h = crate::spawn::text_handle(slot);
    find!(due: Id, pattern!(facts, [{ ?due @
        rules::due_schedule: anchor,
        rules::due_slot: slot_h,
        rules::due_in: observation,
    }]))
    .next()
}

fn can_place_on_host(
    spawn_facts: &impl TriblePattern,
    reader: &impl BlobStoreGet,
    zooid: Id,
    host: HostKey,
) -> Result<bool> {
    let heads = declared_view(spawn_facts, reader, zooid).heads;
    Ok(match heads.as_slice() {
        [] => true,
        [head] => {
            matches!(head.single_place()?, Place::Rest) || head.single_place()? == Place::Host(host)
        }
        _ => false,
    })
}

type Frame = Cover<blobencodings::SimpleArchive>;

/// Keep one per placement worker. Only PATCH-backed source covers and the next
/// wakeup deadline survive an observation. Neither a clock tick nor a restart
/// writes another fact for an already-armed or already-submitted slot.
#[derive(Default)]
pub struct Observer {
    seen: Option<(Frame, Option<Frame>)>,
    recheck_at: Option<i128>,
    watch: crate::storage::ScopeWatch,
    watched_at: Option<i128>,
    retry: Option<std::time::Instant>,
}

impl Observer {
    /// Called beside `rules::idle::Observer` and `rules::peer_silence::Observer`
    /// before normal placement. Errors back off independently of the supplied
    /// wall clock so failing reads cannot busy-loop.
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
            let Some(place) = node.place() else {
                return Ok(None);
            };
            let local: HostKey = place.to_inline();
            if local != host {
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
            let rules_root =
                storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
            let reader = AcquiringReader::new(observed.clone(), runtime.clone());
            let selected_rules = reader.collection_acquiring(rules_root)?;
            let rules_frame = selected_rules.cover().clone();
            let same = self.seen.as_ref().filter(|(old, _)| *old == rules_frame);
            if matches!(same, Some((_, None))) {
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            }
            let mut spawn_snapshot = None;
            if let Some((_, Some(old_spawn))) = same {
                let spawn_root =
                    storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
                let cur_spawn = if spawn_root.handle() == rules_root.handle() {
                    rules_frame.clone()
                } else {
                    reader.collection_acquiring(spawn_root)?.cover().clone()
                };
                if *old_spawn == cur_spawn && self.recheck_at.is_none_or(|at| now_ns < at) {
                    self.watch
                        .record_dependencies(sampled, key, observed.dependencies());
                    self.watched_at = Some(now_ns);
                    return Ok(None);
                }
                spawn_snapshot = Some((cur_spawn, spawn_root));
            }
            let rules_facts = crate::storage::stored_canonical_facts_complete(&reader, rules_root)?;
            let env_selected = environment_reading(&rules_facts)?.is_some_and(|env_id| {
                exists!(pattern!(&rules_facts, [
                    { env_id @ environment::selects: SCHEDULE_REVISION }
                ]))
            });
            let active = active_schedules(&rules_facts, &reader, host)?;
            if !env_selected || active.is_empty() {
                self.seen = Some((rules_frame, None));
                self.recheck_at = None;
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            }
            let (spawn_frame, spawn_root) = match spawn_snapshot {
                Some(pair) => pair,
                None => {
                    let spawn_root =
                        storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
                    let spawn_frame = if spawn_root.handle() == rules_root.handle() {
                        rules_frame.clone()
                    } else {
                        reader.collection_acquiring(spawn_root)?.cover().clone()
                    };
                    (spawn_frame, spawn_root)
                }
            };
            let spawn_facts = super::related_facts(&reader, spawn_root, rules_root, &rules_facts)?;
            let mut briefs: BTreeMap<TextHandle, String> = BTreeMap::new();
            for (_, cfg, _) in &active {
                if let Some(handle) = cfg.brief {
                    if !briefs.contains_key(&handle) {
                        briefs.insert(handle, read_text(&reader, handle)?);
                    }
                }
            }
            Ok(Some((
                rules_frame,
                spawn_frame,
                rules_facts,
                spawn_facts,
                active,
                briefs,
            )))
        })?;

        let Some((rules_frame, spawn_frame, rules_facts, spawn_facts, active, briefs)) = changed
        else {
            return Ok(());
        };

        let mut sensed = Fragment::empty();
        let mut to_submit: Vec<(Id, StoredConfig, Epoch, ScheduleSlot, Id)> = Vec::new();
        let mut recheck_at: Option<i128> = None;

        for (config_id, cfg, installed_at) in active {
            let latest_due = cfg
                .cadence
                .latest_due_at_or_before(&cfg.key, installed_at, now)?;
            let unsubmitted_due = latest_due.filter(|due| {
                !due_satisfied_in(&rules_facts, &spawn_facts, cfg.anchor, cfg.zooid, &due.slot)
            });
            if let Some(due) = unsubmitted_due {
                if let Some(obs_id) = find_observation(&rules_facts, config_id, cfg.anchor, &due) {
                    if let Some(due_id) =
                        find_conclusion(&rules_facts, cfg.anchor, &due.slot, obs_id)
                    {
                        if now_ns >= due.due_at_ns {
                            to_submit.push((config_id, cfg, installed_at, due, due_id));
                        }
                    }
                } else {
                    sensed += observation_fragment(config_id, cfg.anchor, &due);
                }
            } else {
                let next = cfg.cadence.next_due_after(&cfg.key, installed_at, now)?;
                if find_observation(&rules_facts, config_id, cfg.anchor, &next).is_none() {
                    sensed += observation_fragment(config_id, cfg.anchor, &next);
                }
                recheck_at = Some(recheck_at.map_or(next.due_at_ns, |t| t.min(next.due_at_ns)));
            }
        }

        let mut wrote = false;
        if !sensed.facts().is_empty() {
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
                writer.commit(root, sensed)?;
                writer.ensure_downstream(root)?;
                writer.store().flush()?;
                Ok(())
            })?;
            wrote = true;
        }

        let mut next_sensed = Fragment::empty();
        let mut failures = Vec::new();
        for (config_id, cfg, installed_at, due, due_id) in to_submit {
            // Revalidate current RULES head and SPAWN placement before acting.
            let still_eligible = storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let rules_root =
                    storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
                let spawn_root =
                    storage.open_collection_read_as(writer.store(), SPAWN, &node, runtime)?;
                let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
                let cur_rules =
                    crate::storage::stored_canonical_facts_complete(&reader, rules_root)?;
                if resolve_head_for_anchor(&cur_rules, host, cfg.anchor)? != Some(config_id) {
                    return Ok(false);
                }
                if exists!(
                    pattern!(&cur_rules, [{ config_id @ metadata::tag: TAG_SCHEDULE_DISABLED }])
                ) {
                    return Ok(false);
                }
                let cur_spawn = super::related_facts(&reader, spawn_root, rules_root, &cur_rules)?;
                if due_satisfied_in(&cur_rules, &cur_spawn, cfg.anchor, cfg.zooid, &due.slot) {
                    return Ok(false);
                }
                can_place_on_host(&cur_spawn, &reader, cfg.zooid, host)
            })?;
            if !still_eligible {
                continue;
            }
            let brief = cfg.brief.and_then(|h| briefs.get(&h)).cloned();
            let reason = cfg
                .reason
                .clone()
                .or_else(|| Some(format!("Scheduled occurrence {}", due.slot)));
            let body = match cfg.reason.as_deref() {
                Some(why) => format!(
                    "Scheduled run {} ({}): {why} [event {:x}]",
                    cfg.key, due.slot, due_id
                ),
                None => format!(
                    "Scheduled run {} ({}). [event {:x}]",
                    cfg.key, due.slot, due_id
                ),
            };
            if let Err(error) = spawn.demand_with(&DemandOptions {
                zooid: Some(cfg.zooid),
                name: cfg.name.as_deref(),
                brief: brief.as_deref(),
                author: cfg.spawner,
                host,
                event: due_id,
                body: &body,
                now: crate::clock::point_now()?,
                previous_policy: &[],
                launch: LaunchWish {
                    rights: None,
                    provider: Some(cfg.provider),
                    effort: cfg.effort.clone(),
                    relative_workdir: cfg.relative_workdir.clone(),
                    scheduled: cfg.scheduled,
                    addressed_only: false,
                },
                reason: reason.as_deref(),
            }) {
                failures.push(format!("submitting {}: {error:#}", due.slot));
                continue;
            }
            wrote = true;

            // Immediately arm the next upcoming slot so CollectionDriver sets next_deadline().
            let next = cfg.cadence.next_due_after(&cfg.key, installed_at, now)?;
            if find_observation(&rules_facts, config_id, cfg.anchor, &next).is_none() {
                next_sensed += observation_fragment(config_id, cfg.anchor, &next);
            }
            recheck_at = Some(recheck_at.map_or(next.due_at_ns, |t| t.min(next.due_at_ns)));
        }

        if !next_sensed.facts().is_empty() {
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
                writer.commit(root, next_sensed)?;
                writer.ensure_downstream(root)?;
                writer.store().flush()?;
                Ok(())
            })?;
            wrote = true;
        }

        // Report after arming successful jobs. A failed demand must be retried
        // after backoff even if neither RULES nor SPAWN changes.
        if !failures.is_empty() {
            self.seen = None;
            bail!("{}", failures.join("; "));
        }
        if wrote {
            self.seen = None;
        } else {
            self.seen = Some((rules_frame, Some(spawn_frame)));
        }
        self.recheck_at = recheck_at;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relations::ProfileInput;
    use crate::rules::settle;
    use crate::schemas::message::KIND_MESSAGE_ID;
    use crate::schemas::spawn::KIND_RUN;
    use crate::spawn::declaration::{
        interrupt_next_demand, DeclareWish, DespawnRequest, PlaceWish, SpawnRequest,
    };
    use crate::spawn::LaunchConfig;
    use chrono::TimeZone;
    use triblespace::core::reactive::analysis::{analyze as analyze_rules, TerminationVerdict};
    use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
    use triblespace::core::repo::pile::Pile;

    fn publish_spawn_facts(storage: &Storage, fragment: Fragment) {
        storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_write_as(writer.store(), SPAWN, &node, runtime)?;
                writer.commit(root, fragment)?;
                writer.ensure_downstream(root)?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
    }

    fn demand_messages(storage: &Storage, zooid: Id) -> Vec<Id> {
        storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_read_as(writer.store(), MESSAGE, &node, runtime)?;
                let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
                let facts: TribleSet = reader.collection_acquiring(root)?.view()?;
                Ok(find!(id: Id, pattern!(&facts, [{ ?id @
                    metadata::tag: KIND_MESSAGE_ID,
                    placement::zooid: zooid,
                    placement::demand_event: _?ev,
                }]))
                .collect())
            })
            .unwrap()
    }

    fn fixture() -> (tempfile::TempDir, Storage, Spawn, HostKey, String) {
        schedule_fixture(false)
    }

    fn schedule_fixture(shared: bool) -> (tempfile::TempDir, Storage, Spawn, HostKey, String) {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("schedule.pile");
        let key = dir.path().join("schedule.key");
        std::fs::File::create(&pile).unwrap();
        Pile::open(&pile).unwrap().close().unwrap();
        let signer = triblespace::core::signing_key_file::init(&key).unwrap();
        let host: HostKey = signer.verifying_key().to_inline();
        let storage = Storage::new(pile, Some(key));
        let storage = if shared {
            let root = storage
                .with_store(|store, signer, runtime| {
                    Ok(storage
                        .open_collection_write(store, RULES, signer.verifying_key(), runtime)?
                        .handle())
                })
                .unwrap();
            storage.with_collections(
                crate::collection_names::table()
                    .into_iter()
                    .map(|(role, _)| (role, root))
                    .collect(),
            )
        } else {
            storage
        };
        let spawner = "agent-owner".to_owned();
        add_spawner(&storage, &spawner);
        let launch = LaunchConfig::under_home(dir.path());
        let spawn = Spawn::new(storage.clone(), launch);
        (dir, storage, spawn, host, spawner)
    }

    fn add_spawner(storage: &Storage, label: &str) {
        let relations = Relations::with_storage(storage.clone());
        relations
            .add(
                ProfileInput {
                    label: label.into(),
                    affinities: vec!["zooid".into()],
                    ..Default::default()
                },
                None,
                &[],
            )
            .unwrap();
    }

    fn run_driver_at(storage: &Storage, now: Epoch) -> (usize, usize, Option<i128>) {
        storage
            .with_store(|store, signer, runtime| {
                let root =
                    storage.open_collection_write(store, RULES, signer.verifying_key(), runtime)?;
                let mut driver = CollectionDriver::new(
                    root,
                    ENVIRONMENT_ANCHOR,
                    signer.clone(),
                    Bounds::default(),
                );
                let step = driver.poll_at(store, nanos(now))?;
                if !step.commits.is_empty() {
                    runtime.block_on(crate::storage::ensure_downstream(store, root, signer))?;
                }
                store.flush()?;
                Ok((step.firings, step.commits.len(), driver.next_deadline()))
            })
            .unwrap()
    }

    #[test]
    fn schedule_program_is_weakly_acyclic() {
        let frag = program().unwrap();
        let facts = frag.into_facts();
        let analysis = analyze_rules(&facts, vec![SCHEDULE_REVISION]).unwrap();
        assert_eq!(
            analysis.termination,
            TerminationVerdict::WeaklyAcyclic {
                max_construct_rank: 1,
                cyclic_copy_sccs: 0,
            }
        );
        assert_eq!(analysis.rules.len(), 1);
    }

    #[test]
    fn cadence_parsing_and_berlin_dst_transitions() {
        let daily: Cadence = "daily 07:30 Europe/Berlin".parse().unwrap();
        assert_eq!(daily.to_string(), "daily 07:30 Europe/Berlin");
        let every: Cadence = "every 6h".parse().unwrap();
        assert_eq!(every.to_string(), "every 21600s");
        assert!("daily 24:00 UTC".parse::<Cadence>().is_err());
        assert!("daily 07:30 Not/ATimezone".parse::<Cadence>().is_err());
        assert!("every 0s".parse::<Cadence>().is_err());
        assert!("every 500ms".parse::<Cadence>().is_err());
        assert!("weekly mon".parse::<Cadence>().is_err());

        // Winter (CET = UTC+1): 2026-12-19 07:30 Europe/Berlin == 06:30:00Z.
        let installed = utc_to_epoch(Utc.with_ymd_and_hms(2026, 12, 18, 17, 0, 0).unwrap());
        let before = utc_to_epoch(Utc.with_ymd_and_hms(2026, 12, 19, 6, 29, 59).unwrap());
        assert_eq!(
            daily
                .latest_due_at_or_before("digest", installed, before)
                .unwrap(),
            None
        );
        let next = daily.next_due_after("digest", installed, before).unwrap();
        assert_eq!(next.slot, "digest/2026-12-19");
        assert_eq!(
            epoch_to_utc(next.due_epoch()).unwrap(),
            Utc.with_ymd_and_hms(2026, 12, 19, 6, 30, 0).unwrap()
        );

        // Summer (CEST = UTC+2): 2026-06-19 07:30 Europe/Berlin == 05:30:00Z.
        let summer_installed = utc_to_epoch(Utc.with_ymd_and_hms(2026, 6, 18, 17, 0, 0).unwrap());
        let summer_next = daily
            .next_due_after("digest", summer_installed, summer_installed)
            .unwrap();
        assert_eq!(summer_next.slot, "digest/2026-06-19");
        assert_eq!(
            epoch_to_utc(summer_next.due_epoch()).unwrap(),
            Utc.with_ymd_and_hms(2026, 6, 19, 5, 30, 0).unwrap()
        );

        // Spring-forward gap: 2026-03-29 02:30 Europe/Berlin does not exist (02:00 -> 03:00 CEST = 01:00Z).
        let spring: Cadence = "daily 02:30 Europe/Berlin".parse().unwrap();
        let pre_spring = utc_to_epoch(Utc.with_ymd_and_hms(2026, 3, 28, 12, 0, 0).unwrap());
        let spring_next = spring
            .next_due_after("gap", pre_spring, pre_spring)
            .unwrap();
        assert_eq!(spring_next.slot, "gap/2026-03-29");
        assert_eq!(
            epoch_to_utc(spring_next.due_epoch()).unwrap(),
            Utc.with_ymd_and_hms(2026, 3, 29, 1, 0, 0).unwrap()
        );

        // Fall-back ambiguity: 2026-10-25 02:30 Europe/Berlin occurs twice (00:30Z CEST, 01:30Z CET) -> picks earliest 00:30Z.
        let pre_fall = utc_to_epoch(Utc.with_ymd_and_hms(2026, 10, 24, 12, 0, 0).unwrap());
        let fall_next = spring.next_due_after("ambig", pre_fall, pre_fall).unwrap();
        assert_eq!(fall_next.slot, "ambig/2026-10-25");
        assert_eq!(
            epoch_to_utc(fall_next.due_epoch()).unwrap(),
            Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap()
        );
    }

    #[test]
    fn clock_driven_schedule_arms_fires_places_with_auto_and_advances() {
        let (_dir, storage, spawn, host, spawner) = fixture();
        let brief = "Periodic brief for clock-driven schedule test.";
        let anchor = install(
            &storage,
            &ScheduleSpec {
                key: "periodic-check".into(),
                cadence: Cadence::Every { seconds: 60 },
                host,
                spawner: spawner.clone(),
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: Some("medium".into()),
                relative_workdir: Some("scratch/periodic".into()),
                scheduled: false,
                reason: Some("periodic check".into()),
            },
        )
        .unwrap();
        let installed_at = list(&storage, crate::clock::now().unwrap()).unwrap();
        assert_eq!(installed_at.len(), 1);
        assert_eq!(installed_at[0].anchor, anchor);
        assert_eq!(installed_at[0].provider, Provider::Auto);
        let first_due = installed_at[0].next_due_at;
        let first_slot = installed_at[0].next_slot.clone();
        let zooid = installed_at[0].zooid;

        let mut observer = Observer::default();
        // Before due: observer publishes ONE observation, driver sleeps until exact due_at.
        let before = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(first_due) - 10 * NS_PER_SEC,
        ));
        observer.observe(&spawn, host, before).unwrap();
        let (firings, commits, deadline) = run_driver_at(&storage, before);
        assert_eq!(firings, 0);
        assert_eq!(commits, 0);
        assert_eq!(deadline, Some(nanos(first_due)));
        assert!(spawn.occurrences(zooid).unwrap().is_empty());

        // Repeated observe before due is a no-op.
        observer.observe(&spawn, host, before).unwrap();
        assert!(spawn.occurrences(zooid).unwrap().is_empty());

        // At exact due_at: driver concludes @schedule, observer sends ONE dated
        // Message and places the zooid on host in one atomic SPAWN commit!
        let (firings, commits, _) = run_driver_at(&storage, first_due);
        assert_eq!(firings, 1);
        assert_eq!(commits, 1);
        observer.observe(&spawn, host, first_due).unwrap();

        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        let placed = spawn.placed(host).unwrap();
        let here = placed.here().find(|p| p.zooid == zooid).unwrap();
        assert_eq!(here.launch.provider, Some(Provider::Auto));
        assert_eq!(here.launch.effort.as_deref(), Some("medium"));
        assert_eq!(
            here.launch.relative_workdir.as_deref(),
            Some("scratch/periodic")
        );
        assert!(!here.launch.scheduled);
        // Non-scheduled wake from birth needs no separate occurrence: placement
        // starts the first context directly from the declaration.
        assert_eq!(here.pending, None);
        assert!(spawn.occurrences(zooid).unwrap().is_empty());
        let listed_after_1 = list(&storage, first_due).unwrap();
        assert_eq!(listed_after_1[0].latest_due_slot, Some(first_slot.clone()));
        assert!(listed_after_1[0].latest_due_submitted);

        // Repeated observe at the same instant sends no duplicate message and already armed slot 2.
        observer.observe(&spawn, host, first_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        let second_due = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(first_due) + 60 * NS_PER_SEC,
        ));
        // A reopened driver re-evaluates slot 1's already-stored conclusion with 0 commits,
        // and reports slot 2's exact due_at as next_deadline().
        let (_, commits_mid, next_deadline) = run_driver_at(&storage, first_due);
        assert_eq!(commits_mid, 0);
        assert_eq!(next_deadline, Some(nanos(second_due)));

        // Even if the zooid despawns cleanly (Place::Rest), slot 2 sends a fresh
        // dated message and re-places it on host in one atomic SPAWN commit!
        spawn
            .despawn(&DespawnRequest {
                name: here.name.clone(),
                persona: spawner,
                report: None,
                reason: Some("done with slot 1".into()),
            })
            .unwrap();
        assert!(spawn.placed(host).unwrap().here().all(|p| p.zooid != zooid));
        // The historical declaration still witnesses the completed slot.
        assert!(list(&storage, first_due).unwrap()[0].latest_due_submitted);

        let (_, commits2, _) = run_driver_at(&storage, second_due);
        assert_eq!(commits2, 1);
        observer.observe(&spawn, host, second_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 2);
        let placed2 = spawn.placed(host).unwrap();
        let here2 = placed2.here().find(|p| p.zooid == zooid).unwrap();
        assert_eq!(here2.pending, None);
        assert_ne!(here2.declaration, here.declaration);
    }

    #[test]
    fn downtime_catches_up_only_latest_slot_and_disable_stops_firing() {
        let (_dir, storage, spawn, host, spawner) = fixture();
        let brief = "Catch-up and disable test brief.";
        install(
            &storage,
            &ScheduleSpec {
                key: "catchup".into(),
                cadence: Cadence::Every { seconds: 60 },
                host,
                spawner,
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: None,
            },
        )
        .unwrap();
        let st = list(&storage, crate::clock::now().unwrap()).unwrap();
        let zooid = st[0].zooid;
        let first_due = st[0].next_due_at;
        // Jump 5 intervals forward as if the host was offline for 5 minutes.
        let five_later = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(first_due) + 4 * 60 * NS_PER_SEC + 5 * NS_PER_SEC,
        ));
        let mut observer = Observer::default();
        observer.observe(&spawn, host, five_later).unwrap();
        let (firings, commits, _) = run_driver_at(&storage, five_later);
        assert_eq!(firings, 1);
        assert_eq!(commits, 1);
        observer.observe(&spawn, host, five_later).unwrap();
        // Exactly ONE catch-up demand message + placement (the 5th slot), never 5 backfilled ones!
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        assert!(spawn.placed(host).unwrap().here().any(|p| p.zooid == zooid));

        // Disable stops any further slot firing.
        assert!(disable(&storage, host, "catchup").unwrap());
        assert!(!disable(&storage, host, "catchup").unwrap());
        assert!(list(&storage, five_later).unwrap().is_empty());

        let ten_later = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(five_later) + 5 * 60 * NS_PER_SEC,
        ));
        observer.observe(&spawn, host, ten_later).unwrap();
        let _ = run_driver_at(&storage, ten_later);
        observer.observe(&spawn, host, ten_later).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
    }

    #[test]
    fn retired_author_does_not_block_a_later_due_schedule() {
        let (dir, storage, spawn, host, owner) = fixture();
        let other = "other-owner";
        add_spawner(&storage, other);
        for (key, hour, author) in [("a-relay", "08", &*owner), ("b-planner", "09", other)] {
            install(
                &storage,
                &ScheduleSpec {
                    key: key.into(),
                    cadence: format!("daily {hour}:00 UTC").parse().unwrap(),
                    host,
                    spawner: author.into(),
                    name: None,
                    brief: Some(format!("Check {key}.")),
                    provider: Provider::Auto,
                    effort: None,
                    relative_workdir: None,
                    scheduled: true,
                    reason: None,
                },
            )
            .unwrap();
        }
        Relations::with_storage(storage.clone())
            .retire(&owner)
            .unwrap();
        let date = Utc::now().date_naive().succ_opt().unwrap();
        let due = utc_to_epoch(date.and_hms_opt(9, 0, 0).unwrap().and_utc());
        let mut observer = Observer::default();
        observer.observe(&spawn, host, due).unwrap();
        assert_eq!(run_driver_at(&storage, due).0, 2);

        let check = |observer: &mut Observer, spawn: &Spawn| {
            let err = observer.observe(spawn, host, due).unwrap_err();
            let report = format!("{err:#}");
            assert!(report.contains("is retired"), "{report}");
            let jobs = list(spawn.storage(), due).unwrap();
            let [bad, good] = jobs.as_slice() else {
                panic!("{jobs:?}")
            };
            assert_eq!(bad.latest_due_slot, Some(format!("a-relay/{date}")));
            assert_eq!(good.latest_due_slot, Some(format!("b-planner/{date}")));
            assert!(!bad.latest_due_submitted);
            assert!(demand_messages(spawn.storage(), bad.zooid).is_empty());
            assert!(spawn.occurrences(bad.zooid).unwrap().is_empty());
            assert!(good.latest_due_submitted, "{report}");
            assert!(report.contains(&format!("a-relay/{date}")), "{report}");
            let messages = demand_messages(spawn.storage(), good.zooid);
            assert_eq!(messages.len(), 1);
            let occurrences = spawn.occurrences(good.zooid).unwrap();
            assert_eq!(occurrences.len(), 1);
            let placed = spawn.placed(host).unwrap();
            let here = placed.here().find(|p| p.zooid == good.zooid).unwrap();
            assert_eq!(here.pending, Some(occurrences[0].id));
            assert!(spawn.show(&here.name).unwrap().runs.is_empty());
            (messages[0], occurrences[0].id)
        };
        let submitted = check(&mut observer, &spawn);
        // The healthy job already armed tomorrow, even while the relay failed.
        let tomorrow = due + HifiDuration::from_days(1.0);
        assert_eq!(run_driver_at(&storage, due).2, Some(nanos(tomorrow)));

        // Expire the backoff without sleeping. An unchanged pass must retry too.
        for _ in 0..2 {
            assert!(observer.retry.take().is_some());
            assert_eq!(check(&mut observer, &spawn), submitted);
        }
        drop((spawn, storage));
        let storage = Storage::new(
            dir.path().join("schedule.pile"),
            Some(dir.path().join("schedule.key")),
        );
        let spawn = Spawn::new(storage.clone(), LaunchConfig::under_home(dir.path()));
        let mut observer = Observer::default();
        assert_eq!(check(&mut observer, &spawn), submitted);

        // Only restoring the original author's eligibility releases the pending date.
        Relations::with_storage(storage.clone())
            .unretire(&owner)
            .unwrap();
        observer.retry = None;
        observer.observe(&spawn, host, due).unwrap();
        let recovered = list(&storage, due).unwrap();
        assert_eq!(recovered.len(), 2);
        for job in recovered {
            assert!(job.latest_due_submitted);
            assert_eq!(demand_messages(&storage, job.zooid).len(), 1);
            assert_eq!(spawn.occurrences(job.zooid).unwrap().len(), 1);
        }
    }

    #[test]
    fn interrupted_handoff_within_one_date_reuses_message_and_completes_placement() {
        let (_dir, storage, spawn, host, spawner) = fixture();
        let brief = "Interrupted schedule handoff test brief.";
        install(
            &storage,
            &ScheduleSpec {
                key: "nightly-care".into(),
                cadence: Cadence::Every { seconds: 60 },
                host,
                spawner,
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: Some("nightly check".into()),
            },
        )
        .unwrap();
        let st = list(&storage, crate::clock::now().unwrap()).unwrap();
        let zooid = st[0].zooid;
        let first_due = st[0].next_due_at;

        let mut observer = Observer::default();
        observer.observe(&spawn, host, first_due).unwrap();
        let (firings, commits, _) = run_driver_at(&storage, first_due);
        assert_eq!((firings, commits), (1, 1));

        // Inject crash right after committing the Message and BEFORE committing SPAWN.
        interrupt_next_demand();
        let err = observer.observe(&spawn, host, first_due).unwrap_err();
        assert!(format!("{err:#}").contains("interrupted after demand message"));
        // Message exists, SPAWN has no bare declaration, and slot is not yet satisfied.
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        assert!(spawn.placed(host).unwrap().here().all(|p| p.zooid != zooid));
        assert!(!list(&storage, first_due).unwrap()[0].latest_due_submitted);

        // Fresh observer retries at the same instant: reuses the exact same Message
        // (no duplicate!) and completes the atomic SPAWN placement.
        let mut retry_observer = Observer::default();
        retry_observer.observe(&spawn, host, first_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        assert!(spawn.placed(host).unwrap().here().any(|p| p.zooid == zooid));
        assert!(list(&storage, first_due).unwrap()[0].latest_due_submitted);
    }

    #[test]
    fn same_date_deadline_edit_dedups_message_while_next_date_fires() {
        let (_dir, storage, spawn, host, spawner) = fixture();
        let brief = "Same-date deadline edit dedup brief.";
        // Install a daily schedule and fire its first due date (say 2026-12-23 07:30 UTC).
        install(
            &storage,
            &ScheduleSpec {
                key: "digest".into(),
                cadence: "daily 07:30 UTC".parse().unwrap(),
                host,
                spawner: spawner.clone(),
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: Some("morning digest".into()),
            },
        )
        .unwrap();
        let st = list(&storage, crate::clock::now().unwrap()).unwrap();
        let zooid = st[0].zooid;
        let day1_due = st[0].next_due_at;
        let day1_slot = st[0].next_slot.clone();

        let mut observer = Observer::default();
        observer.observe(&spawn, host, day1_due).unwrap();
        let (firings, commits, _) = run_driver_at(&storage, day1_due);
        assert_eq!((firings, commits), (1, 1));
        observer.observe(&spawn, host, day1_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 1);

        // Edit the same schedule's daily deadline on the SAME date (07:30 -> 07:45 UTC).
        // The slot name (`digest/YYYY-MM-DD`) and its `?due` conclusion ID stay identical!
        install(
            &storage,
            &ScheduleSpec {
                key: "digest".into(),
                cadence: "daily 07:45 UTC".parse().unwrap(),
                host,
                spawner,
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: Some("edited morning digest".into()),
            },
        )
        .unwrap();
        let day1_edited = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(day1_due) + 20 * 60 * NS_PER_SEC,
        ));
        observer.observe(&spawn, host, day1_edited).unwrap();
        let _ = run_driver_at(&storage, day1_edited);
        observer.observe(&spawn, host, day1_edited).unwrap();
        // Same date must NOT send a second message!
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        let listed_day1 = list(&storage, day1_edited).unwrap();
        assert_eq!(listed_day1[0].latest_due_slot, Some(day1_slot.clone()));
        assert!(listed_day1[0].latest_due_submitted);

        // Tomorrow's date (`+24h`) gets a distinct `?due` ID and DOES send a fresh message!
        let day2_due = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(day1_due) + 24 * 3600 * NS_PER_SEC + 20 * 60 * NS_PER_SEC,
        ));
        observer.observe(&spawn, host, day2_due).unwrap();
        let (_, commits2, _) = run_driver_at(&storage, day2_due);
        assert_eq!(commits2, 1);
        observer.observe(&spawn, host, day2_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 2);
        let listed_day2 = list(&storage, day2_due).unwrap();
        assert_ne!(listed_day2[0].latest_due_slot, Some(day1_slot));
        assert!(listed_day2[0].latest_due_submitted);
    }

    #[test]
    fn quick_morning_digest_completing_before_next_date_wakes_again_without_despawn() {
        check_quiet_digest(false);
    }

    #[test]
    fn shared_daily_digest_recovers_an_interrupted_message_without_a_second_delivery() {
        check_quiet_digest(true);
    }

    fn check_quiet_digest(shared: bool) {
        let (dir, storage, spawn, host, spawner) = schedule_fixture(shared);
        let brief = "Quick morning digest test brief.";
        install(
            &storage,
            &ScheduleSpec {
                key: "quick-digest".into(),
                cadence: if shared {
                    "daily 07:30 Europe/Berlin".parse().unwrap()
                } else {
                    Cadence::Every { seconds: 60 }
                },
                host,
                spawner,
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: Some("quick digest".into()),
            },
        )
        .unwrap();
        let st = list(&storage, crate::clock::now().unwrap()).unwrap();
        let zooid = st[0].zooid;
        let first_due = st[0].next_due_at;

        let mut observer = Observer::default();
        observer.observe(&spawn, host, first_due).unwrap();
        let _ = run_driver_at(&storage, first_due);
        observer.observe(&spawn, host, first_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        let decl1 = spawn
            .placed(host)
            .unwrap()
            .here()
            .find(|p| p.zooid == zooid)
            .unwrap()
            .declaration;

        // Simulate Day 1 completing quickly (finished run realising `decl1`),
        // leaving the declaration standing on `host` without despawning to Rest.
        let run1 = *genid();
        let t = crate::clock::point_now().unwrap();
        let run_frag = entity! { ExclusiveId::force_ref(&run1) @
            metadata::tag: KIND_RUN,
            placement::of: zooid,
            placement::realises: decl1,
            placement::host: host,
            metadata::started_at: t,
            metadata::finished_at: t,
        };
        publish_spawn_facts(&storage, run_frag);

        // Next due instant arrives: since no active listener is running and `decl1`
        // was already realised, demand sends a 2nd Message AND submits one atomic
        // occurrence under `decl1` so placement wakes a fresh run!
        let reopen = || Spawn::new(storage.clone(), LaunchConfig::under_home(dir.path()));
        let mut observer = Observer::default();
        observer.observe(&reopen(), host, first_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 1);
        assert!(spawn.occurrences(zooid).unwrap().is_empty());
        let second_due = list(&storage, first_due).unwrap()[0].next_due_at;
        assert!(second_due > first_due);
        let (_, commits2, _) = run_driver_at(&storage, second_due);
        assert_eq!(commits2, 1);
        if shared {
            interrupt_next_demand();
            let error = observer.observe(&spawn, host, second_due).unwrap_err();
            assert!(format!("{error:#}").contains("interrupted after demand message"));
            assert_eq!(demand_messages(&storage, zooid).len(), 2);
            assert!(spawn.occurrences(zooid).unwrap().is_empty());
            assert!(!list(&storage, second_due).unwrap()[0].latest_due_submitted);
        }
        Observer::default()
            .observe(&reopen(), host, second_due)
            .unwrap();
        assert!(list(&storage, second_due).unwrap()[0].latest_due_submitted);
        Observer::default()
            .observe(&reopen(), host, second_due)
            .unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 2);
        let occs = spawn.occurrences(zooid).unwrap();
        assert_eq!(occs.len(), 1);
        let placed2 = spawn.placed(host).unwrap();
        let here2 = placed2.here().find(|p| p.zooid == zooid).unwrap();
        assert_eq!(here2.declaration, decl1);
        assert_eq!(here2.pending, Some(occs[0].id));
    }

    #[test]
    fn active_standing_listener_receives_dated_message_with_no_competing_start() {
        let (_dir, storage, spawn, host, spawner) = fixture();
        let brief = "Standing listener schedule brief.";
        install(
            &storage,
            &ScheduleSpec {
                key: "standing-check".into(),
                cadence: Cadence::Every { seconds: 60 },
                host,
                spawner,
                name: None,
                brief: Some(brief.into()),
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: Some("standing check".into()),
            },
        )
        .unwrap();
        let st = list(&storage, crate::clock::now().unwrap()).unwrap();
        let zooid = st[0].zooid;
        let first_due = st[0].next_due_at;

        let mut observer = Observer::default();
        observer.observe(&spawn, host, first_due).unwrap();
        let _ = run_driver_at(&storage, first_due);
        observer.observe(&spawn, host, first_due).unwrap();
        let decl1 = spawn
            .placed(host)
            .unwrap()
            .here()
            .find(|p| p.zooid == zooid)
            .unwrap()
            .declaration;

        // Simulate an ACTIVE (unfinished) standing run realising `decl1`.
        let active_run = *genid();
        let t = crate::clock::point_now().unwrap();
        let run_frag = entity! { ExclusiveId::force_ref(&active_run) @
            metadata::tag: KIND_RUN,
            placement::of: zooid,
            placement::realises: decl1,
            placement::host: host,
            metadata::started_at: t,
        };
        publish_spawn_facts(&storage, run_frag);

        // Next due instant arrives: delivers the 2nd dated Message and marks the
        // demand event on `decl1` WITHOUT submitting any competing occurrence!
        let second_due = Epoch::from_tai_duration(HifiDuration::from_total_nanoseconds(
            nanos(first_due) + 60 * NS_PER_SEC,
        ));
        let (_, commits2, _) = run_driver_at(&storage, second_due);
        assert_eq!(commits2, 1);
        observer.observe(&spawn, host, second_due).unwrap();
        assert_eq!(demand_messages(&storage, zooid).len(), 2);
        assert!(spawn.occurrences(zooid).unwrap().is_empty());
        let placed2 = spawn.placed(host).unwrap();
        let here2 = placed2.here().find(|p| p.zooid == zooid).unwrap();
        assert_eq!(here2.declaration, decl1);
        assert_eq!(here2.pending, None);
    }

    #[test]
    fn named_zooid_placed_on_another_host_is_never_hijacked() {
        let (_dir, storage, spawn, host, spawner) = fixture();
        let other_host: HostKey = ed25519_dalek::SigningKey::from_bytes(&[0x77; 32])
            .verifying_key()
            .to_inline();
        let brief = "Existing named zooid brief.";
        let spawned = spawn
            .spawn(&SpawnRequest {
                brief: Some(brief.into()),
                name: None,
                place: PlaceWish::At(Place::Host(other_host)),
                declare: DeclareWish::default(),
                spawner: spawner.clone(),
                occurrence: None,
            })
            .unwrap();
        install(
            &storage,
            &ScheduleSpec {
                key: "named-job".into(),
                cadence: Cadence::Every { seconds: 10 },
                host,
                spawner,
                name: Some(spawned.name.clone()),
                brief: None,
                provider: Provider::Auto,
                effort: None,
                relative_workdir: None,
                scheduled: false,
                reason: None,
            },
        )
        .unwrap();
        let st = list(&storage, crate::clock::now().unwrap()).unwrap();
        let due = st[0].next_due_at;
        let mut observer = Observer::default();
        observer.observe(&spawn, host, due).unwrap();
        let (firings, commits, _) = run_driver_at(&storage, due);
        assert_eq!(firings, 1);
        assert_eq!(commits, 1);
        observer.observe(&spawn, host, due).unwrap();
        // Must not hijack placement or submit an occurrence while placed on `other_host`.
        assert!(spawn.occurrences(spawned.zooid).unwrap().is_empty());
        assert!(spawn
            .placed(host)
            .unwrap()
            .here()
            .all(|p| p.zooid != spawned.zooid));
    }

    #[test]
    fn coexists_with_idle_and_peer_silence_in_shared_environment_reading() {
        let (_dir, storage, _spawn, host, spawner) = fixture();
        let peer: HostKey = ed25519_dalek::SigningKey::from_bytes(&[0x33; 32])
            .verifying_key()
            .to_inline();
        crate::rules::idle::install_brief(&storage, "Idle brief.", &spawner, host, 300).unwrap();
        crate::rules::peer_silence::install(
            &storage,
            "Silence brief.",
            &spawner,
            host,
            360,
            &[triblespace_net::health_record::HealthEndpoint::Legacy(peer)],
        )
        .unwrap();
        install(
            &storage,
            &ScheduleSpec {
                key: "daily-job".into(),
                cadence: "daily 07:30 Europe/Berlin".parse().unwrap(),
                host,
                spawner,
                name: None,
                brief: Some("Scheduled brief.".into()),
                provider: Provider::Auto,
                effort: Some("medium".into()),
                relative_workdir: None,
                scheduled: false,
                reason: None,
            },
        )
        .unwrap();
        storage
            .with_store(|store, signer, runtime| {
                let root =
                    storage.open_collection_write(store, RULES, signer.verifying_key(), runtime)?;
                let mut driver = CollectionDriver::new(
                    root,
                    ENVIRONMENT_ANCHOR,
                    signer.clone(),
                    Bounds::default(),
                );
                driver.observe_time(nanos(crate::clock::now()?));
                assert!(settle(&mut driver, store, 8)?.settled);
                let facts: TribleSet = store.snapshot()?.collection(root)?.view()?;
                let env_id = environment_reading(&facts)?.unwrap();
                assert!(exists!(pattern!(&facts, [
                    { env_id @ environment::selects: crate::schemas::rules::IDLE_REVISION },
                    { env_id @ environment::selects: crate::schemas::rules::PEER_SILENCE_REVISION },
                    { env_id @ environment::selects: SCHEDULE_REVISION },
                ])));
                Ok(())
            })
            .unwrap();
    }

    #[test]
    fn keyed_schedule_install_observe_and_disable_sign_zero_ed25519_commits() {
        use triblespace::core::collection::{
            CollectionRead, CollectionRecord, CollectionRecordSelector,
        };
        use triblespace::core::repo::KeyedCommitRead;
        use triblespace::core::signing::SCHEME_ML_DSA_44;
        use triblespace::core::signing_key_file;

        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("switched.pile");
        std::fs::File::create(&pile).unwrap();
        Pile::open(&pile).unwrap().close().unwrap();
        let key_path = dir.path().join("self.key");
        let legacy = signing_key_file::init(&key_path).unwrap();
        let retired = key_path.with_file_name(signing_key_file::switch::RETIRED_NAME);
        std::fs::rename(&key_path, &retired).unwrap();
        let ml = signing_key_file::init_typed(&key_path, SCHEME_ML_DSA_44).unwrap();

        let ml_h = ml.public_key().get_handle();
        let host: HostKey = legacy.verifying_key().to_inline();
        let storage = Storage::shared(pile, Some(key_path));
        add_spawner(&storage, "sched-spawner");
        let spawn = Spawn::new(storage.clone(), LaunchConfig::under_home(dir.path()));

        install(
            &storage,
            &ScheduleSpec {
                key: "nightly".into(),
                cadence: "every 60s".parse().unwrap(),
                host,
                spawner: "sched-spawner".into(),
                name: None,
                brief: Some("Keyed scheduled brief.".into()),
                provider: Provider::Auto,
                effort: Some("medium".into()),
                relative_workdir: None,
                scheduled: false,
                reason: None,
            },
        )
        .unwrap();

        let now = crate::clock::now().unwrap();
        let listed = list(&storage, now).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].key, "nightly");

        let mut observer = Observer::default();
        observer.observe(&spawn, host, now).unwrap();
        assert!(disable(&storage, host, "nightly").unwrap());
        assert!(list(&storage, now).unwrap().is_empty());

        // Zero legacy Ed25519 commits on the keyed RULES collection; every commit is ML-DSA-44.
        storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let rules_col =
                    storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
                let rules_h = rules_col.handle();
                let snap = writer.store().snapshot()?;
                let sel = [CollectionRecordSelector::Collection(rules_h)]
                    .into_iter()
                    .collect();
                let legacy_commits = CollectionRead::select_records(&snap, &sel)?
                    .into_iter()
                    .filter(|record| matches!(record, CollectionRecord::Commit(_)))
                    .count();
                assert_eq!(legacy_commits, 0);
                let keyed = snap.keyed_commits(rules_h)?;
                assert!(
                    keyed.len() >= 3,
                    "expected install + observe + disable commits"
                );
                assert!(keyed.iter().all(|c| c.public_key() == ml_h));
                Ok(())
            })
            .unwrap();
        storage.close().unwrap();
    }

    #[test]
    fn install_merges_forked_environment_reading_and_preserves_selected_revisions_and_idle_config() {
        use crate::schemas::rules::{
            IDLE_REVISION, KEYED_PEER_SILENCE_REVISION, PEER_SILENCE_REVISION,
        };
        let (_dir, storage, _spawn, host, spawner) = schedule_fixture(true);
        add_spawner(&storage, "worker-a");
        let quiet_goal = crate::goals::Goals::with_storage(storage.clone())
            .add(
                "Quiet goal surviving Rules fork merge",
                crate::goals::AddOptions {
                    status: "committed",
                    persona: Some(&spawner),
                    ..Default::default()
                },
            )
            .unwrap();
        let read_rules_facts = |storage: &Storage| {
            storage
                .with_authored(|writer, runtime| {
                    let node = writer.key().id();
                    let root =
                        storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
                    let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
                    crate::storage::stored_canonical_facts_complete(&reader, root)
                })
                .unwrap()
        };
        let now_point = crate::clock::point_now().unwrap();
        let idle_brief = crate::spawn::text_handle("idle-brief");
        let idle_spawner: Id = *ufoid();

        // Simulate two hosts independently installing rules into separate
        // collections that later merged into one shared collection, leaving
        // two concurrent ENVIRONMENT_ANCHOR heads: head_a with schedule + idle,
        // head_b with peer-silence only.
        let (head_a, head_b) = storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
                let mut f1 = program()?;
                let ea = entity! {
                    environment::reading_of: ENVIRONMENT_ANCHOR,
                    environment::selects*: [SCHEDULE_REVISION, IDLE_REVISION],
                    metadata::created_at: now_point,
                    placement::brief: idle_brief,
                    author::author: idle_spawner,
                    placement::host: host,
                    rules::idle_seconds: 600u64,
                };
                let head_a = ea.root().unwrap();
                f1 += ea;
                writer.commit(root, f1)?;

                let mut f2 = Fragment::empty();
                let eb = entity! {
                    environment::reading_of: ENVIRONMENT_ANCHOR,
                    environment::selects*: [PEER_SILENCE_REVISION, KEYED_PEER_SILENCE_REVISION],
                };
                let head_b = eb.root().unwrap();
                f2 += eb;
                writer.commit(root, f2)?;
                writer.ensure_downstream(root)?;
                writer.store().flush()?;
                Ok((head_a, head_b))
            })
            .unwrap();

        // Before merge, observers fail loudly AND name both fork head IDs.
        let err = super::super::environment_reading(&read_rules_facts(&storage), "scheduled occurrences disabled")
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(msg.contains("forked Rules reading, scheduled occurrences disabled"), "{msg}");
        assert!(msg.contains(&format!("{head_a:x}")), "{msg}");
        assert!(msg.contains(&format!("{head_b:x}")), "{msg}");

        // Installing a schedule converges the fork into ONE reading selecting
        // the exact union of all four revisions while preserving head_a's
        // unambiguous idle configuration and created_at clock.
        install(
            &storage,
            &ScheduleSpec {
                key: "daily-check".into(),
                cadence: "daily 08:00 Europe/Berlin".parse().unwrap(),
                host,
                spawner: spawner.clone(),
                name: Some("worker-a".into()),
                brief: Some("Check things daily.".into()),
                provider: Provider::Auto,
                effort: Some("low".into()),
                relative_workdir: None,
                scheduled: true,
                reason: Some("Daily check".into()),
            },
        )
        .unwrap();

        let facts = read_rules_facts(&storage);
        let merged = environment_reading(&facts)
            .unwrap()
            .expect("merged sole ENVIRONMENT_ANCHOR head");
        assert_ne!(merged, head_a);
        assert_ne!(merged, head_b);
        for expected_sup in [head_a, head_b] {
            assert!(
                exists!(pattern!(&facts, [{ merged @ metadata::supersedes: expected_sup }])),
                "merged head must supersede {expected_sup:x}"
            );
        }
        for expected_rev in [
            SCHEDULE_REVISION,
            IDLE_REVISION,
            PEER_SILENCE_REVISION,
            KEYED_PEER_SILENCE_REVISION,
        ] {
            assert!(
                exists!(pattern!(&facts, [{ merged @ environment::selects: expected_rev }])),
                "merged head must retain revision {expected_rev:x}"
            );
        }
        assert!(
            exists!(pattern!(&facts, [{ merged @
                metadata::created_at: now_point,
                placement::brief: idle_brief,
                author::author: idle_spawner,
                placement::host: host,
                rules::idle_seconds: 600u64,
            }])),
            "unambiguous idle attributes and clock must survive merge"
        );
        // Idle list must no longer report a fork and must still see the quiet goal
        // using head_a's preserved 600s threshold and created_at clock.
        let after_idle = crate::clock::now().unwrap() + HifiDuration::from_seconds(601.0);
        assert_eq!(
            super::super::idle::list(&storage, after_idle).unwrap(),
            vec![quiet_goal.goal]
        );

        // Also test conflicting idle configs across two fork heads: merging
        // via schedule::install must resolve the fork without emitting
        // multi-valued conflicting idle_seconds on the merged head.
        storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
                let mut f_alt = Fragment::empty();
                f_alt += entity! {
                    environment::reading_of: ENVIRONMENT_ANCHOR,
                    environment::selects*: [IDLE_REVISION],
                    metadata::created_at: now_point,
                    placement::brief: idle_brief,
                    author::author: idle_spawner,
                    placement::host: host,
                    rules::idle_seconds: 900u64,
                };
                writer.commit(root, f_alt)?;
                writer.ensure_downstream(root)?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();
        assert!(environment_reading(&read_rules_facts(&storage)).is_err());

        // Re-installing the exact same unchanged schedule still resolves the fork!
        install(
            &storage,
            &ScheduleSpec {
                key: "daily-check".into(),
                cadence: "daily 08:00 Europe/Berlin".parse().unwrap(),
                host,
                spawner: spawner.clone(),
                name: Some("worker-a".into()),
                brief: Some("Check things daily.".into()),
                provider: Provider::Auto,
                effort: Some("low".into()),
                relative_workdir: None,
                scheduled: true,
                reason: Some("Daily check".into()),
            },
        )
        .unwrap();
        let facts2 = read_rules_facts(&storage);
        let merged2 = environment_reading(&facts2).unwrap().expect("converged head");
        let idle_secs: Vec<u64> =
            find!(s: u64, pattern!(&facts2, [{ merged2 @ rules::idle_seconds: ?s }])).collect();
        assert!(
            idle_secs.is_empty(),
            "conflicting idle configs across fork heads must be omitted, got {idle_secs:?}"
        );
        assert!(super::super::idle::list(&storage, after_idle).unwrap().is_empty());
        storage.close().unwrap();
    }
}
