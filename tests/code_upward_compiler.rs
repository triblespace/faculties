//! Executable upward-compiler experiment over ingested `code` facts (`89df474a`).
//!
//! Uses pure Copy-only Avalanche (`triblespace::core::reactive`) rules parsed
//! with `reactive::text::parse` directly over real `rust-syn-v1` + `rust-nav-v1`
//! facts staged by `code::unit_fragment` and `code::navigate::store::stage_scan`.
//!
//! Three things are measured directly:
//! 1. **Tier 1 (zero schema changes):** module/unit dependency graph, transitive
//!    reachability, cyclic module detection (making the positive-monotone
//!    inequality boundary `diff_unit` explicit), unresolved/forgotten occurrence
//!    surfacing, and lexical `BTree*` struct candidate surfacing (including the
//!    honest alias miss on `HiddenBTree`).
//! 2. **Tier 2 (one geometric `encloses`/`defines` bridge from `source_range`):**
//!    item-level UML structural graph (`struct`/`enum`/`trait`/`impl`, forgetting
//!    function bodies), cyclic type detection, Mermaid `classDiagram` rendering,
//!    and an explicit Forgotten & Unresolved Boundary report (`590f8b20`).
//! 3. **Multi-revision `KIND_BINDING` soundness boundary:** proves concretely
//!    that `attrs::absent` requires a scan-validity check outside positive
//!    monotone Avalanche, and that gating `KIND_BINDING` on `binding_valid_in`
//!    restores exact per-revision soundness when two revisions share one pile.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use faculties::code::{self, extract, navigate};
use faculties::schemas::code::{
    attrs, Language, KIND_BINDING, KIND_DECLARATION, KIND_OCCURRENCE, KIND_PLACEMENT, KIND_UNIT,
};
use triblespace::core::blob::{MemoryBlobStore, MemoryBlobStoreSnapshot};
use triblespace::core::metadata;
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::text;
use triblespace::core::reactive::{Environment, Progress};
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};
use triblespace::prelude::*;

/// Derived upward-compiler attributes minted with `trible genid` on 2026-12-09.
mod upward {
    use super::*;

    attributes! {
        /// Scopes a scan to one upward-compilation run (`?scan @selected ?scope`).
        "7D532D316CFA7C958127F6061822C48D" as selected: inlineencodings::GenId;
        /// A unit belonging to the selected scan (`?unit @unit_in_scope ?scope`).
        "89C5B11DF04831D589D1E47B84337E67" as unit_in_scope: inlineencodings::GenId;
        /// Direct unit-to-unit reference (`?u1 @unit_dep ?u2`), including intra-unit.
        "D0CAB089392C0512C02D8EF66C2C32C5" as unit_dep: inlineencodings::GenId;
        /// Explicit inequality witness (`?a @diff_entity ?b` for `a != b`),
        /// required outside positive Avalanche because monotone rules join on equality.
        "EB30D7A8AEF03F3E52ED779A5DE04BF7" as diff_entity: inlineencodings::GenId;
        /// Cross-unit dependency (`?u1 @cross_unit_dep ?u2` with `u1 != u2`).
        "ECA85BDE84FE2F85BEBAF5506FEE0897" as cross_unit_dep: inlineencodings::GenId;
        /// Transitive cross-unit reachability (`?u1 @unit_reaches ?u2`).
        "75D2B2BFB90275AF1F2A4981453C26C0" as unit_reaches: inlineencodings::GenId;
        /// Unit participating in a cross-unit dependency cycle (`?u @unit_in_cycle ?u`).
        "E29D04672A7FDA91C0EEEECC5C575AFC" as unit_in_cycle: inlineencodings::GenId;
        /// Unresolved occurrence reason observed inside a unit (`?u @unit_unresolved ?reason`).
        "ED09C4F12D09B38B58C3C5DCC499059E" as unit_unresolved:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Lexical `BTreeMap`/`BTreeSet` struct candidate (`?item @btree_candidate ?unit`).
        "193275167CB34545E84CDCD579565E7C" as btree_candidate: inlineencodings::GenId;
        /// Geometric bridge: innermost placement enclosing an occurrence (`?pl @encloses_occ ?occ`).
        "4B6C3639874575C703C528D320399D06" as encloses_occ: inlineencodings::GenId;
        /// Geometric bridge: placement defining a declaration (`?pl @defines_decl ?decl`).
        "849EFB422322269A074A19CD7D9F91B6" as defines_decl: inlineencodings::GenId;
        /// Item-level UML dependency (`?src_item @uml_depends_on ?dst_item`).
        "4A19647B8D75BF666A07C3398E4AA5B2" as uml_depends_on: inlineencodings::GenId;
        /// Cross-item UML dependency (`?src_item @uml_cross_dep ?dst_item`, `src != dst`).
        "0A0A7876564ED400FD5E51A6B26D0FEA" as uml_cross_dep: inlineencodings::GenId;
        /// Transitive item-level UML reachability (`?a @uml_reaches ?b`).
        "61BE70640C3AB189603016B80CDD2BCA" as uml_reaches: inlineencodings::GenId;
        /// Item participating in a structural UML cycle (`?a @uml_in_cycle ?a`).
        "4EAA9AA6FC9C003BE58AD37C2658F36B" as uml_in_cycle: inlineencodings::GenId;
        /// Snapshot-verified binding validity in a specific scan (`?bind @binding_valid_in ?scan`).
        "06F98FD67E0548B99C5356B16B4D0C24" as binding_valid_in: inlineencodings::GenId;
    }
}

struct StagedScan {
    scan: Id,
    facts: TribleSet,
    blobs: MemoryBlobStore,
}

fn stage_fixture(repo: &str, commit: &str, files: &[(&str, &str)]) -> StagedScan {
    let mut staged = Fragment::empty();
    let repo_h = staged.put::<blobencodings::UTF8String, _>(repo.to_owned());
    let commit_h = staged.put::<blobencodings::UTF8String, _>(commit.to_owned());
    let scan_core = code::scan_core(repo_h, commit_h);
    let scan = scan_core.root().expect("scan root");
    staged += scan_core;

    let mut sources: Vec<(String, Vec<u8>)> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.as_bytes().to_vec()))
        .collect();
    sources.retain(|(path, _)| Language::of_path(path).is_some());
    sources.sort();

    let mut units = HashMap::new();
    for (path, bytes) in &sources {
        let language = Language::of_path(path).expect("supported language");
        let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
        let (fragment, unit) = code::unit_fragment(repo, path, language, bytes, &extracted);
        staged += fragment;
        staged += code::scan_holds(scan, unit);
        units.insert(path.clone(), unit);
    }

    navigate::store::stage_scan(
        scan,
        &sources,
        &units,
        &navigate::store::Fresh,
        |fragment| {
            staged += fragment;
            Ok(())
        },
    )
    .expect("stage scan bindings");

    let (_, facts, _, blobs) = staged.into_parts();
    StagedScan { scan, facts, blobs }
}

