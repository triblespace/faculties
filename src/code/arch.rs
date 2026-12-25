//! Compiler-backed architecture rules over stored `code` facts via stratified
//! positive Avalanche rules.
//!
//! Takes one catalogued revision (`--repo`, `--at`) that carries `rustc-v1`
//! compiler bindings (`KIND_COMPILER_BINDING` + `KIND_EXTERNAL_ITEM`),
//! projects that scan's units, placements, external crate bindings, and
//! in-revision call bindings into an ephemeral Avalanche [`Environment`], and
//! evaluates explicit crate-boundary rules (`crate`, optional `symbol_prefix`,
//! optional `roles`, `allow` path prefixes, optional `transitive` tracing).
//!
//! Key guarantees:
//! - **Compiler-resolved crate identity:** relies on `KIND_EXTERNAL_ITEM`'s
//!   canonical `crate_name` and `qualified` path from `rustc`, never lexical
//!   spelling, so `--extern` aliases, `use ... as ...` renames, and `pub use`
//!   re-exports remain caught while same-named local modules never false-fire.
//! - **Allowed boundary isolation:** transitive propagation follows compiler-
//!   checked in-revision call edges ONLY through disallowed placements, so
//!   calling an allowed importer/MCP boundary module never accuses its callers,
//!   and calling an unrelated pure helper in a crate that merely depends on
//!   the restricted crate never accuses its callers.
//! - **Honest coverage:** refuses scans with no `rustc-v1` mark rather than
//!   claiming zero violations, and lists every uncovered Rust unit in the scan
//!   separately as unknown.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};

use anyhow::{bail, Result};
use triblespace::core::metadata;
use triblespace::core::reactive::analysis::{analyze, TerminationVerdict};
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::text;
use triblespace::core::reactive::{Environment, Progress};
use triblespace::prelude::*;

use super::navigate::{covered_rustc, covered_rustc_units};
use super::operations::{read_facts, read_notes, select_scans, Code, Filter, ScanSummary, Texts};
use crate::code::{SpanValue, TextHandle};
use crate::out::Out;
use crate::schemas::code::{
    attrs as code_attrs, KIND_COMPILER_BINDING, KIND_EXTERNAL_ITEM, KIND_OCCURRENCE,
    KIND_PLACEMENT, RESOLVER_RUSTC_V1, RESOLVER_RUSTC_V1_NAME,
};
use crate::storage::FactArchive;

/// Ephemeral derived vocabulary for Avalanche architecture rule evaluation.
///
/// Anchors minted with `trible genid` on 2026-12-25.
pub mod attrs {
    use super::*;

    attributes! {
        /// Unit outside a rule's allowed path prefixes (`?unit @unit_outside_rule ?rule`).
        "50836EEF7A7DBA6E3A204F2C3A62714B" as pub unit_outside_rule: inlineencodings::GenId;
        /// Occurrence belonging to a unit (`?occ @occ_unit ?unit`).
        "C43066F7188B5E21A4F79AB8DBFDC086" as pub occ_unit: inlineencodings::GenId;
        /// Placement belonging to a unit (`?pl @pl_unit ?unit`).
        "2FB5C5ED73D6862FB8A59120ACEB57DF" as pub pl_unit: inlineencodings::GenId;
        /// Occurrence directly binding to an external item matching a rule (`?occ @occ_matches_rule ?rule`).
        "D7901B459B7F33E20EED547679AA89A8" as pub occ_matches_rule: inlineencodings::GenId;
        /// Compiler-checked in-revision binding from site occurrence to target occurrence (`?occ @occ_binds_local ?target`).
        "E94E895D0C07AAC8A37DD64A81B1B8EB" as pub occ_binds_local: inlineencodings::GenId;
        /// Innermost placement enclosing an occurrence (`?pl @encloses_occ ?occ`).
        "713C99EDC4A777B9290B8F266B52306A" as pub encloses_occ: inlineencodings::GenId;
        /// Innermost placement defining a target definition occurrence (`?pl @defines_occ ?target`).
        "CB60975A06385E9CA54104D1396C2E1E" as pub defines_occ: inlineencodings::GenId;
        /// Derived direct violation on an occurrence (`?occ @direct_violation_occ ?rule`).
        "650A8C1F1547375F26D8A635225080F4" as pub direct_violation_occ: inlineencodings::GenId;
        /// Derived direct violation lifted to its enclosing placement (`?pl @direct_violation_pl ?rule`).
        "B1AE461CBFEE555336361D24AC9BE7DA" as pub direct_violation_pl: inlineencodings::GenId;
        /// Derived compiler-checked call/reference edge between placements (`?caller @calls_pl ?callee`).
        "CE7AA4C1D472B44E2B4DD2969A262178" as pub calls_pl: inlineencodings::GenId;
        /// Derived transitive reachability through disallowed placements (`?pl @disallowed_reaches_rule ?rule`).
        "7ACEB756CA233397C3977B8E0D7BAF4E" as pub disallowed_reaches_rule: inlineencodings::GenId;
    }
}

/// What every compiler-backed architecture check rests on and forgets.
pub const BOUNDARY: &str = "compiler-checked rustc-v1 bindings only; covers compiled Rust units attested on this scan; forgets cfg-disabled branches, macro-expanded spans outside unit text, uncompiled targets, and any uncovered Rust units listed below";

/// One external-crate boundary rule to evaluate over a scan.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchRule {
    /// Canonical external crate name (e.g. `"serde_json"`, `"axum"`).
    pub crate_name: String,
    /// Optional qualified symbol prefix inside the crate (e.g. `"axum::serve"`).
    pub symbol_prefix: Option<String>,
    /// Repo-relative file or directory prefixes permitted to use this crate
    /// (e.g. `["src/importer", "src/archive/"]`). Empty means forbidden everywhere.
    pub allow: Vec<String>,
    /// Optional occurrence role filter (e.g. `["call", "method"]`). Empty means all roles.
    pub roles: Vec<String>,
    /// Whether to trace transitive calls through disallowed items (stopping at
    /// allowed boundary modules). Defaults to `true`.
    pub transitive: bool,
}

impl ArchRule {
    /// Short human-readable label for one rule.
    pub fn label(&self) -> String {
        let target = match self.symbol_prefix.as_deref() {
            Some(prefix) if !prefix.is_empty() => format!("{} ({prefix})", self.crate_name),
            _ => self.crate_name.clone(),
        };
        let allowed = if self.allow.is_empty() {
            "nowhere".to_owned()
        } else {
            self.allow.join(", ")
        };
        if self.roles.is_empty() {
            format!("{target} allowed only in [{allowed}]")
        } else {
            format!(
                "{target} [roles: {}] allowed only in [{allowed}]",
                self.roles.join(", ")
            )
        }
    }
}

/// Request for [`Code::arch`].
#[derive(Clone, Debug)]
pub struct ArchRequest {
    pub filter: Filter,
    pub rules: Vec<ArchRule>,
    /// When `true`, emit a self-contained Lean 4 certificate module importing
    /// `CodeArchCert` (`Files bf0099b8`) with the exact snapshot facts, rules,
    /// and per-violation `evalExplanation ... = .accepted` + `DisallowedReaches` proofs.
    pub lean_certificate: bool,
}

