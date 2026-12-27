//! Activity observer and occurrence consumer for the workspace's stored idle rule.
//! The node's existing maintenance driver alone evaluates the program.
//! Each observed version supplies a candidate and its deadline. Old conclusions remain
//! evidence; only a fresh match against the current subtree can cause a turn.

use crate::schemas::archive::archive as author;
use anybytes::View;
use anyhow::{ensure, Context, Result};
use hifitime::Epoch;
use triblespace::core::collection::{CollectionSnapshotExt, Cover};
use triblespace::core::metadata;
use triblespace::core::query::register::Resolution;
use triblespace::core::reactive::{collection::schema as environment, text};
use triblespace::core::repo::{SnapshotSource, StorageFlush};
use triblespace::prelude::*;

use crate::goals::Goals;
use crate::schemas::compass::DEFAULT_SCOPE_ID as GOALS;
use crate::schemas::rules::{
    rules, DEFAULT_SCOPE_ID as RULES, IDLE_REVISION,
};
use crate::schemas::spawn::spawn as placement;
use crate::spawn::{declaration::standing_on, HostKey, OccurrenceWish, Spawn};
use crate::storage::{AcquiringReader, Storage};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Recipient {
    Pinned {
        zooid: Id,
        declaration: Id,
    },
    Brief {
        brief: crate::spawn::TextHandle,
        spawner: Id,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct Activation {
    recipient: Recipient,
    host: HostKey,
    seconds: u64,
}

fn reading(facts: &impl TriblePattern) -> Result<Option<Id>> {
    super::environment_reading(facts, "idle wake disabled")
}

fn active(facts: &impl TriblePattern) -> Result<Option<(Id, Activation, Epoch)>> {
    let Some(id) = reading(facts)? else {
        return Ok(None);
    };
    let mut configs = find!((host: HostKey, seconds: u64, at: (Epoch, Epoch)), pattern!(facts, [{ id @
        environment::selects: IDLE_REVISION, placement::host: ?host, rules::idle_seconds: ?seconds,
        metadata::created_at: ?at,
    }]));
    let Some((host, seconds, (at, _))) = configs.next() else {
        return Ok(None);
    };
    ensure!(
        seconds > 0 && configs.next().is_none(),
        "ambiguous or zero idle wake configuration"
    );
    let mut recipients = find!((zooid: Id, declaration: Id), pattern!(facts, [{ id @ placement::zooid: ?zooid, placement::under: ?declaration }]))
        .map(|(zooid,declaration)| Recipient::Pinned { zooid, declaration })
        .chain(find!((brief: crate::spawn::TextHandle, spawner: Id), pattern!(facts, [{ id @ placement::brief: ?brief, author::author: ?spawner }]))
        .map(|(brief,spawner)| Recipient::Brief { brief, spawner }));
    let recipient = recipients.next().context("missing idle recipient")?;
    ensure!(recipients.next().is_none(), "ambiguous idle recipient");
    Ok(Some((
        id,
        Activation {
            recipient,
            host,
            seconds,
        },
        at,
    )))
}

fn program() -> Result<Fragment> {
    let header: String = [
        ("doing", rules::doing.id()),
        ("activity_event", rules::activity_event.id()),
        ("idle_deadline", rules::idle_deadline.id()),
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
    install_config(
        storage,
        Activation {
            recipient: Recipient::Pinned { zooid, declaration },
            host,
            seconds,
        },
        None,
    )
}

/// Install a fixed instruction. Its original brief gives the recipient its identity.
pub fn install_brief(
    storage: &Storage,
    brief: &str,
    spawner: &str,
    host: HostKey,
    seconds: u64,
) -> Result<()> {
    ensure!(seconds > 0, "idle interval must be positive");
    let (_, _, handle) = crate::spawn::spawn_core(brief)?;
    let author = crate::relations::Relations::with_storage(storage.clone())
        .person_state(spawner)?
        .filter(|person| !person.retired)
        .context("idle spawner must be an active Relations person")?
        .person;
    install_config(
        storage,
        Activation {
            recipient: Recipient::Brief {
                brief: handle,
                spawner: author,
            },
            host,
            seconds,
        },
        Some(brief),
    )
}

fn install_config(storage: &Storage, config: Activation, brief_text: Option<&str>) -> Result<()> {
    let Activation {
        recipient,
        host,
        seconds,
    } = config;
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let local: HostKey = node
            .place()
            .context("idle requires a named placement host")?
            .to_inline();
        ensure!(local == host, "install on the designated host");
        let root = storage.open_collection_write_as(writer.store(), RULES, &node, runtime)?;
        let facts = super::prepare_and_read_complete(writer, runtime, root)?;
        if matches!(super::environment_reading_heads(&facts), Resolution::Sole(_))
            && active(&facts)?.is_some_and(|(_, installed, _)| installed == config)
        {
            return Ok(());
        }
        let mut fragment = program()?;
        let (zooid, declaration, brief, spawner) = match recipient {
            Recipient::Pinned { zooid, declaration } => {
                (Some(zooid), Some(declaration), None, None)
            }
            Recipient::Brief { brief, spawner } => (None, None, Some(brief), Some(spawner)),
        };
        if let Some(text) = brief_text {
            fragment.put::<blobencodings::UTF8String, _>(text.to_owned());
        }
        if let Some(merged) = super::merge_environment_reading(
            &facts,
            &[IDLE_REVISION],
            Some(super::IdleReadingAttrs {
                created_at: Some(crate::clock::point_now()?),
                zooid,
                under: declaration,
                brief,
                spawner,
                host: Some(host),
                idle_seconds: Some(seconds),
            }),
        ) {
            fragment += merged;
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

/// Goal, last activity and the deadline implied by one complete Goals snapshot.
fn candidates(storage: &Storage, seconds: u64, installed: Epoch) -> Result<Vec<(Id, Id, i128)>> {
    Ok(Goals::with_storage(storage.clone())
        .doing_activity()?
        .into_iter()
        .map(|(goal, last, event)| {
            let deadline = nanos(last.max(installed)) + i128::from(seconds) * 1_000_000_000;
            (goal, event, deadline)
        })
        .collect())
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
        active(&crate::storage::stored_canonical_facts_view(&reader, root)?)
    })?;
    let Some((_, config, at)) = installed else {
        return Ok(vec![]);
    };
    Ok(candidates(storage, config.seconds, at)?
        .into_iter()
        .filter(|(_, _, deadline)| *deadline <= nanos(now))
        .map(|(goal, _, _)| goal)
        .collect())
}

type Frame = Cover<blobencodings::SimpleArchive>;

/// Keep one per placement worker. Only PATCH-backed source covers and the
/// next deadline survive an observation. Neither a clock tick nor a restart
/// publishes another fact for an already observed quiet interval.
#[derive(Default)]
pub struct Observer {
    seen: Option<(Frame, Option<Frame>)>,
    spawn_frame: Option<Frame>,
    // Revisit a durable request which predates a wall-clock rollback.
    recheck_at: Option<i128>,
    watch: crate::storage::ScopeWatch,
    watched_at: Option<i128>,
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
            // A missing foundation could contain a superseding reading or
            // activity. Never infer absence from the resident subset.
            let reader = AcquiringReader::new(observed.clone(), runtime.clone());
            let selected = reader.collection_acquiring(root)?;
            let frame = selected.cover().clone();
            let same = self.seen.as_ref().filter(|(old, _)| *old == frame);
            if matches!(same, Some((_, None))) {
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            }
            let mut frame_for = |scope| -> Result<Frame> {
                let col = storage.open_collection_read_as(writer.store(), scope, &node, runtime)?;
                if col.handle() == root.handle() {
                    Ok(frame.clone())
                } else {
                    Ok(reader.collection_acquiring(col)?.cover().clone())
                }
            };
            let mut goals = None;
            if let Some((_, Some(old))) = same {
                let current = frame_for(GOALS)?;
                if *old == current && self.recheck_at.is_none_or(|at| now_ns < at) {
                    match &self.spawn_frame {
                        None => {
                            self.watch
                                .record_dependencies(sampled, key, observed.dependencies());
                            self.watched_at = Some(now_ns);
                            return Ok(None);
                        }
                        Some(previous) => {
                            let cur_spawn = frame_for(crate::schemas::spawn::DEFAULT_SCOPE_ID)?;
                            if &cur_spawn == previous {
                                self.watch.record_dependencies(
                                    sampled,
                                    key,
                                    observed.dependencies(),
                                );
                                self.watched_at = Some(now_ns);
                                return Ok(None);
                            }
                        }
                    }
                }
                goals = Some(current);
            }
            let facts = crate::storage::stored_canonical_facts_complete(&reader, root)?;
            let Some((id, config, at)) = active(&facts)?.filter(|(_, c, _)| c.host == host) else {
                self.seen = Some((frame, None));
                self.recheck_at = None;
                self.watch
                    .record_dependencies(sampled, key, observed.dependencies());
                self.watched_at = Some(now_ns);
                return Ok(None);
            };
            let goals = match goals {
                Some(frame) => frame,
                None => frame_for(GOALS)?,
            };
            let brief_text = match config.recipient {
                Recipient::Brief { brief, .. } => Some(
                    reader
                        .get::<View<str>, blobencodings::UTF8String>(brief)?
                        .to_string(),
                ),
                _ => None,
            };
            let placement = if brief_text.is_some() {
                Some(frame_for(crate::schemas::spawn::DEFAULT_SCOPE_ID)?)
            } else {
                None
            };
            let goals_root = storage.open_collection_read_as(writer.store(), GOALS, &node, runtime)?;
            let status_target = crate::goals::status_register_for_source(writer.store(), goals_root)?;
            let plain_reader = AcquiringReader::new(sampled.clone(), runtime.clone());
            let goals_facts = super::related_facts(&plain_reader, goals_root, root, &facts)?;
            let selected_status = plain_reader.attached_acquiring(status_target)?;
            if !selected_status.residual().is_empty() {
                return Err(crate::storage::IncompleteAttachedRead {
                    unread: selected_status.residual().clone(),
                }
                .into());
            }
            let status_query = selected_status
                .view::<triblespace::core::collection::lww_register::LwwIndex>()?
                .query()?;
            let current: Vec<(Id, Id, i128)> =
                Goals::doing_activity_in(&goals_facts, &status_query)?
                    .into_iter()
                    .map(|(goal, last, event)| {
                        let deadline =
                            nanos(last.max(at)) + i128::from(config.seconds) * 1_000_000_000;
                        (goal, event, deadline)
                    })
                    .collect();
            Ok(Some((
                frame, goals, facts, id, config, at, brief_text, placement, current,
            )))
        })?;
        let Some((frame, goals, facts, id, config, at, brief_text, placement, current)) = changed
        else {
            return Ok(());
        };
        let mut sensed = Fragment::empty();
        let mut requests = Vec::new();
        let mut recheck_at: Option<i128> = None;
        for (goal, event, deadline) in current {
            let time: Inline<inlineencodings::NsTAIInterval> = (deadline, deadline)
                .try_to_inline()
                .expect("point interval");
            let observed = find!(tick: Id, pattern!(&facts, [{ ?tick @
                rules::observed_under: id, rules::doing: goal, rules::activity_event: event,
                rules::idle_deadline: time,
            }]))
            .next();
            if let Some(tick) = observed {
                if let Some(request) = find!(request: Id, pattern!(&facts, [
                    { ?request @ rules::idle_for: goal, rules::idle_after: event, rules::requested_in: tick },
                ])).next() {
                    if nanos(now) >= deadline {
                        requests.push((goal, event, request));
                    } else {
                        recheck_at = Some(recheck_at.map_or(deadline, |t| t.min(deadline)));
                    }
                }
            } else {
                sensed += entity! {
                    rules::observed_under: id, rules::doing: goal, rules::activity_event: event,
                    rules::idle_deadline: time,
                };
            }
        }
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
        }
        // The driver can conclude from an earlier, retained activity observation.
        // Confirm the goal/event pair still belongs to the current snapshot before placing.
        for (goal, event, request) in requests {
            if !candidates(storage, config.seconds, at)?
                .into_iter()
                .any(|(g, e, d)| g == goal && e == event && d <= nanos(now))
            {
                continue;
            }
            let Recipient::Pinned { zooid, declaration } = config.recipient else {
                if let Recipient::Brief { spawner, .. } = config.recipient {
                    send_quiet_demand(
                        spawn,
                        brief_text.as_deref().expect("loaded brief"),
                        spawner,
                        host,
                        request,
                        goal,
                        crate::clock::point_now()?,
                        &facts,
                    )?;
                }
                continue;
            };
            let Some(standing) = standing_on(storage, zooid, declaration, host)? else {
                break;
            };
            spawn.submit(
                zooid,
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
        self.spawn_frame = placement;
        self.seen = Some((frame, Some(goals)));
        self.recheck_at = recheck_at;
        Ok(())
    }
}

/// Reuse the previous rule's slot identity across installation revisions.
/// Every submitted slot keeps its disposition, including failed attempts
/// and siblings coalesced into a later turn. A fresh
/// event can upgrade only the exact old placement for the same zooid.
pub(crate) fn send_quiet_demand(
    spawn: &Spawn,
    brief: &str,
    author: Id,
    host: HostKey,
    event: Id,
    goal: Id,
    at: crate::spawn::IntervalValue,
    facts: &impl TriblePattern,
) -> Result<()> {
    let (_, zooid, _) = crate::spawn::spawn_core(brief)?;
    let legacy_slot = format!("idle/{event:x}");
    let mut previous_policy = Vec::new();
    for (prior, declaration) in find!((prior: Id, declaration: Id),pattern!(facts,[{_?cfg @
        environment::selects: IDLE_REVISION, placement::host: host,
        placement::zooid: ?prior, placement::under: ?declaration,
    }])) {
        if spawn
            .occurrences(prior)?
            .iter()
            .any(|o| o.slot.contains(&legacy_slot) && o.under.contains(&declaration))
        {
            return Ok(());
        }
        if prior == zooid {
            previous_policy.push(declaration);
        }
    }
    let body = format!("Goal {goal:x} has been quiet. Read rules_idle_list to check its current state. Quiet event {event:x}.");
    spawn.demand(brief, author, host, event, &body, at, &previous_policy)
}
