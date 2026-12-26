//! Malleable, demand-driven Avalanche views evaluated ephemerally over frozen snapshots.
//!
//! Realises JP's 4 Dec 2026 malleable-tools direction (goal `ea6605e9`):
//! - A view revision is ordinary positive Avalanche rule facts stored in a
//!   `rules` collection, tagged with [`KIND_VIEW_REVISION`], named with
//!   `metadata::name`, and versioned via `metadata::supersedes`.
//! - Every published and evaluated view revision is statically gated by FKMP
//!   weak-acyclicity (`reactive::analysis::analyze`), rejecting cyclic scalar
//!   computes or `core` constructions as `PotentialAvalanche` before execution.
//! - Evaluation runs in a fresh in-memory `reactive::Environment` combining
//!   three explicit spaces: the frozen `rules` snapshot, the frozen read-only
//!   `readings` snapshot (e.g. `Quota`), and ephemeral `demand` entities
//!   carrying explicit `demand_target` + `demand_as_of` inputs. Zero
//!   intermediate facts are written back to any pile.
//! - Every answer carries the exact pinned `view_revision` ID so a caller or
//!   second zooid can follow a result straight to the editable Avalanche text,
//!   publish a superseding revision without rebuilding binaries, and compare
//!   the old and new revisions against the exact same saved reading.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{bail, Context, Result};
use triblespace::core::inline::encodings::{
    f64::F64,
    genid::GenId,
    time::{Lower, NsDuration},
    UnknownInline,
};
use triblespace::core::inline::{Encodes, RawInline};
use triblespace::core::metadata;
use triblespace::core::query::register::{resolve, ObservationOrder};
use triblespace::core::reactive::analysis::{analyze, ProgramAnalysis, TerminationVerdict};
use triblespace::core::reactive::{schema as r, text, Environment, Progress};
use triblespace::prelude::*;

use crate::quota::{self as quota_mod, IntervalValue};
use crate::schemas::decide::{decide, KIND_DECISION, KIND_RESOLUTION_SNAPSHOT};
use crate::schemas::habit::{
    attrs as habit_attrs, Condition as HabitCondition, KIND_DONE_ID, KIND_HABIT_ID, KIND_STATE_ID,
    STATE_PAUSED,
};
use crate::schemas::quota::quota;
use crate::schemas::rules::view::{
    self, DUE_COOLING, DUE_NOW, KIND_VIEW_REVISION, PACE_OVER, PACE_UNDER,
};

/// Well-known attribute and constant aliases automatically available in view
/// `.rules` text (and labelled in comments when projecting a stored revision).
pub fn standard_view_aliases() -> Vec<(&'static str, Id)> {
    vec![
        ("demand_target", view::demand_target.id()),
        ("demand_as_of", view::demand_as_of.id()),
        ("answers", view::answers.id()),
        ("elapsed_percent", view::elapsed_percent.id()),
        ("pace_delta", view::pace_delta.id()),
        ("pace_state", view::pace_state.id()),
        ("PACE_UNDER", PACE_UNDER),
        ("PACE_OVER", PACE_OVER),
        ("snapshot_last_done", view::snapshot_last_done.id()),
        ("snapshot_cooldown", view::snapshot_cooldown.id()),
        ("elapsed_duration", view::elapsed_duration.id()),
        ("due_state", view::due_state.id()),
        ("DUE_NOW", DUE_NOW),
        ("DUE_COOLING", DUE_COOLING),
        ("quota_provider", quota::provider.id()),
        ("quota_window", quota::window.id()),
        ("quota_used_percent", quota::used_percent.id()),
        ("quota_resets_at", quota::resets_at.id()),
        ("created_at", metadata::created_at.id()),
    ]
}

fn prepend_standard_aliases(source: &str) -> String {
    let mut out = String::new();
    for (name, id) in standard_view_aliases() {
        let decl = format!("alias {name} =");
        if !source.contains(&decl) {
            let _ = writeln!(out, "alias {name} = id\"{id:x}\";");
        }
    }
    out.push_str(source);
    out
}

/// Built-in seed `quota-summary` v1 view: projects `quota_used_percent` for a
/// demanded Quota observation. Editable from inside the pile without a rebuild.
pub fn quota_summary_v1_source() -> String {
    let [rev, c0, c1, c2, c3, t_dem, t_obs, t_used, t_ans] = std::array::from_fn(|_| *genid());
    format!(
        r#"// quota-summary v1: reports used_percent for a demanded Quota observation.
alias rev_summary = id"{rev:x}";
alias c0 = id"{c0:x}";
alias c1 = id"{c1:x}";
alias c2 = id"{c2:x}";
alias c3 = id"{c3:x}";
alias t_dem = id"{t_dem:x}";
alias t_obs = id"{t_obs:x}";
alias t_used = id"{t_used:x}";
alias t_ans = id"{t_ans:x}";

rule @rev_summary {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_obs);
  matches @c1 (?t_obs @quota_used_percent ?t_used);
  core @c2 (?t_ans @answers ?t_dem);
  emits @c3 (?t_ans @quota_used_percent ?t_used);
}}
"#
    )
}

