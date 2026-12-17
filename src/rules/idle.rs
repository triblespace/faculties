//! Clock sensor and occurrence consumer for the workspace's stored idle rule.
//! The node's existing maintenance driver alone evaluates the program.
//! Observations are positive, one per quiet spell. Old conclusions remain
//! evidence; only a fresh match against the current subtree can cause a turn.

use anyhow::{bail, ensure, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::{CollectionSnapshotExt, Cover};
use triblespace::core::metadata;
use triblespace::core::query::register::{sole, ObservationOrder, Resolution};
use triblespace::core::reactive::{collection::schema as environment, text};
use triblespace::core::repo::{SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::goals::Goals;
use crate::schemas::compass::DEFAULT_SCOPE_ID as GOALS;
use crate::schemas::rules::{rules, DEFAULT_SCOPE_ID as RULES, ENVIRONMENT_ANCHOR, IDLE_REVISION};
use crate::schemas::spawn::spawn as placement;
use crate::spawn::{declaration::standing_on, HostKey, OccurrenceWish, Spawn};
use crate::storage::{AcquiringReader, Storage};

#[derive(Clone, Copy, PartialEq, Eq)]
struct Activation {
    zooid: Id,
    declaration: Id,
    host: HostKey,
    seconds: u64,
}

fn reading(facts: &TribleSet) -> Result<Option<Id>> {
    let candidates = find!(id: Id, pattern!(facts, [
        { ?id @ environment::reading_of: ENVIRONMENT_ANCHOR }
    ]));
    match sole(
        &ObservationOrder::new(facts, metadata::supersedes.id()),
        candidates,
    ) {
        Resolution::Empty => Ok(None),
        Resolution::Sole(id) => Ok(Some(id)),
        Resolution::Fork(_) => bail!("forked Rules reading, idle wake disabled"),
    }
}

fn active(facts: &TribleSet) -> Result<Option<(Id, Activation, Epoch)>> {
    let Some(id) = reading(facts)? else {
        return Ok(None);
    };
    let mut routes = find!((zooid: Id, declaration: Id, host: HostKey, seconds: u64, at: (Epoch, Epoch)),
        pattern!(facts, [{ id @
            environment::selects: IDLE_REVISION,
            placement::zooid: ?zooid, placement::under: ?declaration,
            placement::host: ?host, rules::idle_seconds: ?seconds,
            metadata::created_at: ?at,
        }])
    );
    let Some((zooid, declaration, host, seconds, (at, _))) = routes.next() else {
        return Ok(None);
    };
    ensure!(
        seconds > 0 && routes.next().is_none(),
        "ambiguous or zero idle wake configuration"
    );
    Ok(Some((
        id,
        Activation {
            zooid,
            declaration,
            host,
            seconds,
        },
        at,
    )))
}

fn program() -> Result<Fragment> {
    let header: String = [
        ("doing", rules::doing.id()),
        ("quiet_after", rules::quiet_after.id()),
        ("idle_for", rules::idle_for.id()),
        ("idle_after", rules::idle_after.id()),
        ("requested_in", rules::requested_in.id()),
    ]
    .into_iter()
    .map(|(name, id)| format!("alias {name} = id\"{id:x}\";\n"))
    .collect();
    text::parse(
        format!("{header}{}", include_str!("idle.rules"))
            .into_bytes()
            .into(),
    )
    .context("parse idle.rules")
}

/// Explicitly activate the local standing declaration. Reconfiguration
/// supersedes the reading and preserves independent selected revisions.
pub fn install(
    storage: &Storage,
    zooid: Id,
    declaration: Id,
    host: HostKey,
    seconds: u64,
) -> Result<()> {
    ensure!(seconds > 0, "idle interval must be positive");
    ensure!(
        standing_on(storage, zooid, declaration, host)?.is_some(),
        "idle recipient is not standing here under that declaration"
    );
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let local: HostKey = node
            .place()
            .context("idle requires a named placement host")?
            .to_inline();
        ensure!(local == host, "install on the designated host");
        let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let facts: TribleSet = reader.collection_acquiring(root)?.view()?;
        let config = Activation {
            zooid,
            declaration,
            host,
            seconds,
        };
        if active(&facts)?.is_some_and(|(_, installed, _)| installed == config) {
            return Ok(());
        }
        let previous = reading(&facts)?;
        let mut revisions = vec![IDLE_REVISION];
        if let Some(id) = previous {
            revisions
                .extend(find!(rev: Id, pattern!(&facts, [{ id @ environment::selects: ?rev }])));
        }
        let mut fragment = program()?;
        fragment += entity! {
            environment::reading_of: ENVIRONMENT_ANCHOR,
            environment::selects*: revisions,
            metadata::supersedes?: previous,
            metadata::created_at: crate::clock::point_now()?,
            placement::zooid: zooid,
            placement::under: declaration,
            placement::host: host,
            rules::idle_seconds: seconds,
        };
        writer.commit(root, fragment)?;
        writer.store().flush()?;
        Ok(())
    })
}

fn nanos(epoch: Epoch) -> i128 {
    epoch.to_tai_duration().total_nanoseconds()
}

