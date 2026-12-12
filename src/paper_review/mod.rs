//! Automated paper-review processes for Erlkönig:
//! - Pure-Rust Blacklight-style PRNG-seed affine subsequence scanner ([`rng`]),
//! - GRIM integer-mean feasibility check and duplicate/affine-cloned series
//!   detection ([`stats`]),
//! - Zero-dependency CSV/TSV numeric column extraction ([`csv`]),
//! - Declarative positive Avalanche rules (`paper_review.rules`) that run
//!   directly inside `triblespace_core::reactive::Environment` and Erlkönig's
//!   workspace `CollectionDriver` (`erlkonig-core::rule_evaluation`).

pub mod csv;
pub mod rng;
pub mod stats;

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use anyhow::{Context, Result};
use triblespace::core::metadata;
use triblespace::core::reactive::analysis::ProgramAnalysis;
use triblespace::core::reactive::collection::schema as environment;
use triblespace::core::reactive::{text, Environment};
use triblespace::core::repo::BlobStorePut;
use triblespace::prelude::*;

use crate::rules::analyze_collection_facts;
use crate::schemas::paper_review::{
    self as pr, KIND_DUPLICATE_SERIES, KIND_GRIM_IMPOSSIBLE, KIND_SYNTHETIC_RNG,
    RULE_ESCALATE_FINDING, RULE_FLAG_DUPLICATE, RULE_FLAG_GRIM, RULE_FLAG_RNG, RULE_REQUEST_SCAN,
};
use crate::schemas::rules::ENVIRONMENT_ANCHOR;

const PAPER_REVIEW_RULES_TEXT: &str = include_str!("paper_review.rules");

/// Attribute and kind aliases bound into `paper_review.rules`.
pub fn labels() -> BTreeMap<Id, String> {
    BTreeMap::from([
        (pr::data_deposit.id(), "data_deposit".to_owned()),
        (pr::observed_series.id(), "observed_series".to_owned()),
        (pr::rng_strong_match.id(), "rng_strong_match".to_owned()),
        (pr::grim_impossible.id(), "grim_impossible".to_owned()),
        (pr::duplicate_of.id(), "duplicate_of".to_owned()),
        (pr::scan_request_for.id(), "scan_request_for".to_owned()),
        (pr::scan_request_paper.id(), "scan_request_paper".to_owned()),
        (pr::finding_for.id(), "finding_for".to_owned()),
        (pr::finding_evidence.id(), "finding_evidence".to_owned()),
        (pr::finding_kind.id(), "finding_kind".to_owned()),
        (
            pr::review_escalation_for.id(),
            "review_escalation_for".to_owned(),
        ),
        (pr::escalation_finding.id(), "escalation_finding".to_owned()),
        (KIND_SYNTHETIC_RNG, "kind_synthetic_rng".to_owned()),
        (KIND_GRIM_IMPOSSIBLE, "kind_grim_impossible".to_owned()),
        (KIND_DUPLICATE_SERIES, "kind_duplicate_series".to_owned()),
        (RULE_REQUEST_SCAN, "paper_request_scan".to_owned()),
        (RULE_FLAG_RNG, "paper_flag_rng".to_owned()),
        (RULE_FLAG_GRIM, "paper_flag_grim".to_owned()),
        (RULE_FLAG_DUPLICATE, "paper_flag_duplicate".to_owned()),
        (RULE_ESCALATE_FINDING, "paper_escalate_finding".to_owned()),
    ])
}

