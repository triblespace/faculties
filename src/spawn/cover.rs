//! Best-effort cover sizing: `--cover PERCENT` of the worker's context window.
//!
//! The percent is a wish for the whole cover (memories, beliefs and goals),
//! never an allocation contract. Goals always render whole and
//! the brief is never cut, so a cover may come out larger than its target.
//! The one real limit is the window `W`, and every figure set against it here
//! is an estimate: no local tokenizer exists for the hosted providers, so
//! characters are converted at a calibrated characters-per-token ratio.
//!
//! This module is the pure part: where `W` comes from, the ratio, the
//! arithmetic, and reading what a provider reported after a run. The launch
//! that renders and records it is in [`super::operations`].

use std::path::Path;

/// The journal's characters in a launch without `--cover`, and in one with
/// `--cover` that found no window: the former 200k wake plus 40k tail, spent on
/// one tinted render. Knowledge readings have their own allowance beside it.
pub const PLAIN_MEMORY_CHARS: usize = 240_000;

/// The smallest memory budget the target split gives, however little of
/// the target the fixed sections leave: 40k characters, the size of the
/// former task tail, a coarse recollection of the whole life, about 15k
/// tokens at the claude ratio. Going over the target for it is normal, not
/// a failure. It is not a floor on the cover: when the whole prompt is
/// estimated above the headroom line, the re-render may give memory less,
/// down to nothing. A starting value, not settled policy.
pub const MIN_MEMORY_CHARS: usize = 40_000;

/// The fraction of the context the launch leaves for the work: when the
/// whole prompt is estimated above `E × (1 − HEADROOM)`, `E` being where the
/// context ends ([`end_tokens`]), the memory part is rendered once more with
/// a budget aimed at that line. A starting value, not settled policy; each
/// run records the value it used.
pub const HEADROOM: f64 = 0.25;

/// The context window spawn itself configures for a mistral run
/// (`max_context_length` in the per-run vibe configuration).
pub const MISTRAL_CONTEXT_TOKENS: u64 = 1_048_576;

/// A ratio for a model with no calibration: below every measured value, so
/// a cover sized with it errs small.
pub const DEFAULT_CHARS_PER_TOKEN: f64 = 2.0;

/// An estimate of claude's fixed overhead (system prompt, tool schemas):
/// the largest first-call `cache_read_input_tokens` over 138 spawn runs of
/// claude-opus-5-5 on CLI 2.1.312, 16 to 20 Nov 2026 (11,266 to 13,059).
/// Those counts bound what the first call read from cache; they do not say
/// what it was, so taking them for the harness alone is an assumption.
pub const CLAUDE_OVERHEAD_TOKENS: u64 = 13_100;

/// An estimate of codex's fixed overhead: over 33 Codex contexts whose first
/// call saw only the first input (CLI 0.169 to 0.177.3, 12 to 15 Dec 2026),
/// the first call's input tokens less that input at the Codex ratio, 11,577
/// to 16,285. Builds differ (about 11.7k on one host, 14.3k to 16.3k on two
/// others), so the largest is taken.
pub const CODEX_OVERHEAD_TOKENS: u64 = 16_300;

/// An estimate of agy's fixed overhead, the same way: 243 agy contexts whose
/// first planner call saw only the first input, 16,290 at the median and
/// 16,809 at most. First calls that also carried a message delivered by hook
/// (up to 27,534) are news, not harness, and are left out.
pub const AGY_OVERHEAD_TOKENS: u64 = 16_900;

/// Harness overhead assumed for a provider with no measurement.
pub const DEFAULT_OVERHEAD_TOKENS: u64 = 16_000;

/// A characters-per-token estimate and what it rests on.
#[derive(Clone, Debug, PartialEq)]
pub struct Calibration {
    pub chars_per_token: f64,
    /// Measured runs behind it; `None` for a stated default.
    pub n: Option<u64>,
    pub basis: String,
}