/// Built-in seed `habit-due` v1 view (CC's tarpit test on `ea6605e9`):
/// pure positive Avalanche rules over the `active_habits` snapshot-boundary
/// projection (`snapshot_last_done` + `snapshot_cooldown`), computing elapsed
/// time via `NS_TAI_DIFF` and classifying `DUE_NOW` vs `DUE_COOLING` via
/// `NS_DURATION_LE` / `NS_DURATION_LT`.
pub fn habit_due_v1_source() -> String {
    let [r_elapsed, r_due, r_cooling] = std::array::from_fn(|_| *genid());
    let c: [Id; 16] = std::array::from_fn(|_| *genid());
    let t: [Id; 10] = std::array::from_fn(|_| *genid());
    format!(
        r#"// habit-due v1: computes elapsed since last completion and classifies DUE_NOW vs DUE_COOLING.
alias r_elapsed = id"{r_elapsed:x}";
alias r_due = id"{r_due:x}";
alias r_cooling = id"{r_cooling:x}";
alias c0 = id"{c0:x}"; alias c1 = id"{c1:x}"; alias c2 = id"{c2:x}"; alias c3 = id"{c3:x}";
alias c4 = id"{c4:x}"; alias c5 = id"{c5:x}"; alias c6 = id"{c6:x}"; alias c7 = id"{c7:x}";
alias c8 = id"{c8:x}"; alias c9 = id"{c9:x}"; alias c10 = id"{c10:x}"; alias c11 = id"{c11:x}";
alias c12 = id"{c12:x}"; alias c13 = id"{c13:x}"; alias c14 = id"{c14:x}"; alias c15 = id"{c15:x}";
alias t_dem = id"{t0:x}"; alias t_hab = id"{t1:x}"; alias t_now = id"{t2:x}";
alias t_done = id"{t3:x}"; alias t_cool = id"{t4:x}"; alias t_elapsed = id"{t5:x}";
alias t_ans = id"{t6:x}"; alias t_due = id"{t7:x}"; alias t_cool_tag = id"{t8:x}";

rule @r_elapsed {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_hab);
  matches @c1 (?t_dem @demand_as_of ?t_now);
  matches @c2 (?t_hab @snapshot_last_done ?t_done);
  matches @c3 (?t_hab @snapshot_cooldown ?t_cool);
  compute @c4 NS_TAI_DIFF(?t_now, ?t_done) -> ?t_elapsed;
  core @c5 (?t_ans @answers ?t_dem);
  emits @c6 (?t_ans @elapsed_duration ?t_elapsed);
  emits @c7 (?t_ans @snapshot_cooldown ?t_cool);
}}

rule @r_due {{
  operation POSITIVE;
  matches @c8 (?t_ans @elapsed_duration ?t_elapsed);
  matches @c9 (?t_ans @snapshot_cooldown ?t_cool);
  literal ?t_due genid(@DUE_NOW);
  constraint @c10 NS_DURATION_LE(?t_cool, ?t_elapsed);
  emits @c11 (?t_ans @due_state ?t_due);
}}

rule @r_cooling {{
  operation POSITIVE;
  matches @c12 (?t_ans @elapsed_duration ?t_elapsed);
  matches @c13 (?t_ans @snapshot_cooldown ?t_cool);
  literal ?t_cool_tag genid(@DUE_COOLING);
  constraint @c14 NS_DURATION_LT(?t_elapsed, ?t_cool);
  emits @c15 (?t_ans @due_state ?t_cool_tag);
}}
"#,
        c0 = c[0],
        c1 = c[1],
        c2 = c[2],
        c3 = c[3],
        c4 = c[4],
        c5 = c[5],
        c6 = c[6],
        c7 = c[7],
        c8 = c[8],
        c9 = c[9],
        c10 = c[10],
        c11 = c[11],
        c12 = c[12],
        c13 = c[13],
        c14 = c[14],
        c15 = c[15],
        t0 = t[0],
        t1 = t[1],
        t2 = t[2],
        t3 = t[3],
        t4 = t[4],
        t5 = t[5],
        t6 = t[6],
        t7 = t[7],
        t8 = t[8],
    )
}

/// Explicit non-monotone snapshot-boundary combinators evaluated once over a
/// frozen readings snapshot before seeding the monotone Avalanche fixpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapshotSeed {
    /// Latest Quota observation per `(provider, account, window, bucket)` group.
    LatestQuota,
    /// Active (non-paused register-head) Habits carrying `snapshot_last_done`
    /// and `snapshot_cooldown` ephemeral projection facts.
    ActiveHabits,
    /// Open Decisions (`KIND_DECISION` minus anchors targeted by `KIND_RESOLUTION_SNAPSHOT`).
    OpenDecisions,
}

impl SnapshotSeed {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "latest_quota" | "latest-quota" => Ok(Self::LatestQuota),
            "active_habits" | "active-habits" => Ok(Self::ActiveHabits),
            "open_decisions" | "open-decisions" => Ok(Self::OpenDecisions),
            other => bail!(
                "unknown snapshot seed {other:?}; expected latest_quota, active_habits, or open_decisions"
            ),
        }
    }

    /// Default readings collection name paired with this snapshot seed.
    pub fn default_collection(self) -> &'static str {
        match self {
            Self::LatestQuota => "quota",
            Self::ActiveHabits => "habits",
            Self::OpenDecisions => "decisions",
        }
    }
}

/// Result of a snapshot-boundary pre-pass: demanded target IDs plus any
/// ephemeral snapshot-projection facts (e.g. `snapshot_last_done`, `snapshot_cooldown`).
pub struct SeededSnapshot {
    pub targets: Vec<Id>,
    pub extra_facts: TribleSet,
}

