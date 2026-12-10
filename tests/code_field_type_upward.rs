//! Behavioral tests for `rust-syn-v2` structural type extraction
//! (`attrs::field_type` / `attrs::alias_type` + per-unit coverage mark) and
//! pure monotone Avalanche upward compilation (`89df474a`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::ingest::CodeImportWriter;
use faculties::code::operations::{Code, Filter, IngestOptions};
use faculties::code::{self, extract, navigate};
use faculties::schemas::code::{
    attrs, ItemKind, Language, EXTRACTOR_RUST_SYN_V1, EXTRACTOR_RUST_SYN_V1_LAW,
    EXTRACTOR_RUST_SYN_V1_NAME, EXTRACTOR_RUST_SYN_V2, EXTRACTOR_RUST_SYN_V2_NAME, KIND_BINDING,
    KIND_DECLARATION, KIND_ITEM, KIND_OCCURRENCE, KIND_PLACEMENT, KIND_UNIT,
};
use faculties::storage::initialize_signer;
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::blob::{MemoryBlobStore, MemoryBlobStoreSnapshot};
use triblespace::core::metadata;
use triblespace::core::reactive::analysis::{analyze, TerminationVerdict};
use triblespace::core::reactive::schema as r;
use triblespace::core::reactive::text;
use triblespace::core::reactive::{Environment, Progress};
use triblespace::core::repo::{BlobStoreGet, BlobStorePut, SnapshotSource};
use triblespace::prelude::*;

/// Upward-compiler derived attributes minted with `trible genid` on 2026-12-09.
mod upward {
    use super::*;

    attributes! {
        /// Scopes a scan to one upward-compilation run (`?scan @selected ?scope`).
        "7D532D316CFA7C958127F6061822C48D" as selected: inlineencodings::GenId;
        /// A unit belonging to the selected scan (`?unit @unit_in_scope ?scope`).
        "89C5B11DF04831D589D1E47B84337E67" as unit_in_scope: inlineencodings::GenId;
        /// Geometric bridge: innermost placement enclosing an occurrence (`?pl @encloses_occ ?occ`).
        "4B6C3639874575C703C528D320399D06" as encloses_occ: inlineencodings::GenId;
        /// Geometric bridge: placement defining a declaration (`?pl @defines_decl ?decl`).
        "849EFB422322269A074A19CD7D9F91B6" as defines_decl: inlineencodings::GenId;
        /// Snapshot-verified binding validity in a specific scan (`?bind @binding_valid_in ?scan`).
        "06F98FD67E0548B99C5356B16B4D0C24" as binding_valid_in: inlineencodings::GenId;
        /// Resolved structural type edge (`?src_item @structural_type_edge ?dst_item`):
        /// `struct`/`enum`/`union` field or `type` alias referencing an in-revision type.
        "3766A79E831DB7B70FC220DF7C962169" as structural_type_edge: inlineencodings::GenId;
        /// Direct `BTreeMap`/`BTreeSet` in a `struct`/`enum`/`union` field (`?item @holds_btree_direct ?type_text`).
        "ADE8723D139E8B03AEF0C8CA0772DA73" as holds_btree_direct:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Direct `BTreeMap`/`BTreeSet` on a `type` alias RHS (`?item @aliases_btree_direct ?type_text`).
        "B209A3B7736A5C9A5BBB88C57973739A" as aliases_btree_direct:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// Transitive `BTreeMap`/`BTreeSet` containment through fields and/or type aliases (`?item @holds_btree ?type_text`).
        "832C711135FA54EE8145CA34EB634E3E" as holds_btree:
            inlineencodings::Handle<blobencodings::UTF8String>;
        /// UML composition edge (`?src_item @uml_composes ?dst_item`, field of struct/enum/union -> struct/enum/union/type).
        "A8545D8F224EB423F2220E2D5F266070" as uml_composes: inlineencodings::GenId;
        /// General non-field UML dependency (`?src_item @uml_uses ?dst_item`, e.g. impl/fn referencing a type).
        "E8B91F48F114E182BDF61E42BA572A97" as uml_uses: inlineencodings::GenId;
        /// Staged intermediate: placement in selected scan (`?pl @pl_in_scope ?scope`).
        "11538BB3E49F112F3D457B53573F11E5" as pl_in_scope: inlineencodings::GenId;
        /// Staged intermediate: resolved type occurrence -> declaration (`?occ @resolved_binds ?decl`).
        "EF7E04E17B30ECA1E318FF1B7D11E293" as resolved_binds: inlineencodings::GenId;
        /// Staged intermediate: declaration -> item in selected scan (`?decl @decl_item ?item`).
        "986CCE37DE693BFD187735955E230363" as decl_item: inlineencodings::GenId;
        /// Staged intermediate: item -> referenced in-revision type item (`?src @item_type_ref ?dst`).
        "634656ED82B2552D6E7FD5BF9EF8A922" as item_type_ref: inlineencodings::GenId;
    }
}

#[test]
fn extract_field_and_alias_types_skips_docs_bounds_and_generics() {
    let source = r#"
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, RwLock};

/// Doc comment mentioning BTreeSet and FakeDocType — must NOT be extracted.
#[derive(Debug, Clone)]
pub struct RichStruct<'a, K: Ord + BoundOnlyTrait, V>
where
    V: Clone + WhereOnlyTrait,
{
    pub map: Option<Arc<RwLock<std::collections::BTreeMap<K, Vec<Row>>>>>,
    pub slice: &'a [u8; 4],
    pub tup: (u32, *const RawCell),
    pub cb: fn(InputArg) -> OutputVal,
    pub obj: Box<dyn MyTrait<Item = AssocVal>>,
    pub proj: <K as AssocTrait>::Target,
    pub own_generic: V,
}