/// The ratio for a provider and model. The low tail is used so an estimate
/// errs toward more tokens. Measured:
///
/// - claude-opus-5-5: the p5 of prompt characters over first-call uncached
///   input tokens across 138 spawn runs (median 2.709, p95 2.742).
/// - codex: in the measured Codex contexts the wake came through tool calls,
///   so the first call did not see it. Each complete read of a wake part is
///   paired with the next model call, and its characters set against the
///   growth in input tokens, cached included, read wrappers and all. Over 12
///   contexts with at least half their parts read so, the p5 is 4.061
///   (median 4.114; five read whole, 4.094 to 4.116). They ran gpt-6.3-astra
///   and gpt-6.2-sol, codex's own default where the declaration named none,
///   so no model gets the ratio too.
/// - agy: the same pairing with planner calls (input plus cache-read tokens),
///   over 406 wakes read whole by gemini-4-neon-high, agy's default: p5 3.146,
///   median 3.299.
///
/// Anything else gets [`DEFAULT_CHARS_PER_TOKEN`].
pub fn calibration(provider: &str, model: Option<&str>) -> Calibration {
    match (provider, model) {
        ("claude", Some("claude-opus-5-5")) => Calibration {
            chars_per_token: 2.423,
            n: Some(138),
            basis: "estimate: p5 of 138 claude-opus-5-5 spawn runs, 16-20 Nov 2026 (median 2.709)"
                .to_owned(),
        },
        ("codex", None | Some("gpt-6.3-astra") | Some("gpt-6.2-sol")) => Calibration {
            chars_per_token: 4.061,
            n: Some(12),
            basis: "estimate: p5 of 12 codex contexts' wake reads, gpt-6.3-astra and gpt-6.2-sol \
                    (codex's default when none is named), 12-15 Dec 2026 (median 4.114)"
                .to_owned(),
        },
        ("agy", None | Some("gemini-4-neon-high")) => Calibration {
            chars_per_token: 3.146,
            n: Some(406),
            basis: "estimate: p5 of 406 agy wakes read whole by gemini-4-neon-high \
                    (agy's default), 26 Nov-15 Dec 2026 (median 3.299)"
                .to_owned(),
        },
        _ => Calibration {
            chars_per_token: DEFAULT_CHARS_PER_TOKEN,
            n: None,
            basis: format!(
                "no calibration for {provider} {}; conservative default {DEFAULT_CHARS_PER_TOKEN}",
                model.unwrap_or("(no model named)")
            ),
        },
    }
}

/// The harness overhead in tokens the estimate adds for a provider, and
/// what that figure rests on.
pub fn overhead(provider: &str) -> (u64, &'static str) {
    match provider {
        "claude" => (
            CLAUDE_OVERHEAD_TOKENS,
            "estimated from first-call cache reads",
        ),
        "codex" => (
            CODEX_OVERHEAD_TOKENS,
            "estimated from first calls less their first input",
        ),
        "agy" => (
            AGY_OVERHEAD_TOKENS,
            "estimated from first calls less their first input",
        ),
        _ => (DEFAULT_OVERHEAD_TOKENS, "assumed, not measured"),
    }
}

/// A context window in tokens and where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Window {
    pub tokens: u64,
    pub source: String,
}

/// One catalog entry's window, as codex will report it: the raw window, the
/// host's `requested` one up to the entry's `max_context_window` (codex
/// clamps a larger request there) or else its `context_window`, times its
/// `effective_context_window_percent`. Returns the effective window, the raw
/// one and the percent, or `None` when the entry names no window.
fn catalog_entry_window(
    entry: &serde_json::Value,
    requested: Option<u64>,
) -> Option<(u64, u64, u64)> {
    let default = entry["context_window"]
        .as_u64()
        .filter(|window| *window > 0)?;
    let raw = match requested {
        Some(requested) => {
            let max = entry["max_context_window"]
                .as_u64()
                .filter(|max| *max > 0)
                .unwrap_or(default);
            requested.min(max)
        }
        None => default,
    };
    let percent = entry["effective_context_window_percent"]
        .as_u64()
        .filter(|percent| (1..=100).contains(percent))
        .unwrap_or(100);
    Some((raw * percent / 100, raw, percent))
}

/// How a window source names a host's request, if any.
fn asked(requested: Option<u64>) -> String {
    requested
        .map(|tokens| format!(", {tokens} asked for (SPAWN_CODEX_CONTEXT_WINDOW)"))
        .unwrap_or_default()
}