/// All five positive Avalanche paper-review rules parsed with their canonical
/// attribute/kind bindings, plus the environment reading selecting them.
pub fn program() -> Result<Fragment> {
    let bindings = [
        ("data_deposit", pr::data_deposit.id()),
        ("observed_series", pr::observed_series.id()),
        ("rng_strong_match", pr::rng_strong_match.id()),
        ("grim_impossible", pr::grim_impossible.id()),
        ("duplicate_of", pr::duplicate_of.id()),
        ("scan_request_for", pr::scan_request_for.id()),
        ("scan_request_paper", pr::scan_request_paper.id()),
        ("finding_for", pr::finding_for.id()),
        ("finding_evidence", pr::finding_evidence.id()),
        ("finding_kind", pr::finding_kind.id()),
        ("review_escalation_for", pr::review_escalation_for.id()),
        ("escalation_finding", pr::escalation_finding.id()),
        ("kind_duplicate_series", KIND_DUPLICATE_SERIES),
    ];
    let header: String = bindings
        .iter()
        .map(|(name, id)| format!("alias {name} = id\"{id:x}\";\n"))
        .collect();
    let source = format!("{header}{PAPER_REVIEW_RULES_TEXT}");
    let mut fragment = text::parse(source.into_bytes().into())
        .context("parse src/paper_review/paper_review.rules")?;
    fragment += entity! { _ @
        environment::reading_of: ENVIRONMENT_ANCHOR,
        environment::selects*: [
            RULE_REQUEST_SCAN,
            RULE_FLAG_RNG,
            RULE_FLAG_GRIM,
            RULE_FLAG_DUPLICATE,
            RULE_ESCALATE_FINDING,
        ],
    };
    Ok(fragment)
}

/// Run static FKMP weak-acyclicity analysis on the built-in paper-review rules.
pub fn analyze() -> Result<(ProgramAnalysis, BTreeMap<Id, String>)> {
    let fragment = program()?;
    let facts = fragment.into_facts();
    let mut lbls = labels();
    let analysis = analyze_collection_facts(&facts, &mut lbls)?;
    Ok((analysis, lbls))
}

/// One optional GRIM mean check input (`label`, `reported_mean`, `sample_size`,
/// `decimals`, `items_per_score`).
#[derive(Clone, Debug, PartialEq)]
pub struct GrimInput {
    pub label: String,
    pub reported_mean: f64,
    pub sample_size: u64,
    pub decimals: u32,
    pub items_per_score: u64,
}

/// Structured summary of one tabular + GRIM scan pass.
#[derive(Clone, Debug)]
pub struct ScanReport {
    pub paper: Id,
    pub deposit: Id,
    pub columns_scanned: usize,
    pub rng_matches: Vec<(String, Id, rng::RngMatch)>,
    pub grim_checks: Vec<(Id, stats::GrimCheck)>,
    pub duplicates: Vec<(String, Id, String, Id, stats::DuplicatePair)>,
}

/// Avalanche-derived conclusions read back from a settled `TribleSet`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DerivedOutcomes {
    /// `scan_request -> (deposit, paper)`
    pub scan_requests: BTreeMap<Id, (Id, Id)>,
    /// `finding -> (paper, evidence, kind)`
    pub findings: BTreeMap<Id, (Id, Id, Id)>,
    /// `escalation -> (paper, findings)`
    pub escalations: BTreeMap<Id, (Id, BTreeSet<Id>)>,
}

/// Read Avalanche-derived paper-review outcomes from `facts`.
pub fn query_outcomes<P: TriblePattern>(facts: &P) -> DerivedOutcomes {
    let mut out = DerivedOutcomes::default();
    for (req, dep, paper) in find!(
        (req: Id, dep: Id, paper: Id),
        pattern!(facts, [{ ?req @ pr::scan_request_for: ?dep, pr::scan_request_paper: ?paper }])
    ) {
        out.scan_requests.insert(req, (dep, paper));
    }
    for (finding, paper, ev, kind) in find!(
        (finding: Id, paper: Id, ev: Id, kind: Id),
        pattern!(facts, [{ ?finding @
            pr::finding_for: ?paper,
            pr::finding_evidence: ?ev,
            pr::finding_kind: ?kind,
        }])
    ) {
        out.findings.insert(finding, (paper, ev, kind));
    }
    for (esc, paper, finding) in find!(
        (esc: Id, paper: Id, finding: Id),
        pattern!(facts, [{ ?esc @
            pr::review_escalation_for: ?paper,
            pr::escalation_finding: ?finding,
        }])
    ) {
        out.escalations
            .entry(esc)
            .or_insert_with(|| (paper, BTreeSet::new()))
            .1
            .insert(finding);
    }
    out
}