// A transient answer for one snapshot. Neither inference nor the app retains
// a second board. The event, not an observation clock, identifies a spell.
#[derive(Default)]
struct Quiet {
    due: Vec<(Id, Id)>,
    next: Option<i128>,
}

fn quiet(storage: &Storage, now: Epoch, seconds: u64, installed: Epoch) -> Result<Quiet> {
    let mut quiet = Quiet::default();
    for (goal, last, event) in Goals::with_storage(storage.clone()).doing_activity()? {
        // Give already-quiet work one full interval after activation.
        let deadline = nanos(last.max(installed)) + i128::from(seconds) * 1_000_000_000;
        if deadline <= nanos(now) {
            quiet.due.push((goal, event));
        } else {
            quiet.next = Some(quiet.next.map_or(deadline, |other| other.min(deadline)));
        }
    }
    Ok(quiet)
}

/// All currently quiet branches, including concurrent or coalesced requests.
/// Call again before taking action. No old observation is authority to act.
pub fn list(storage: &Storage, now: Epoch) -> Result<Vec<Id>> {
    if storage
        .collection_routes()
        .is_some_and(|routes| !routes.contains_key(&RULES))
    {
        return Ok(vec![]);
    }
    let installed = storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root = storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        active(&reader.collection_acquiring(root)?.view()?)
    })?;
    let Some((_, config, at)) = installed else {
        return Ok(vec![]);
    };
    Ok(quiet(storage, now, config.seconds, at)?
        .due
        .into_iter()
        .map(|(goal, _)| goal)
        .collect())
}

type Frame = Cover<blobencodings::SimpleArchive>;

/// Keep one per placement worker. Only PATCH-backed source covers and the
/// next deadline survive an observation. Neither a clock tick nor a restart
/// publishes another fact for an already observed quiet interval.
#[derive(Default)]
pub struct Observer {
    seen: Option<(Frame, Option<Frame>)>,
    deadline: Option<i128>,
    retry: Option<std::time::Instant>,
}

impl Observer {
    /// Called before the normal placement pass. Errors back off independently
    /// of the supplied wall clock so a failing read cannot busy-loop.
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
        let changed = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            if node.place().map(|key| key.to_inline()) != Some(host) {
                return Ok(None);
            }
            let root = storage.open_collection_read_as(writer.store(), RULES, &node, runtime)?;
            // A missing foundation could contain a superseding reading or
            // activity. Never infer absence from the resident subset.
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            let selected = reader.collection_acquiring(root)?;
            let frame = selected.cover().clone();
            let same = self.seen.as_ref().filter(|(old, _)| *old == frame);
            if matches!(same, Some((_, None))) {
                return Ok(None);
            }
            let mut goals_frame = || -> Result<Frame> {
                let goals =
                    storage.open_collection_read_as(writer.store(), GOALS, &node, runtime)?;
                Ok(reader.collection_acquiring(goals)?.cover().clone())
            };
            let mut goals = None;
            if let Some((_, Some(old))) = same {
                let current = goals_frame()?;
                if *old == current && self.deadline.is_none_or(|at| nanos(now) < at) {
                    return Ok(None);
                }
                goals = Some(current);
            }
            let facts: TribleSet = selected.view()?;
            let Some((id, config, at)) = active(&facts)?.filter(|(_, c, _)| c.host == host) else {
                self.seen = Some((frame, None));
                return Ok(None);
            };
            let goals = match goals {
                Some(frame) => frame,
                None => goals_frame()?,
            };
            Ok(Some((frame, goals, facts, id, config, at)))
        })?;
        let Some((frame, goals, facts, id, config, at)) = changed else {
            return Ok(());
        };
        let current = quiet(storage, now, config.seconds, at)?;
        let mut sensed = Fragment::empty();
        let mut requests = Vec::new();
        for (goal, event) in current.due {
            let observed = find!(tick: Id, pattern!(&facts, [{ ?tick @
                rules::observed_under: id, rules::doing: goal, rules::quiet_after: event,
            }]))
            .next();
            if observed.is_none() {
                sensed += entity! {
                    rules::observed_under: id, rules::doing: goal, rules::quiet_after: event,
                    metadata::created_at: crate::clock::point(now)?,
                };
            } else if let Some(request) = find!(request: Id, pattern!(&facts, [
                { _?tick @ rules::observed_under: id, rules::doing: goal, rules::quiet_after: event },
                { ?request @ rules::idle_for: goal, rules::idle_after: event, rules::requested_in: _?tick },
            ])).next() {
                requests.push((goal, request));
            }
        }
        if !sensed.facts().is_empty() {
            storage.with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root =
                    storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
                writer.commit(root, sensed)?;
                writer.store().flush()?;
                Ok(())
            })?;
        }
        for (goal, request) in requests {
            let Some(standing) = standing_on(storage, config.zooid, config.declaration, host)?
            else {
                break;
            };
            spawn.submit(
                config.zooid,
                &standing,
                &OccurrenceWish {
                    slot: format!("idle/{request:x}"),
                    workdir: None,
                    reason: Some(format!(
                        "Quiet goal {goal:x}. Read rules_idle_list for all current branches."
                    )),
                },
                None,
            )?;
        }
        self.seen = Some((frame, Some(goals)));
        self.deadline = current.next;
        Ok(())
    }
}
