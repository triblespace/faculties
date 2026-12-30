//! The colony's rule environment: positive sensors, text rules, one driver.
//!
//! JP's focus lane of 17 Nov 2026 (goals 8e066e0c): a living expert system
//! that keeps inferring and triggers things like spawning zooids on idle goals.
//! The shape is a nervous system:
//!
//! - **Sensors** turn the world into positive, timed observations. The rule
//!   language has no absence, clock or numbers, so a sensor that sees nothing
//!   publishes nothing. One tick is one entity holding everything observed at
//!   that moment ([`tick_fragment`]).
//! - **Rules** ([`program`]) are text in `src/rules/*.rules`, positive only,
//!   and conclude requests whose identity derives from the conclusion alone.
//! - **The driver** is triblespace's `CollectionDriver`, stepped by [`settle`].
//! - **Effectors** act on conclusions. A conclusion is a request, never
//!   permission. [`idle::Observer`] revalidates the current subtree and
//!   exact placement before submitting a turn. Ignite remains observational.
//!
//! The driver runs whatever the pile's current reading selects. `rules tick`
//! seeds ignite only if no reading exists. [`idle::install`] explicitly
//! selects the idle rule and binds its recipient in a new reading.
//!
//! Requests are tick-free: `run_for(goal)` is one enduring request per goal
//! regardless of how many ticks observe it.

pub mod idle;
pub mod mcp;
pub mod peer_silence;
pub mod schedule;
pub mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use triblespace::core::collection::observed_store::ObservedStore;
use triblespace::core::collection::{Collection, CollectionStore};
use triblespace::core::metadata;
use triblespace::core::query::register::{sole, ObservationOrder, Resolution};
use triblespace::core::reactive::analysis::{
    analyze as analyze_rules, ProgramAnalysis, Role, TerminationVerdict,
};
use triblespace::core::reactive::collection::{schema as environment, AdvanceError};
use triblespace::core::reactive::driver::{CollectionDriver, DriverError, Outcome};
use triblespace::core::reactive::{schema as rule_schema, text};
use triblespace::core::repo::{BlobStorePut, SnapshotSource, StorageFlush, StoreRead};
use triblespace::prelude::*;

use crate::goals::GoalState;
use crate::quota::operations::QuotaView;
use crate::quota::{self, Pace};
use crate::schemas::quota::PROVIDER_CLAUDE;
use crate::schemas::rules::{
    rules, ASK_JP_REVISION, ENVIRONMENT_ANCHOR, IDLE_REVISION, IGNITE_REVISION, KIND_TICK,
    PEER_SILENCE_REVISION, SCHEDULE_REVISION, SENSOR_IDLE_REVISION,
};
use crate::schemas::archive::archive as author;
use crate::schemas::spawn::spawn as placement;

use crate::schemas::rules::DEFAULT_SCOPE_ID as RULES_SCOPE_ID;
use crate::spawn::{HostKey, TextHandle};
use crate::storage::{
    stored_canonical_facts_complete, stored_canonical_facts_view, AcquiringReader, Authored,
    FactArchive, FacultySnapshot, IncompleteAttachedRead, Storage,
};

/// Both front ends publish the same revision through the active node.
fn publish_view(storage: &Storage, fragment: Fragment) -> Result<()> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root =
            storage.open_collection_write_as(writer.store(), RULES_SCOPE_ID, &node, runtime)?;
        writer.commit(root, fragment)?;
        writer.ensure_downstream(root)?;
        writer.store().flush()?;
        Ok(())
    })
}

/// Keep the stored Rank9 facts and the blobs used to interpret them in the
/// same snapshot. Ordinary read-only views query stored indexes only.
fn read_scope<T>(
    storage: &Storage,
    scope: Id,
    read: impl FnOnce(FactArchive, &FacultySnapshot) -> Result<T>,
) -> Result<T> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root = storage.open_collection_read_as(writer.store(), scope, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        let facts = stored_canonical_facts_view(&snapshot, root)?;
        read(facts, &snapshot)
    })
}

/// Two roles in the same snapshot may share one root. Reuse its stored Rank9
/// shards instead of acquiring that cover a second time (strict: refuses on
/// unindexed residual foundations).
fn related_facts(
    reader: &(impl StoreRead + Clone),
    root: Root,
    loaded: Root,
    facts: &FactArchive,
) -> Result<FactArchive> {
    if root.handle() == loaded.handle() {
        Ok(facts.clone())
    } else {
        stored_canonical_facts_complete(reader, root)
    }
}

/// Ordinary stored-only variant of [`related_facts`] for read-only views.
fn related_facts_read(
    reader: &(impl StoreRead + Clone),
    root: Root,
    loaded: Root,
    facts: &FactArchive,
) -> Result<FactArchive> {
    if root.handle() == loaded.handle() {
        Ok(facts.clone())
    } else {
        stored_canonical_facts_view(reader, root)
    }
}

const RULES_INSTALL_PREPARE_SOURCE_BYTES: u64 = 16 * 1024 * 1024;

/// Owning-writer strict Rank9 read for rule install paths: tries the pure
/// stored-only read first, and on a transient unindexed foundation runs one
/// bounded durable `prepare_fact_indexes` pass before retrying once.
pub(crate) fn prepare_and_read_complete(
    writer: &mut Authored<'_>,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    root: Root,
) -> Result<FactArchive> {
    let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
    match stored_canonical_facts_complete(&reader, root) {
        Ok(facts) => Ok(facts),
        Err(error) => {
            let Some(incomplete) = error
                .chain()
                .find_map(|cause| cause.downcast_ref::<IncompleteAttachedRead>())
            else {
                return Err(error);
            };
            let _ = writer.acquire_unread_foundations(
                runtime,
                &incomplete.unread,
                16,
                std::time::Duration::from_secs(5),
            )?;
            let _ = writer.prepare_fact_indexes(
                root,
                triblespace::core::budget::Budget::SourceBytes(RULES_INSTALL_PREPARE_SOURCE_BYTES),
            )?;
            writer.store().flush()?;
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            stored_canonical_facts_complete(&reader, root)
        }
    }
}

/// Resolve the current `ENVIRONMENT_ANCHOR` DAG register heads.
pub(crate) fn environment_reading_heads(facts: &impl TriblePattern) -> Resolution {
    let candidates = find!(id: Id, pattern!(facts, [
        { ?id @ environment::reading_of: ENVIRONMENT_ANCHOR }
    ]));
    sole(
        &ObservationOrder::new(facts, metadata::supersedes.id()),
        candidates,
    )
}