fn read_text(blobs: &MemoryBlobStore, handle: code::TextHandle) -> String {
    let snap: MemoryBlobStoreSnapshot = blobs.clone().snapshot().expect("blob snapshot");
    let view: View<str> = snap
        .get::<View<str>, blobencodings::UTF8String>(handle)
        .expect("blob text");
    view.as_ref().to_owned()
}

fn parse_rules_with_aliases(aliases: &[(&str, Id)], body: &str) -> (TribleSet, Vec<Id>) {
    let mut header = String::new();
    for (name, id) in aliases {
        header.push_str(&format!("alias {name} = id\"{id:x}\";\n"));
    }
    let source = format!("{header}{body}");
    let fragment = text::parse(source.into_bytes().into()).expect("parse upward rules");
    let (_, facts, _, _) = fragment.into_parts();
    let revisions: Vec<Id> = find!(
        rev: Id,
        pattern!(&facts, [{ ?rev @ r::operation: r::POSITIVE }])
    )
    .collect();
    assert!(!revisions.is_empty(), "parsed rule set must contain rules");
    (facts, revisions)
}

fn emit_diff_pairs(entities: &[Id]) -> TribleSet {
    let mut out = TribleSet::new();
    for &a in entities {
        for &b in entities {
            if a != b {
                let frag = entity! { ExclusiveId::force_ref(&a) @ upward::diff_entity: &b };
                let (_, facts, _, _) = frag.into_parts();
                out += facts;
            }
        }
    }
    out
}

/// Evaluate `KIND_BINDING` validity in `scan` (including `attrs::absent`, which
/// positive monotone Avalanche cannot express natively) and emit
/// `(?bind @binding_valid_in ?scan)` facts.
fn emit_valid_bindings_in_scan(facts: &TribleSet, scan: Id) -> TribleSet {
    let scan_units: Vec<Id> = find!(
        u: Id,
        pattern!(facts, [{ &scan @ attrs::holds: ?u }])
    )
    .collect();

    let mut path_to_unit: HashMap<code::TextHandle, Id> = HashMap::new();
    let mut declared_facts: BTreeSet<Id> = BTreeSet::new();
    for &u in &scan_units {
        for p in find!(p: code::TextHandle, pattern!(facts, [{ &u @ attrs::path: ?p }])) {
            path_to_unit.insert(p, u);
        }
        for nf in find!(nf: Id, pattern!(facts, [{ &u @ attrs::declares: ?nf }])) {
            declared_facts.insert(nf);
        }
    }

    let mut out = TribleSet::new();
    for (bind, occ) in find!(
        (bind: Id, occ: Id),
        pattern!(facts, [{ ?bind @ metadata::tag: &KIND_BINDING, attrs::occurrence: ?occ }])
    ) {
        let occ_in_scan = find!(
            u: Id,
            pattern!(facts, [{ &occ @ attrs::unit: ?u }, { &scan @ attrs::holds: ?u }])
        )
        .next()
        .is_some();
        if !occ_in_scan {
            continue;
        }
        let relies_ok = find!(nf: Id, pattern!(facts, [{ &bind @ attrs::relies: ?nf }]))
            .all(|nf| declared_facts.contains(&nf));
        let present_ok = find!(
            p: code::TextHandle,
            pattern!(facts, [{ &bind @ attrs::present: ?p }])
        )
        .all(|p| path_to_unit.contains_key(&p));
        let absent_ok = find!(
            p: code::TextHandle,
            pattern!(facts, [{ &bind @ attrs::absent: ?p }])
        )
        .all(|p| !path_to_unit.contains_key(&p));

        if relies_ok && present_ok && absent_ok {
            let frag = entity! { ExclusiveId::force_ref(&bind) @ upward::binding_valid_in: &scan };
            let (_, f, _, _) = frag.into_parts();
            out += f;
        }
    }
    out
}

/// Pure geometric bridge from `source_range` containment:
/// - `(?placement @encloses_occ ?occ)` for the innermost placement in the unit
///   whose span covers `?occ`'s span;
/// - `(?placement @defines_decl ?decl)` for the placement enclosing a
///   `role = "definition"` occurrence bound to `?decl`.
fn emit_geometric_enclosure_bridge(
    facts: &TribleSet,
    blobs: &MemoryBlobStore,
    scan: Id,
) -> TribleSet {
    let mut out = TribleSet::new();
    let units: Vec<Id> = find!(u: Id, pattern!(facts, [{ &scan @ attrs::holds: ?u }])).collect();

    for &unit in &units {
        let placements: Vec<(Id, (u64, u64, u64, u64))> = find!(
            (pl: Id, range: code::SpanValue),
            pattern!(facts, [{
                ?pl @
                metadata::tag: &KIND_PLACEMENT,
                attrs::unit: &unit,
                attrs::source_range: ?range
            }])
        )
        .map(|(pl, range)| (pl, code::span_parts(range)))
        .collect();

        let occurrences: Vec<(Id, (u64, u64, u64, u64), String)> = find!(
            (occ: Id, range: code::SpanValue, role: code::TextHandle),
            pattern!(facts, [{
                ?occ @
                metadata::tag: &KIND_OCCURRENCE,
                attrs::unit: &unit,
                attrs::source_range: ?range,
                attrs::role: ?role
            }])
        )
        .map(|(occ, range, role)| (occ, code::span_parts(range), read_text(blobs, role)))
        .collect();

        for (occ, (ol, oc, oel, oec), role) in occurrences {
            let enclosing = placements
                .iter()
                .filter(|(_, (pl, pc, pel, pec))| {
                    (*pl < ol || (*pl == ol && *pc <= oc))
                        && (*pel > oel || (*pel == oel && *pec >= oec))
                })
                .min_by_key(|(_, (pl, pc, pel, pec))| {
                    (
                        pel.saturating_sub(*pl),
                        pec.saturating_sub(*pc),
                        std::cmp::Reverse(*pl),
                    )
                })
                .map(|(pl, _)| *pl);

            if let Some(pl) = enclosing {
                let frag = entity! { ExclusiveId::force_ref(&pl) @ upward::encloses_occ: &occ };
                let (_, f, _, _) = frag.into_parts();
                out += f;

                if role == "definition" {
                    for decl in find!(d: Id, pattern!(facts, [{ &occ @ attrs::binds: ?d }])) {
                        let frag =
                            entity! { ExclusiveId::force_ref(&pl) @ upward::defines_decl: &decl };
                        let (_, f, _, _) = frag.into_parts();
                        out += f;
                    }
                    for decl in find!(
                        d: Id,
                        pattern!(facts, [
                            { _?b @ metadata::tag: &KIND_BINDING, attrs::occurrence: &occ, attrs::binds: ?d }
                        ])
                    ) {
                        let frag =
                            entity! { ExclusiveId::force_ref(&pl) @ upward::defines_decl: &decl };
                        let (_, f, _, _) = frag.into_parts();
                        out += f;
                    }
                }
            }
        }
    }
    out
}