/// Emit TribleSpace observation facts for an ingested paper + tabular CSV/TSV
/// deposit and optional GRIM checks, writing string blobs into `blobs`.
#[allow(clippy::too_many_arguments)]
pub fn scan_deposit_into_fragment<B>(
    blobs: &mut B,
    paper_id: Option<Id>,
    deposit_id: Option<Id>,
    doi: Option<&str>,
    title: Option<&str>,
    csv_text: Option<&str>,
    grim_inputs: &[GrimInput],
    config: &rng::ScanConfig,
) -> Result<(Fragment, ScanReport)>
where
    B: BlobStorePut,
    B::PutError: std::error::Error + Send + Sync + 'static,
{
    let mut fragment = Fragment::empty();

    let doi_h = match doi {
        Some(s) if !s.trim().is_empty() => Some(
            blobs
                .put::<blobencodings::UTF8String, _>(s.trim().to_owned())
                .context("store paper doi")?,
        ),
        _ => None,
    };
    let title_h = match title {
        Some(s) if !s.trim().is_empty() => Some(
            blobs
                .put::<blobencodings::UTF8String, _>(s.trim().to_owned())
                .context("store paper title")?,
        ),
        _ => None,
    };

    let deposit = match deposit_id {
        Some(id) => id,
        None => {
            let content_h = blobs
                .put::<blobencodings::UTF8String, _>(
                    csv_text.unwrap_or("grim-only-deposit").to_owned(),
                )
                .context("store deposit content")?;
            let dep_frag = entity! { _ @ metadata::name: content_h };
            let id = dep_frag.root().expect("deposit entity");
            fragment += dep_frag;
            id
        }
    };
    let paper_frag = match paper_id {
        Some(id) => entity! { ExclusiveId::force_ref(&id) @
            pr::data_deposit: deposit,
            pr::doi?: doi_h,
            pr::title?: title_h,
        },
        None => entity! { _ @
            pr::data_deposit: deposit,
            pr::doi?: doi_h,
            pr::title?: title_h,
        },
    };
    let paper = paper_frag.root().expect("paper entity");
    fragment += paper_frag;

    let mut rng_matches = Vec::new();
    let mut duplicates = Vec::new();
    let mut columns_scanned = 0usize;

    if let Some(text) = csv_text {
        let cols = csv::extract_numeric_columns(text);
        columns_scanned = cols.len();
        let mut col_ids = Vec::with_capacity(cols.len());

        for col in &cols {
            let col_name_h = blobs
                .put::<blobencodings::UTF8String, _>(col.name.clone())
                .context("store column name")?;
            let series_frag = entity! { _ @
                pr::data_deposit: deposit,
                pr::column_name: col_name_h,
            };
            let series_id = series_frag.root().expect("series entity");
            fragment += series_frag;
            fragment += entity! { ExclusiveId::force_ref(&paper) @
                pr::observed_series: series_id,
            };
            col_ids.push(series_id);

            if let Some(m) = rng::scan_series(&col.values, col.decimals, config) {
                let gen_h = blobs
                    .put::<blobencodings::UTF8String, _>(m.generator.as_str().to_owned())
                    .context("store generator name")?;
                fragment += entity! { ExclusiveId::force_ref(&series_id) @
                    pr::rng_match_generator: gen_h,
                    pr::rng_match_seed: m.seed as u64,
                    pr::rng_match_offset: m.offset as u64,
                    pr::rng_match_len: m.len as u64,
                    pr::rng_match_scale: m.scale,
                    pr::rng_match_shift: m.shift,
                    pr::rng_match_max_abs_err: m.max_abs_err,
                    pr::rng_match_neg_log10_p: m.neg_log10_p,
                    pr::rng_strong_match: KIND_SYNTHETIC_RNG,
                };
                rng_matches.push((col.name.clone(), series_id, m));
            }
        }

        let slices: Vec<&[f64]> = cols.iter().map(|c| c.values.as_slice()).collect();
        for dup in stats::find_duplicate_series(&slices, 6) {
            let id_a = col_ids[dup.col_a];
            let id_b = col_ids[dup.col_b];
            fragment += entity! { ExclusiveId::force_ref(&id_b) @
                pr::duplicate_of: id_a,
            };
            duplicates.push((
                cols[dup.col_a].name.clone(),
                id_a,
                cols[dup.col_b].name.clone(),
                id_b,
                dup,
            ));
        }
    }

    let mut grim_checks = Vec::new();
    for g in grim_inputs {
        let res = stats::check_grim(
            g.label.clone(),
            g.reported_mean,
            g.sample_size,
            g.decimals,
            g.items_per_score,
        );
        let label_h = blobs
            .put::<blobencodings::UTF8String, _>(res.label.clone())
            .context("store grim label")?;
        let check_frag = entity! { _ @
            pr::data_deposit: deposit,
            pr::column_name: label_h,
            pr::grim_reported_mean: res.reported_mean,
            pr::grim_sample_size: res.sample_size,
            pr::grim_decimals: res.decimals as u64,
        };
        let check_id = check_frag.root().expect("grim check entity");
        fragment += check_frag;
        fragment += entity! { ExclusiveId::force_ref(&paper) @
            pr::observed_series: check_id,
        };
        if !res.feasible {
            fragment += entity! { ExclusiveId::force_ref(&check_id) @
                pr::grim_impossible: KIND_GRIM_IMPOSSIBLE,
            };
        }
        grim_checks.push((check_id, res));
    }

    let report = ScanReport {
        paper,
        deposit,
        columns_scanned,
        rng_matches,
        grim_checks,
        duplicates,
    };
    Ok((fragment, report))
}