/// Resolve the sole current `ENVIRONMENT_ANCHOR` reading, naming every fork
/// head ID in the error if concurrent writes or workspace merges forked it.
pub(crate) fn environment_reading(
    facts: &impl TriblePattern,
    disabled_label: &str,
) -> Result<Option<Id>> {
    match environment_reading_heads(facts) {
        Resolution::Empty => Ok(None),
        Resolution::Sole(id) => Ok(Some(id)),
        Resolution::Fork(heads) => {
            let listed: Vec<String> = heads.iter().map(|id| format!("{id:x}")).collect();
            bail!(
                "forked Rules reading, {disabled_label} (heads: {})",
                listed.join(", ")
            )
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct IdleReadingAttrs {
    pub created_at: Option<IntervalValue>,
    pub zooid: Option<Id>,
    pub under: Option<Id>,
    pub brief: Option<TextHandle>,
    pub spawner: Option<Id>,
    pub host: Option<HostKey>,
    pub idle_seconds: Option<u64>,
}

impl IdleReadingAttrs {
    fn is_empty(&self) -> bool {
        self.created_at.is_none()
            && self.zooid.is_none()
            && self.under.is_none()
            && self.brief.is_none()
            && self.spawner.is_none()
            && self.host.is_none()
            && self.idle_seconds.is_none()
    }

    fn from_head(facts: &impl TriblePattern, env_id: Id) -> Self {
        Self {
            created_at: find!(at: IntervalValue, pattern!(facts, [{ env_id @ metadata::created_at: ?at }])).next(),
            zooid: find!(z: Id, pattern!(facts, [{ env_id @ placement::zooid: ?z }])).next(),
            under: find!(u: Id, pattern!(facts, [{ env_id @ placement::under: ?u }])).next(),
            brief: find!(b: TextHandle, pattern!(facts, [{ env_id @ placement::brief: ?b }])).next(),
            spawner: find!(a: Id, pattern!(facts, [{ env_id @ author::author: ?a }])).next(),
            host: find!(h: HostKey, pattern!(facts, [{ env_id @ placement::host: ?h }])).next(),
            idle_seconds: find!(s: u64, pattern!(facts, [{ env_id @ rules::idle_seconds: ?s }])).next(),
        }
    }
}

/// Build a converged `ENVIRONMENT_ANCHOR` reading superseding every current
/// head (resolving `Resolution::Fork` cleanly) and selecting the union of all
/// prior `environment::selects` plus `required_revisions`.
///
/// Returns `None` only when a sole head already selects every required
/// revision and `override_idle` is `None`. When `override_idle` is `None`,
/// idle attributes are preserved verbatim if all predecessors carrying any
/// idle attributes agree; conflicting multi-head idle configs are omitted so
/// the merged reading stays unambiguous until explicitly re-installed.
pub(crate) fn merge_environment_reading(
    facts: &impl TriblePattern,
    required_revisions: &[Id],
    override_idle: Option<IdleReadingAttrs>,
) -> Option<Fragment> {
    let predecessors: Vec<Id> = match environment_reading_heads(facts) {
        Resolution::Empty => Vec::new(),
        Resolution::Sole(env_id) => {
            if override_idle.is_none()
                && required_revisions.iter().all(|&rev| {
                    exists!(pattern!(facts, [{ env_id @ environment::selects: rev }]))
                })
            {
                return None;
            }
            vec![env_id]
        }
        Resolution::Fork(heads) => heads.into_iter().collect(),
    };

    let mut revisions: BTreeSet<Id> = required_revisions.iter().copied().collect();
    for &env_id in &predecessors {
        for rev in find!(rev: Id, pattern!(facts, [{ env_id @ environment::selects: ?rev }])) {
            if override_idle.is_some() && rev == SENSOR_IDLE_REVISION {
                continue;
            }
            revisions.insert(rev);
        }
    }

    let idle_attrs = match override_idle {
        Some(explicit) => explicit,
        None => {
            let mut preserved: Vec<IdleReadingAttrs> = Vec::new();
            for &env_id in &predecessors {
                let attrs = IdleReadingAttrs::from_head(facts, env_id);
                if !attrs.is_empty() && !preserved.contains(&attrs) {
                    preserved.push(attrs);
                }
            }
            if preserved.len() == 1 {
                preserved[0]
            } else {
                IdleReadingAttrs {
                    created_at: None,
                    zooid: None,
                    under: None,
                    brief: None,
                    spawner: None,
                    host: None,
                    idle_seconds: None,
                }
            }
        }
    };

    let mut fragment = Fragment::empty();
    fragment += entity! {
        environment::reading_of: ENVIRONMENT_ANCHOR,
        environment::selects*: revisions.into_iter(),
        metadata::supersedes*: predecessors.into_iter(),
        metadata::created_at?: idle_attrs.created_at,
        placement::zooid?: idle_attrs.zooid,
        placement::under?: idle_attrs.under,
        placement::brief?: idle_attrs.brief,
        author::author?: idle_attrs.spawner,
        placement::host?: idle_attrs.host,
        rules::idle_seconds?: idle_attrs.idle_seconds,
    };
    Some(fragment)
}


pub type IntervalValue = Inline<inlineencodings::NsTAIInterval>;

/// Tags that keep a goal out of ignition, as `ignite.sh` has them. A
/// `horizon` goal is moved by its owner in idle moments, never dispatched.
pub const IGNITE_SKIP: [&str; 10] = [
    "horizon",
    "parking",
    "later",
    "idea",
    "hobby",
    "play",
    "christmas",
    "dreams",
    "bujo",
    "ask-jp",
];

/// The weekly window, as `ignite.sh` selects it.
pub use crate::quota::WEEK_SECS;

const IGNITE_TEXT: &str = include_str!("rules/ignite.rules");

/// Everything one sensor pass observed. Absence is an empty list or `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sensed {
    pub eligible: Vec<Id>,
    /// The fresh weekly Claude quota observation that was under or on pace.
    pub quota_ok: Option<Id>,
}

/// Goals `ignite.sh` would consider: curious (or recorded as todo), tagged `#owner`, none of
/// [`IGNITE_SKIP`], not ignited before. Tags are the goal's tag facts only:
/// words in a title that look like tags are not tags.
pub fn eligible_goals(states: &[GoalState], owner: &str, ignited: &BTreeSet<Id>) -> Vec<Id> {
    let mut goals: Vec<Id> = states
        .iter()
        .filter(|state| {
            !state.statuses.is_empty()
                && state
                    .statuses
                    .iter()
                    .all(|word| crate::goals::read::lane_of_word(word) == Some("curious"))
        })
        .filter(|state| state.tags.iter().any(|tag| tag == owner))
        .filter(|state| {
            !state
                .tags
                .iter()
                .any(|tag| IGNITE_SKIP.contains(&tag.as_str()))
        })
        .filter(|state| !ignited.contains(&state.goal))
        .map(|state| state.goal)
        .collect();
    goals.sort();
    goals
}

/// The ignited list: one goal id per line, as `ignite.sh` writes it. Read
/// only: nothing here appends to it.
/// A missing file is an empty list; a line that is not an id is ignored.
pub fn read_ignited(path: &std::path::Path) -> Result<BTreeSet<Id>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e).with_context(|| format!("read {}", path.display())),
    };
    Ok(text.split_whitespace().filter_map(Id::from_hex).collect())
}