fn uml_demo_files() -> Vec<(&'static str, &'static str)> {
    vec![
        (
            "Cargo.toml",
            "[package]\nname = \"uml-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod ambiguous;\npub mod cycle_a;\npub mod cycle_b;\npub mod domain;\npub mod engine;\npub mod legacy;\n",
        ),
        (
            "src/domain.rs",
            r#"pub struct EntityId(pub u64);

pub trait Storage {
    fn save(&self, record: &Record);
}

pub struct Record {
    pub id: EntityId,
}

impl Record {
    pub fn id_value(&self) -> u64 {
        self.id.0
    }
}
"#,
        ),
        (
            "src/engine.rs",
            r#"use crate::domain::{Record, Storage};

pub struct Engine {
    pub latest: Record,
}

impl Storage for Engine {
    fn save(&self, _record: &Record) {}
}

pub fn run(engine: &Engine) -> u64 {
    engine.latest.id_value()
}
"#,
        ),
        (
            "src/cycle_a.rs",
            r#"use crate::cycle_b::NodeB;

pub struct NodeA {
    pub next: Option<Box<NodeB>>,
}

pub fn dup() -> u8 {
    1
}
"#,
        ),
        (
            "src/cycle_b.rs",
            r#"use crate::cycle_a::NodeA;

pub struct NodeB {
    pub prev: Option<Box<NodeA>>,
}

pub fn dup() -> u8 {
    2
}
"#,
        ),
        (
            "src/legacy.rs",
            r#"use std::collections::BTreeMap;
use crate::domain::Record;

pub type AliasMap = BTreeMap<String, u64>;

pub struct LegacyIndex {
    pub rows: BTreeMap<String, Record>,
}

pub struct HiddenBTree {
    pub counts: AliasMap,
}
"#,
        ),
        (
            "src/ambiguous.rs",
            r#"use crate::cycle_a::*;
use crate::cycle_b::*;
use crate::domain::Record;

pub fn inspect(record: &Record) -> u64 {
    let _ = dup();
    let _ = record.dup();
    record.id_value()
}
"#,
        ),
    ]
}

fn core_aliases() -> Vec<(&'static str, Id)> {
    vec![
        ("tag", metadata::tag.id()),
        ("holds", attrs::holds.id()),
        ("unit", attrs::unit.id()),
        ("item", attrs::item.id()),
        ("path", attrs::path.id()),
        ("kind", attrs::kind.id()),
        ("mentions", attrs::mentions.id()),
        ("role", attrs::role.id()),
        ("occurrence", attrs::occurrence.id()),
        ("binds", attrs::binds.id()),
        ("unresolved", attrs::unresolved.id()),
        ("selected", upward::selected.id()),
        ("unit_in_scope", upward::unit_in_scope.id()),
        ("unit_dep", upward::unit_dep.id()),
        ("diff_entity", upward::diff_entity.id()),
        ("cross_unit_dep", upward::cross_unit_dep.id()),
        ("unit_reaches", upward::unit_reaches.id()),
        ("unit_in_cycle", upward::unit_in_cycle.id()),
        ("unit_unresolved", upward::unit_unresolved.id()),
        ("btree_candidate", upward::btree_candidate.id()),
        ("encloses_occ", upward::encloses_occ.id()),
        ("defines_decl", upward::defines_decl.id()),
        ("uml_depends_on", upward::uml_depends_on.id()),
        ("uml_cross_dep", upward::uml_cross_dep.id()),
        ("uml_reaches", upward::uml_reaches.id()),
        ("uml_in_cycle", upward::uml_in_cycle.id()),
        ("binding_valid_in", upward::binding_valid_in.id()),
        ("KIND_DECLARATION", KIND_DECLARATION),
        ("KIND_OCCURRENCE", KIND_OCCURRENCE),
        ("KIND_PLACEMENT", KIND_PLACEMENT),
        ("KIND_UNIT", KIND_UNIT),
    ]
}

const TIER1_RULES: &str = r#"
// All rule, clause, and term IDs minted with `trible genid` on 2026-12-09.
alias r_scope = id"F4D392F9DE1280CDF52E0A522F8F5052";
alias r_dep_local = id"CF4C33394087AEFEA6FBC44C6D6B6E4E";
alias r_dep_binding = id"E80476A382F97000316CDD3956C7C353";
alias r_cross_dep = id"CC83E33F332AF4CF151009266B5B97A8";
alias r_reach_base = id"56CE52960F0888A2DFFA64D011790680";
alias r_reach_step = id"288C20A29D1D78BE42DB18A23C3508C7";
alias r_cycle = id"7E99ABDB3941F784B63B588EC138EBB9";
alias r_unres_local = id"99670DFD08B864B721814581248DF0BD";
alias r_unres_binding = id"80229E1249C3A977173429C920DADC52";
alias r_btree = id"C7BEB1435FF67545440F343B0EC4BD43";

alias scan = id"B598585A839E3BC16FAEFB626832D6EA";
alias scope = id"244332E66B9B655E47A5A6239B49658B";
alias u1 = id"CB10BDFC9E3BFDC5DEAC289401DFA86B";
alias u2 = id"C24C8FC91C3F789C29D89E0C5CD75A57";
alias u3 = id"DBE27E81F6EE4D351CF2275E1A517BAC";
alias occ = id"715C9ABBB08741AD496C2A7F31879308";
alias bind = id"748A2FC495A13B3817CF676852BA535D";
alias decl = id"A8B940F12778134DF190CDA9710D342E";
alias p2 = id"FCBE4E93CB89035FAF7363509F9A5C4E";
alias reason = id"164DE8A191D87F2C2B60545BF3A5FFB5";
alias pl = id"8E44AB638723BDBCBEA97C682703EB0D";
alias it = id"01E252B65CAF6FCB86851D597968A24A";
alias t_struct = id"BA7FAE982965A2DD41498802FAF5043C";
alias t_btree = id"1D2E751B67883995B70FE310588E440E";