/// One direct violation where a disallowed unit references a restricted external item.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct DirectViolation {
    pub path: String,
    pub line: u64,
    pub column: u64,
    pub enclosing_item: String,
    pub enclosing_kind: String,
    pub spelling: String,
    pub role: String,
    pub crate_name: String,
    pub qualified: String,
    pub target_kind: String,
}

/// One transitive violation where a disallowed item calls another disallowed item
/// that reaches a restricted external item (never crossing allowed boundary modules).
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct TransitiveViolation {
    pub path: String,
    pub line: u64,
    pub item: String,
    pub kind: String,
    /// Deterministic shortest call chain `[hop_1, ..., direct_holder]` inside
    /// disallowed code, followed by `terminal_qualified` at `terminal_site`.
    pub witness: Vec<String>,
    pub terminal_site: String,
    pub terminal_qualified: String,
}

/// Evaluation outcome for one architecture rule.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ArchRuleReport {
    pub rule: ArchRule,
    pub allowed_uses: usize,
    pub direct: Vec<DirectViolation>,
    pub transitive: Vec<TransitiveViolation>,
}

/// Full report returned by [`Code::arch`].
#[derive(Clone, Debug)]
pub struct ArchReport {
    pub scan: ScanSummary,
    pub verdict: TerminationVerdict,
    pub strata: usize,
    pub total_firings: usize,
    pub total_rust_units: usize,
    pub rustc_covered_units: usize,
    pub uncovered_rust_units: Vec<String>,
    pub rules: Vec<ArchRuleReport>,
    /// Optional Lean 4 certificate module (`import CodeArchCert`) emitted when
    /// `ArchRequest::lean_certificate` is `true`.
    pub lean_certificate: Option<String>,
    pub notes: Vec<String>,
}

fn contains_span(outer: (u64, u64, u64, u64), inner: (u64, u64, u64, u64)) -> bool {
    (outer.0, outer.1) <= (inner.0, inner.1) && (inner.2, inner.3) <= (outer.2, outer.3)
}

fn span_size(span: (u64, u64, u64, u64)) -> (u64, u64) {
    let lines = span.2.saturating_sub(span.0);
    let cols = if lines == 0 {
        span.3.saturating_sub(span.1)
    } else {
        span.3
    };
    (lines, cols)
}

fn insert_edge(out: &mut TribleSet, s: Id, a: Id, o: Id) {
    let v: Inline<inlineencodings::GenId> = o.to_inline();
    out.insert(&Trible::force(&s, &a, &v));
}

fn normalize_rel_path(path: &str) -> &str {
    path.trim_start_matches("./")
}

