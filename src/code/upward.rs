//! Declarative Avalanche upward compiler over stored `code` facts.
//!
//! Takes one catalogued revision (`--repo`, `--at`), projects only that scan's
//! structural relations from the `FactArchive`, derives transitive type
//! containment (`holds_target_direct`, `aliases_target_direct`, `holds_target`)
//! and UML relationships (`uml_composes`, `uml_uses`) using stratified positive
//! Avalanche rules (`triblespace_core::reactive`), and drops its execution
//! environment when the command returns.
//!
//! Nothing here parses source files, mutates the pile, or retains state across
//! calls. Coverage denominators (`rust-syn-v2` units and `rust-nav-v1`
//! bindings) and forgotten boundaries are always surfaced alongside results.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{bail, Result};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::reactive::analysis::{analyze, TerminationVerdict};
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::text;
use triblespace::core::reactive::{Environment, Progress};
use triblespace::prelude::*;

use super::operations::{read_facts, read_notes, select_scans, Code, Filter, ScanSummary, Texts};
use crate::code::{self, SpanValue, TextHandle};
use crate::out::Out;
use crate::schemas::code::{
    attrs as code_attrs, EXTRACTOR_RUST_SYN_V2, KIND_BINDING, KIND_DECLARATION, KIND_ITEM,
    KIND_OCCURRENCE, KIND_PLACEMENT, KIND_RESOLUTION, RESOLVER_RUST_NAV_V1,
};
use crate::storage::FactArchive;

/// Ephemeral derived vocabulary for Avalanche upward compilation over `code`.
///
/// Anchors minted with `trible genid` on 2026-12-09 (`target_type` minted
/// 2026-12-10: `A6A84A5D973F0F1C01DB8547D6C47E08`).
pub mod attrs {
    use super::*;

    attributes! {
        /// Scopes a scan to one upward-compilation run (`?scan @selected ?scope`).
        "7D532D316CFA7C958127F6061822C48D" as pub selected: inlineencodings::GenId;
        /// Target type name requested for containment analysis (`?scope @target_type ?type_text`).
        "A6A84A5D973F0F1C01DB8547D6C47E08" as pub target_type:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// A unit belonging to the selected scan (`?unit @unit_in_scope ?scope`).
        "89C5B11DF04831D589D1E47B84337E67" as pub unit_in_scope: inlineencodings::GenId;
        /// Geometric bridge: innermost placement enclosing an occurrence (`?pl @encloses_occ ?occ`).
        "4B6C3639874575C703C528D320399D06" as pub encloses_occ: inlineencodings::GenId;
        /// Geometric bridge: placement defining a declaration (`?pl @defines_decl ?decl`).
        "849EFB422322269A074A19CD7D9F91B6" as pub defines_decl: inlineencodings::GenId;
        /// Snapshot-verified binding validity in a specific scan (`?bind @binding_valid_in ?scan`).
        "06F98FD67E0548B99C5356B16B4D0C24" as pub binding_valid_in: inlineencodings::GenId;
        /// Resolved structural type edge (`?src_item @structural_type_edge ?dst_item`):
        /// `struct`/`enum`/`union` field or `type` alias referencing an in-revision type.
        "3766A79E831DB7B70FC220DF7C962169" as pub structural_type_edge: inlineencodings::GenId;
        /// Direct target type in a `struct`/`enum`/`union` field (`?item @holds_target_direct ?type_text`).
        "ADE8723D139E8B03AEF0C8CA0772DA73" as pub holds_target_direct:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Direct target type on a `type` alias RHS (`?item @aliases_target_direct ?type_text`).
        "B209A3B7736A5C9A5BBB88C57973739A" as pub aliases_target_direct:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Transitive target type containment through fields and/or type aliases (`?item @holds_target ?type_text`).
        "832C711135FA54EE8145CA34EB634E3E" as pub holds_target:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// UML composition edge (`?src_item @uml_composes ?dst_item`, field of struct/enum/union -> type).
        "A8545D8F224EB423F2220E2D5F266070" as pub uml_composes: inlineencodings::GenId;
        /// General non-field UML dependency (`?src_item @uml_uses ?dst_item`, e.g. impl/fn referencing a type).
        "E8B91F48F114E182BDF61E42BA572A97" as pub uml_uses: inlineencodings::GenId;
        /// Staged intermediate: placement in selected scan (`?pl @pl_in_scope ?scope`).
        "11538BB3E49F112F3D457B53573F11E5" as pub pl_in_scope: inlineencodings::GenId;
        /// Staged intermediate: resolved type occurrence -> declaration (`?occ @resolved_binds ?decl`).
        "EF7E04E17B30ECA1E318FF1B7D11E293" as pub resolved_binds: inlineencodings::GenId;
        /// Staged intermediate: declaration -> item in selected scan (`?decl @decl_item ?item`).
        "986CCE37DE693BFD187735955E230363" as pub decl_item: inlineencodings::GenId;
        /// Staged intermediate: item -> referenced in-revision type item (`?src @item_type_ref ?dst`).
        "634656ED82B2552D6E7FD5BF9EF8A922" as pub item_type_ref: inlineencodings::GenId;
    }
}

/// What every upward-compilation answer rests on and forgets.
pub const BOUNDARY: &str = "syntactic rust-syn-v2 + rust-nav-v1 only; forgets macro expansion, cfg, trait/method dispatch, and cross-crate definitions; retained vs ephemeral lifetime stays a human/review judgement";

/// Output of running the stratified Avalanche upward compiler over one scan.
pub struct CompiledScan {
    pub derived: TribleSet,
    pub verdict: TerminationVerdict,
    pub strata: usize,
    pub total_firings: usize,
    pub total_units: usize,
    pub v2_units: usize,
    pub nav_covered: bool,
}