alias c01 = id"1FA63F0ABB9BFF0F62AA3B90427BFF6B";
alias c02 = id"8829917D3912BF65BEC7555AD3AD08F7";
alias c03 = id"A3ACC3CEFB6808BB8B47C3F35EB649FF";
alias c04 = id"67AAE353B9DAEE8795DAF22D16B38FDC";
alias c05 = id"1280EF79F918F9FDF4E4A0494D062501";
alias c06 = id"74DBDF7CA30CF3F6E565F6BE6E3F0286";
alias c07 = id"3324B5334EE65202C55920400210206D";
alias c08 = id"11CDFAF0F9332A1DDA5C6D7936069D3F";
alias c09 = id"69027B3FC5DB04F50972101B40602BD3";
alias c10 = id"F8CBFA96DCF30E1A4D29CEA3CE641F72";
alias c11 = id"15ED2F4BDE580C34BE346DF46E1DBEB6";
alias c12 = id"83DBC9C654323118020409C505360E05";
alias c13 = id"53D7E8D0A7D5F7A19AEB7CDC345F1AC1";
alias c14 = id"99C4328FB63BEB368C8682E4FAA7838F";
alias c15 = id"D6E70C2E81002CDF3DEDEC5562B30DCA";
alias c16 = id"CAEED7A3B5746699B1A737BC36D83C4C";
alias c17 = id"4B02862CD37DA937D1A9F47EF69766F5";
alias c18 = id"45ABFF55D03C9759C1DE36B0E93F60A4";
alias c19 = id"337C93124E174B48680928440ECB80AF";
alias c20 = id"E773D91241F1869DFE3D22E56E7F5596";
alias c21 = id"BA403CF39C9958F1187440EEAFFC5384";
alias c22 = id"44355E4903EBCB5E55ADE3D16266A5D1";
alias c23 = id"70FF29A5F4E141EB5542246E131306B0";
alias c24 = id"2919C84FA272316A4CA81817DFA929F3";
alias c25 = id"B013126B9ABB4AE961FCE23A2DA757B6";
alias c26 = id"C9BC4464649D7BBB22661F6340A18B6F";
alias c27 = id"1B18B24C75B39ABA16FBC996AE2E7296";
alias c28 = id"25F99C0F021FCF3B03B14914B11A55AB";
alias c29 = id"FE279548C7153A58C967004ADA5D8C2E";
alias c30 = id"C56EEB8C02A2345ABAF858953C00B5E0";
alias c31 = id"74BDDD8999E07DB65AE45FFC4BBA0696";
alias c32 = id"681EF4D6F4B65ECEAF809111359018C9";
alias c33 = id"BAC193F0E18879D4929545733287AEF8";
alias c34 = id"5C5D102101D528E30E3FD1B760CFC969";
alias c35 = id"FA815602AF36FB26F171FDBB594B9655";
alias c36 = id"8F1AAB837B00F043EEE03DCEC7F96E46";
alias c37 = id"9D971EC4A4CA4FDF8B584E4E187F441B";
alias c38 = id"47910F2735B7080A56D22CFF13E92956";
alias c39 = id"1F30A101A5C6A0277EEBAD50C860C95F";
alias c40 = id"6263C322387DA5B3DDF5C49082849CFE";
alias c41 = id"9C8C79A098211015067AF331940BC930";
alias c42 = id"CC5F5319F1E507AF966443138362356A";
alias c43 = id"5263E464D87AA83A8B5B8E931E060D34";
alias c44 = id"5545707FB0424386D67E3ADEC32F73EC";
alias c45 = id"5DD996D939B88B181EB44E09965A8B8F";

rule @r_scope {
  operation POSITIVE;
  matches @c01 (?scan @selected ?scope);
  matches @c02 (?scan @holds ?u1);
  emits @c03 (?u1 @unit_in_scope ?scope);
}

rule @r_dep_local {
  operation POSITIVE;
  matches @c04 (?u1 @unit_in_scope ?scope);
  matches @c05 (?occ @unit ?u1);
  matches @c06 (?occ @binds ?decl);
  matches @c07 (?decl @path ?p2);
  matches @c08 (?u2 @unit_in_scope ?scope);
  matches @c09 (?u2 @path ?p2);
  emits @c10 (?u1 @unit_dep ?u2);
}

rule @r_dep_binding {
  operation POSITIVE;
  matches @c11 (?scan @selected ?scope);
  matches @c12 (?u1 @unit_in_scope ?scope);
  matches @c13 (?occ @unit ?u1);
  matches @c14 (?bind @binding_valid_in ?scan);
  matches @c15 (?bind @occurrence ?occ);
  matches @c16 (?bind @binds ?decl);
  matches @c17 (?decl @path ?p2);
  matches @c18 (?u2 @unit_in_scope ?scope);
  matches @c19 (?u2 @path ?p2);
  emits @c20 (?u1 @unit_dep ?u2);
}

rule @r_cross_dep {
  operation POSITIVE;
  matches @c21 (?u1 @unit_dep ?u2);
  matches @c22 (?u1 @diff_entity ?u2);
  emits @c23 (?u1 @cross_unit_dep ?u2);
}

rule @r_reach_base {
  operation POSITIVE;
  matches @c24 (?u1 @cross_unit_dep ?u2);
  emits @c25 (?u1 @unit_reaches ?u2);
}

rule @r_reach_step {
  operation POSITIVE;
  matches @c26 (?u1 @unit_reaches ?u2);
  matches @c27 (?u2 @cross_unit_dep ?u3);
  emits @c28 (?u1 @unit_reaches ?u3);
}

rule @r_cycle {
  operation POSITIVE;
  matches @c29 (?u1 @unit_reaches ?u1);
  emits @c30 (?u1 @unit_in_cycle ?u1);
}

rule @r_unres_local {
  operation POSITIVE;
  matches @c31 (?u1 @unit_in_scope ?scope);
  matches @c32 (?occ @unit ?u1);
  matches @c33 (?occ @unresolved ?reason);
  emits @c34 (?u1 @unit_unresolved ?reason);
}