/// Path-boundary-aware prefix check: `"src/importer"` and `"src/importer/"`
/// match `"src/importer/a.rs"` and `"src/importer"`, never `"src/importer_evil.rs"`.
pub fn path_allowed(path: &str, allow: &[String]) -> bool {
    let norm_path = normalize_rel_path(path);
    allow.iter().any(|raw| {
        let prefix = normalize_rel_path(raw).trim_end_matches('/');
        if prefix.is_empty() {
            return true;
        }
        norm_path == prefix
            || norm_path
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Qualified symbol boundary check: `"axum::serve"` matches `"axum::serve"`
/// and `"axum::serve::with_graceful_shutdown"`, never `"axum::server"`.
pub fn symbol_matches(qualified: &str, prefix: Option<&str>) -> bool {
    let Some(raw) = prefix else {
        return true;
    };
    let trimmed = raw.trim_end_matches("::");
    if trimmed.is_empty() {
        return true;
    }
    qualified == trimmed
        || qualified
            .strip_prefix(trimmed)
            .is_some_and(|rest| rest.starts_with("::"))
}

fn role_matches(role: &str, allowed_roles: &[String]) -> bool {
    allowed_roles.is_empty() || allowed_roles.iter().any(|r| r == role)
}

fn parse_arch_rules() -> (TribleSet, Vec<Id>) {
    let mut aliases: Vec<(&str, Id)> = vec![
        ("unit_outside_rule", attrs::unit_outside_rule.id()),
        ("occ_unit", attrs::occ_unit.id()),
        ("pl_unit", attrs::pl_unit.id()),
        ("occ_matches_rule", attrs::occ_matches_rule.id()),
        ("occ_binds_local", attrs::occ_binds_local.id()),
        ("encloses_occ", attrs::encloses_occ.id()),
        ("defines_occ", attrs::defines_occ.id()),
        ("direct_violation_occ", attrs::direct_violation_occ.id()),
        ("direct_violation_pl", attrs::direct_violation_pl.id()),
        ("calls_pl", attrs::calls_pl.id()),
        (
            "disallowed_reaches_rule",
            attrs::disallowed_reaches_rule.id(),
        ),
    ];
    for var_name in ["u", "rule", "occ", "pl", "target", "caller", "callee"] {
        aliases.push((var_name, *ufoid()));
    }

    let mut rule_src = String::new();
    let mut emit_rule = |matches: &[&str], emits: &[&str]| {
        let rid = *ufoid();
        rule_src.push_str(&format!("rule id\"{rid:x}\" {{\n  operation POSITIVE;\n"));
        for m in matches {
            let cid = *ufoid();
            rule_src.push_str(&format!("  matches id\"{cid:x}\" {m};\n"));
        }
        for e in emits {
            let cid = *ufoid();
            rule_src.push_str(&format!("  emits id\"{cid:x}\" {e};\n"));
        }
        rule_src.push_str("}\n");
    };

    // A1: Direct violation on an occurrence in a disallowed unit.
    emit_rule(
        &[
            "(?occ @occ_unit ?u)",
            "(?u @unit_outside_rule ?rule)",
            "(?occ @occ_matches_rule ?rule)",
        ],
        &["(?occ @direct_violation_occ ?rule)"],
    );

    // A2: Lift direct occurrence violations to their innermost enclosing placement.
    emit_rule(
        &[
            "(?occ @direct_violation_occ ?rule)",
            "(?pl @encloses_occ ?occ)",
        ],
        &["(?pl @direct_violation_pl ?rule)"],
    );

    // A3: Compiler-checked in-revision call/reference edge between placements.
    emit_rule(
        &[
            "(?caller @encloses_occ ?occ)",
            "(?occ @occ_binds_local ?target)",
            "(?callee @defines_occ ?target)",
        ],
        &["(?caller @calls_pl ?callee)"],
    );

    // A4: Base case of transitive disallowed reachability.
    emit_rule(
        &["(?pl @direct_violation_pl ?rule)"],
        &["(?pl @disallowed_reaches_rule ?rule)"],
    );

    // A5: Inductive step through disallowed code ONLY (stops at allowed boundary modules).
    emit_rule(
        &[
            "(?caller @pl_unit ?u)",
            "(?u @unit_outside_rule ?rule)",
            "(?caller @calls_pl ?callee)",
            "(?callee @disallowed_reaches_rule ?rule)",
        ],
        &["(?caller @disallowed_reaches_rule ?rule)"],
    );

    let mut header = String::new();
    for (name, id) in &aliases {
        header.push_str(&format!("alias {name} = id\"{id:x}\";\n"));
    }
    let source = format!("{header}{rule_src}");
    let fragment = text::parse(source.into_bytes().into()).expect("parse static arch rules");
    let (_, facts, _, _) = fragment.into_parts();
    let revisions: Vec<Id> = find!(
        rev: Id,
        pattern!(&facts, [{ ?rev @ r::operation: r::POSITIVE }])
    )
    .collect();
    (facts, revisions)
}

#[derive(Clone, Debug)]
struct PlacementInfo {
    id: Id,
    unit: Id,
    path: String,
    span: (u64, u64, u64, u64),
    name: String,
    kind: String,
}

#[derive(Clone, Debug)]
struct ExternalBindingInfo {
    unit: Id,
    path: String,
    span: (u64, u64, u64, u64),
    role: String,
    spelling: String,
    crate_name: String,
    qualified: String,
    target_kind: String,
}

fn innermost_enclosing(
    placements: &[PlacementInfo],
    span: (u64, u64, u64, u64),
) -> Option<&PlacementInfo> {
    placements
        .iter()
        .filter(|pl| contains_span(pl.span, span))
        .min_by_key(|pl| (span_size(pl.span), pl.id))
}

fn one_scan(facts: &FactArchive, texts: &mut Texts<'_>, filter: &Filter) -> Result<ScanSummary> {
    let mut scans = select_scans(facts, texts, filter)?;
    match scans.len() {
        1 => Ok(scans.remove(0)),
        0 => bail!("no catalogued revision matches; `code stats` lists what is catalogued"),
        _ => bail!(
            "{} revisions match ({}); name one with --repo and --at <repo>@<commit prefix>|worktree|ref:<name>",
            scans.len(),
            scans
                .iter()
                .map(ScanSummary::label)
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

fn shortest_call_witness(
    start: Id,
    adj: &HashMap<Id, Vec<Id>>,
    direct_holders: &BTreeSet<Id>,
    disallowed_reachable: &BTreeSet<Id>,
    pl_info: &HashMap<Id, PlacementInfo>,
) -> Option<(Vec<String>, Vec<Id>, Id)> {
    let mut queue: VecDeque<Id> = VecDeque::new();
    let mut parent: HashMap<Id, Id> = HashMap::new();
    queue.push_back(start);
    let mut found: Option<Id> = None;

    while let Some(cur) = queue.pop_front() {
        let Some(nexts) = adj.get(&cur) else {
            continue;
        };
        let mut sorted: Vec<Id> = nexts
            .iter()
            .copied()
            .filter(|n| disallowed_reachable.contains(n) && *n != start && !parent.contains_key(n))
            .collect();
        sorted.sort_by(|a, b| {
            let ka = pl_info.get(a).map(|p| (&p.path, p.span.0, &p.name, *a));
            let kb = pl_info.get(b).map(|p| (&p.path, p.span.0, &p.name, *b));
            ka.cmp(&kb)
        });
        sorted.dedup();
        for next in sorted {
            parent.insert(next, cur);
            if direct_holders.contains(&next) {
                found = Some(next);
                break;
            }
            queue.push_back(next);
        }
        if found.is_some() {
            break;
        }
    }

    let target = found?;
    let mut chain_ids = vec![target];
    let mut cur = target;
    while let Some(&prev) = parent.get(&cur) {
        if prev == start {
            break;
        }
        chain_ids.push(prev);
        cur = prev;
    }
    chain_ids.reverse();
    let labels = chain_ids
        .iter()
        .map(|id| match pl_info.get(id) {
            Some(p) => format!("{} ({}:{})", p.name, p.path, p.span.0),
            None => format!("{:x}", id)[..8].to_owned(),
        })
        .collect();
    let mut full_path = Vec::with_capacity(chain_ids.len() + 1);
    full_path.push(start);
    full_path.extend_from_slice(&chain_ids);
    Some((labels, full_path, target))
}

fn lean_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn lean_string_list(items: &[String]) -> String {
    let inner: Vec<String> = items.iter().map(|s| lean_string(s)).collect();
    format!("[{}]", inner.join(", "))
}

struct LeanRuleWitness {
    /// Direct violation witnesses: `(enclosing_pl_id, occ_id, sort_key_label)`.
    direct: Vec<(Option<Id>, Id, String)>,
    /// Transitive violation witnesses: `(full_pl_path, terminal_occ_id, sort_key_label)`.
    transitive: Vec<(Vec<Id>, Id, String)>,
}

#[allow(clippy::too_many_arguments)]
fn build_lean_certificate(
    scan: &ScanSummary,
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    rust_unit_paths: &BTreeMap<Id, String>,
    covered_set: &BTreeSet<Id>,
    pl_info: &HashMap<Id, PlacementInfo>,
    occ_spans: &HashMap<Id, (Id, (u64, u64, u64, u64))>,
    occ_enclosing: &HashMap<Id, Id>,
    local_edges: &[(Id, Id)],
    ext_by_occ: &HashMap<Id, Vec<ExternalBindingInfo>>,
    rules: &[ArchRule],
    witnesses: &[LeanRuleWitness],
) -> String {
    use std::fmt::Write as _;

    // 1. Deterministic dense Nat IDs for all Rust units (preserving exact coverage counts).
    let mut unit_rows: Vec<(String, Id, bool)> = rust_unit_paths
        .iter()
        .map(|(&u, p)| (p.clone(), u, covered_set.contains(&u)))
        .collect();
    unit_rows.sort();
    let unit_nat: HashMap<Id, usize> = unit_rows
        .iter()
        .enumerate()
        .map(|(i, (_, u, _))| (*u, i))
        .collect();

    // 2. Collect participating placements (enclosing any compiler-bound occ, or target of a local bind).
    let mut used_pls: BTreeSet<Id> = BTreeSet::new();
    for &pl in occ_enclosing.values() {
        used_pls.insert(pl);
    }
    for &(_, target_pl) in local_edges {
        used_pls.insert(target_pl);
    }
    for w in witnesses {
        for &(enclosing, _, _) in &w.direct {
            if let Some(pl) = enclosing {
                used_pls.insert(pl);
            }
        }
        for (chain, _, _) in &w.transitive {
            for &pl in chain {
                used_pls.insert(pl);
            }
        }
    }

    let mut pl_rows: Vec<(usize, (u64, u64, u64, u64), String, String, Id)> = Vec::new();
    for pl in used_pls {
        if let Some(info) = pl_info.get(&pl) {
            if let Some(&uid) = unit_nat.get(&info.unit) {
                pl_rows.push((uid, info.span, info.name.clone(), info.kind.clone(), pl));
            }
        }
    }
    pl_rows.sort();
    let pl_nat: HashMap<Id, usize> = pl_rows
        .iter()
        .enumerate()
        .map(|(i, (_, _, _, _, pl))| (*pl, i))
        .collect();

    // 3. Collect all compiler-bound occurrences (`local_edges` U `ext_by_occ` U witnesses).
    let mut used_occs: BTreeSet<Id> = BTreeSet::new();
    for &(occ, _) in local_edges {
        used_occs.insert(occ);
    }
    for &occ in ext_by_occ.keys() {
        used_occs.insert(occ);
    }
    for w in witnesses {
        for &(_, occ, _) in &w.direct {
            used_occs.insert(occ);
        }
        for (_, occ, _) in &w.transitive {
            used_occs.insert(*occ);
        }
    }

    let mut occ_rows: Vec<(
        usize,
        (u64, u64, u64, u64),
        Id,
        Option<usize>,
        String,
        String,
    )> = Vec::new();
    for occ in used_occs {
        let Some(&(unit_id, span)) = occ_spans.get(&occ) else {
            continue;
        };
        let Some(&uid) = unit_nat.get(&unit_id) else {
            continue;
        };
        let enc = occ_enclosing
            .get(&occ)
            .and_then(|pl| pl_nat.get(pl).copied());
        let (role, spelling) = if let Some(first_ext) = ext_by_occ.get(&occ).and_then(|v| v.first())
        {
            (first_ext.role.clone(), first_ext.spelling.clone())
        } else {
            let role = find!(
                r_h: TextHandle,
                pattern!(facts, [{ occ @ code_attrs::role: ?r_h }])
            )
            .next()
            .and_then(|h| texts.get(h).ok())
            .unwrap_or_else(|| "path".to_owned());
            let spelling = find!(
                s_h: TextHandle,
                pattern!(facts, [{ occ @ code_attrs::mentions: ?s_h }])
            )
            .next()
            .and_then(|h| texts.get(h).ok())
            .unwrap_or_default();
            (role, spelling)
        };
        occ_rows.push((uid, span, occ, enc, role, spelling));
    }
    occ_rows.sort();
    let occ_nat: HashMap<Id, usize> = occ_rows
        .iter()
        .enumerate()
        .map(|(i, (_, _, occ, _, _, _))| (*occ, i))
        .collect();
    let occ_enc_nat: HashMap<usize, usize> = occ_rows
        .iter()
        .enumerate()
        .filter_map(|(i, (_, _, _, enc, _, _))| enc.map(|p| (i, p)))
        .collect();

    // 4. Deterministic sorted localBinds and extBinds.
    let mut local_bind_rows: Vec<(usize, usize)> = local_edges
        .iter()
        .filter_map(|&(occ, target_pl)| Some((*occ_nat.get(&occ)?, *pl_nat.get(&target_pl)?)))
        .collect();
    local_bind_rows.sort();
    local_bind_rows.dedup();

    let mut ext_bind_rows: Vec<(usize, String, String, String)> = Vec::new();
    for (&occ, infos) in ext_by_occ {
        let Some(&oid) = occ_nat.get(&occ) else {
            continue;
        };
        for info in infos {
            ext_bind_rows.push((
                oid,
                info.crate_name.clone(),
                info.qualified.clone(),
                info.target_kind.clone(),
            ));
        }
    }
    ext_bind_rows.sort();
    ext_bind_rows.dedup();

    let covered_count = unit_rows.iter().filter(|(_, _, c)| *c).count();
    let mut out = String::new();
    let _ = writeln!(out, "import CodeArchCert");
    let _ = writeln!(out);
    let _ = writeln!(out, "/-!");
    let _ = writeln!(
        out,
        "Auto-generated Lean 4 architecture violation certificate for `{}`.",
        scan.label()
    );
    let _ = writeln!(
        out,
        "Coverage: {}/{} Rust units compiler-covered ({RESOLVER_RUSTC_V1_NAME}).",
        covered_count,
        unit_rows.len()
    );
    let _ = writeln!(
        out,
        "Epistemic boundary: proves positive violations under these exact named snapshot facts only;"
    );
    let _ = writeln!(
        out,
        "never establishes completeness of rustc extraction or absence of violations in uncovered/cfg-disabled units."
    );
    let _ = writeln!(out, "-/");
    let _ = writeln!(out);
    let _ = writeln!(out, "namespace ArchExport");
    let _ = writeln!(out, "open CodeArchCert");
    let _ = writeln!(out);

    let _ = writeln!(out, "def snapshot : ArchFacts where");
    let _ = writeln!(out, "  units := [");
    for (idx, (path, _, covered)) in unit_rows.iter().enumerate() {
        let comma = if idx + 1 < unit_rows.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    ⟨{}, {}, {}⟩{}",
            idx,
            lean_string(path),
            covered,
            comma
        );
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out, "  placements := [");
    for (idx, (uid, _, name, kind, _)) in pl_rows.iter().enumerate() {
        let comma = if idx + 1 < pl_rows.len() { "," } else { "" };
        let _ = writeln!(
            out,
            "    ⟨{}, {}, {}, {}⟩{}",
            idx,
            uid,
            lean_string(name),
            lean_string(kind),
            comma
        );
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out, "  occs := [");
    for (idx, (uid, _, _, enc, role, spelling)) in occ_rows.iter().enumerate() {
        let comma = if idx + 1 < occ_rows.len() { "," } else { "" };
        let enc_str = match enc {
            Some(p) => format!("some {p}"),
            None => "none".to_owned(),
        };
        let _ = writeln!(
            out,
            "    ⟨{}, {}, {}, {}, {}⟩{}",
            idx,
            uid,
            enc_str,
            lean_string(role),
            lean_string(spelling),
            comma
        );
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out, "  localBinds := [");
    for (idx, (oid, target_pl)) in local_bind_rows.iter().enumerate() {
        let comma = if idx + 1 < local_bind_rows.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(out, "    ⟨{}, {}⟩{}", oid, target_pl, comma);
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out, "  extBinds := [");
    for (idx, (oid, crate_name, qualified, target_kind)) in ext_bind_rows.iter().enumerate() {
        let comma = if idx + 1 < ext_bind_rows.len() {
            ","
        } else {
            ""
        };
        let _ = writeln!(
            out,
            "    ⟨{}, {}, {}, {}⟩{}",
            oid,
            lean_string(crate_name),
            lean_string(qualified),
            lean_string(target_kind),
            comma
        );
    }
    let _ = writeln!(out, "  ]");
    let _ = writeln!(out);
    let _ = writeln!(
        out,
        "theorem snapshot_coherent : SnapshotCoherent snapshot :=\n  snapshotCoherent_of_bool (by decide)"
    );

    let mut audited: Vec<String> = vec!["snapshot_coherent".to_owned()];

    for (r_idx, (rule, witness)) in rules.iter().zip(witnesses).enumerate() {
        let _ = writeln!(out);
        let sym_str = match rule.symbol_prefix.as_deref() {
            Some(p) if !p.is_empty() => format!("some {}", lean_string(p)),
            _ => "none".to_owned(),
        };
        let _ = writeln!(out, "-- Rule {r_idx}: {}", rule.label());
        let _ = writeln!(
            out,
            "def rule_{r_idx} : ArchRule :=\n  {{ crateName := {}, symbolPrefix := {}, allow := {}, roles := {} }}",
            lean_string(&rule.crate_name),
            sym_str,
            lean_string_list(&rule.allow),
            lean_string_list(&rule.roles),
        );

        let mut dir_dedup: Vec<(Option<usize>, usize, String)> = witness
            .direct
            .iter()
            .filter_map(|(pl_opt, occ, label)| {
                let oid = *occ_nat.get(occ)?;
                let p_opt = pl_opt.and_then(|pl| pl_nat.get(&pl).copied());
                Some((p_opt, oid, label.clone()))
            })
            .collect();
        dir_dedup.sort_by(|a, b| (&a.2, a.0, a.1).cmp(&(&b.2, b.0, b.1)));
        dir_dedup.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

        for (d_idx, (pl_opt, oid, label)) in dir_dedup.iter().enumerate() {
            let _ = writeln!(out, "-- direct violation {d_idx}: {label}");
            if let Some(pid) = pl_opt {
                let cname = format!("cert_r{r_idx}_d{d_idx}");
                let aname = format!("{cname}_accepted");
                let rname = format!("{cname}_reaches");
                let _ = writeln!(out, "def {cname} : ArchCert := .direct {pid} {oid}");
                let _ = writeln!(
                    out,
                    "theorem {aname} :\n    evalExplanation snapshot rule_{r_idx} ⟨[{pid}], {oid}⟩ = .accepted {cname} := by decide"
                );
                let _ = writeln!(
                    out,
                    "theorem {rname} :\n    DisallowedReaches snapshot rule_{r_idx} {pid} :=\n  (evalExplanation_accepted_sound {aname}).1"
                );
                audited.push(rname);
            } else {
                let oname = format!("cert_r{r_idx}_d{d_idx}_direct_occ");
                let _ = writeln!(
                    out,
                    "theorem {oname} : DirectViolationOcc snapshot rule_{r_idx} {oid} := by\n  have hu : occUnitDisallowedB snapshot rule_{r_idx} {oid} = true := by decide\n  have hm : occMatchesRuleB snapshot rule_{r_idx} {oid} = true := by decide\n  rcases occUnitDisallowedB_iff.mp hu with ⟨uid, hiu, hdis⟩\n  exact ⟨uid, hiu, hdis, occMatchesRuleB_iff.mp hm⟩"
                );
                audited.push(oname);
            }
        }

        let mut trans_dedup: Vec<(Vec<usize>, usize, String)> = witness
            .transitive
            .iter()
            .filter_map(|(chain, term_occ, label)| {
                let oid = *occ_nat.get(term_occ)?;
                let mut pids = Vec::with_capacity(chain.len());
                for pl in chain {
                    pids.push(*pl_nat.get(pl)?);
                }
                if pids.len() < 2 {
                    return None;
                }
                Some((pids, oid, label.clone()))
            })
            .collect();
        trans_dedup.sort_by(|a, b| (&a.2, &a.0, a.1).cmp(&(&b.2, &b.0, b.1)));
        trans_dedup.dedup_by(|a, b| a.0 == b.0 && a.1 == b.1);

        for (t_idx, (pids, term_oid, label)) in trans_dedup.iter().enumerate() {
            // Reconstruct the exact ArchCert that CodeArchCert.translateExplanation produces.
            let mut cert_expr = format!(".direct {} {}", pids[pids.len() - 1], term_oid);
            let mut hops_ok = true;
            for pair in pids.windows(2).rev() {
                let caller = pair[0];
                let callee = pair[1];
                let call_occ = local_bind_rows
                    .iter()
                    .find(|&&(o, target)| target == callee && occ_enc_nat.get(&o) == Some(&caller))
                    .map(|&(o, _)| o);
                if let Some(co) = call_occ {
                    cert_expr = format!(".step {caller} {co} ({cert_expr})");
                } else {
                    hops_ok = false;
                    break;
                }
            }
            if !hops_ok {
                continue;
            }
            let path_str = pids
                .iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let start_pid = pids[0];
            let cname = format!("cert_r{r_idx}_t{t_idx}");
            let aname = format!("{cname}_accepted");
            let rname = format!("{cname}_reaches");
            let iname = format!("{cname}_no_allowed");
            let _ = writeln!(out, "-- transitive violation {t_idx}: {label}");
            let _ = writeln!(out, "def {cname} : ArchCert := {cert_expr}");
            let _ = writeln!(
                out,
                "theorem {aname} :\n    evalExplanation snapshot rule_{r_idx} ⟨[{path_str}], {term_oid}⟩ = .accepted {cname} := by decide"
            );
            let _ = writeln!(
                out,
                "theorem {rname} :\n    DisallowedReaches snapshot rule_{r_idx} {start_pid} :=\n  (evalExplanation_accepted_sound {aname}).1"
            );
            let _ = writeln!(
                out,
                "theorem {iname} :\n    ∀ pid ∈ {cname}.nodes, PlDisallowed snapshot rule_{r_idx} pid :=\n  no_allowed_unit_on_cert_path (by decide)"
            );
            audited.push(rname);
            audited.push(iname);
        }
    }

    let _ = writeln!(out);
    for thm in &audited {
        let _ = writeln!(out, "#print axioms {thm}");
    }
    let _ = writeln!(out);
    let _ = writeln!(out, "end ArchExport");
    out
}

impl Code {
    /// Evaluate compiler-backed architecture boundary rules over ONE catalogued
    /// revision via stratified positive Avalanche rules.
    pub fn arch(&self, request: &ArchRequest) -> Result<ArchReport> {
        if request.rules.is_empty() {
            bail!("code_arch requires at least one architecture rule (`crate` + `allow`)");
        }
        for (idx, rule) in request.rules.iter().enumerate() {
            if rule.crate_name.trim().is_empty() {
                bail!("architecture rule #{idx} has an empty crate name");
            }
        }

        self.with_operation(|code| {
        let observed = code.observe()?;
        let (facts, unread) = read_facts(&observed)?;
        let mut texts = Texts::new(observed.snapshot());
        let scan = one_scan(&facts, &mut texts, &request.filter)?;
        let notes = read_notes(&unread, &[]);

        if !covered_rustc(&facts, scan.id) {
            bail!(
                "{} has no stored compiler-backed bindings ({RESOLVER_RUSTC_V1_NAME}): cannot verify architecture rules without compiler-resolved crate identity",
                scan.label()
            );
        }

        // Collect all Rust units in this scan and compute exact rustc-v1 coverage.
        let scan_units: Vec<Id> =
            find!(u: Id, pattern!(&facts, [{ scan.id @ code_attrs::holds: ?u }])).collect();
        let covered_set = covered_rustc_units(&facts, scan.id);

        let mut rust_unit_paths: BTreeMap<Id, String> = BTreeMap::new();
        for &unit in &scan_units {
            let lang_ok = find!(
                lang: TextHandle,
                pattern!(&facts, [{ unit @ code_attrs::language: ?lang }])
            )
            .any(|h| texts.get(h).ok().as_deref() == Some("rust"));
            if !lang_ok {
                continue;
            }
            if let Some(path_h) = find!(
                p: TextHandle,
                pattern!(&facts, [{ unit @ code_attrs::path: ?p }])
            )
            .next()
            {
                rust_unit_paths.insert(unit, texts.get(path_h)?);
            }
        }

        let total_rust_units = rust_unit_paths.len();
        let mut rustc_covered_units = 0usize;
        let mut uncovered_rust_units: Vec<String> = Vec::new();
        for (&unit, path) in &rust_unit_paths {
            if covered_set.contains(&unit) {
                rustc_covered_units += 1;
            } else {
                uncovered_rust_units.push(path.clone());
            }
        }
        uncovered_rust_units.sort();
        uncovered_rust_units.dedup();

        // Collect all placements for the scan's Rust units.
        let mut unit_placements: HashMap<Id, Vec<PlacementInfo>> = HashMap::new();
        let mut pl_info: HashMap<Id, PlacementInfo> = HashMap::new();
        let mut env_facts = TribleSet::new();

        for (&unit, path) in &rust_unit_paths {
            let rows: Vec<(Id, Id, SpanValue)> = find!(
                (pl: Id, item: Id, span: SpanValue),
                pattern!(&facts, [{ ?pl @
                    metadata::tag: &KIND_PLACEMENT,
                    code_attrs::unit: unit,
                    code_attrs::item: ?item,
                    code_attrs::source_range: ?span,
                }])
            )
            .collect();
            for (pl, item, span_val) in rows {
                let span: (u64, u64, u64, u64) = span_val.from_inline();
                let name = find!(
                    n: TextHandle,
                    pattern!(&facts, [{ item @ metadata::name: ?n }])
                )
                .next()
                .and_then(|h| texts.get(h).ok())
                .unwrap_or_else(|| "<anonymous>".to_owned());
                let kind = find!(
                    k: TextHandle,
                    pattern!(&facts, [{ item @ code_attrs::kind: ?k }])
                )
                .next()
                .and_then(|h| texts.get(h).ok())
                .unwrap_or_else(|| "item".to_owned());
                let info = PlacementInfo {
                    id: pl,
                    unit,
                    path: path.clone(),
                    span,
                    name,
                    kind,
                };
                insert_edge(&mut env_facts, pl, attrs::pl_unit.id(), unit);
                unit_placements.entry(unit).or_default().push(info.clone());
                pl_info.insert(pl, info);
            }
        }

        // Assign one fresh opaque rule ID per requested rule and project `unit_outside_rule`.
        let rule_ids: Vec<Id> = request.rules.iter().map(|_| *ufoid()).collect();
        for (rule, &rule_id) in request.rules.iter().zip(&rule_ids) {
            for (&unit, path) in &rust_unit_paths {
                if !path_allowed(path, &rule.allow) {
                    insert_edge(&mut env_facts, unit, attrs::unit_outside_rule.id(), rule_id);
                }
            }
        }

        // Project scan-scoped compiler bindings (local calls + external crate refs).
        let mut occ_spans: HashMap<Id, (Id, (u64, u64, u64, u64))> = HashMap::new();
        let mut occ_enclosing: HashMap<Id, Id> = HashMap::new();
        let occ_rows: Vec<(Id, Id, SpanValue)> = find!(
            (occ: Id, unit: Id, span: SpanValue),
            pattern!(&facts, [
                { _?bind @
                    metadata::tag: &KIND_COMPILER_BINDING,
                    code_attrs::scan: scan.id,
                    code_attrs::resolver: &RESOLVER_RUSTC_V1,
                    code_attrs::occurrence: ?occ,
                },
                { ?occ @
                    metadata::tag: &KIND_OCCURRENCE,
                    code_attrs::unit: ?unit,
                    code_attrs::source_range: ?span,
                }
            ])
        )
        .collect();
        for (occ, unit, span_val) in occ_rows {
            if !rust_unit_paths.contains_key(&unit) {
                continue;
            }
            let span: (u64, u64, u64, u64) = span_val.from_inline();
            occ_spans.entry(occ).or_insert((unit, span));
            insert_edge(&mut env_facts, occ, attrs::occ_unit.id(), unit);
            if let Some(pls) = unit_placements.get(&unit) {
                if let Some(enclosing) = innermost_enclosing(pls, span) {
                    occ_enclosing.entry(occ).or_insert(enclosing.id);
                    insert_edge(&mut env_facts, enclosing.id, attrs::encloses_occ.id(), occ);
                }
            }
        }

        // Local compiler bindings (`occ -> target_occ`, excluding self-definition loops).
        let mut local_edges: Vec<(Id, Id)> = Vec::new();
        let local_bindings: Vec<(Id, Id, Id, SpanValue)> = find!(
            (occ: Id, target: Id, t_unit: Id, t_span: SpanValue),
            pattern!(&facts, [
                { _?bind @
                    metadata::tag: &KIND_COMPILER_BINDING,
                    code_attrs::scan: scan.id,
                    code_attrs::resolver: &RESOLVER_RUSTC_V1,
                    code_attrs::occurrence: ?occ,
                    code_attrs::binds: ?target,
                },
                { ?target @
                    metadata::tag: &KIND_OCCURRENCE,
                    code_attrs::unit: ?t_unit,
                    code_attrs::source_range: ?t_span,
                }
            ])
        )
        .collect();
        for (occ, target, t_unit, t_span_val) in local_bindings {
            if occ == target {
                continue;
            }
            if !occ_spans.contains_key(&occ) || !rust_unit_paths.contains_key(&t_unit) {
                continue;
            }
            let t_span: (u64, u64, u64, u64) = t_span_val.from_inline();
            insert_edge(&mut env_facts, occ, attrs::occ_binds_local.id(), target);
            if let Some(pls) = unit_placements.get(&t_unit) {
                if let Some(defining) = innermost_enclosing(pls, t_span) {
                    local_edges.push((occ, defining.id));
                    insert_edge(&mut env_facts, defining.id, attrs::defines_occ.id(), target);
                }
            }
        }

        // External compiler bindings (`occ -> KIND_EXTERNAL_ITEM`).
        let ext_bindings: Vec<(Id, Id, TextHandle, TextHandle)> = find!(
            (occ: Id, ext: Id, crate_h: TextHandle, qual_h: TextHandle),
            pattern!(&facts, [
                { _?bind @
                    metadata::tag: &KIND_COMPILER_BINDING,
                    code_attrs::scan: scan.id,
                    code_attrs::resolver: &RESOLVER_RUSTC_V1,
                    code_attrs::occurrence: ?occ,
                    code_attrs::binds_external: ?ext,
                },
                { ?ext @
                    metadata::tag: &KIND_EXTERNAL_ITEM,
                    code_attrs::crate_name: ?crate_h,
                    code_attrs::qualified: ?qual_h,
                }
            ])
        )
        .collect();

        let mut ext_by_occ: HashMap<Id, Vec<ExternalBindingInfo>> = HashMap::new();
        let mut allowed_counts: Vec<usize> = vec![0; request.rules.len()];

        for (occ, ext, crate_h, qual_h) in ext_bindings {
            let Some(&(unit, span)) = occ_spans.get(&occ) else {
                continue;
            };
            let Some(path) = rust_unit_paths.get(&unit) else {
                continue;
            };
            let crate_name = texts.get(crate_h)?;
            let qualified = texts.get(qual_h)?;
            let target_kind = find!(
                k: TextHandle,
                pattern!(&facts, [{ ext @ code_attrs::kind: ?k }])
            )
            .next()
            .and_then(|h| texts.get(h).ok())
            .unwrap_or_else(|| "item".to_owned());

            let role = find!(
                r_h: TextHandle,
                pattern!(&facts, [{ occ @ code_attrs::role: ?r_h }])
            )
            .next()
            .and_then(|h| texts.get(h).ok())
            .unwrap_or_else(|| "path".to_owned());
            let spelling = find!(
                s_h: TextHandle,
                pattern!(&facts, [{ occ @ code_attrs::mentions: ?s_h }])
            )
            .next()
            .and_then(|h| texts.get(h).ok())
            .unwrap_or_default();

            let info = ExternalBindingInfo {
                unit,
                path: path.clone(),
                span,
                role: role.clone(),
                spelling,
                crate_name: crate_name.clone(),
                qualified: qualified.clone(),
                target_kind,
            };

            let entry = ext_by_occ.entry(occ).or_default();
            let dup = entry
                .iter()
                .any(|e| e.crate_name == info.crate_name && e.qualified == info.qualified);
            if !dup {
                for (idx, (rule, &rule_id)) in request.rules.iter().zip(&rule_ids).enumerate() {
                    if rule.crate_name == crate_name
                        && symbol_matches(&qualified, rule.symbol_prefix.as_deref())
                        && role_matches(&role, &rule.roles)
                    {
                        if path_allowed(path, &rule.allow) {
                            allowed_counts[idx] += 1;
                        } else {
                            insert_edge(&mut env_facts, occ, attrs::occ_matches_rule.id(), rule_id);
                        }
                    }
                }
                entry.push(info);
            }
        }

        // Run the stratified positive Avalanche rules to fixpoint.
        let (rule_facts, rule_revs) = parse_arch_rules();
        let analysis = analyze(&rule_facts, rule_revs.iter().copied())
            .map_err(|err| anyhow::anyhow!("static analysis of arch rules failed: {err:?}"))?;
        let verdict = analysis.termination.clone();
        let strata = analysis.strata.len();

        let mut env = Environment::new();
        env.extend(&env_facts);
        env.extend(&rule_facts);
        env.select(rule_revs.iter().copied());
        let advance = env
            .advance(10_000_000)
            .map_err(|err| anyhow::anyhow!("arch rule evaluation failed: {err:?}"))?;
        if advance.progress != Progress::Quiescent {
            bail!("arch rule evaluation did not reach quiescence within firing budget");
        }
        let total_firings = advance.firings.len();
        let derived = env.facts();

        // Build ephemeral call adjacency for deterministic shortest-witness extraction.
        let mut call_adj: HashMap<Id, Vec<Id>> = HashMap::new();
        for (caller, callee) in find!(
            (caller: Id, callee: Id),
            pattern!(derived, [{ ?caller @ attrs::calls_pl: ?callee }])
        ) {
            if caller != callee {
                call_adj.entry(caller).or_default().push(callee);
            }
        }

        // Extract per-rule direct and transitive violations.
        let mut rule_reports = Vec::with_capacity(request.rules.len());
        let mut lean_witnesses = Vec::with_capacity(request.rules.len());
        for (idx, (rule, &rule_id)) in request.rules.iter().zip(&rule_ids).enumerate() {
            let direct_occs: BTreeSet<Id> = find!(
                occ: Id,
                pattern!(derived, [{ ?occ @ attrs::direct_violation_occ: rule_id }])
            )
            .collect();
            let direct_pls: BTreeSet<Id> = find!(
                pl: Id,
                pattern!(derived, [{ ?pl @ attrs::direct_violation_pl: rule_id }])
            )
            .collect();
            let reachable_pls: BTreeSet<Id> = find!(
                pl: Id,
                pattern!(derived, [{ ?pl @ attrs::disallowed_reaches_rule: rule_id }])
            )
            .collect();

            let mut direct: Vec<DirectViolation> = Vec::new();
            let mut direct_lean: Vec<(Option<Id>, Id, String)> = Vec::new();
            let mut pl_first_direct: HashMap<Id, (String, String, Id)> = HashMap::new();

            for occ in direct_occs {
                let Some(infos) = ext_by_occ.get(&occ) else {
                    continue;
                };
                for info in infos {
                    if rule.crate_name != info.crate_name
                        || !symbol_matches(&info.qualified, rule.symbol_prefix.as_deref())
                        || !role_matches(&info.role, &rule.roles)
                    {
                        continue;
                    }
                    let enclosing = unit_placements
                        .get(&info.unit)
                        .and_then(|pls| innermost_enclosing(pls, info.span));
                    let (enclosing_id, enclosing_item, enclosing_kind) = match enclosing {
                        Some(p) => {
                            let site_label = format!("{}:{}:{}", info.path, info.span.0, info.span.1);
                            pl_first_direct
                                .entry(p.id)
                                .and_modify(|cur| {
                                    let cand = (site_label.clone(), info.qualified.clone(), occ);
                                    if cand < *cur {
                                        *cur = cand;
                                    }
                                })
                                .or_insert((site_label, info.qualified.clone(), occ));
                            (Some(p.id), p.name.clone(), p.kind.clone())
                        }
                        None => (None, "<file-level>".to_owned(), "unit".to_owned()),
                    };
                    if request.lean_certificate {
                        direct_lean.push((
                            enclosing_id,
                            occ,
                            format!(
                                "{}:{}:{} {} -> {}",
                                info.path, info.span.0, info.span.1, enclosing_item, info.qualified
                            ),
                        ));
                    }
                    direct.push(DirectViolation {
                        path: info.path.clone(),
                        line: info.span.0,
                        column: info.span.1,
                        enclosing_item,
                        enclosing_kind,
                        spelling: info.spelling.clone(),
                        role: info.role.clone(),
                        crate_name: info.crate_name.clone(),
                        qualified: info.qualified.clone(),
                        target_kind: info.target_kind.clone(),
                    });
                }
            }
            direct.sort();
            direct.dedup();

            let mut transitive: Vec<TransitiveViolation> = Vec::new();
            let mut transitive_lean: Vec<(Vec<Id>, Id, String)> = Vec::new();
            if rule.transitive {
                for &pl in &reachable_pls {
                    if direct_pls.contains(&pl) {
                        continue;
                    }
                    let Some(info) = pl_info.get(&pl) else {
                        continue;
                    };
                    if let Some((witness, full_path, terminal_pl)) = shortest_call_witness(
                        pl,
                        &call_adj,
                        &direct_pls,
                        &reachable_pls,
                        &pl_info,
                    ) {
                        let (terminal_site, terminal_qualified, terminal_occ) = pl_first_direct
                            .get(&terminal_pl)
                            .cloned()
                            .map(|(s, q, o)| (s, q, Some(o)))
                            .unwrap_or_else(|| ("?".to_owned(), rule.crate_name.clone(), None));
                        if request.lean_certificate {
                            if let Some(term_occ) = terminal_occ {
                                transitive_lean.push((
                                    full_path,
                                    term_occ,
                                    format!(
                                        "{}:{} {} via {} -> {}",
                                        info.path,
                                        info.span.0,
                                        info.name,
                                        witness.join(" -> "),
                                        terminal_qualified
                                    ),
                                ));
                            }
                        }
                        transitive.push(TransitiveViolation {
                            path: info.path.clone(),
                            line: info.span.0,
                            item: info.name.clone(),
                            kind: info.kind.clone(),
                            witness,
                            terminal_site,
                            terminal_qualified,
                        });
                    }
                }
                transitive.sort();
                transitive.dedup();
            }

            lean_witnesses.push(LeanRuleWitness {
                direct: direct_lean,
                transitive: transitive_lean,
            });
            rule_reports.push(ArchRuleReport {
                rule: rule.clone(),
                allowed_uses: allowed_counts[idx],
                direct,
                transitive,
            });
        }

        let lean_certificate = if request.lean_certificate {
            Some(build_lean_certificate(
                &scan,
                &facts,
                &mut texts,
                &rust_unit_paths,
                &covered_set,
                &pl_info,
                &occ_spans,
                &occ_enclosing,
                &local_edges,
                &ext_by_occ,
                &request.rules,
                &lean_witnesses,
            ))
        } else {
            None
        };

        Ok(ArchReport {
            scan,
            verdict,
            strata,
            total_firings,
            total_rust_units,
            rustc_covered_units,
            uncovered_rust_units,
            rules: rule_reports,
            lean_certificate,
            notes,
        })
        })
    }
}

/// Render an [`ArchReport`] with exact coverage denominators, uncovered units,
/// direct violations, and transitive call-chain witnesses.
pub fn render_arch(report: &ArchReport, out: &mut Out<'_>) -> Result<()> {
    for note in &report.notes {
        out.line(format!("note: {note}"))?;
    }
    out.line(format!(
        "revision: {}  (Avalanche {:?}, {} strata, {} firings)",
        report.scan.label(),
        report.verdict,
        report.strata,
        report.total_firings
    ))?;
    out.line(format!(
        "coverage: {}/{} Rust units compiler-covered ({RESOLVER_RUSTC_V1_NAME})",
        report.rustc_covered_units, report.total_rust_units
    ))?;
    if !report.uncovered_rust_units.is_empty() {
        out.line(format!(
            "uncovered Rust units (unknown, {}): {}",
            report.uncovered_rust_units.len(),
            report.uncovered_rust_units.join(", ")
        ))?;
    }
    out.line(format!("boundary: {BOUNDARY}"))?;

    for r in &report.rules {
        out.line("")?;
        let status = if r.direct.is_empty() && r.transitive.is_empty() {
            if report.uncovered_rust_units.is_empty() {
                "CLEAN"
            } else {
                "NO VIOLATIONS IN COVERED UNITS (incomplete coverage)"
            }
        } else {
            "VIOLATIONS"
        };
        out.line(format!("rule: {}  -> {status}", r.rule.label()))?;
        out.line(format!(
            "  summary: {} allowed use(s), {} direct violation(s), {} transitive violation(s)",
            r.allowed_uses,
            r.direct.len(),
            r.transitive.len()
        ))?;
        if !r.direct.is_empty() {
            out.line(format!("  direct violations ({}):", r.direct.len()))?;
            for hit in &r.direct {
                out.line(format!(
                    "    {}:{}:{}  {} {}  spelled `{}` [{}] -> {} ({} in crate {})",
                    hit.path,
                    hit.line,
                    hit.column,
                    hit.enclosing_kind,
                    hit.enclosing_item,
                    hit.spelling,
                    hit.role,
                    hit.qualified,
                    hit.target_kind,
                    hit.crate_name
                ))?;
            }
        }
        if r.rule.transitive && !r.transitive.is_empty() {
            out.line(format!(
                "  transitive violations through disallowed code ({}):",
                r.transitive.len()
            ))?;
            for hit in &r.transitive {
                out.line(format!(
                    "    {}:{}  {} {}  via {} -> {} (at {})",
                    hit.path,
                    hit.line,
                    hit.kind,
                    hit.item,
                    hit.witness.join(" -> "),
                    hit.terminal_qualified,
                    hit.terminal_site
                ))?;
            }
        }
    }
    if let Some(cert) = &report.lean_certificate {
        out.line("")?;
        out.line("lean certificate (import CodeArchCert):")?;
        out.line(cert.trim_end())?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_allowed_respects_directory_and_file_boundaries() {
        let allow = vec!["src/importer".to_owned(), "src/mcp/".to_owned()];
        assert!(path_allowed("src/importer", &allow));
        assert!(path_allowed("src/importer/json.rs", &allow));
        assert!(path_allowed("./src/importer/json.rs", &allow));
        assert!(path_allowed("src/mcp/http.rs", &allow));
        assert!(!path_allowed("src/importer_evil.rs", &allow));
        assert!(!path_allowed("src/mcp_extra/http.rs", &allow));

        let file_allow = vec!["src/importer.rs".to_owned()];
        assert!(path_allowed("src/importer.rs", &file_allow));
        assert!(!path_allowed("src/importer.rs.bak", &file_allow));
        assert!(!path_allowed("src/app.rs", &file_allow));
        assert!(!path_allowed("src/app.rs", &[]));
    }

    #[test]
    fn symbol_matches_respects_path_segment_boundary() {
        assert!(symbol_matches("axum::serve", None));
        assert!(symbol_matches("axum::serve", Some("axum::serve")));
        assert!(symbol_matches(
            "axum::serve::with_graceful_shutdown",
            Some("axum::serve")
        ));
        assert!(!symbol_matches("axum::server", Some("axum::serve")));
        assert!(!symbol_matches(
            "axum::http::StatusCode",
            Some("axum::serve")
        ));
    }

    #[test]
    fn arch_rules_are_statically_weakly_acyclic() {
        let (rule_facts, rule_revs) = parse_arch_rules();
        assert_eq!(rule_revs.len(), 5);
        let report = analyze(&rule_facts, rule_revs.iter().copied()).expect("analyze arch rules");
        assert!(
            matches!(report.termination, TerminationVerdict::WeaklyAcyclic { .. }),
            "expected WeaklyAcyclic, got {:?}",
            report.termination
        );
    }
}