/// Options for [`Code::structure`].
#[derive(Clone, Debug)]
pub struct StructureRequest {
    pub filter: Filter,
    /// Target type spellings (e.g. `BTreeMap`, `BTreeSet`, `MutexGuard`) to
    /// trace directly and transitively through struct/enum/union fields and
    /// `type` aliases.
    pub holds: Vec<String>,
    /// Optional repo-relative path prefix restricting displayed hits and UML edges.
    pub path_prefix: Option<String>,
    /// Include a Mermaid `classDiagram` of derived `uml_composes` and `uml_uses`.
    pub include_uml: bool,
    /// Maximum number of UML edges displayed per relation (`0` means unlimited).
    pub uml_limit: usize,
}

impl Default for StructureRequest {
    fn default() -> Self {
        Self {
            filter: Filter::default(),
            holds: Vec::new(),
            path_prefix: None,
            include_uml: false,
            uml_limit: 200,
        }
    }
}

/// One direct or transitive structural containment hit.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct ContainmentHit {
    pub path: String,
    pub item: String,
    pub kind: String,
    pub target_type: String,
    /// Shortest deterministic containment chain from this item to a direct
    /// holder (`[hop_1, ..., direct_holder]`); empty for direct hits.
    pub witness: Vec<String>,
}

/// One derived UML edge between two catalogued items.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub struct UmlEdge {
    pub src_path: String,
    pub src_name: String,
    pub src_kind: String,
    pub dst_path: String,
    pub dst_name: String,
    pub dst_kind: String,
}

/// Human- and machine-readable upward structure report for one revision.
#[derive(Clone, Debug)]
pub struct StructureReport {
    pub scan: ScanSummary,
    pub notes: Vec<String>,
    pub total_units: usize,
    pub v2_units: usize,
    pub nav_covered: bool,
    pub strata: usize,
    pub total_firings: usize,
    pub verdict_summary: String,
    pub holds: Vec<String>,
    pub path_prefix: Option<String>,
    pub include_uml: bool,
    pub uml_limit: usize,
    pub direct_fields: Vec<ContainmentHit>,
    pub direct_aliases: Vec<ContainmentHit>,
    pub transitive_only: Vec<ContainmentHit>,
    pub lexical_only_eliminated: Vec<(String, String, String)>,
    pub total_uml_composes: usize,
    pub total_uml_uses: usize,
    pub uml_composes: Vec<UmlEdge>,
    pub uml_uses: Vec<UmlEdge>,
}

fn contains_span(outer: (u64, u64, u64, u64), inner: (u64, u64, u64, u64)) -> bool {
    (outer.0, outer.1) <= (inner.0, inner.1) && (inner.2, inner.3) <= (outer.2, outer.3)
}

fn span_size(span: (u64, u64, u64, u64)) -> (u64, u64) {
    (
        span.2.saturating_sub(span.0),
        if span.2 == span.0 {
            span.3.saturating_sub(span.1)
        } else {
            u64::MAX
        },
    )
}

fn insert_edge(out: &mut TribleSet, s: Id, a: Id, o: Id) {
    let v: Inline<inlineencodings::GenId> = o.to_inline();
    out.insert(&Trible::force(&s, &a, &v));
}

fn insert_text_edge(out: &mut TribleSet, s: Id, a: Id, o: TextHandle) {
    out.insert(&Trible::force(&s, &a, &o));
}