rule @r_unres_binding {
  operation POSITIVE;
  matches @c35 (?scan @selected ?scope);
  matches @c36 (?u1 @unit_in_scope ?scope);
  matches @c37 (?occ @unit ?u1);
  matches @c38 (?bind @binding_valid_in ?scan);
  matches @c39 (?bind @occurrence ?occ);
  matches @c40 (?bind @unresolved ?reason);
  emits @c41 (?u1 @unit_unresolved ?reason);
}

rule @r_btree {
  operation POSITIVE;
  literal ?t_struct utf8("struct");
  literal ?t_btree utf8("BTreeMap");
  literal ?t_btree utf8("BTreeSet");
  matches @c42 (?u1 @unit_in_scope ?scope);
  matches @c43 (?pl @unit ?u1);
  matches @c44 (?pl @item ?it);
  matches @c45 (?it @kind ?t_struct);
  matches id"16F087395349FA42E4800C9197F904E2" (?it @mentions ?t_btree);
  emits id"6B972886F1E852CE34C2D817CB56331B" (?it @btree_candidate ?u1);
}
"#;

const TIER2_UML_RULES: &str = r#"
// Pure Copy-only item-level UML rules layered over `encloses_occ` + `defines_decl`.
alias r_uml_local = id"3377CE3AD9F17DA1295A85ABBFB7CEAD";
alias r_uml_binding = id"BD3C9F7DFDCCF44AFFDB407B8507AF2D";
alias r_uml_cross = id"F982FAF0151F9A5BEA5190249D8692FC";
alias r_uml_reach_base = id"EB69DF6420776808093FA362314DE93B";
alias r_uml_reach_step = id"503E62B874AE77263F31FD286E044F2F";
alias r_uml_cycle = id"D144677F9DACEBDD4243D38C44C55AF2";

alias scan = id"5BC2C64DBD884D4EB93EFB10F99E52A3";
alias scope = id"3DE6FE91BC7D33765FAB68B769549EE1";
alias u1 = id"DA49F050199A8A16B34F8A4EE5668E44";
alias u2 = id"E9CEEC999DA58311C96F73EFE320B9A0";
alias pl1 = id"476688192877E045BC8DF8958DB878C3";
alias pl2 = id"196B0AB12A606B03E8E0624B1E6665EE";
alias it1 = id"5AB8A30C6A1CA23DB407727824EDD055";
alias it2 = id"CA8DC16F1398A9570D65A822E0DAE7A6";
alias it3 = id"971A716625E623D7DC6A1BABB4AEFFB0";
alias occ = id"14F4E05BFD19D1B32854B7C11D3725A9";
alias bind = id"1C70F8C8BA95AFD98E5093BD3A768B62";
alias decl = id"22838B01308D3406F757DDB312EE68E2";
alias uml_kind = id"DFC7AE6B92F05733919C949FA85C0EAC";
alias uml_role = id"C344016CB26C2BE9EA930B2BECFA96DE";

rule @r_uml_local {
  operation POSITIVE;
  literal ?uml_kind utf8("struct");
  literal ?uml_kind utf8("enum");
  literal ?uml_kind utf8("trait");
  literal ?uml_kind utf8("impl");
  literal ?uml_role utf8("type");
  literal ?uml_role utf8("struct");
  literal ?uml_role utf8("path");
  literal ?uml_role utf8("bound");
  matches id"3259B24684E8DBE30E928CB45E28E435" (?u1 @unit_in_scope ?scope);
  matches id"8A2D5839A05899252D7B87847B1EB7A3" (?pl1 @unit ?u1);
  matches id"416E6CE79A04AAD3FCC40BB421E42953" (?pl1 @item ?it1);
  matches id"E0BFBD521B25982644E87826903ECFBF" (?it1 @kind ?uml_kind);
  matches id"F47686C390B6288395B513908F1EE7C8" (?pl1 @encloses_occ ?occ);
  matches id"66252E3093781645301D53FB8B6C4288" (?occ @role ?uml_role);
  matches id"58A294DD6D26231323B5DB8906E6E75B" (?occ @binds ?decl);
  matches id"14EAE6B98C9FECD50714CFF17245F07A" (?u2 @unit_in_scope ?scope);
  matches id"54E4CFBD1A53B3E258FC22F3D554DD0E" (?pl2 @unit ?u2);
  matches id"296B095BE149B63A7EB9EF351CFA43EF" (?pl2 @defines_decl ?decl);
  matches id"61F4B1638DB1803139279237B3C5A70D" (?pl2 @item ?it2);
  emits id"86BB3FED1CFE88841C04FF7D7A8AE5AF" (?it1 @uml_depends_on ?it2);
}

rule @r_uml_binding {
  operation POSITIVE;
  literal ?uml_kind utf8("struct");
  literal ?uml_kind utf8("enum");
  literal ?uml_kind utf8("trait");
  literal ?uml_kind utf8("impl");
  literal ?uml_role utf8("type");
  literal ?uml_role utf8("struct");
  literal ?uml_role utf8("path");
  literal ?uml_role utf8("bound");
  matches id"A0C883B67D2481783527A6167A77622B" (?scan @selected ?scope);
  matches id"17D1AC65814C467939E2DBA0326EBD34" (?u1 @unit_in_scope ?scope);
  matches id"CD5220C08A31DF942116828B6147D0C4" (?pl1 @unit ?u1);
  matches id"435CEAD7B3C1FBBDCE698B50D79BCF56" (?pl1 @item ?it1);
  matches id"4526EB6C4B048E611A74864B58BD922B" (?it1 @kind ?uml_kind);
  matches id"E1E8083A4EBF1647B3F8C6D6BEC8652C" (?pl1 @encloses_occ ?occ);
  matches id"933558437BD60ADAC40973E74DFCB23F" (?occ @role ?uml_role);
  matches id"7E5DA1AB2911E88F0195F085F341435C" (?bind @binding_valid_in ?scan);
  matches id"B90955D00A22C6BA6D927E33177F1F15" (?bind @occurrence ?occ);
  matches id"A1A4DFFFD27BFAA18F64D73AE769C9FB" (?bind @binds ?decl);
  matches id"FA7D3853E30B70A735EC749C4DD61F5F" (?u2 @unit_in_scope ?scope);
  matches id"66D01A534297867D35386461AC6F8345" (?pl2 @unit ?u2);
  matches id"0EFD229168D5404654B02407971CD8E6" (?pl2 @defines_decl ?decl);
  matches id"4DB109B2A0D9690A00EAD003AEA3ABA0" (?pl2 @item ?it2);
  emits id"FD722260F50811F43FC9D4DD7902F90D" (?it1 @uml_depends_on ?it2);
}