/// Compute one explicit non-monotone snapshot-boundary seed over frozen
/// `readings_facts` (and optional blob reader for habit conditions/states).
pub fn seed_snapshot_demands<B: BlobStoreGet>(
    seed: SnapshotSeed,
    readings_facts: &impl TriblePattern,
    blobs: Option<&B>,
) -> Result<SeededSnapshot> {
    match seed {
        SnapshotSeed::LatestQuota => {
            let rows = quota_mod::observation_rows(readings_facts);
            let mut latest: BTreeMap<quota_mod::GroupKey, (i128, Id)> = BTreeMap::new();
            for row in rows {
                latest
                    .entry(row.key)
                    .and_modify(|best| {
                        if (row.observed, row.event) > *best {
                            *best = (row.observed, row.event);
                        }
                    })
                    .or_insert((row.observed, row.event));
            }
            let targets = latest.into_values().map(|(_, id)| id).collect();
            Ok(SeededSnapshot {
                targets,
                extra_facts: TribleSet::new(),
            })
        }
        SnapshotSeed::ActiveHabits => {
            let Some(reader) = blobs else {
                bail!("active_habits snapshot seed requires a blob reader for condition and state strings");
            };
            let habits: BTreeSet<Id> = find!(
                h: Id,
                readings_facts.pattern::<GenId>(
                    h,
                    metadata::tag.id().to_inline(),
                    KIND_HABIT_ID.to_inline()
                )
            )
            .collect();
            let order = ObservationOrder::new(readings_facts, metadata::supersedes.id());
            let mut targets = Vec::new();
            let mut extra_facts = TribleSet::new();
            let epoch_zero = quota_mod::unix_point(0)?;

            for habit in habits {
                let state_events: Vec<Id> = find!(
                    s: Id,
                    and!(
                        readings_facts.pattern::<GenId>(
                            s,
                            metadata::tag.id().to_inline(),
                            KIND_STATE_ID.to_inline()
                        ),
                        readings_facts.pattern::<GenId>(
                            s,
                            habit_attrs::of.id().to_inline(),
                            habit.to_inline()
                        )
                    )
                )
                .collect();
                let state_heads = resolve(&order, state_events);
                let is_paused = state_heads.iter().any(|&head| {
                    find!(
                        h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                        readings_facts.pattern(head.to_inline(), habit_attrs::state.id().to_inline(), h)
                    )
                    .any(|h| {
                        reader
                            .get::<View<str>, blobencodings::UTF8String>(h)
                            .ok()
                            .is_some_and(|s| s.as_ref() == STATE_PAUSED)
                    })
                });
                if is_paused {
                    continue;
                }
                let cooldown_secs = find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    readings_facts.pattern(habit.to_inline(), habit_attrs::condition.id().to_inline(), h)
                )
                .filter_map(|h| reader.get::<View<str>, blobencodings::UTF8String>(h).ok())
                .filter_map(|s| HabitCondition::parse(s.as_ref()).ok())
                .map(|cond| cond.cooldown_secs)
                .next();
                let Some(cooldown_secs) = cooldown_secs else {
                    continue;
                };
                let last_done = find!(
                    (done: Id, at: Lower),
                    and!(
                        readings_facts.pattern::<GenId>(
                            done,
                            metadata::tag.id().to_inline(),
                            KIND_DONE_ID.to_inline()
                        ),
                        readings_facts.pattern::<GenId>(
                            done,
                            habit_attrs::of.id().to_inline(),
                            habit.to_inline()
                        ),
                        readings_facts.pattern(done, metadata::created_at.id().to_inline(), at)
                    )
                )
                .map(|(_, at)| at.0)
                .max();
                let last_done_val = match last_done {
                    Some(ns) => {
                        let enc =
                            triblespace::core::inline::encodings::time::NsDuration::encode(ns).raw;
                        let mut raw = [0u8; 32];
                        raw[0..16].copy_from_slice(&enc[0..16]);
                        raw[16..32].copy_from_slice(&enc[0..16]);
                        Inline::new(raw)
                    }
                    None => epoch_zero,
                };
                let cooldown_ns = i128::from(cooldown_secs) * 1_000_000_000i128;
                extra_facts += entity! { ExclusiveId::force_ref(&habit) @
                    view::snapshot_last_done: last_done_val,
                    view::snapshot_cooldown: cooldown_ns,
                }
                .into_facts();
                targets.push(habit);
            }
            Ok(SeededSnapshot {
                targets,
                extra_facts,
            })
        }
        SnapshotSeed::OpenDecisions => {
            let all_decisions: BTreeSet<Id> = find!(
                d: Id,
                readings_facts.pattern::<GenId>(
                    d,
                    metadata::tag.id().to_inline(),
                    KIND_DECISION.to_inline()
                )
            )
            .collect();
            let resolved: BTreeSet<Id> = find!(
                (res: Id, dec: Id),
                and!(
                    readings_facts.pattern::<GenId>(
                        res,
                        metadata::tag.id().to_inline(),
                        KIND_RESOLUTION_SNAPSHOT.to_inline()
                    ),
                    readings_facts.pattern::<GenId>(res, decide::of.id().to_inline(), dec)
                )
            )
            .map(|(_, dec)| dec)
            .collect();
            let targets = all_decisions.difference(&resolved).copied().collect();
            Ok(SeededSnapshot {
                targets,
                extra_facts: TribleSet::new(),
            })
        }
    }
}

/// Compiled malleable view ready to commit to a `rules` collection.
pub struct CompiledView {
    pub view_revision: Id,
    pub rule_revisions: Vec<Id>,
    pub analysis: ProgramAnalysis,
    pub fragment: Fragment,
}

/// Parse editable Avalanche `.rules` source, verify FKMP weak-acyclicity, and
/// construct the immutable view revision fragment (optionally superseding a
/// prior view revision).
pub fn compile_view_revision(
    name: &str,
    source: &str,
    supersedes: Option<Id>,
) -> Result<CompiledView> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("view name must not be empty");
    }
    let full = prepend_standard_aliases(source);
    let parsed = text::parse(anybytes::Bytes::from(full.into_bytes()))
        .map_err(|e| anyhow::anyhow!("parse view rules: {e}"))?;
    let rule_revisions: Vec<Id> = find!(
        rev: Id,
        parsed
            .facts()
            .pattern::<GenId>(rev, r::operation.id().to_inline(), r::POSITIVE.to_inline())
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    if rule_revisions.is_empty() {
        bail!("view source defines no POSITIVE rule revisions");
    }
    let analysis = analyze(parsed.facts(), rule_revisions.iter().copied())
        .map_err(|e| anyhow::anyhow!("analyze view rules: {e:?}"))?;
    match &analysis.termination {
        TerminationVerdict::WeaklyAcyclic { .. } => {}
        TerminationVerdict::PotentialAvalanche { construct_cycles } => {
            bail!(
                "refusing malleable view {trimmed:?}: FKMP analysis found {} cyclic Construct SCC(s) (PotentialAvalanche)",
                construct_cycles.len()
            );
        }
        TerminationVerdict::DynamicProgram {
            program_writing_rules,
        } => {
            bail!(
                "refusing malleable view {trimmed:?}: {} rule(s) write reactive::schema vocabulary (DynamicProgram)",
                program_writing_rules.len()
            );
        }
    }

    let mut fragment = parsed;
    let name_handle = fragment.put::<blobencodings::UTF8String, _>(trimmed.to_owned());
    let view_entity = entity! {
        metadata::tag: &KIND_VIEW_REVISION,
        metadata::name: name_handle,
        view::view_rule*: rule_revisions.iter().copied(),
        metadata::supersedes?: supersedes,
    };
    let view_revision = view_entity
        .root()
        .expect("malleable view revision has one intrinsic root");
    fragment += view_entity;

    Ok(CompiledView {
        view_revision,
        rule_revisions,
        analysis,
        fragment,
    })
}

/// Metadata summary of a stored malleable view revision.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredViewInfo {
    pub view_revision: Id,
    pub name: Option<String>,
    pub rule_revisions: Vec<Id>,
    pub supersedes: Vec<Id>,
    pub is_head: bool,
}