/// Project only the structural facts needed for one scan from any `TriblePattern`
/// (either a full multi-revision `FactArchive` or a single-scan `TribleSet`),
/// together with the geometric `encloses_occ`/`defines_decl` and environmental
/// `binding_valid_in` bridges.
fn project_scan_inputs<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
) -> (TribleSet, usize, usize, bool) {
    let mut out = TribleSet::new();

    let units: BTreeSet<Id> =
        find!(u: Id, pattern!(facts, [{ scan @ code_attrs::holds: ?u }])).collect();
    let total_units = units.len();
    let mut v2_units = 0usize;

    let nav_covered = find!(
        mark: Id,
        pattern!(facts, [{ ?mark @
            metadata::tag: &KIND_RESOLUTION,
            code_attrs::scan: scan,
            code_attrs::resolver: &RESOLVER_RUST_NAV_V1,
        }])
    )
    .next()
    .is_some();

    let mut scan_paths: BTreeSet<TextHandle> = BTreeSet::new();
    let mut all_declared: BTreeSet<Id> = BTreeSet::new();
    let mut placements_by_unit: HashMap<Id, Vec<(Id, (u64, u64, u64, u64))>> = HashMap::new();
    let mut items_in_scan: BTreeSet<Id> = BTreeSet::new();

    for &unit in &units {
        insert_edge(&mut out, scan, code_attrs::holds.id(), unit);
        for (ext,) in find!((ext: Id), pattern!(facts, [{ unit @ code_attrs::extractor: ?ext }])) {
            insert_edge(&mut out, unit, code_attrs::extractor.id(), ext);
            if ext == EXTRACTOR_RUST_SYN_V2 {
                v2_units += 1;
            }
        }
        for (path_h,) in
            find!((path_h: TextHandle), pattern!(facts, [{ unit @ code_attrs::path: ?path_h }]))
        {
            scan_paths.insert(path_h);
        }
        for (nf,) in find!((nf: Id), pattern!(facts, [{ unit @ code_attrs::declares: ?nf }])) {
            all_declared.insert(nf);
        }

        let mut pls = Vec::new();
        for (pl, it, range) in find!(
            (pl: Id, it: Id, range: SpanValue),
            pattern!(facts, [{ ?pl @
                metadata::tag: &KIND_PLACEMENT,
                code_attrs::unit: unit,
                code_attrs::item: ?it,
                code_attrs::source_range: ?range,
            }])
        ) {
            insert_edge(&mut out, pl, code_attrs::unit.id(), unit);
            insert_edge(&mut out, pl, code_attrs::item.id(), it);
            items_in_scan.insert(it);
            pls.push((pl, code::span_parts(range)));
        }
        placements_by_unit.insert(unit, pls);
    }

    for &it in &items_in_scan {
        for (k,) in find!((k: TextHandle), pattern!(facts, [{ it @ code_attrs::kind: ?k }])) {
            insert_text_edge(&mut out, it, code_attrs::kind.id(), k);
        }
        for (ft,) in
            find!((ft: TextHandle), pattern!(facts, [{ it @ code_attrs::field_type: ?ft }]))
        {
            insert_text_edge(&mut out, it, code_attrs::field_type.id(), ft);
        }
        for (at,) in
            find!((at: TextHandle), pattern!(facts, [{ it @ code_attrs::alias_type: ?at }]))
        {
            insert_text_edge(&mut out, it, code_attrs::alias_type.id(), at);
        }
    }

    let role_def = code::text_handle("definition");
    let role_type = code::text_handle("type");
    let mut seen_decls: BTreeSet<Id> = BTreeSet::new();

    for (&unit, pls) in &placements_by_unit {
        for (occ, range, role) in find!(
            (occ: Id, range: SpanValue, role: TextHandle),
            pattern!(facts, [{ ?occ @
                metadata::tag: &KIND_OCCURRENCE,
                code_attrs::unit: unit,
                code_attrs::source_range: ?range,
                code_attrs::role: ?role,
            }])
        ) {
            if role != role_def && role != role_type {
                continue;
            }
            insert_text_edge(&mut out, occ, code_attrs::role.id(), role);
            let occ_span = code::span_parts(range);
            let enclosing_pl = pls
                .iter()
                .filter(|(_, pspan)| contains_span(*pspan, occ_span))
                .min_by_key(|(_, pspan)| span_size(*pspan))
                .map(|(pl, _)| *pl);

            if let Some(pl) = enclosing_pl {
                insert_edge(&mut out, pl, attrs::encloses_occ.id(), occ);
                for (decl,) in
                    find!((decl: Id), pattern!(facts, [{ occ @ code_attrs::binds: ?decl }]))
                {
                    insert_edge(&mut out, occ, code_attrs::binds.id(), decl);
                    seen_decls.insert(decl);
                    if role == role_def {
                        insert_edge(&mut out, pl, attrs::defines_decl.id(), decl);
                    }
                }
            }

            for (bind,) in find!(
                (bind: Id),
                pattern!(facts, [{ ?bind @ metadata::tag: &KIND_BINDING, code_attrs::occurrence: occ }])
            ) {
                let relies_ok =
                    find!(nf: Id, pattern!(facts, [{ bind @ code_attrs::relies: ?nf }]))
                        .all(|nf| all_declared.contains(&nf));
                let present_ok = find!(
                    p: TextHandle,
                    pattern!(facts, [{ bind @ code_attrs::present: ?p }])
                )
                .all(|p| scan_paths.contains(&p));
                let absent_ok = find!(
                    p: TextHandle,
                    pattern!(facts, [{ bind @ code_attrs::absent: ?p }])
                )
                .all(|p| !scan_paths.contains(&p));
                if relies_ok && present_ok && absent_ok {
                    insert_edge(&mut out, bind, attrs::binding_valid_in.id(), scan);
                    insert_edge(&mut out, bind, code_attrs::occurrence.id(), occ);
                    for (decl,) in
                        find!((decl: Id), pattern!(facts, [{ bind @ code_attrs::binds: ?decl }]))
                    {
                        insert_edge(&mut out, bind, code_attrs::binds.id(), decl);
                        seen_decls.insert(decl);
                        if role == role_def {
                            if let Some(pl) = enclosing_pl {
                                insert_edge(&mut out, pl, attrs::defines_decl.id(), decl);
                            }
                        }
                    }
                }
            }
        }
    }

    for &decl in &seen_decls {
        if exists!(
            (),
            pattern!(facts, [{ decl @ metadata::tag: &KIND_DECLARATION }])
        ) {
            insert_edge(&mut out, decl, metadata::tag.id(), KIND_DECLARATION);
        }
    }

    (out, total_units, v2_units, nav_covered)
}

