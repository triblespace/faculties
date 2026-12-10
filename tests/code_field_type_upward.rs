//! Behavioral tests for `rust-syn-v2` structural type extraction
//! (`attrs::field_type` / `attrs::alias_type` + per-unit coverage mark) and
//! pure monotone Avalanche upward compilation (`89df474a`).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::Path;

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::ingest::CodeImportWriter;
use faculties::code::mcp::Code as CodeMcp;
use faculties::code::operations::{Code, Filter, IngestOptions};
use faculties::code::upward::{self, attrs as upward_attrs, StructureRequest};
use faculties::code::{self, extract, navigate};
use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::schemas::code::{
    attrs, ItemKind, Language, EXTRACTOR_RUST_SYN_V1, EXTRACTOR_RUST_SYN_V1_LAW,
    EXTRACTOR_RUST_SYN_V1_NAME, EXTRACTOR_RUST_SYN_V2, EXTRACTOR_RUST_SYN_V2_NAME, KIND_ITEM,
    KIND_PLACEMENT, KIND_UNIT,
};
use faculties::storage::initialize_signer;
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::blob::{MemoryBlobStore, MemoryBlobStoreSnapshot};
use triblespace::core::metadata;
use triblespace::core::reactive::analysis::TerminationVerdict;
use triblespace::core::repo::{BlobStoreGet, BlobStorePut, SnapshotSource};
use triblespace::prelude::*;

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

fn run_btree_and_uml_upward_compiler(
    facts: &TribleSet,
    scan: Id,
) -> (TribleSet, TerminationVerdict) {
    let targets = vec!["BTreeMap".to_owned(), "BTreeSet".to_owned()];
    let compiled = upward::compile_scan(facts, scan, &targets).expect("compile_scan upward");
    eprintln!(
        "[upward timings] strata={} total_firings={} derived_facts={}",
        compiled.strata,
        compiled.total_firings,
        compiled.derived.len()
    );
    (compiled.derived, compiled.verdict)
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
        pattern!(&derived1, [{ ?it @ upward_attrs::holds_target: ?_bt }])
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
        pattern!(&derived1, [{ ?src @ upward_attrs::uml_composes: ?dst }])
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
        pattern!(&derived1, [{ ?src @ upward_attrs::uml_uses: ?dst }])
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
        pattern!(&derived2, [{ ?it @ upward_attrs::holds_target: ?_bt }])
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
    let t_compile = std::time::Instant::now();
    let (derived, verdict) = run_btree_and_uml_upward_compiler(&staged.facts, staged.scan);
    eprintln!(
        "[triblespace-core upward single-advance wave] elapsed={:?}",
        t_compile.elapsed()
    );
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
        pattern!(&derived, [{ ?it @ upward_attrs::holds_target_direct: ?bt }])
    )
    .map(|(it, bt)| {
        let (path, name) = describe(it);
        direct_fields.insert((path, name, read_text(&staged.blobs, bt)));
        it
    })
    .collect();

    let direct_alias_ids: BTreeSet<Id> = find!(
        (it: Id, bt: code::TextHandle),
        pattern!(&derived, [{ ?it @ upward_attrs::aliases_target_direct: ?bt }])
    )
    .map(|(it, bt)| {
        let (path, name) = describe(it);
        direct_aliases.insert((path, name, read_text(&staged.blobs, bt)));
        it
    })
    .collect();

    for (it, bt) in find!(
        (it: Id, bt: code::TextHandle),
        pattern!(&derived, [{ ?it @ upward_attrs::holds_target: ?bt }])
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

    // Core retained-state structs migrated off direct BTree* fields onto PATCH/Vec
    // (triblespace-rs 6637f937, fb2683d1, 9d404bd5, 8982c3f9).
    for (module, migrated) in [
        ("reactive", "Environment"),
        ("reactive", "CollectionEnvironment"),
        ("reactive", "Batch"),
        ("lww_register", "LwwQuery"),
        ("objectstore", "ObjectStoreSnapshot"),
        ("covered", "Memo"),
    ] {
        assert!(
            !direct_fields
                .iter()
                .any(|(p, n, _)| p.contains(module) && n == migrated),
            "expected {module}::{migrated} to be absent from BTree* direct_fields; got {direct_fields:?}"
        );
    }
    assert!(
        direct_aliases
            .iter()
            .any(|(p, n, bt)| p.contains("generation") && n == "CommitContent" && bt == "BTreeSet"),
        "expected CommitContent -> BTreeSet alias to be surfaced in direct_aliases; got {direct_aliases:?}"
    );
}