/// The first fresh weekly Claude observation, if it is under or on pace.
/// A stale or ambiguous reading yields nothing: capacity is then unknown,
/// and the sensor says nothing rather than something it did not see.
pub fn quota_ok(view: &QuotaView) -> Option<Id> {
    let group = view.groups.iter().find(|group| {
        group.provider == PROVIDER_CLAUDE
            && group.window_secs == WEEK_SECS
            && (view.now - group.observed) / 1_000_000_000 <= quota::STALE_AFTER_SECONDS as i128
    })?;
    let ([used], [resets]) = (group.used_percent.as_slice(), group.resets_at.as_slice()) else {
        return None;
    };
    let window = i128::from(group.window_secs) * 1_000_000_000;
    match quota::pace(view.now, *used, *resets, window) {
        Pace::Under | Pace::On => Some(group.event),
        Pace::Over | Pace::Reset => None,
    }
}

/// One tick: its kind, its observation time, and every positive observation.
/// Intrinsically identified, so the tick is what it saw.
pub fn tick_fragment(at: IntervalValue, sensed: &Sensed) -> Result<Fragment> {
    Ok(entity! { _ @
        metadata::tag: &KIND_TICK,
        metadata::created_at: at,
        rules::eligible*: sensed.eligible.iter().copied(),
        rules::quota_ok?: sensed.quota_ok,
    })
}

/// The seed rule and the reading that selects it.
pub fn program() -> Result<Fragment> {
    let attributes = [
        ("eligible", rules::eligible.id()),
        ("quota_ok", rules::quota_ok.id()),
        ("run_for", rules::run_for.id()),
        ("requested_in", rules::requested_in.id()),
    ];
    let header: String = attributes
        .iter()
        .map(|(name, id)| format!("alias {name} = id\"{id:x}\";\n"))
        .collect();
    let mut fragment = text::parse(format!("{header}{IGNITE_TEXT}").into_bytes().into())
        .context("parse src/rules/ignite.rules")?;
    fragment += entity! { _ @
        environment::reading_of: ENVIRONMENT_ANCHOR,
        environment::selects: IGNITE_REVISION,
    };
    Ok(fragment)
}

/// Run requests: request entity to goal.
pub fn run_requests<P: TriblePattern>(facts: &P) -> BTreeMap<Id, Id> {
    find!((request: Id, goal: Id), pattern!(facts, [{ ?request @ rules::run_for: ?goal }]))
        .collect()
}

/// Run requests supported by one tick.
pub fn run_requests_in<P: TriblePattern>(facts: &P, tick: Id) -> BTreeMap<Id, Id> {
    find!(
        (request: Id, goal: Id),
        pattern!(facts, [{ ?request @ rules::run_for: ?goal, rules::requested_in: &tick }])
    )
    .collect()
}

/// What settling a driver did.
#[derive(Debug, Default)]
pub struct Settled {
    pub polls: usize,
    pub firings: usize,
    pub commits: usize,
    /// The last poll's outcome, rendered.
    pub outcome: String,
    /// Whether the last poll reached `Unchanged` (nothing left to do).
    pub settled: bool,
}

/// Poll until the driver reports `Unchanged`, at most `max_polls` times.
/// Each poll is bounded by the driver's own [`Bounds`]; a `Blocked` or
/// `Unresolved` outcome stops early and is reported, not retried here.
///
/// [`Bounds`]: triblespace::core::reactive::driver::Bounds
pub fn settle<S, T, P>(
    driver: &mut CollectionDriver<T, P>,
    store: &mut S,
    max_polls: usize,
) -> std::result::Result<Settled, DriverError>
where
    S: SnapshotSource<Snapshot = T> + BlobStorePut + CollectionStore + StorageFlush,
    P: triblespace::core::reactive::collection::Publisher<S>,
    T: StoreRead + triblespace::core::repo::StoreSnapshot,
    AdvanceError<
        <ObservedStore<T> as BlobStoreGet>::GetError<
            <View<str> as TryFromBlob<blobencodings::UTF8String>>::Error,
        >,
    >: StdError + Send + Sync + 'static,
{
    let mut settled = Settled::default();
    while settled.polls < max_polls {
        let step = driver.poll(store)?;
        settled.polls += 1;
        settled.firings += step.firings;
        settled.commits += step.commits.len();
        settled.outcome = match &step.outcome {
            Outcome::Unchanged => "unchanged".to_owned(),
            Outcome::Quiescent => "quiescent".to_owned(),
            Outcome::Bounded(bound) => format!("bounded by {bound:?}"),
            Outcome::Unresolved(reading) => format!("unresolved reading {reading:?}"),
            Outcome::Blocked(cause) => format!("blocked: {cause}"),
        };
        match step.outcome {
            Outcome::Unchanged => {
                settled.settled = true;
                break;
            }
            Outcome::Quiescent | Outcome::Bounded(_) => {}
            Outcome::Unresolved(_) | Outcome::Blocked(_) => break,
        }
    }
    Ok(settled)
}