/// Enum mentioning FakeEnumDoc in docs only.
pub enum RichEnum<T: EnumBoundOnly> {
    Unit,
    Tuple(std::collections::BTreeSet<u64>, T),
    Named { inner: NestedItem },
}

pub union RawUnion {
    pub a: u64,
    pub b: std::mem::ManuallyDrop<InnerPayload>,
}

/// Alias mentioning FakeAliasDoc in docs only.
pub type StoreAlias<K: AliasBoundOnly, V> = std::collections::BTreeMap<K, V>;

pub struct Wrapper<T>(T);

pub trait Carrier<U: TraitBoundOnly> {
    type DefaultAssoc = Box<U>;
}

impl<T: ImplBoundOnly> Carrier<T> for Wrapper<T> {
    type DefaultAssoc = std::collections::BTreeSet<T>;
}

pub fn standalone_fn() {
    let _scratch: BTreeMap<u64, u64> = BTreeMap::new();
}
"#;

    let extracted = extract::extract(source, Language::Rust);
    assert!(extracted.parse_error.is_none());

    let find_item = |kind: ItemKind, name: &str| {
        extracted
            .items
            .iter()
            .find(|item| item.kind == kind && item.name.as_deref() == Some(name))
            .unwrap_or_else(|| panic!("missing {kind:?} {name}"))
    };

    let rich = find_item(ItemKind::Struct, "RichStruct");
    for expected in [
        "Option",
        "Arc",
        "RwLock",
        "std::collections::BTreeMap",
        "BTreeMap",
        "Vec",
        "Row",
        "u8",
        "u32",
        "RawCell",
        "InputArg",
        "OutputVal",
        "Box",
        "MyTrait",
        "AssocVal",
    ] {
        assert!(
            rich.field_types.contains(expected),
            "RichStruct missing field_type {expected:?}; got {:?}",
            rich.field_types
        );
    }
    for forbidden in [
        "BTreeSet",
        "FakeDocType",
        "Debug",
        "Clone",
        "Ord",
        "BoundOnlyTrait",
        "WhereOnlyTrait",
        "K",
        "V",
        "std",
        "std::collections",
    ] {
        assert!(
            !rich.field_types.contains(forbidden),
            "RichStruct unexpectedly contains field_type {forbidden:?}; got {:?}",
            rich.field_types
        );
    }
    assert!(rich.alias_types.is_empty());

    let rich_enum = find_item(ItemKind::Enum, "RichEnum");
    for expected in [
        "std::collections::BTreeSet",
        "BTreeSet",
        "u64",
        "NestedItem",
    ] {
        assert!(
            rich_enum.field_types.contains(expected),
            "RichEnum missing field_type {expected:?}; got {:?}",
            rich_enum.field_types
        );
    }
    for forbidden in ["FakeEnumDoc", "EnumBoundOnly", "T"] {
        assert!(
            !rich_enum.field_types.contains(forbidden),
            "RichEnum unexpectedly contains field_type {forbidden:?}; got {:?}",
            rich_enum.field_types
        );
    }

    let raw_union = find_item(ItemKind::Union, "RawUnion");
    for expected in [
        "u64",
        "std::mem::ManuallyDrop",
        "ManuallyDrop",
        "InnerPayload",
    ] {
        assert!(
            raw_union.field_types.contains(expected),
            "RawUnion missing field_type {expected:?}; got {:?}",
            raw_union.field_types
        );
    }

    let alias = find_item(ItemKind::Type, "StoreAlias");
    assert!(alias.field_types.is_empty());
    assert!(alias.alias_types.contains("std::collections::BTreeMap"));
    assert!(alias.alias_types.contains("BTreeMap"));
    for forbidden in ["FakeAliasDoc", "AliasBoundOnly", "K", "V"] {
        assert!(
            !alias.alias_types.contains(forbidden),
            "StoreAlias unexpectedly contains alias_type {forbidden:?}; got {:?}",
            alias.alias_types
        );
    }

    let assoc_types: Vec<_> = extracted
        .items
        .iter()
        .filter(|item| item.kind == ItemKind::Type && item.name.as_deref() == Some("DefaultAssoc"))
        .collect();
    assert_eq!(assoc_types.len(), 2);
    let trait_assoc = assoc_types
        .iter()
        .find(|item| item.alias_types.contains("Box"))
        .expect("trait DefaultAssoc should extract Box");
    assert!(
        !trait_assoc.alias_types.contains("U"),
        "trait DefaultAssoc must exclude parent generic U: {:?}",
        trait_assoc.alias_types
    );
    let impl_assoc = assoc_types
        .iter()
        .find(|item| item.alias_types.contains("BTreeSet"))
        .expect("impl DefaultAssoc should extract BTreeSet");
    assert!(impl_assoc
        .alias_types
        .contains("std::collections::BTreeSet"));
    assert!(
        !impl_assoc.alias_types.contains("T"),
        "impl DefaultAssoc must exclude parent generic T: {:?}",
        impl_assoc.alias_types
    );

    let func = find_item(ItemKind::Fn, "standalone_fn");
    assert!(func.field_types.is_empty());
    assert!(func.alias_types.is_empty());
}