#[test]
fn code_structure_live_pile_and_mcp_supports_arbitrary_holds_uml_and_refuses_v1() {
    let tmp = tempfile::tempdir().unwrap();
    let pile = tmp.path().join("code-structure.pile");
    let key = tmp.path().join("self.key");
    fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();

    // Repo 1: ingested with ordinary rust-syn-v2, holding a custom MutexGuard
    // alias + transitive wrapper + doc-only false positive.
    let repo_v2 = tmp.path().join("demo-v2");
    fs::create_dir_all(repo_v2.join("src")).unwrap();
    fs::write(
        repo_v2.join("src/lib.rs"),
        "pub mod lock;\npub mod outer;\n",
    )
    .unwrap();
    fs::write(
        repo_v2.join("src/lock.rs"),
        "use std::sync::MutexGuard;\npub type Lock<'a, T> = MutexGuard<'a, T>;\npub struct Inner<'a> { pub g: Lock<'a, u32> }\n",
    )
    .unwrap();
    fs::write(
        repo_v2.join("src/outer.rs"),
        "use std::sync::MutexGuard;\nuse crate::lock::Inner;\npub struct BoundOnly<T> where T: PartialEq<MutexGuard<'static, u32>> { pub n: usize }\npub struct Outer<'a> { pub inner: Inner<'a> }\n",
    )
    .unwrap();
    code_git::initialize(&repo_v2);

    let code_ops = Code::new(pile.clone(), Some(key.clone()));
    code_ops
        .ingest(&[repo_v2.clone()], &IngestOptions::default())
        .unwrap();

    // 1. Live-pile Code::structure with arbitrary `--holds MutexGuard` and `--uml`.
    let report = code_ops
        .structure(&StructureRequest {
            filter: Filter {
                repo: Some("demo-v2".to_owned()),
                ..Filter::default()
            },
            holds: vec!["MutexGuard".to_owned()],
            path_prefix: None,
            include_uml: true,
            uml_limit: 50,
        })
        .unwrap();
    assert_eq!(report.total_units, 3);
    assert_eq!(report.v2_units, 3);
    assert!(report.nav_covered);
    assert_eq!(report.direct_aliases.len(), 1);
    assert_eq!(report.direct_aliases[0].item, "Lock");
    assert_eq!(report.direct_aliases[0].target_type, "MutexGuard");
    assert_eq!(
        report
            .transitive_only
            .iter()
            .map(|h| (h.item.as_str(), h.witness.clone()))
            .collect::<BTreeMap<_, _>>(),
        BTreeMap::from([
            ("Inner", vec!["Lock".to_owned()]),
            (
                "Outer",
                vec!["src/lock.rs::Inner".to_owned(), "Lock".to_owned()]
            ),
        ])
    );
    assert!(
        report
            .lexical_only_eliminated
            .iter()
            .any(|(_, item, t)| item == "BoundOnly" && t == "MutexGuard"),
        "expected BoundOnly lexical false positive to be surfaced; got {:?}",
        report.lexical_only_eliminated
    );
    assert!(
        report
            .uml_composes
            .iter()
            .any(|e| e.src_name == "Outer" && e.dst_name == "Inner"),
        "expected Outer *-- Inner composition edge; got {:?}",
        report.uml_composes
    );

    // 2. Path prefix scopes displayed results cleanly.
    let scoped = code_ops
        .structure(&StructureRequest {
            filter: Filter {
                repo: Some("demo-v2".to_owned()),
                ..Filter::default()
            },
            holds: vec!["MutexGuard".to_owned()],
            path_prefix: Some("src/outer.rs".to_owned()),
            include_uml: false,
            uml_limit: 50,
        })
        .unwrap();
    assert!(scoped.direct_aliases.is_empty());
    assert_eq!(scoped.transitive_only.len(), 1);
    assert_eq!(scoped.transitive_only[0].item, "Outer");

    // 3. MCP code_structure renders Mermaid classDiagram, containment hits, and boundary.
    let mcp = CodeMcp::new(pile.clone(), Some(key.clone()));
    let mut rendered = String::new();
    {
        let mut emit = |part: Part| -> anyhow::Result<()> {
            if let Part::Text { text } = part {
                rendered.push_str(&text);
            }
            Ok(())
        };
        let mut out = Out::new(&mut emit);
        mcp.call(
            "code_structure",
            anybytes::Bytes::from_source(
                r#"{"repo":"demo-v2","holds":["MutexGuard"],"uml":true}"#
                    .as_bytes()
                    .to_vec(),
            ),
            &mut out,
        )
        .unwrap();
    }
    assert!(rendered.contains("direct alias_type: 1"), "{rendered}");
    assert!(rendered.contains("transitive-only: 2"), "{rendered}");
    assert!(
        rendered.contains("[via src/lock.rs::Inner -> Lock]"),
        "expected shortest witness chain in MCP output; got:\n{rendered}"
    );
    assert!(rendered.contains("[via Lock]"), "{rendered}");
    assert!(rendered.contains("```mermaid\nclassDiagram"), "{rendered}");
    assert!(rendered.contains("*--"), "{rendered}");
    assert!(rendered.contains("boundary:"), "{rendered}");

    // 4. Legacy v1-only scan in a separate pile must REFUSE `--holds` loudly
    // rather than returning a false "0 hits" answer.
    let pile_v1 = tmp.path().join("legacy-v1.pile");
    let key_v1 = tmp.path().join("legacy-v1.key");
    fs::File::create(&pile_v1).unwrap();
    initialize_signer(&pile_v1, Some(&key_v1)).unwrap();

    let v1_src =
        "use std::collections::BTreeMap;\npub struct Legacy { pub m: BTreeMap<u32, u32> }\n";
    let mut legacy = Fragment::empty();
    let v1_law = legacy.put::<blobencodings::UTF8String, _>(EXTRACTOR_RUST_SYN_V1_LAW.to_owned());
    let v1_name = legacy.put::<blobencodings::UTF8String, _>(EXTRACTOR_RUST_SYN_V1_NAME.to_owned());
    legacy += entity! { ExclusiveId::force_ref(&EXTRACTOR_RUST_SYN_V1) @
        metadata::name: v1_name,
        metadata::description: v1_law,
    };
    let repo_h = legacy.put::<blobencodings::UTF8String, _>("legacy-v1".to_owned());
    let commit_h = legacy.put::<blobencodings::UTF8String, _>("v1only".to_owned());
    let scan_core = code::scan_core(repo_h, commit_h);
    let scan_id = scan_core.root().unwrap();
    legacy += scan_core;
    let mode_h = legacy.put::<blobencodings::UTF8String, _>("commit".to_owned());
    legacy += entity! { ExclusiveId::force_ref(&scan_id) @
        metadata::created_at: faculties::clock::point_now().unwrap(),
        metadata::description: mode_h,
        attrs::extractor: &EXTRACTOR_RUST_SYN_V1,
    };
    let path_h = legacy.put::<blobencodings::UTF8String, _>("src/lib.rs".to_owned());
    let content_h = legacy.put::<blobencodings::RawBytes, _>(anybytes::Bytes::from_source(
        v1_src.as_bytes().to_vec(),
    ));
    let u_core = code::unit_core(repo_h, path_h, content_h);
    let unit_id = u_core.root().unwrap();
    legacy += u_core;
    legacy += entity! { ExclusiveId::force_ref(&unit_id) @
        attrs::language: Language::Rust.name(),
    };
    legacy += code::scan_holds(scan_id, unit_id);

    {
        let mut writer = CodeImportWriter::open(&pile_v1, Some(&key_v1)).unwrap();
        writer.stage_fragment(legacy).unwrap();
        writer.close(Ok(())).unwrap();
    }

    let v1_ops = Code::new(pile_v1, Some(key_v1));
    let err = v1_ops
        .structure(&StructureRequest {
            filter: Filter {
                repo: Some("legacy-v1".to_owned()),
                ..Filter::default()
            },
            holds: vec!["BTreeMap".to_owned()],
            path_prefix: None,
            include_uml: false,
            uml_limit: 50,
        })
        .unwrap_err();
    assert!(
        err.to_string().contains("0/1 rust-syn-v2 units"),
        "expected loud v1-only refusal, got: {err:#}"
    );
}