fn parse_upward_rules() -> (TribleSet, Vec<Id>) {
    let mut aliases: Vec<(&str, Id)> = vec![
        ("holds", code_attrs::holds.id()),
        ("extractor", code_attrs::extractor.id()),
        ("unit", code_attrs::unit.id()),
        ("item", code_attrs::item.id()),
        ("kind", code_attrs::kind.id()),
        ("field_type", code_attrs::field_type.id()),
        ("alias_type", code_attrs::alias_type.id()),
        ("role", code_attrs::role.id()),
        ("binds", code_attrs::binds.id()),
        ("occurrence", code_attrs::occurrence.id()),
        ("tag", metadata::tag.id()),
        ("selected", attrs::selected.id()),
        ("target_type", attrs::target_type.id()),
        ("unit_in_scope", attrs::unit_in_scope.id()),
        ("pl_in_scope", attrs::pl_in_scope.id()),
        ("encloses_occ", attrs::encloses_occ.id()),
        ("defines_decl", attrs::defines_decl.id()),
        ("binding_valid_in", attrs::binding_valid_in.id()),
        ("resolved_binds", attrs::resolved_binds.id()),
        ("decl_item", attrs::decl_item.id()),
        ("item_type_ref", attrs::item_type_ref.id()),
        ("structural_type_edge", attrs::structural_type_edge.id()),
        ("holds_target_direct", attrs::holds_target_direct.id()),
        ("aliases_target_direct", attrs::aliases_target_direct.id()),
        ("holds_target", attrs::holds_target.id()),
        ("uml_composes", attrs::uml_composes.id()),
        ("uml_uses", attrs::uml_uses.id()),
    ];
    for var_name in [
        "scan",
        "scope",
        "u",
        "pl",
        "it",
        "k_field",
        "k_type",
        "k_use",
        "target",
        "v2",
        "rt",
        "kind_decl",
        "src",
        "dst",
        "occ",
        "decl",
        "bind",
        "outer",
        "inner",
    ] {
        aliases.push((var_name, *ufoid()));
    }

    let mut rule_src = String::new();
    let mut emit_rule = |literals: &[&str], matches: &[&str], emits: &[&str]| {
        let rid = *ufoid();
        rule_src.push_str(&format!("rule id\"{rid:x}\" {{\n  operation POSITIVE;\n"));
        for lit in literals {
            rule_src.push_str(&format!("  literal {lit};\n"));
        }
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

    let v2_lit = format!("?v2 genid(id\"{:x}\")", EXTRACTOR_RUST_SYN_V2);
    let kind_decl_lit = format!("?kind_decl genid(id\"{:x}\")", KIND_DECLARATION);

    // R1: Units in selected scan carrying the rust-syn-v2 coverage mark.
    emit_rule(
        &[&v2_lit],
        &[
            "(?scan @selected ?scope)",
            "(?scan @holds ?u)",
            "(?u @extractor ?v2)",
        ],
        &["(?u @unit_in_scope ?scope)"],
    );

    // R2: Placements in selected scan.
    emit_rule(
        &[],
        &["(?u @unit_in_scope ?scope)", "(?pl @unit ?u)"],
        &["(?pl @pl_in_scope ?scope)"],
    );

    // R3a/b: Collapse own-file binds and scan-valid KIND_BINDING for `role: "type"`.
    emit_rule(
        &["?rt utf8(\"type\")"],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @encloses_occ ?occ)",
            "(?occ @role ?rt)",
            "(?occ @binds ?decl)",
        ],
        &["(?occ @resolved_binds ?decl)"],
    );
    emit_rule(
        &["?rt utf8(\"type\")"],
        &[
            "(?scan @selected ?scope)",
            "(?bind @binding_valid_in ?scan)",
            "(?bind @occurrence ?occ)",
            "(?occ @role ?rt)",
            "(?bind @binds ?decl)",
        ],
        &["(?occ @resolved_binds ?decl)"],
    );

    // R4: Map each in-scan KIND_DECLARATION to its defining KIND_ITEM.
    emit_rule(
        &[&kind_decl_lit],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @defines_decl ?decl)",
            "(?decl @tag ?kind_decl)",
            "(?pl @item ?dst)",
        ],
        &["(?decl @decl_item ?dst)"],
    );

    // R5: Item-to-item type reference across the selected scan.
    emit_rule(
        &[],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @item ?src)",
            "(?pl @encloses_occ ?occ)",
            "(?occ @resolved_binds ?decl)",
            "(?decl @decl_item ?dst)",
        ],
        &["(?src @item_type_ref ?dst)"],
    );

    // R6/R7/R8: Classify item_type_ref by source item kind into UML composition,
    // structural alias/field containment, and non-field uses.
    emit_rule(
        &[
            "?k_field utf8(\"struct\")",
            "?k_field utf8(\"enum\")",
            "?k_field utf8(\"union\")",
        ],
        &["(?src @item_type_ref ?dst)", "(?src @kind ?k_field)"],
        &[
            "(?src @structural_type_edge ?dst)",
            "(?src @uml_composes ?dst)",
        ],
    );
    emit_rule(
        &["?k_type utf8(\"type\")"],
        &["(?src @item_type_ref ?dst)", "(?src @kind ?k_type)"],
        &["(?src @structural_type_edge ?dst)"],
    );
    emit_rule(
        &["?k_use utf8(\"fn\")", "?k_use utf8(\"impl\")"],
        &["(?src @item_type_ref ?dst)", "(?src @kind ?k_use)"],
        &["(?src @uml_uses ?dst)"],
    );

    // R9a: Direct requested target type in struct/enum/union fields.
    emit_rule(
        &[
            "?k_field utf8(\"struct\")",
            "?k_field utf8(\"enum\")",
            "?k_field utf8(\"union\")",
        ],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?scope @target_type ?target)",
            "(?pl @item ?it)",
            "(?it @kind ?k_field)",
            "(?it @field_type ?target)",
        ],
        &["(?it @holds_target_direct ?target)"],
    );

    // R9b: Direct requested target type on type alias RHS.
    emit_rule(
        &["?k_type utf8(\"type\")"],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?scope @target_type ?target)",
            "(?pl @item ?it)",
            "(?it @kind ?k_type)",
            "(?it @alias_type ?target)",
        ],
        &["(?it @aliases_target_direct ?target)"],
    );

    // R10: Transitive target-type containment across fields and type aliases.
    emit_rule(
        &[],
        &["(?it @holds_target_direct ?target)"],
        &["(?it @holds_target ?target)"],
    );
    emit_rule(
        &[],
        &["(?it @aliases_target_direct ?target)"],
        &["(?it @holds_target ?target)"],
    );
    emit_rule(
        &[],
        &[
            "(?outer @structural_type_edge ?inner)",
            "(?inner @holds_target ?target)",
        ],
        &["(?outer @holds_target ?target)"],
    );

    let mut header = String::new();
    for (name, id) in &aliases {
        header.push_str(&format!("alias {name} = id\"{id:x}\";\n"));
    }
    let source = format!("{header}{rule_src}");
    let fragment = text::parse(source.into_bytes().into()).expect("parse static upward rules");
    let (_, facts, _, _) = fragment.into_parts();
    let revisions: Vec<Id> = find!(
        rev: Id,
        pattern!(&facts, [{ ?rev @ r::operation: r::POSITIVE }])
    )
    .collect();
    (facts, revisions)
}

