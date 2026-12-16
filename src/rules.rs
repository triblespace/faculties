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
//!   permission; an effector revalidates before acting. There is none here:
//!   the ignite effector that started a run for a concluded goal was removed
//!   on 2026-11-24, and the nudge never had one. Conclusions are published
//!   and nothing acts on them.
//!
//! The driver runs whatever the pile's current reading selects. The text in
//! `src/rules/*.rules` is a seed, published by `rules tick` only when no
//! reading exists; a revised rule is a new revision under a new reading.
//!
//! Requests are tick-free: `run_for(goal)` is one enduring request per goal
//! (ignite ignites a goal once), and `nudge_after(last asking)` is one
//! aggregate reminder per quiet period. Neither is fresh when it is read.

pub mod cli;
pub mod mcp;
pub mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error as StdError;
use std::fmt::Write as _;
use std::path::PathBuf;

use anyhow::{bail, Context, Result};
use triblespace::core::collection::observed_store::ObservedStore;
use triblespace::core::collection::{Collection, CollectionSnapshotExt, CollectionStore};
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
    rules, ASK_JP_REVISION, ENVIRONMENT_ANCHOR, IGNITE_REVISION, KIND_TICK,
};

use crate::schemas::rules::DEFAULT_SCOPE_ID as RULES_SCOPE_ID;
use crate::storage::{FacultySnapshot, Storage};

/// Both front ends publish the same revision through the active node.
fn publish_view(storage: &Storage, fragment: Fragment) -> Result<()> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root =
            storage.open_collection_write_as(writer.store(), RULES_SCOPE_ID, &node, runtime)?;
        writer.commit(root, fragment)?;
        writer.store().flush()?;
        Ok(())
    })
}

/// Keep the facts and the blobs used to interpret them in the same snapshot.
fn read_scope<T>(
    storage: &Storage,
    scope: Id,
    read: impl FnOnce(TribleSet, &FacultySnapshot) -> Result<T>,
) -> Result<T> {
    storage.with_authored(|writer, runtime| {
        let node = writer.key().id();
        let root = storage.open_collection_read_as(writer.store(), scope, &node, runtime)?;
        let snapshot = writer.store().snapshot()?;
        read(snapshot.collection(root)?.view()?, &snapshot)
    })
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
pub const WEEK_SECS: i64 = 604_800;

/// How long after an asking JP is not asked again (`ask-jp-due.sh`).
pub const ASK_QUIET_SECS: i64 = 86_400;

const IGNITE_TEXT: &str = include_str!("rules/ignite.rules");
const ASK_JP_TEXT: &str = include_str!("rules/ask_jp.rules");

/// Everything one sensor pass observed. Absence is an empty list or `None`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Sensed {
    pub eligible: Vec<Id>,
    /// The fresh weekly Claude quota observation that was under or on pace.
    pub quota_ok: Option<Id>,
    pub ask_open: Vec<Id>,
    /// The last asking (Unix seconds, 0 when never) when it is over 24 h ago.
    pub ask_quiet_since: Option<i64>,
}