/// Labels for current and historical rule attributes and revisions.
pub fn builtin_labels() -> BTreeMap<Id, String> {
    BTreeMap::from([
        (rules::eligible.id(), "eligible".to_owned()),
        (rules::quota_ok.id(), "quota_ok".to_owned()),
        (rules::ask_open.id(), "ask_open".to_owned()),
        (rules::ask_quiet_since.id(), "ask_quiet_since".to_owned()),
        (rules::run_for.id(), "run_for".to_owned()),
        (rules::requested_in.id(), "requested_in".to_owned()),
        (rules::nudge_after.id(), "nudge_after".to_owned()),
        (rules::nudge_about.id(), "nudge_about".to_owned()),
        (rules::nudge_in.id(), "nudge_in".to_owned()),
        (IGNITE_REVISION, "ignite".to_owned()),
        (ASK_JP_REVISION, "ask_jp".to_owned()),
        (IDLE_REVISION, "idle".to_owned()),
        (PEER_SILENCE_REVISION, "peer_silence".to_owned()),
        (SCHEDULE_REVISION, "schedule".to_owned()),
        (rules::scheduled_anchor.id(), "scheduled_anchor".to_owned()),
        (rules::scheduled_slot.id(), "scheduled_slot".to_owned()),
        (rules::schedule_due_at.id(), "schedule_due_at".to_owned()),
        (rules::due_schedule.id(), "due_schedule".to_owned()),
        (rules::due_slot.id(), "due_slot".to_owned()),
        (rules::due_in.id(), "due_in".to_owned()),
    ])
}

/// Extract `alias <name> = id"<32-hex>";` declarations from `.rules` text for display labels.
pub fn parse_alias_labels(source: &str) -> BTreeMap<Id, String> {
    let mut labels = BTreeMap::new();
    for raw_line in source.lines() {
        let line = raw_line.split("//").next().unwrap_or("").trim();
        let Some(rest) = line.strip_prefix("alias ") else {
            continue;
        };
        let Some((name, rhs)) = rest.split_once('=') else {
            continue;
        };
        let name = name.trim();
        let rhs = rhs.trim().trim_end_matches(';').trim();
        let Some(quoted) = rhs.strip_prefix("id\"") else {
            continue;
        };
        let Some(hex) = quoted.strip_suffix('"') else {
            continue;
        };
        if let Some(id) = Id::from_hex(hex) {
            labels.entry(id).or_insert_with(|| name.to_owned());
        }
    }
    labels
}

/// Analyze the built-in colony seed rule (`ignite.rules`).
pub fn analyze_seed() -> Result<(ProgramAnalysis, BTreeMap<Id, String>)> {
    let fragment = program()?;
    let facts = fragment.into_facts();
    let mut labels = builtin_labels();
    let analysis = analyze_collection_facts(&facts, &mut labels)?;
    Ok((analysis, labels))
}

/// Parse one or more self-contained `.rules` files and run static Avalanche analysis
/// over every rule revision they declare.
pub fn analyze_files(paths: &[PathBuf]) -> Result<(ProgramAnalysis, BTreeMap<Id, String>)> {
    if paths.is_empty() {
        bail!("analyze_files requires at least one .rules file");
    }
    let mut facts = TribleSet::new();
    let mut labels = BTreeMap::new();
    for path in paths {
        let source = std::fs::read_to_string(path)
            .with_context(|| format!("read rules file {}", path.display()))?;
        for (id, name) in parse_alias_labels(&source) {
            labels.entry(id).or_insert(name);
        }
        let parsed = text::parse(source.into_bytes().into())
            .with_context(|| format!("parse rules file {}", path.display()))?;
        facts += parsed.into_facts();
    }
    let revisions: Vec<Id> = find!(
        rev: Id,
        pattern!(&facts, [{ ?rev @ rule_schema::operation: _?op }])
    )
    .collect();
    if revisions.is_empty() {
        bail!(
            "no Avalanche rules (entities with reactive::schema::operation) found in input files"
        );
    }
    let analysis = analyze_rules(&facts, revisions)
        .map_err(|error| anyhow::anyhow!("analyze rules: {error:?}"))?;
    Ok((analysis, labels))
}

/// Resolve the sole `ENVIRONMENT_ANCHOR` reading inside a Rules collection's fact set
/// and run static Avalanche analysis over its selected rule revisions.
pub fn analyze_collection_facts(
    facts: &TribleSet,
    labels: &mut BTreeMap<Id, String>,
) -> Result<ProgramAnalysis> {
    let candidates = find!(
        reading: Id,
        pattern!(facts, [{ ?reading @ environment::reading_of: ENVIRONMENT_ANCHOR }])
    );
    let reading = sole(
        &ObservationOrder::new(facts, metadata::supersedes.id()),
        candidates,
    );
    let selected_reading = match reading {
        Resolution::Sole(id) => id,
        Resolution::Empty => bail!("no selected reading for ENVIRONMENT_ANCHOR in rules facts"),
        Resolution::Fork(heads) => {
            let rendered: Vec<String> = heads.iter().map(|id| format!("{id:x}")).collect();
            bail!(
                "forked reading for ENVIRONMENT_ANCHOR ({} heads: {})",
                heads.len(),
                rendered.join(", ")
            );
        }
    };
    let revisions: Vec<Id> = find!(
        rev: Id,
        pattern!(facts, [{ selected_reading @ environment::selects: ?rev }])
    )
    .collect();
    for (id, name) in builtin_labels() {
        labels.entry(id).or_insert(name);
    }
    analyze_rules(facts, revisions).map_err(|error| anyhow::anyhow!("analyze rules: {error:?}"))
}

fn format_id(id: Id, labels: &BTreeMap<Id, String>) -> String {
    let hex = format!("{id:x}");
    match labels.get(&id) {
        Some(name) => format!("{name} ({})", &hex[..8]),
        None => hex,
    }
}

fn format_id_list(ids: &BTreeSet<Id>, labels: &BTreeMap<Id, String>) -> String {
    if ids.is_empty() {
        return "none".to_owned();
    }
    ids.iter()
        .map(|&id| format_id(id, labels))
        .collect::<Vec<_>>()
        .join(", ")
}

