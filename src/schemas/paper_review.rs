//! Schema for automated scientific paper-review processes and Blacklight-style
//! statistical / data-integrity observations and Avalanche conclusions.
//!
//! All explicit anchors and constants below were minted with `trible genid` on
//! 2026-12-11 (Compass `2472c449`).

use triblespace::core::id_hex;
use triblespace::prelude::*;

/// Scope identifier for paper-review configurations and rule routing.
pub const DEFAULT_SCOPE_ID: Id = id_hex!("BAB6C9745226AC247B226976C53EA03A");

/// Finding kind: reported data series matches a deterministic PRNG stream.
pub const KIND_SYNTHETIC_RNG: Id = id_hex!("60B786A6A6CC63C6D0E9A78DD9653759");
/// Finding kind: reported integer-scale mean fails the GRIM feasibility test.
pub const KIND_GRIM_IMPOSSIBLE: Id = id_hex!("5F0CADDDE7EFEB9AEC704B6409796D40");
/// Finding kind: distinct reported data series share identical or affine-cloned values.
pub const KIND_DUPLICATE_SERIES: Id = id_hex!("9E7618ADC1722D0D359BC7E63DB235A1");

/// Avalanche rule revision ids in `src/paper_review/paper_review.rules`.
pub const RULE_REQUEST_SCAN: Id = id_hex!("880779290E17165829C959CB2F850FD0");
pub const RULE_FLAG_RNG: Id = id_hex!("EA18C511A7FDF78EE78A984F96B59F68");
pub const RULE_FLAG_GRIM: Id = id_hex!("8969BCA9A9D4B01C94194C6D7CB17D4F");
pub const RULE_FLAG_DUPLICATE: Id = id_hex!("F0A67C003EBA61444BBA8DE2DA5275D7");
pub const RULE_ESCALATE_FINDING: Id = id_hex!("CF8757A6F19BAA47CFA253F09915CDEA");

attributes! {
    /// Files import / entity id of the ingested paper document (e.g. PDF).
    "9CE94DF62604A8F62DB017716753340B" as paper_file: inlineencodings::GenId;
    /// Files import / entity id of a tabular source-data deposit (CSV/TSV).
    "5ACA3C260E5C8A02DE2B925E73FBE4E2" as data_deposit: inlineencodings::GenId;
    /// Canonical DOI string of the paper.
    "7BF544050F637A1D13B15A6B529FE1D4" as doi: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Human-readable title of the paper.
    "4919FD474B3784073C881AB9A2768DA3" as title: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Column or series name within a tabular source-data deposit.
    "6513A766E13663C6E974A899EB4FDA5A" as column_name: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Explicit annotation recording that the paper declares a series simulated.
    "39ACF15CDCA5C4A019D9788C26F3B519" as declared_simulated: inlineencodings::GenId;

    /// Paper -> numeric data series entity observed in an attached deposit.
    "38385A354F842EA1C9DEDB9CCB52C51E" as observed_series: inlineencodings::GenId;
    /// Matched PRNG generator identifier (e.g. `numpy_mt19937_randn`).
    "9A3F28E3D0EA47A26C236657ECC4BB18" as rng_match_generator: inlineencodings::Handle<blobencodings::UTF8String>;
    /// Matched PRNG integer seed.
    "C4224AB1CF7FBA2550F6C135506574F1" as rng_match_seed: inlineencodings::U256BE;
    /// Starting draw index (0-based) within the PRNG stream.
    "35128899426081D345CEA65ECF42C2DF" as rng_match_offset: inlineencodings::U256BE;
    /// Number of consecutive matched draws.
    "17C050C956CD8FAF20745C1098541148" as rng_match_len: inlineencodings::U256BE;
    /// Fitted affine scale factor `b` in `y ≈ a + b * z`.
    "A67F8D693F4B17F3BF9360E871E48053" as rng_match_scale: inlineencodings::F64;
    /// Fitted affine shift `a` in `y ≈ a + b * z`.
    "E0585C4D1D6BC77F265D744CD9D60B39" as rng_match_shift: inlineencodings::F64;
    /// Maximum absolute residual between reported and rounded fitted PRNG draws.
    "5E6EB5405481C69EEBC75605EC34D986" as rng_match_max_abs_err: inlineencodings::F64;
    /// Conservative `-log10(p)` upper bound on accidental match probability.
    "C83DA9ED72DDE2E241D19CA34D0AA1C2" as rng_match_neg_log10_p: inlineencodings::F64;
    /// Positive observation tagging a high-confidence PRNG match with its kind id.
    "34580BBF464F9635AFBA43CF0F72E293" as rng_strong_match: inlineencodings::GenId;

    /// Reported mean evaluated by GRIM.
    "7DFBF171F9364B4C2BB49FA2C5B45F47" as grim_reported_mean: inlineencodings::F64;
    /// Integer sample size `N` evaluated by GRIM.
    "FFDEE0F9FB05A05227629ACE4BA21D6E" as grim_sample_size: inlineencodings::U256BE;
    /// Decimal places of the reported mean evaluated by GRIM.
    "6A54CCEDC195902FD639C70C82B3703F" as grim_decimals: inlineencodings::U256BE;
    /// Positive observation tagging a series/check that failed GRIM with its kind id.
    "D62138DE34812B68FFF6A2E4D758B849" as grim_impossible: inlineencodings::GenId;

    /// Positive observation linking two distinct series whose values match (exact or affine).
    "97BBBFD51DA606A7FDC6C4B5C3A62932" as duplicate_of: inlineencodings::GenId;

    /// Auto-derived scan request -> deposit entity (core of the scan request).
    "2815F4178F72BBB96EA34F3D51C1AB06" as scan_request_for: inlineencodings::GenId;
    /// Auto-derived scan request -> paper entity.
    "334BC1DC0222AF240E6EF7FE23330612" as scan_request_paper: inlineencodings::GenId;

    /// Auto-derived finding -> paper entity (core of the finding).
    "8CA0B51F5A3D12457C1B43D2FA20E2F8" as finding_for: inlineencodings::GenId;
    /// Auto-derived finding -> supporting observation/series entity (core of the finding).
    "235C9E9150C291D91D71DDD7118AAA7E" as finding_evidence: inlineencodings::GenId;
    /// Auto-derived finding -> finding kind id (core of the finding).
    "700C284003B903354EDFD1EC6B3ED230" as finding_kind: inlineencodings::GenId;

    /// Auto-derived review escalation -> paper entity (core of the escalation).
    "EA4A8D84018CA7BB07E8888D435B0255" as review_escalation_for: inlineencodings::GenId;
    /// Auto-derived review escalation -> finding entity that triggered it.
    "FD14BA7FC4F461D2B74260615B95DD8C" as escalation_finding: inlineencodings::GenId;
}