rule @r_uml_cross {
  operation POSITIVE;
  matches id"E750FFF432DBB07D11590B0AE8552255" (?it1 @uml_depends_on ?it2);
  matches id"6C959C4ADC0CEA1CF79039501081E790" (?it1 @diff_entity ?it2);
  emits id"E3F1310C058469E79989E10315BA5F40" (?it1 @uml_cross_dep ?it2);
}

rule @r_uml_reach_base {
  operation POSITIVE;
  matches id"E691E894B790EC01C36A4772C78AA344" (?it1 @uml_cross_dep ?it2);
  emits id"0B7E1FE332D97A8F47648790220BC313" (?it1 @uml_reaches ?it2);
}

rule @r_uml_reach_step {
  operation POSITIVE;
  matches id"853222BE34CCEB2B04281975584FE86C" (?it1 @uml_reaches ?it2);
  matches id"417C7B7279C3DA8AF9FB6F2276609A8A" (?it2 @uml_cross_dep ?it3);
  emits id"B5ED6CF56855993D12FD99865A89D38C" (?it1 @uml_reaches ?it3);
}

rule @r_uml_cycle {
  operation POSITIVE;
  matches id"5E3C4A21337A43D7A79852156021B1FA" (?it1 @uml_reaches ?it1);
  emits id"D1DB900DAD1BA437B42D1F0B47372358" (?it1 @uml_in_cycle ?it1);
}
"#;

fn unit_path(facts: &TribleSet, blobs: &MemoryBlobStore, unit: Id) -> String {
    let h = find!(p: code::TextHandle, pattern!(facts, [{ &unit @ attrs::path: ?p }]))
        .next()
        .expect("unit path");
    read_text(blobs, h)
}

fn item_label(facts: &TribleSet, blobs: &MemoryBlobStore, item: Id) -> String {
    let kind = find!(k: code::TextHandle, pattern!(facts, [{ &item @ attrs::kind: ?k }]))
        .next()
        .map(|h| read_text(blobs, h))
        .unwrap_or_else(|| "item".to_owned());
    let name = find!(n: code::TextHandle, pattern!(facts, [{ &item @ metadata::name: ?n }]))
        .next()
        .map(|h| read_text(blobs, h));
    if kind == "impl" {
        if let Some(sig) = find!(
            s: code::TextHandle,
            pattern!(facts, [{ &item @ attrs::signature: ?s }])
        )
        .next()
        .map(|h| read_text(blobs, h))
        {
            return sig;
        }
    }
    match name {
        Some(n) => format!("{kind} {n}"),
        None => {
            let sig =
                find!(s: code::TextHandle, pattern!(facts, [{ &item @ attrs::signature: ?s }]))
                    .next()
                    .map(|h| read_text(blobs, h))
                    .unwrap_or_else(|| kind.clone());
            sig
        }
    }
}

#[test]
fn tier1_zero_schema_change_avalanche_upward_compiler_over_code_facts() {
    let staged = stage_fixture("uml-demo", "rev1", &uml_demo_files());
    let scope = *genid();
    let (rule_facts, revisions) = parse_rules_with_aliases(&core_aliases(), TIER1_RULES);

    let units: Vec<Id> = find!(
        u: Id,
        pattern!(&staged.facts, [{ &staged.scan @ attrs::holds: ?u }])
    )
    .collect();
    let select_frag = entity! { ExclusiveId::force_ref(&staged.scan) @ upward::selected: &scope };
    let (_, select_facts, _, _) = select_frag.into_parts();

    let mut env = Environment::new();
    env.extend(&staged.facts);
    env.extend(&rule_facts);
    env.extend(&select_facts);
    env.extend(&emit_valid_bindings_in_scan(&staged.facts, staged.scan));
    env.extend(&emit_diff_pairs(&units));
    env.select(revisions);

    let advance = env.advance(10_000).expect("tier1 advance");
    assert_eq!(advance.progress, Progress::Quiescent);
    let facts = env.facts();

    // 1. Cross-unit dependency graph derived purely by Avalanche.
    let cross_deps: BTreeSet<(String, String)> = find!(
        (a: Id, b: Id),
        pattern!(facts, [{ ?a @ upward::cross_unit_dep: ?b }])
    )
    .map(|(a, b)| {
        (
            unit_path(facts, &staged.blobs, a),
            unit_path(facts, &staged.blobs, b),
        )
    })
    .collect();

    assert!(cross_deps.contains(&("src/engine.rs".into(), "src/domain.rs".into())));
    assert!(cross_deps.contains(&("src/legacy.rs".into(), "src/domain.rs".into())));
    assert!(cross_deps.contains(&("src/ambiguous.rs".into(), "src/domain.rs".into())));
    assert!(cross_deps.contains(&("src/cycle_a.rs".into(), "src/cycle_b.rs".into())));
    assert!(cross_deps.contains(&("src/cycle_b.rs".into(), "src/cycle_a.rs".into())));

    // 2. Intra-file references exist (`domain.rs -> domain.rs`), proving why
    //    `diff_entity` was necessary to separate real module cycles from self-edges.
    let all_deps: BTreeSet<(String, String)> = find!(
        (a: Id, b: Id),
        pattern!(facts, [{ ?a @ upward::unit_dep: ?b }])
    )
    .map(|(a, b)| {
        (
            unit_path(facts, &staged.blobs, a),
            unit_path(facts, &staged.blobs, b),
        )
    })
    .collect();
    assert!(
        all_deps.contains(&("src/domain.rs".into(), "src/domain.rs".into())),
        "domain.rs references its own EntityId/Record"
    );

    let cyclic_units: BTreeSet<String> = find!(
        u: Id,
        pattern!(facts, [{ ?u @ upward::unit_in_cycle: ?u }])
    )
    .map(|u| unit_path(facts, &staged.blobs, u))
    .collect();
    assert_eq!(
        cyclic_units,
        BTreeSet::from(["src/cycle_a.rs".to_owned(), "src/cycle_b.rs".to_owned()]),
        "only cycle_a <-> cycle_b should form a cross-unit cycle"
    );

    // 3. Unresolved / forgotten occurrences are explicitly surfaced, never hidden.
    let unresolved_by_unit: BTreeSet<(String, String)> = find!(
        (u: Id, reason: code::TextHandle),
        pattern!(facts, [{ ?u @ upward::unit_unresolved: ?reason }])
    )
    .map(|(u, reason)| {
        (
            unit_path(facts, &staged.blobs, u),
            read_text(&staged.blobs, reason),
        )
    })
    .collect();
    assert!(
        unresolved_by_unit.contains(&("src/ambiguous.rs".into(), "method".into())),
        "method call record.dup() (colliding with top-level dup) must surface as unresolved: {unresolved_by_unit:?}"
    );
    assert!(
        unresolved_by_unit.contains(&("src/ambiguous.rs".into(), "ambiguous".into())),
        "ambiguous glob call dup() in ambiguous.rs must surface as unresolved: {unresolved_by_unit:?}"
    );
    // Honest rust-nav-v1 boundary: `record.id_value()` has no top-level declaration
    // named `id_value`, so `rust-nav-v1` omits it completely (0 stored occurrences).
    let id_value_occs: usize = find!(
        (occ: Id, m: code::TextHandle),
        pattern!(facts, [{ ?occ @ metadata::tag: &KIND_OCCURRENCE, attrs::mentions: ?m }])
    )
    .filter(|(_, m)| read_text(&staged.blobs, *m) == "id_value")
    .count();
    assert_eq!(
        id_value_occs, 0,
        "rust-nav-v1 intentionally omits occurrences whose spelling matches no top-level declaration"
    );

    // 4. Lexical BTree* candidate check surfaces LegacyIndex and honestly misses
    //    HiddenBTree (which hides BTreeMap behind `type AliasMap = BTreeMap<...>`).
    let btree_structs: BTreeSet<String> = find!(
        (it: Id, _u: Id),
        pattern!(facts, [{ ?it @ upward::btree_candidate: ?_u }])
    )
    .map(|(it, _)| item_label(facts, &staged.blobs, it))
    .collect();
    assert_eq!(
        btree_structs,
        BTreeSet::from(["struct LegacyIndex".to_owned()]),
        "lexical mentions catches LegacyIndex and demonstrates the alias boundary on HiddenBTree"
    );
}