#[test]
fn v1_to_v2_reingest_reannotates_same_entities_and_second_run_is_noop() {
    let dir = tempfile::tempdir().unwrap();
    let repo = dir.path().join("upgrade-fixture");
    fs::create_dir_all(repo.join("src")).unwrap();
    let src = r#"
use std::collections::{BTreeMap, BTreeSet};

pub type IdSet = BTreeSet<u64>;

pub struct StateHolder {
    pub index: BTreeMap<u64, IdSet>,
}
"#;
    fs::write(repo.join("src/lib.rs"), src).unwrap();
    code_git::initialize(&repo);

    let pile = dir.path().join("code.pile");
    let key = dir.path().join("code.key");
    fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();

    // Stage a synthetic pure rust-syn-v1 scan directly (no v2 unit mark, no
    // field_type/alias_type), simulating a pile ingested before rust-syn-v2.
    let commit = std::process::Command::new("git")
        .args(["-C", repo.to_str().unwrap(), "rev-parse", "HEAD"])
        .output()
        .unwrap();
    assert!(commit.status.success());
    let commit_sha = String::from_utf8(commit.stdout).unwrap().trim().to_owned();
    let ref_name_out = std::process::Command::new("git")
        .args([
            "-C",
            repo.to_str().unwrap(),
            "symbolic-ref",
            "--short",
            "HEAD",
        ])
        .output()
        .unwrap();
    let ref_name = String::from_utf8(ref_name_out.stdout)
        .unwrap()
        .trim()
        .to_owned();

    let extracted = extract::extract(src, Language::Rust);
    let mut v1_frag = Fragment::empty();
    let v1_law = v1_frag.put::<blobencodings::UTF8String, _>(EXTRACTOR_RUST_SYN_V1_LAW.to_owned());
    let v1_name =
        v1_frag.put::<blobencodings::UTF8String, _>(EXTRACTOR_RUST_SYN_V1_NAME.to_owned());
    v1_frag += entity! { ExclusiveId::force_ref(&EXTRACTOR_RUST_SYN_V1) @
        metadata::name: v1_name,
        metadata::description: v1_law,
    };

    let repo_h = v1_frag.put::<blobencodings::UTF8String, _>("upgrade-fixture".to_owned());
    let commit_h = v1_frag.put::<blobencodings::UTF8String, _>(commit_sha.clone());
    let scan_core = code::scan_core(repo_h, commit_h);
    let scan_id = scan_core.root().unwrap();
    v1_frag += scan_core;
    let mode_h = v1_frag.put::<blobencodings::UTF8String, _>("commit".to_owned());
    v1_frag += entity! { ExclusiveId::force_ref(&scan_id) @
        metadata::created_at: faculties::clock::point_now().unwrap(),
        metadata::description: mode_h,
        attrs::extractor: &EXTRACTOR_RUST_SYN_V1,
    };
    let ref_h = v1_frag.put::<blobencodings::UTF8String, _>(ref_name);
    let mark_core = code::ref_mark_core(scan_id, ref_h);
    let mark_id = mark_core.root().unwrap();
    v1_frag += mark_core;
    v1_frag += code::ref_mark_seen(mark_id, faculties::clock::point_now().unwrap());

    let path_h = v1_frag.put::<blobencodings::UTF8String, _>("src/lib.rs".to_owned());
    let content_h = v1_frag
        .put::<blobencodings::RawBytes, _>(anybytes::Bytes::from_source(src.as_bytes().to_vec()));
    let u_core = code::unit_core(repo_h, path_h, content_h);
    let v1_unit_id = u_core.root().unwrap();
    v1_frag += u_core;
    v1_frag += entity! { ExclusiveId::force_ref(&v1_unit_id) @
        attrs::language: Language::Rust.name(),
    };
    v1_frag += code::scan_holds(scan_id, v1_unit_id);

    let mut v1_item_ids: BTreeMap<String, Id> = BTreeMap::new();
    let mut v1_placement_ids: BTreeSet<Id> = BTreeSet::new();
    for decl in &extracted.items {
        let tok_h = v1_frag.put::<blobencodings::UTF8String, _>(decl.tokens.clone());
        let ic = code::item_core(tok_h);
        let item_id = ic.root().unwrap();
        v1_frag += ic;
        let name_h = decl
            .name
            .as_ref()
            .map(|n| v1_frag.put::<blobencodings::UTF8String, _>(n.clone()));
        v1_frag += entity! { ExclusiveId::force_ref(&item_id) @
            attrs::kind: decl.kind.name(),
            attrs::visibility: decl.visibility.name(),
            metadata::name?: name_h,
        };
        let pc = code::placement_core(v1_unit_id, item_id, decl.span.to_inline());
        v1_placement_ids.insert(pc.root().unwrap());
        v1_frag += pc;
        if let Some(name) = &decl.name {
            v1_item_ids.insert(name.clone(), item_id);
        }
    }

    {
        let mut writer = CodeImportWriter::open(&pile, Some(&key)).unwrap();
        writer.stage_fragment(v1_frag).unwrap();
        writer.close(Ok(())).unwrap();
    }

    // Untouched v1 scan reports extractor rust-syn-v1.
    let reader = Code::new(pile.clone(), Some(key.clone()));
    let v1_stats = reader.stats(&Filter::default()).unwrap();
    assert_eq!(v1_stats.provenance.extractor, EXTRACTOR_RUST_SYN_V1_NAME);

    // Re-ingest under rust-syn-v2: must re-extract the v1 unit ONCE, keeping
    // the exact same unit, item, and placement IDs while adding field_type,
    // alias_type, and the v2 coverage mark.
    let first = reader
        .ingest(&[repo.clone()], &IngestOptions::default())
        .unwrap();
    assert_eq!(first.repos.len(), 1);
    assert_eq!(
        first.repos[0].files_parsed, 1,
        "v1 unit must be re-extracted once under rust-syn-v2"
    );
    assert!(first.repos[0].commits >= 1);

    let upgraded_stats = reader.stats(&Filter::default()).unwrap();
    assert!(
        upgraded_stats
            .provenance
            .extractor
            .contains(EXTRACTOR_RUST_SYN_V2_NAME),
        "upgraded scan provenance must report rust-syn-v2, got {}",
        upgraded_stats.provenance.extractor
    );

    // Verify exact entity preservation and additive annotations via CodeImportWriter::published().
    let writer = CodeImportWriter::open(&pile, Some(&key)).unwrap();
    let facts = writer.published().clone();
    let units: BTreeSet<Id> = find!(
        u: Id,
        pattern!(&facts, [{ ?u @ metadata::tag: &KIND_UNIT }])
    )
    .collect();
    assert_eq!(units, BTreeSet::from([v1_unit_id]));
    assert!(
        exists!(
            (),
            pattern!(&facts, [{ v1_unit_id @ attrs::extractor: &EXTRACTOR_RUST_SYN_V2 }])
        ),
        "upgraded unit must carry v2 coverage mark"
    );
    assert!(
        exists!(
            (),
            pattern!(&facts, [{ scan_id @ attrs::extractor: &EXTRACTOR_RUST_SYN_V2 }])
        ),
        "upgraded scan must carry v2 extractor mark"
    );

    let placements: BTreeSet<Id> = find!(
        p: Id,
        pattern!(&facts, [{ ?p @ metadata::tag: &KIND_PLACEMENT }])
    )
    .collect();
    assert_eq!(placements, v1_placement_ids);

    let holder_id = v1_item_ids["StateHolder"];
    let alias_id = v1_item_ids["IdSet"];
    assert!(
        exists!(
            (),
            pattern!(&facts, [{ holder_id @ attrs::field_type: code::text_handle("BTreeMap") }])
        ),
        "StateHolder must be re-annotated with field_type BTreeMap on the same item id"
    );
    assert!(
        exists!(
            (),
            pattern!(&facts, [{ holder_id @ attrs::field_type: code::text_handle("IdSet") }])
        ),
        "StateHolder must be re-annotated with field_type IdSet"
    );
    assert!(
        exists!(
            (),
            pattern!(&facts, [{ alias_id @ attrs::alias_type: code::text_handle("BTreeSet") }])
        ),
        "IdSet must be re-annotated with alias_type BTreeSet on the same item id"
    );
    writer.close(Ok(())).unwrap();

    // Second ingest under v2 must be a zero-growth no-op.
    let second = reader
        .ingest(&[repo.clone()], &IngestOptions::default())
        .unwrap();
    assert_eq!(second.repos[0].files_parsed, 0);
    assert_eq!(second.repos[0].commits, 0);
}

