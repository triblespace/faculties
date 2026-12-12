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
use triblespace::core::inline::encodings::{f64::F64, genid::GenId, UnknownInline};
use triblespace::core::inline::RawInline;
use triblespace::core::metadata;
use triblespace::core::query::register::{resolve, ObservationOrder};
use triblespace::core::reactive::analysis::{analyze, ProgramAnalysis, TerminationVerdict};
use triblespace::core::reactive::{schema as r, text, Environment, Progress};
use triblespace::prelude::*;

use crate::quota::IntervalValue;
use crate::schemas::quota::quota;
use crate::schemas::rules::view::{self, KIND_VIEW_REVISION, PACE_OVER, PACE_UNDER};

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
pub fn list_views<B>(rules_facts: &TribleSet, blobs: Option<&B>) -> Vec<StoredViewInfo>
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
    rules_facts: &TribleSet,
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
    let mut terms = BTreeSet::new();
    let mut children = BTreeSet::new();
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

    for &rev in &rule_revisions {
        for trible in rules_facts.iter() {
            if *trible.e() == rev {
                sub.insert(trible);
                if rev_links.contains(trible.a()) {
                    if let Ok(child) = Id::try_from_inline(trible.v::<GenId>()) {
                        children.insert(child);
                    }
                }
            }
        }
    }
    for trible in rules_facts.iter() {
        if children.contains(trible.e()) {
            sub.insert(trible);
            if term_attrs.contains(trible.a()) {
                if let Ok(term) = Id::try_from_inline(trible.v::<GenId>()) {
                    terms.insert(term);
                }
            }
        }
    }
    for trible in rules_facts.iter() {
        if terms.contains(trible.e()) && *trible.a() == r::literal.id() {
            sub.insert(trible);
        }
    }
    Ok((rule_revisions, sub))
}

/// Project a stored malleable view revision back to exact editable Avalanche `.rules` text.
pub fn render_view_source(rules_facts: &TribleSet, view_revision: Id) -> Result<String> {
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
    rules_facts: &TribleSet,
    view_revision: Id,
    readings_facts: &TribleSet,
    targets: &[Id],
    as_of: IntervalValue,
    budget: usize,
) -> Result<ViewEvalResult> {
    let (rule_revisions, rule_subgraph) = view_rule_subgraph(rules_facts, view_revision)?;
    let analysis = analyze(&rule_subgraph, rule_revisions.iter().copied())
        .map_err(|e| anyhow::anyhow!("analyze view {view_revision:x}: {e:?}"))?;
    if !analysis.is_weakly_acyclic() {
        bail!(
            "refusing to run non-WeaklyAcyclic view {view_revision:x}: {:?}",
            analysis.termination
        );
    }

    let mut env = Environment::new();
    env.extend(&rule_subgraph);
    env.extend(readings_facts);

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
            let mut by_attr: BTreeMap<Id, Vec<RawInline>> = BTreeMap::new();
            for trible in facts.iter() {
                if *trible.e() == answer_id {
                    by_attr
                        .entry(*trible.a())
                        .or_default()
                        .push(trible.v::<UnknownInline>().raw);
                }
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
            answers.push(ViewAnswer {
                demand,
                target,
                answer_id,
                used_percent: get_f64(quota::used_percent.id()),
                elapsed_percent: get_f64(view::elapsed_percent.id()),
                pace_delta: get_f64(view::pace_delta.id()),
                pace_state,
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
}