fn resolve_slice_target(
    spec: &str,
    analysis: &ProgramAnalysis,
    labels: &BTreeMap<Id, String>,
) -> Result<Id> {
    let trimmed = spec.trim();
    if let Some(id) = Id::from_hex(trimmed) {
        return Ok(id);
    }
    let known: BTreeSet<Id> = analysis
        .external_inputs
        .iter()
        .chain(analysis.derived_intermediates.iter())
        .chain(analysis.terminal_outputs.iter())
        .copied()
        .collect();
    let mut by_name: Vec<Id> = labels
        .iter()
        .filter(|(&id, name)| name.as_str() == trimmed && known.contains(&id))
        .map(|(&id, _)| id)
        .collect();
    by_name.sort();
    by_name.dedup();
    match by_name.as_slice() {
        [only] => return Ok(*only),
        many if !many.is_empty() => {
            bail!(
                "ambiguous slice target label {:?} matches {} attributes",
                trimmed,
                many.len()
            );
        }
        _ => {}
    }
    let lower = trimmed.to_ascii_lowercase();
    let prefix_matches: Vec<Id> = known
        .iter()
        .copied()
        .filter(|id| format!("{id:x}").starts_with(&lower))
        .collect();
    match prefix_matches.as_slice() {
        [only] => Ok(*only),
        [] => bail!("unknown slice target {trimmed:?} (expected a 32-hex attribute id, unambiguous prefix, or known alias)"),
        many => bail!(
            "ambiguous slice target prefix {trimmed:?} matches {} attributes",
            many.len()
        ),
    }
}

/// Render a human-readable structural report for an analyzed Avalanche program.
pub fn render_analysis(
    analysis: &ProgramAnalysis,
    labels: &BTreeMap<Id, String>,
    slice_target: Option<&str>,
) -> Result<String> {
    let mut out = String::new();
    match &analysis.termination {
        TerminationVerdict::WeaklyAcyclic {
            max_construct_rank,
            cyclic_copy_sccs,
        } => {
            writeln!(
                out,
                "verdict: weakly-acyclic (max_construct_rank={max_construct_rank}, cyclic_copy_sccs={cyclic_copy_sccs})"
            )?;
        }
        TerminationVerdict::DynamicProgram {
            program_writing_rules,
        } => {
            writeln!(
                out,
                "verdict: dynamic-program ({} rule(s) write reactive::schema)",
                program_writing_rules.len()
            )?;
            for (rule, attrs) in program_writing_rules {
                writeln!(
                    out,
                    "  program_writer: {} -> {}",
                    format_id(*rule, labels),
                    format_id_list(attrs, labels)
                )?;
            }
        }
        TerminationVerdict::PotentialAvalanche { construct_cycles } => {
            writeln!(
                out,
                "verdict: potential-avalanche ({} construct cycle(s))",
                construct_cycles.len()
            )?;
            for (idx, cycle) in construct_cycles.iter().enumerate() {
                let positions: Vec<String> = cycle
                    .positions
                    .iter()
                    .map(|p| {
                        let role = match p.role {
                            Role::Subject => "Subject",
                            Role::Object => "Object",
                        };
                        format!("({}, {role})", format_id(p.attribute, labels))
                    })
                    .collect();
                writeln!(
                    out,
                    "  cycle[{idx}]: {} position(s), {} construct edge(s): {}",
                    cycle.positions.len(),
                    cycle.construct_edges.len(),
                    positions.join(", ")
                )?;
            }
        }
    }

    writeln!(
        out,
        "external_inputs ({}): {}",
        analysis.external_inputs.len(),
        format_id_list(&analysis.external_inputs, labels)
    )?;
    writeln!(
        out,
        "derived_intermediates ({}): {}",
        analysis.derived_intermediates.len(),
        format_id_list(&analysis.derived_intermediates, labels)
    )?;
    writeln!(
        out,
        "terminal_outputs ({}): {}",
        analysis.terminal_outputs.len(),
        format_id_list(&analysis.terminal_outputs, labels)
    )?;

    writeln!(out, "strata ({}):", analysis.strata.len())?;
    for (idx, stratum) in analysis.strata.iter().enumerate() {
        let tag = if stratum.cyclic { " [cyclic]" } else { "" };
        writeln!(
            out,
            "  [{idx}]{tag}: {}",
            format_id_list(&stratum.rules, labels)
        )?;
    }

    writeln!(out, "rules ({}):", analysis.rules.len())?;
    for &rule in &analysis.rules {
        let empty = BTreeSet::new();
        let reads = analysis.rule_inputs.get(&rule).unwrap_or(&empty);
        let writes = analysis.rule_outputs.get(&rule).unwrap_or(&empty);
        let activates = analysis.rule_activations.get(&rule).unwrap_or(&empty);
        writeln!(
            out,
            "  {}: reads [{}] -> writes [{}] (activates: {})",
            format_id(rule, labels),
            format_id_list(reads, labels),
            format_id_list(writes, labels),
            format_id_list(activates, labels)
        )?;
    }

    if let Some(spec) = slice_target {
        let target = resolve_slice_target(spec, analysis, labels)?;
        let slice = analysis.backward_slice(target);
        writeln!(out, "backward_slice ({}):", format_id(slice.target, labels))?;
        writeln!(
            out,
            "  rules ({}): {}",
            slice.rules.len(),
            format_id_list(&slice.rules, labels)
        )?;
        writeln!(
            out,
            "  attributes ({}): {}",
            slice.attributes.len(),
            format_id_list(&slice.attributes, labels)
        )?;
        writeln!(
            out,
            "  external_inputs ({}): {}",
            slice.external_inputs.len(),
            format_id_list(&slice.external_inputs, labels)
        )?;
    }
    Ok(out)
}

