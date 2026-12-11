//! Statistical & data-integrity checks complementary to PRNG-seed detection:
//! - GRIM (Granularity-Related Inconsistency of Means, Brown & Heathers 2017):
//!   checks whether a reported mean of integer measurements with sample size `N`
//!   is arithmetically possible at `decimals` decimal places.
//! - Duplicate & affine-cloned series detection across reported columns.

use std::collections::BTreeMap;

/// Result of a GRIM feasibility check on one reported mean.
#[derive(Clone, Debug, PartialEq)]
pub struct GrimCheck {
    pub label: String,
    pub reported_mean: f64,
    pub sample_size: u64,
    pub decimals: u32,
    pub items_per_score: u64,
    pub feasible: bool,
    pub nearest_feasible_mean: f64,
}

fn round_half_up(x: f64, factor: f64) -> f64 {
    let scaled = x * factor;
    if scaled >= 0.0 {
        (scaled + 0.5 + 1e-12).floor() / factor
    } else {
        (scaled - 0.5 - 1e-12).ceil() / factor
    }
}

fn round_half_even(x: f64, factor: f64) -> f64 {
    (x * factor).round_ties_even() / factor
}

/// Evaluate GRIM feasibility for `reported_mean` over `sample_size` integer
/// observations (each possibly an average of `items_per_score >= 1` integer items),
/// rounded to `decimals` decimal places.
///
/// Accepts both half-up and half-even rounding so `.xx5` boundary ties never
/// trigger false positives.
pub fn check_grim(
    label: impl Into<String>,
    reported_mean: f64,
    sample_size: u64,
    decimals: u32,
    items_per_score: u64,
) -> GrimCheck {
    let denom = sample_size.saturating_mul(items_per_score.max(1));
    let factor = 10f64.powi(decimals as i32);
    let target = (reported_mean * factor).round() / factor;
    if denom == 0 || !reported_mean.is_finite() {
        return GrimCheck {
            label: label.into(),
            reported_mean,
            sample_size,
            decimals,
            items_per_score: items_per_score.max(1),
            feasible: true,
            nearest_feasible_mean: reported_mean,
        };
    }

    // If granularity step 1/denom <= 10^-decimals, every rounded decimal is feasible.
    let approx_sum = (target * denom as f64).round() as i64;
    let mut feasible = false;
    let mut nearest = target;
    let mut best_dist = f64::INFINITY;
    let eps = 0.5e-12 / factor + 1e-12;

    for cand_sum in (approx_sum - 2)..=(approx_sum + 2) {
        let exact = (cand_sum as f64) / (denom as f64);
        let r_up = round_half_up(exact, factor);
        let r_even = round_half_even(exact, factor);
        if (r_up - target).abs() <= eps || (r_even - target).abs() <= eps {
            feasible = true;
            nearest = target;
            break;
        }
        for r in [r_up, r_even] {
            let d = (r - target).abs();
            if d < best_dist {
                best_dist = d;
                nearest = r;
            }
        }
    }

    GrimCheck {
        label: label.into(),
        reported_mean,
        sample_size,
        decimals,
        items_per_score: items_per_score.max(1),
        feasible,
        nearest_feasible_mean: nearest,
    }
}

/// Pair of distinct columns sharing identical or affine-transformed numeric series.
#[derive(Clone, Debug, PartialEq)]
pub struct DuplicatePair {
    pub col_a: usize,
    pub col_b: usize,
    pub exact: bool,
    pub scale: f64,
    pub shift: f64,
}

/// Detect exact or affine-cloned (`y_b ≈ shift + scale * y_a`) numeric series
/// among columns of length `>= min_len`. Constant columns are ignored.
pub fn find_duplicate_series(series: &[&[f64]], min_len: usize) -> Vec<DuplicatePair> {
    // Group non-constant columns by length, then compare standardized fingerprints.
    let mut by_len: BTreeMap<usize, Vec<(usize, Vec<f64>, f64, f64)>> = BTreeMap::new();
    for (idx, vals) in series.iter().enumerate() {
        if vals.len() < min_len || vals.iter().any(|v| !v.is_finite()) {
            continue;
        }
        let n = vals.len() as f64;
        let mean = vals.iter().sum::<f64>() / n;
        let var = vals.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / n;
        let std = var.sqrt();
        if std <= 1e-12 {
            continue;
        }
        let mut normed: Vec<f64> = vals.iter().map(|v| (v - mean) / std).collect();
        // Canonical sign so negated clones match too.
        if let Some(&first_nz) = normed.iter().find(|&&v| v.abs() > 1e-6) {
            if first_nz < 0.0 {
                for v in &mut normed {
                    *v = -*v;
                }
            }
        }
        by_len
            .entry(vals.len())
            .or_default()
            .push((idx, normed, mean, std));
    }

    let mut pairs = Vec::new();
    for group in by_len.values() {
        for i in 0..group.len() {
            for j in (i + 1)..group.len() {
                let (idx_a, ref na, mean_a, std_a) = group[i];
                let (idx_b, ref nb, mean_b, std_b) = group[j];
                let max_norm_diff = na
                    .iter()
                    .zip(nb.iter())
                    .map(|(a, b)| (a - b).abs())
                    .fold(0.0_f64, f64::max);
                if max_norm_diff <= 1e-5 {
                    let exact = series[idx_a]
                        .iter()
                        .zip(series[idx_b].iter())
                        .all(|(a, b)| (a - b).abs() <= 1e-9);
                    let raw_cov: f64 = series[idx_a]
                        .iter()
                        .zip(series[idx_b].iter())
                        .map(|(a, b)| (a - mean_a) * (b - mean_b))
                        .sum();
                    let sign = if raw_cov < 0.0 { -1.0 } else { 1.0 };
                    let scale = sign * (std_b / std_a);
                    let shift = mean_b - scale * mean_a;
                    pairs.push(DuplicatePair {
                        col_a: idx_a,
                        col_b: idx_b,
                        exact,
                        scale,
                        shift,
                    });
                }
            }
        }
    }
    pairs
}