struct StagedScan {
    scan: Id,
    facts: TribleSet,
    blobs: MemoryBlobStore,
}

fn stage_files(repo: &str, commit: &str, files: &[(String, Vec<u8>)]) -> StagedScan {
    let mut staged = Fragment::empty();
    let repo_h = staged.put::<blobencodings::UTF8String, _>(repo.to_owned());
    let commit_h = staged.put::<blobencodings::UTF8String, _>(commit.to_owned());
    let scan_core = code::scan_core(repo_h, commit_h);
    let scan = scan_core.root().expect("scan root");
    staged += scan_core;

    let mut sources: Vec<(String, Vec<u8>)> = files
        .iter()
        .filter(|(path, _)| Language::of_path(path).is_some())
        .cloned()
        .collect();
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

fn parse_rules(aliases: &[(&str, Id)], body: &str) -> (TribleSet, Vec<Id>) {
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

/// Snapshot-side geometric and binding-validity bridges for one scan.
///
/// Positive monotone Avalanche cannot evaluate `source_range` containment
/// arithmetic or `KIND_BINDING`'s negative `attrs::absent` path check inside
/// the fixpoint; computing both once per scan keeps every rule strictly
/// monotone and multi-revision sound.
fn build_scan_bridges(facts: &TribleSet, scan: Id) -> TribleSet {
    let mut out = TribleSet::new();

    let units: BTreeSet<Id> = find!(
        u: Id,
        pattern!(facts, [{ scan @ attrs::holds: ?u }])
    )
    .collect();

    let mut scan_paths: BTreeSet<code::TextHandle> = BTreeSet::new();
    let mut unit_declares: HashMap<Id, BTreeSet<Id>> = HashMap::new();
    for &unit in &units {
        for (path_h,) in
            find!((path_h: code::TextHandle), pattern!(facts, [{ unit @ attrs::path: ?path_h }]))
        {
            scan_paths.insert(path_h);
        }
        let decls: BTreeSet<Id> =
            find!(nf: Id, pattern!(facts, [{ unit @ attrs::declares: ?nf }])).collect();
        unit_declares.insert(unit, decls);
    }
    let all_declared: BTreeSet<Id> = unit_declares.values().flatten().copied().collect();

    let mut placements_by_unit: HashMap<Id, Vec<(Id, (u64, u64, u64, u64))>> = HashMap::new();
    for &unit in &units {
        let mut pls = Vec::new();
        for (pl, range) in find!(
            (pl: Id, range: code::SpanValue),
            pattern!(facts, [{ ?pl @ metadata::tag: &KIND_PLACEMENT, attrs::unit: unit, attrs::source_range: ?range }])
        ) {
            pls.push((pl, code::span_parts(range)));
        }
        placements_by_unit.insert(unit, pls);
    }

    let role_def = code::text_handle("definition");
    let role_type = code::text_handle("type");
    for (&unit, pls) in &placements_by_unit {
        for (occ, range, role) in find!(
            (occ: Id, range: code::SpanValue, role: code::TextHandle),
            pattern!(facts, [{ ?occ @
                metadata::tag: &KIND_OCCURRENCE,
                attrs::unit: unit,
                attrs::source_range: ?range,
                attrs::role: ?role,
            }])
        ) {
            if role != role_def && role != role_type {
                continue;
            }
            let occ_span = code::span_parts(range);
            let enclosing_pl = pls
                .iter()
                .filter(|(_, pspan)| contains_span(*pspan, occ_span))
                .min_by_key(|(_, pspan)| span_size(*pspan))
                .map(|(pl, _)| *pl);

            if let Some(pl) = enclosing_pl {
                let frag = entity! { ExclusiveId::force_ref(&pl) @ upward::encloses_occ: &occ };
                out += frag.into_parts().1;

                if role == role_def {
                    for (decl,) in
                        find!((decl: Id), pattern!(facts, [{ occ @ attrs::binds: ?decl }]))
                    {
                        let frag =
                            entity! { ExclusiveId::force_ref(&pl) @ upward::defines_decl: &decl };
                        out += frag.into_parts().1;
                    }
                }
            }

            // Check every environmental KIND_BINDING attached to `occ`.
            for (bind,) in find!(
                (bind: Id),
                pattern!(facts, [{ ?bind @ metadata::tag: &KIND_BINDING, attrs::occurrence: occ }])
            ) {
                let relies_ok = find!(nf: Id, pattern!(facts, [{ bind @ attrs::relies: ?nf }]))
                    .all(|nf| all_declared.contains(&nf));
                let present_ok =
                    find!(p: code::TextHandle, pattern!(facts, [{ bind @ attrs::present: ?p }]))
                        .all(|p| scan_paths.contains(&p));
                let absent_ok =
                    find!(p: code::TextHandle, pattern!(facts, [{ bind @ attrs::absent: ?p }]))
                        .all(|p| !scan_paths.contains(&p));
                if relies_ok && present_ok && absent_ok {
                    let frag =
                        entity! { ExclusiveId::force_ref(&bind) @ upward::binding_valid_in: &scan };
                    out += frag.into_parts().1;
                    if role == role_def {
                        if let Some(pl) = enclosing_pl {
                            for (decl,) in find!(
                                (decl: Id),
                                pattern!(facts, [{ bind @ attrs::binds: ?decl }])
                            ) {
                                let frag = entity! { ExclusiveId::force_ref(&pl) @ upward::defines_decl: &decl };
                                out += frag.into_parts().1;
                            }
                        }
                    }
                }
            }
        }
    }

    out
}

fn run_btree_and_uml_upward_compiler(
    facts: &TribleSet,
    scan: Id,
) -> (TribleSet, TerminationVerdict) {
    let mut aliases: Vec<(&str, Id)> = vec![
        ("holds", attrs::holds.id()),
        ("extractor", attrs::extractor.id()),
        ("unit", attrs::unit.id()),
        ("item", attrs::item.id()),
        ("kind", attrs::kind.id()),
        ("field_type", attrs::field_type.id()),
        ("alias_type", attrs::alias_type.id()),
        ("role", attrs::role.id()),
        ("binds", attrs::binds.id()),
        ("occurrence", attrs::occurrence.id()),
        ("tag", metadata::tag.id()),
        ("selected", upward::selected.id()),
        ("unit_in_scope", upward::unit_in_scope.id()),
        ("pl_in_scope", upward::pl_in_scope.id()),
        ("encloses_occ", upward::encloses_occ.id()),
        ("defines_decl", upward::defines_decl.id()),
        ("binding_valid_in", upward::binding_valid_in.id()),
        ("resolved_binds", upward::resolved_binds.id()),
        ("decl_item", upward::decl_item.id()),
        ("item_type_ref", upward::item_type_ref.id()),
        ("structural_type_edge", upward::structural_type_edge.id()),
        ("holds_btree_direct", upward::holds_btree_direct.id()),
        ("aliases_btree_direct", upward::aliases_btree_direct.id()),
        ("holds_btree", upward::holds_btree.id()),
        ("uml_composes", upward::uml_composes.id()),
        ("uml_uses", upward::uml_uses.id()),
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
        "bt",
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

    // R3a/b: Collapse own-file binds and scan-valid KIND_BINDING for `role: "type"`
    // occurrences into one binary relation `(?occ @resolved_binds ?decl)`.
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

    // R5: Item-to-item type reference across the selected scan (5-clause staged join).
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

    // R9a: Direct BTreeMap/BTreeSet in struct/enum/union fields.
    emit_rule(
        &[
            "?k_field utf8(\"struct\")",
            "?k_field utf8(\"enum\")",
            "?k_field utf8(\"union\")",
            "?bt utf8(\"BTreeMap\")",
            "?bt utf8(\"BTreeSet\")",
        ],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @item ?it)",
            "(?it @kind ?k_field)",
            "(?it @field_type ?bt)",
        ],
        &["(?it @holds_btree_direct ?bt)"],
    );

    // R9b: Direct BTreeMap/BTreeSet on type alias RHS.
    emit_rule(
        &[
            "?k_type utf8(\"type\")",
            "?bt utf8(\"BTreeMap\")",
            "?bt utf8(\"BTreeSet\")",
        ],
        &[
            "(?pl @pl_in_scope ?scope)",
            "(?pl @item ?it)",
            "(?it @kind ?k_type)",
            "(?it @alias_type ?bt)",
        ],
        &["(?it @aliases_btree_direct ?bt)"],
    );

    // R10: Transitive BTree* containment across fields and type aliases.
    emit_rule(
        &[],
        &["(?it @holds_btree_direct ?bt)"],
        &["(?it @holds_btree ?bt)"],
    );
    emit_rule(
        &[],
        &["(?it @aliases_btree_direct ?bt)"],
        &["(?it @holds_btree ?bt)"],
    );
    emit_rule(
        &[],
        &[
            "(?outer @structural_type_edge ?inner)",
            "(?inner @holds_btree ?bt)",
        ],
        &["(?outer @holds_btree ?bt)"],
    );

    let t0 = std::time::Instant::now();
    let (rule_facts, rule_revs) = parse_rules(&aliases, &rule_src);
    let report =
        analyze(&rule_facts, rule_revs.iter().copied()).expect("static analysis of upward rules");
    let verdict = report.termination.clone();
    let t_analyze = t0.elapsed();

    let scope = *ufoid();
    let t1 = std::time::Instant::now();
    let bridges = build_scan_bridges(facts, scan);
    let t_bridges = t1.elapsed();
    let select_facts = entity! { ExclusiveId::force_ref(&scan) @ upward::selected: &scope }
        .into_parts()
        .1;
    eprintln!(
        "[upward pre-advance] analyze={t_analyze:?} strata={} bridges={t_bridges:?} bridge_facts={}",
        report.strata.len(),
        bridges.len()
    );

    // Execute stratum-by-stratum using the topological Tarjan SCC order from
    // `reactive::analysis::analyze`, avoiding round-robin Batch::new churn across
    // unrelated strata on large (1.5M+ trible) fact sets.
    let t2 = std::time::Instant::now();
    let mut env = Environment::new();
    env.extend(facts);
    env.extend(&rule_facts);
    env.extend(&bridges);
    env.extend(&select_facts);
    let mut total_firings = 0usize;
    for (idx, stratum) in report.strata.iter().enumerate() {
        let ts = std::time::Instant::now();
        env.select(stratum.rules.iter().copied());
        let advance = env.advance(1_000_000).expect("advance upward stratum");
        assert_eq!(
            advance.progress,
            Progress::Quiescent,
            "upward compiler stratum {idx} must reach quiescence"
        );
        total_firings += advance.firings.len();
        eprintln!(
            "  stratum {idx} (rules={}): firings={} elapsed={:?}",
            stratum.rules.len(),
            advance.firings.len(),
            ts.elapsed()
        );
    }
    let t_advance = t2.elapsed();
    eprintln!(
        "[upward timings] total_firings={total_firings} advance={t_advance:?} derived_facts={}",
        env.facts().len()
    );
    (env.facts().clone(), verdict)
}

#[test]
fn avalanche_upward_compiler_traces_transitive_btree_aliases_and_uml_composition() {
    let rev1_files = vec![
        (
            "src/lib.rs".to_owned(),
            b"pub mod aliases;\npub mod inner;\npub mod outer;\n".to_vec(),
        ),
        (
            "src/aliases.rs".to_owned(),
            b"use std::collections::BTreeMap;\npub type Store<K, V> = BTreeMap<K, V>;\n".to_vec(),
        ),
        (
            "src/inner.rs".to_owned(),
            br#"
use crate::aliases::Store;

/// Mentions BTreeSet in a doc comment only.
pub struct Inner {
    pub table: Store<u64, String>,
}

pub enum State {
    Active(Inner),
    Empty,
}
"#
            .to_vec(),
        ),
        (
            "src/outer.rs".to_owned(),
            br#"
use std::collections::BTreeMap;
use crate::inner::{Inner, State};

pub struct Outer {
    pub state: Option<State>,
}

/// Uses a BTreeMap inside a helper method, NOT as retained state!
pub struct CleanStruct {
    pub count: usize,
}

impl CleanStruct {
    pub fn scratch(&self, _other: &Inner) -> usize {
        let mut tmp: BTreeMap<usize, usize> = BTreeMap::new();
        tmp.insert(self.count, 1);
        tmp.len()
    }
}
"#
            .to_vec(),
        ),
    ];

    // Revision 2 in the SAME shared pile switches `Store` to `PATCH`!
    let mut rev2_files = rev1_files.clone();
    rev2_files[1] = (
        "src/aliases.rs".to_owned(),
        b"pub struct Patch<K, V>(std::marker::PhantomData<(K, V)>);\npub type Store<K, V> = Patch<K, V>;\n".to_vec(),
    );

    let staged1 = stage_files("demo", "rev1", &rev1_files);
    let staged2 = stage_files("demo", "rev2", &rev2_files);

    let mut combined_facts = staged1.facts.clone();
    combined_facts += staged2.facts.clone();
    let mut combined_blobs = staged1.blobs.clone();
    // Copy blobs from staged2 for reading names.
    for (_, blob) in staged2.blobs.clone().snapshot().unwrap().iter() {
        let _ = BlobStorePut::put::<UnknownBlob, _>(&mut combined_blobs, blob);
    }

    let item_name = |item: Id| -> String {
        find!(
            h: code::TextHandle,
            pattern!(&combined_facts, [{ item @ metadata::name: ?h }])
        )
        .next()
        .map(|h| read_text(&combined_blobs, h))
        .unwrap_or_else(|| "<anon>".to_owned())
    };

    // Run on rev1 inside the shared two-revision pile.
    let (derived1, verdict) = run_btree_and_uml_upward_compiler(&combined_facts, staged1.scan);
    assert!(
        matches!(
            verdict,
            TerminationVerdict::WeaklyAcyclic {
                max_construct_rank: 0,
                ..
            }
        ),
        "upward rules must be statically certified Copy-only weakly acyclic, got {verdict:?}"
    );

    let rev1_btree_items: BTreeSet<String> = find!(
        (it: Id, _bt: code::TextHandle),
        pattern!(&derived1, [{ ?it @ upward::holds_btree: ?_bt }])
    )
    .map(|(it, _)| item_name(it))
    .collect();
    assert_eq!(
        rev1_btree_items,
        BTreeSet::from([
            "Inner".to_owned(),
            "Outer".to_owned(),
            "State".to_owned(),
            "Store".to_owned(),
        ]),
        "rev1 must trace Store -> Inner -> State -> Outer and NEVER flag CleanStruct"
    );

    // Check UML composition edges (*--) vs function-body uses (..>).
    let compositions: BTreeSet<(String, String)> = find!(
        (src: Id, dst: Id),
        pattern!(&derived1, [{ ?src @ upward::uml_composes: ?dst }])
    )
    .map(|(s, d)| (item_name(s), item_name(d)))
    .collect();
    assert!(compositions.contains(&("Outer".to_owned(), "State".to_owned())));
    assert!(compositions.contains(&("State".to_owned(), "Inner".to_owned())));
    assert!(compositions.contains(&("Inner".to_owned(), "Store".to_owned())));
    assert!(
        !compositions.iter().any(|(s, _)| s == "CleanStruct"),
        "CleanStruct has no UML composition to Inner: {compositions:?}"
    );

    let uses: BTreeSet<(String, String)> = find!(
        (src: Id, dst: Id),
        pattern!(&derived1, [{ ?src @ upward::uml_uses: ?dst }])
    )
    .map(|(s, d)| (item_name(s), item_name(d)))
    .collect();
    assert!(
        uses.contains(&("scratch".to_owned(), "Inner".to_owned())),
        "scratch fn should record uml_uses -> Inner; got {uses:?}"
    );

    // Multi-revision soundness: rev2 in the SAME shared pile must have ZERO BTree* items!
    let (derived2, _) = run_btree_and_uml_upward_compiler(&combined_facts, staged2.scan);
    let rev2_btree_items: BTreeSet<String> = find!(
        (it: Id, _bt: code::TextHandle),
        pattern!(&derived2, [{ ?it @ upward::holds_btree: ?_bt }])
    )
    .map(|(it, _)| item_name(it))
    .collect();
    assert!(
        rev2_btree_items.is_empty(),
        "rev2 must have zero BTree* items once Store switches to Patch, got {rev2_btree_items:?}"
    );
}

fn collect_rs_files(root: &Path, base: &Path, out: &mut Vec<(String, Vec<u8>)>) {
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, base, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            if let Ok(rel) = path.strip_prefix(base) {
                if let Ok(bytes) = fs::read(&path) {
                    out.push((rel.to_string_lossy().into_owned(), bytes));
                }
            }
        }
    }
}