/// The root collection type the driver observes.
pub type Root = Collection<blobencodings::SimpleArchive>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::operations::QuotaGroup;
    use ed25519_dalek::SigningKey;
    use triblespace::core::collection::{
        AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt,
    };
    use triblespace::core::reactive::driver::Bounds;
    use triblespace::core::repo::memoryrepo::{MemoryRepo, MemoryRepoSnapshot};

    const NS: i128 = 1_000_000_000;

    fn group(observed_secs_ago: i128, used: f64, elapsed_fraction: f64) -> QuotaGroup {
        let now = 1_000_000 * NS;
        let window = WEEK_SECS as i128 * NS;
        let resets = now + ((1.0 - elapsed_fraction) * window as f64) as i128;
        QuotaGroup {
            event: *genid(),
            provider: PROVIDER_CLAUDE,
            provider_name: Some("claude".to_owned()),
            account: "a".to_owned(),
            window_secs: WEEK_SECS,
            bucket: None,
            observed: now - observed_secs_ago * NS,
            used_percent: vec![used],
            resets_at: vec![resets],
            host: vec![],
        }
    }

    fn view(groups: Vec<QuotaGroup>) -> QuotaView {
        QuotaView {
            now: 1_000_000 * NS,
            examined: groups.len(),
            groups,
            status_examined: 0,
            statuses: vec![],
            status_error: None,
        }
    }

    #[test]
    fn a_stale_quota_reading_publishes_nothing() {
        // Under pace, but read seven hours ago: capacity is unknown.
        let stale = group(7 * 3_600, 10.0, 0.5);
        assert_eq!(quota_ok(&view(vec![stale])), None);
        let fresh = group(60, 10.0, 0.5);
        let event = fresh.event;
        assert_eq!(quota_ok(&view(vec![fresh])), Some(event));
        assert_eq!(
            quota_ok(&view(vec![group(60, 90.0, 0.5)])),
            None,
            "over pace"
        );
        // No quota observation at all in the tick, so no run request.
        let sensed = Sensed {
            eligible: vec![*genid()],
            quota_ok: quota_ok(&view(vec![group(7 * 3_600, 10.0, 0.5)])),
        };
        let tick = tick_fragment(quota::unix_point(1).unwrap(), &sensed).unwrap();
        assert!(
            find!(q: Id, pattern!(tick.facts(), [{ _?t @ rules::quota_ok: ?q }]))
                .next()
                .is_none()
        );
    }

    #[test]
    fn eligibility_follows_the_ignite_script() {
        let forked = |statuses: &[&str], tags: &[&str]| GoalState {
            goal: *genid(),
            statuses: statuses.iter().map(|s| s.to_string()).collect(),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        };
        let state = |status: &str, tags: &[&str]| forked(&[status], tags);
        let ready = state("todo", &["focus", "zooid-a"]);
        let parked = state("todo", &["zooid-a", "parking"]);
        let horizon = state("todo", &["zooid-a", "horizon"]);
        let other = state("todo", &["zooid-b"]);
        let doing = state("doing", &["zooid-a"]);
        let ignited_goal = state("todo", &["zooid-a"]);
        // A fork with a commitment in it is not ready to ignite, nor is a
        // goal without any status.
        let fork = forked(&["curious", "committed"], &["zooid-a"]);
        let unset = forked(&[], &["zooid-a"]);
        let states = vec![
            ready.clone(),
            parked,
            horizon,
            other,
            doing,
            ignited_goal.clone(),
            fork,
            unset,
        ];
        let ignited = BTreeSet::from([ignited_goal.goal]);
        assert_eq!(
            eligible_goals(&states, "zooid-a", &ignited),
            vec![ready.goal]
        );
    }

    fn setup() -> (
        MemoryRepo,
        SigningKey,
        Root,
        CollectionDriver<MemoryRepoSnapshot>,
    ) {
        let key = SigningKey::from_bytes(&[0x51; 32]);
        let mut store = MemoryRepo::for_host(key.verifying_key());
        let policy = AdmissionPolicy::direct(key.verifying_key());
        let root = store
            .collection("rules", CollectionPolicy::new(policy.clone(), policy))
            .unwrap();
        store.commit(root, &key, program().unwrap()).unwrap();
        let driver =
            CollectionDriver::new(root, ENVIRONMENT_ANCHOR, key.clone(), Bounds::default());
        (store, key, root, driver)
    }

    fn held(store: &mut MemoryRepo, root: Root) -> TribleSet {
        store
            .snapshot()
            .unwrap()
            .collection(root)
            .unwrap()
            .view()
            .unwrap()
    }

    fn tick(store: &mut MemoryRepo, key: &SigningKey, root: Root, at: i64, sensed: &Sensed) -> Id {
        let fragment = tick_fragment(quota::unix_point(at).unwrap(), sensed).unwrap();
        let id = fragment.root().unwrap();
        store.commit(root, key, fragment).unwrap();
        id
    }

    #[test]
    fn the_same_facts_give_the_same_request_twice() {
        let (mut store, key, root, mut driver) = setup();
        let goal = *genid();
        let sensed = Sensed {
            eligible: vec![goal],
            quota_ok: Some(*genid()),
        };
        let first = tick(&mut store, &key, root, 1, &sensed);
        assert!(settle(&mut driver, &mut store, 8).unwrap().settled);
        let second = tick(&mut store, &key, root, 2, &sensed);
        assert!(settle(&mut driver, &mut store, 8).unwrap().settled);
        let facts = held(&mut store, root);
        let one = run_requests_in(&facts, first);
        let two = run_requests_in(&facts, second);
        assert_eq!(one.len(), 1);
        assert_eq!(one, two, "both ticks name the same request");
        assert_eq!(run_requests(&facts).len(), 1);
        // A fresh driver over the same durable facts concludes nothing new.
        let mut reopened =
            CollectionDriver::new(root, ENVIRONMENT_ANCHOR, key.clone(), Bounds::default());
        let again = settle(&mut reopened, &mut store, 8).unwrap();
        assert_eq!(again.commits, 0);
        assert_eq!(held(&mut store, root), facts);
    }

    #[test]
    fn a_newly_eligible_goal_wakes_the_driver() {
        let (mut store, key, root, mut driver) = setup();
        let quota = Some(*genid());
        tick(
            &mut store,
            &key,
            root,
            1,
            &Sensed {
                quota_ok: quota,
                ..Sensed::default()
            },
        );
        let quiet = settle(&mut driver, &mut store, 8).unwrap();
        assert!(quiet.settled);
        assert!(run_requests(&held(&mut store, root)).is_empty());
        // Nothing changed: the next poll does no work.
        assert_eq!(settle(&mut driver, &mut store, 8).unwrap().polls, 1);
        let goal = *genid();
        let woke = tick(
            &mut store,
            &key,
            root,
            2,
            &Sensed {
                eligible: vec![goal],
                quota_ok: quota,
            },
        );
        let step = settle(&mut driver, &mut store, 8).unwrap();
        assert!(step.firings > 0 && step.commits > 0, "{step:?}");
        let requests = run_requests_in(&held(&mut store, root), woke);
        assert_eq!(requests.values().copied().collect::<Vec<_>>(), vec![goal]);
    }

    #[test]
    fn premises_from_different_ticks_do_not_join() {
        let (mut store, key, root, mut driver) = setup();
        tick(
            &mut store,
            &key,
            root,
            1,
            &Sensed {
                quota_ok: Some(*genid()),
                ..Sensed::default()
            },
        );
        tick(
            &mut store,
            &key,
            root,
            2,
            &Sensed {
                eligible: vec![*genid()],
                ..Sensed::default()
            },
        );
        assert!(settle(&mut driver, &mut store, 8).unwrap().settled);
        assert!(run_requests(&held(&mut store, root)).is_empty());
    }

    #[test]
    fn analyze_seed_certifies_colony_rules_and_slices_requested_in() {
        let (analysis, labels) = analyze_seed().unwrap();
        assert_eq!(
            analysis.termination,
            TerminationVerdict::WeaklyAcyclic {
                max_construct_rank: 1,
                cyclic_copy_sccs: 0,
            }
        );
        assert_eq!(analysis.rules.len(), 1);
        assert!(analysis.external_inputs.contains(&rules::eligible.id()));
        assert!(analysis.external_inputs.contains(&rules::quota_ok.id()));
        assert!(analysis
            .terminal_outputs
            .contains(&rules::requested_in.id()));
        let rendered = render_analysis(&analysis, &labels, Some("requested_in")).unwrap();
        assert!(
            rendered.contains("verdict: weakly-acyclic (max_construct_rank=1, cyclic_copy_sccs=0)"),
            "{rendered}"
        );
        assert!(
            rendered.contains("backward_slice (requested_in"),
            "{rendered}"
        );
        assert!(rendered.contains("ignite ("), "{rendered}");
        assert!(rendered.contains("eligible ("), "{rendered}");
        assert!(rendered.contains("quota_ok ("), "{rendered}");
    }

    #[test]
    fn analyze_files_distinguishes_copy_cycle_avalanche_and_dynamic_program() {
        let dir = tempfile::tempdir().unwrap();
        // 1. Copy-only transitive closure: weakly acyclic with cyclic_copy_sccs=1.
        let copy_path = dir.path().join("copy.rules");
        std::fs::write(
            &copy_path,
            r#"
alias r_trans = id"11111111111111111111111111111111";
alias edge = id"22222222222222222222222222222222";
alias reach = id"33333333333333333333333333333333";
alias a = id"44444444444444444444444444444444";
alias b = id"55555555555555555555555555555555";
alias c = id"66666666666666666666666666666666";
alias m1 = id"77777777777777777777777777777777";
alias m2 = id"88888888888888888888888888888888";
alias e1 = id"99999999999999999999999999999999";
rule @r_trans {
  operation POSITIVE;
  matches @m1 (?a @reach ?b);
  matches @m2 (?b @edge ?c);
  emits @e1 (?a @reach ?c);
}
"#,
        )
        .unwrap();
        let (copy_analysis, copy_labels) = analyze_files(&[copy_path]).unwrap();
        assert_eq!(
            copy_analysis.termination,
            TerminationVerdict::WeaklyAcyclic {
                max_construct_rank: 0,
                cyclic_copy_sccs: 1,
            }
        );
        let rendered = render_analysis(&copy_analysis, &copy_labels, Some("reach")).unwrap();
        assert!(rendered.contains("cyclic_copy_sccs=1"), "{rendered}");
        assert!(rendered.contains("[cyclic]"), "{rendered}");
        assert!(rendered.contains("r_trans (11111111)"), "{rendered}");

        // 2. Diverging BLAKE3 core cycle: PotentialAvalanche.
        let av_path = dir.path().join("avalanche.rules");
        std::fs::write(
            &av_path,
            r#"
alias r_chain = id"AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
alias step = id"BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB";
alias prev = id"CCCCCCCCCCCCCCCCCCCCCCCCCCCCCCCC";
alias x = id"DDDDDDDDDDDDDDDDDDDDDDDDDDDDDDDD";
alias y = id"EEEEEEEEEEEEEEEEEEEEEEEEEEEEEEEE";
alias z = id"FFFFFFFFFFFFFFFFFFFFFFFFFFFFFFFF";
alias m1 = id"12121212121212121212121212121212";
alias c1 = id"34343434343434343434343434343434";
alias e1 = id"56565656565656565656565656565656";
rule @r_chain {
  operation POSITIVE;
  matches @m1 (?x @step ?y);
  core @c1 (?z @prev ?y);
  emits @e1 (?y @step ?z);
}
"#,
        )
        .unwrap();
        let (av_analysis, av_labels) = analyze_files(&[av_path]).unwrap();
        assert!(matches!(
            av_analysis.termination,
            TerminationVerdict::PotentialAvalanche { .. }
        ));
        let rendered = render_analysis(&av_analysis, &av_labels, None).unwrap();
        assert!(
            rendered.contains("verdict: potential-avalanche"),
            "{rendered}"
        );
        assert!(rendered.contains("step (bbbbbbbb)"), "{rendered}");

        // 3. Dynamic program emitting reactive::schema::emits.
        let dyn_path = dir.path().join("dynamic.rules");
        let emits_hex = format!("{:x}", rule_schema::emits.id());
        std::fs::write(
            &dyn_path,
            format!(
                r#"
alias r_dyn = id"01010101010101010101010101010101";
alias seed = id"02020202020202020202020202020202";
alias schema_emits = id"{emits_hex}";
alias a = id"03030303030303030303030303030303";
alias b = id"04040404040404040404040404040404";
alias m1 = id"05050505050505050505050505050505";
alias e1 = id"06060606060606060606060606060606";
rule @r_dyn {{
  operation POSITIVE;
  matches @m1 (?a @seed ?b);
  emits @e1 (?a @schema_emits ?b);
}}
"#
            ),
        )
        .unwrap();
        let (dyn_analysis, dyn_labels) = analyze_files(&[dyn_path]).unwrap();
        assert!(matches!(
            dyn_analysis.termination,
            TerminationVerdict::DynamicProgram { .. }
        ));
        let rendered = render_analysis(&dyn_analysis, &dyn_labels, None).unwrap();
        assert!(rendered.contains("verdict: dynamic-program"), "{rendered}");
    }

    #[test]
    fn analyze_collection_facts_refuses_empty_and_forked_readings() {
        let empty = TribleSet::new();
        let mut labels = BTreeMap::new();
        let err = analyze_collection_facts(&empty, &mut labels)
            .unwrap_err()
            .to_string();
        assert!(err.contains("no selected reading"), "{err}");

        let mut forked = program().unwrap().into_facts();
        forked += entity! { _ @
            environment::reading_of: ENVIRONMENT_ANCHOR,
            environment::selects*: [IGNITE_REVISION, ASK_JP_REVISION],
        }
        .into_facts();
        let err = analyze_collection_facts(&forked, &mut labels)
            .unwrap_err()
            .to_string();
        assert!(err.contains("forked reading"), "{err}");
    }

    #[test]
    fn prepare_and_read_complete_acquires_remote_foundation_and_fails_closed_when_absent() {
        use std::future::Future;
        use std::pin::Pin;
        use std::sync::Arc;
        use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::blob::Blob;
        use triblespace::core::collection::{empty_metadata_handle, KeyedCommit};
        use triblespace::core::inline::Inline;
        use triblespace::core::repo::memoryrepo::MemoryRepo;
        use triblespace::core::repo::{BlobStorePut, KeyedCommitStore, StorageClose};
        use triblespace::core::signing::{SigningPublicKey, SigningSignature};
        use triblespace_net::owner::{OwnerAcquisition, OwnerAnswer};

        type Answer = Pin<Box<dyn Future<Output = OwnerAnswer> + Send>>;

        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("rules-remote.pile");
        let key_path = dir.path().join("rules.key");
        let socket = dir.path().join("run").join("acquire.sock");
        std::fs::File::create(&pile_path).unwrap();
        let signer = triblespace::core::signing_key_file::init_typed(
            &key_path,
            triblespace::core::signing::SCHEME_ML_DSA_44,
        )
        .unwrap();
        let keyed_handle = signer.public_key().get_handle();
        let host = crate::storage::NodeKey::Keyed(
            crate::storage::KeyedNode::new(signer, None).unwrap(),
        )
        .id()
        .host();
        let opened =
            triblespace::core::repo::pile::Pile::open_as_keyed(&pile_path, keyed_handle).unwrap();
        let shared_pile = crate::storage::SharedPile::new(opened);
        let storage = crate::storage::Storage::shared_from_pile(
            pile_path.clone(),
            Some(key_path),
            shared_pile.clone(),
            host,
        )
        .with_owner_socket(socket.clone());

        let marker = genid();
        let readable_frag = entity! { &marker @ metadata::name: "remote rule foundation" };
        let readable_blob: Blob<SimpleArchive> = readable_frag.facts().to_blob();
        let readable_bytes = readable_blob.bytes.clone();
        let mut remote_mem = MemoryRepo::default();
        let readable_handle = remote_mem.put::<SimpleArchive, _>(readable_blob).unwrap();

        let root = storage
            .with_authored(|writer, runtime| {
                let node = writer.key().id();
                let root = storage.open_collection_write_as(writer.store(), RULES_SCOPE_ID, &node, runtime)?;
                let crate::storage::NodeKey::Keyed(keyed) = writer.key() else {
                    anyhow::bail!("expected keyed node");
                };
                let (record, pub_blob, sig_blob) = KeyedCommit::sign(
                    keyed.signer(),
                    root.handle(),
                    Inline::new(readable_handle.raw),
                    empty_metadata_handle(),
                )?;
                writer.store().put::<SigningPublicKey, _>(pub_blob)?;
                writer.store().put::<SigningSignature, _>(sig_blob)?;
                writer.store().insert_keyed_commit(&record)?;
                writer.store().flush()?;
                Ok(root)
            })
            .unwrap();

        let requested = Arc::new(std::sync::Mutex::new(Vec::<[u8; 32]>::new()));
        let owner_pile = shared_pile.clone();
        let owner_requested = Arc::clone(&requested);
        let expected_hash = readable_handle.raw;
        let owner_bytes = readable_bytes.clone();
        let owner = OwnerAcquisition::serve_at(&pile_path, &socket, move |hash: [u8; 32]| -> Answer {
            owner_requested.lock().unwrap().push(hash);
            let answer = if hash == expected_hash {
                let mut pile = owner_pile.clone();
                pile.put::<UnknownBlob, _>(Blob::<UnknownBlob>::new(owner_bytes.clone()))
                    .unwrap();
                OwnerAnswer::Readable
            } else {
                OwnerAnswer::NoProvider {
                    contacted: vec![[0x88; 32]],
                }
            };
            Box::pin(async move { answer })
        })
        .unwrap();

        let found = storage
            .with_authored(|writer, runtime| {
                let facts = prepare_and_read_complete(writer, runtime, root)?;
                let matched = exists!(pattern!(&facts, [{ marker.id @ metadata::name: _?name }]));
                Ok(matched)
            })
            .expect("prepare_and_read_complete must acquire and index remote foundation");
        assert!(found);
        assert_eq!(
            requested
                .lock()
                .unwrap()
                .iter()
                .filter(|h| **h == readable_handle.raw)
                .count(),
            1
        );

        let absent_marker = genid();
        let absent_frag = entity! { &absent_marker @ metadata::name: "missing rule foundation" };
        let absent_blob: Blob<SimpleArchive> = absent_frag.facts().to_blob();
        let absent_handle = remote_mem.put::<SimpleArchive, _>(absent_blob).unwrap();
        storage
            .with_authored(|writer, _| {
                let crate::storage::NodeKey::Keyed(keyed) = writer.key() else {
                    anyhow::bail!("expected keyed node");
                };
                let (record, pub_blob, sig_blob) = KeyedCommit::sign(
                    keyed.signer(),
                    root.handle(),
                    Inline::new(absent_handle.raw),
                    empty_metadata_handle(),
                )?;
                writer.store().put::<SigningPublicKey, _>(pub_blob)?;
                writer.store().put::<SigningSignature, _>(sig_blob)?;
                writer.store().insert_keyed_commit(&record)?;
                writer.store().flush()?;
                Ok(())
            })
            .unwrap();

        let err = storage
            .with_authored(|writer, runtime| prepare_and_read_complete(writer, runtime, root))
            .err().expect("absent remote foundation must still fail closed");
        assert!(
            err.chain().any(|c| c.is::<IncompleteAttachedRead>()),
            "{err:#}"
        );
        assert_eq!(
            requested
                .lock()
                .unwrap()
                .iter()
                .filter(|h| **h == absent_handle.raw)
                .count(),
            1
        );

        drop(owner);
        storage.close().unwrap();
        shared_pile.close().unwrap();
    }
}