#[test]
fn tier2_encloses_bridge_unlocks_item_level_uml_and_forgetting_report() {
    let staged = stage_fixture("uml-demo", "rev1", &uml_demo_files());
    let scope = *genid();
    let (t1_facts, t1_revs) = parse_rules_with_aliases(&core_aliases(), TIER1_RULES);
    let (t2_facts, t2_revs) = parse_rules_with_aliases(&core_aliases(), TIER2_UML_RULES);

    let units: Vec<Id> = find!(
        u: Id,
        pattern!(&staged.facts, [{ &staged.scan @ attrs::holds: ?u }])
    )
    .collect();
    let items: Vec<Id> = find!(
        it: Id,
        pattern!(&staged.facts, [{ _?pl @ metadata::tag: &KIND_PLACEMENT, attrs::item: ?it }])
    )
    .collect::<BTreeSet<_>>()
    .into_iter()
    .collect();

    let select_frag = entity! { ExclusiveId::force_ref(&staged.scan) @ upward::selected: &scope };
    let (_, select_facts, _, _) = select_frag.into_parts();

    let mut env = Environment::new();
    env.extend(&staged.facts);
    env.extend(&t1_facts);
    env.extend(&t2_facts);
    env.extend(&select_facts);
    env.extend(&emit_valid_bindings_in_scan(&staged.facts, staged.scan));
    env.extend(&emit_diff_pairs(&units));
    env.extend(&emit_diff_pairs(&items));
    env.extend(&emit_geometric_enclosure_bridge(
        &staged.facts,
        &staged.blobs,
        staged.scan,
    ));
    env.select(t1_revs.into_iter().chain(t2_revs));

    let advance = env.advance(20_000).expect("tier2 advance");
    assert_eq!(advance.progress, Progress::Quiescent);
    let facts = env.facts();

    let uml_edges: BTreeSet<(String, String)> = find!(
        (a: Id, b: Id),
        pattern!(facts, [{ ?a @ upward::uml_cross_dep: ?b }])
    )
    .map(|(a, b)| {
        (
            item_label(facts, &staged.blobs, a),
            item_label(facts, &staged.blobs, b),
        )
    })
    .collect();

    assert!(uml_edges.contains(&("struct Record".into(), "struct EntityId".into())));
    assert!(uml_edges.contains(&("struct Engine".into(), "struct Record".into())));
    assert!(uml_edges.contains(&("impl Storage for Engine".into(), "trait Storage".into())));
    assert!(uml_edges.contains(&("impl Storage for Engine".into(), "struct Engine".into())));
    assert!(uml_edges.contains(&("struct NodeA".into(), "struct NodeB".into())));
    assert!(uml_edges.contains(&("struct NodeB".into(), "struct NodeA".into())));
    assert!(uml_edges.contains(&("struct LegacyIndex".into(), "struct Record".into())));

    // Function bodies are forgotten: `fn run` and `fn inspect` emit no UML edges.
    assert!(
        uml_edges.iter().all(|(src, _)| !src.starts_with("fn ")),
        "UML abstraction should forget function bodies: {uml_edges:?}"
    );

    // Cyclic type graph: exactly NodeA <-> NodeB.
    let cyclic_items: BTreeSet<String> = find!(
        it: Id,
        pattern!(facts, [{ ?it @ upward::uml_in_cycle: ?it }])
    )
    .map(|it| item_label(facts, &staged.blobs, it))
    .collect();
    assert_eq!(
        cyclic_items,
        BTreeSet::from(["struct NodeA".to_owned(), "struct NodeB".to_owned()]),
        "only NodeA <-> NodeB form a structural UML cycle"
    );

    // Render a Mermaid classDiagram + Forgotten & Unresolved Boundary summary.
    let mut mermaid = String::from("classDiagram\n");
    for (src, dst) in &uml_edges {
        mermaid.push_str(&format!("  \"{src}\" --> \"{dst}\"\n"));
    }
    let unresolved: BTreeMap<String, BTreeSet<String>> = find!(
        (u: Id, reason: code::TextHandle),
        pattern!(facts, [{ ?u @ upward::unit_unresolved: ?reason }])
    )
    .fold(BTreeMap::new(), |mut acc, (u, r)| {
        acc.entry(unit_path(facts, &staged.blobs, u))
            .or_default()
            .insert(read_text(&staged.blobs, r));
        acc
    });
    assert!(mermaid.contains("\"struct Engine\" --> \"struct Record\""));
    assert!(mermaid.contains("\"impl Storage for Engine\" --> \"trait Storage\""));
    assert!(
        unresolved
            .get("src/ambiguous.rs")
            .is_some_and(|s| s.contains("ambiguous") && s.contains("method")),
        "forgotten/unresolved boundary must stay explicit beside the UML view"
    );
}