#[test]
#[ignore = "real triblespace-core workspace audit; run explicitly with -- --ignored --nocapture"]
fn triblespace_core_real_btree_upward_audit() {
    let repo_root =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../triblespace-rs/triblespace-core");
    if !repo_root.join("src").is_dir() {
        eprintln!("skipping real triblespace-core audit (path not present)");
        return;
    }

    let mut files = Vec::new();
    collect_rs_files(&repo_root.join("src"), &repo_root, &mut files);
    if let Ok(cargo_toml) = fs::read(repo_root.join("Cargo.toml")) {
        files.push(("Cargo.toml".to_owned(), cargo_toml));
    }
    assert!(files.len() > 20, "expected real triblespace-core sources");

    let t_stage = std::time::Instant::now();
    let staged = stage_files("triblespace-core", "workspace", &files);
    eprintln!(
        "[triblespace-core stage_files] files={} facts={} elapsed={:?}",
        files.len(),
        staged.facts.len(),
        t_stage.elapsed()
    );
    let (derived, verdict) = run_btree_and_uml_upward_compiler(&staged.facts, staged.scan);
    assert!(matches!(
        verdict,
        TerminationVerdict::WeaklyAcyclic {
            max_construct_rank: 0,
            ..
        }
    ));

    // Every ingested unit must carry the v2 coverage mark.
    let unit_count =
        find!(u: Id, pattern!(&staged.facts, [{ staged.scan @ attrs::holds: ?u }])).count();
    let v2_unit_count = find!(
        u: Id,
        pattern!(&staged.facts, [
            { staged.scan @ attrs::holds: ?u },
            { ?u @ attrs::extractor: &EXTRACTOR_RUST_SYN_V2 },
        ])
    )
    .count();
    assert_eq!(unit_count, v2_unit_count);

    let mut direct_fields: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut direct_aliases: BTreeSet<(String, String, String)> = BTreeSet::new();
    let mut transitive_only: BTreeSet<(String, String, String)> = BTreeSet::new();

    let describe = |it: Id| -> (String, String) {
        let name = find!(
            h: code::TextHandle,
            pattern!(&staged.facts, [{ it @ metadata::name: ?h }])
        )
        .next()
        .map(|h| read_text(&staged.blobs, h))
        .unwrap_or_else(|| "<anon>".to_owned());
        let path = find!(
            p: code::TextHandle,
            pattern!(&staged.facts, [
                { _?pl @ metadata::tag: &KIND_PLACEMENT, attrs::item: it, attrs::unit: _?u },
                { _?u @ attrs::path: ?p },
            ])
        )
        .next()
        .map(|h| read_text(&staged.blobs, h))
        .unwrap_or_else(|| "?".to_owned());
        (path, name)
    };

    let direct_field_ids: BTreeSet<Id> = find!(
        (it: Id, bt: code::TextHandle),
        pattern!(&derived, [{ ?it @ upward::holds_btree_direct: ?bt }])
    )
    .map(|(it, bt)| {
        let (path, name) = describe(it);
        direct_fields.insert((path, name, read_text(&staged.blobs, bt)));
        it
    })
    .collect();

    let direct_alias_ids: BTreeSet<Id> = find!(
        (it: Id, bt: code::TextHandle),
        pattern!(&derived, [{ ?it @ upward::aliases_btree_direct: ?bt }])
    )
    .map(|(it, bt)| {
        let (path, name) = describe(it);
        direct_aliases.insert((path, name, read_text(&staged.blobs, bt)));
        it
    })
    .collect();

    for (it, bt) in find!(
        (it: Id, bt: code::TextHandle),
        pattern!(&derived, [{ ?it @ upward::holds_btree: ?bt }])
    ) {
        if !direct_field_ids.contains(&it) && !direct_alias_ids.contains(&it) {
            let (path, name) = describe(it);
            transitive_only.insert((path, name, read_text(&staged.blobs, bt)));
        }
    }

    // Compare against naive lexical `mentions` over structs in triblespace-core.
    let h_struct = code::text_handle("struct");
    let h_btreemap = code::text_handle("BTreeMap");
    let h_btreeset = code::text_handle("BTreeSet");
    let lexical_structs: BTreeSet<(String, String)> = find!(
        it: Id,
        pattern!(&staged.facts, [{ ?it @ metadata::tag: &KIND_ITEM, attrs::kind: h_struct, attrs::mentions: h_btreemap }])
    )
    .chain(find!(
        it: Id,
        pattern!(&staged.facts, [{ ?it @ metadata::tag: &KIND_ITEM, attrs::kind: h_struct, attrs::mentions: h_btreeset }])
    ))
    .map(describe)
    .collect();

    eprintln!(
        "=== triblespace-core/src upward BTree* audit ({unit_count} units) ===\n\
         lexical struct mentions: {}\n\
         direct field_type hits : {}\n\
         direct alias_type hits : {}\n\
         transitive-only hits   : {}",
        lexical_structs.len(),
        direct_fields.len(),
        direct_aliases.len(),
        transitive_only.len()
    );
    for (p, n, bt) in &direct_fields {
        eprintln!("  [DIRECT FIELD] {p} :: {n} -> {bt}");
    }
    for (p, n, bt) in &direct_aliases {
        eprintln!("  [DIRECT ALIAS] {p} :: {n} -> {bt}");
    }
    for (p, n, bt) in &transitive_only {
        eprintln!("  [TRANSITIVE  ] {p} :: {n} -> {bt}");
    }
    let structural_pairs: BTreeSet<(String, String)> = direct_fields
        .iter()
        .chain(direct_aliases.iter())
        .chain(transitive_only.iter())
        .map(|(p, n, _)| (p.clone(), n.clone()))
        .collect();
    for (p, n) in lexical_structs.difference(&structural_pairs) {
        eprintln!("  [LEXICAL-ONLY FALSE POSITIVE ELIMINATED] {p} :: {n}");
    }

    // Reactive runtime retained-state structs were migrated off direct BTree*
    // fields onto PATCH/Vec (triblespace-rs 6637f937 + fb2683d1). (They still
    // appear transitively via CachedRule -> Error::UnresolvedTerms(BTreeSet) and
    // CollectionEnvironment -> Resolution::Fork(BTreeSet).)
    for migrated in ["Environment", "CollectionEnvironment", "Batch"] {
        assert!(
            !direct_fields
                .iter()
                .any(|(p, n, _)| p.contains("reactive") && n == migrated),
            "expected reactive {migrated} to be absent from BTree* direct_fields; got {direct_fields:?}"
        );
    }
    assert!(
        direct_aliases
            .iter()
            .any(|(p, n, bt)| p.contains("generation") && n == "CommitContent" && bt == "BTreeSet"),
        "expected CommitContent -> BTreeSet alias to be surfaced in direct_aliases; got {direct_aliases:?}"
    );
    assert!(
        direct_fields
            .iter()
            .any(|(p, n, _)| p.contains("covered") && n == "Memo"),
        "expected covered::Memo to be surfaced in direct_fields; got {direct_fields:?}"
    );
}