/// codex's own model catalog (`models_cache.json`): the model's window as
/// codex will report it ([`catalog_entry_window`]), with the host's
/// `requested` raw window when it asks for one. `Err` says why the catalog
/// gives none.
pub fn codex_catalog_window(
    path: &Path,
    model: &str,
    requested: Option<u64>,
) -> Result<Window, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("codex model catalog {}: {error}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("codex model catalog {}: {error}", path.display()))?;
    let entry = value["models"]
        .as_array()
        .and_then(|models| models.iter().find(|entry| entry["slug"] == model))
        .ok_or_else(|| format!("codex model catalog {} has no {model}", path.display()))?;
    let (tokens, window, percent) = catalog_entry_window(entry, requested)
        .ok_or_else(|| format!("codex model catalog names no context_window for {model}"))?;
    Ok(Window {
        tokens,
        source: format!(
            "codex model catalog {} ({model}: {window} x {percent}%{}, fetched {})",
            path.display(),
            asked(requested),
            value["fetched_at"].as_str().unwrap_or("at an unknown time")
        ),
    })
}

/// The window a codex run that names no model is sized for. codex's catalog
/// names no default, and the model codex chose without one has differed
/// between runs (gpt-6.3-astra, once gpt-6.2-sol), so the smallest effective
/// window among the models the catalog lists (`visibility` "list", or none
/// given), each as codex will report it with the host's `requested` window
/// ([`catalog_entry_window`]). A conservative estimate, not a guarantee: the
/// launcher reads the host's catalog, which can list other models than the
/// profile codex then loads.
pub fn codex_catalog_least_window(path: &Path, requested: Option<u64>) -> Result<Window, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|error| format!("codex model catalog {}: {error}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&text)
        .map_err(|error| format!("codex model catalog {}: {error}", path.display()))?;
    let least = value["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|entry| entry["visibility"].as_str().is_none_or(|v| v == "list"))
        .filter_map(|entry| {
            let (effective, window, percent) = catalog_entry_window(entry, requested)?;
            Some((effective, entry["slug"].as_str()?, window, percent))
        })
        .min_by_key(|(effective, ..)| *effective)
        .ok_or_else(|| format!("codex model catalog {} lists no model", path.display()))?;
    let (tokens, slug, window, percent) = least;
    Ok(Window {
        tokens,
        source: format!(
            "codex model catalog {} (no model named: the smallest listed window, {slug}: \
             {window} x {percent}%{}, fetched {})",
            path.display(),
            asked(requested),
            value["fetched_at"].as_str().unwrap_or("at an unknown time")
        ),
    })
}

/// How one launch sized its cover, for the run record.
#[derive(Clone, Debug, PartialEq)]
pub struct CoverRecord {
    pub percent: f64,
    /// `None` when no source gave a window; `window_source` says why.
    pub window: Option<u64>,
    pub window_source: String,
    /// The ratio converted with; `None` without a window, when nothing was
    /// converted.
    pub calibration: Option<Calibration>,
    pub target_chars: Option<usize>,
    /// Fixed sections and diagnostics measured with no journal budget.
    pub fixed_chars: Option<usize>,
    /// The journal's character budget in this wake. Knowledge readings come beside
    /// it, within `readings_allowance`.
    pub memory_budget: usize,
    /// The delivered wake's characters.
    pub cover_chars: usize,
    /// The whole prompt's estimated tokens, overhead included.
    pub estimate: Option<u64>,
    pub headroom: Option<f64>,
    pub reduction: Option<String>,
    /// All of it in words, as the launch printed it.
    pub summary: String,
}

/// A cover percent must be a number above 0 and at most 100.
pub fn check_percent(percent: f64) -> anyhow::Result<f64> {
    if percent.is_finite() && percent > 0.0 && percent <= 100.0 {
        Ok(percent)
    } else {
        anyhow::bail!("cover percent {percent} is not above 0 and at most 100")
    }
}

/// The whole cover's target in characters.
pub fn target_chars(percent: f64, window: u64, chars_per_token: f64) -> usize {
    (percent / 100.0 * window as f64 * chars_per_token).round() as usize
}

/// The memory budget a target splits off: what fixed sections leave of
/// it, and at least [`MIN_MEMORY_CHARS`]. The estimate check after
/// rendering may still lower it.
pub fn memory_budget(target_chars: usize, fixed_chars: usize) -> usize {
    target_chars
        .saturating_sub(fixed_chars)
        .max(MIN_MEMORY_CHARS)
}

/// Estimated tokens of a prompt of `chars` characters, overhead included.
pub fn estimate_tokens(chars: usize, chars_per_token: f64, overhead: u64) -> u64 {
    (chars as f64 / chars_per_token).ceil() as u64 + overhead
}

/// Where a context of a `window` token window ends, when it ends at
/// `percent` of it: spawn ends a fed Codex context at 85% of the window
/// codex reports, before codex would compact it, and a fed Claude context at
/// its context percent; an agy context ends only when agy compacts, at 100%.
/// The window itself is kept as it was given; only the aim is planned from
/// this.
pub fn end_tokens(window: u64, percent: u8) -> u64 {
    window * u64::from(percent) / 100
}

/// The estimate the launch aims the whole prompt at: a context ending at
/// `end` tokens keeps [`HEADROOM`] of it for the work, `end × (1 − HEADROOM)`.
pub fn aim_tokens(end: u64) -> u64 {
    (end as f64 * (1.0 - HEADROOM)).floor() as u64
}

/// The memory budget of the one re-render: the memory characters actually
/// rendered, less the estimated excess over [`aim_tokens`] converted back to
/// characters. Zero when the excess is larger than the memory part.
pub fn reduced_budget(memory_chars: usize, estimate: u64, aim: u64, chars_per_token: f64) -> usize {
    let excess = (estimate.saturating_sub(aim) as f64 * chars_per_token).ceil() as usize;
    memory_chars.saturating_sub(excess)
}

/// The journal budget whose cover and Knowledge readings together stay within
/// `chars`. The readings take up to a fixed allowance, or half the journal's
/// budget in a small wake, so a hard limit has to leave room for both.
pub fn journal_budget(chars: usize) -> usize {
    use crate::knowledge::recall::READINGS_CHARS;
    if chars >= 3 * READINGS_CHARS {
        chars - READINGS_CHARS
    } else {
        chars - chars.div_ceil(3)
    }
}

/// What claude's `--output-format json` result says. The report is its
/// `result` text, so the recorded report reads as the text format's did.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ClaudeResult {
    pub report: Option<String>,
    pub context_window: Option<u64>,
    pub session_id: Option<String>,
}