#[test]
fn multi_revision_binding_validity_proves_monotone_absent_boundary() {
    // Rev 1: `src/extra.rs` does NOT exist -> `crate::extra::ping` is unresolved
    // (`not-found`) with `attrs::absent: "src/extra.rs"`.
    // Rev 2: `src/extra.rs` DOES exist -> the EXACT SAME `src/caller.rs` unit
    // resolves `crate::extra::ping` to `src/extra.rs`!
    let rev1_files = [
        (
            "Cargo.toml",
            "[package]\nname = \"rev-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod alpha;\npub mod caller;\npub mod extra;\n",
        ),
        ("src/alpha.rs", "pub fn ping() -> u8 {\n    1\n}\n"),
        (
            "src/caller.rs",
            "pub fn go() -> u8 {\n    crate::extra::ping()\n}\n",
        ),
    ];
    let rev2_files = [
        (
            "Cargo.toml",
            "[package]\nname = \"rev-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
        ),
        (
            "src/lib.rs",
            "pub mod alpha;\npub mod caller;\npub mod extra;\n",
        ),
        ("src/alpha.rs", "pub fn ping() -> u8 {\n    1\n}\n"),
        (
            "src/caller.rs",
            "pub fn go() -> u8 {\n    crate::extra::ping()\n}\n",
        ),
        ("src/extra.rs", "pub fn ping() -> u8 {\n    42\n}\n"),
    ];

    let s1 = stage_fixture("rev-demo", "rev1", &rev1_files);
    let s2 = stage_fixture("rev-demo", "rev2", &rev2_files);

    // Union both scans into ONE shared pile TribleSet (ordinary append-only history).
    let mut combined = s1.facts.clone();
    combined += s2.facts.clone();
    let mut blobs = s1.blobs;
    blobs.union(s2.blobs);
    let read_from_either = |h: code::TextHandle| -> String { read_text(&blobs, h) };

    // Confirm Rev 1 really produced a KIND_BINDING with `attrs::absent` on `src/extra.rs`
    // and `unresolved` on the shared `caller.rs` occurrence.
    let rev1_absent_bindings: Vec<Id> = find!(
        (b: Id, p: code::TextHandle),
        pattern!(&combined, [{ ?b @ metadata::tag: &KIND_BINDING, attrs::absent: ?p }])
    )
    .filter(|(_, p)| read_from_either(*p) == "src/extra.rs")
    .map(|(b, _)| b)
    .collect();
    assert!(
        !rev1_absent_bindings.is_empty(),
        "Rev 1 must stage an absent-path KIND_BINDING for src/extra.rs"
    );

    // Run Tier 1 upward compiler scoped to Rev 2 (`s2.scan`) with snapshot-gated
    // `binding_valid_in(bind, s2.scan)`.
    let scope = *genid();
    let (rule_facts, revisions) = parse_rules_with_aliases(&core_aliases(), TIER1_RULES);
    let rev2_units: Vec<Id> = find!(
        u: Id,
        pattern!(&combined, [{ &s2.scan @ attrs::holds: ?u }])
    )
    .collect();
    let select_frag = entity! { ExclusiveId::force_ref(&s2.scan) @ upward::selected: &scope };
    let (_, select_facts, _, _) = select_frag.into_parts();

    let mut env = Environment::new();
    env.extend(&combined);
    env.extend(&rule_facts);
    env.extend(&select_facts);
    env.extend(&emit_valid_bindings_in_scan(&combined, s2.scan));
    env.extend(&emit_diff_pairs(&rev2_units));
    env.select(revisions);

    let advance = env.advance(10_000).expect("rev2 advance");
    assert_eq!(advance.progress, Progress::Quiescent);
    let facts = env.facts();

    let rev2_cross_deps: BTreeSet<(String, String)> = find!(
        (a: Id, b: Id),
        pattern!(facts, [{ ?a @ upward::cross_unit_dep: ?b }])
    )
    .map(|(a, b)| {
        let pa = find!(p: code::TextHandle, pattern!(facts, [{ &a @ attrs::path: ?p }]))
            .next()
            .unwrap();
        let pb = find!(p: code::TextHandle, pattern!(facts, [{ &b @ attrs::path: ?p }]))
            .next()
            .unwrap();
        (read_from_either(pa), read_from_either(pb))
    })
    .collect();
    assert!(
        rev2_cross_deps.contains(&("src/caller.rs".into(), "src/extra.rs".into())),
        "Rev 2 must derive caller.rs -> extra.rs: {rev2_cross_deps:?}"
    );

    // And Rev 1's stale `not-found` binding MUST NOT bleed into Rev 2's unresolved report!
    let rev2_unresolved: BTreeSet<(String, String)> = find!(
        (u: Id, reason: code::TextHandle),
        pattern!(facts, [{ ?u @ upward::unit_unresolved: ?reason }])
    )
    .map(|(u, r)| {
        let pu = find!(p: code::TextHandle, pattern!(facts, [{ &u @ attrs::path: ?p }]))
            .next()
            .unwrap();
        (read_from_either(pu), read_from_either(r))
    })
    .collect();
    assert!(
        !rev2_unresolved.contains(&("src/caller.rs".into(), "not-found".into())),
        "Rev 1's absent-path binding must not bleed into Rev 2 once binding_valid_in gates it: {rev2_unresolved:?}"
    );

    // Contrast: if we had NOT checked `absent` (a naive positive rule joining
    // `KIND_BINDING` directly), Rev 1's `not-found` binding shares the EXACT same
    // `caller.rs` occurrence entity as Rev 2 and would falsely pollute Rev 2.
    let stale_bindings_on_rev2_occ: usize = find!(
        (occ: Id, b: Id),
        pattern!(&combined, [
            { &s2.scan @ attrs::holds: _?u },
            { ?occ @ attrs::unit: _?u },
            { ?b @ metadata::tag: &KIND_BINDING, attrs::occurrence: ?occ, attrs::unresolved: _?r }
        ])
    )
    .count();
    assert!(
        stale_bindings_on_rev2_occ >= 1,
        "shared caller.rs occurrence in combined pile holds Rev 1's stale unresolved binding"
    );
}