/// Compile one catalogued scan upward using stratified positive Avalanche rules.
///
/// Generic over any `TriblePattern` (`FactArchive` from a live pile or an
/// in-memory `TribleSet` in tests). `target_types` are injected as pure data
/// facts (`?scope @target_type ?handle`) rather than interpolated into rule text.
pub fn compile_scan<P: TriblePattern + ?Sized>(
    facts: &P,
    scan: Id,
    target_types: &[String],
) -> Result<CompiledScan> {
    let (scan_inputs, total_units, v2_units, nav_covered) = project_scan_inputs(facts, scan);
    let (rule_facts, rule_revs) = parse_upward_rules();
    let report = analyze(&rule_facts, rule_revs.iter().copied())
        .map_err(|err| anyhow::anyhow!("static analysis of upward rules failed: {err:?}"))?;
    let verdict = report.termination.clone();

    let scope = *ufoid();
    let mut scope_facts = TribleSet::new();
    insert_edge(&mut scope_facts, scan, attrs::selected.id(), scope);
    for target in target_types {
        if !target.is_empty() {
            insert_text_edge(
                &mut scope_facts,
                scope,
                attrs::target_type.id(),
                code::text_handle(target),
            );
        }
    }

    let mut env = Environment::new();
    env.extend(&scan_inputs);
    env.extend(&rule_facts);
    env.extend(&scope_facts);

    env.select(rule_revs.iter().copied());
    let advance = env
        .advance(10_000_000)
        .map_err(|err| anyhow::anyhow!("upward compiler failed: {err:?}"))?;
    if advance.progress != Progress::Quiescent {
        bail!("upward compiler did not reach quiescence within firing budget");
    }
    let total_firings = advance.firings.len();

    Ok(CompiledScan {
        derived: env.facts().clone(),
        verdict,
        strata: report.strata.len(),
        total_firings,
        total_units,
        v2_units,
        nav_covered,
    })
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

fn matches_prefix(path: &str, prefix: Option<&str>) -> bool {
    match prefix {
        Some(p) if !p.is_empty() => path.starts_with(p),
        _ => true,
    }
}

fn describe_items(
    facts: &FactArchive,
    texts: &mut Texts<'_>,
    scan: Id,
    items: &BTreeSet<Id>,
) -> BTreeMap<Id, (String, String, String)> {
    let mut out = BTreeMap::new();
    if items.is_empty() {
        return out;
    }
    let units: BTreeSet<Id> =
        find!(u: Id, pattern!(facts, [{ scan @ code_attrs::holds: ?u }])).collect();
    let mut unit_paths: HashMap<Id, String> = HashMap::new();
    for &u in &units {
        if let Some((path_h,)) =
            find!((path_h: TextHandle), pattern!(facts, [{ u @ code_attrs::path: ?path_h }])).next()
        {
            unit_paths.insert(u, texts.get(path_h).unwrap_or_else(|_| "?".to_owned()));
        }
    }
    for &it in items {
        let name = find!(
            h: TextHandle,
            pattern!(facts, [{ it @ metadata::name: ?h }])
        )
        .next()
        .and_then(|h| texts.get(h).ok())
        .unwrap_or_else(|| "<anon>".to_owned());
        let kind = find!(
            h: TextHandle,
            pattern!(facts, [{ it @ code_attrs::kind: ?h }])
        )
        .next()
        .and_then(|h| texts.get(h).ok())
        .unwrap_or_else(|| "?".to_owned());
        let path = find!(
            u: Id,
            pattern!(facts, [{ _?pl @ metadata::tag: &KIND_PLACEMENT, code_attrs::item: it, code_attrs::unit: ?u }])
        )
        .filter_map(|u| unit_paths.get(&u).cloned())
        .min()
        .unwrap_or_else(|| "?".to_owned());
        out.insert(it, (path, name, kind));
    }
    out
}

impl Code {
    /// Run the declarative Avalanche upward compiler on one catalogued revision.
    pub fn structure(&self, request: &StructureRequest) -> Result<StructureReport> {
        self.with_operation(|code| {
            let observed = code.observe()?;
            let (facts, unread) = read_facts(&observed)?;
            let mut texts = Texts::new(observed.snapshot());
            let scan = one_scan(&facts, &mut texts, &request.filter)?;
            let notes = read_notes(&unread, &[]);

            let holds: Vec<String> = request
                .holds
                .iter()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect::<BTreeSet<_>>()
                .into_iter()
                .collect();

            let compiled = compile_scan(&facts, scan.id, &holds)?;
            if !holds.is_empty() && compiled.v2_units == 0 {
                bail!(
                    "scan {} has 0/{} rust-syn-v2 units; re-ingest with `code ingest` before running structural `--holds` containment",
                    scan.label(),
                    compiled.total_units
                );
            }

            let target_text_by_handle: HashMap<TextHandle, String> = holds
                .iter()
                .map(|t| (code::text_handle(t), t.clone()))
                .collect();

            let raw_direct_fields: Vec<(Id, TextHandle)> = find!(
                (it: Id, t: TextHandle),
                pattern!(&compiled.derived, [{ ?it @ attrs::holds_target_direct: ?t }])
            )
            .collect();
            let raw_direct_aliases: Vec<(Id, TextHandle)> = find!(
                (it: Id, t: TextHandle),
                pattern!(&compiled.derived, [{ ?it @ attrs::aliases_target_direct: ?t }])
            )
            .collect();
            let raw_all_holds: Vec<(Id, TextHandle)> = find!(
                (it: Id, t: TextHandle),
                pattern!(&compiled.derived, [{ ?it @ attrs::holds_target: ?t }])
            )
            .collect();
            let raw_structural_edges: Vec<(Id, Id)> = find!(
                (src: Id, dst: Id),
                pattern!(&compiled.derived, [{ ?src @ attrs::structural_type_edge: ?dst }])
            )
            .collect();
            let raw_composes: Vec<(Id, Id)> = find!(
                (src: Id, dst: Id),
                pattern!(&compiled.derived, [{ ?src @ attrs::uml_composes: ?dst }])
            )
            .collect();
            let raw_uses: Vec<(Id, Id)> = find!(
                (src: Id, dst: Id),
                pattern!(&compiled.derived, [{ ?src @ attrs::uml_uses: ?dst }])
            )
            .collect();

            // Lexical-only comparison for requested targets (struct/enum/union/type mentions).
            let mut raw_lexical: Vec<(Id, TextHandle)> = Vec::new();
            if !holds.is_empty() {
                let kind_handles = [
                    code::text_handle("struct"),
                    code::text_handle("enum"),
                    code::text_handle("union"),
                    code::text_handle("type"),
                ];
                let units_in_scan: Vec<Id> =
                    find!(u: Id, pattern!(&facts, [{ scan.id @ code_attrs::holds: ?u }]))
                        .collect();
                let mut scan_items: BTreeSet<Id> = BTreeSet::new();
                for u in units_in_scan {
                    for it in find!(
                        it: Id,
                        pattern!(&facts, [{ _?pl @ metadata::tag: &KIND_PLACEMENT, code_attrs::unit: u, code_attrs::item: ?it }])
                    ) {
                        scan_items.insert(it);
                    }
                }
                for &target_h in target_text_by_handle.keys() {
                    for &kh in &kind_handles {
                        for it in find!(
                            it: Id,
                            pattern!(&facts, [{ ?it @ metadata::tag: &KIND_ITEM, code_attrs::kind: kh, code_attrs::mentions: target_h }])
                        ) {
                            if scan_items.contains(&it) {
                                raw_lexical.push((it, target_h));
                            }
                        }
                    }
                }
            }

            let mut needed_items: BTreeSet<Id> = BTreeSet::new();
            for &(it, _) in raw_direct_fields
                .iter()
                .chain(&raw_direct_aliases)
                .chain(&raw_all_holds)
                .chain(&raw_lexical)
            {
                needed_items.insert(it);
            }
            if request.include_uml {
                for &(s, d) in raw_composes.iter().chain(&raw_uses) {
                    needed_items.insert(s);
                    needed_items.insert(d);
                }
            }
            let info = describe_items(&facts, &mut texts, scan.id, &needed_items);
            let prefix = request.path_prefix.as_deref();

            let direct_field_set: BTreeSet<(Id, TextHandle)> =
                raw_direct_fields.iter().copied().collect();
            let direct_alias_set: BTreeSet<(Id, TextHandle)> =
                raw_direct_aliases.iter().copied().collect();
            let structural_set: BTreeSet<(Id, TextHandle)> =
                raw_all_holds.iter().copied().collect();

            let mut structural_adj: HashMap<Id, Vec<Id>> = HashMap::new();
            for &(src, dst) in &raw_structural_edges {
                structural_adj.entry(src).or_default().push(dst);
            }
            for neighbors in structural_adj.values_mut() {
                neighbors.sort_by(|a, b| {
                    let ka = info
                        .get(a)
                        .map(|(p, n, _)| (p.as_str(), n.as_str()))
                        .unwrap_or(("", ""));
                    let kb = info
                        .get(b)
                        .map(|(p, n, _)| (p.as_str(), n.as_str()))
                        .unwrap_or(("", ""));
                    ka.cmp(&kb).then_with(|| a.cmp(b))
                });
                neighbors.dedup();
            }

            let to_hit = |(it, th): (Id, TextHandle), witness: Vec<String>| -> Option<ContainmentHit> {
                let (path, item, kind) = info.get(&it)?;
                if !matches_prefix(path, prefix) {
                    return None;
                }
                let target_type = target_text_by_handle
                    .get(&th)
                    .cloned()
                    .unwrap_or_else(|| "?".to_owned());
                Some(ContainmentHit {
                    path: path.clone(),
                    item: item.clone(),
                    kind: kind.clone(),
                    target_type,
                    witness,
                })
            };

            let mut direct_fields: Vec<ContainmentHit> = direct_field_set
                .iter()
                .copied()
                .filter_map(|pair| to_hit(pair, Vec::new()))
                .collect();
            direct_fields.sort();
            direct_fields.dedup();

            let mut direct_aliases: Vec<ContainmentHit> = direct_alias_set
                .iter()
                .copied()
                .filter_map(|pair| to_hit(pair, Vec::new()))
                .collect();
            direct_aliases.sort();
            direct_aliases.dedup();

            let mut transitive_only: Vec<ContainmentHit> = structural_set
                .iter()
                .copied()
                .filter(|pair| !direct_field_set.contains(pair) && !direct_alias_set.contains(pair))
                .filter_map(|pair| {
                    let witness = shortest_witness(
                        pair.0,
                        pair.1,
                        &structural_adj,
                        &direct_field_set,
                        &direct_alias_set,
                        &info,
                    );
                    to_hit(pair, witness)
                })
                .collect();
            transitive_only.sort();
            transitive_only.dedup();

            let mut lexical_only_eliminated: Vec<(String, String, String)> = raw_lexical
                .into_iter()
                .filter(|pair| !structural_set.contains(pair))
                .filter_map(|(it, th)| {
                    let (path, item, _) = info.get(&it)?;
                    if !matches_prefix(path, prefix) {
                        return None;
                    }
                    let target_type = target_text_by_handle
                        .get(&th)
                        .cloned()
                        .unwrap_or_else(|| "?".to_owned());
                    Some((path.clone(), item.clone(), target_type))
                })
                .collect();
            lexical_only_eliminated.sort();
            lexical_only_eliminated.dedup();

            let (total_uml_composes, uml_composes, total_uml_uses, uml_uses) =
                if request.include_uml {
                    let to_edge = |(s, d): (Id, Id)| -> Option<UmlEdge> {
                        let (sp, sn, sk) = info.get(&s)?;
                        let (dp, dn, dk) = info.get(&d)?;
                        if !matches_prefix(sp, prefix) && !matches_prefix(dp, prefix) {
                            return None;
                        }
                        Some(UmlEdge {
                            src_path: sp.clone(),
                            src_name: sn.clone(),
                            src_kind: sk.clone(),
                            dst_path: dp.clone(),
                            dst_name: dn.clone(),
                            dst_kind: dk.clone(),
                        })
                    };
                    let mut composes: Vec<UmlEdge> =
                        raw_composes.into_iter().filter_map(&to_edge).collect();
                    composes.sort();
                    composes.dedup();
                    let total_c = composes.len();
                    if request.uml_limit > 0 && composes.len() > request.uml_limit {
                        composes.truncate(request.uml_limit);
                    }

                    let mut uses: Vec<UmlEdge> =
                        raw_uses.into_iter().filter_map(&to_edge).collect();
                    uses.sort();
                    uses.dedup();
                    let total_u = uses.len();
                    if request.uml_limit > 0 && uses.len() > request.uml_limit {
                        uses.truncate(request.uml_limit);
                    }
                    (total_c, composes, total_u, uses)
                } else {
                    (raw_composes.len(), Vec::new(), raw_uses.len(), Vec::new())
                };

            let verdict_summary = match &compiled.verdict {
                TerminationVerdict::WeaklyAcyclic {
                    max_construct_rank, ..
                } => format!("weakly-acyclic (rank {max_construct_rank})"),
                TerminationVerdict::PotentialAvalanche { .. } => "potential-avalanche".to_owned(),
                TerminationVerdict::DynamicProgram { .. } => "dynamic-program".to_owned(),
            };

            Ok(StructureReport {
                scan,
                notes,
                total_units: compiled.total_units,
                v2_units: compiled.v2_units,
                nav_covered: compiled.nav_covered,
                strata: compiled.strata,
                total_firings: compiled.total_firings,
                verdict_summary,
                holds,
                path_prefix: request.path_prefix.clone(),
                include_uml: request.include_uml,
                uml_limit: request.uml_limit,
                direct_fields,
                direct_aliases,
                transitive_only,
                lexical_only_eliminated,
                total_uml_composes,
                total_uml_uses,
                uml_composes,
                uml_uses,
            })
        })
    }
}

fn mermaid_node_id(path: &str, name: &str) -> String {
    let mut out = String::from("n_");
    for ch in path.chars().chain("::".chars()).chain(name.chars()) {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    out
}

/// Render a [`StructureReport`] for CLI and MCP output.
pub fn render_structure(report: &StructureReport, out: &mut Out<'_>) -> Result<()> {
    out.notes(&report.notes)?;
    out.line(format!(
        "structure {} ({}/{} rust-syn-v2 units · rust-nav-v1 {} · Avalanche {} strata / {} firings · {})",
        report.scan.label(),
        report.v2_units,
        report.total_units,
        if report.nav_covered { "covered" } else { "absent" },
        report.strata,
        report.total_firings,
        report.verdict_summary,
    ))?;
    if let Some(prefix) = &report.path_prefix {
        out.line(format!("  path filter: {prefix}"))?;
    }
    if report.v2_units < report.total_units {
        out.line(format!(
            "  warning: only {}/{} units carry rust-syn-v2; remaining units lack field_type/alias_type facts",
            report.v2_units, report.total_units
        ))?;
    }
    if !report.nav_covered {
        out.line("  note: scan lacks rust-nav-v1 coverage mark; transitive and UML edges are unavailable")?;
    }

    if !report.holds.is_empty() {
        out.line(format!("  targets: {}", report.holds.join(", ")))?;
        out.line(format!(
            "  direct field_type: {} · direct alias_type: {} · transitive-only: {} · lexical-only eliminated: {}",
            report.direct_fields.len(),
            report.direct_aliases.len(),
            report.transitive_only.len(),
            report.lexical_only_eliminated.len(),
        ))?;
        if !report.direct_fields.is_empty() {
            out.line("direct field_type:")?;
            for h in &report.direct_fields {
                out.line(format!(
                    "  {} :: {} ({}) -> {}",
                    h.path, h.item, h.kind, h.target_type
                ))?;
            }
        }
        if !report.direct_aliases.is_empty() {
            out.line("direct alias_type:")?;
            for h in &report.direct_aliases {
                out.line(format!(
                    "  {} :: {} ({}) -> {}",
                    h.path, h.item, h.kind, h.target_type
                ))?;
            }
        }
        if !report.transitive_only.is_empty() {
            out.line("transitive-only:")?;
            for h in &report.transitive_only {
                if h.witness.is_empty() {
                    out.line(format!(
                        "  {} :: {} ({}) -> {}",
                        h.path, h.item, h.kind, h.target_type
                    ))?;
                } else {
                    out.line(format!(
                        "  {} :: {} ({}) -> {}  [via {}]",
                        h.path,
                        h.item,
                        h.kind,
                        h.target_type,
                        h.witness.join(" -> ")
                    ))?;
                }
            }
        }
        if !report.lexical_only_eliminated.is_empty() {
            out.line("lexical-only mentions eliminated:")?;
            for (path, item, target) in &report.lexical_only_eliminated {
                out.line(format!("  {path} :: {item} (mentions {target})"))?;
            }
        }
    }

    out.line(format!(
        "uml edges: {} composes (*--) · {} uses (..>)",
        report.total_uml_composes, report.total_uml_uses
    ))?;

    if report.include_uml {
        if report.uml_composes.len() < report.total_uml_composes
            || report.uml_uses.len() < report.total_uml_uses
        {
            out.line(format!(
                "  showing {}/{} composes and {}/{} uses (narrow with --path or raise --limit)",
                report.uml_composes.len(),
                report.total_uml_composes,
                report.uml_uses.len(),
                report.total_uml_uses,
            ))?;
        }
        out.line("```mermaid")?;
        out.line("classDiagram")?;
        let mut nodes: BTreeMap<String, String> = BTreeMap::new();
        for e in report.uml_composes.iter().chain(&report.uml_uses) {
            nodes
                .entry(mermaid_node_id(&e.src_path, &e.src_name))
                .or_insert_with(|| format!("{} :: {}", e.src_path, e.src_name));
            nodes
                .entry(mermaid_node_id(&e.dst_path, &e.dst_name))
                .or_insert_with(|| format!("{} :: {}", e.dst_path, e.dst_name));
        }
        for (id, label) in &nodes {
            out.line(format!("  class {id}[\"{label}\"]"))?;
        }
        for e in &report.uml_composes {
            out.line(format!(
                "  {} *-- {}",
                mermaid_node_id(&e.src_path, &e.src_name),
                mermaid_node_id(&e.dst_path, &e.dst_name),
            ))?;
        }
        for e in &report.uml_uses {
            out.line(format!(
                "  {} ..> {}",
                mermaid_node_id(&e.src_path, &e.src_name),
                mermaid_node_id(&e.dst_path, &e.dst_name),
            ))?;
        }
        out.line("```")?;
    }

    out.line(format!("boundary: {BOUNDARY}"))
}

/// Shortest deterministic containment chain from `start` through
/// `structural_type_edge` to a direct field/alias holder of `target`.
fn shortest_witness(
    start: Id,
    target: TextHandle,
    adj: &HashMap<Id, Vec<Id>>,
    direct_fields: &BTreeSet<(Id, TextHandle)>,
    direct_aliases: &BTreeSet<(Id, TextHandle)>,
    info: &BTreeMap<Id, (String, String, String)>,
) -> Vec<String> {
    use std::collections::VecDeque;

    let mut visited: BTreeSet<Id> = BTreeSet::new();
    let mut parent: HashMap<Id, Id> = HashMap::new();
    let mut queue: VecDeque<Id> = VecDeque::new();
    visited.insert(start);
    queue.push_back(start);

    let mut found = None;
    'bfs: while let Some(node) = queue.pop_front() {
        let Some(neighbors) = adj.get(&node) else {
            continue;
        };
        for &next in neighbors {
            if !visited.insert(next) {
                continue;
            }
            parent.insert(next, node);
            if direct_fields.contains(&(next, target)) || direct_aliases.contains(&(next, target)) {
                found = Some(next);
                break 'bfs;
            }
            queue.push_back(next);
        }
    }

    let Some(mut cur) = found else {
        return Vec::new();
    };
    let mut chain_ids = Vec::new();
    while cur != start {
        chain_ids.push(cur);
        cur = parent[&cur];
    }
    chain_ids.reverse();

    let mut prev_path = info.get(&start).map(|(p, _, _)| p.as_str()).unwrap_or("");
    let mut labels = Vec::with_capacity(chain_ids.len());
    for id in chain_ids {
        if let Some((path, name, _)) = info.get(&id) {
            if path.as_str() == prev_path {
                labels.push(name.clone());
            } else {
                labels.push(format!("{path}::{name}"));
                prev_path = path.as_str();
            }
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::id::ufoid;

    #[test]
    fn shortest_witness_prefers_shorter_path_and_handles_cycles() {
        let target = code::text_handle("BTreeMap");
        let outer = *ufoid();
        let cyc = *ufoid();
        let mid_a = *ufoid();
        let mid_b = *ufoid();
        let direct = *ufoid();
        let deep_leaf = *ufoid();

        let mut info = BTreeMap::new();
        info.insert(outer, ("src/a.rs".into(), "Outer".into(), "struct".into()));
        info.insert(cyc, ("src/a.rs".into(), "Cycle".into(), "struct".into()));
        info.insert(mid_a, ("src/a.rs".into(), "MidA".into(), "struct".into()));
        info.insert(mid_b, ("src/b.rs".into(), "MidB".into(), "struct".into()));
        info.insert(
            direct,
            ("src/b.rs".into(), "Direct".into(), "struct".into()),
        );
        info.insert(
            deep_leaf,
            ("src/b.rs".into(), "DeepLeaf".into(), "struct".into()),
        );

        let mut adj: HashMap<Id, Vec<Id>> = HashMap::new();
        // Cycle outer <-> cyc, 3-hop path outer -> mid_a -> mid_b -> deep_leaf,
        // and 2-hop path outer -> mid_a -> direct.
        adj.insert(outer, vec![cyc, mid_a]);
        adj.insert(cyc, vec![outer]);
        adj.insert(mid_a, vec![direct, mid_b]);
        adj.insert(mid_b, vec![deep_leaf]);

        let direct_fields = BTreeSet::from([(direct, target), (deep_leaf, target)]);
        let direct_aliases = BTreeSet::new();

        let witness = shortest_witness(outer, target, &adj, &direct_fields, &direct_aliases, &info);
        assert_eq!(witness, vec!["MidA", "src/b.rs::Direct"]);

        // Without direct, finds the 3-hop path across files cleanly.
        let deep_only = BTreeSet::from([(deep_leaf, target)]);
        let deep_witness =
            shortest_witness(outer, target, &adj, &deep_only, &direct_aliases, &info);
        assert_eq!(deep_witness, vec!["MidA", "src/b.rs::MidB", "DeepLeaf"]);
    }
}