/// claude's result object, or `None` when the bytes are not one (a crash,
/// partial output, or a run started before the switch to JSON): the caller
/// then records the bytes as they are. The window is the entry for `model`
/// in `modelUsage`; with no entry under that exact key it stays unknown.
pub fn claude_result(bytes: &[u8], model: Option<&str>) -> Option<ClaudeResult> {
    // A fed run's report is a stream of events: its last result is read.
    let value = super::claude_feed::last_result(std::str::from_utf8(bytes).ok()?)?;
    if value["type"] != "result" {
        return None;
    }
    // Only the run's own model's entry: a window filed under another key
    // would later size a launch of a model it does not belong to.
    let entry = model.and_then(|model| value["modelUsage"].get(model));
    Some(ClaudeResult {
        report: value["result"].as_str().map(str::to_owned),
        context_window: entry
            .and_then(|entry| entry["contextWindow"].as_u64())
            .filter(|window| *window > 0),
        session_id: value["session_id"].as_str().map(str::to_owned),
    })
}

/// The input tokens of the first model call in a claude session
/// transcript: uncached, cache-written and cache-read together. Reads lines
/// only up to that call, so a long transcript is never held whole.
pub fn claude_first_call<L: AsRef<str>>(lines: impl IntoIterator<Item = L>) -> Option<u64> {
    lines.into_iter().find_map(|line| {
        let value: serde_json::Value = serde_json::from_str(line.as_ref()).ok()?;
        if value["type"] != "assistant" {
            return None;
        }
        let usage = value["message"]["usage"].as_object()?;
        let count = |field: &str| usage.get(field).and_then(|value| value.as_u64());
        let total = [
            "input_tokens",
            "cache_creation_input_tokens",
            "cache_read_input_tokens",
        ]
        .iter()
        .filter_map(|field| count(field))
        .sum::<u64>();
        (total > 0).then_some(total)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_split_gives_memory_what_beliefs_and_goals_leave_and_at_least_the_minimum() {
        // 20% of a 1M window at the claude ratio.
        let target = target_chars(20.0, 1_000_000, 2.423);
        assert_eq!(target, 484_600);
        assert_eq!(memory_budget(target, 270_000), 214_600);
        // Beliefs larger than the whole target still leave the minimum.
        assert_eq!(memory_budget(target, 600_000), MIN_MEMORY_CHARS);
        assert_eq!(memory_budget(0, 0), MIN_MEMORY_CHARS);
    }

    #[test]
    fn a_percent_outside_0_to_100_is_refused() {
        for bad in [0.0, -1.0, 100.5, f64::NAN, f64::INFINITY] {
            assert!(check_percent(bad).is_err(), "{bad}");
        }
        assert_eq!(check_percent(100.0).unwrap(), 100.0);
        assert_eq!(check_percent(12.5).unwrap(), 12.5);
    }

    #[test]
    fn the_reduction_aims_the_estimate_at_the_headroom() {
        let ratio = 2.0;
        let window = 100_000;
        let aim = aim_tokens(window);
        assert_eq!(aim, 75_000);
        // 10k tokens over the aim are 20k characters of memory.
        assert_eq!(reduced_budget(50_000, 85_000, aim, ratio), 30_000);
        // An excess larger than the memory part leaves an empty one.
        assert_eq!(reduced_budget(10_000, 200_000, aim, ratio), 0);
        assert_eq!(estimate_tokens(10, 2.0, 100), 105);
    }

    #[test]
    fn a_hard_limit_leaves_room_for_the_journal_and_its_readings() {
        use crate::knowledge::recall::readings_allowance;
        for chars in [
            0, 1, 2, 3, 100, 119_999, 120_000, 120_001, 240_000, 2_520_000,
        ] {
            let journal = journal_budget(chars);
            let total = journal + readings_allowance(journal);
            assert!(total <= chars, "{chars}: {total}");
            assert!(total + 2 >= chars, "{chars}: {total}");
        }
    }

    #[test]
    fn an_unmeasured_model_keeps_the_conservative_default() {
        let claude = calibration("claude", Some("claude-opus-5-5"));
        assert_eq!((claude.chars_per_token, claude.n), (2.423, Some(138)));
        for (provider, model) in [
            ("codex", Some("gpt-5.5")),
            ("agy", Some("gemini-3-pro")),
            ("mistral", None),
            ("claude", None),
        ] {
            let unmeasured = calibration(provider, model);
            assert_eq!(
                (unmeasured.chars_per_token, unmeasured.n),
                (DEFAULT_CHARS_PER_TOKEN, None),
                "{provider} {model:?}"
            );
            assert!(unmeasured.basis.contains("no calibration"));
        }
    }

    #[test]
    fn codex_and_its_unnamed_default_have_the_measured_ratio() {
        // A declaration that names no model runs codex's own default, which
        // was one of these two models wherever it was observed.
        for model in [None, Some("gpt-6.3-astra"), Some("gpt-6.2-sol")] {
            let codex = calibration("codex", model);
            assert_eq!(
                (codex.chars_per_token, codex.n),
                (4.061, Some(12)),
                "{model:?}"
            );
            assert!(codex.basis.contains("p5"), "{}", codex.basis);
        }
    }

    #[test]
    fn agy_and_its_unnamed_default_have_the_measured_ratio() {
        for model in [None, Some("gemini-4-neon-high")] {
            let agy = calibration("agy", model);
            assert_eq!(
                (agy.chars_per_token, agy.n),
                (3.146, Some(406)),
                "{model:?}"
            );
            assert!(agy.basis.contains("p5"), "{}", agy.basis);
        }
    }

    #[test]
    fn codex_and_agy_overheads_are_measured() {
        let (codex, basis) = overhead("codex");
        assert_eq!(codex, 16_300);
        assert!(!basis.contains("assumed"), "{basis}");
        let (agy, basis) = overhead("agy");
        assert_eq!(agy, 16_900);
        assert!(!basis.contains("assumed"), "{basis}");
        assert_eq!(overhead("claude").0, CLAUDE_OVERHEAD_TOKENS);
        assert_eq!(
            overhead("mistral"),
            (DEFAULT_OVERHEAD_TOKENS, "assumed, not measured")
        );
    }

    #[test]
    fn a_context_ends_at_its_providers_share_of_the_window() {
        // Codex ends a fed context at 85% of the window codex reports;
        // Claude at its context percent; agy only when agy compacts, at all
        // of it.
        assert_eq!(end_tokens(258_400, 85), 219_640);
        assert_eq!(end_tokens(475_000, 85), 403_750);
        assert_eq!(end_tokens(1_000_000, 90), 900_000);
        assert_eq!(end_tokens(512_000, 100), 512_000);
        assert_eq!(aim_tokens(end_tokens(258_400, 85)), 164_730);
    }

    /// A Codex wake of 15 Dec 2026, replayed through these functions: 50% of
    /// a 272,000 token window, 356,601 characters of fixed sections and
    /// 5,661 of preamble and brief, journal and Knowledge readings rendered
    /// to their budgets. At the default ratio the estimate went over the aim
    /// and the journal was cut far below the minimum; at the measured ratio
    /// the journal gets the target's remainder and the work keeps its quarter.
    #[test]
    fn a_measured_codex_wake_keeps_its_journal_and_its_room_to_work() {
        use crate::knowledge::recall::readings_allowance;
        let (window, fixed, preamble) = (272_000, 356_601, 5_661);
        let prompt = |budget: usize| fixed + preamble + budget + readings_allowance(budget);
        let aim = aim_tokens(window);

        let ratio = DEFAULT_CHARS_PER_TOKEN;
        let budget = memory_budget(target_chars(50.0, window, ratio), fixed);
        assert_eq!(budget, MIN_MEMORY_CHARS);
        let estimate = estimate_tokens(prompt(budget), ratio, DEFAULT_OVERHEAD_TOKENS);
        assert!(estimate > aim, "{estimate}");
        let rendered = budget + readings_allowance(budget);
        let cut = journal_budget(reduced_budget(rendered, estimate, aim, ratio));
        assert!(cut < MIN_MEMORY_CHARS / 3, "{cut}");

        let codex = calibration("codex", None);
        let (overhead, _) = overhead("codex");
        let budget = memory_budget(target_chars(50.0, window, codex.chars_per_token), fixed);
        assert_eq!(budget, 195_695);
        let estimate = estimate_tokens(prompt(budget), codex.chars_per_token, overhead);
        assert!(estimate <= aim, "{estimate}");
        assert!(window - estimate >= window / 4, "{estimate}");
    }

    #[test]
    fn the_codex_catalog_gives_the_effective_window_of_the_named_model() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("models_cache.json");
        std::fs::write(
            &path,
            r#"{"fetched_at":"2026-10-02T16:49:47Z","models":[
                {"slug":"gpt-5.5","context_window":272000,"effective_context_window_percent":95}]}"#,
        )
        .unwrap();
        let window = codex_catalog_window(&path, "gpt-5.5", None).unwrap();
        assert_eq!(window.tokens, 258_400);
        assert!(window.source.contains("fetched 2026-10-02"));
        assert!(codex_catalog_window(&path, "gpt-9", None).is_err());
        assert!(codex_catalog_window(&dir.path().join("missing"), "gpt-5.5", None).is_err());
    }

    #[test]
    fn claudes_result_gives_the_report_text_window_and_session() {
        let json = br#"{"type":"result","subtype":"success","is_error":false,
            "result":"the answer\n","session_id":"e0bf4238-7a93-4604-be3f-a4ddb456d86b",
            "modelUsage":{"claude-opus-5-5":{"inputTokens":2,"contextWindow":1000000}}}"#;
        let result = claude_result(json, Some("claude-opus-5-5")).unwrap();
        assert_eq!(result.report.as_deref(), Some("the answer\n"));
        assert_eq!(result.context_window, Some(1_000_000));
        assert_eq!(
            result.session_id.as_deref(),
            Some("e0bf4238-7a93-4604-be3f-a4ddb456d86b")
        );
        // A window under another model's key, even the only one, is not
        // this run's: it stays unknown, the report still reads.
        let other = claude_result(json, Some("claude-sonnet-5-5")).unwrap();
        assert_eq!(other.context_window, None);
        assert_eq!(other.report.as_deref(), Some("the answer\n"));
        assert_eq!(claude_result(json, None).unwrap().context_window, None);
        // Text, partial output, and other JSON are not a result.
        assert!(claude_result(b"plain words", None).is_none());
        assert!(claude_result(br#"{"type":"result","resu"#, None).is_none());
        assert!(claude_result(br#"{"type":"system"}"#, None).is_none());
    }

    #[test]
    fn the_first_call_counts_every_input_kind_of_the_first_assistant_line() {
        let transcript = concat!(
            r#"{"type":"user","message":{"content":"hi"}}"#,
            "\n",
            r#"{"type":"assistant","message":{"usage":{"input_tokens":2,"cache_creation_input_tokens":192066,"cache_read_input_tokens":11266,"output_tokens":250}}}"#,
            "\n",
            r#"{"type":"assistant","message":{"usage":{"input_tokens":5,"cache_read_input_tokens":203334}}}"#,
            "\n"
        );
        assert_eq!(claude_first_call(transcript.lines()), Some(203_334));
        assert_eq!(claude_first_call("".lines()), None);
    }
}