/// List all stored malleable view revisions in `rules_facts`, marking register heads.
pub fn list_views<B>(rules_facts: &impl TriblePattern, blobs: Option<&B>) -> Vec<StoredViewInfo>
where
    B: BlobStoreGet,
{
    let all_revs: BTreeSet<Id> = find!(
        rev: Id,
        rules_facts.pattern::<GenId>(
            rev,
            metadata::tag.id().to_inline(),
            KIND_VIEW_REVISION.to_inline()
        )
    )
    .collect();
    let heads = resolve(
        &ObservationOrder::new(rules_facts, metadata::supersedes.id()),
        all_revs.iter().copied(),
    );

    all_revs
        .into_iter()
        .map(|view_revision| {
            let name = blobs.and_then(|reader| {
                find!(
                    h: Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
                    rules_facts.pattern(view_revision.to_inline(), metadata::name.id().to_inline(), h)
                )
                .next()
                .and_then(|h| reader.get::<View<str>, blobencodings::UTF8String>(h).ok())
                .map(|v| v.as_ref().to_owned())
            });
            let rule_revisions: Vec<Id> = find!(
                r_id: Id,
                rules_facts.pattern::<GenId>(
                    view_revision.to_inline(),
                    view::view_rule.id().to_inline(),
                    r_id
                )
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
            let supersedes: Vec<Id> = find!(
                prev: Id,
                rules_facts.pattern::<GenId>(
                    view_revision.to_inline(),
                    metadata::supersedes.id().to_inline(),
                    prev
                )
            )
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
            StoredViewInfo {
                view_revision,
                name,
                rule_revisions,
                supersedes,
                is_head: heads.contains(&view_revision),
            }
        })
        .collect()
}

/// Collect the exact rule-graph subset of `rules_facts` belonging to `view_revision`.
pub fn view_rule_subgraph(
    rules_facts: &impl TriblePattern,
    view_revision: Id,
) -> Result<(Vec<Id>, TribleSet)> {
    let rule_revisions: Vec<Id> = find!(
        r_id: Id,
        rules_facts.pattern::<GenId>(
            view_revision.to_inline(),
            view::view_rule.id().to_inline(),
            r_id
        )
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();
    if rule_revisions.is_empty() {
        bail!("view revision {view_revision:x} has no linked view_rule revisions");
    }

    let mut sub = TribleSet::new();
    extend_program(&mut sub, rules_facts, &rule_revisions);
    Ok((rule_revisions, sub))
}

fn copy_entity(into: &mut TribleSet, facts: &impl TriblePattern, entity: Id) {
    for (attr, value) in find!(
        (attr: Id, value: Inline<UnknownInline>),
        facts.pattern::<UnknownInline>(entity.to_inline(), attr, value)
    ) {
        into.insert(&Trible::force(&entity, &attr, &value));
    }
}

// Follow just the selected revisions, their clauses and literal values. A second
// snapshot may supply facts about a clause linked by the first one.
fn extend_program(sub: &mut TribleSet, facts: &impl TriblePattern, revisions: &[Id]) {
    let rev_links = [
        r::matches.id(),
        r::core.id(),
        r::emits.id(),
        r::constraints.id(),
        r::computes.id(),
    ];
    let term_attrs = [
        r::subject.id(),
        r::object.id(),
        r::container.id(),
        r::needle.id(),
        r::left.id(),
        r::right.id(),
        r::output.id(),
    ];

    let mut subjects: BTreeSet<_> = revisions.iter().copied().collect();
    for links in [&rev_links[..], &term_attrs[..]] {
        let mut next = BTreeSet::new();
        for entity in subjects {
            copy_entity(sub, facts, entity);
            for attr in links {
                next.extend(find!(
                    child: Id,
                    sub.pattern::<GenId>(entity.to_inline(), attr.to_inline(), child)
                ));
            }
        }
        subjects = next;
    }
    let literal = r::literal.id();
    for term in subjects {
        for value in find!(
            value: Inline<UnknownInline>,
            facts.pattern::<UnknownInline>(term.to_inline(), literal.to_inline(), value)
        ) {
            sub.insert(&Trible::force(&term, &literal, &value));
        }
    }
}

/// Project a stored malleable view revision back to exact editable Avalanche `.rules` text.
pub fn render_view_source(rules_facts: &impl TriblePattern, view_revision: Id) -> Result<String> {
    let (_, subgraph) = view_rule_subgraph(rules_facts, view_revision)?;
    let mut out = String::new();
    let _ = writeln!(out, "// View revision: {view_revision:x}");
    let _ = writeln!(out, "// Standard attribute IDs (for editing):");
    for (name, id) in standard_view_aliases() {
        let _ = writeln!(out, "//   @{name} = {id:x}");
    }
    let _ = writeln!(out);
    text::write(&subgraph, &mut out).context("project view rules to text")?;
    Ok(out)
}

/// One answer entity emitted for a demanded target in an ephemeral evaluation.
#[derive(Debug, Clone, PartialEq)]
pub struct ViewAnswer {
    pub demand: Id,
    pub target: Id,
    pub answer_id: Id,
    pub used_percent: Option<f64>,
    pub elapsed_percent: Option<f64>,
    pub pace_delta: Option<f64>,
    pub pace_state: Option<Id>,
    pub elapsed_ns: Option<i128>,
    pub due_state: Option<Id>,
    pub facts: BTreeMap<Id, Vec<RawInline>>,
}

/// Result of running one pinned malleable view revision ephemerally.
#[derive(Debug, Clone)]
pub struct ViewEvalResult {
    pub view_revision: Id,
    pub rule_revisions: Vec<Id>,
    pub as_of: IntervalValue,
    pub firings: usize,
    pub answers: Vec<ViewAnswer>,
}

/// Evaluate a pinned malleable view revision in a fresh ephemeral `Environment`
/// against frozen `rules_facts` + `readings_facts` snapshots and explicit
/// `targets` + `as_of` demands. Writes zero facts to any pile.
pub fn evaluate_view(
    rules_facts: &impl TriblePattern,
    view_revision: Id,
    readings_facts: &impl TriblePattern,
    targets: &[Id],
    as_of: IntervalValue,
    budget: usize,
) -> Result<ViewEvalResult> {
    evaluate_view_with_extra(
        rules_facts,
        view_revision,
        readings_facts,
        &TribleSet::new(),
        targets,
        as_of,
        budget,
    )
}

/// Evaluate a pinned malleable view revision with optional ephemeral
/// snapshot-boundary projection facts (`extra_facts`, e.g. from [`seed_snapshot_demands`]).
pub fn evaluate_view_with_extra(
    rules_facts: &impl TriblePattern,
    view_revision: Id,
    readings_facts: &impl TriblePattern,
    extra_facts: &TribleSet,
    targets: &[Id],
    as_of: IntervalValue,
    budget: usize,
) -> Result<ViewEvalResult> {
    let (rule_revisions, mut rule_subgraph) = view_rule_subgraph(rules_facts, view_revision)?;
    let analysis = analyze(&rule_subgraph, rule_revisions.iter().copied())
        .map_err(|e| anyhow::anyhow!("analyze view {view_revision:x}: {e:?}"))?;
    if !analysis.is_weakly_acyclic() {
        bail!(
            "refusing to run non-WeaklyAcyclic view {view_revision:x}: {:?}",
            analysis.termination
        );
    }

    let mut env = Environment::new();
    let (observed_at, _) = <(i128, i128)>::try_from_inline(&as_of)
        .map_err(|e| anyhow::anyhow!("invalid view as-of interval: {e:?}"))?;
    env.observe_time(observed_at);
    // Avalanche owns a TribleSet. Project only predicates the selected rules
    // can match (including intermediates) and pre-existing answer links.
    let mut inputs = BTreeSet::from([view::answers.id()]);
    rule_subgraph += extra_facts.clone();
    extend_program(&mut rule_subgraph, readings_facts, &rule_revisions);
    for &revision in &rule_revisions {
        inputs.extend(find!(
            attr: Id,
            pattern!(&rule_subgraph, [
                { revision @ r::matches: _?clause },
                { _?clause @ r::predicate: ?attr },
            ])
        ));
    }
    for attr in inputs {
        for (entity, value) in find!(
            (entity: Id, value: Inline<UnknownInline>),
            readings_facts.pattern::<UnknownInline>(entity, attr.to_inline(), value)
        ) {
            rule_subgraph.insert(&Trible::force(&entity, &attr, &value));
        }
    }
    env.extend(&rule_subgraph);

    let mut demands = Vec::with_capacity(targets.len());
    let mut demand_facts = TribleSet::new();
    for &target in targets {
        let d = entity! {
            view::demand_target: target,
            view::demand_as_of: as_of,
        };
        let demand_id = d.root().expect("demand entity has one intrinsic root");
        demand_facts += d.into_facts();
        demands.push((demand_id, target));
    }
    env.extend(&demand_facts);
    env.select(rule_revisions.iter().copied());

    let advance = env
        .advance(budget)
        .map_err(|e| anyhow::anyhow!("evaluate view {view_revision:x}: {e:?}"))?;
    if advance.progress != Progress::Quiescent {
        bail!(
            "view {view_revision:x} did not reach quiescence within budget {budget} ({} firings)",
            advance.firings.len()
        );
    }

    let facts = env.facts();
    let mut answers = Vec::new();
    for (demand, target) in demands {
        let answer_ids: BTreeSet<Id> = find!(
            ans: Id,
            facts.pattern::<GenId>(ans, view::answers.id().to_inline(), demand.to_inline())
        )
        .collect();
        for answer_id in answer_ids {
            // The public answer includes annotations no rule had to match.
            let mut facts = TribleSet::new();
            copy_entity(&mut facts, env.facts(), answer_id);
            copy_entity(&mut facts, readings_facts, answer_id);
            let mut by_attr: BTreeMap<Id, Vec<RawInline>> = BTreeMap::new();
            for trible in facts.iter() {
                by_attr
                    .entry(*trible.a())
                    .or_default()
                    .push(trible.v::<UnknownInline>().raw);
            }
            let get_f64 = |attr: Id| -> Option<f64> {
                find!(
                    v: f64,
                    facts.pattern::<F64>(answer_id.to_inline(), attr.to_inline(), v)
                )
                .next()
            };
            let pace_state = find!(
                v: Id,
                facts.pattern::<GenId>(answer_id.to_inline(), view::pace_state.id().to_inline(), v)
            )
            .next();
            let elapsed_ns = find!(
                v: i128,
                facts.pattern::<NsDuration>(
                    answer_id.to_inline(),
                    view::elapsed_duration.id().to_inline(),
                    v
                )
            )
            .next();
            let due_state = find!(
                v: Id,
                facts.pattern::<GenId>(answer_id.to_inline(), view::due_state.id().to_inline(), v)
            )
            .next();
            answers.push(ViewAnswer {
                demand,
                target,
                answer_id,
                used_percent: get_f64(quota::used_percent.id()),
                elapsed_percent: get_f64(view::elapsed_percent.id()),
                pace_delta: get_f64(view::pace_delta.id()),
                pace_state,
                elapsed_ns,
                due_state,
                facts: by_attr,
            });
        }
    }

    Ok(ViewEvalResult {
        view_revision,
        rule_revisions,
        as_of,
        firings: advance.firings.len(),
        answers,
    })
}

/// Format an ephemeral view evaluation result with exact provenance so a caller
/// can follow `view_revision` straight to `rules view show <view_revision>`.
pub fn render_eval_result(result: &ViewEvalResult) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "view_revision: {:x}", result.view_revision);
    let _ = writeln!(
        out,
        "firings: {} (ephemeral, 0 pile writes)",
        result.firings
    );
    let _ = writeln!(out, "answers: {}", result.answers.len());
    for ans in &result.answers {
        let _ = write!(
            out,
            "  target {:x} -> answer {:x}:",
            ans.target, ans.answer_id
        );
        if let Some(u) = ans.used_percent {
            let _ = write!(out, " used={u:.2}%");
        }
        if let Some(e) = ans.elapsed_percent {
            let _ = write!(out, " elapsed={e:.2}%");
        }
        if let Some(d) = ans.pace_delta {
            let _ = write!(out, " pace_delta={d:+.2}pp");
        }
        if let Some(s) = ans.pace_state {
            let label = if s == PACE_UNDER {
                "under_or_on_pace"
            } else if s == PACE_OVER {
                "over_pace"
            } else {
                "custom"
            };
            let _ = write!(out, " pace={label}({s:x})");
        }
        if let Some(ns) = ans.elapsed_ns {
            let secs = ns / 1_000_000_000;
            let _ = write!(out, " elapsed={secs}s");
        }
        if let Some(d) = ans.due_state {
            let label = if d == DUE_NOW {
                "due_now"
            } else if d == DUE_COOLING {
                "cooling"
            } else {
                "custom"
            };
            let _ = write!(out, " due={label}({d:x})");
        }
        let _ = writeln!(out);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quota::{observation_fragment, unix_point, Observation};
    use crate::schemas::quota::PROVIDER_CLAUDE;

    fn edited_quota_v2_source() -> String {
        let [r_metrics, r_under, r_over] = std::array::from_fn(|_| *genid());
        let c: [Id; 20] = std::array::from_fn(|_| *genid());
        let t: [Id; 16] = std::array::from_fn(|_| *genid());
        format!(
            r#"// quota-summary v2: adds elapsed_percent, pace_delta, and pace_state.
alias r_metrics = id"{r_metrics:x}";
alias r_under = id"{r_under:x}";
alias r_over = id"{r_over:x}";
alias c0 = id"{c0:x}";
alias c1 = id"{c1:x}";
alias c2 = id"{c2:x}";
alias c3 = id"{c3:x}";
alias c4 = id"{c4:x}";
alias c5 = id"{c5:x}";
alias c6 = id"{c6:x}";
alias c7 = id"{c7:x}";
alias c8 = id"{c8:x}";
alias c9 = id"{c9:x}";
alias c10 = id"{c10:x}";
alias c11 = id"{c11:x}";
alias c12 = id"{c12:x}";
alias c13 = id"{c13:x}";
alias c14 = id"{c14:x}";
alias c15 = id"{c15:x}";
alias c16 = id"{c16:x}";
alias c17 = id"{c17:x}";
alias c18 = id"{c18:x}";
alias c19 = id"{c19:x}";
alias t_dem = id"{t0:x}";
alias t_obs = id"{t1:x}";
alias t_now = id"{t2:x}";
alias t_used = id"{t3:x}";
alias t_win = id"{t4:x}";
alias t_resets = id"{t5:x}";
alias t_rem = id"{t6:x}";
alias t_elapsed = id"{t7:x}";
alias t_frac = id"{t8:x}";
alias t_hundred = id"{t9:x}";
alias t_elapsed_pct = id"{t10:x}";
alias t_delta = id"{t11:x}";
alias t_ans = id"{t12:x}";
alias t_zero = id"{t13:x}";
alias t_under = id"{t14:x}";
alias t_over = id"{t15:x}";

rule @r_metrics {{
  operation POSITIVE;
  matches @c0 (?t_dem @demand_target ?t_obs);
  matches @c1 (?t_dem @demand_as_of ?t_now);
  matches @c2 (?t_obs @quota_used_percent ?t_used);
  matches @c3 (?t_obs @quota_window ?t_win);
  matches @c4 (?t_obs @quota_resets_at ?t_resets);
  literal ?t_hundred f64(100.0);
  compute @c5 NS_TAI_DIFF(?t_resets, ?t_now) -> ?t_rem;
  compute @c6 NS_DURATION_SUB(?t_win, ?t_rem) -> ?t_elapsed;
  compute @c7 NS_DURATION_RATIO_F64(?t_elapsed, ?t_win) -> ?t_frac;
  compute @c8 F64_MUL(?t_frac, ?t_hundred) -> ?t_elapsed_pct;
  compute @c9 F64_SUB(?t_used, ?t_elapsed_pct) -> ?t_delta;
  core @c10 (?t_ans @answers ?t_dem);
  emits @c11 (?t_ans @quota_used_percent ?t_used);
  emits @c12 (?t_ans @elapsed_percent ?t_elapsed_pct);
  emits @c13 (?t_ans @pace_delta ?t_delta);
}}

rule @r_under {{
  operation POSITIVE;
  matches @c14 (?t_ans @pace_delta ?t_delta);
  literal ?t_zero f64(0.0);
  literal ?t_under genid(@PACE_UNDER);
  constraint @c15 F64_LE(?t_delta, ?t_zero);
  emits @c16 (?t_ans @pace_state ?t_under);
}}

rule @r_over {{
  operation POSITIVE;
  matches @c17 (?t_ans @pace_delta ?t_delta);
  literal ?t_zero f64(0.0);
  literal ?t_over genid(@PACE_OVER);
  constraint @c18 F64_LT(?t_zero, ?t_delta);
  emits @c19 (?t_ans @pace_state ?t_over);
}}
"#,
            c0 = c[0],
            c1 = c[1],
            c2 = c[2],
            c3 = c[3],
            c4 = c[4],
            c5 = c[5],
            c6 = c[6],
            c7 = c[7],
            c8 = c[8],
            c9 = c[9],
            c10 = c[10],
            c11 = c[11],
            c12 = c[12],
            c13 = c[13],
            c14 = c[14],
            c15 = c[15],
            c16 = c[16],
            c17 = c[17],
            c18 = c[18],
            c19 = c[19],
            t0 = t[0],
            t1 = t[1],
            t2 = t[2],
            t3 = t[3],
            t4 = t[4],
            t5 = t[5],
            t6 = t[6],
            t7 = t[7],
            t8 = t[8],
            t9 = t[9],
            t10 = t[10],
            t11 = t[11],
            t12 = t[12],
            t13 = t[13],
            t14 = t[14],
            t15 = t[15],
        )
    }

    #[test]
    fn quota_malleable_view_roundtrip_inspect_edit_and_compare_pinned_revisions() {
        // 1. Save an initial Quota observation (41% used, 33% of a 1000s window elapsed).
        let base_unix = 1_765_500_000i64;
        let window_secs = 1_000u64;
        let resets_at = base_unix + window_secs as i64;
        let as_of = unix_point(base_unix + 330).unwrap();

        let (obs1_frag, obs1_id) = observation_fragment(&Observation {
            provider: PROVIDER_CLAUDE,
            account: "digest-a".into(),
            window_secs,
            used_percent: 41.0,
            resets_at,
            observed_at: base_unix + 330,
            host: "sky".into(),
            bucket: None,
        })
        .unwrap();
        let mut readings = obs1_frag.into_facts();

        // 2. Publish seed v1 view into rules facts.
        let v1 = compile_view_revision("quota-summary", &quota_summary_v1_source(), None).unwrap();
        let mut rules_facts = v1.fragment.into_facts();
        let rules_before_eval = rules_facts.len();
        let readings_before_eval = readings.len();

        // 3. Run v1 ephemerally on obs1; check zero writes and exact view_revision provenance.
        let res_v1 = evaluate_view(
            &rules_facts,
            v1.view_revision,
            &readings,
            &[obs1_id],
            as_of,
            64,
        )
        .unwrap();
        assert_eq!(res_v1.view_revision, v1.view_revision);
        assert_eq!(res_v1.answers.len(), 1);
        assert!((res_v1.answers[0].used_percent.unwrap() - 41.0).abs() < 1e-9);
        assert_eq!(res_v1.answers[0].elapsed_percent, None);
        assert_eq!(res_v1.answers[0].pace_delta, None);
        assert_eq!(rules_facts.len(), rules_before_eval);
        assert_eq!(readings.len(), readings_before_eval);

        // 4. Follow res_v1.view_revision to its editable Avalanche text.
        let rendered_v1 = render_view_source(&rules_facts, res_v1.view_revision).unwrap();
        assert!(rendered_v1.contains("operation POSITIVE;"), "{rendered_v1}");
        assert!(
            rendered_v1.contains(&format!("{:x}", quota::used_percent.id())),
            "{rendered_v1}"
        );

        // 5. Publish v2 superseding v1 (adding elapsed_percent, pace_delta, pace_state).
        let v2 = compile_view_revision(
            "quota-summary",
            &edited_quota_v2_source(),
            Some(v1.view_revision),
        )
        .unwrap();
        rules_facts += v2.fragment.into_facts();

        // Register heads resolve to [v2], while v1 remains immutable and runnable.
        let listed = list_views::<triblespace::core::repo::memoryrepo::MemoryStoreSnapshot>(
            &rules_facts,
            None,
        );
        assert_eq!(listed.len(), 2);
        let head_ids: Vec<Id> = listed
            .iter()
            .filter(|v| v.is_head)
            .map(|v| v.view_revision)
            .collect();
        assert_eq!(head_ids, vec![v2.view_revision]);

        // 6. Live usage moves on (a newer 72% observation and an under-pace 20% observation).
        let (obs2_frag, obs2_id) = observation_fragment(&Observation {
            provider: PROVIDER_CLAUDE,
            account: "digest-a".into(),
            window_secs,
            used_percent: 72.0,
            resets_at,
            observed_at: base_unix + 600,
            host: "sky".into(),
            bucket: None,
        })
        .unwrap();
        let (obs3_frag, obs3_id) = observation_fragment(&Observation {
            provider: PROVIDER_CLAUDE,
            account: "digest-b".into(),
            window_secs,
            used_percent: 20.0,
            resets_at,
            observed_at: base_unix + 330,
            host: "stars".into(),
            bucket: None,
        })
        .unwrap();
        readings += obs2_frag.into_facts();
        readings += obs3_frag.into_facts();

        // 7. Second zooid runs BOTH pinned v1 and v2 on the EXACT SAME saved obs1 + as_of.
        let compare_v1 = evaluate_view(
            &rules_facts,
            v1.view_revision,
            &readings,
            &[obs1_id],
            as_of,
            64,
        )
        .unwrap();
        let compare_v2 = evaluate_view(
            &rules_facts,
            v2.view_revision,
            &readings,
            &[obs1_id],
            as_of,
            64,
        )
        .unwrap();

        assert_eq!(compare_v1.answers.len(), 1);
        assert!((compare_v1.answers[0].used_percent.unwrap() - 41.0).abs() < 1e-9);
        assert_eq!(compare_v1.answers[0].elapsed_percent, None);

        assert_eq!(compare_v2.answers.len(), 1);
        assert!((compare_v2.answers[0].used_percent.unwrap() - 41.0).abs() < 1e-9);
        assert!((compare_v2.answers[0].elapsed_percent.unwrap() - 33.0).abs() < 1e-9);
        assert!((compare_v2.answers[0].pace_delta.unwrap() - 8.0).abs() < 1e-9);
        assert_eq!(compare_v2.answers[0].pace_state, Some(PACE_OVER));

        // Under-pace reading obs3 at the same as_of classifies as PACE_UNDER.
        let under_v2 = evaluate_view(
            &rules_facts,
            v2.view_revision,
            &readings,
            &[obs3_id],
            as_of,
            64,
        )
        .unwrap();
        assert!((under_v2.answers[0].elapsed_percent.unwrap() - 33.0).abs() < 1e-9);
        assert!((under_v2.answers[0].pace_delta.unwrap() - (-13.0)).abs() < 1e-9);
        assert_eq!(under_v2.answers[0].pace_state, Some(PACE_UNDER));

        // Newer live reading obs2 is isolated from obs1's demand.
        let _ = obs2_id;
    }

    #[test]
    fn projected_inputs_preserve_stored_answers_and_unmatched_annotations() -> Result<()> {
        let v = compile_view_revision("quota-summary", &quota_summary_v1_source(), None)?;
        let target = *genid();
        let as_of = unix_point(0)?;
        let demand = entity! {
            view::demand_target: target,
            view::demand_as_of: as_of,
        }
        .root()
        .unwrap();
        let annotation = *genid();
        let mut shared = v.fragment.into_facts();
        shared += entity! {
            view::answers: demand,
            metadata::tag: annotation,
            view::elapsed_percent: 17.0,
        }
        .into_facts();
        let archive = crate::storage::FactArchive::new(vec![(&shared).into()]);
        let result = evaluate_view(&archive, v.view_revision, &archive, &[target], as_of, 64)?;
        assert_eq!(result.answers.len(), 1);
        let answer = &result.answers[0];
        assert_eq!(answer.elapsed_percent, Some(17.0));
        let tag: Inline<GenId> = annotation.to_inline();
        assert_eq!(answer.facts[&metadata::tag.id()], [tag.raw]);
        Ok(())
    }

    #[test]
    fn compile_view_rejects_cyclic_scalar_avalanche_before_publish() {
        let [rev, c0, c1, c2, t_x, t_n, t_one, t_next] = std::array::from_fn(|_| *genid());
        let runaway = format!(
            r#"
alias rev = id"{rev:x}";
alias c0 = id"{c0:x}";
alias c1 = id"{c1:x}";
alias c2 = id"{c2:x}";
alias t_x = id"{t_x:x}";
alias t_n = id"{t_n:x}";
alias t_one = id"{t_one:x}";
alias t_next = id"{t_next:x}";
rule @rev {{
  operation POSITIVE;
  matches @c0 (?t_x @pace_delta ?t_n);
  literal ?t_one f64(1.0);
  compute @c1 F64_ADD(?t_n, ?t_one) -> ?t_next;
  emits @c2 (?t_x @pace_delta ?t_next);
}}
"#
        );
        let err = compile_view_revision("runaway", &runaway, None)
            .err()
            .expect("cyclic compute must be refused");
        assert!(
            format!("{err:#}").contains("PotentialAvalanche"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn snapshot_seeds_drive_habit_due_latest_quota_and_open_decisions_without_manual_targets() {
        use triblespace::core::blob::MemoryBlobStore;
        use triblespace::core::repo::{BlobStorePut, SnapshotSource};

        let t0 = 1_765_500_000i64;
        let as_of = unix_point(t0 + 4_000).unwrap();

        // 1. ActiveHabits + malleable habit-due v1:
        //    - h_due: every 1h, last done at t0 (elapsed 4000s >= 3600s -> DUE_NOW)
        //    - h_cooling: every 2h, last done at t0 (elapsed 4000s < 7200s -> DUE_COOLING)
        //    - h_never: every 1h, never done (last_done=0 -> DUE_NOW)
        //    - h_paused: every 1h, paused head -> excluded by ActiveHabits seed!
        let mut blobs = MemoryBlobStore::new();
        let mut habit_facts = TribleSet::new();
        let mut add_habit = |label: &str, cond: &str| -> Id {
            let l_h = blobs
                .put::<blobencodings::UTF8String, _>(label.to_owned())
                .unwrap();
            let c_h = blobs
                .put::<blobencodings::UTF8String, _>(cond.to_owned())
                .unwrap();
            let n_h = blobs
                .put::<blobencodings::UTF8String, _>("nudge".to_owned())
                .unwrap();
            let frag = entity! {
                metadata::tag: &KIND_HABIT_ID,
                habit_attrs::label: l_h,
                habit_attrs::condition: c_h,
                habit_attrs::nudge: n_h,
            };
            let id = frag.root().unwrap();
            habit_facts += frag.into_facts();
            id
        };
        let h_due = add_habit("due-habit", "every 1h");
        let h_cooling = add_habit("cooling-habit", "every 2h");
        let h_never = add_habit("never-done-habit", "every 1h");
        let h_paused = add_habit("paused-habit", "every 1h");

        let done_t0 = unix_point(t0).unwrap();
        for h in [h_due, h_cooling] {
            habit_facts += entity! { _ @
                metadata::tag: &KIND_DONE_ID,
                habit_attrs::of: h,
                metadata::created_at: done_t0,
            }
            .into_facts();
        }
        let paused_str = blobs
            .put::<blobencodings::UTF8String, _>(STATE_PAUSED.to_owned())
            .unwrap();
        habit_facts += entity! { _ @
            metadata::tag: &KIND_STATE_ID,
            habit_attrs::of: h_paused,
            habit_attrs::state: paused_str,
            metadata::created_at: done_t0,
        }
        .into_facts();

        let snap = blobs.snapshot().unwrap();
        let seeded_habits =
            seed_snapshot_demands(SnapshotSeed::ActiveHabits, &habit_facts, Some(&snap)).unwrap();
        assert_eq!(seeded_habits.targets.len(), 3);
        assert!(!seeded_habits.targets.contains(&h_paused));

        let habit_view = compile_view_revision("habit-due", &habit_due_v1_source(), None).unwrap();
        let rules_facts = habit_view.fragment.into_facts();
        let eval = evaluate_view_with_extra(
            &rules_facts,
            habit_view.view_revision,
            &habit_facts,
            &seeded_habits.extra_facts,
            &seeded_habits.targets,
            as_of,
            128,
        )
        .unwrap();
        assert_eq!(eval.answers.len(), 3);
        let by_target: BTreeMap<Id, &ViewAnswer> =
            eval.answers.iter().map(|a| (a.target, a)).collect();
        assert_eq!(by_target[&h_due].due_state, Some(DUE_NOW));
        assert_eq!(by_target[&h_due].elapsed_ns, Some(4_000 * 1_000_000_000));
        assert_eq!(by_target[&h_cooling].due_state, Some(DUE_COOLING));
        assert_eq!(by_target[&h_never].due_state, Some(DUE_NOW));

        // 2. LatestQuota selects only the newest reading per (provider, account, window, bucket).
        let (q_old, q_old_id) = observation_fragment(&Observation {
            provider: PROVIDER_CLAUDE,
            account: "digest-latest".into(),
            window_secs: 1000,
            used_percent: 25.0,
            resets_at: t0 + 1000,
            observed_at: t0 + 100,
            host: "sky".into(),
            bucket: None,
        })
        .unwrap();
        let (q_new, q_new_id) = observation_fragment(&Observation {
            provider: PROVIDER_CLAUDE,
            account: "digest-latest".into(),
            window_secs: 1000,
            used_percent: 60.0,
            resets_at: t0 + 1000,
            observed_at: t0 + 500,
            host: "sky".into(),
            bucket: None,
        })
        .unwrap();
        let mut q_facts = q_old.into_facts();
        q_facts += q_new.into_facts();
        let seeded_q = seed_snapshot_demands::<
            triblespace::core::repo::memoryrepo::MemoryStoreSnapshot,
        >(SnapshotSeed::LatestQuota, &q_facts, None)
        .unwrap();
        assert_eq!(seeded_q.targets, vec![q_new_id]);
        assert!(!seeded_q.targets.contains(&q_old_id));

        // 3. OpenDecisions returns proposed minus resolved anchors.
        let d_open = *genid();
        let d_closed = *genid();
        let mut d_facts = TribleSet::new();
        d_facts += entity! { ExclusiveId::force_ref(&d_open) @ metadata::tag: &KIND_DECISION }
            .into_facts();
        d_facts += entity! { ExclusiveId::force_ref(&d_closed) @ metadata::tag: &KIND_DECISION }
            .into_facts();
        d_facts += entity! { _ @
            metadata::tag: &KIND_RESOLUTION_SNAPSHOT,
            decide::of: d_closed,
        }
        .into_facts();
        let seeded_d = seed_snapshot_demands::<
            triblespace::core::repo::memoryrepo::MemoryStoreSnapshot,
        >(SnapshotSeed::OpenDecisions, &d_facts, None)
        .unwrap();
        assert_eq!(seeded_d.targets, vec![d_open]);
    }
}