/// Goals `ignite.sh` would consider: todo, tagged `#owner`, none of
/// [`IGNITE_SKIP`], not ignited before. Tags are the goal's tag facts only:
/// words in a title that look like tags are not tags.
pub fn eligible_goals(states: &[GoalState], owner: &str, ignited: &BTreeSet<Id>) -> Vec<Id> {
    let mut goals: Vec<Id> = states
        .iter()
        .filter(|state| state.status.as_deref() == Some("todo"))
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

/// Open `#ask-jp` goals: tagged, with a current status that is not done.
pub fn open_asks(states: &[GoalState]) -> Vec<Id> {
    let mut goals: Vec<Id> = states
        .iter()
        .filter(|state| state.tags.iter().any(|tag| tag == "ask-jp"))
        .filter(|state| {
            state
                .status
                .as_deref()
                .is_some_and(|status| status != "done")
        })
        .map(|state| state.goal)
        .collect();
    goals.sort();
    goals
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

/// The last asking when it lies more than [`ASK_QUIET_SECS`] in the past.
pub fn ask_quiet_since(last_asked: Option<i64>, now: i64) -> Option<i64> {
    match last_asked {
        Some(asked) if now - asked < ASK_QUIET_SECS => None,
        other => Some(other.unwrap_or(0)),
    }
}

/// One tick: its kind, its observation time, and every positive observation.
/// Intrinsically identified, so the tick is what it saw.
pub fn tick_fragment(at: IntervalValue, sensed: &Sensed) -> Result<Fragment> {
    let quiet = sensed.ask_quiet_since.map(quota::unix_point).transpose()?;
    Ok(entity! { _ @
        metadata::tag: &KIND_TICK,
        metadata::created_at: at,
        rules::eligible*: sensed.eligible.iter().copied(),
        rules::quota_ok?: sensed.quota_ok,
        rules::ask_open*: sensed.ask_open.iter().copied(),
        rules::ask_quiet_since?: quiet,
    })
}

/// Both rule revisions, parsed from their text with the attribute aliases
/// bound to `attribute.id()`, plus the one reading that selects them.
pub fn program() -> Result<Fragment> {
    let attributes = [
        ("eligible", rules::eligible.id()),
        ("quota_ok", rules::quota_ok.id()),
        ("ask_open", rules::ask_open.id()),
        ("ask_quiet_since", rules::ask_quiet_since.id()),
        ("run_for", rules::run_for.id()),
        ("requested_in", rules::requested_in.id()),
        ("nudge_after", rules::nudge_after.id()),
        ("nudge_about", rules::nudge_about.id()),
        ("nudge_in", rules::nudge_in.id()),
    ];
    let header: String = attributes
        .iter()
        .map(|(name, id)| format!("alias {name} = id\"{id:x}\";\n"))
        .collect();
    let mut fragment = Fragment::empty();
    for (name, body) in [("ignite", IGNITE_TEXT), ("ask_jp", ASK_JP_TEXT)] {
        let source = format!("{header}{body}");
        fragment += text::parse(source.into_bytes().into())
            .with_context(|| format!("parse src/rules/{name}.rules"))?;
    }
    fragment += entity! { _ @
        environment::reading_of: ENVIRONMENT_ANCHOR,
        environment::selects*: [IGNITE_REVISION, ASK_JP_REVISION],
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

/// Nudge requests supported by one tick, each with the questions it carries.
pub fn nudges_in<P: TriblePattern>(facts: &P, tick: Id) -> BTreeMap<Id, BTreeSet<Id>> {
    let mut nudges = BTreeMap::<Id, BTreeSet<Id>>::new();
    for (nudge, question) in find!(
        (nudge: Id, question: Id),
        pattern!(facts, [{ ?nudge @ rules::nudge_in: &tick, rules::nudge_about: ?question }])
    ) {
        nudges.entry(nudge).or_default().insert(question);
    }
    nudges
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

/// Built-in readable labels for the colony's seed rule attributes and revisions.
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

/// Analyze the built-in colony seed rules (`ignite.rules` + `ask_jp.rules`).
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
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy, CollectionStoreExt};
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
            ..Sensed::default()
        };
        let tick = tick_fragment(quota::unix_point(1).unwrap(), &sensed).unwrap();
        assert!(
            find!(q: Id, pattern!(tick.facts(), [{ _?t @ rules::quota_ok: ?q }]))
                .next()
                .is_none()
        );
    }

    #[test]
    fn eligibility_and_quiet_follow_the_scripts() {
        let state = |status: &str, tags: &[&str]| GoalState {
            goal: *genid(),
            status: Some(status.to_owned()),
            tags: tags.iter().map(|t| t.to_string()).collect(),
        };
        let ready = state("todo", &["focus", "zooid-a"]);
        let parked = state("todo", &["zooid-a", "parking"]);
        let horizon = state("todo", &["zooid-a", "horizon"]);
        let other = state("todo", &["zooid-b"]);
        let doing = state("doing", &["zooid-a"]);
        let ignited_goal = state("todo", &["zooid-a"]);
        let ask = state("blocked", &["ask-jp", "zooid-a"]);
        let answered = state("done", &["ask-jp"]);
        let states = vec![
            ready.clone(),
            parked,
            horizon,
            other,
            doing,
            ignited_goal.clone(),
            ask.clone(),
            answered,
        ];
        let ignited = BTreeSet::from([ignited_goal.goal]);
        assert_eq!(
            eligible_goals(&states, "zooid-a", &ignited),
            vec![ready.goal]
        );
        assert_eq!(open_asks(&states), vec![ask.goal]);
        assert_eq!(ask_quiet_since(None, 100), Some(0));
        assert_eq!(ask_quiet_since(Some(100), 100 + ASK_QUIET_SECS - 1), None);
        assert_eq!(ask_quiet_since(Some(100), 100 + ASK_QUIET_SECS), Some(100));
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
            ask_open: vec![*genid()],
            ask_quiet_since: Some(0),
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
        assert_eq!(
            nudges_in(&facts, first).keys().collect::<Vec<_>>(),
            nudges_in(&facts, second).keys().collect::<Vec<_>>()
        );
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
                ..Sensed::default()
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
        assert_eq!(analysis.rules.len(), 2);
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
            environment::selects: IGNITE_REVISION,
        }
        .into_facts();
        let err = analyze_collection_facts(&forked, &mut labels)
            .unwrap_err()
            .to_string();
        assert!(err.contains("forked reading"), "{err}");
    }
}