/// Run the built-in Avalanche paper-review rules in memory over `observations`
/// until quiescence and return `(all_facts, outcomes)`.
pub fn evaluate_in_memory(observations: &TribleSet) -> Result<(TribleSet, DerivedOutcomes)> {
    let mut env = Environment::new();
    env.extend(&program()?.into_facts());
    env.extend(observations);
    env.select([
        RULE_REQUEST_SCAN,
        RULE_FLAG_RNG,
        RULE_FLAG_GRIM,
        RULE_FLAG_DUPLICATE,
        RULE_ESCALATE_FINDING,
    ]);
    for _ in 0..32 {
        let step = env
            .advance(256)
            .map_err(|e| anyhow::anyhow!("paper-review rules advance failed: {e:?}"))?;
        if step.firings.is_empty() {
            break;
        }
    }
    let facts = env.facts().clone();
    let outcomes = query_outcomes(&facts);
    Ok((facts, outcomes))
}

/// Format a crisp human-readable report combining detector observations and
/// Avalanche-derived conclusions.
pub fn render_report(report: &ScanReport, outcomes: &DerivedOutcomes) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "paper: {:x}", report.paper);
    let _ = writeln!(out, "deposit: {:x}", report.deposit);
    let _ = writeln!(
        out,
        "scanned: {} numeric column(s), {} GRIM check(s)",
        report.columns_scanned,
        report.grim_checks.len()
    );
    let _ = writeln!(
        out,
        "avalanche conclusions: {} scan request(s), {} finding(s), {} escalation(s)",
        outcomes.scan_requests.len(),
        outcomes.findings.len(),
        outcomes.escalations.len()
    );

    if !report.rng_matches.is_empty() {
        let _ = writeln!(out, "\n[PRNG-seed matches]");
        for (col, id, m) in &report.rng_matches {
            let _ = writeln!(
                out,
                "  - column {col:?} (series {:x}): {} seed={} offset={} len={} (y ≈ {:.6} + {:.6}*z, max_err={:.3e}, -log10(p)≈{:.1})",
                id,
                m.generator.as_str(),
                m.seed,
                m.offset,
                m.len,
                m.shift,
                m.scale,
                m.max_abs_err,
                m.neg_log10_p
            );
        }
    }

    let failed_grim: Vec<_> = report
        .grim_checks
        .iter()
        .filter(|(_, g)| !g.feasible)
        .collect();
    if !failed_grim.is_empty() {
        let _ = writeln!(out, "\n[GRIM inconsistencies]");
        for (id, g) in failed_grim {
            let _ = writeln!(
                out,
                "  - {:?} (check {:x}): mean {:.*} impossible for N={} (items={}); nearest feasible {:.*}",
                g.label,
                id,
                g.decimals as usize,
                g.reported_mean,
                g.sample_size,
                g.items_per_score,
                g.decimals as usize,
                g.nearest_feasible_mean
            );
        }
    }

    if !report.duplicates.is_empty() {
        let _ = writeln!(out, "\n[Duplicate / affine-cloned series]");
        for (name_a, id_a, name_b, id_b, d) in &report.duplicates {
            let kind = if d.exact {
                "exact copy"
            } else {
                "affine clone"
            };
            let _ = writeln!(
                out,
                "  - {name_b:?} ({:x}) is {kind} of {name_a:?} ({:x}) (y_b ≈ {:.6} + {:.6}*y_a)",
                id_b, id_a, d.shift, d.scale
            );
        }
    }

    if outcomes.findings.is_empty() {
        let _ = writeln!(out, "\nno integrity findings triggered.");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use triblespace::core::collection::{CollectionSnapshotExt, CollectionStoreExt};
    use triblespace::core::reactive::analysis::TerminationVerdict;
    use triblespace::core::reactive::driver::{Bounds, CollectionDriver};
    use triblespace::core::repo::pile::Pile;
    use triblespace::core::repo::SnapshotSource;

    #[test]
    fn paper_review_rules_certify_weakly_acyclic() {
        let (analysis, _) = analyze().expect("analyze paper_review.rules");
        assert_eq!(analysis.rules.len(), 5);
        match analysis.termination {
            TerminationVerdict::WeaklyAcyclic {
                max_construct_rank,
                cyclic_copy_sccs,
            } => {
                // Rank 1: every constructed entity (scan_request, finding, escalation)
                // derives its core from input/copied positions only (escalation's core
                // keys on the copied paper id, with finding emitted outside core).
                assert_eq!(max_construct_rank, 1, "unexpected rank: {analysis:?}");
                assert_eq!(cyclic_copy_sccs, 0, "unexpected copy cycles: {analysis:?}");
            }
            other => panic!("expected WeaklyAcyclic, got {other:?}"),
        }
    }

    #[test]
    fn detects_blacklight_plos_one_vo2_numpy_seed_42() {
        // Exact formula from Blacklight (Dec 10 2026), PLOS One doi:10.1371/journal.pone.0344573:
        // VO2 = 3.58 + 0.25 * np.random.randn(15) with seed 42, rounded to 4 decimals.
        let z = rng::GeneratorKind::NumpyMt19937Randn.generate(42, 15);
        let vo2: Vec<f64> = z
            .iter()
            .map(|&v| ((3.58 + 0.25 * v) * 1e4).round() / 1e4)
            .collect();
        let m = rng::scan_series(&vo2, 4, &rng::ScanConfig::default())
            .expect("should detect NumPy seed 42 VO2 series");
        assert_eq!(m.generator, rng::GeneratorKind::NumpyMt19937Randn);
        assert_eq!(m.seed, 42);
        assert_eq!(m.offset, 0);
        assert_eq!(m.len, 15);
        assert!((m.shift - 3.58).abs() < 1e-3, "shift={}", m.shift);
        assert!((m.scale - 0.25).abs() < 1e-3, "scale={}", m.scale);
        assert!(m.neg_log10_p > 20.0, "neg_log10_p={}", m.neg_log10_p);
    }

    #[test]
    fn detects_shifted_rounded_subsequence_and_python_and_pcg64() {
        // Shifted NumPy MT19937 randn at offset 250, scaled by 30, rounded to 4 decimals.
        let z = rng::GeneratorKind::NumpyMt19937Randn.generate(0, 300);
        let shifted: Vec<f64> = z[250..280]
            .iter()
            .map(|&v| ((30.0 * v) * 1e4).round() / 1e4)
            .collect();
        let m = rng::scan_series(&shifted, 4, &rng::ScanConfig::default())
            .expect("should detect shifted subsequence at offset 250");
        assert_eq!(m.generator, rng::GeneratorKind::NumpyMt19937Randn);
        assert_eq!(m.seed, 0);
        assert_eq!(m.offset, 250);

        // Python random.Random(123).gauss
        let py = rng::GeneratorKind::PythonMt19937Gauss.generate(123, 20);
        let py_rounded: Vec<f64> = py
            .iter()
            .map(|&v| ((10.0 + 2.0 * v) * 1e5).round() / 1e5)
            .collect();
        let mp = rng::scan_series(&py_rounded, 5, &rng::ScanConfig::default())
            .expect("should detect Python random.Random(123).gauss");
        assert_eq!(mp.generator, rng::GeneratorKind::PythonMt19937Gauss);
        assert_eq!(mp.seed, 123);
        assert_eq!(mp.offset, 0);

        // NumPy PCG64 default_rng(42).random()
        let pcg = rng::GeneratorKind::NumpyPcg64Random.generate(42, 16);
        let pcg_rounded: Vec<f64> = pcg
            .iter()
            .map(|&v| ((5.0 * v) * 1e6).round() / 1e6)
            .collect();
        let mpcg = rng::scan_series(&pcg_rounded, 6, &rng::ScanConfig::default())
            .expect("should detect NumPy PCG64 default_rng(42)");
        assert_eq!(mpcg.generator, rng::GeneratorKind::NumpyPcg64Random);
        assert_eq!(mpcg.seed, 42);
        assert_eq!(mpcg.offset, 0);

        // Non-synthetic curve must not trigger a false positive.
        let benign: Vec<f64> = (0..20)
            .map(|i| {
                let x = i as f64;
                ((12.4 + 0.31 * x + (x * 1.7).sin() * 0.42) * 1e4).round() / 1e4
            })
            .collect();
        assert!(
            rng::scan_series(&benign, 4, &rng::ScanConfig::default()).is_none(),
            "benign deterministic signal should not match PRNG"
        );
    }

    #[test]
    fn grim_and_duplicate_checks_work_accurately() {
        // N=12, 2 decimals: 41/12 = 3.4167 -> 3.42, 42/12 = 3.50 -> 3.45 is impossible!
        let bad = stats::check_grim("Likert A", 3.45, 12, 2, 1);
        assert!(!bad.feasible);
        let good = stats::check_grim("Likert B", 3.42, 12, 2, 1);
        assert!(good.feasible);
        // Boundary tie 3.50 with N=2 (7/2 = 3.5) is feasible.
        assert!(stats::check_grim("Tie", 3.50, 2, 2, 1).feasible);

        let a = [1.2, 2.5, 1.8, 3.1, 2.9, 4.4, 2.1, 3.8];
        let b: Vec<f64> = a.iter().map(|x| 2.0 * x + 5.0).collect();
        let c = [9.1, 8.2, 7.5, 8.9, 6.4, 7.1, 9.8, 5.2];
        let dups = stats::find_duplicate_series(&[&a, &b, &c], 6);
        assert_eq!(dups.len(), 1);
        assert_eq!((dups[0].col_a, dups[0].col_b), (0, 1));
        assert!(!dups[0].exact);
        assert!((dups[0].scale - 2.0).abs() < 1e-6);
        assert!((dups[0].shift - 5.0).abs() < 1e-6);
    }

    #[test]
    fn end_to_end_collection_driver_derives_scan_findings_and_escalation() {
        let dir = tempfile::tempdir().unwrap();
        let pile_path = dir.path().join("paper-review.pile");
        std::fs::File::create(&pile_path).unwrap();
        let signer = SigningKey::from_bytes(&[0x5A; 32]);
        let mut pile = Pile::open(&pile_path).unwrap();
        let policy = crate::collection_names::private_policy(signer.verifying_key());
        let rules_col = pile.collection("rules", policy).unwrap();

        // 1. Install paper-review Avalanche rules into the workspace rules collection.
        pile.commit(rules_col, &signer, program().unwrap()).unwrap();

        // 2. Build a synthetic CSV deposit containing:
        //    - athlete_id (trivial index 1..15, ignored),
        //    - vo2_group_a (Blacklight PLOS One NumPy seed 42),
        //    - vo2_group_b (affine clone 1.5*vo2_group_a + 0.2 of group A),
        //    - clean_control (non-synthetic measurement).
        let z = rng::GeneratorKind::NumpyMt19937Randn.generate(42, 15);
        let mut csv = String::from("athlete_id,vo2_group_a,vo2_group_b,clean_control\n");
        for (i, &zv) in z.iter().enumerate() {
            let a = ((3.58 + 0.25 * zv) * 1e6).round() / 1e6;
            let b = ((1.5 * a + 0.2) * 1e6).round() / 1e6;
            let c = ((14.0 + 0.4 * (i as f64) + ((i as f64) * 1.3).cos()) * 1e4).round() / 1e4;
            let _ = writeln!(csv, "{},{a:.6},{b:.6},{c:.4}", i + 1);
        }

        let grim = vec![GrimInput {
            label: "Table 1 mean".to_owned(),
            reported_mean: 3.45,
            sample_size: 12,
            decimals: 2,
            items_per_score: 1,
        }];
        let (obs_frag, report) = scan_deposit_into_fragment(
            &mut pile,
            None,
            None,
            Some("10.1371/journal.pone.0344573"),
            Some("Synthetic VO2 test paper"),
            Some(&csv),
            &grim,
            &rng::ScanConfig::default(),
        )
        .unwrap();
        assert_eq!(report.columns_scanned, 3);
        assert_eq!(report.rng_matches.len(), 2); // both group_a and its affine clone group_b match seed 42!
        assert_eq!(report.duplicates.len(), 1);
        assert!(!report.grim_checks[0].1.feasible);

        pile.commit(rules_col, &signer, obs_frag).unwrap();
        pile.flush().unwrap();

        // 3. Drive the real CollectionDriver to quiescence (same driver erlkonig-core uses!).
        let mut driver = CollectionDriver::new(
            rules_col,
            ENVIRONMENT_ANCHOR,
            signer.clone(),
            Bounds {
                firings: 128,
                chunk: 32,
                time: std::time::Duration::from_secs(5),
            },
        );
        let settled = crate::rules::settle(&mut driver, &mut pile, 8).unwrap();
        assert!(settled.settled, "driver did not settle: {settled:?}");
        assert!(settled.commits > 0, "expected Avalanche commits");

        // 4. Read back derived scan request, findings, and escalation from the pile.
        let snap = pile.snapshot().unwrap();
        let facts: TribleSet = snap.collection(rules_col).unwrap().view().unwrap();
        let outcomes = query_outcomes(&facts);
        assert_eq!(outcomes.scan_requests.len(), 1);
        let kinds: BTreeSet<Id> = outcomes.findings.values().map(|&(_, _, k)| k).collect();
        assert!(kinds.contains(&KIND_SYNTHETIC_RNG), "missing RNG finding");
        assert!(
            kinds.contains(&KIND_GRIM_IMPOSSIBLE),
            "missing GRIM finding"
        );
        assert!(
            kinds.contains(&KIND_DUPLICATE_SERIES),
            "missing duplicate finding"
        );
        assert_eq!(outcomes.escalations.len(), 1);
        let (esc_paper, esc_findings) = outcomes.escalations.values().next().unwrap();
        assert_eq!(*esc_paper, report.paper);
        assert_eq!(esc_findings.len(), outcomes.findings.len());

        let text = render_report(&report, &outcomes);
        assert!(text.contains("numpy_mt19937_randn seed=42"));
        assert!(text.contains("GRIM inconsistencies"));
        assert!(text.contains("Duplicate / affine-cloned series"));
        pile.close().unwrap();
    }
}
