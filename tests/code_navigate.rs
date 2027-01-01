//! `code def` and `code refs` over a fixture repository and a scratch pile.
//!
//! The fixture's point: `gamma.rs` and `delta.rs` hold a byte-identical
//! `pub fn run(x: u8) -> u8 { helper(x) }`, so the catalogue holds ONE item
//! with two placements and identical mentions, but `gamma` imports
//! `alpha::helper` and `delta` imports `beta::helper`. Only the occurrence's
//! own position and its file's imports can tell the two callers apart.
//!
//! Bindings are resolved at ingest and stored; the queries read them only.
//! Resolution counts are tracked per thread so tests run in parallel without
//! serializing.

use std::fs;
use std::path::{Path, PathBuf};

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::navigate::resolve::resolutions;
use faculties::code::navigate::{self, Bound, Selection};
use faculties::code::operations::{Code, Filter, IngestOptions, Revision};
use faculties::out::{Out, Part};
use faculties::storage::initialize_signer;

const MANIFEST: &str = "[package]\nname = \"nav-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";
const LIB: &str =
    "pub mod alpha;\npub mod beta;\npub mod delta;\npub mod epsilon;\npub mod gamma;\n";
const ALPHA: &str = "/// Adds one.\npub fn helper(x: u8) -> u8 {\n    x + 1\n}\n";
const BETA: &str = "/// Doubles.\npub fn helper(x: u8) -> u8 {\n    x * 2\n}\n";
const GAMMA: &str = "use crate::alpha::helper;\n\npub fn run(x: u8) -> u8 {\n    helper(x)\n}\n";
const DELTA: &str = "use crate::beta::helper;\n\npub fn run(x: u8) -> u8 {\n    helper(x)\n}\n";
const EPSILON: &str = r#"use crate::beta::helper as twice;

pub trait Helper {
    fn helper(&self) -> u8;
}

pub fn both(x: u8) -> u8 {
    crate::alpha::helper(x) + twice(x)
}

pub fn shadowed(helper: u8) -> u8 {
    helper
}

pub fn method(value: &dyn Helper) -> u8 {
    value.helper()
}

pub fn noisy() -> String {
    format!("{}", crate::alpha::helper(1))
}
"#;

fn demo() -> Vec<(&'static str, String)> {
    [
        ("Cargo.toml", MANIFEST),
        ("src/lib.rs", LIB),
        ("src/alpha.rs", ALPHA),
        ("src/beta.rs", BETA),
        ("src/gamma.rs", GAMMA),
        ("src/delta.rs", DELTA),
        ("src/epsilon.rs", EPSILON),
    ]
    .into_iter()
    .map(|(path, text)| (path, text.to_owned()))
    .collect()
}

struct Fixture {
    _directory: tempfile::TempDir,
    repo: PathBuf,
    pile: PathBuf,
    key: PathBuf,
}

impl Fixture {
    fn new(files: Vec<(&str, String)>) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("nav-demo");
        fs::create_dir_all(repo.join("src")).unwrap();
        for (path, text) in files {
            fs::write(repo.join(path), text).unwrap();
        }
        code_git::initialize(&repo);
        let pile = directory.path().join("code.pile");
        let key = directory.path().join("code.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            _directory: directory,
            repo,
            pile,
            key,
        }
    }

    fn code(&self) -> Code {
        Code::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn ingest(&self) {
        self.code()
            .ingest(&[self.repo.clone()], &IngestOptions::default())
            .expect("ingest the fixture");
    }

    fn head(&self) -> String {
        head(&self.repo)
    }

    fn at_head(&self) -> Filter {
        at(&format!("nav-demo@{}", &self.head()[..8]))
    }
}

fn commit_tree(dir: &Path, msg: &str) {
    let repo = git2::Repository::open(dir).unwrap();
    let mut index = repo.index().unwrap();
    index.remove_all(["*"], None).unwrap();
    index
        .add_all(["."], git2::IndexAddOption::DEFAULT, None)
        .unwrap();
    index.write().unwrap();
    let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
    let parent = repo.head().unwrap().peel_to_commit().unwrap();
    let sig = git2::Signature::new(
        "fixture",
        "fixture@example.invalid",
        &git2::Time::new(7200, 0),
    )
    .unwrap();
    repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &[&parent])
        .unwrap();
}

fn head(repo: &Path) -> String {
    git2::Repository::open(repo)
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id()
        .to_string()
}

fn at(selector: &str) -> Filter {
    Filter {
        kind: None,
        repo: Some("nav-demo".to_owned()),
        revision: Revision::parse(Some(selector)),
    }
}

fn select(raw: &str) -> Selection {
    Selection::parse(raw).unwrap()
}

fn bound(definition: &navigate::Definition) -> String {
    match definition.declaration() {
        Some(declaration) => declaration.site.label(),
        None => panic!("expected one declaration, got {:?}", definition.answers),
    }
}

fn unresolved(definition: &navigate::Definition) -> String {
    match definition.answers.as_slice() {
        [answer] => match &answer.bound {
            Bound::Unresolved(reason) => reason.clone(),
            other => panic!("expected unresolved, got {other:?}"),
        },
        other => panic!("expected one answer, got {other:?}"),
    }
}

fn collect(render: impl FnOnce(&mut Out<'_>) -> anyhow::Result<()>) -> String {
    let mut text = String::new();
    let mut emit = |part: Part| {
        if let Part::Text { text: part } = part {
            text.push_str(&part);
        }
        Ok(())
    };
    render(&mut Out::new(&mut emit)).unwrap();
    text
}

/// The unit each Rust file of `files` would be catalogued under in an empty
/// pile, for staging bindings with no ingest in front of them.
fn fresh_units(
    repo: &str,
    files: &[(String, Vec<u8>)],
) -> std::collections::HashMap<String, triblespace::prelude::Id> {
    use faculties::code as catalogue;
    files
        .iter()
        .map(|(path, bytes)| {
            let core = catalogue::unit_core(
                catalogue::text_handle(repo),
                catalogue::text_handle(path),
                catalogue::bytes_handle(bytes),
            );
            (path.clone(), core.root().unwrap())
        })
        .collect()
}

#[test]
fn one_spelling_in_identical_bodies_binds_to_two_definitions_by_import() {
    let fixture = Fixture::new(demo());
    fixture.ingest();
    let filter = fixture.at_head();
    let code = fixture.code();

    let gamma = code
        .definition(&select("src/gamma.rs:4:5"), &filter)
        .unwrap();
    let delta = code
        .definition(&select("src/delta.rs:4:5"), &filter)
        .unwrap();
    assert_eq!(bound(&gamma), "src/alpha.rs:2:8-2:14");
    assert_eq!(bound(&delta), "src/beta.rs:2:8-2:14");
    let spot = gamma.spot.as_ref().unwrap();
    assert_eq!(spot.site.label(), "src/gamma.rs:4:5-4:11");
    assert_eq!(spot.role, "call");
    // The binding names the facts it relied on in the files it went through.
    assert_eq!(
        gamma.answers[0].reads,
        vec!["src/alpha.rs helper = def:fn", "src/lib.rs alpha = def:mod"]
    );
    assert_eq!(gamma.answers[0].present, vec!["src/alpha.rs", "src/lib.rs"]);

    let (alpha, beta) = (
        gamma.catalogued.clone().unwrap(),
        delta.catalogued.clone().unwrap(),
    );
    assert_ne!(alpha.item, beta.item);
    assert_eq!((alpha.line, alpha.end_line), (2, 4));
    // The two callers are ONE item placed twice: identity is tokens, so
    // nothing stored per item could have split them.
    let run = code.find("run", &filter).unwrap();
    assert_eq!(run.hits.len(), 2);
    assert_eq!(run.hits[0].item, run.hits[1].item);

    let text = collect(|out| navigate::render::definition(&gamma, out));
    assert!(text.contains("fn helper  src/alpha.rs:2:8-2:14"), "{text}");
    assert!(text.contains("not compiler-checked"), "{text}");
    println!("--- code def src/gamma.rs:4:5\n{text}");
}

#[test]
fn references_invert_the_stored_relation_and_count_what_did_not_bind() {
    let fixture = Fixture::new(demo());
    fixture.ingest();
    let filter = fixture.at_head();
    let code = fixture.code();

    let alpha = code
        .references(&select("src/gamma.rs:4:5"), &filter)
        .unwrap();
    let sites: Vec<(String, &str)> = alpha
        .references
        .iter()
        .map(|r| (r.spot.site.label(), r.spot.role.as_str()))
        .collect();
    assert_eq!(
        sites,
        vec![
            ("src/alpha.rs:2:8-2:14".to_owned(), "definition"),
            ("src/epsilon.rs:8:19-8:25".to_owned(), "call"),
            ("src/gamma.rs:1:19-1:25".to_owned(), "import"),
            ("src/gamma.rs:4:5-4:11".to_owned(), "call"),
        ]
    );
    assert_eq!(alpha.references[3].within.as_deref(), Some("fn run"));
    // delta.rs's identical `helper(x)` is beta's: listed as bound elsewhere.
    assert!(
        alpha.elsewhere.iter().any(
            |(site, declaration)| site.label() == "src/delta.rs:4:5-4:11"
                && declaration == "fn helper src/beta.rs:2:8-2:14"
        )
    );
    let unbound: std::collections::BTreeMap<_, _> = alpha
        .unbound
        .iter()
        .map(|(reason, sites)| (reason.as_str(), sites.len()))
        .collect();
    assert_eq!(unbound.get("local"), Some(&1));
    assert_eq!(unbound.get("method"), Some(&1));
    assert_eq!(unbound.get("macro"), Some(&1));

    // From the definition site itself; the alias spelling is followed too.
    let beta = code
        .references(&select("src/beta.rs:2:8"), &filter)
        .unwrap();
    let sites: Vec<String> = beta
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert_eq!(
        sites,
        vec![
            "src/beta.rs:2:8-2:14",
            "src/delta.rs:1:18-1:24",
            "src/delta.rs:4:5-4:11",
            "src/epsilon.rs:1:18-1:24",
            "src/epsilon.rs:1:28-1:33",
            "src/epsilon.rs:8:31-8:36",
        ]
    );
    assert!(beta.spellings.contains("twice"));
    let text = collect(|out| navigate::render::references(&beta, 50, out));
    println!("--- code refs src/beta.rs:2:8\n{text}");
    assert!(text.contains("6 reference(s) to fn helper"), "{text}");
}

#[test]
fn saved_work_rebinds_and_the_previous_revision_is_unchanged() {
    let fixture = Fixture::new(demo());
    fixture.ingest();
    let commit = fixture.head();
    let previous = fixture.at_head();

    // Saved, uncommitted work: gamma now imports beta's helper.
    fs::write(
        fixture.repo.join("src/gamma.rs"),
        GAMMA.replace("crate::alpha::helper", "crate::beta::helper"),
    )
    .unwrap();
    fixture.ingest();
    let code = fixture.code();
    let selection = select("src/gamma.rs:4:5");

    let saved = code
        .definition(&selection, &at("nav-demo@worktree"))
        .unwrap();
    assert_eq!(bound(&saved), "src/beta.rs:2:8-2:14");
    assert!(saved.scan.commit.starts_with("worktree:"));

    let before = code.definition(&selection, &previous).unwrap();
    assert_eq!(bound(&before), "src/alpha.rs:2:8-2:14");
    assert_eq!(before.scan.commit, commit);
}

/// Astra's case: `gamma.rs` is byte-identical in both revisions (one unit,
/// one occurrence entity), and only a re-export in ANOTHER file changes. The
/// occurrence must bind differently per revision, and neither revision may
/// see the other's edge.
#[test]
fn a_binding_changed_only_by_another_file_does_not_leak_across_revisions() {
    let files = vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        (
            "src/lib.rs",
            "pub mod alpha;\npub mod beta;\npub mod gamma;\npub mod middle;\n".to_owned(),
        ),
        ("src/alpha.rs", ALPHA.to_owned()),
        ("src/beta.rs", BETA.to_owned()),
        (
            "src/middle.rs",
            "pub use crate::alpha::helper;\n".to_owned(),
        ),
        (
            "src/gamma.rs",
            "use crate::middle::helper;\n\npub fn run(x: u8) -> u8 {\n    helper(x)\n}\n"
                .to_owned(),
        ),
    ];
    let fixture = Fixture::new(files);
    fixture.ingest();
    let then = fixture.at_head();
    fs::write(
        fixture.repo.join("src/middle.rs"),
        "pub use crate::beta::helper;\n",
    )
    .unwrap();
    fixture.ingest();
    let now = at("nav-demo@worktree");
    let code = fixture.code();
    let call = select("src/gamma.rs:4:5");

    let before = code.definition(&call, &then).unwrap();
    let after = code.definition(&call, &now).unwrap();
    assert_eq!(bound(&before), "src/alpha.rs:2:8-2:14");
    assert_eq!(bound(&after), "src/beta.rs:2:8-2:14");
    // One occurrence entity, two binding entities, each with its own reads.
    assert_eq!(
        before.spot.as_ref().unwrap().id,
        after.spot.as_ref().unwrap().id
    );
    assert_ne!(before.answers[0].binding, after.answers[0].binding);
    assert!(
        before.answers[0]
            .reads
            .contains(&"src/middle.rs helper = use:crate::alpha::helper".to_owned())
    );
    assert!(
        after.answers[0]
            .reads
            .contains(&"src/middle.rs helper = use:crate::beta::helper".to_owned())
    );

    let called = |filter: &Filter, position: &str| -> Vec<String> {
        code.references(&select(position), filter)
            .unwrap()
            .references
            .into_iter()
            .map(|r| r.spot.site.label())
            .filter(|label| label.starts_with("src/gamma.rs"))
            .collect()
    };
    let gamma_refs = vec!["src/gamma.rs:1:20-1:26", "src/gamma.rs:4:5-4:11"];
    assert_eq!(called(&then, "src/alpha.rs:2:8"), gamma_refs);
    assert!(called(&now, "src/alpha.rs:2:8").is_empty());
    assert_eq!(called(&now, "src/beta.rs:2:8"), gamma_refs);
    assert!(called(&then, "src/beta.rs:2:8").is_empty());
}

#[test]
fn reads_after_reopening_resolve_nothing() {
    let fixture = Fixture::new(demo());
    fixture.ingest();
    let filter = fixture.at_head();
    let resolved_at_ingest = resolutions();
    assert!(resolved_at_ingest > 0);

    // A fresh store open, as a separate process would make.
    let code = fixture.code();
    let def = code
        .definition(&select("src/gamma.rs:4:5"), &filter)
        .unwrap();
    let refs = code
        .references(&select("src/beta.rs:2:8"), &filter)
        .unwrap();
    assert_eq!(bound(&def), "src/alpha.rs:2:8-2:14");
    assert_eq!(refs.references.len(), 6);
    assert_eq!(
        resolutions(),
        resolved_at_ingest,
        "a query ran the resolver"
    );
}

#[test]
fn unresolved_negative_and_wrong_inputs_say_so() {
    let fixture = Fixture::new(demo());
    fixture.ingest();
    let filter = fixture.at_head();
    let code = fixture.code();

    // A method of the same name is not bound to the free function.
    let method = code
        .definition(&select("src/epsilon.rs:16:11"), &filter)
        .unwrap();
    assert_eq!(unresolved(&method), "method");
    let text = collect(|out| navigate::render::definition(&method, out));
    assert!(text.starts_with("UNRESOLVED (method)"), "{text}");
    println!("--- code def src/epsilon.rs:16:11\n{text}");

    // A parameter shadows the import.
    let local = code
        .definition(&select("src/epsilon.rs:12:5"), &filter)
        .unwrap();
    assert_eq!(local.declaration().unwrap().kind, "local");
    assert_eq!(
        local.declaration().unwrap().site.label(),
        "src/epsilon.rs:11:17-11:23"
    );

    // `u8` names no declaration of this revision, so nothing is stored there.
    let std_type = code
        .definition(&select("src/gamma.rs:3:15"), &filter)
        .unwrap();
    assert!(std_type.spot.is_none());
    assert_eq!(std_type.on_line, vec![(8, "run".to_owned())]);
    let text = collect(|out| navigate::render::definition(&std_type, out));
    println!("--- code def src/gamma.rs:3:15\n{text}");

    // A path this revision does not hold, and a malformed position.
    let missing = code
        .definition(&select("src/zeta.rs:1:1"), &filter)
        .unwrap_err();
    assert!(
        missing.to_string().contains("not a file of nav-demo@"),
        "{missing}"
    );
    assert!(Selection::parse("src/gamma.rs:4").is_err());
}

#[test]
fn a_scan_catalogued_before_bindings_existed_is_refused_until_re_ingested() {
    let fixture = Fixture::new(demo());
    // Catalogue the commit the way a pre-binding ingest did: scan, units,
    // items, and no resolution.
    let commit = fixture.head();
    {
        use faculties::code::{self as catalogue, extract, ingest::CodeImportWriter};
        use faculties::schemas::code::Language;
        use triblespace::prelude::blobencodings::UTF8String;
        let mut writer = CodeImportWriter::open(&fixture.pile, Some(&fixture.key)).unwrap();
        let scan_core = catalogue::scan_core(
            catalogue::text_handle("nav-demo"),
            catalogue::text_handle(&commit),
        );
        let scan = scan_core.root().unwrap();
        let mut fragment = scan_core;
        fragment +=
            catalogue::scan_annotation(scan, faculties::clock::point_now().unwrap(), "commit");
        let _ = fragment.put::<UTF8String, _>("nav-demo".to_owned());
        let _ = fragment.put::<UTF8String, _>(commit.clone());
        writer.stage_fragment(fragment).unwrap();
        for (path, text) in demo() {
            let language = Language::of_path(path).unwrap();
            let extracted = extract::extract(&text, language);
            let (fragment, unit) =
                catalogue::unit_fragment("nav-demo", path, language, text.as_bytes(), &extracted);
            writer.stage_fragment(fragment).unwrap();
            writer
                .stage_fragment(catalogue::scan_holds(scan, unit))
                .unwrap();
        }
        writer.commit_unit().unwrap();
        writer.close(Ok(())).unwrap();
    }
    let filter = fixture.at_head();
    let refused = fixture
        .code()
        .definition(&select("src/gamma.rs:4:5"), &filter)
        .unwrap_err();
    assert!(
        refused.to_string().contains("has no stored Rust bindings"),
        "{refused}"
    );

    fixture.ingest();
    let def = fixture
        .code()
        .definition(&select("src/gamma.rs:4:5"), &filter)
        .unwrap();
    assert_eq!(bound(&def), "src/alpha.rs:2:8-2:14");
}

/// The faculties tree itself, catalogued into a scratch pile: what the stored
/// bindings cost against the catalogue alone, what one edit adds, and two real
/// callers that spell `render::definition` and mean different functions.
/// `NAV_REAL_DIR` defaults to this package's own directory.
#[test]
#[ignore = "real-tree measurement; reads the package's own sources"]
fn real_tree_cost_and_two_real_callers() {
    let source = PathBuf::from(std::env::var("NAV_REAL_DIR").unwrap_or_else(|_| ".".to_owned()));
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path().join("faculties");
    let mut files: Vec<(String, Vec<u8>)> = Vec::new();
    let mut stack = vec![source.clone()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if !name.starts_with('.') && !name.starts_with("target") {
                    stack.push(path);
                }
            } else if name.ends_with(".rs") || name.ends_with(".toml") {
                let relative = path
                    .strip_prefix(&source)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                files.push((relative, fs::read(&path).unwrap()));
            }
        }
    }
    for (path, bytes) in &files {
        let target = repo.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, bytes).unwrap();
    }
    code_git::initialize(&repo);
    let commit = head(&repo);
    let pile = directory.path().join("code.pile");
    let key = directory.path().join("code.key");
    fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    let size = || fs::metadata(&pile).unwrap().len();

    // Baseline: the catalogue as a pre-binding ingest wrote it.
    let started = std::time::Instant::now();
    {
        use faculties::code::{self as catalogue, extract, ingest::CodeImportWriter};
        use faculties::schemas::code::Language;
        use triblespace::prelude::blobencodings::UTF8String;
        let mut writer = CodeImportWriter::open(&pile, Some(&key)).unwrap();
        let scan_core = catalogue::scan_core(
            catalogue::text_handle("faculties"),
            catalogue::text_handle(&commit),
        );
        let scan = scan_core.root().unwrap();
        let mut fragment = scan_core;
        fragment +=
            catalogue::scan_annotation(scan, faculties::clock::point_now().unwrap(), "commit");
        let _ = fragment.put::<UTF8String, _>("faculties".to_owned());
        let _ = fragment.put::<UTF8String, _>(commit.clone());
        writer.stage_fragment(fragment).unwrap();
        for (path, bytes) in &files {
            let Some(language) = Language::of_path(path) else {
                continue;
            };
            let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
            let (fragment, unit) =
                catalogue::unit_fragment("faculties", path, language, bytes, &extracted);
            writer.stage_fragment(fragment).unwrap();
            writer
                .stage_fragment(catalogue::scan_holds(scan, unit))
                .unwrap();
        }
        writer.commit_unit().unwrap();
        writer.close(Ok(())).unwrap();
    }
    let code = Code::new(pile.clone(), Some(key.clone()));
    code.stats(&Filter::default()).unwrap();
    let catalogue_bytes = size();
    println!(
        "catalogue only: {} files, {catalogue_bytes} bytes, {:?}",
        files.len(),
        started.elapsed()
    );

    let started = std::time::Instant::now();
    let report = code
        .ingest(&[repo.clone()], &IngestOptions::default())
        .unwrap();
    code.stats(&Filter::default()).unwrap();
    println!(
        "bindings: {} occurrences stored, +{} bytes, {:?}",
        report.repos[0].bindings,
        size() - catalogue_bytes,
        started.elapsed()
    );

    // One edit in a file few others read, saved but not committed.
    let edited = repo.join("src/code/navigate/render.rs");
    let mut text = fs::read_to_string(&edited).unwrap();
    text.push_str("\n// an edit\n");
    fs::write(&edited, text).unwrap();
    let before = size();
    let started = std::time::Instant::now();
    let report = code
        .ingest(&[repo.clone()], &IngestOptions::default())
        .unwrap();
    code.stats(&Filter::default()).unwrap();
    println!(
        "one-file edit: worktree scan, {} occurrences resolved, +{} bytes, {:?}",
        report.repos[0].bindings,
        size() - before,
        started.elapsed()
    );

    // The worst case: an edit to the crate root, which nearly every binding read.
    let root = repo.join("src/lib.rs");
    let mut text = fs::read_to_string(&root).unwrap();
    text.push_str("\n// an edit at the root\n");
    fs::write(&root, text).unwrap();
    let before = size();
    let started = std::time::Instant::now();
    let report = code
        .ingest(&[repo.clone()], &IngestOptions::default())
        .unwrap();
    code.stats(&Filter::default()).unwrap();
    println!(
        "src/lib.rs edit: worktree scan, {} occurrences resolved, +{} bytes, {:?}",
        report.repos[0].bindings,
        size() - before,
        started.elapsed()
    );

    // Resolution alone, staged into nothing.
    let sources: Vec<(String, Vec<u8>)> = files.clone();
    let started = std::time::Instant::now();
    let mut facts = 0usize;
    let resolved = navigate::store::stage_scan(
        triblespace::prelude::Id::from_hex("0000000000000000000000000000000A").unwrap(),
        &sources,
        &fresh_units("faculties", &sources),
        &navigate::store::Fresh,
        |fragment| {
            facts += fragment.facts().len();
            Ok(())
        },
    )
    .unwrap();
    println!(
        "resolution alone: {} files, {} occurrences seen, {} stored, {} environmental, {facts} facts, {:?}",
        resolved.files,
        resolved.occurrences,
        resolved.stored,
        resolved.environmental,
        started.elapsed()
    );

    let filter = Filter {
        kind: None,
        repo: Some("faculties".to_owned()),
        revision: Revision::parse(Some(&format!("faculties@{}", &commit[..8]))),
    };
    let resolved = resolutions();
    let fresh = Code::new(pile.clone(), Some(key.clone()));
    for position in ["src/code/cli.rs:291:21", "src/code/cli.rs:317:38"] {
        let started = std::time::Instant::now();
        let definition = fresh.definition(&select(position), &filter).unwrap();
        let text = collect(|out| navigate::render::definition(&definition, out));
        println!("--- code def {position} ({:?})\n{text}", started.elapsed());
    }
    let started = std::time::Instant::now();
    let references = fresh
        .references(&select("src/code/cli.rs:291:21"), &filter)
        .unwrap();
    let text = collect(|out| navigate::render::references(&references, 12, out));
    println!(
        "--- code refs src/code/cli.rs:291:21 ({:?})\n{text}",
        started.elapsed()
    );
    assert_eq!(resolutions(), resolved, "a query resolved");
}

/// What each ingest scenario adds, by record type: the facts and blob bytes
/// the binding producer and the catalogue stage that the previous revisions
/// did not, next to the pile's actual growth and a catalogue-only control.
#[test]
#[ignore = "real-tree attribution; reads the package's own sources"]
fn attribute_growth_by_record_type() {
    use faculties::code::{self as catalogue, extract, ingest::CodeImportWriter};
    use faculties::schemas::code::{Language, attrs};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use triblespace::core::metadata;
    use triblespace::prelude::blobencodings::UTF8String;
    use triblespace::prelude::{Id, TribleSet};

    let source = PathBuf::from(std::env::var("NAV_REAL_DIR").unwrap_or_else(|_| ".".to_owned()));
    let mut base: Vec<(String, Vec<u8>)> = Vec::new();
    let mut stack = vec![source.clone()];
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if !name.starts_with('.') && !name.starts_with("target") {
                    stack.push(path);
                }
            } else if name.ends_with(".rs") || name.ends_with(".toml") {
                let relative = path
                    .strip_prefix(&source)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                base.push((relative, fs::read(&path).unwrap()));
            }
        }
    }
    base.sort();
    let edit = |files: &[(String, Vec<u8>)], target: &str, suffix: &str| {
        files
            .iter()
            .map(|(path, bytes)| {
                let mut bytes = bytes.clone();
                if path == target {
                    bytes.extend_from_slice(suffix.as_bytes());
                }
                (path.clone(), bytes)
            })
            .collect::<Vec<_>>()
    };
    let leaf = edit(&base, "src/code/navigate/render.rs", "\n// an edit\n");
    let root = edit(&leaf, "src/lib.rs", "\n// an edit at the root\n");

    let names: Vec<(Id, &str)> = vec![
        (metadata::tag.id(), "tag"),
        (metadata::name.id(), "name"),
        (metadata::description.id(), "description"),
        (metadata::created_at.id(), "created_at"),
        (attrs::unit.id(), "unit"),
        (attrs::source_range.id(), "source_range"),
        (attrs::role.id(), "role"),
        (attrs::mentions.id(), "mentions"),
        (attrs::binds.id(), "binds"),
        (attrs::unresolved.id(), "unresolved"),
        (attrs::occurrence.id(), "occurrence"),
        (attrs::relies.id(), "relies"),
        (attrs::relies_unit.id(), "relies_unit"),
        (attrs::declares.id(), "declares"),
        (attrs::present.id(), "present"),
        (attrs::absent.id(), "absent"),
        (attrs::path.id(), "path"),
        (attrs::module.id(), "module"),
        (attrs::outcome.id(), "outcome"),
        (attrs::kind.id(), "kind"),
        (attrs::scan.id(), "scan"),
        (attrs::resolver.id(), "resolver"),
        (attrs::holds.id(), "holds"),
        (attrs::item.id(), "item"),
        (attrs::within.id(), "within"),
        (attrs::source_tokens.id(), "source_tokens"),
        (attrs::signature.id(), "signature"),
        (attrs::doc.id(), "doc"),
        (attrs::visibility.id(), "visibility"),
        (attrs::language.id(), "language"),
        (attrs::repo.id(), "repo"),
        (attrs::import_root.id(), "import_root"),
    ];
    let label = |a: &Id| -> &str {
        names
            .iter()
            .find(|(id, _)| id == a)
            .map(|(_, name)| *name)
            .unwrap_or("other")
    };

    struct Staged {
        bindings: TribleSet,
        catalogue: TribleSet,
        blobs: HashMap<[u8; 32], usize>,
        resolved: usize,
    }
    let stage = |files: &[(String, Vec<u8>)], commit: &str| -> Staged {
        let scan = catalogue::scan_core(
            catalogue::text_handle("faculties"),
            catalogue::text_handle(commit),
        )
        .root()
        .unwrap();
        let mut bindings = TribleSet::new();
        let mut blobs = HashMap::new();
        let before = resolutions();
        navigate::store::stage_scan(
            scan,
            files,
            &fresh_units("faculties", files),
            &navigate::store::Fresh,
            |fragment| {
                bindings += fragment.facts().clone();
                for (handle, blob) in
                    triblespace::core::repo::SnapshotSource::snapshot(&mut fragment.blobs().clone())
                        .unwrap()
                {
                    blobs.insert(handle.raw, blob.bytes.len());
                }
                Ok(())
            },
        )
        .unwrap();
        let resolved = resolutions() - before;
        let mut catalogue_facts = TribleSet::new();
        for (path, bytes) in files {
            let Some(language) = Language::of_path(path) else {
                continue;
            };
            let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
            let (fragment, unit) =
                catalogue::unit_fragment("faculties", path, language, bytes, &extracted);
            catalogue_facts += fragment.facts().clone();
            catalogue_facts += catalogue::scan_holds(scan, unit).facts().clone();
            for (handle, blob) in
                triblespace::core::repo::SnapshotSource::snapshot(&mut fragment.blobs().clone())
                    .unwrap()
            {
                blobs.insert(handle.raw, blob.bytes.len());
            }
        }
        Staged {
            bindings,
            catalogue: catalogue_facts,
            blobs,
            resolved,
        }
    };

    let report = |name: &str, now: &Staged, seen: &[&Staged]| {
        let mut bindings = now.bindings.clone();
        let mut catalogue_new = now.catalogue.clone();
        let mut blob_keys: HashSet<[u8; 32]> = now.blobs.keys().copied().collect();
        for earlier in seen {
            bindings = bindings.difference(&earlier.bindings);
            catalogue_new = catalogue_new.difference(&earlier.catalogue);
            blob_keys.retain(|key| !earlier.blobs.contains_key(key));
        }
        let blob_bytes: usize = blob_keys.iter().map(|key| now.blobs[key]).sum();
        let mut by_attribute: BTreeMap<&str, usize> = BTreeMap::new();
        for trible in bindings.iter() {
            *by_attribute.entry(label(trible.a())).or_default() += 1;
        }
        println!(
            "{name}: resolved {} occurrences; new binding facts {} (x64 = {} bytes), new catalogue facts {}, new blobs {} ({} bytes)",
            now.resolved,
            bindings.len(),
            bindings.len() * 64,
            catalogue_new.len(),
            blob_keys.len(),
            blob_bytes
        );
        println!("  binding facts by attribute: {by_attribute:?}");
    };

    let a = stage(&base, "A");
    report("initial", &a, &[]);
    let noop = stage(&base, "A");
    report("no-op (same revision)", &noop, &[&a]);
    let b = stage(&leaf, "B");
    report("leaf edit", &b, &[&a]);
    let c = stage(&root, "C");
    report("root comment", &c, &[&a, &b]);

    // Cross-file rebinding: only a re-export in another file changes.
    let fixture = |middle: &str| -> Vec<(String, Vec<u8>)> {
        [
            ("Cargo.toml", MANIFEST),
            (
                "src/lib.rs",
                "pub mod alpha;\npub mod beta;\npub mod gamma;\npub mod middle;\n",
            ),
            ("src/alpha.rs", ALPHA),
            ("src/beta.rs", BETA),
            ("src/middle.rs", middle),
            (
                "src/gamma.rs",
                "use crate::middle::helper;\n\npub fn run(x: u8) -> u8 {\n    helper(x)\n}\n",
            ),
        ]
        .into_iter()
        .map(|(path, text)| (path.to_owned(), text.as_bytes().to_vec()))
        .collect()
    };
    let then = stage(&fixture("pub use crate::alpha::helper;\n"), "M1");
    let now = stage(&fixture("pub use crate::beta::helper;\n"), "M2");
    report("cross-file rebinding (fixture)", &now, &[&then]);

    // Pile growth: the same three revisions ingested with bindings, and a
    // catalogue-only control written the pre-binding way.
    // Kept beside the build (not a tempdir) so the records can be inspected.
    let keep = PathBuf::from("../../target/attr-piles");
    let _ = fs::remove_dir_all(&keep);
    fs::create_dir_all(&keep).unwrap();
    let measure = |with_bindings: bool| -> Vec<u64> {
        let pile = keep.join(if with_bindings {
            "with.pile"
        } else {
            "without.pile"
        });
        let key = keep.join(if with_bindings {
            "with.key"
        } else {
            "without.key"
        });
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        let mut sizes = vec![fs::metadata(&pile).unwrap().len()];
        for (files, commit) in [(&base, "A"), (&base, "A"), (&leaf, "B"), (&root, "C")] {
            let mut writer = CodeImportWriter::open(&pile, Some(&key)).unwrap();
            let scan_core = catalogue::scan_core(
                catalogue::text_handle("faculties"),
                catalogue::text_handle(commit),
            );
            let scan = scan_core.root().unwrap();
            let mut fragment = scan_core;
            let _ = fragment.put::<UTF8String, _>("faculties".to_owned());
            let _ = fragment.put::<UTF8String, _>(commit.to_owned());
            writer.stage_fragment(fragment).unwrap();
            let mut units = HashMap::new();
            for (path, bytes) in files.iter() {
                let Some(language) = Language::of_path(path) else {
                    continue;
                };
                let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
                let (fragment, unit) =
                    catalogue::unit_fragment("faculties", path, language, bytes, &extracted);
                writer.stage_fragment(fragment).unwrap();
                writer
                    .stage_fragment(catalogue::scan_holds(scan, unit))
                    .unwrap();
                units.insert(path.clone(), unit);
            }
            if with_bindings {
                navigate::store::stage_scan(
                    scan,
                    files,
                    &units,
                    &navigate::store::Fresh,
                    |fragment| writer.stage_fragment(fragment),
                )
                .unwrap();
            }
            writer.commit_unit().unwrap();
            writer.close(Ok(())).unwrap();
            sizes.push(fs::metadata(&pile).unwrap().len());
        }
        fs::write(
            pile.with_extension("sizes"),
            sizes
                .iter()
                .map(|size| format!("{size}\n"))
                .collect::<String>(),
        )
        .unwrap();
        sizes
    };
    for (label, sizes) in [
        ("with bindings", measure(true)),
        ("catalogue only", measure(false)),
    ] {
        let steps: Vec<u64> = sizes.windows(2).map(|pair| pair[1] - pair[0]).collect();
        println!(
            "pile growth {label}: initial {} · no-op {} · leaf {} · root comment {}",
            steps[0], steps[1], steps[2], steps[3]
        );
    }
}

#[test]
fn rust_nav_v2_six_avalanche_rules_resolve_methods_and_references_without_query_parse() {
    let lib = "pub mod engine;\npub mod worker;\npub mod caller;\n";
    let engine = r#"pub struct Engine;

impl Engine {
    pub fn step(&self) -> usize {
        1
    }
}
"#;
    let worker = r#"use crate::engine::Engine;

pub struct Worker {
    pub engine: Engine,
}

impl Worker {
    pub fn make_engine(&self) -> Engine {
        Engine
    }

    pub fn ping(&self) -> usize {
        self.engine.step()
    }
}
"#;
    let caller = r#"use crate::engine::Engine;
use crate::worker::Worker;

pub fn drive(
    w: Worker,
    opt: Option<Worker>,
    res: Result<Engine, ()>,
    items: Vec<Worker>,
    unknown: UnknownExt,
) -> Result<usize, ()> {
    let alias = w;
    let a = alias.ping();
    let b = opt.unwrap().ping();
    let c = res?.step();
    let d = alias.make_engine().step();
    let mut e = 0;
    for item in items {
        e += item.ping();
    }
    let _u = unknown.ping();
    Ok(a + b + c + d + e)
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
        ("src/engine.rs", engine.to_owned()),
        ("src/worker.rs", worker.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();

    let before = resolutions();

    // R1 local_type (`alias.ping()` on line 12, col 19)
    let def_local = code
        .definition(&select("src/caller.rs:12:19"), &rev)
        .unwrap();
    assert_eq!(bound(&def_local), "src/worker.rs:12:12-12:16");
    assert!(def_local.v2_covered);
    let rendered = collect(|out| navigate::render::definition(&def_local, out));
    assert!(rendered.contains("rust-nav-v2"), "{rendered}");
    assert!(
        rendered.contains("unique syntactic candidate"),
        "{rendered}"
    );
    assert!(rendered.contains("not compiler-checked"), "{rendered}");

    // R2 field_type (`self.engine.step()` on worker.rs line 13, col 21)
    let def_field = code
        .definition(&select("src/worker.rs:13:21"), &rev)
        .unwrap();
    assert_eq!(bound(&def_field), "src/engine.rs:4:12-4:16");

    // R3 unwrap (`opt.unwrap().ping()` line 13, col 26 and `res?.step()` line 14, col 18)
    let def_unwrap = code
        .definition(&select("src/caller.rs:13:26"), &rev)
        .unwrap();
    assert_eq!(bound(&def_unwrap), "src/worker.rs:12:12-12:16");
    let def_try = code
        .definition(&select("src/caller.rs:14:18"), &rev)
        .unwrap();
    assert_eq!(bound(&def_try), "src/engine.rs:4:12-4:16");

    // R6 method_ret chain (`alias.make_engine().step()` line 15, col 33)
    let def_chain = code
        .definition(&select("src/caller.rs:15:33"), &rev)
        .unwrap();
    assert_eq!(bound(&def_chain), "src/engine.rs:4:12-4:16");

    // R4 iter_elem (`for item in items { item.ping() }` line 18, col 19)
    let def_iter = code
        .definition(&select("src/caller.rs:18:19"), &rev)
        .unwrap();
    assert_eq!(bound(&def_iter), "src/worker.rs:12:12-12:16");

    // k == 0 unknown receiver (`unknown.ping()` line 20, col 22) MUST stay unresolved!
    let def_unknown = code
        .definition(&select("src/caller.rs:20:22"), &rev)
        .unwrap();
    assert_eq!(unresolved(&def_unknown), "method");

    // References starting from the method definition site (`worker.rs:12:12` `ping`)
    let refs_ping = code
        .references(&select("src/worker.rs:12:12"), &rev)
        .unwrap();
    let sites: Vec<String> = refs_ping
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert!(
        sites.contains(&"src/worker.rs:12:12-12:16".to_owned()),
        "{sites:?}"
    );
    assert!(
        sites.contains(&"src/caller.rs:12:19-12:23".to_owned()),
        "{sites:?}"
    );
    assert!(
        sites.contains(&"src/caller.rs:13:26-13:30".to_owned()),
        "{sites:?}"
    );
    assert!(
        sites.contains(&"src/caller.rs:18:19-18:23".to_owned()),
        "{sites:?}"
    );
    assert!(
        !sites.contains(&"src/caller.rs:20:22-20:26".to_owned()),
        "{sites:?}"
    );
    let unbound_map: std::collections::HashMap<_, _> = refs_ping.unbound.iter().cloned().collect();
    assert_eq!(
        unbound_map.get("method").map(Vec::len),
        Some(1),
        "{unbound_map:?}"
    );

    // References starting from a method call site (`caller.rs:15:33` `step`)
    let refs_step = code
        .references(&select("src/caller.rs:15:33"), &rev)
        .unwrap();
    let step_sites: Vec<String> = refs_step
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert!(
        step_sites.contains(&"src/engine.rs:4:12-4:16".to_owned()),
        "{step_sites:?}"
    );
    assert!(
        step_sites.contains(&"src/worker.rs:13:21-13:25".to_owned()),
        "{step_sites:?}"
    );
    assert!(
        step_sites.contains(&"src/caller.rs:14:18-14:22".to_owned()),
        "{step_sites:?}"
    );
    assert!(
        step_sites.contains(&"src/caller.rs:15:33-15:37".to_owned()),
        "{step_sites:?}"
    );

    // Zero query-time parsing!
    assert_eq!(
        resolutions(),
        before,
        "queries must never re-run the resolver"
    );
}

#[test]
fn rust_nav_v2_scan_isolation_byte_identical_caller_across_v1_unique_ambiguous_and_recovered_scans()
{
    use faculties::code as catalogue;
    use faculties::code::extract;
    use faculties::code::ingest::CodeImportWriter;
    use faculties::schemas::code::{
        KIND_OCCURRENCE, KIND_RESOLUTION, Language, RESOLVER_RUST_NAV_V1, attrs,
    };
    use std::collections::HashMap;
    use triblespace::core::metadata;
    use triblespace::prelude::blobencodings::UTF8String;
    use triblespace::prelude::*;

    // Byte-identical caller across ALL FOUR scans in one shared pile!
    let caller =
        "use crate::widget::Widget;\n\npub fn call_ping(w: Widget) -> usize {\n    w.ping()\n}\n";
    let widget = "pub struct Widget;\n\nimpl Widget {\n    pub fn ping(&self) -> usize {\n        1\n    }\n}\n";
    let extra_conflict = "use crate::widget::Widget;\n\nimpl Widget {\n    pub fn ping(&self) -> usize {\n        2\n    }\n}\n";
    let lib_base = "pub mod caller;\npub mod widget;\n";
    let lib_with_extra = "pub mod caller;\npub mod extra;\npub mod widget;\n";

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib_base.to_owned()),
        ("src/widget.rs", widget.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);

    // Scan 1: Pre-v2 `v1`-only scan staged manually into the SAME pile (only RESOLVER_RUST_NAV_V1 mark,
    // plus the v1 `occ @ unresolved: "method"` on `w.ping()` — zero v2 bindings!).
    {
        let mut writer = CodeImportWriter::open(&fixture.pile, Some(&fixture.key)).unwrap();
        let scan_core = catalogue::scan_core(
            catalogue::text_handle("nav-demo"),
            catalogue::text_handle("v1only00"),
        );
        let scan = scan_core.root().unwrap();
        let mut frag = scan_core;
        frag += catalogue::scan_annotation(scan, faculties::clock::point_now().unwrap(), "commit");
        let _ = frag.put::<UTF8String, _>("nav-demo".to_owned());
        let _ = frag.put::<UTF8String, _>("v1only00".to_owned());
        writer.stage_fragment(frag).unwrap();
        let files = [
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", lib_base),
            ("src/widget.rs", widget),
            ("src/caller.rs", caller),
        ];
        let mut caller_unit = None;
        for (path, text) in files {
            let lang = Language::of_path(path).unwrap();
            let extracted = extract::extract(text, lang);
            let (ufrag, unit) =
                catalogue::unit_fragment("nav-demo", path, lang, text.as_bytes(), &extracted);
            writer.stage_fragment(ufrag).unwrap();
            writer
                .stage_fragment(catalogue::scan_holds(scan, unit))
                .unwrap();
            if path == "src/caller.rs" {
                caller_unit = Some(unit);
            }
        }
        // Stage v1 occurrence for `w.ping()` (`src/caller.rs:4:7-4:11`, 0-based col 6..10) + v1 mark.
        let cunit = caller_unit.unwrap();
        let range: faculties::code::SpanValue = (4u64, 6u64, 4u64, 10u64).to_inline();
        let mut v1_frag = Fragment::empty();
        let occ_core = entity! { _ @
            metadata::tag: &KIND_OCCURRENCE,
            attrs::unit: &cunit,
            attrs::source_range: range,
        };
        let occ = occ_core.root().unwrap();
        v1_frag += occ_core;
        let role_h = v1_frag.put::<UTF8String, _>("method".to_owned());
        let spell_h = v1_frag.put::<UTF8String, _>("ping".to_owned());
        let reason_h = v1_frag.put::<UTF8String, _>("method".to_owned());
        v1_frag += entity! { ExclusiveId::force_ref(&occ) @
            attrs::role: role_h,
            attrs::mentions: spell_h,
            attrs::unresolved: reason_h,
        };
        v1_frag += entity! { _ @
            metadata::tag: &KIND_RESOLUTION,
            attrs::scan: &scan,
            attrs::resolver: &RESOLVER_RUST_NAV_V1,
        };
        writer.stage_fragment(v1_frag).unwrap();
        writer.commit_unit().unwrap();
        writer.close(Ok(())).unwrap();
    }

    // Scan 2: `v2` unique candidate (`widget.rs` only, caller byte-identical!).
    fixture.ingest();
    let rev2 = fixture.at_head();

    // Scan 3: `v2` competing candidate appears in `src/extra.rs` while `src/caller.rs` is UNTOUCHED!
    fs::write(fixture.repo.join("src/lib.rs"), lib_with_extra).unwrap();
    fs::write(fixture.repo.join("src/extra.rs"), extra_conflict).unwrap();
    commit_tree(&fixture.repo, "add competing Widget::ping in extra.rs");
    fixture.ingest();
    let rev3 = fixture.at_head();

    // Scan 4: `v2` competing candidate disappears again while `src/caller.rs` stays UNTOUCHED!
    fs::remove_file(fixture.repo.join("src/extra.rs")).unwrap();
    fs::write(fixture.repo.join("src/lib.rs"), lib_base).unwrap();
    commit_tree(&fixture.repo, "remove competing Widget::ping");
    fixture.ingest();
    let rev4 = fixture.at_head();

    let code = fixture.code();
    let rev1 = at("nav-demo@v1only00");
    let before = resolutions();

    // Scan 1 (v1-only): NEVER sees v2 bindings OR v2 method_definition direct edges from Scans 2/3/4!
    let d1 = code
        .definition(&select("src/caller.rs:4:7"), &rev1)
        .unwrap();
    assert!(!d1.v2_covered);
    assert_eq!(unresolved(&d1), "method");
    let d1_def = code
        .definition(&select("src/widget.rs:4:12"), &rev1)
        .unwrap();
    assert!(!d1_def.v2_covered);
    assert!(
        d1_def.spot.is_none() && d1_def.answers.is_empty(),
        "v1-only scan must not see v2 method_definition direct edge on shared unit: {d1_def:?}"
    );
    let r1_def = code
        .references(&select("src/widget.rs:4:12"), &rev1)
        .unwrap();
    assert!(
        r1_def.references.is_empty(),
        "v1-only scan must have no references for v2 method_definition: {:?}",
        r1_def.references
    );

    // Scan 2 (v2 unique): resolves to `src/widget.rs:4:12-4:16`, references include caller!
    let d2 = code
        .definition(&select("src/caller.rs:4:7"), &rev2)
        .unwrap();
    assert!(d2.v2_covered);
    assert_eq!(bound(&d2), "src/widget.rs:4:12-4:16");
    let r2 = code
        .references(&select("src/widget.rs:4:12"), &rev2)
        .unwrap();
    let r2_sites: Vec<String> = r2.references.iter().map(|r| r.spot.site.label()).collect();
    assert!(
        r2_sites.contains(&"src/caller.rs:4:7-4:11".to_owned()),
        "{r2_sites:?}"
    );

    // Scan 3 (v2 competing): MUST be `method-ambiguous` and `references` on BOTH
    // `widget.rs` AND `extra.rs` MUST drop caller and list it under `method-ambiguous`!
    let d3 = code
        .definition(&select("src/caller.rs:4:7"), &rev3)
        .unwrap();
    assert!(d3.v2_covered);
    assert_eq!(unresolved(&d3), "method-ambiguous");
    let r3 = code
        .references(&select("src/widget.rs:4:12"), &rev3)
        .unwrap();
    let r3_sites: Vec<String> = r3.references.iter().map(|r| r.spot.site.label()).collect();
    assert!(
        !r3_sites.contains(&"src/caller.rs:4:7-4:11".to_owned()),
        "ambiguous scan 3 must not bind caller in widget.rs references: {r3_sites:?}"
    );
    let r3_unb: HashMap<_, _> = r3.unbound.iter().cloned().collect();
    assert_eq!(
        r3_unb.get("method-ambiguous").map(Vec::len),
        Some(1),
        "{r3_unb:?}"
    );
    let r3_extra = code
        .references(&select("src/extra.rs:4:12"), &rev3)
        .unwrap();
    let r3_extra_sites: Vec<String> = r3_extra
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert!(
        !r3_extra_sites.contains(&"src/caller.rs:4:7-4:11".to_owned()),
        "ambiguous scan 3 must not bind caller in extra.rs references: {r3_extra_sites:?}"
    );
    let r3_extra_unb: HashMap<_, _> = r3_extra.unbound.iter().cloned().collect();
    assert_eq!(
        r3_extra_unb.get("method-ambiguous").map(Vec::len),
        Some(1),
        "{r3_extra_unb:?}"
    );

    // Scan 4 (v2 recovered): resolves cleanly to `src/widget.rs:4:12-4:16` again!
    let d4 = code
        .definition(&select("src/caller.rs:4:7"), &rev4)
        .unwrap();
    assert!(d4.v2_covered);
    assert_eq!(bound(&d4), "src/widget.rs:4:12-4:16");
    let r4 = code
        .references(&select("src/widget.rs:4:12"), &rev4)
        .unwrap();
    let r4_sites: Vec<String> = r4.references.iter().map(|r| r.spot.site.label()).collect();
    assert!(
        r4_sites.contains(&"src/caller.rs:4:7-4:11".to_owned()),
        "{r4_sites:?}"
    );

    // Re-check Scan 2 & Scan 3 after Scan 4 landed: zero cross-scan bleed in either direction!
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:4:7"), &rev2)
                .unwrap()
        ),
        "src/widget.rs:4:12-4:16"
    );
    assert_eq!(
        unresolved(
            &code
                .definition(&select("src/caller.rs:4:7"), &rev3)
                .unwrap()
        ),
        "method-ambiguous"
    );
    assert_eq!(
        unresolved(
            &code
                .definition(&select("src/caller.rs:4:7"), &rev1)
                .unwrap()
        ),
        "method"
    );

    assert_eq!(
        resolutions(),
        before,
        "multi-scan queries must never re-run the resolver"
    );

    // Clean single-revision parity (Sol a55a2b1d): fresh single-revision ingests
    // of Scan 2 (unique) and Scan 3 (ambiguous) MUST agree identically with the
    // multi-revision shared pile on both `definition` and `references`.
    let clean_unique = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib_base.to_owned()),
        ("src/widget.rs", widget.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    clean_unique.ingest();
    let cu_code = clean_unique.code();
    let cu_rev = clean_unique.at_head();
    assert_eq!(
        bound(
            &cu_code
                .definition(&select("src/caller.rs:4:7"), &cu_rev)
                .unwrap()
        ),
        bound(
            &code
                .definition(&select("src/caller.rs:4:7"), &rev2)
                .unwrap()
        )
    );
    let cu_refs: Vec<String> = cu_code
        .references(&select("src/widget.rs:4:12"), &cu_rev)
        .unwrap()
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert_eq!(cu_refs, r2_sites);

    let clean_ambig = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib_with_extra.to_owned()),
        ("src/widget.rs", widget.to_owned()),
        ("src/extra.rs", extra_conflict.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    clean_ambig.ingest();
    let ca_code = clean_ambig.code();
    let ca_rev = clean_ambig.at_head();
    assert_eq!(
        unresolved(
            &ca_code
                .definition(&select("src/caller.rs:4:7"), &ca_rev)
                .unwrap()
        ),
        "method-ambiguous"
    );
    let ca_refs: Vec<String> = ca_code
        .references(&select("src/widget.rs:4:12"), &ca_rev)
        .unwrap()
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert_eq!(ca_refs, r3_sites);
    let ca_extra_refs: Vec<String> = ca_code
        .references(&select("src/extra.rs:4:12"), &ca_rev)
        .unwrap()
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert_eq!(ca_extra_refs, r3_extra_sites);
}

#[test]
fn rust_nav_v2_v1_reuse_never_accepts_v2_binding_when_spelling_collides_with_top_level_fn() {
    // Regression test for Sol's `store.rs:340-369` reuse trap:
    // `helper` is BOTH a top-level fn (tracked by v1) AND an impl method on `Boxer` (resolved by v2).
    // Across two scans where `reexport.rs` rebinds top-level `helper` from `alpha` to `beta`
    // while `caller.rs` stays byte-identical, v1 reuse must NEVER accept the scan-scoped v2 binding
    // as an empty-dep v1 binding, and both the free call and the method call must stay exact.
    let lib = "pub mod alpha;\npub mod beta;\npub mod boxer;\npub mod reexport;\npub mod caller;\n";
    let boxer = "pub struct Boxer;\n\nimpl Boxer {\n    pub fn helper(&self) -> u8 {\n        7\n    }\n}\n";
    let reexport_a = "pub use crate::alpha::helper;\n";
    let reexport_b = "pub use crate::beta::helper;\n";
    let caller = "use crate::boxer::Boxer;\nuse crate::reexport::helper;\n\npub fn both(b: Boxer, x: u8) -> u8 {\n    helper(x) + b.helper()\n}\n";

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
        ("src/alpha.rs", ALPHA.to_owned()),
        ("src/beta.rs", BETA.to_owned()),
        ("src/boxer.rs", boxer.to_owned()),
        ("src/reexport.rs", reexport_a.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    fixture.ingest();
    let rev_a = fixture.at_head();

    // Flip reexport from alpha -> beta while keeping caller.rs byte-identical!
    fs::write(fixture.repo.join("src/reexport.rs"), reexport_b).unwrap();
    {
        let repo = git2::Repository::open(&fixture.repo).unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["."], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let sig = git2::Signature::new(
            "fixture",
            "fixture@example.invalid",
            &git2::Time::new(7200, 0),
        )
        .unwrap();
        repo.commit(
            Some("HEAD"),
            &sig,
            &sig,
            "rebind reexport::helper to beta",
            &tree,
            &[&parent],
        )
        .unwrap();
    }
    fixture.ingest();
    let rev_b = fixture.at_head();

    let code = fixture.code();
    let before = resolutions();

    // Free call `helper(x)` (line 5, col 5): alpha in rev_a, beta in rev_b!
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:5:5"), &rev_a)
                .unwrap()
        ),
        "src/alpha.rs:2:8-2:14"
    );
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:5:5"), &rev_b)
                .unwrap()
        ),
        "src/beta.rs:2:8-2:14"
    );

    // Method call `b.helper()` (line 5, col 19): Boxer::helper in BOTH rev_a and rev_b!
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:5:19"), &rev_a)
                .unwrap()
        ),
        "src/boxer.rs:4:12-4:18"
    );
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:5:19"), &rev_b)
                .unwrap()
        ),
        "src/boxer.rs:4:12-4:18"
    );

    assert_eq!(resolutions(), before);
}

#[test]
fn rust_nav_v2_explicit_qualified_receiver_mismatch_module_aliases_and_arity() {
    // Regression test for Astra's `6236d792` finding + CC's arity finding (`ab8ccd09`):
    // 1. `mod a { struct T; impl T { fn ping } }` vs `mod b { struct T; }` -> `f(x: b::T) { x.ping() }`
    //    MUST stay UNRESOLVED (method), NEVER linking to `a::T::ping`.
    // 2. Module-scoped `type Alias` in `mod x` (`a::T`) vs `mod y` (`b::T`) MUST stay scoped
    //    to their defining modules.
    // 3. `use crate::a::T as MyA;` resolves through `Resolver` to `a::T::ping`.
    // 4. Wrong argument arity (`x.ping(1, 2)` against `fn ping(&self)`) stays UNRESOLVED (method).
    let lib = r#"pub mod a {
    pub struct T;
    impl T {
        pub fn ping(&self) -> u8 {
            1
        }
    }
}

pub mod b {
    pub struct T;
}

pub mod x {
    pub type Alias = crate::a::T;
    pub fn ok(v: Alias) -> u8 {
        v.ping()
    }
}

pub mod y {
    pub type Alias = crate::b::T;
    pub fn bad(v: Alias) -> u8 {
        v.ping()
    }
}

use crate::a::T as MyA;

pub fn mismatch(v: b::T) -> u8 {
    v.ping()
}

pub fn matched(v: a::T) -> u8 {
    v.ping()
}

pub fn aliased_use(v: MyA) -> u8 {
    v.ping()
}

pub fn wrong_arity(v: a::T) -> u8 {
    v.ping(1, 2)
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
    ]);
    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();
    let before = resolutions();

    // `a::T::ping` definition is at line 4, col 16-20.
    let expected_def = "src/lib.rs:4:16-4:20";

    // Positive matches: `x::ok` (line 17, col 11), `matched` (line 35, col 7), `aliased_use` (line 39, col 7).
    assert_eq!(
        bound(&code.definition(&select("src/lib.rs:17:11"), &rev).unwrap()),
        expected_def
    );
    assert_eq!(
        bound(&code.definition(&select("src/lib.rs:35:7"), &rev).unwrap()),
        expected_def
    );
    assert_eq!(
        bound(&code.definition(&select("src/lib.rs:39:7"), &rev).unwrap()),
        expected_def
    );

    // Negative controls:
    // - `y::bad` (line 24, col 11, `y::Alias = b::T`) MUST stay unresolved!
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:24:11"), &rev).unwrap()),
        "method"
    );
    // - `mismatch` (line 31, col 7, explicit `b::T`) MUST stay unresolved!
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:31:7"), &rev).unwrap()),
        "method"
    );
    // - `wrong_arity` (line 43, col 7, `v.ping(1, 2)` on `a::T`) MUST stay unresolved!
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:43:7"), &rev).unwrap()),
        "method"
    );

    // References to `a::T::ping` MUST include ONLY def + the 3 positive callers,
    // and list the 3 negative calls under `unbound["method"]`!
    let refs = code.references(&select("src/lib.rs:4:16"), &rev).unwrap();
    let ref_sites: Vec<String> = refs
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert!(
        ref_sites.contains(&"src/lib.rs:4:16-4:20".to_owned()),
        "{ref_sites:?}"
    );
    assert!(
        ref_sites.contains(&"src/lib.rs:17:11-17:15".to_owned()),
        "{ref_sites:?}"
    );
    assert!(
        ref_sites.contains(&"src/lib.rs:35:7-35:11".to_owned()),
        "{ref_sites:?}"
    );
    assert!(
        ref_sites.contains(&"src/lib.rs:39:7-39:11".to_owned()),
        "{ref_sites:?}"
    );
    assert!(
        !ref_sites.contains(&"src/lib.rs:24:11-24:15".to_owned()),
        "{ref_sites:?}"
    );
    assert!(
        !ref_sites.contains(&"src/lib.rs:31:7-31:11".to_owned()),
        "{ref_sites:?}"
    );
    assert!(
        !ref_sites.contains(&"src/lib.rs:43:7-43:11".to_owned()),
        "{ref_sites:?}"
    );
    let unb: std::collections::HashMap<_, _> = refs.unbound.iter().cloned().collect();
    assert_eq!(unb.get("method").map(Vec::len), Some(3), "{unb:?}");

    assert_eq!(resolutions(), before);
}

#[test]
fn rust_nav_v2_same_file_distinct_impls_chained_arity_assoc_exclusion_and_result_unit_err() {
    // Regression tests for Sol's `04e0912e` static review findings:
    // 1. Same-file `impl a::T { fn ping }` and `impl b::T { fn ping }` at root of `lib.rs`
    //    must keep distinct defining-occurrence identities and disjoint references.
    // 2. Arity check runs inside R5 BEFORE R6: `a.make().ping()` when `fn make(&self, n: u8) -> B`
    //    must leave BOTH `make()` AND `.ping()` unresolved.
    // 3. Non-self associated fns (`B::make_b()`) are excluded from dot calls (`b.make_b()`),
    //    while `B::make_b().ping()` still resolves through the separate `assoc:` path.
    // 4. `Result<(), B>` unwrap (`r?.ping()`) selects the first type arg `()` -> None,
    //    NEVER unwrapping the error type `B`.
    let lib = r#"pub mod a {
    pub struct T;
}

pub mod b {
    pub struct T;
}

impl a::T {
    pub fn ping(&self) -> u8 {
        1
    }
}

impl b::T {
    pub fn ping(&self) -> u8 {
        2
    }
}

pub struct Maker;
pub struct Product;

impl Maker {
    pub fn make(&self, _n: u8) -> Product {
        Product
    }
}

impl Product {
    pub fn make_product() -> Product {
        Product
    }

    pub fn ping(&self) -> u8 {
        3
    }
}

pub fn both_impls(x: a::T, y: b::T) -> u8 {
    x.ping() + y.ping()
}

pub fn bad_chain(m: Maker) -> u8 {
    m.make().ping()
}

pub fn assoc_vs_dot(p: Product) -> u8 {
    let _bad = p.make_product();
    Product::make_product().ping()
}

pub fn result_unit_err(r: Result<(), Product>) -> Result<(), Product> {
    r?.ping();
    Ok(())
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
    ]);
    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();
    let before = resolutions();

    // 1. Same-file `impl a::T { fn ping }` (line 10, col 12-16) vs `impl b::T { fn ping }` (line 16, col 12-16)
    let def_a = "src/lib.rs:10:12-10:16";
    let def_b = "src/lib.rs:16:12-16:16";
    let def_p = "src/lib.rs:35:12-35:16";

    assert_eq!(
        bound(&code.definition(&select("src/lib.rs:41:7"), &rev).unwrap()),
        def_a
    );
    assert_eq!(
        bound(&code.definition(&select("src/lib.rs:41:18"), &rev).unwrap()),
        def_b
    );

    let refs_a: Vec<String> = code
        .references(&select("src/lib.rs:10:12"), &rev)
        .unwrap()
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    let refs_b: Vec<String> = code
        .references(&select("src/lib.rs:16:12"), &rev)
        .unwrap()
        .references
        .iter()
        .map(|r| r.spot.site.label())
        .collect();
    assert_eq!(
        refs_a,
        vec![def_a.to_owned(), "src/lib.rs:41:7-41:11".to_owned()]
    );
    assert_eq!(
        refs_b,
        vec![def_b.to_owned(), "src/lib.rs:41:18-41:22".to_owned()]
    );

    // 2. Wrong-arity chain `m.make().ping()` (line 45: `make` col 7, `ping` col 14): BOTH unresolved!
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:45:7"), &rev).unwrap()),
        "method"
    );
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:45:14"), &rev).unwrap()),
        "method"
    );

    // 3. Non-self associated fn excluded from dot call `p.make_product()` (line 49, col 18),
    //    while `Product::make_product().ping()` (line 50, col 29) resolves to Product::ping!
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:49:18"), &rev).unwrap()),
        "method"
    );
    assert_eq!(
        bound(&code.definition(&select("src/lib.rs:50:29"), &rev).unwrap()),
        def_p
    );

    // 4. `Result<(), Product>`: `r?.ping()` (line 54, col 8) MUST stay unresolved (never unwraps E)!
    assert_eq!(
        unresolved(&code.definition(&select("src/lib.rs:54:8"), &rev).unwrap()),
        "method"
    );

    assert_eq!(resolutions(), before);
}

#[test]
fn rust_nav_v2_rebind_import_alias_and_chain_return_type_with_byte_identical_caller() {
    // Decisive cross-revision provenance fixture (Astra 5bda106a + CC 3f5fad52 + Sol a55a2b1d):
    // 1. Byte-identical caller + BOTH `alpha.rs` and `beta.rs` stay present and byte-identical;
    //    only `middle.rs` rebinds `pub use` and `pub type Alias` from `alpha::T` to `beta::T`.
    //    Check `definition` and `references` in BOTH directions across BOTH revisions.
    // 2. Intermediate `method_ret` chain (`a.make().ping()`): `caller.rs` and `b.rs` stay
    //    byte-identical; only `maker.rs` changes `fn make(&self) -> B` to `-> C`.
    //    Old `b::B::ping` candidate MUST stop being satisfied in Rev 2 while staying intact in Rev 1.
    // 3. Compare Rev 1 and Rev 2 against clean single-revision ingests.
    let lib = "pub mod a;\npub mod alpha;\npub mod b;\npub mod beta;\npub mod c;\npub mod caller;\npub mod maker;\npub mod middle;\n";
    let alpha = "pub struct T;\nimpl T {\n    pub fn ping(&self) -> u8 { 1 }\n}\n";
    let beta = "pub struct T;\nimpl T {\n    pub fn ping(&self) -> u8 { 2 }\n}\n";
    let mod_a = "pub struct A;\n";
    let mod_b = "pub struct B;\nimpl B {\n    pub fn ping(&self) -> u8 { 3 }\n}\n";
    let mod_c = "pub struct C;\n";
    let middle_v1 = "pub use crate::alpha::T;\npub type Alias = crate::alpha::T;\n";
    let middle_v2 = "pub use crate::beta::T;\npub type Alias = crate::beta::T;\n";
    let maker_v1 =
        "use crate::a::A;\nuse crate::b::B;\nimpl A {\n    pub fn make(&self) -> B { B }\n}\n";
    let maker_v2 =
        "use crate::a::A;\nuse crate::c::C;\nimpl A {\n    pub fn make(&self) -> C { C }\n}\n";
    let caller = "\
use crate::a::A;
use crate::middle::{Alias, T};

pub fn via_use(x: T) -> u8 {
    x.ping()
}

pub fn via_alias(y: Alias) -> u8 {
    y.ping()
}

pub fn via_chain(a: A) -> u8 {
    a.make().ping()
}
";

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
        ("src/alpha.rs", alpha.to_owned()),
        ("src/beta.rs", beta.to_owned()),
        ("src/a.rs", mod_a.to_owned()),
        ("src/b.rs", mod_b.to_owned()),
        ("src/c.rs", mod_c.to_owned()),
        ("src/middle.rs", middle_v1.to_owned()),
        ("src/maker.rs", maker_v1.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    fixture.ingest();
    let rev1 = fixture.at_head();

    // Rev 2: rebind `middle.rs` (alpha -> beta) AND edit `maker.rs` return type (B -> C);
    // `caller.rs`, `alpha.rs`, `beta.rs`, and `b.rs` are ALL untouched and byte-identical!
    fs::write(fixture.repo.join("src/middle.rs"), middle_v2).unwrap();
    fs::write(fixture.repo.join("src/maker.rs"), maker_v2).unwrap();
    commit_tree(&fixture.repo, "rebind middle to beta and maker to C");
    fixture.ingest();
    let rev2 = fixture.at_head();

    let code = fixture.code();
    let before = resolutions();

    let alpha_def = "src/alpha.rs:3:12-3:16";
    let beta_def = "src/beta.rs:3:12-3:16";
    let b_def = "src/b.rs:3:12-3:16";

    let refs_of = |c: &Code, pos: &str, r: &Filter| -> Vec<String> {
        c.references(&select(pos), r)
            .unwrap()
            .references
            .iter()
            .map(|x| x.spot.site.label())
            .collect()
    };

    // Rev 1 (queried AFTER Rev 2 landed):
    // - `via_use` (line 5, col 7) and `via_alias` (line 9, col 7) bind to `alpha.rs`
    // - `via_chain` `ping` (line 13, col 14) binds to `b.rs`
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:5:7"), &rev1)
                .unwrap()
        ),
        alpha_def
    );
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:9:7"), &rev1)
                .unwrap()
        ),
        alpha_def
    );
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:13:14"), &rev1)
                .unwrap()
        ),
        b_def
    );

    let r1_alpha = refs_of(&code, "src/alpha.rs:3:12", &rev1);
    let r1_beta = refs_of(&code, "src/beta.rs:3:12", &rev1);
    let r1_b = refs_of(&code, "src/b.rs:3:12", &rev1);
    assert_eq!(
        r1_alpha,
        vec![
            alpha_def.to_owned(),
            "src/caller.rs:5:7-5:11".to_owned(),
            "src/caller.rs:9:7-9:11".to_owned(),
        ]
    );
    assert_eq!(r1_beta, vec![beta_def.to_owned()]);
    assert_eq!(
        r1_b,
        vec![b_def.to_owned(), "src/caller.rs:13:14-13:18".to_owned()]
    );

    // Rev 2:
    // - `via_use` and `via_alias` bind strictly to `beta.rs` (NOT stale `alpha.rs`!)
    // - `via_chain` `ping` is UNRESOLVED `method` (NOT stale `b.rs`!)
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:5:7"), &rev2)
                .unwrap()
        ),
        beta_def
    );
    assert_eq!(
        bound(
            &code
                .definition(&select("src/caller.rs:9:7"), &rev2)
                .unwrap()
        ),
        beta_def
    );
    assert_eq!(
        unresolved(
            &code
                .definition(&select("src/caller.rs:13:14"), &rev2)
                .unwrap()
        ),
        "method"
    );

    let r2_alpha = refs_of(&code, "src/alpha.rs:3:12", &rev2);
    let r2_beta = refs_of(&code, "src/beta.rs:3:12", &rev2);
    let r2_b = refs_of(&code, "src/b.rs:3:12", &rev2);
    assert_eq!(r2_alpha, vec![alpha_def.to_owned()]);
    assert_eq!(
        r2_beta,
        vec![
            beta_def.to_owned(),
            "src/caller.rs:5:7-5:11".to_owned(),
            "src/caller.rs:9:7-9:11".to_owned(),
        ]
    );
    assert_eq!(r2_b, vec![b_def.to_owned()]);

    assert_eq!(resolutions(), before);

    // Clean single-revision parity on Rev 2!
    let clean_r2 = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
        ("src/alpha.rs", alpha.to_owned()),
        ("src/beta.rs", beta.to_owned()),
        ("src/a.rs", mod_a.to_owned()),
        ("src/b.rs", mod_b.to_owned()),
        ("src/c.rs", mod_c.to_owned()),
        ("src/middle.rs", middle_v2.to_owned()),
        ("src/maker.rs", maker_v2.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    clean_r2.ingest();
    let cr2_code = clean_r2.code();
    let cr2_rev = clean_r2.at_head();
    assert_eq!(
        bound(
            &cr2_code
                .definition(&select("src/caller.rs:5:7"), &cr2_rev)
                .unwrap()
        ),
        beta_def
    );
    assert_eq!(
        bound(
            &cr2_code
                .definition(&select("src/caller.rs:9:7"), &cr2_rev)
                .unwrap()
        ),
        beta_def
    );
    assert_eq!(
        unresolved(
            &cr2_code
                .definition(&select("src/caller.rs:13:14"), &cr2_rev)
                .unwrap()
        ),
        "method"
    );
    assert_eq!(refs_of(&cr2_code, "src/alpha.rs:3:12", &cr2_rev), r2_alpha);
    assert_eq!(refs_of(&cr2_code, "src/beta.rs:3:12", &cr2_rev), r2_beta);
    assert_eq!(refs_of(&cr2_code, "src/b.rs:3:12", &cr2_rev), r2_b);
}

#[test]
fn shared_impl_sites_survive_receiver_resolution_changes() {
    let ext = "use crate::Widget;
pub trait Local { fn ping(&self); }
impl Local for Widget {
    fn ping(&self) {}
}
pub fn run(x: Widget) {
    x.ping();
}
";
    let resolved = "pub mod ext;\npub struct Widget;\n";
    let primitive = "pub mod ext;\npub type Widget = u32;\n";
    let def = select("src/ext.rs:4:8");
    let call = select("src/ext.rs:7:7");
    let check = |fixture: &Fixture, rev: &Filter, resolves: bool| {
        let code = fixture.code();
        let method = code.definition(&def, rev).unwrap();
        assert_eq!(bound(&method), "src/ext.rs:4:8-4:12");
        let invocation = code.definition(&call, rev).unwrap();
        if resolves {
            assert_eq!(bound(&invocation), "src/ext.rs:4:8-4:12");
        } else {
            assert_eq!(unresolved(&invocation), "method");
        }
        let refs = code.references(&def, rev).unwrap();
        assert_eq!(
            refs.references
                .iter()
                .any(|r| r.spot.site.label() == "src/ext.rs:7:7-7:11"),
            resolves
        );
    };
    // Only the imported receiver changes. Check each revision in isolation,
    // after its opposite and again after the other revision has been added.
    for (first, second, resolves) in [(resolved, primitive, true), (primitive, resolved, false)] {
        let fixture = Fixture::new(vec![
            ("Cargo.toml", MANIFEST.to_owned()),
            ("src/lib.rs", first.to_owned()),
            ("src/ext.rs", ext.to_owned()),
        ]);
        fixture.ingest();
        let rev = fixture.at_head();
        check(&fixture, &rev, resolves);
        fs::write(fixture.repo.join("src/lib.rs"), second).unwrap();
        commit_tree(&fixture.repo, "change only the receiver type");
        fixture.ingest();
        check(&fixture, &fixture.at_head(), !resolves);
        check(&fixture, &rev, resolves);
    }
}

#[test]
fn compiler_bindings_disambiguate_receiver_type_across_revisions() {
    use faculties::code::navigate::store::{CompilerResolution, CompilerSite, CompilerTarget};
    use faculties::code::operations::Filter;
    use faculties::schemas::code::RESOLVER_RUSTC_V1;
    use triblespace::prelude::*;

    let lib = "pub mod provider;\npub mod caller;\n";
    let caller = concat!(
        "use crate::provider::Carrier;\n",
        "pub fn run() -> u32 {\n",
        "    let x = crate::provider::make().take();\n",
        "    x.play()\n",
        "}\n",
    );
    let provider_r1 = concat!(
        "pub struct Alpha;\n",
        "impl Alpha {\n",
        "    pub fn play(&self) -> u32 { 1 }\n",
        "}\n",
        "pub struct Beta;\n",
        "impl Beta {\n",
        "    pub fn play(&self) -> u32 { 2 }\n",
        "}\n",
        "pub trait Carrier {\n",
        "    type Output<K>;\n",
        "    fn take(self) -> Self::Output<u8>;\n",
        "}\n",
        "pub struct Boxed;\n",
        "impl Carrier for Boxed {\n",
        "    type Output<K> = Alpha;\n",
        "    fn take(self) -> Self::Output<u8> { Alpha }\n",
        "}\n",
        "pub fn make() -> Boxed { Boxed }\n",
    );
    let provider_r2 = provider_r1
        .replace("type Output<K> = Alpha;", "type Output<K> = Beta;")
        .replace(
            "fn take(self) -> Self::Output<u8> { Alpha }",
            "fn take(self) -> Self::Output<u8> { Beta }",
        );

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib.to_owned()),
        ("src/provider.rs", provider_r1.to_owned()),
        ("src/caller.rs", caller.to_owned()),
    ]);
    fixture.ingest();
    let r1 = fixture.at_head();

    fs::write(fixture.repo.join("src/provider.rs"), &provider_r2).unwrap();
    commit_tree(&fixture.repo, "switch Carrier::Output from Alpha to Beta");
    fixture.ingest();
    let r2 = fixture.at_head();

    // Third revision sharing the exact same src/caller.rs bytes, left without
    // compiler evidence to verify scan isolation.
    fs::write(fixture.repo.join("src/lib.rs"), format!("{lib}// r3\n")).unwrap();
    commit_tree(&fixture.repo, "uncovered revision r3");
    fixture.ingest();
    let r3 = fixture.at_head();

    let code = fixture.code();
    let call_play = select("src/caller.rs:4:7");
    let call_make = select("src/caller.rs:3:30");
    let alpha_play = select("src/provider.rs:3:12");
    let beta_play = select("src/provider.rs:7:12");
    let def_make = select("src/provider.rs:18:8");

    // Before compiler evidence: GAT receiver projection cannot be resolved by
    // syntactic rust-nav-v1/v2.
    assert_eq!(
        unresolved(&code.definition(&call_play, &r1).unwrap()),
        "method"
    );
    assert_eq!(
        unresolved(&code.definition(&call_play, &r2).unwrap()),
        "method"
    );
    assert!(!code.definition(&call_play, &r1).unwrap().rustc_covered);

    let scan_and_units = |filter: &Filter, prov_bytes: &[u8]| -> (Id, Id, Id) {
        let def = code.definition(&def_make, filter).unwrap();
        let scan_id = def.scan.id;
        let caller_unit = faculties::code::unit_core(
            faculties::code::text_handle("nav-demo"),
            faculties::code::text_handle("src/caller.rs"),
            faculties::code::bytes_handle(caller.as_bytes()),
        )
        .root()
        .unwrap();
        let provider_unit = faculties::code::unit_core(
            faculties::code::text_handle("nav-demo"),
            faculties::code::text_handle("src/provider.rs"),
            faculties::code::bytes_handle(prov_bytes),
        )
        .root()
        .unwrap();
        (scan_id, caller_unit, provider_unit)
    };

    let (scan_r1, caller_u1, provider_u1) = scan_and_units(&r1, provider_r1.as_bytes());
    let (scan_r2, caller_u2, provider_u2) = scan_and_units(&r2, provider_r2.as_bytes());
    assert_eq!(
        caller_u1, caller_u2,
        "caller unit bytes must be identical across R1 and R2"
    );

    // 0-based columns for LineLocation:
    // src/caller.rs line 4: "    x.play()" -> cols 6..10 ("play")
    // src/caller.rs line 3: "    let x = crate::provider::make().take();" -> cols 29..33 ("make")
    // src/provider.rs line 3: "    pub fn play(&self) -> u32 { 1 }" -> cols 11..15 ("play")
    // src/provider.rs line 7: "    pub fn play(&self) -> u32 { 2 }" -> cols 11..15 ("play")
    // src/provider.rs line 18: "pub fn make() -> Boxed { Boxed }" -> cols 7..11 ("make")
    let play_site = CompilerSite {
        unit: caller_u1,
        range: (4, 6, 4, 10),
        role: "method".to_owned(),
        spelling: "play".to_owned(),
    };
    let make_site = CompilerSite {
        unit: caller_u1,
        range: (3, 29, 3, 33),
        role: "call".to_owned(),
        spelling: "make".to_owned(),
    };

    let alpha_target = |unit: Id| CompilerTarget {
        unit,
        range: (3, 11, 3, 15),
        kind: "method".to_owned(),
        name: "play".to_owned(),
        qualified: Some("provider::Alpha::play".to_owned()),
    };
    let beta_target = |unit: Id| CompilerTarget {
        unit,
        range: (7, 11, 7, 15),
        kind: "method".to_owned(),
        name: "play".to_owned(),
        qualified: Some("provider::Beta::play".to_owned()),
    };
    let make_target = |unit: Id| CompilerTarget {
        unit,
        range: (18, 7, 18, 11),
        kind: "fn".to_owned(),
        name: "make".to_owned(),
        qualified: Some("provider::make".to_owned()),
    };

    code.record_compiler_bindings(
        scan_r1,
        &[
            CompilerResolution {
                site: play_site.clone(),
                target: alpha_target(provider_u1),
            },
            CompilerResolution {
                site: make_site.clone(),
                target: make_target(provider_u1),
            },
        ],
    )
    .unwrap();

    code.record_compiler_bindings(
        scan_r2,
        &[
            CompilerResolution {
                site: play_site.clone(),
                target: beta_target(provider_u2),
            },
            CompilerResolution {
                site: make_site.clone(),
                target: make_target(provider_u2),
            },
        ],
    )
    .unwrap();

    // R1: byte-identical caller resolves x.play() -> provider::Alpha::play.
    let d1 = code.definition(&call_play, &r1).unwrap();
    assert!(d1.rustc_covered);
    assert_eq!(bound(&d1), "src/provider.rs:3:12-3:16");
    assert_eq!(
        d1.declaration().unwrap().name.as_deref(),
        Some("provider::Alpha::play")
    );
    assert_eq!(d1.answers[0].resolver, Some(RESOLVER_RUSTC_V1));
    assert_eq!(d1.catalogued.as_ref().map(|c| c.line), Some(3));
    let rendered_r1 = collect(|out| navigate::render::definition(&d1, out));
    assert!(
        rendered_r1.contains("compiler-checked in this revision (rustc-v1"),
        "{rendered_r1}"
    );
    assert!(
        rendered_r1.contains("provider::Alpha::play"),
        "{rendered_r1}"
    );

    // R2: the EXACT same caller occurrence resolves x.play() -> provider::Beta::play.
    let d2 = code.definition(&call_play, &r2).unwrap();
    assert!(d2.rustc_covered);
    assert_eq!(bound(&d2), "src/provider.rs:7:12-7:16");
    assert_eq!(
        d2.declaration().unwrap().name.as_deref(),
        Some("provider::Beta::play")
    );
    assert_eq!(d2.answers[0].resolver, Some(RESOLVER_RUSTC_V1));
    assert_eq!(d2.catalogued.as_ref().map(|c| c.line), Some(7));

    // References invert cleanly per revision.
    let alpha_refs_r1 = code.references(&alpha_play, &r1).unwrap();
    assert!(
        alpha_refs_r1
            .references
            .iter()
            .any(|r| r.spot.site.label() == "src/caller.rs:4:7-4:11"),
        "expected R1 caller reference to Alpha::play, got {:?}",
        alpha_refs_r1.references
    );
    let beta_refs_r1 = code.references(&beta_play, &r1).unwrap();
    assert!(
        !beta_refs_r1
            .references
            .iter()
            .any(|r| r.spot.site.label() == "src/caller.rs:4:7-4:11"),
        "Beta::play must not have R1 caller reference"
    );

    let alpha_refs_r2 = code.references(&alpha_play, &r2).unwrap();
    assert!(
        !alpha_refs_r2
            .references
            .iter()
            .any(|r| r.spot.site.label() == "src/caller.rs:4:7-4:11"),
        "Alpha::play must not have R2 caller reference"
    );
    let beta_refs_r2 = code.references(&beta_play, &r2).unwrap();
    assert!(
        beta_refs_r2
            .references
            .iter()
            .any(|r| r.spot.site.label() == "src/caller.rs:4:7-4:11"),
        "expected R2 caller reference to Beta::play, got {:?}",
        beta_refs_r2.references
    );

    // Free function resolved by BOTH rust-nav-v1 and rustc-v1: zero duplicate/conflict.
    let d_make = code.definition(&call_make, &r1).unwrap();
    assert_eq!(d_make.answers.len(), 1);
    assert_eq!(bound(&d_make), "src/provider.rs:18:8-18:12");
    assert_eq!(d_make.answers[0].resolver, Some(RESOLVER_RUSTC_V1));
    let refs_make = code.references(&def_make, &r1).unwrap();
    assert!(
        refs_make
            .references
            .iter()
            .any(|r| r.spot.site.label() == "src/caller.rs:3:30-3:34"),
        "expected caller reference to make(), got {:?}",
        refs_make.references
    );

    // R3 (no rustc-v1 coverage) sees ZERO leakage from R1/R2 compiler bindings.
    let d3 = code.definition(&call_play, &r3).unwrap();
    assert!(!d3.rustc_covered);
    assert_eq!(unresolved(&d3), "method");

    // Open-world conflict: a second conflicting compiler binding on R1 surfaces honestly.
    code.record_compiler_bindings(
        scan_r1,
        &[CompilerResolution {
            site: play_site,
            target: beta_target(provider_u1),
        }],
    )
    .unwrap();
    let d1_conflict = code.definition(&call_play, &r1).unwrap();
    assert_eq!(d1_conflict.answers.len(), 2);
    assert!(d1_conflict.declaration().is_none());
    let rendered_conflict = collect(|out| navigate::render::definition(&d1_conflict, out));
    assert!(
        rendered_conflict.contains("CONFLICTING stored answers (2)"),
        "{rendered_conflict}"
    );
}

#[test]
fn rust_nav_v2_soundness_branch_intersection_local_fn_shadow_and_fallible_new() {
    let worker_rs = r#"pub trait Runner {
    fn run(&self) -> usize;
}

pub struct Worker;

impl Worker {
    pub fn new() -> Result<Self, ()> {
        Ok(Worker)
    }
}

impl Runner for Worker {
    fn run(&self) -> usize {
        1
    }
}

pub struct Guard;

impl Guard {
    pub fn new() -> Worker {
        Worker
    }

    pub fn run(&self) -> usize {
        2
    }
}

pub trait MakeWorker {
    fn new() -> Worker {
        Worker
    }
}

pub struct TraitGuard;

impl TraitGuard {
    pub fn run(&self) -> usize {
        3
    }
}

impl MakeWorker for TraitGuard {}

pub fn make_worker() -> Worker {
    Worker
}

pub fn make_box_worker() -> Box<Worker> {
    Box::new(Worker)
}
"#;

    let caller_rs = r#"use crate::worker::{Guard, MakeWorker, Runner, TraitGuard, Worker, make_box_worker, make_worker};

mod alt_macro {
    macro_rules! other {
        () => {
            &0u8 as &dyn crate::worker::Runner
        };
    }
    pub(crate) use other as todo;
}

impl Runner for u8 {
    fn run(&self) -> usize {
        0
    }
}

pub fn mixed_match_dyn(cond: bool, w: &Worker, d: &dyn Runner) -> usize {
    let x = match cond {
        true => w,
        false => d,
    };
    x.run()
}

pub fn uniform_match_worker(cond: bool, w1: &Worker, w2: &Worker) -> usize {
    let x = match cond {
        true => w1,
        false => w2,
    };
    x.run()
}

pub fn sole_surviving_match_return(opt: Option<Worker>) -> usize {
    let x = match opt {
        Some(w) => w,
        None => return 0,
    };
    x.run()
}

pub fn sole_surviving_match_todo(opt: Option<Worker>) -> usize {
    let x = match opt {
        Some(w) => w,
        None => todo!(),
    };
    x.run()
}

pub fn shadowed_local_macro_todo(cond: bool, w: &Worker, d: &dyn Runner) -> usize {
    macro_rules! todo {
        () => {
            d
        };
    }
    let x = match cond {
        true => w,
        false => todo!(),
    };
    x.run()
}

pub fn root_core_todo_bypasses_shadow(cond: bool, w: &Worker, d: &dyn Runner) -> usize {
    macro_rules! todo {
        () => {
            d
        };
    }
    let _ = d;
    let x = match cond {
        true => w,
        false => ::core::todo!(),
    };
    x.run()
}

pub fn use_alt_as_core_shadow(cond: bool, w: &Worker) -> usize {
    use alt_macro as core;
    let x = match cond {
        true => w,
        false => core::todo!(),
    };
    x.run()
}

pub fn use_alt_todo_after_match(cond: bool, w: &Worker) -> usize {
    let x = match cond {
        true => w,
        false => todo!(),
    };
    use alt_macro::todo;
    x.run()
}

pub fn mixed_if_else_dyn(cond: bool, w: &Worker, d: &dyn Runner) -> usize {
    let x = if cond { w } else { d };
    x.run()
}

pub fn uniform_if_else_worker(cond: bool, w1: &Worker, w2: &Worker) -> usize {
    let x = if cond { w1 } else { w2 };
    x.run()
}

pub fn local_shadows_free_fn<F: Fn() -> Box<dyn Runner>>(make_worker: F) -> usize {
    let x = make_worker();
    x.run()
}

pub fn explicit_dyn_erases_uniform_if(cond: bool, w1: &Worker, w2: &Worker) -> usize {
    let x: &dyn Runner = if cond { w1 } else { w2 };
    x.run()
}

pub fn infer_ref_preserves_worker(w: &Worker) -> usize {
    let x: &_ = w;
    x.run()
}

pub fn tuple_destructure_shadows_free_fn<T: Runner>(pair: (fn() -> T, u8)) -> usize {
    let (make_worker, _) = pair;
    make_worker().run()
}

pub fn fn_local_item_shadows_free_fn_before_and_after() -> usize {
    let a = make_worker().run();
    fn make_worker() -> &'static dyn Runner {
        &Worker
    }
    let b = make_worker().run();
    a + b
}

mod alt_fn {
    pub fn make_worker() -> &'static dyn crate::worker::Runner {
        &crate::worker::Worker
    }
}

pub fn block_use_shadows_free_fn() -> usize {
    let x = make_worker();
    use alt_fn::make_worker;
    x.run()
}

pub fn labeled_block_break_value_not_diverging(cond: bool, w: &Worker, d: &dyn Runner) -> usize {
    let x = match cond {
        true => w,
        false => 'blk: {
            break 'blk d;
        },
    };
    x.run()
}

pub fn box_dyn_erases_box_worker() -> usize {
    let b: Box<dyn Runner> = make_box_worker();
    b.run()
}

pub fn result_dyn_ok_infer_err_does_not_leak_worker() -> usize {
    let r: Result<&dyn Runner, _> = Worker::new();
    r.unwrap().run()
}

pub fn result_infer_ok_preserves_worker() -> usize {
    let r: Result<_, ()> = Worker::new();
    r.unwrap().run()
}

pub fn sibling_outer_still_calls_free_fn() -> usize {
    make_worker().run()
}

pub fn fallible_factory_and_trait_default_new() -> usize {
    let a = Worker::new().unwrap().run();
    let b = Guard::new().run();
    let c = TraitGuard::new().run();
    let _unwrapped_err_case = Worker::new();
    a + b + c + _unwrapped_err_case.run()
}
"#;

    let lib_rs = "pub mod worker;
pub mod caller;
";
    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib_rs.to_owned()),
        ("src/worker.rs", worker_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel = |fn_name: &str, needle: &str| -> Selection {
        let mut in_fn = false;
        for (idx, line) in caller_rs.lines().enumerate() {
            if line.contains(&format!("fn {fn_name}")) {
                in_fn = true;
            }
            if in_fn {
                if let Some(col) = line.find(needle) {
                    let target_col = col + needle.rfind("run").unwrap();
                    return select(&format!("src/caller.rs:{}:{}", idx + 1, target_col + 1));
                }
            }
        }
        panic!("missing {needle} inside {fn_name}");
    };

    // Unsound false-binding cases MUST remain unresolved ("method"), never bound to Worker::run or TraitGuard::run:
    for (fn_name, needle) in [
        ("mixed_match_dyn", "x.run()"),
        ("shadowed_local_macro_todo", "x.run()"),
        ("use_alt_as_core_shadow", "x.run()"),
        ("use_alt_todo_after_match", "x.run()"),
        ("mixed_if_else_dyn", "x.run()"),
        ("local_shadows_free_fn", "x.run()"),
        ("explicit_dyn_erases_uniform_if", "x.run()"),
        ("tuple_destructure_shadows_free_fn", "make_worker().run()"),
        (
            "fn_local_item_shadows_free_fn_before_and_after",
            "let a = make_worker().run();",
        ),
        (
            "fn_local_item_shadows_free_fn_before_and_after",
            "let b = make_worker().run();",
        ),
        (
            "fallible_factory_and_trait_default_new",
            "TraitGuard::new().run()",
        ),
        ("block_use_shadows_free_fn", "x.run()"),
        ("labeled_block_break_value_not_diverging", "x.run()"),
        ("box_dyn_erases_box_worker", "b.run()"),
        (
            "result_dyn_ok_infer_err_does_not_leak_worker",
            "r.unwrap().run()",
        ),
        (
            "fallible_factory_and_trait_default_new",
            "_unwrapped_err_case.run()",
        ),
    ] {
        let def = code.definition(&call_sel(fn_name, needle), &rev).unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // Sound positive cases MUST bind uniquely to <Worker as Runner>::run:
    let (worker_run_idx, worker_run_text) = worker_rs
        .lines()
        .enumerate()
        .find(|(_, l)| l.trim_start().starts_with("fn run(&self) -> usize {"))
        .unwrap();
    let worker_run_line = worker_run_idx + 1;
    let worker_run_col = worker_run_text.find("run").unwrap() + 1;
    let worker_run_site = format!(
        "src/worker.rs:{worker_run_line}:{worker_run_col}-{worker_run_line}:{}",
        worker_run_col + 3
    );
    for (fn_name, needle) in [
        ("uniform_match_worker", "x.run()"),
        ("sole_surviving_match_return", "x.run()"),
        ("sole_surviving_match_todo", "x.run()"),
        ("root_core_todo_bypasses_shadow", "x.run()"),
        ("uniform_if_else_worker", "x.run()"),
        ("infer_ref_preserves_worker", "x.run()"),
        ("result_infer_ok_preserves_worker", "r.unwrap().run()"),
        ("sibling_outer_still_calls_free_fn", "make_worker().run()"),
        (
            "fallible_factory_and_trait_default_new",
            "Worker::new().unwrap().run()",
        ),
        (
            "fallible_factory_and_trait_default_new",
            "Guard::new().run()",
        ),
    ] {
        let def = code.definition(&call_sel(fn_name, needle), &rev).unwrap();
        assert_eq!(
            bound(&def),
            worker_run_site,
            "{fn_name} ({needle}) should bind uniquely to Worker::run"
        );
    }
}

#[test]
fn rust_nav_v2_by_value_inherent_option_result_and_no_unsound_builtin_method_heuristics() {
    let types_rs = r#"use std::borrow::Borrow;
use std::ops::Deref;

pub trait Runner {
    fn run(&self) -> usize;
}

pub struct Inner;

impl Clone for Inner {
    fn clone(&self) -> Self {
        Inner
    }
}

impl Runner for Inner {
    fn run(&self) -> usize {
        1
    }
}

pub struct Alt;

impl Runner for Alt {
    fn run(&self) -> usize {
        99
    }
}

pub struct StoreIter;

impl StoreIter {
    pub fn step(&self) -> usize {
        2
    }
}

pub struct Wrapper {
    pub inner: Inner,
}

impl Wrapper {
    pub fn run(&self) -> usize {
        10
    }

    pub fn iter(&self) -> StoreIter {
        StoreIter
    }

    pub fn clone(&self) -> Inner {
        Inner
    }

    pub fn ok(&self) -> Inner {
        Inner
    }

    pub fn context(&self, _tag: &str) -> Inner {
        Inner
    }
}

impl AsRef<Inner> for Wrapper {
    fn as_ref(&self) -> &Inner {
        &self.inner
    }
}

impl Deref for Wrapper {
    type Target = Inner;

    fn deref(&self) -> &Inner {
        &self.inner
    }
}

impl Borrow<Inner> for Wrapper {
    fn borrow(&self) -> &Inner {
        &self.inner
    }
}

pub trait DynAsRef {
    fn as_ref(&self) -> &'static dyn Runner {
        &Alt
    }
}

pub trait DynClone {
    fn clone(&self) -> &'static dyn Runner {
        &Alt
    }
}

pub struct EraseWrap;

impl EraseWrap {
    pub fn run(&self) -> usize {
        20
    }
}

impl DynAsRef for EraseWrap {}
impl DynClone for EraseWrap {}

pub trait CustomCtx {
    fn context(self, _s: &str) -> Option<Alt>;
}
impl CustomCtx for Option<Inner> {
    fn context(self, _s: &str) -> Option<Alt> {
        Some(Alt)
    }
}

pub trait CustomOptOk {
    fn ok(self) -> Option<Alt>;
}
impl CustomOptOk for Option<Inner> {
    fn ok(self) -> Option<Alt> {
        Some(Alt)
    }
}

pub trait ByValAsRef {
    fn as_ref(self) -> Option<Alt>;
    fn as_mut(&self) -> Option<Alt>;
}
impl ByValAsRef for Option<Inner> {
    fn as_ref(self) -> Option<Alt> {
        Some(Alt)
    }
    fn as_mut(&self) -> Option<Alt> {
        Some(Alt)
    }
}

pub trait BorrowedOptTake {
    fn unwrap(self) -> Alt;
}
impl BorrowedOptTake for &Option<Inner> {
    fn unwrap(self) -> Alt {
        Alt
    }
}

pub trait BorrowedResOk {
    fn ok(self) -> Option<Alt>;
}
impl BorrowedResOk for &Result<Inner, ()> {
    fn ok(self) -> Option<Alt> {
        Some(Alt)
    }
}

pub trait CustomVecIter {
    fn iter(&self) -> std::vec::IntoIter<Alt>;
}
impl CustomVecIter for Vec<Inner> {
    fn iter(&self) -> std::vec::IntoIter<Alt> {
        vec![Alt].into_iter()
    }
}

pub trait CustomVecFirst {
    fn first(&self) -> Alt;
}
impl CustomVecFirst for Vec<Inner> {
    fn first(&self) -> Alt {
        Alt
    }
}

pub trait OptRun {
    fn run(&self) -> usize;
}
impl OptRun for Option<&Inner> {
    fn run(&self) -> usize {
        42
    }
}

pub trait ByValOptClone {
    fn clone(self) -> Option<Alt>;
}
impl ByValOptClone for Option<Inner> {
    fn clone(self) -> Option<Alt> {
        Some(Alt)
    }
}

pub trait OtherRun {
    fn run(&self) -> usize {
        30
    }
}
impl OtherRun for StoreIter {}

pub struct NonCloneInner;
impl NonCloneInner {
    pub fn run(&self) -> usize {
        7
    }
}
pub trait CustomOptClone {
    fn clone(&self) -> Option<Alt>;
}
impl CustomOptClone for Option<NonCloneInner> {
    fn clone(&self) -> Option<Alt> {
        Some(Alt)
    }
}
"#;

    let caller_rs = r#"use std::borrow::Borrow;
use std::ops::Deref;

use crate::types::{
    BorrowedOptTake, BorrowedResOk, ByValAsRef, ByValOptClone, CustomCtx, CustomOptClone,
    CustomOptOk, CustomVecFirst, CustomVecIter, DynAsRef, DynClone, EraseWrap, Inner,
    NonCloneInner, OptRun, OtherRun, Runner, StoreIter, Wrapper,
};

// User structs with explicit type-changing AsRef/Deref/Borrow/iter/clone/ok/context:
pub fn wrapper_as_ref(w: &Wrapper) -> usize {
    w.as_ref().run()
}

pub fn wrapper_deref(w: &Wrapper) -> usize {
    w.deref().run()
}

pub fn wrapper_borrow(w: &Wrapper) -> usize {
    let inner: &Inner = w.borrow();
    inner.run()
}

pub fn wrapper_iter_step(w: &Wrapper) -> usize {
    w.iter().step()
}

pub fn wrapper_iter_no_false_wrapper_run(w: &Wrapper) -> usize {
    let it: StoreIter = w.iter();
    let _ = it;
    w.iter().run()
}

pub fn wrapper_custom_clone(w: &Wrapper) -> usize {
    w.clone().run()
}

pub fn wrapper_custom_ok(w: &Wrapper) -> usize {
    w.ok().run()
}

pub fn wrapper_custom_context(w: &Wrapper) -> usize {
    w.context("k").run()
}

// Negative controls (Pisib a318face, 2de1934d, b16fbc58, 9330da6d + Astra f2cfd5cc):
pub fn erase_wrap_as_ref(e: &EraseWrap) -> usize {
    e.as_ref().run()
}

pub fn erase_wrap_clone(e: &EraseWrap) -> usize {
    e.clone().run()
}

pub fn option_clone_by_val_beats_std_clone(opt: Option<Inner>) -> usize {
    opt.clone().unwrap().run()
}

pub fn option_custom_context_calls_alt(opt: Option<Inner>) -> usize {
    opt.context("x").unwrap().run()
}

pub fn option_custom_ok_calls_alt(opt: Option<Inner>) -> usize {
    opt.ok().unwrap().run()
}

pub fn option_byval_as_ref_calls_alt(opt: Option<Inner>) -> usize {
    opt.as_ref().unwrap().run()
}

pub fn option_ref_as_mut_calls_alt(opt: Option<Inner>) -> usize {
    opt.as_mut().unwrap().run()
}

pub fn result_double_ok_calls_alt(res: Result<Inner, ()>) -> usize {
    res.ok().ok().unwrap().run()
}

pub fn borrowed_option_unwrap_calls_alt(opt: &Option<Inner>) -> usize {
    opt.unwrap().run()
}

pub fn ref_expr_option_unwrap_calls_alt(opt: Option<Inner>) -> usize {
    (&opt).unwrap().run()
}

pub fn borrowed_result_ok_calls_alt(res: &Result<Inner, ()>) -> usize {
    res.ok().unwrap().run()
}

pub fn param_ref_option_unwrap_calls_alt(ref opt: Option<Inner>) -> usize {
    opt.unwrap().run()
}

pub fn local_ref_option_unwrap_calls_alt(opt: Option<Inner>) -> usize {
    let ref y = opt;
    y.unwrap().run()
}

pub fn local_ref_result_ok_calls_alt(res: Result<Inner, ()>) -> usize {
    let ref y = res;
    y.ok().unwrap().run()
}

pub fn nested_borrowed_option_match_calls_alt(x: &Option<Option<Inner>>) -> usize {
    if let Some(y) = x {
        y.unwrap().run()
    } else {
        0
    }
}

pub fn option_non_clone_custom_clone_calls_alt(opt: Option<NonCloneInner>) -> usize {
    opt.clone().unwrap().run()
}

pub fn vec_custom_iter_calls_alt(xs: Vec<Inner>) -> usize {
    let mut sum = 0;
    for item in xs.iter() {
        sum += item.run();
    }
    sum
}

pub fn vec_custom_first_calls_alt(xs: Vec<Inner>) -> usize {
    xs.first().run()
}

pub fn slice_first_calls_opt_run(xs: &[Inner]) -> usize {
    xs.first().run()
}

pub fn slice_iter_next_calls_opt_run(xs: &[Inner]) -> usize {
    xs.iter().next().run()
}

// Positive controls (by-value inherent Option/Result methods, match ergonomics, explicit Clone, for-loop):
pub fn explicit_impl_clone_inner(i: &Inner) -> usize {
    i.clone().run()
}

pub fn owned_result_ok_unwrap(res: Result<Inner, ()>) -> usize {
    res.ok().unwrap().run()
}

pub fn owned_option_unwrap(opt: Option<Inner>) -> usize {
    opt.unwrap().run()
}

pub fn local_ref_concrete_inner(i: Inner) -> usize {
    let ref y = i;
    y.run()
}

pub fn borrowed_option_if_let_some(opt: &Option<Inner>) -> usize {
    if let Some(inner) = opt {
        inner.run()
    } else {
        0
    }
}

pub fn ref_expr_option_if_let_some(opt: Option<Inner>) -> usize {
    if let Some(inner) = &opt {
        inner.run()
    } else {
        0
    }
}

pub fn for_loop_over_vec_binds_inner(xs: Vec<Inner>) -> usize {
    let mut sum = 0;
    for item in xs {
        sum += item.run();
    }
    sum
}
"#;

    let lib_rs = "pub mod types;\npub mod caller;\n";
    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib_rs.to_owned()),
        ("src/types.rs", types_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel = |fn_name: &str, needle: &str, method: &str| -> Selection {
        let mut in_fn = false;
        for (idx, line) in caller_rs.lines().enumerate() {
            if line.contains(&format!("fn {fn_name}")) {
                in_fn = true;
            }
            if in_fn {
                if let Some(col) = line.find(needle) {
                    let target_col = col + needle.rfind(method).unwrap();
                    return select(&format!("src/caller.rs:{}:{}", idx + 1, target_col + 1));
                }
            }
        }
        panic!("missing {needle} inside {fn_name}");
    };

    let find_site = |header: &str, method: &str| -> String {
        let (idx, line) = types_rs
            .lines()
            .enumerate()
            .find(|(_, l)| l.trim_start().starts_with(header))
            .unwrap();
        let line_no = idx + 1;
        let col = line.find(method).unwrap() + 1;
        format!(
            "src/types.rs:{line_no}:{col}-{line_no}:{}",
            col + method.len()
        )
    };
    let inner_run = find_site("fn run(&self) -> usize {", "run");
    let store_step = find_site("pub fn step(&self) -> usize {", "step");

    // All 21 negative controls MUST stay unresolved ("method"), never falsely binding:
    for (fn_name, needle) in [
        ("wrapper_iter_no_false_wrapper_run", "w.iter().run()"),
        ("erase_wrap_as_ref", "e.as_ref().run()"),
        ("erase_wrap_clone", "e.clone().run()"),
        (
            "option_clone_by_val_beats_std_clone",
            "opt.clone().unwrap().run()",
        ),
        (
            "option_custom_context_calls_alt",
            "opt.context(\"x\").unwrap().run()",
        ),
        ("option_custom_ok_calls_alt", "opt.ok().unwrap().run()"),
        (
            "option_byval_as_ref_calls_alt",
            "opt.as_ref().unwrap().run()",
        ),
        ("option_ref_as_mut_calls_alt", "opt.as_mut().unwrap().run()"),
        ("result_double_ok_calls_alt", "res.ok().ok().unwrap().run()"),
        ("borrowed_option_unwrap_calls_alt", "opt.unwrap().run()"),
        ("ref_expr_option_unwrap_calls_alt", "(&opt).unwrap().run()"),
        ("borrowed_result_ok_calls_alt", "res.ok().unwrap().run()"),
        ("param_ref_option_unwrap_calls_alt", "opt.unwrap().run()"),
        ("local_ref_option_unwrap_calls_alt", "y.unwrap().run()"),
        ("local_ref_result_ok_calls_alt", "y.ok().unwrap().run()"),
        ("nested_borrowed_option_match_calls_alt", "y.unwrap().run()"),
        (
            "option_non_clone_custom_clone_calls_alt",
            "opt.clone().unwrap().run()",
        ),
        ("vec_custom_iter_calls_alt", "sum += item.run();"),
        ("vec_custom_first_calls_alt", "xs.first().run()"),
        ("slice_first_calls_opt_run", "xs.first().run()"),
        ("slice_iter_next_calls_opt_run", "xs.iter().next().run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // All 14 positive controls MUST bind uniquely to <Inner as Runner>::run or StoreIter::step:
    assert_eq!(
        bound(
            &code
                .definition(
                    &call_sel("wrapper_iter_step", "w.iter().step()", "step"),
                    &rev
                )
                .unwrap()
        ),
        store_step
    );
    for (fn_name, needle) in [
        ("wrapper_as_ref", "w.as_ref().run()"),
        ("wrapper_deref", "w.deref().run()"),
        ("wrapper_borrow", "inner.run()"),
        ("wrapper_custom_clone", "w.clone().run()"),
        ("wrapper_custom_ok", "w.ok().run()"),
        ("wrapper_custom_context", "w.context(\"k\").run()"),
        ("explicit_impl_clone_inner", "i.clone().run()"),
        ("owned_result_ok_unwrap", "res.ok().unwrap().run()"),
        ("owned_option_unwrap", "opt.unwrap().run()"),
        ("local_ref_concrete_inner", "y.run()"),
        ("borrowed_option_if_let_some", "inner.run()"),
        ("ref_expr_option_if_let_some", "inner.run()"),
        ("for_loop_over_vec_binds_inner", "sum += item.run();"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_run,
            "{fn_name} ({needle}) should bind uniquely to <Inner as Runner>::run, got {:?}",
            def.answers
        );
    }
}

#[test]
fn async_future_labeled_block_and_unary_controls_are_sound() {
    let types_rs = r#"use std::future::{Future, IntoFuture, Ready, ready};
use std::ops::{Deref, Neg, Not};

pub trait Runner {
    fn run(&self) -> usize;
}

#[derive(Clone, Copy)]
pub struct Inner;

impl Runner for Inner {
    fn run(&self) -> usize {
        1
    }
}

pub struct Alt;

impl Runner for Alt {
    fn run(&self) -> usize {
        2
    }
}

impl Alt {
    pub fn run(&self) -> usize {
        2
    }
}

pub struct Other;

impl Other {
    pub fn run(&self) -> usize {
        3
    }
}

pub struct Source;

impl Source {
    pub async fn read_opt(&self) -> Option<Inner> {
        Some(Inner)
    }

    pub async fn open_opt() -> Option<Inner> {
        Some(Inner)
    }
}

pub async fn get_opt() -> Option<Inner> {
    Some(Inner)
}

pub async fn get_inner() -> Inner {
    Inner
}

pub async fn get_ref_opt(opt: &Option<Inner>) -> &Option<Inner> {
    opt
}

pub async fn get_vec() -> Vec<Inner> {
    vec![Inner]
}

pub fn make_opt() -> Option<Inner> {
    Some(Inner)
}

pub struct IntoFut;

impl IntoFut {
    pub fn run(&self) -> usize {
        10
    }
}

impl IntoFuture for IntoFut {
    type Output = Alt;
    type IntoFuture = Ready<Alt>;

    fn into_future(self) -> Self::IntoFuture {
        ready(Alt)
    }
}

pub fn make_into_future() -> IntoFut {
    IntoFut
}

pub struct DerefWrap(pub Alt);

impl DerefWrap {
    pub fn run(&self) -> usize {
        11
    }
}

impl Deref for DerefWrap {
    type Target = Alt;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

pub struct NotWrap;

impl NotWrap {
    pub fn run(&self) -> usize {
        12
    }

    pub fn prep(&self) -> bool {
        true
    }
}

impl Not for NotWrap {
    type Output = Alt;

    fn not(self) -> Self::Output {
        Alt
    }
}

pub struct NegWrap;

impl NegWrap {
    pub fn run(&self) -> usize {
        13
    }
}

impl Neg for NegWrap {
    type Output = Alt;

    fn neg(self) -> Self::Output {
        Alt
    }
}

pub trait FutureTake {
    fn unwrap(self) -> Alt;
}

impl<F: Future<Output = Option<Inner>>> FutureTake for F {
    fn unwrap(self) -> Alt {
        Alt
    }
}

pub trait FutureRun {
    fn run(self) -> usize;
}

impl<F: Future> FutureRun for F {
    fn run(self) -> usize {
        99
    }
}

pub trait BorrowedTake {
    fn unwrap(self) -> Alt;
}

impl BorrowedTake for &Option<Inner> {
    fn unwrap(self) -> Alt {
        Alt
    }
}
"#;
    let caller_rs = r#"use crate::types::{
    Alt, BorrowedTake, DerefWrap, FutureRun, FutureTake, Inner, NegWrap, NotWrap, Runner, Source,
    get_inner, get_opt, get_ref_opt, get_vec, make_into_future, make_opt,
};

macro_rules! early {
    ($d:expr) => {
        return $d;
    };
}

// 16 negative controls (each genuinely dispatches to Alt, FutureRun, or &dyn Runner in rustc 1.97.1):

pub fn async_fn_option_unwrap_before_await() -> usize {
    get_opt().unwrap().run()
}

pub fn async_method_option_unwrap_before_await(s: &Source) -> usize {
    s.read_opt().unwrap().run()
}

pub fn async_assoc_option_unwrap_before_await() -> usize {
    Source::open_opt().unwrap().run()
}

pub fn async_fn_concrete_before_await() -> usize {
    get_inner().run()
}

pub async fn async_fn_borrowed_option_after_await_unwrap(opt: &Option<Inner>) -> usize {
    get_ref_opt(opt).await.unwrap().run()
}

pub fn async_block_unwrap_before_await() -> usize {
    let f = async { make_opt() };
    f.unwrap().run()
}

pub async fn async_block_labeled_break_coercion(flag: bool, inner: &Inner, alt: &Alt) -> usize {
    let f = async {
        'out: {
            if flag {
                break 'out alt as &dyn Runner;
            }
            inner
        }
    };
    f.await.run()
}

pub fn sync_labeled_break_coercion(flag: bool, inner: &Inner, alt: &Alt) -> usize {
    let x = 'out: {
        if flag {
            break 'out alt as &dyn Runner;
        }
        inner
    };
    x.run()
}

pub async fn async_block_macro_hidden_return(flag: bool, inner: &Inner, alt: &Alt) -> usize {
    let d: &dyn Runner = alt;
    let f = async {
        if flag {
            early!(d);
        }
        inner
    };
    f.await.run()
}

pub async fn async_block_explicit_return_coercion(flag: bool, inner: &Inner, alt: &Alt) -> usize {
    let d: &dyn Runner = alt;
    let f = async {
        if flag {
            return d;
        }
        inner
    };
    f.await.run()
}

pub async fn async_block_nested_async_fn_single_await() -> usize {
    (async { get_inner() }).await.run()
}

pub async fn async_block_nested_async_block_single_await(inner: Inner) -> usize {
    (async { async { inner } }).await.run()
}

pub async fn into_future_concrete_await() -> usize {
    make_into_future().await.run()
}

pub fn unary_deref_custom_target(dw: &DerefWrap) -> usize {
    (**dw).run()
}

pub fn unary_deref_ref_peel_to_deref_wrap(dw: &DerefWrap) -> usize {
    (*dw).run()
}

pub fn unary_not_custom_output(nw: NotWrap) -> usize {
    (!nw).run()
}

pub fn unary_neg_custom_output(gw: NegWrap) -> usize {
    (-gw).run()
}

// 12 positive controls (each genuinely dispatches to <Inner as Runner>::run or NotWrap::prep):

pub async fn async_fn_option_unwrap_after_await() -> usize {
    get_opt().await.unwrap().run()
}

pub async fn async_method_option_unwrap_after_await(s: &Source) -> usize {
    s.read_opt().await.unwrap().run()
}

pub async fn async_assoc_option_unwrap_after_await() -> usize {
    Source::open_opt().await.unwrap().run()
}

pub async fn async_fn_concrete_after_await() -> usize {
    get_inner().await.run()
}

pub async fn async_fn_borrowed_option_if_let_after_await(opt: &Option<Inner>) -> usize {
    if let Some(i) = get_ref_opt(opt).await {
        return i.run();
    }
    0
}

pub async fn async_fn_vec_for_loop_after_await() -> usize {
    let mut sum = 0;
    for item in get_vec().await {
        sum += item.run();
    }
    sum
}

pub async fn async_block_plain_await() -> usize {
    (async { make_opt() }).await.unwrap().run()
}

pub async fn async_block_copied_var_await() -> usize {
    let f = async { make_opt() };
    let g = f;
    g.await.unwrap().run()
}

pub async fn async_block_nested_async_fn_double_await() -> usize {
    (async { get_inner() }).await.await.run()
}

pub async fn async_block_inner_call_resolved(inner: &Inner) -> usize {
    let f = async { inner.run() };
    f.await
}

pub fn labeled_block_inner_call_resolved(flag: bool, inner: &Inner) -> usize {
    'out: {
        if flag {
            break 'out 0;
        }
        inner.run()
    }
}

pub fn unary_operand_inner_call_resolved(nw: &NotWrap) -> bool {
    !nw.prep()
}
"#;
    let lib_rs = "pub mod types;
pub mod caller;
";
    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", lib_rs.to_owned()),
        ("src/types.rs", types_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel = |fn_name: &str, needle: &str, method: &str| -> Selection {
        let mut in_fn = false;
        for (idx, line) in caller_rs.lines().enumerate() {
            if line.contains(&format!("fn {fn_name}")) {
                in_fn = true;
            }
            if in_fn {
                if let Some(col) = line.find(needle) {
                    let target_col = col + needle.rfind(method).unwrap();
                    return select(&format!("src/caller.rs:{}:{}", idx + 1, target_col + 1));
                }
            }
        }
        panic!("missing {needle} inside {fn_name}");
    };

    let find_site = |marker: &str, method: &str| -> String {
        let lines: Vec<&str> = types_rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(marker))
            .unwrap_or_else(|| panic!("missing marker {marker}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if line.contains("fn ") && line.contains(method) {
                let line_no = start + offset + 1;
                let col = line.find(method).unwrap() + 1;
                return format!(
                    "src/types.rs:{line_no}:{col}-{line_no}:{}",
                    col + method.len()
                );
            }
        }
        panic!("missing {method} after {marker}");
    };
    let inner_run = find_site("impl Runner for Inner", "run");
    let other_run = find_site("impl Other", "run");
    let not_wrap_prep = find_site("pub fn prep(&self) -> bool", "prep");

    // All 16 negative controls MUST stay unresolved ("method"), never falsely binding to Inner::run:
    for (fn_name, needle) in [
        (
            "async_fn_option_unwrap_before_await",
            "get_opt().unwrap().run()",
        ),
        (
            "async_method_option_unwrap_before_await",
            "s.read_opt().unwrap().run()",
        ),
        (
            "async_assoc_option_unwrap_before_await",
            "Source::open_opt().unwrap().run()",
        ),
        ("async_fn_concrete_before_await", "get_inner().run()"),
        (
            "async_fn_borrowed_option_after_await_unwrap",
            "get_ref_opt(opt).await.unwrap().run()",
        ),
        ("async_block_unwrap_before_await", "f.unwrap().run()"),
        ("async_block_labeled_break_coercion", "f.await.run()"),
        ("sync_labeled_break_coercion", "x.run()"),
        ("async_block_macro_hidden_return", "f.await.run()"),
        ("async_block_explicit_return_coercion", "f.await.run()"),
        (
            "async_block_nested_async_fn_single_await",
            "(async { get_inner() }).await.run()",
        ),
        (
            "async_block_nested_async_block_single_await",
            "(async { async { inner } }).await.run()",
        ),
        (
            "into_future_concrete_await",
            "make_into_future().await.run()",
        ),
        ("unary_deref_custom_target", "(**dw).run()"),
        ("unary_not_custom_output", "(!nw).run()"),
        ("unary_neg_custom_output", "(-gw).run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // All 13 positive controls MUST bind uniquely to <Inner as Runner>::run, NotWrap::prep, or DerefWrap::run:
    let deref_wrap_run = find_site("impl DerefWrap", "run");
    assert_eq!(
        bound(
            &code
                .definition(
                    &call_sel("unary_deref_ref_peel_to_deref_wrap", "(*dw).run()", "run"),
                    &rev
                )
                .unwrap()
        ),
        deref_wrap_run
    );
    assert_eq!(
        bound(
            &code
                .definition(
                    &call_sel("unary_operand_inner_call_resolved", "!nw.prep()", "prep"),
                    &rev
                )
                .unwrap()
        ),
        not_wrap_prep
    );
    for (fn_name, needle) in [
        (
            "async_fn_option_unwrap_after_await",
            "get_opt().await.unwrap().run()",
        ),
        (
            "async_method_option_unwrap_after_await",
            "s.read_opt().await.unwrap().run()",
        ),
        (
            "async_assoc_option_unwrap_after_await",
            "Source::open_opt().await.unwrap().run()",
        ),
        ("async_fn_concrete_after_await", "get_inner().await.run()"),
        ("async_fn_borrowed_option_if_let_after_await", "i.run()"),
        ("async_fn_vec_for_loop_after_await", "item.run()"),
        (
            "async_block_plain_await",
            "(async { make_opt() }).await.unwrap().run()",
        ),
        ("async_block_copied_var_await", "g.await.unwrap().run()"),
        (
            "async_block_nested_async_fn_double_await",
            "(async { get_inner() }).await.await.run()",
        ),
        ("async_block_inner_call_resolved", "inner.run()"),
        ("labeled_block_inner_call_resolved", "inner.run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_run,
            "{fn_name} ({needle}) should bind uniquely to <Inner as Runner>::run, got {:?}",
            def.answers
        );
    }

    // Incremental cross-file provenance check: changing `get_opt` in `src/types.rs` from
    // `Option<Inner>` to `Option<Other>` must invalidate `async_fn_option_unwrap_after_await`
    // in untouched `src/caller.rs` on incremental re-ingest and rebind cleanly to `Other::run`.
    let updated_types = types_rs.replace(
        "pub async fn get_opt() -> Option<Inner> {
    Some(Inner)
}",
        "pub async fn get_opt() -> Option<Other> {
    Some(Other)
}",
    );
    assert_ne!(updated_types, types_rs);
    fs::write(fixture.repo.join("src/types.rs"), &updated_types).unwrap();
    commit_tree(&fixture.repo, "change get_opt return type to Option<Other>");
    fixture.ingest();
    let rev2 = fixture.at_head();
    let def2 = code
        .definition(
            &call_sel(
                "async_fn_option_unwrap_after_await",
                "get_opt().await.unwrap().run()",
                "run",
            ),
            &rev2,
        )
        .unwrap();
    assert_eq!(
        bound(&def2),
        other_run,
        "after cross-file async fn edit, get_opt().await.unwrap().run() should rebind to Other::run, got {:?}",
        def2.answers
    );
}

#[test]
fn code_navigate_algebraic_tuples_borrowed_collections_and_ref_future() {
    let types_rs = r#"use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};

#[derive(Copy, Clone)]
pub struct Inner;

#[derive(Copy, Clone)]
pub struct Other;

pub trait Do {
    fn run(&self);
}

impl Do for Inner {
    fn run(&self) {}
}

impl Other {
    pub fn run(&self) {}
}

pub trait Pick {
    fn unwrap(self) -> Other;
}

impl Pick for &Option<Inner> {
    fn unwrap(self) -> Other {
        Other
    }
}

pub trait RefFutPick {
    fn unwrap(self) -> Other;
}

impl<F: Future> RefFutPick for &F {
    fn unwrap(self) -> Other {
        Other
    }
}

pub struct Slot(pub Option<Inner>, pub u8);

pub struct Wrap(pub Inner, pub u8);

impl Wrap {
    pub fn make(inner: Inner) -> Self {
        Self(inner, 1)
    }
}

pub type OptInner = Option<Inner>;
pub type RefOptInner<'a> = &'a OptInner;
pub type MyInner = Inner;
pub type MyPair = (MyInner, u8);

pub struct RefFut;

impl Future for &RefFut {
    type Output = Other;
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Other> {
        Poll::Ready(Other)
    }
}

pub fn make_opt_pair() -> Option<(Inner, u8)> {
    Some((Inner, 1))
}

pub fn make_pair() -> (Inner, u8) {
    (Inner, 1)
}

pub async fn fetch_pair() -> Result<(Inner, u8), ()> {
    Ok((Inner, 1))
}

pub async fn get_opt() -> Option<Inner> {
    Some(Inner)
}
"#;
    let caller_rs = r#"use crate::types::{
    Do, Inner, MyPair, Other, Pick, RefFut, RefFutPick, RefOptInner, Slot, Wrap, fetch_pair,
    get_opt, make_opt_pair, make_pair,
};

pub fn borrowed_tuple_destructure_option_unwrap(t: &(Option<Inner>, u8)) {
    let (a, _) = t;
    a.unwrap().run();
}

pub fn borrowed_tuple_field_option_unwrap(t: &(Option<Inner>, u8)) {
    t.0.unwrap().run();
}

pub fn borrowed_tuple_ref_pat_option_unwrap(t: &(Option<Inner>, u8)) {
    let &(b, _) = t;
    b.unwrap().run();
}

pub fn borrowed_tuple_literal_destructure_option_unwrap(opt: Option<Inner>) {
    let (a, _) = &(opt, 0u8);
    a.unwrap().run();
}

pub fn owned_tuple_ref_binding_option_unwrap(opt: Option<Inner>) {
    let (ref a, _) = (opt, 0u8);
    a.unwrap().run();
}

pub fn borrowed_tuple_struct_pat_option_unwrap(w: &Slot) {
    let Slot(a, _) = w;
    a.unwrap().run();
}

pub fn borrowed_vec_for_option_unwrap(v: &Vec<Option<Inner>>) {
    for a in v {
        a.unwrap().run();
    }
}

pub fn borrowed_vec_index_option_unwrap(v: &Vec<Option<Inner>>) {
    v[0].unwrap().run();
}

pub fn owned_vec_ref_for_option_unwrap(v: Vec<Option<Inner>>) {
    for a in &v {
        a.unwrap().run();
    }
}

pub fn borrowed_slice_for_option_unwrap(s: &[Option<Inner>]) {
    for a in s {
        a.unwrap().run();
    }
}

pub fn borrowed_vec_tuple_for_option_unwrap(v: &Vec<(Option<Inner>, u8)>) {
    for (a, _) in v {
        a.unwrap().run();
    }
}

pub fn nested_borrowed_option_match_unwrap(o: &Option<Option<Inner>>) {
    if let Some(a) = o {
        a.unwrap().run();
    }
}

pub fn nested_owned_option_ref_match_unwrap(o: Option<Option<Inner>>) {
    if let Some(ref a) = o {
        a.unwrap().run();
    }
}

pub fn ref_alias_option_unwrap(x: RefOptInner<'_>) {
    x.unwrap().run();
}

pub async fn ref_future_await(rf: &RefFut) {
    rf.await.run();
}

pub fn ref_async_fn_future_unwrap() {
    let f = get_opt();
    (&f).unwrap().run();
}

pub fn tuple_rest_leading_skip(t: (Inner, Inner, Other)) {
    let (.., x) = t;
    x.run();
}

pub fn tuple_rest_middle_skip(t: (Inner, Inner, Inner, Other)) {
    let (_, .., b) = t;
    b.run();
}

pub fn tuple_type_annotation_erasure(a: &Inner) {
    let (x,): (&dyn Do,) = (a,);
    x.run();
}

pub fn tuple_mixed_annotation_erased_slot(a: &Inner) {
    let (x, _): (&dyn Do, &Inner) = (a, a);
    x.run();
}

pub fn tuple_struct_field_access(w: &Slot) {
    w.0.unwrap().run();
}

pub fn tuple_struct_constructor_field() {
    let w = Wrap(Inner, 1u8);
    w.0.run();
}

pub fn tuple_struct_self_constructor_field() {
    let w = Wrap::make(Inner);
    w.0.run();
}

pub fn tuple_literal_field_access() {
    let t = (make_pair().0, 0u8);
    t.0.run();
}

pub fn tuple_literal_destructure() {
    let t = (Inner, 0u8);
    let (a, _) = t;
    a.run();
}

pub fn tuple_rest_before_dots(t: (Inner, Other, Other)) {
    let (first, ..) = t;
    first.run();
}

pub fn tuple_mixed_annotation_concrete_slot(a: &Inner) {
    let (_, y): (&dyn Do, &Inner) = (a, a);
    y.run();
}

pub fn owned_vec_option_for_unwrap(v: Vec<Option<Inner>>) {
    for a in v {
        a.unwrap().run();
    }
}

pub fn borrowed_vec_option_for_match(v: &Vec<Option<Inner>>) {
    for a in v {
        if let Some(i) = a {
            i.run();
        }
    }
}

pub fn borrowed_nested_option_double_match(o: &Option<Option<Inner>>) {
    if let Some(Some(i)) = o {
        i.run();
    }
}

pub fn vec_of_tuples_for_destructure(v: Vec<(Inner, u8)>) {
    for (i, _) in v {
        i.run();
    }
}

pub fn option_of_tuple_unwrap_destructure() {
    let (i, _) = make_opt_pair().unwrap();
    i.run();
}

pub async fn async_fn_result_of_tuple_await_unwrap() {
    let (i, _) = fetch_pair().await.unwrap();
    i.run();
}

pub fn chained_tuple_type_alias(p: MyPair) {
    p.0.run();
}

pub fn tuple_param_pattern((i, _): (Inner, u8)) {
    i.run();
}
"#;
    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", "pub mod types;\npub mod caller;\n".to_owned()),
        ("src/types.rs", types_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();

    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel = |fn_name: &str, needle: &str, method: &str| -> Selection {
        let lines: Vec<&str> = caller_rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(&format!("fn {fn_name}(")))
            .unwrap_or_else(|| panic!("missing fn {fn_name}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if let Some(pos) = line.find(needle) {
                let mrel = needle
                    .rfind(&format!(".{method}("))
                    .map(|p| p + 1)
                    .unwrap_or_else(|| panic!("missing .{method}( in {needle}"));
                let line_no = start + offset + 1;
                let col = pos + mrel + 1;
                return select(&format!("src/caller.rs:{line_no}:{col}"));
            }
        }
        panic!("missing {needle} in {fn_name}");
    };
    let find_site = |marker: &str, method: &str| -> String {
        let lines: Vec<&str> = types_rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(marker))
            .unwrap_or_else(|| panic!("missing marker {marker}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if line.contains("fn ") && line.contains(method) {
                let line_no = start + offset + 1;
                let col = line.find(method).unwrap() + 1;
                return format!(
                    "src/types.rs:{line_no}:{col}-{line_no}:{}",
                    col + method.len()
                );
            }
        }
        panic!("missing {method} after {marker}");
    };
    let inner_run = find_site("impl Do for Inner", "run");
    let other_run = find_site("impl Other", "run");

    // All 20 negative controls MUST stay unresolved ("method"), never falsely binding to Inner::run:
    for (fn_name, needle) in [
        (
            "borrowed_tuple_destructure_option_unwrap",
            "a.unwrap().run()",
        ),
        ("borrowed_tuple_field_option_unwrap", "t.0.unwrap().run()"),
        ("borrowed_tuple_ref_pat_option_unwrap", "b.unwrap().run()"),
        (
            "borrowed_tuple_literal_destructure_option_unwrap",
            "a.unwrap().run()",
        ),
        ("owned_tuple_ref_binding_option_unwrap", "a.unwrap().run()"),
        (
            "borrowed_tuple_struct_pat_option_unwrap",
            "a.unwrap().run()",
        ),
        ("borrowed_vec_for_option_unwrap", "a.unwrap().run()"),
        ("borrowed_vec_index_option_unwrap", "v[0].unwrap().run()"),
        ("owned_vec_ref_for_option_unwrap", "a.unwrap().run()"),
        ("borrowed_slice_for_option_unwrap", "a.unwrap().run()"),
        ("borrowed_vec_tuple_for_option_unwrap", "a.unwrap().run()"),
        ("nested_borrowed_option_match_unwrap", "a.unwrap().run()"),
        ("nested_owned_option_ref_match_unwrap", "a.unwrap().run()"),
        ("ref_alias_option_unwrap", "x.unwrap().run()"),
        ("ref_future_await", "rf.await.run()"),
        ("ref_async_fn_future_unwrap", "(&f).unwrap().run()"),
        ("tuple_rest_leading_skip", "x.run()"),
        ("tuple_rest_middle_skip", "b.run()"),
        ("tuple_type_annotation_erasure", "x.run()"),
        ("tuple_mixed_annotation_erased_slot", "x.run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // All 15 positive controls MUST bind uniquely to Inner::run:
    for (fn_name, needle) in [
        ("tuple_struct_field_access", "w.0.unwrap().run()"),
        ("tuple_struct_constructor_field", "w.0.run()"),
        ("tuple_struct_self_constructor_field", "w.0.run()"),
        ("tuple_literal_field_access", "t.0.run()"),
        ("tuple_literal_destructure", "a.run()"),
        ("tuple_rest_before_dots", "first.run()"),
        ("tuple_mixed_annotation_concrete_slot", "y.run()"),
        ("owned_vec_option_for_unwrap", "a.unwrap().run()"),
        ("borrowed_vec_option_for_match", "i.run()"),
        ("borrowed_nested_option_double_match", "i.run()"),
        ("vec_of_tuples_for_destructure", "i.run()"),
        ("option_of_tuple_unwrap_destructure", "i.run()"),
        ("async_fn_result_of_tuple_await_unwrap", "i.run()"),
        ("chained_tuple_type_alias", "p.0.run()"),
        ("tuple_param_pattern", "i.run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_run,
            "{fn_name} ({needle}) should bind uniquely to Inner::run, got {:?}",
            def.answers
        );
    }

    // Incremental cross-file provenance check: changing both `Wrap(pub Inner, pub u8)` and
    // `make_pair() -> (Inner, u8)` in `src/types.rs` to `Other` must invalidate the
    // tuple-struct and synthetic-tuple-literal calls in untouched `src/caller.rs` and
    // rebind them cleanly to `Other::run`.
    let updated_types = types_rs
        .replace(
            "pub struct Wrap(pub Inner, pub u8);",
            "pub struct Wrap(pub Other, pub u8);",
        )
        .replace(
            "pub fn make(inner: Inner) -> Self {
        Self(inner, 1)
    }",
            "pub fn make(inner: Other) -> Self {
        Self(inner, 1)
    }",
        )
        .replace(
            "pub fn make_pair() -> (Inner, u8) {
    (Inner, 1)
}",
            "pub fn make_pair() -> (Other, u8) {
    (Other, 1)
}",
        );
    assert_ne!(updated_types, types_rs);
    fs::write(fixture.repo.join("src/types.rs"), &updated_types).unwrap();
    commit_tree(&fixture.repo, "change Wrap and make_pair to Other");
    fixture.ingest();
    let rev2 = fixture.at_head();
    for (fn_name, needle) in [
        ("tuple_struct_constructor_field", "w.0.run()"),
        ("tuple_literal_field_access", "t.0.run()"),
    ] {
        let def2 = code
            .definition(&call_sel(fn_name, needle, "run"), &rev2)
            .unwrap();
        assert_eq!(
            bound(&def2),
            other_run,
            "after cross-file edit, {fn_name} ({needle}) should rebind to Other::run, got {:?}",
            def2.answers
        );
    }
}

#[test]
fn code_navigate_assoc_types_self_assoc_and_type_shadowing() {
    let types_rs = r#"pub trait Do {
    fn run(&self);
}

#[derive(Copy, Clone)]
pub struct Inner;
impl Do for Inner {
    fn run(&self) {}
}
impl Inner {
    pub fn make() -> Inner {
        Inner
    }
}

pub struct Other;
impl Other {
    pub fn run(&self) {}
    pub fn pick(&self) -> u8 {
        2
    }
}

pub struct T;
impl T {
    pub fn pick(&self) -> u8 {
        1
    }
}

pub struct Boxed {
    pub v: u8,
}
impl Boxed {
    pub fn run(&self) {}
}

pub trait Take {
    fn unwrap(self) -> Other;
}
impl Take for &Option<Inner> {
    fn unwrap(self) -> Other {
        Other
    }
}

pub trait Layout {
    type Out;
    fn make(&self) -> Self::Out;
}

pub mod alt {
    pub trait Layout {
        type Out;
    }
    pub type Out = crate::types::Other;
}

pub trait Family<K> {
    type Out;
}

pub struct Left;
pub struct Right;
pub trait Lookup<K> {
    type Out;
}

pub trait View {
    type Out<X>;
}

pub trait ConstView<const N: usize> {
    type Out;
}

pub trait WrapTrait {
    type Out;
}

pub trait SubLayout: Layout<Out = Inner> {
    fn default_go(&self, x: Self::Out, y: <Self as Layout>::Out) {
        x.run();
        y.run();
    }
}

pub type TargetAlias = Inner;

pub struct Holder;
impl Layout for Holder {
    type Out = Inner;
    fn make(&self) -> Self::Out {
        Inner
    }
}

pub struct OtherHolder;
impl Layout for OtherHolder {
    type Out = Other;
    fn make(&self) -> Self::Out {
        Other
    }
}

pub trait PairLayout {
    type Out;
    type Pair;
    fn take_pair(&self, p: Self::Pair);
}
impl PairLayout for Holder {
    type Out = Inner;
    type Pair = (Self::Out, u8);
    fn take_pair(&self, p: Self::Pair) {
        p.0.run();
    }
}

pub struct BothHolder;
impl Layout for BothHolder {
    type Out = Inner;
    fn make(&self) -> Self::Out {
        Inner
    }
}
impl alt::Layout for BothHolder {
    type Out = Other;
}
impl BothHolder {
    pub fn inherent_no_bleed(&self, x: <Self as Layout>::Out) {
        x.run();
    }
}

pub struct GatHolder;
impl View for GatHolder {
    type Out<X> = (X, u8);
}

pub struct AssocBox<T: Layout<Out = Inner>> {
    pub item: T::Out,
}

pub struct GenWrap<T>(pub T);
impl<T: Layout<Out = Inner>> GenWrap<T> {
    pub fn get(&self, x: T::Out) -> T::Out {
        x
    }
}

pub async fn make_assoc_async<T: Layout<Out = Result<Inner, ()>>>(x: T::Out) -> T::Out {
    x
}

pub fn make_assoc_fn<T: Layout<Out = Inner>>(x: T::Out) -> T::Out {
    x
}
"#;

    let caller_rs = r#"use crate::types::{
    alt, AssocBox, BothHolder, Boxed, ConstView, Do, Family, GatHolder, GenWrap, Holder, Inner,
    Layout, Layout as MyLayout, Left, Lookup, Other, PairLayout, Right, Take, TargetAlias, View,
    WrapTrait, T,
};

// --- NEGATIVE CONTROLS (all must abstain; never falsely bind to Inner::run / T::pick / Boxed::run) ---

// 1. Pisib 687012cc: qualified alt::Layout<Out = Inner> must NOT leak into <T as Layout>::Out.
pub fn neg_pisib_qualified_bound_no_leak<T: Layout + alt::Layout<Out = Inner>>(
    x: <T as Layout>::Out,
) where
    <T as Layout>::Out: Do,
{
    x.run();
}

// 2. Pisib 402c4bce: parameterized trait single equality must NOT leak to different arg.
pub fn neg_parameterized_trait_single_eq<T: Family<u8, Out = Inner> + Family<u16>>(
    x: <T as Family<u16>>::Out,
) where
    <T as Family<u16>>::Out: Do,
{
    x.run();
}

// 3. Astra fe6f3d20: parameterized trait two instantiations must NOT leak Left into Right.
pub fn neg_parameterized_trait_two_inst<T: Lookup<Left, Out = Inner> + Lookup<Right, Out = Other>>(
    x: <T as Lookup<Right>>::Out,
) {
    x.run();
}

// 4. Pisib 402c4bce: GAT single equality must NOT leak Out<u8> into Out<u16>.
pub fn neg_gat_single_eq<T: View<Out<u8> = Inner>>(x: T::Out<u16>)
where
    T::Out<u16>: Do,
{
    x.run();
}

// 5. Astra fe6f3d20: GAT in trait impl must abstain.
pub trait GatOwn {
    type Out<X>;
    fn check_gat(&self, a: Self::Out<Inner>, b: Self::Out<Other>);
}
impl GatOwn for GatHolder {
    type Out<X> = (X, u8);
    fn check_gat(&self, _a: Self::Out<Inner>, b: Self::Out<Other>) {
        b.0.run();
    }
}

// 6. Const-parameterized trait must NOT leak N=1 into N=2.
pub fn neg_const_trait_bound<T: ConstView<1, Out = Inner> + ConstView<2, Out = Other>>(
    x: <T as ConstView<2>>::Out,
) {
    x.run();
}

// 7. Wrong qualified trait on Self inside trait impl (Pisib 402c4bce).
pub trait AltCheck: Layout {
    type Out;
    fn wrong_qself(&self, x: <Self as Layout>::Out);
}
impl AltCheck for BothHolder {
    type Out = Other;
    fn wrong_qself(&self, x: <Self as Layout>::Out) {
        x.run();
    }
}

// 8. Generic type parameter shadowing same-named concrete struct `Inner`.
pub fn neg_generic_shadows_concrete_param<Inner: Do>(x: Inner) {
    x.run();
}

// 9. Generic type parameter shadowing associated call `Inner::make()`.
pub trait Make {
    fn make() -> Other;
}
pub fn neg_generic_shadows_assoc_call<Inner: Make>() {
    Inner::make().run();
}

// 10. Blanket impl generic parameter shadowing same-named concrete struct `Inner`.
pub trait Blanket {
    fn blanket_run(&self);
}
impl<Inner: Do> Blanket for Inner {
    fn blanket_run(&self) {
        self.run();
    }
}

// 11. Nested fn inside generic fn must NOT inherit outer generic assoc bound.
pub fn neg_nested_fn_no_outer_bound<T: Layout<Out = Inner>>(_outer: T::Out) {
    fn inner_fn<T: Layout>(x: T::Out)
    where
        T::Out: Do,
    {
        x.run();
    }
    let _ = inner_fn::<BothHolder>;
}

// 12. Block-local `use alt::Layout;` shadows outer `Layout`.
pub fn neg_block_use_shadows_trait<T: Layout<Out = Inner> + alt::Layout>(
    raw: <T as alt::Layout>::Out,
) where
    <T as alt::Layout>::Out: Do,
{
    use crate::types::alt::Layout;
    let x: <T as Layout>::Out = raw;
    x.run();
}

// 13. Block-local `struct Inner;` shadows outer `types::Inner` (unit struct).
pub fn neg_block_unit_struct_shadow() {
    struct Inner;
    impl Inner {
        fn run(&self) {}
    }
    let x = Inner;
    x.run();
}

// 14. Block-local `struct Boxed { v: u8 }` shadows outer `types::Boxed` (struct literal).
pub fn neg_block_struct_literal_shadow() {
    struct Boxed {
        v: u8,
    }
    impl Boxed {
        fn run(&self) {}
    }
    let b = Boxed { v: 1 };
    let _ = b.v;
    b.run();
}

// 15. Borrowed assoc Option `&Option<Inner>` must demote, never call Option::unwrap -> Inner::run.
pub fn neg_borrowed_assoc_option_unwrap<T: Layout<Out = Option<Inner>>>(x: &T::Out) {
    x.unwrap().run();
}

// 16. Borrowed assoc tuple destructure `&(Option<Inner>, u8)` must demote.
pub fn neg_borrowed_assoc_tuple_destructure<T: Layout<Out = (Option<Inner>, u8)>>(t: &T::Out) {
    let (a, _) = t;
    a.unwrap().run();
}

// 17. External std `Iterator` vs local `ext_alt::Iterator` mismatch.
pub mod ext_alt {
    pub trait Iterator {
        type Item;
    }
}
pub fn neg_std_vs_alt_iterator<T: ext_alt::Iterator + std::iter::Iterator<Item = Inner>>(
    x: <T as ext_alt::Iterator>::Item,
) where
    <T as ext_alt::Iterator>::Item: Do,
{
    x.run();
}

// 18. Astra 1e95a831 + ddbfa65c: nested fn sees enclosing block's later `type T = Other;` shadow.
pub fn neg_astra_nested_fn_later_type_shadow<T>(_: T) -> u8 {
    fn inner_shadowed(x: T) -> u8 {
        x.pick()
    }
    let y = inner_shadowed(Other);
    type T = Other;
    y
}
pub fn pos_astra_nested_fn_control() -> u8 {
    fn inner_control(x: T) -> u8 {
        x.pick()
    }
    inner_control(crate::types::T)
}

// 19. Pisib 7753b3f1: nested fn & body see later `use` renames while `crate::types::Layout` stays outer.
pub fn pisib_7753_later_use_renames<T: Layout<Out = Inner> + alt::Layout<Out = Other>>() {
    fn inner_7753<T: Layout<Out = Inner>>(x: T::Out) {
        x.run();
    }
    inner_7753::<T>(Other);
    let y: <T as Layout>::Out = Other;
    y.run();
    let z: <T as crate::types::Layout>::Out = crate::types::Inner;
    z.run();
    use crate::types::alt::Layout;
    use crate::types::Other as Inner;
}

// 20. Pisib 4e2eedc7: block-local `use crate::types::alt as T;` shadows generic base `T` inside inner block only.
pub fn pisib_4e2e_block_mod_shadows_generic<T: Layout<Out = Inner>>(a: T::Out) {
    a.run();
    {
        let b: T::Out = crate::types::Other;
        b.run();
        use crate::types::alt as T;
    }
    let c: T::Out = Inner;
    c.run();
}

// 21. Pisib 502771fe: block-local `use crate::types::OtherHolder as T;` shadows qualified `<T as Layout>::Out` inside inner block only.
pub fn pisib_5027_block_struct_shadows_qself<T: Layout<Out = Inner>>(a: T::Out) {
    a.run();
    {
        let b: <T as Layout>::Out = crate::types::Other;
        b.run();
        use crate::types::OtherHolder as T;
    }
    let c: T::Out = Inner;
    c.run();
}

// --- POSITIVE CONTROLS ---

// 1. Pisib 687012cc positive control.
pub fn pos_pisib_qualified_with_alt<T: Layout<Out = Inner> + alt::Layout>(
    x: <T as Layout>::Out,
) where
    <T as alt::Layout>::Out: Do,
{
    x.run();
}

// 2. Conflicting bounds with distinct canonical traits: qualified `<T as alt::Layout>::Out` -> Other::run.
pub fn pos_conflicting_qualified_other<T: Layout<Out = Inner> + alt::Layout<Out = Other>>(
    x: <T as alt::Layout>::Out,
) {
    x.run();
}

// 3. Inline unqualified `T::Out`.
pub fn pos_inline_unqualified<T: Layout<Out = Inner>>(x: T::Out) {
    x.run();
}

// 4. `where` clause unqualified `T::Out`.
pub fn pos_where_unqualified<T>(x: T::Out)
where
    T: Layout<Out = Inner>,
{
    x.run();
}

// 5. Renamed `use` trait alias matching canonical in-revision trait.
pub fn pos_renamed_trait_alias<T: MyLayout<Out = Inner>>(
    x: <T as crate::types::Layout>::Out,
) {
    x.run();
}

// 6. External std `Iterator<Item = Inner>` (unqualified and qualified).
pub fn pos_std_iterator_unqual<T: Iterator<Item = Inner>>(x: T::Item) {
    x.run();
}
pub fn pos_std_iterator_qual<T: Iterator<Item = Inner>>(x: <T as Iterator>::Item) {
    x.run();
}

// 7. Trait-impl `Self::Out` method return type consumed cross-file.
pub fn pos_trait_impl_self_out_ret(h: &Holder) {
    h.make().run();
}

// 8. Trait-impl `<Self as OwnLayout>::Out` matching enclosing trait impl.
pub trait OwnLayout {
    type Out;
    fn use_qself(&self, x: <Self as OwnLayout>::Out);
}
impl OwnLayout for Holder {
    type Out = Inner;
    fn use_qself(&self, x: <Self as OwnLayout>::Out) {
        x.run();
    }
}

// 9. Blanket trait impl resolving `Self::Out = T::Out`.
pub trait BlanketUse {
    type Out;
    fn go(&self, x: Self::Out);
}
impl<T: Layout<Out = Inner>> BlanketUse for T {
    type Out = T::Out;
    fn go(&self, x: Self::Out) {
        x.run();
    }
}

// 10. Assoc tuple composition (`let (a, _) = x`).
pub fn pos_assoc_tuple<T: Layout<Out = (Inner, u8)>>(x: <T as Layout>::Out) {
    let (a, _) = x;
    a.run();
}

// 11. Assoc `Vec<Option<Inner>>` composition.
pub fn pos_assoc_vec_option<T: Layout<Out = Vec<Option<Inner>>>>(x: T::Out) {
    for item in x {
        item.unwrap().run();
    }
}

// 12. Async fn returning assoc `Result<Inner, ()>`.
pub async fn pos_assoc_async_result<T: Layout<Out = Result<Inner, ()>>>(x: T::Out) {
    crate::types::make_assoc_async::<T>(x).await.unwrap().run();
}

// 13. Borrowed assoc `Option<Inner>` safe `if let Some(i)`.
pub fn pos_borrowed_assoc_option_match<T: Layout<Out = Option<Inner>>>(x: &T::Out) {
    if let Some(i) = x {
        i.run();
    }
}

// 14. Struct field typed by assoc bound.
pub fn pos_struct_field_assoc<T: Layout<Out = Inner>>(b: AssocBox<T>) {
    b.item.run();
}

// 15. Chained bounds across two generic params (`U::Out` inside `T: WrapTrait<Out = Option<U::Out>>`).
pub fn pos_chained_bounds<U: Layout<Out = Inner>, T: WrapTrait<Out = Option<U::Out>>>(
    x: T::Out,
) {
    x.unwrap().run();
}

// 16. Inherent `impl<T: Layout<Out = Inner>> GenWrap<T>` method return type.
pub fn pos_inherent_impl_assoc_ret<T: Layout<Out = Inner>>(w: GenWrap<T>, x: T::Out) {
    w.get(x).run();
}

// 17. Cross-file type alias `TargetAlias` inside assoc bound + free-fn assoc return type.
pub fn pos_alias_assoc_bound<T: Layout<Out = TargetAlias>>(x: T::Out) {
    x.run();
}
pub fn pos_make_assoc_fn_call<T: Layout<Out = Inner>>(x: T::Out) {
    crate::types::make_assoc_fn::<T>(x).run();
}

// 18. Associated constructor call through `T::Out::make()`.
pub fn pos_assoc_ctor_call<T: Layout<Out = Inner>>() {
    T::Out::make().run();
}

pub fn use_unused_imports(h: &Holder, p: (Inner, u8), b: &Boxed) {
    h.take_pair(p);
    b.run();
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", "pub mod types;\npub mod caller;\n".to_owned()),
        ("src/types.rs", types_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();

    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel_in =
        |file: &str, src: &str, fn_name: &str, needle: &str, method: &str| -> Selection {
            let lines: Vec<&str> = src.lines().collect();
            let fn_pat = format!("fn {fn_name}");
            let start = lines
                .iter()
                .position(|l| l.contains(&fn_pat))
                .unwrap_or_else(|| panic!("missing {fn_pat} in {file}"));
            for (offset, line) in lines[start..].iter().enumerate() {
                if let Some(pos) = line.find(needle) {
                    let method_off = needle
                        .rfind(&format!(".{method}("))
                        .map(|p| p + 1)
                        .unwrap_or_else(|| panic!("missing .{method}( in {needle}"));
                    let line_no = start + offset + 1;
                    let col = pos + method_off + 1;
                    return select(&format!("{file}:{line_no}:{col}"));
                }
            }
            panic!("missing {needle} in {fn_name} ({file})");
        };
    let call_sel = |fn_name: &str, needle: &str, method: &str| -> Selection {
        call_sel_in("src/caller.rs", caller_rs, fn_name, needle, method)
    };
    let find_site = |marker: &str, method: &str| -> String {
        let lines: Vec<&str> = types_rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(marker))
            .unwrap_or_else(|| panic!("missing marker {marker}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if line.contains("fn ") && line.contains(method) {
                let line_no = start + offset + 1;
                let col = line.find(method).unwrap() + 1;
                return format!(
                    "src/types.rs:{line_no}:{col}-{line_no}:{}",
                    col + method.len()
                );
            }
        }
        panic!("missing {method} after {marker}");
    };
    let inner_run = find_site("impl Do for Inner", "run");
    let other_run = find_site("impl Other", "run");
    let t_pick = find_site("impl T", "pick");

    // All 22 `run` negative controls (plus 1 `pick` negative control below, Astra 1e95a831/ddbfa65c) MUST stay unresolved ("method"):
    for (file, src, fn_name, needle) in [
        (
            "src/caller.rs",
            caller_rs,
            "neg_pisib_qualified_bound_no_leak",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_parameterized_trait_single_eq",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_parameterized_trait_two_inst",
            "x.run()",
        ),
        ("src/caller.rs", caller_rs, "neg_gat_single_eq", "x.run()"),
        ("src/caller.rs", caller_rs, "check_gat", "b.0.run()"),
        (
            "src/caller.rs",
            caller_rs,
            "neg_const_trait_bound",
            "x.run()",
        ),
        ("src/caller.rs", caller_rs, "wrong_qself", "x.run()"),
        ("src/types.rs", types_rs, "inherent_no_bleed", "x.run()"),
        (
            "src/caller.rs",
            caller_rs,
            "neg_generic_shadows_concrete_param",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_generic_shadows_assoc_call",
            "Inner::make().run()",
        ),
        ("src/caller.rs", caller_rs, "blanket_run", "self.run()"),
        ("src/caller.rs", caller_rs, "inner_fn", "x.run()"),
        (
            "src/caller.rs",
            caller_rs,
            "neg_block_use_shadows_trait",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_block_unit_struct_shadow",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_block_struct_literal_shadow",
            "b.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_borrowed_assoc_option_unwrap",
            "x.unwrap().run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_borrowed_assoc_tuple_destructure",
            "a.unwrap().run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "neg_std_vs_alt_iterator",
            "x.run()",
        ),
        ("src/caller.rs", caller_rs, "inner_7753", "x.run()"),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_7753_later_use_renames",
            "y.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_4e2e_block_mod_shadows_generic",
            "b.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_5027_block_struct_shadows_qself",
            "b.run()",
        ),
    ] {
        let def = code
            .definition(&call_sel_in(file, src, fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // Positive controls targeting `Inner::run` (27 sites):
    for (file, src, fn_name, needle) in [
        ("src/types.rs", types_rs, "default_go", "x.run()"),
        ("src/types.rs", types_rs, "default_go", "y.run()"),
        ("src/types.rs", types_rs, "take_pair", "p.0.run()"),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_7753_later_use_renames",
            "z.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_4e2e_block_mod_shadows_generic",
            "a.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_4e2e_block_mod_shadows_generic",
            "c.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_5027_block_struct_shadows_qself",
            "a.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pisib_5027_block_struct_shadows_qself",
            "c.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_pisib_qualified_with_alt",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_inline_unqualified",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_where_unqualified",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_renamed_trait_alias",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_std_iterator_unqual",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_std_iterator_qual",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_trait_impl_self_out_ret",
            "h.make().run()",
        ),
        ("src/caller.rs", caller_rs, "use_qself", "x.run()"),
        ("src/caller.rs", caller_rs, "go", "x.run()"),
        ("src/caller.rs", caller_rs, "pos_assoc_tuple", "a.run()"),
        (
            "src/caller.rs",
            caller_rs,
            "pos_assoc_vec_option",
            "item.unwrap().run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_assoc_async_result",
            "await.unwrap().run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_borrowed_assoc_option_match",
            "i.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_struct_field_assoc",
            "b.item.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_chained_bounds",
            "x.unwrap().run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_inherent_impl_assoc_ret",
            "w.get(x).run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_alias_assoc_bound",
            "x.run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_make_assoc_fn_call",
            "make_assoc_fn::<T>(x).run()",
        ),
        (
            "src/caller.rs",
            caller_rs,
            "pos_assoc_ctor_call",
            "T::Out::make().run()",
        ),
    ] {
        let def = code
            .definition(&call_sel_in(file, src, fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_run,
            "{fn_name} ({needle}) should bind uniquely to Inner::run, got {:?}",
            def.answers
        );
    }

    // Positive controls targeting `Other::run` and `T::pick` (Astra 1e95a831 control):
    let def_other = code
        .definition(
            &call_sel("pos_conflicting_qualified_other", "x.run()", "run"),
            &rev,
        )
        .unwrap();
    assert_eq!(bound(&def_other), other_run);

    let def_shadowed_pick = code
        .definition(&call_sel("inner_shadowed", "x.pick()", "pick"), &rev)
        .unwrap();
    assert_eq!(
        unresolved(&def_shadowed_pick),
        "method",
        "inner_shadowed (x.pick()) must stay unresolved, got {:?}",
        def_shadowed_pick.answers
    );

    let def_t_pick = code
        .definition(&call_sel("inner_control", "x.pick()", "pick"), &rev)
        .unwrap();
    assert_eq!(bound(&def_t_pick), t_pick);

    // Cross-file incremental provenance check: changing `impl Layout for Holder { type Out = Inner; }`
    // and `pub type TargetAlias = Inner;` in `src/types.rs` to `Other` must invalidate untouched
    // `src/caller.rs` and rebind both `pos_trait_impl_self_out_ret` and `pos_alias_assoc_bound`
    // cleanly to `Other::run`.
    let updated_types = types_rs
        .replace("pub type TargetAlias = Inner;", "pub type TargetAlias = Other;")
        .replace(
            "impl Layout for Holder {\n    type Out = Inner;\n    fn make(&self) -> Self::Out {\n        Inner\n    }\n}",
            "impl Layout for Holder {\n    type Out = Other;\n    fn make(&self) -> Self::Out {\n        Other\n    }\n}",
        );
    assert_ne!(updated_types, types_rs);
    fs::write(fixture.repo.join("src/types.rs"), &updated_types).unwrap();
    commit_tree(&fixture.repo, "rebind Holder::Out and TargetAlias to Other");
    fixture.ingest();
    let rev2 = fixture.at_head();
    for (fn_name, needle) in [
        ("pos_trait_impl_self_out_ret", "h.make().run()"),
        ("pos_alias_assoc_bound", "x.run()"),
    ] {
        let def2 = code
            .definition(&call_sel(fn_name, needle, "run"), &rev2)
            .unwrap();
        assert_eq!(
            bound(&def2),
            other_run,
            "after cross-file edit, {fn_name} ({needle}) should rebind to Other::run, got {:?}",
            def2.answers
        );
    }
}

#[test]
fn code_navigate_struct_tuple_struct_slice_and_at_patterns() {
    let types_rs = r#"pub trait Do {
    fn run(&self);
}

#[derive(Copy, Clone)]
pub struct Inner;
impl Do for Inner {
    fn run(&self) {}
}

#[derive(Copy, Clone)]
pub struct Other;
impl Other {
    pub fn run(&self) {}
}

pub trait Take {
    fn unwrap(self) -> Other;
}
impl Take for &Option<Inner> {
    fn unwrap(self) -> Other {
        Other
    }
}

#[derive(Copy, Clone)]
pub struct Holder {
    pub item: Inner,
    pub opt: Option<Inner>,
}
impl Holder {
    pub fn ping(&self) {}
}

pub type HolderAlias = Holder;

pub struct GenHolder<T> {
    pub item: Inner,
    pub extra: T,
}

#[derive(Copy, Clone)]
pub struct Wrap(pub Inner, pub Option<Inner>, pub Other);

pub type WrapAlias = Wrap;

pub struct Some(pub Other);

pub enum FakeEnum {
    Holder { item: Other },
    Wrap(Other, Other, Other),
    Some(Other),
}

pub fn make_holder() -> Holder {
    Holder {
        item: Inner,
        opt: Some(Inner).0.into_inner_unused(),
    }
}
"#;
    // Note: keep types_rs 100% clean rustc 1.97.1 -D warnings (use Option::Some inside make_holder).
    let types_rs = types_rs.replace(
        "opt: Some(Inner).0.into_inner_unused(),",
        "opt: std::option::Option::Some(Inner),",
    );

    let caller_rs = r#"use crate::types::{
    Do, FakeEnum, GenHolder, Holder, HolderAlias, Inner, Other, Take, Wrap, WrapAlias,
};

// --- NEGATIVE CONTROLS (all must abstain; never falsely bind to Inner::run) ---

// 1. Astra 6f562b64 / borrowed match ergonomics: `let Holder { opt, .. } = h` on `&Holder` -> `&Option<Inner>` -> Take::unwrap -> Other.
pub fn neg_borrowed_struct_pat_option_unwrap(h: &Holder) {
    let Holder { opt, .. } = h;
    opt.unwrap().run();
}

// 2. Astra 6f562b64: `let whole @ Holder { ref opt, .. } = h` on owned `Holder` -> `&Option<Inner>` -> Other.
pub fn neg_at_pat_ref_field_option_unwrap(h: Holder) {
    let whole @ Holder { ref opt, .. } = h;
    whole.ping();
    opt.unwrap().run();
}

// 3. Astra 6f562b64: `let whole @ Holder { opt, .. } = h` on `&Holder` -> `&Option<Inner>` -> Other.
pub fn neg_at_pat_borrowed_struct_option_unwrap(h: &Holder) {
    let whole @ Holder { opt, .. } = h;
    whole.ping();
    opt.unwrap().run();
}

// 4. Borrowed tuple-struct pattern `let Wrap(_, opt, _) = w` on `&Wrap` -> `&Option<Inner>` -> Other.
pub fn neg_borrowed_tuple_struct_pat_option_unwrap(w: &Wrap) {
    let Wrap(_, opt, _) = w;
    opt.unwrap().run();
}

// 5. Tuple-struct pattern post-rest `Wrap(.., last)` must leave `last` opaque (never bind index 0 = Inner!).
pub fn neg_tuple_struct_pat_post_rest(w: Wrap) {
    let Wrap(.., last) = w;
    last.run();
}

// 6. Slice pattern `rest @ ..` binds a subslice `[Inner]`, NOT an element `Inner`!
pub trait SliceRun {
    fn run(&self);
}
impl SliceRun for [Inner] {
    fn run(&self) {}
}
pub fn neg_slice_pat_rest_binding(arr: [Inner; 3]) {
    let [_first, rest @ ..] = arr;
    rest.run();
}

// 7. Borrowed slice pattern `&[Option<Inner>]` -> `&Option<Inner>` -> Take::unwrap -> Other.
pub fn neg_borrowed_slice_pat_option_unwrap(xs: &[Option<Inner>]) {
    if let [first, ..] = xs {
        first.unwrap().run();
    }
}

// 8. Enum struct variant with same short name `FakeEnum::Holder` must NOT inherit `struct Holder` fields!
pub fn neg_enum_struct_variant_no_bleed(e: FakeEnum) {
    if let FakeEnum::Holder { item } = e {
        item.run();
    }
}

// 9. Enum tuple variant `FakeEnum::Wrap` must NOT inherit `struct Wrap` fields!
pub fn neg_enum_tuple_variant_no_bleed(e: FakeEnum) {
    if let FakeEnum::Wrap(a, _, _) = e {
        a.run();
    }
}

// 10. Local shadowed `struct Some(Other)` / `FakeEnum::Some` must NOT be treated as `Option::Some`!
pub fn neg_local_enum_some_not_option(e: FakeEnum) {
    use FakeEnum::Some;
    if let Some(x) = e {
        x.run();
    }
}

// 11. Block-local `struct Holder { item: Other }` shadows outer `types::Holder` in pattern!
pub fn neg_block_shadow_struct_pat() {
    struct Holder {
        item: Other,
    }
    let h = Holder { item: Other };
    let Holder { item } = h;
    item.run();
}

// 12. Generic struct field `extra: T` stays opaque in struct pattern while `item: Inner` resolves.
pub fn neg_generic_struct_pat_opaque_field<T: Do>(g: GenHolder<T>) {
    let GenHolder { item: _, extra } = g;
    extra.run();
}

// 13. Erasing annotation on `@`-subpattern must NOT forward concrete scrutinee into subpattern.
pub fn neg_erasing_ty_blocks_at_subpattern(a: &Inner) {
    let (x,): (&dyn Do,) = (a,);
    let _w @ y = x;
    y.run();
}


// 14. Pisib 2e48bc8a: type alias `Slot = Real` lives only in type namespace, NOT value namespace `Slot(x)`.
pub mod pisib_slot_ns {
    use crate::types::{Do, Inner, Other};
    pub struct Real(pub Inner);
    pub type Slot = Real;
    pub enum E {
        Slot(Other),
    }
    use E::*;
    pub fn neg_pisib_slot_param(Slot(x): E) {
        x.run();
    }
    pub fn neg_pisib_slot_let(e: E) {
        let Slot(x) = e;
        x.run();
    }
    pub fn pos_pisib_slot_braced(r: Real) {
        let Slot { 0: x } = r;
        x.run();
    }
}

// 15. Pisib 934ab08b: type alias `type Some = Real` does NOT shadow prelude `Option::Some(x)`!
pub mod pisib_some_alias {
    use crate::types::{Do, Inner, Other};
    pub struct Real(pub Inner);
    pub type Some = Real;
    pub fn pos_pisib_some_prelude_unwrap(v: Option<Other>) {
        if let Some(x) = v {
            x.run();
        }
    }
    pub fn pos_pisib_some_braced_alias(v: Real) {
        let Some { 0: x } = v;
        x.run();
    }
}

// --- POSITIVE CONTROLS ---

// 1. Struct pattern destructuring on owned & borrowed `Holder` (concrete `item: Inner`).
pub fn pos_struct_pat_owned(h: Holder) {
    let Holder { item, .. } = h;
    item.run();
}
pub fn pos_struct_pat_borrowed(h: &Holder) {
    let Holder { item, .. } = h;
    item.run();
}

// 2. Struct pattern with field rename (`item: renamed`) and nested `Option::Some(i)` match.
pub fn pos_struct_pat_rename_and_nested_some(h: &Holder) {
    if let Holder {
        item: renamed,
        opt: Some(i),
    } = h
    {
        renamed.run();
        i.run();
    }
}

// 3. Struct pattern on type alias `HolderAlias` and in `for` / `if let Some(...)` nesting.
pub fn pos_struct_pat_alias_and_nested_for(xs: Vec<Option<Holder>>) {
    for entry in xs {
        if let Some(HolderAlias { item, .. }) = entry {
            item.run();
        }
    }
}

// 4. Function parameter struct pattern `fn f(Holder { item, .. }: Holder)` and braced tuple-struct `Wrap { 0: a, .. }`.
pub fn pos_fn_param_struct_pat(Holder { item, .. }: Holder, Wrap { 0: a, .. }: Wrap) {
    item.run();
    a.run();
}

// 5. Tuple-struct pattern `Wrap(a, _, _)` and alias `WrapAlias(a, ..)` (before `..`).
pub fn pos_tuple_struct_pat_and_alias(w: &Wrap, wa: WrapAlias) {
    let Wrap(a, Some(b), _) = w else {
        return;
    };
    let WrapAlias { 0: c, .. } = wa;
    a.run();
    b.run();
    c.run();
}

// 6. In-revision `struct Some(pub Other)` in `Pat::TupleStruct` resolves as tuple struct -> `Other::run`!
pub fn pos_in_revision_struct_some(s: crate::types::Some) {
    let crate::types::Some(o) = s;
    o.run();
}

// 7. Slice & array pattern destructuring (leading and trailing elements around `..`, plus nested `Some(i)`).
pub fn pos_slice_pat_elements(arr: [Inner; 3], xs: &[Option<Inner>]) {
    let [first, .., last] = arr;
    first.run();
    last.run();
    if let [Some(i), ..] = xs {
        i.run();
    }
}

// 8. `@`-subpattern forwarding: `whole @ Holder { item, .. }` (both `whole.ping()` and `item.run()`),
//    plus Astra 6f562b64 un-demoted `ref whole @ (opt, _)` on owned tuple -> `opt.unwrap().run()` -> `Inner::run`!
pub fn pos_at_pat_struct_and_ref_tuple(h: Holder, opt: Option<Inner>) {
    let whole @ Holder { item, .. } = h;
    whole.ping();
    item.run();
    let ref whole_tup @ (inner_opt, _) = (opt, 0u8);
    let _ = whole_tup;
    inner_opt.unwrap().run();
}

// 9. Generic struct concrete field `item: Inner` in struct pattern.
pub fn pos_generic_struct_pat_concrete_field<T>(g: GenHolder<T>) {
    let GenHolder { item, .. } = g;
    item.run();
}

// 10. Opaque scrutinee typed solely by the struct pattern path (cross-file incremental provenance target).
pub fn pos_opaque_scrutinee_struct_pat() {
    let Holder { item, .. } = crate::types::make_holder();
    item.run();
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", "pub mod types;\npub mod caller;\n".to_owned()),
        ("src/types.rs", types_rs.clone()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();

    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel = |fn_name: &str, needle: &str, method: &str| -> Selection {
        let lines: Vec<&str> = caller_rs.lines().collect();
        let fn_pat = format!("fn {fn_name}");
        let start = lines
            .iter()
            .position(|l| l.contains(&fn_pat))
            .unwrap_or_else(|| panic!("missing {fn_pat}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if let Some(pos) = line.find(needle) {
                let method_off = needle
                    .rfind(&format!(".{method}("))
                    .map(|p| p + 1)
                    .unwrap_or_else(|| panic!("missing .{method}( in {needle}"));
                let line_no = start + offset + 1;
                let col = pos + method_off + 1;
                return select(&format!("src/caller.rs:{line_no}:{col}"));
            }
        }
        panic!("missing {needle} in {fn_name}");
    };
    let find_site = |marker: &str, method: &str| -> String {
        let lines: Vec<&str> = types_rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(marker))
            .unwrap_or_else(|| panic!("missing marker {marker}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if line.contains("fn ") && line.contains(method) {
                let line_no = start + offset + 1;
                let col = line.find(method).unwrap() + 1;
                return format!(
                    "src/types.rs:{line_no}:{col}-{line_no}:{}",
                    col + method.len()
                );
            }
        }
        panic!("missing {method} after {marker}");
    };
    let inner_run = find_site("impl Do for Inner", "run");
    let other_run = find_site("impl Other", "run");
    let holder_ping = find_site("impl Holder", "ping");

    // All 15 negative controls MUST stay unresolved ("method"):
    for (fn_name, needle) in [
        (
            "neg_borrowed_struct_pat_option_unwrap",
            "opt.unwrap().run()",
        ),
        ("neg_at_pat_ref_field_option_unwrap", "opt.unwrap().run()"),
        (
            "neg_at_pat_borrowed_struct_option_unwrap",
            "opt.unwrap().run()",
        ),
        (
            "neg_borrowed_tuple_struct_pat_option_unwrap",
            "opt.unwrap().run()",
        ),
        ("neg_tuple_struct_pat_post_rest", "last.run()"),
        ("neg_slice_pat_rest_binding", "rest.run()"),
        (
            "neg_borrowed_slice_pat_option_unwrap",
            "first.unwrap().run()",
        ),
        ("neg_enum_struct_variant_no_bleed", "item.run()"),
        ("neg_enum_tuple_variant_no_bleed", "a.run()"),
        ("neg_local_enum_some_not_option", "x.run()"),
        ("neg_block_shadow_struct_pat", "item.run()"),
        ("neg_generic_struct_pat_opaque_field", "extra.run()"),
        ("neg_erasing_ty_blocks_at_subpattern", "y.run()"),
        ("neg_pisib_slot_param", "x.run()"),
        ("neg_pisib_slot_let", "x.run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // All 19 positive `Inner::run` sites:
    for (fn_name, needle) in [
        ("pos_struct_pat_owned", "item.run()"),
        ("pos_struct_pat_borrowed", "item.run()"),
        ("pos_struct_pat_rename_and_nested_some", "renamed.run()"),
        ("pos_struct_pat_rename_and_nested_some", "i.run()"),
        ("pos_struct_pat_alias_and_nested_for", "item.run()"),
        ("pos_fn_param_struct_pat", "item.run()"),
        ("pos_fn_param_struct_pat", "a.run()"),
        ("pos_tuple_struct_pat_and_alias", "a.run()"),
        ("pos_tuple_struct_pat_and_alias", "b.run()"),
        ("pos_tuple_struct_pat_and_alias", "c.run()"),
        ("pos_slice_pat_elements", "first.run()"),
        ("pos_slice_pat_elements", "last.run()"),
        ("pos_slice_pat_elements", "i.run()"),
        ("pos_at_pat_struct_and_ref_tuple", "item.run()"),
        (
            "pos_at_pat_struct_and_ref_tuple",
            "inner_opt.unwrap().run()",
        ),
        ("pos_generic_struct_pat_concrete_field", "item.run()"),
        ("pos_opaque_scrutinee_struct_pat", "item.run()"),
        ("pos_pisib_slot_braced", "x.run()"),
        ("pos_pisib_some_braced_alias", "x.run()"),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_run,
            "{fn_name} ({needle}) should bind uniquely to Inner::run, got {:?}",
            def.answers
        );
    }

    // Positive controls for `Other::run` (in-revision `struct Some`) and `Holder::ping` (`whole @ Holder`):
    for (fn_name, needle) in [
        ("pos_in_revision_struct_some", "o.run()"),
        ("pos_pisib_some_prelude_unwrap", "x.run()"),
    ] {
        let def_other = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def_other),
            other_run,
            "{fn_name} ({needle}) should bind uniquely to Other::run, got {:?}",
            def_other.answers
        );
    }

    for fn_name in [
        "neg_at_pat_ref_field_option_unwrap",
        "neg_at_pat_borrowed_struct_option_unwrap",
        "pos_at_pat_struct_and_ref_tuple",
    ] {
        let def_ping = code
            .definition(&call_sel(fn_name, "whole.ping()", "ping"), &rev)
            .unwrap();
        assert_eq!(bound(&def_ping), holder_ping);
    }

    // Cross-file incremental provenance check: changing `Holder::item` and `Wrap.0` in
    // `src/types.rs` from `Inner` to `Other` must invalidate untouched `src/caller.rs`
    // and rebind `pos_struct_pat_owned`, `pos_tuple_struct_pat_and_alias`, and
    // `pos_opaque_scrutinee_struct_pat` cleanly to `Other::run`.
    let updated_types = types_rs
        .replace(
            "pub item: Inner,\n    pub opt: Option<Inner>,",
            "pub item: Other,\n    pub opt: Option<Inner>,",
        )
        .replace("item: Inner,\n        opt:", "item: Other,\n        opt:")
        .replace(
            "pub struct Wrap(pub Inner, pub Option<Inner>, pub Other);",
            "pub struct Wrap(pub Other, pub Option<Inner>, pub Other);",
        );
    assert_ne!(updated_types, types_rs);
    fs::write(fixture.repo.join("src/types.rs"), &updated_types).unwrap();
    commit_tree(&fixture.repo, "rebind Holder::item and Wrap.0 to Other");
    fixture.ingest();
    let rev2 = fixture.at_head();
    for (fn_name, needle) in [
        ("pos_struct_pat_owned", "item.run()"),
        ("pos_tuple_struct_pat_and_alias", "a.run()"),
        ("pos_opaque_scrutinee_struct_pat", "item.run()"),
    ] {
        let def2 = code
            .definition(&call_sel(fn_name, needle, "run"), &rev2)
            .unwrap();
        assert_eq!(
            bound(&def2),
            other_run,
            "after cross-file edit, {fn_name} ({needle}) should rebind to Other::run, got {:?}",
            def2.answers
        );
    }
}

#[test]
fn code_navigate_owned_option_result_combinators_and_closures() {
    let types_rs = r#"pub trait Do {
    fn run(&self) -> usize;
}

pub struct Inner;
impl Inner {
    pub fn to_mid(&self) -> Mid {
        Mid
    }
    pub fn try_mid(&self) -> Option<Mid> {
        Some(Mid)
    }
    pub fn try_res_mid(&self) -> Result<Mid, ()> {
        Ok(Mid)
    }
    pub fn check(&self) -> bool {
        true
    }
    pub fn try_self_ref(&self) -> Option<&Inner> {
        Some(self)
    }
    pub fn try_res_self_ref(&self) -> Result<&Inner, ()> {
        Ok(self)
    }
}
impl Do for Inner {
    fn run(&self) -> usize {
        11
    }
}

pub struct Mid;
impl Mid {
    pub fn run(&self) -> usize {
        2
    }
    pub fn to_final(&self) -> Final {
        Final
    }
    pub fn check(&self) -> bool {
        true
    }
}

pub struct Final;
impl Final {
    pub fn run(&self) -> usize {
        3
    }
}

pub struct Other;
impl Other {
    pub fn run(&self) -> usize {
        4
    }
}

pub struct PairBox {
    pub left: Inner,
    pub right: Mid,
}

pub struct Fake;
impl Fake {
    pub fn map<F>(&self, _f: F) -> Option<Other> {
        Some(Other)
    }
    pub fn and_then<F>(&self, _f: F) -> Option<Other> {
        Some(Other)
    }
    pub fn inspect<F>(&self, _f: F) -> Option<Other> {
        Some(Other)
    }
}

pub fn make_opt_inner() -> Option<Inner> {
    Some(Inner)
}

pub fn make_res_inner() -> Result<Inner, ()> {
    Ok(Inner)
}
"#
    .to_owned();
    let caller_rs = r#"use crate::types::{
    Do, Fake, Inner, Mid, Other, PairBox, make_opt_inner, make_res_inner,
};

pub fn pos_opt_map_chain_and_destructure(
    o: Option<Inner>,
    p: Option<PairBox>,
    t: Option<(Inner, Mid)>,
) -> usize {
    let a = o.map(|x| x.to_mid()).map(|m| m.to_final()).unwrap().run();
    let b = p
        .map(|PairBox { left, right }| {
            let _ = left.run();
            right
        })
        .unwrap()
        .run();
    let c = t
        .map(|(l, r)| {
            let _ = l.run();
            r
        })
        .unwrap()
        .run();
    a + b + c
}

pub fn pos_opt_res_full_pipeline(o: Option<Inner>, r: Result<Inner, ()>) -> usize {
    let a = o
        .filter(|x| x.check())
        .inspect(|x| {
            let _ = x.run();
        })
        .ok_or(())
        .map_err(|_| 0u8)
        .ok()
        .or_else(|| Some(Inner))
        .unwrap_or(Inner)
        .run();
    let b = r
        .inspect(|x| {
            let _ = x.run();
        })
        .map_err(|_| 0u8)
        .map(|x| x.to_mid())
        .ok()
        .unwrap_or_else(|| Mid)
        .run();
    let c = make_opt_inner().and_then(|x| x.try_mid()).unwrap().run();
    let d = make_res_inner().and_then(|x| x.try_res_mid()).unwrap().run();
    let mut e = 0;
    if let Some(m) = make_opt_inner().map(|x| x.to_mid()) {
        e = m.run();
    }
    a + b + c + d + e
}

pub fn pos_explicit_closure_ret_and_param(o: Option<Inner>) -> usize {
    let a = o.map(|_x| -> Mid { Mid }).unwrap().run();
    let b = make_opt_inner().map(|x: Inner| x).unwrap().run();
    a + b
}

// Positive control paired with Astra 46711e14 / Pisib 12c23fd1 turbofish erasure:
pub fn pos_ref_map_and_then_no_turbofish(o: Option<&Inner>, r: Result<&Inner, ()>) -> usize {
    let a = o.map(|x| x).unwrap().run();
    let b = o.and_then(|x| x.try_self_ref()).unwrap().run();
    let c = r.map(|x| x).unwrap().run();
    let d = r.and_then(|x| x.try_res_self_ref()).unwrap().run();
    a + b + c + d
}

// Negative controls (Astra 46711e14 / Pisib 12c23fd1): method turbofish erases output to `&dyn Do`,
// while closure parameter `x` STILL resolves to `&Inner` inside the closure!
pub fn neg_method_turbofish_erasure(o: Option<&Inner>, r: Result<&Inner, ()>) -> usize {
    let a = o.map::<&dyn Do, _>(|x| { let _ = x.check(); x }).unwrap().run();
    let b = o.and_then::<&dyn Do, _>(|x| { let _ = x.check(); Some(x) }).unwrap().run();
    let c = r.map::<&dyn Do, _>(|x| { let _ = x.check(); x }).unwrap().run();
    let d = r.and_then::<&dyn Do, _>(|x| { let _ = x.check(); Ok(x) }).unwrap().run();
    let e = o.and_then::<&dyn Do, _>(|x| x.try_self_ref().map(|y| y as &dyn Do)).unwrap().run();
    a + b + c + d + e
}

// Negative controls: explicit `-> &dyn Do`, early `return`, unexpanded macro, `async ||`,
// `&Option` / `Result::filter` / `Option::map_err` trait shadowing, and `Fake::map`.
pub fn neg_closure_coercion_and_async(o: Option<&Inner>, flag: bool) -> usize {
    macro_rules! passthru {
        ($v:expr) => { $v };
    }
    let a = o.map(|x| -> &dyn Do { x }).unwrap().run();
    let b = o
        .map(|x| {
            if flag {
                return x as &dyn Do;
            }
            x
        })
        .unwrap()
        .run();
    let c = o.map(|x| passthru!(x as &dyn Do)).unwrap().run();
    let _f = o.map(async |x| {
        let _ = x.check();
        x
    });
    a + b + c
}

pub fn neg_borrowed_and_wrong_wrapper_shadowing(
    bo: &Option<Inner>,
    o: Option<Inner>,
    r: Result<Inner, ()>,
    nested: Option<Option<Inner>>,
    fake: Fake,
) -> usize {
    trait BorrowOptShadow {
        fn map<F>(self, f: F) -> Option<Other>;
    }
    impl BorrowOptShadow for &Option<Inner> {
        fn map<F>(self, _f: F) -> Option<Other> {
            Some(Other)
        }
    }
    trait ResultFilterShadow {
        fn filter<F>(self, f: F) -> Option<Other>;
    }
    impl ResultFilterShadow for Result<Inner, ()> {
        fn filter<F>(self, _f: F) -> Option<Other> {
            Some(Other)
        }
    }
    trait OptMapErrShadow {
        fn map_err<F>(self, f: F) -> Option<Other>;
    }
    impl OptMapErrShadow for Option<Inner> {
        fn map_err<F>(self, _f: F) -> Option<Other> {
            Some(Other)
        }
    }
    trait BorrowNestedShadow {
        fn unwrap(self) -> Other;
    }
    impl BorrowNestedShadow for &Option<Inner> {
        fn unwrap(self) -> Other {
            Other
        }
    }
    let a = bo.map(|_x: Inner| Inner).unwrap().run();
    let b = r.filter(|_x: &Inner| true).unwrap().run();
    let c = o.map_err(|_e: ()| ()).unwrap().run();
    let mut d = 0;
    let _ = nested.inspect(|inner_ref| {
        d = inner_ref.unwrap().run();
    });
    let e = fake.map(|_x: Inner| Inner).unwrap().run();
    a + b + c + d + e
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        ("src/lib.rs", "pub mod types;\npub mod caller;\n".to_owned()),
        ("src/types.rs", types_rs.clone()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();

    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel = |fn_name: &str, needle: &str, method: &str| -> Selection {
        let fn_pat = format!("fn {fn_name}");
        let fn_off = caller_rs
            .find(&fn_pat)
            .unwrap_or_else(|| panic!("missing {fn_pat}"));
        let rel = caller_rs[fn_off..]
            .find(needle)
            .unwrap_or_else(|| panic!("missing {needle} in {fn_name}"));
        let m_rel = needle
            .rfind(&format!(".{method}("))
            .map(|p| p + 1)
            .unwrap_or_else(|| panic!("missing .{method}( in {needle}"));
        let byte_idx = fn_off + rel + m_rel;
        let line_no = caller_rs[..byte_idx]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            + 1;
        let line_start = caller_rs[..byte_idx].rfind('\n').map_or(0, |i| i + 1);
        let col = byte_idx - line_start + 1;
        select(&format!("src/caller.rs:{line_no}:{col}"))
    };

    let find_site = |marker: &str, method: &str| -> String {
        let lines: Vec<&str> = types_rs.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(marker))
            .unwrap_or_else(|| panic!("missing marker {marker}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if line.contains("fn ") && line.contains(method) {
                let line_no = start + offset + 1;
                let col = line.find(method).unwrap() + 1;
                return format!(
                    "src/types.rs:{line_no}:{col}-{line_no}:{}",
                    col + method.len()
                );
            }
        }
        panic!("missing {method} after {marker}");
    };

    let inner_run = find_site("impl Do for Inner", "run");
    let inner_check = find_site("impl Inner", "check");
    let mid_run = find_site("impl Mid", "run");
    let final_run = find_site("impl Final", "run");
    let other_run = find_site("impl Other", "run");

    // 1. Positive checks -> Inner::run
    for (fn_name, needle) in [
        ("pos_opt_map_chain_and_destructure", "left.run()"),
        ("pos_opt_map_chain_and_destructure", "l.run()"),
        ("pos_opt_res_full_pipeline", "let _ = x.run();"),
        (
            "pos_opt_res_full_pipeline",
            ".unwrap_or(Inner)\n        .run()",
        ),
        (
            "pos_explicit_closure_ret_and_param",
            "make_opt_inner().map(|x: Inner| x).unwrap().run()",
        ),
        (
            "pos_ref_map_and_then_no_turbofish",
            "o.map(|x| x).unwrap().run()",
        ),
        (
            "pos_ref_map_and_then_no_turbofish",
            "o.and_then(|x| x.try_self_ref()).unwrap().run()",
        ),
        (
            "pos_ref_map_and_then_no_turbofish",
            "r.map(|x| x).unwrap().run()",
        ),
        (
            "pos_ref_map_and_then_no_turbofish",
            "r.and_then(|x| x.try_res_self_ref()).unwrap().run()",
        ),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_run,
            "{fn_name} ({needle}) -> Inner::run, got {:?}",
            def.answers
        );
    }

    // 2. Positive checks -> Mid::run and Final::run
    for (fn_name, needle, exp) in [
        (
            "pos_opt_map_chain_and_destructure",
            "o.map(|x| x.to_mid()).map(|m| m.to_final()).unwrap().run()",
            final_run.as_str(),
        ),
        (
            "pos_opt_map_chain_and_destructure",
            "right\n        })\n        .unwrap()\n        .run()",
            mid_run.as_str(),
        ),
        (
            "pos_opt_map_chain_and_destructure",
            "r\n        })\n        .unwrap()\n        .run()",
            mid_run.as_str(),
        ),
        (
            "pos_opt_res_full_pipeline",
            ".unwrap_or_else(|| Mid)\n        .run()",
            mid_run.as_str(),
        ),
        (
            "pos_opt_res_full_pipeline",
            "make_opt_inner().and_then(|x| x.try_mid()).unwrap().run()",
            mid_run.as_str(),
        ),
        (
            "pos_opt_res_full_pipeline",
            "make_res_inner().and_then(|x| x.try_res_mid()).unwrap().run()",
            mid_run.as_str(),
        ),
        (
            "pos_opt_res_full_pipeline",
            "e = m.run();",
            mid_run.as_str(),
        ),
        (
            "pos_explicit_closure_ret_and_param",
            "o.map(|_x| -> Mid { Mid }).unwrap().run()",
            mid_run.as_str(),
        ),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            exp,
            "{fn_name} ({needle}) mismatch, got {:?}",
            def.answers
        );
    }

    // 3. Closure param STILL resolves to Inner::check inside filter, turbofish-erased map/and_then, and async ||!
    for (fn_name, needle) in [
        ("pos_opt_res_full_pipeline", "filter(|x| x.check())"),
        (
            "neg_method_turbofish_erasure",
            "o.map::<&dyn Do, _>(|x| { let _ = x.check();",
        ),
        (
            "neg_method_turbofish_erasure",
            "o.and_then::<&dyn Do, _>(|x| { let _ = x.check();",
        ),
        (
            "neg_method_turbofish_erasure",
            "r.map::<&dyn Do, _>(|x| { let _ = x.check();",
        ),
        (
            "neg_method_turbofish_erasure",
            "r.and_then::<&dyn Do, _>(|x| { let _ = x.check();",
        ),
        (
            "neg_closure_coercion_and_async",
            "async |x| {\n        let _ = x.check();",
        ),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "check"), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            inner_check,
            "{fn_name} ({needle}) -> Inner::check, got {:?}",
            def.answers
        );
    }

    // 4. Negative soundness controls: MUST stay unresolved ("method")!
    for (fn_name, needle) in [
        (
            "neg_method_turbofish_erasure",
            "o.map::<&dyn Do, _>(|x| { let _ = x.check(); x }).unwrap().run()",
        ),
        (
            "neg_method_turbofish_erasure",
            "o.and_then::<&dyn Do, _>(|x| { let _ = x.check(); Some(x) }).unwrap().run()",
        ),
        (
            "neg_method_turbofish_erasure",
            "r.map::<&dyn Do, _>(|x| { let _ = x.check(); x }).unwrap().run()",
        ),
        (
            "neg_method_turbofish_erasure",
            "r.and_then::<&dyn Do, _>(|x| { let _ = x.check(); Ok(x) }).unwrap().run()",
        ),
        (
            "neg_method_turbofish_erasure",
            "y as &dyn Do)).unwrap().run()",
        ),
        (
            "neg_closure_coercion_and_async",
            "o.map(|x| -> &dyn Do { x }).unwrap().run()",
        ),
        (
            "neg_closure_coercion_and_async",
            "x\n        })\n        .unwrap()\n        .run()",
        ),
        (
            "neg_closure_coercion_and_async",
            "passthru!(x as &dyn Do)).unwrap().run()",
        ),
        (
            "neg_borrowed_and_wrong_wrapper_shadowing",
            "bo.map(|_x: Inner| Inner).unwrap().run()",
        ),
        (
            "neg_borrowed_and_wrong_wrapper_shadowing",
            "r.filter(|_x: &Inner| true).unwrap().run()",
        ),
        (
            "neg_borrowed_and_wrong_wrapper_shadowing",
            "o.map_err(|_e: ()| ()).unwrap().run()",
        ),
        (
            "neg_borrowed_and_wrong_wrapper_shadowing",
            "d = inner_ref.unwrap().run();",
        ),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, "run"), &rev)
            .unwrap();
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // Fake::map resolves cleanly via R5+R6 to Other::run (never Inner::run):
    let def_fake = code
        .definition(
            &call_sel(
                "neg_borrowed_and_wrong_wrapper_shadowing",
                "fake.map(|_x: Inner| Inner).unwrap().run()",
                "run",
            ),
            &rev,
        )
        .unwrap();
    assert_eq!(bound(&def_fake), other_run);

    // 5. Cross-file incremental provenance check: change `Inner::to_mid` and `Inner::try_mid`
    // in `src/types.rs` from `Mid` to `Other`, leaving `src/caller.rs` untouched!
    let updated_types = types_rs
        .replace(
            "pub fn to_mid(&self) -> Mid {\n        Mid\n    }",
            "pub fn to_mid(&self) -> Other {\n        Other\n    }",
        )
        .replace(
            "pub fn try_mid(&self) -> Option<Mid> {\n        Some(Mid)\n    }",
            "pub fn try_mid(&self) -> Option<Other> {\n        Some(Other)\n    }",
        );
    assert_ne!(updated_types, types_rs);
    fs::write(fixture.repo.join("src/types.rs"), &updated_types).unwrap();
    commit_tree(
        &fixture.repo,
        "rebind Inner::to_mid and Inner::try_mid to Other",
    );
    fixture.ingest();
    let rev2 = fixture.at_head();
    for (fn_name, needle) in [
        (
            "pos_opt_res_full_pipeline",
            "make_opt_inner().and_then(|x| x.try_mid()).unwrap().run()",
        ),
        ("pos_opt_res_full_pipeline", "e = m.run();"),
    ] {
        let def2 = code
            .definition(&call_sel(fn_name, needle, "run"), &rev2)
            .unwrap();
        assert_eq!(
            bound(&def2),
            other_run,
            "after cross-file edit, {fn_name} ({needle}) should rebind to Other::run, got {:?}",
            def2.answers
        );
    }
}

#[test]
fn code_navigate_sound_index_range_and_map_resolution() {
    let idx_rs = r#"pub fn offset() -> usize {
    0
}
"#;
    let types_rs = r#"pub struct Item;
impl Item {
    pub fn len(&self) -> usize {
        7
    }
}

pub struct Other;
impl Other {
    pub fn len(&self) -> usize {
        9
    }
}

pub struct Width;
impl std::ops::Add<Width> for usize {
    type Output = std::ops::Range<usize>;
    fn add(self, _: Width) -> Self::Output {
        self..self + 1
    }
}

pub struct Key;
impl std::ops::Index<&Key> for std::collections::HashMap<usize, Item> {
    type Output = Other;
    fn index(&self, _: &Key) -> &Other {
        &Other
    }
}

pub struct Span;
impl Span {
    pub fn len(&self) -> std::ops::Range<usize> {
        0..1
    }
}

pub trait ArrLen {
    fn len(self) -> std::ops::Range<usize>;
}
impl ArrLen for &[Item; 2] {
    fn len(self) -> std::ops::Range<usize> {
        0..1
    }
}
"#;
    let caller_rs = r#"use std::collections::{BTreeMap, HashMap, VecDeque};
use std::ops::{Range, RangeFull};
use std::slice::SliceIndex;
use crate::idx;
use crate::types::{ArrLen, Item, Key, Span, Width};

pub fn pos_scalar_and_subslice(
    v: &[Item],
    vd: &VecDeque<Item>,
    arr: [Item; 2],
    i: usize,
    x: u32,
) -> usize {
    let a = v[0].len();
    let b = v[i].len();
    let c = v[i + 1].len();
    let d = v[x as usize].len();
    let mut j = i;
    if i > 0 {
        j = 0;
    }
    let e = v[j].len();
    let f = v[..][0].len();
    let mut g = 0;
    for elem in &v[0..1] {
        g += elem.len();
    }
    let r_then_scalar = {
        let k = 0..1;
        let _slice_len = v[k].len();
        let k = 0usize;
        v[k].len()
    };
    let h = vd[0].len();
    let k = arr[1].len();
    let m = v[idx::offset()].len();
    a + b + c + d + e + f + g + r_then_scalar + h + k + m
}

pub fn pos_map_std_keys_and_iter(
    m_usize: &HashMap<usize, Item>,
    m_range: &HashMap<Range<usize>, Item>,
    m_full: &HashMap<RangeFull, Item>,
    m_str: &BTreeMap<String, Item>,
) -> usize {
    let a = m_usize[&0].len();
    let b = m_range[&(0..1)].len();
    let c = m_full[&(..)].len();
    let d = m_str["k"].len();
    let mut e = 0;
    for (_k, item) in m_usize {
        e += item.len();
    }
    a + b + c + d + e
}

pub fn neg_ranges_custom_add_and_shadowing<I: SliceIndex<[Item], Output = [Item]>>(
    v: &[Item],
    arr: &[Item; 2],
    i: usize,
    r: Range<usize>,
    gen_idx: I,
    s: Span,
    m_usize: &HashMap<usize, Item>,
) -> usize {
    let a = v[0..1].len();
    let b = v[..].len();
    let c = v[r].len();
    let bound_r = 0..1;
    let d = v[bound_r].len();
    let e = v[Range { start: 0, end: 1 }].len();
    let f = v[i + Width].len();
    let g = v[s.len()].len();
    let h = v[gen_idx].len();
    let k = v[arr.len()].len();
    let m = m_usize[&Key].len();
    let n = {
        let late: usize = 0..1;
        let out = v[late].len();
        #[allow(non_camel_case_types)]
        type usize = Range<std::primitive::usize>;
        out
    };
    a + b + c + d + e + f + g + h + k + m + n
}

pub mod shadow_usize_use {
    use super::Item;
    use std::ops::Range as usize;
    pub fn hidden(
        v: &[Item],
        r: usize<core::primitive::usize>,
    ) -> core::primitive::usize {
        v[r].len()
    }
}

pub mod shadow_rangefull_use {
    use super::Item;
    pub use std::ops::RangeFull as usize;
    pub fn hidden_full(v: &[Item], r: usize) -> core::primitive::usize {
        v[r].len()
    }
}

pub mod shadow_rangefull_glob {
    use super::Item;
    use super::shadow_rangefull_use::*;
    pub fn hidden_glob(v: &[Item], r: usize) -> core::primitive::usize {
        v[r].len()
    }
}
"#;
    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        (
            "src/lib.rs",
            "pub mod idx;\npub mod types;\npub mod caller;\n".to_owned(),
        ),
        ("src/idx.rs", idx_rs.to_owned()),
        ("src/types.rs", types_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);

    // Verify the entire fixture compiles cleanly under rustc --edition=2024 -D warnings!
    let rustc_out = std::process::Command::new("rustc")
        .args([
            "--edition=2024",
            "--crate-type=lib",
            "--crate-name=idx_soundness_check",
            "-D",
            "warnings",
            "--emit=metadata",
            "-o",
        ])
        .arg(fixture.repo.join("idx_soundness_check.rmeta"))
        .arg(fixture.repo.join("src/lib.rs"))
        .output()
        .expect("invoke rustc");
    assert!(
        rustc_out.status.success(),
        "index soundness fixture must compile cleanly under rustc -D warnings:\n{}",
        String::from_utf8_lossy(&rustc_out.stderr)
    );
    let _ = fs::remove_file(fixture.repo.join("idx_soundness_check.rmeta"));

    fixture.ingest();
    let code = fixture.code();
    let rev = fixture.at_head();

    let item_len = bound(&code.definition(&select("src/types.rs:3:12"), &rev).unwrap());

    let call_sel = |fn_name: &str, needle: &str, occ: usize| -> Selection {
        let fn_pat = format!("fn {fn_name}");
        let fn_off = caller_rs
            .find(&fn_pat)
            .unwrap_or_else(|| panic!("missing {fn_pat}"));
        let sub = &caller_rs[fn_off..];
        let mut search_from = 0usize;
        let mut found_rel = None;
        for _ in 0..=occ {
            let p = sub[search_from..]
                .find(needle)
                .unwrap_or_else(|| panic!("missing {needle} (#{occ}) in {fn_name}"));
            found_rel = Some(search_from + p);
            search_from = search_from + p + needle.len();
        }
        let rel = found_rel.unwrap();
        let m_rel = needle
            .rfind(".len(")
            .map(|p| p + 1)
            .unwrap_or_else(|| panic!("missing .len( in {needle}"));
        let byte_idx = fn_off + rel + m_rel;
        let line_no = caller_rs[..byte_idx]
            .bytes()
            .filter(|&b| b == b'\n')
            .count()
            + 1;
        let line_start = caller_rs[..byte_idx].rfind('\n').map_or(0, |i| i + 1);
        let col = byte_idx - line_start + 1;
        select(&format!("src/caller.rs:{line_no}:{col}"))
    };

    for (fn_name, needle, occ) in [
        ("pos_scalar_and_subslice", "v[0].len()", 0),
        ("pos_scalar_and_subslice", "v[i].len()", 0),
        ("pos_scalar_and_subslice", "v[i + 1].len()", 0),
        ("pos_scalar_and_subslice", "v[x as usize].len()", 0),
        ("pos_scalar_and_subslice", "v[j].len()", 0),
        ("pos_scalar_and_subslice", "v[..][0].len()", 0),
        ("pos_scalar_and_subslice", "elem.len()", 0),
        ("pos_scalar_and_subslice", "v[k].len()", 1),
        ("pos_scalar_and_subslice", "vd[0].len()", 0),
        ("pos_scalar_and_subslice", "arr[1].len()", 0),
        ("pos_scalar_and_subslice", "v[idx::offset()].len()", 0),
        ("pos_map_std_keys_and_iter", "m_usize[&0].len()", 0),
        ("pos_map_std_keys_and_iter", "m_range[&(0..1)].len()", 0),
        ("pos_map_std_keys_and_iter", "m_full[&(..)].len()", 0),
        ("pos_map_std_keys_and_iter", "m_str[\"k\"].len()", 0),
        ("pos_map_std_keys_and_iter", "item.len()", 0),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, occ), &rev)
            .unwrap();
        assert_eq!(
            bound(&def),
            item_len,
            "{fn_name} ({needle}) must resolve to Item::len, got {:?}",
            def.answers
        );
    }

    for (fn_name, needle, occ) in [
        ("pos_scalar_and_subslice", "v[k].len()", 0),
        ("neg_ranges_custom_add_and_shadowing", "v[0..1].len()", 0),
        ("neg_ranges_custom_add_and_shadowing", "v[..].len()", 0),
        ("neg_ranges_custom_add_and_shadowing", "v[r].len()", 0),
        ("neg_ranges_custom_add_and_shadowing", "v[bound_r].len()", 0),
        (
            "neg_ranges_custom_add_and_shadowing",
            "v[Range { start: 0, end: 1 }].len()",
            0,
        ),
        (
            "neg_ranges_custom_add_and_shadowing",
            "v[i + Width].len()",
            0,
        ),
        ("neg_ranges_custom_add_and_shadowing", "v[s.len()].len()", 0),
        ("neg_ranges_custom_add_and_shadowing", "v[gen_idx].len()", 0),
        (
            "neg_ranges_custom_add_and_shadowing",
            "v[arr.len()].len()",
            0,
        ),
        (
            "neg_ranges_custom_add_and_shadowing",
            "m_usize[&Key].len()",
            0,
        ),
        ("neg_ranges_custom_add_and_shadowing", "v[late].len()", 0),
        ("hidden", "v[r].len()", 0),
        ("hidden_full", "v[r].len()", 0),
        ("hidden_glob", "v[r].len()", 0),
    ] {
        let def = code
            .definition(&call_sel(fn_name, needle, occ), &rev)
            .unwrap();
        assert!(
            matches!(
                def.answers.as_slice(),
                [a] if matches!(&a.bound, Bound::Unresolved(r) if r == "method")
            ),
            "{fn_name} ({needle}) must stay unresolved (never Item::len), got {:?}",
            def.answers
        );
    }

    // Cross-file incremental provenance check: change `idx::offset()` from `usize` to `Range<usize>`!
    let updated_idx = "pub fn offset() -> std::ops::Range<usize> {\n    0..1\n}\n";
    fs::write(fixture.repo.join("src/idx.rs"), updated_idx).unwrap();
    commit_tree(
        &fixture.repo,
        "change idx::offset() from usize to Range<usize>",
    );
    fixture.ingest();
    let rev2 = fixture.at_head();
    let def2 = code
        .definition(
            &call_sel("pos_scalar_and_subslice", "v[idx::offset()].len()", 0),
            &rev2,
        )
        .unwrap();
    assert_eq!(
        unresolved(&def2),
        "method",
        "after changing idx::offset() to Range<usize>, v[idx::offset()].len() must invalidate and abstain, got {:?}",
        def2.answers
    );
}


#[test]
fn code_navigate_sound_smart_pointers_deref_refcell_and_interception() {
    let reexport_rs = r#"use std::sync::Arc;
use crate::types::Inner;

pub use std::sync::Arc as SharedArc;

pub fn make_arc() -> Arc<Inner> {
    Arc::new(Inner)
}
"#;
    let types_rs = r#"use std::borrow::{Borrow, Cow};
use std::cell::{Ref, RefCell};
use std::ops::{Deref, Range};
use std::pin::Pin;
use std::sync::{Arc, MutexGuard};

pub trait Do {
    fn ping(&self) -> u8;
}

pub struct Out;
impl Out {
    pub fn tag(&self) -> u8 {
        42
    }
}

pub struct Inner;
impl Inner {
    pub fn clone(&self) -> Out {
        Out
    }
    pub fn as_ref(&self) -> Out {
        Out
    }
}
impl Do for Inner {
    fn ping(&self) -> u8 {
        1
    }
}

pub struct Alt;
impl Alt {
    pub fn ping(&self) -> u8 {
        99
    }
}

// Astra 30ceae60 / Pisib 1cf85ac7: Cow<'_, CowA>::into_owned() -> CowB, NOT CowA!
pub struct CowA;
pub struct CowB(pub CowA);
impl Borrow<CowA> for CowB {
    fn borrow(&self) -> &CowA {
        &self.0
    }
}
impl ToOwned for CowA {
    type Owned = CowB;
    fn to_owned(&self) -> CowB {
        CowB(CowA)
    }
}
impl CowA {
    pub fn ping(&self) -> u8 {
        1
    }
}
impl CowB {
    pub fn ping(&self) -> u8 {
        2
    }
}

pub struct CustomPtr(pub Alt);
impl CustomPtr {
    pub fn ping(&self) -> u8 {
        77
    }
}
impl Deref for CustomPtr {
    type Target = Alt;
    fn deref(&self) -> &Alt {
        &self.0
    }
}

pub trait HijackOwnedRefCell {
    fn borrow(self) -> Alt;
    fn borrow_mut(self) -> Alt;
}
impl HijackOwnedRefCell for RefCell<Inner> {
    fn borrow(self) -> Alt {
        Alt
    }
    fn borrow_mut(self) -> Alt {
        Alt
    }
}

pub trait HijackMutRefCell {
    fn borrow(self) -> Alt;
    fn borrow_mut(self) -> Alt;
}
impl HijackMutRefCell for &mut RefCell<Inner> {
    fn borrow(self) -> Alt {
        Alt
    }
    fn borrow_mut(self) -> Alt {
        Alt
    }
}

pub trait HijackImmutRefCell {
    fn borrow(self) -> Alt;
    fn borrow_mut(self) -> Alt;
}
impl HijackImmutRefCell for &RefCell<Inner> {
    fn borrow(self) -> Alt {
        Alt
    }
    fn borrow_mut(self) -> Alt {
        Alt
    }
}

pub trait HijackOwnedPin {
    fn as_ref(self) -> Alt;
}
impl HijackOwnedPin for Pin<Arc<Inner>> {
    fn as_ref(self) -> Alt {
        Alt
    }
}

pub trait HijackMutPin {
    fn as_ref(self) -> Alt;
}
impl HijackMutPin for &mut Pin<Arc<Inner>> {
    fn as_ref(self) -> Alt {
        Alt
    }
}

pub trait HijackImmutPin {
    fn as_ref(self) -> Alt;
}
impl HijackImmutPin for &Pin<Arc<Inner>> {
    fn as_ref(self) -> Alt {
        Alt
    }
}

pub trait HijackMutSliceUnchecked {
    unsafe fn get_unchecked(self, i: usize) -> Alt;
}
impl HijackMutSliceUnchecked for &mut [Inner] {
    unsafe fn get_unchecked(self, _i: usize) -> Alt {
        Alt
    }
}

pub trait HijackImmutSliceUnchecked {
    unsafe fn get_unchecked(self, i: usize) -> Alt;
}
impl HijackImmutSliceUnchecked for &[Inner] {
    unsafe fn get_unchecked(self, _i: usize) -> Alt {
        Alt
    }
}

pub trait BorrowedOptUnwrap {
    fn unwrap(self) -> Alt;
}
impl BorrowedOptUnwrap for &Option<Inner> {
    fn unwrap(self) -> Alt {
        Alt
    }
}

pub struct CellHolder {
    pub cell: RefCell<Inner>,
    pub inner: Inner,
}

impl CellHolder {
    pub fn field_borrow_hijacked(&self) -> u8 {
        self.cell.borrow().ping()
    }
    pub fn field_ref_borrow_safe(&self) -> u8 {
        (&self.cell).borrow().ping()
    }
    pub fn field_direct(&self) -> u8 {
        self.inner.ping()
    }
}

pub struct SelfWrap {
    pub inner: Inner,
}
impl SelfWrap {
    pub fn ping(&self) -> u8 {
        self.inner.ping()
    }
    pub fn clone(&self) -> Out {
        Out
    }
    pub fn via_arc_self(self: Arc<Self>) -> u8 {
        let _c = self.clone();
        self.ping()
    }
}

pub fn _keep_types(
    _: Ref<'_, Inner>,
    _: MutexGuard<'_, Inner>,
    _: Cow<'_, CowA>,
    _: Range<usize>,
) {
}
"#;

    let shadow_rs = r#"use crate::types::Alt;

pub struct Arc<T>(pub T);
impl<T> Arc<T> {
    pub fn new(v: T) -> Self {
        Self(v)
    }
    pub fn ping(&self) -> u8 {
        Alt.ping()
    }
}
"#;

    let caller_rs = r#"use std::borrow::Cow;
use std::cell::{Ref, RefCell};
use std::mem::ManuallyDrop;
use std::ops::Range;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::{Arc, MutexGuard};

use crate::reexport::{SharedArc, make_arc};
#[allow(unused_imports)]
use crate::types::{
    Alt, BorrowedOptUnwrap, CellHolder, CowA, CustomPtr, Do, HijackImmutPin, HijackImmutRefCell,
    HijackImmutSliceUnchecked, HijackMutPin, HijackMutRefCell, HijackMutSliceUnchecked,
    HijackOwnedPin, HijackOwnedRefCell, Inner, Out,
};

// --- Cow controls (Astra 30ceae60 / Pisib 1cf85ac7) ---
pub fn pos_cow_deref(x: Cow<'_, CowA>) -> u8 {
    let a = x.ping();
    let b = (*x).ping();
    a + b
}
pub fn neg_cow_into_owned(x: Cow<'_, CowA>) -> u8 {
    x.into_owned().ping()
}
pub fn neg_cow_to_mut(mut x: Cow<'_, CowA>) -> u8 {
    x.to_mut().ping()
}

// --- Borrowed non-Clone guard controls (Pisib 35e03863) ---
pub fn pos_ref_guard_direct_clone(x: Ref<'_, Inner>) -> u8 {
    x.clone().tag()
}
pub fn neg_ref_guard_borrowed_clone<'a>(x: &'a Ref<'_, Inner>) -> &'a Ref<'a, Inner> {
    x.clone()
}
pub fn pos_ref_guard_peeled_clone(x: &Ref<'_, Inner>) -> u8 {
    (*x).clone().tag()
}
pub fn pos_ref_guard_mut_clone(x: &mut Ref<'_, Inner>) -> u8 {
    x.clone().tag()
}
pub fn pos_mutex_guard_clone(x: MutexGuard<'_, Inner>) -> u8 {
    x.clone().tag()
}
pub fn neg_mutex_guard_borrowed_clone<'a>(
    x: &'a MutexGuard<'_, Inner>,
) -> &'a MutexGuard<'a, Inner> {
    x.clone()
}
pub fn neg_mutex_guard_arc_clone(x: MutexGuard<'_, Arc<Inner>>) -> Arc<Inner> {
    x.clone()
}

// --- RefCell & Pin hijack controls (Astra 30ceae60) ---
pub fn pos_immut_refcell_borrow(c: &RefCell<Inner>) -> u8 {
    let a = c.borrow().ping();
    let b = c.borrow_mut().ping();
    a + b
}
pub fn neg_mut_refcell_borrow(c: &mut RefCell<Inner>) -> u8 {
    c.borrow().ping()
}
pub fn neg_mut_refcell_borrow_mut(c: &mut RefCell<Inner>) -> u8 {
    c.borrow_mut().ping()
}
pub fn neg_owned_refcell_borrow(c: RefCell<Inner>) -> u8 {
    c.borrow().ping()
}
pub fn pos_owned_refcell_into_inner(c: RefCell<Inner>) -> u8 {
    c.into_inner().ping()
}
pub fn pos_immut_pin_as_ref(p: &Pin<Arc<Inner>>) -> u8 {
    p.as_ref().ping()
}
pub fn neg_mut_pin_as_ref(p: &mut Pin<Arc<Inner>>) -> u8 {
    p.as_ref().ping()
}
pub fn neg_owned_pin_as_ref(p: Pin<Arc<Inner>>) -> u8 {
    p.as_ref().ping()
}
pub fn neg_pin_custom_ptr(p: Pin<CustomPtr>) -> u8 {
    let a = p.ping();
    let b = (*p).ping();
    let c = (&p).as_ref().ping();
    a + b + c
}

// --- Wrapper & double-ref clone/as_ref interception ---
pub fn neg_arc_clone(a: Arc<Inner>) -> Arc<Inner> {
    a.clone()
}
pub fn neg_rc_clone(r: Rc<Inner>) -> Rc<Inner> {
    r.clone()
}
pub fn neg_box_clone(b: Box<Inner>) -> Out {
    b.clone()
}
pub fn neg_arc_as_ref(a: Arc<Inner>) {
    let _: &Inner = a.as_ref();
}
pub fn neg_box_as_ref(b: Box<Inner>) {
    let _: &Inner = b.as_ref();
}
pub fn neg_double_ref_clone<'a>(rr: &'a &'a Inner) -> &'a Inner {
    rr.clone()
}
pub fn neg_ref_mut_ref_clone<'a>(r: &'a &'a mut Inner) -> &'a &'a mut Inner {
    r.clone()
}
pub fn pos_single_ref_clone(r: &Inner) -> u8 {
    r.clone().tag()
}
pub fn pos_mut_ref_clone(r: &mut Inner) -> u8 {
    r.clone().tag()
}
pub fn pos_mut_of_ref_clone(r: &mut &Inner) -> u8 {
    r.clone().tag()
}
pub fn pos_deref_clone(a: Arc<Inner>, b: Box<Inner>, rr: &&Inner) -> u8 {
    let x = (*a).clone().tag();
    let y = (*b).clone().tag();
    let z = (**rr).clone().tag();
    x + y + z
}
pub fn pos_wrapper_domain_ping(
    a: Arc<Inner>,
    r: Rc<Inner>,
    b: Box<Inner>,
    p: Pin<Box<Inner>>,
    md: ManuallyDrop<Inner>,
    rr: &&Inner,
) -> u8 {
    a.ping() + r.ping() + b.ping() + p.ping() + md.ping() + rr.ping()
}

// --- Unary * deref-move vs borrowed place ---
pub fn pos_box_opt_deref_unwrap(b: Box<Option<Inner>>) -> u8 {
    (*b).unwrap().ping()
}
pub fn neg_ref_box_opt_unwrap(b: &Box<Option<Inner>>) -> u8 {
    (&**b).unwrap().ping()
}
pub fn neg_arc_opt_unwrap(a: Arc<Option<Inner>>) -> u8 {
    (&*a).unwrap().ping()
}
pub fn pos_arc_opt_match(a: Arc<Option<Inner>>) -> u8 {
    if let Some(x) = &*a { x.ping() } else { 0 }
}
pub fn pos_ref_usize_deref_index(v: &[Inner], i: &usize) -> u8 {
    v[*i].ping()
}
pub fn pos_vec_deref_slice_index(v: Vec<Inner>) -> u8 {
    (&*v)[0].ping()
}
pub fn neg_custom_deref(w: CustomPtr) -> u8 {
    (*w).ping()
}

// --- Constructors, associated clones, slice get_unchecked* ---
pub fn pos_constructors_and_clones(
    c: &RefCell<Inner>,
    opt1: Option<Inner>,
    opt2: Option<Inner>,
    opt3: Option<Inner>,
) -> u8 {
    let a = Arc::new(Inner);
    let a2 = Arc::clone(&a);
    let r = Rc::new(Inner);
    let r2 = Rc::clone(&r);
    let b = Box::new(opt1);
    let md = ManuallyDrop::new(opt2);
    let rc = RefCell::new(opt3);
    let rf = c.borrow();
    let rf2 = Ref::clone(&rf);
    let p = Pin::new(Box::new(Inner));
    let x1 = a2.ping();
    let x2 = r2.ping();
    let x3 = (*b).unwrap().ping();
    let x4 = ManuallyDrop::into_inner(md).unwrap().ping();
    let x5 = rc.into_inner().unwrap().ping();
    let x6 = rf2.ping();
    let x7 = (&p).as_ref().ping();
    x1 + x2 + x3 + x4 + x5 + x6 + x7
}
pub fn neg_box_turbofish_dyn(r: &Inner) -> u8 {
    let b = Box::<&dyn Do>::new(r);
    let b2: Box<dyn Do> = Box::new(Inner);
    let x1 = b.ping();
    let x2 = b2.ping();
    x1 + x2
}
pub fn pos_slice_get_unchecked(sl: &[Inner], msl: &mut [Inner], r: Range<usize>) -> u8 {
    unsafe {
        let x1 = sl.get_unchecked(0).ping();
        let x2 = sl.get_unchecked(0..1).get_unchecked(0).ping();
        let x3 = msl.get_unchecked_mut(0).ping();
        let x4 = msl.get_unchecked_mut(r).get_unchecked_mut(0).ping();
        x1 + x2 + x3 + x4
    }
}
pub fn neg_mut_slice_get_unchecked(msl: &mut [Inner]) -> u8 {
    unsafe { msl.get_unchecked(0).ping() }
}

// --- Shadowed Arc (block-scoped & module-scoped) & cross-file reexport ---
pub fn neg_shadowed_arc() -> u8 {
    use crate::shadow::Arc;
    let a = Arc::new(Inner);
    a.ping()
}
pub mod shadowed_mod {
    use crate::shadow::Arc;
    use crate::types::Inner;
    pub fn pos_module_shadowed_arc() -> u8 {
        let a = Arc::new(Inner);
        a.ping()
    }
}
pub fn cross_file_reexport_arc(a: SharedArc<Inner>) -> u8 {
    a.ping()
}
pub fn cross_file_arc_clone_chain() -> u8 {
    let a = make_arc();
    let b = Arc::clone(&a);
    a.ping() + b.ping()
}
"#;

    let fixture = Fixture::new(vec![
        ("Cargo.toml", MANIFEST.to_owned()),
        (
            "src/lib.rs",
            "pub mod reexport;\npub mod shadow;\npub mod types;\npub mod caller;\n".to_owned(),
        ),
        ("src/reexport.rs", reexport_rs.to_owned()),
        ("src/shadow.rs", shadow_rs.to_owned()),
        ("src/types.rs", types_rs.to_owned()),
        ("src/caller.rs", caller_rs.to_owned()),
    ]);
    fixture.ingest();

    let code = fixture.code();
    let rev = fixture.at_head();

    let call_sel_in = |file: &str, src: &str, fn_name: &str, needle: &str, method: &str| -> Selection {
        let lines: Vec<&str> = src.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(&format!("fn {fn_name}")))
            .unwrap_or_else(|| panic!("missing fn {fn_name} in {file}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if let Some(pos) = line.find(needle) {
                let mrel = needle
                    .rfind(&format!(".{method}("))
                    .map(|p| p + 1)
                    .unwrap_or_else(|| panic!("missing .{method}( in {needle}"));
                let line_no = start + offset + 1;
                let col = pos + mrel + 1;
                return select(&format!("{file}:{line_no}:{col}"));
            }
        }
        panic!("missing {needle} in {fn_name}");
    };
    let find_site = |file: &str, src: &str, marker: &str, method: &str| -> String {
        let lines: Vec<&str> = src.lines().collect();
        let start = lines
            .iter()
            .position(|l| l.contains(marker))
            .unwrap_or_else(|| panic!("missing marker {marker} in {file}"));
        for (offset, line) in lines[start..].iter().enumerate() {
            if line.contains("fn ") && line.contains(method) {
                let line_no = start + offset + 1;
                let col = line.find(method).unwrap() + 1;
                return format!("{file}:{line_no}:{col}-{line_no}:{}", col + method.len());
            }
        }
        panic!("missing {method} after {marker} in {file}");
    };

    let inner_ping = find_site("src/types.rs", types_rs, "impl Do for Inner", "ping");
    let inner_clone = find_site("src/types.rs", types_rs, "impl Inner", "clone");
    let out_tag = find_site("src/types.rs", types_rs, "impl Out", "tag");
    let cowa_ping = find_site("src/types.rs", types_rs, "impl CowA", "ping");
    let self_wrap_ping = find_site("src/types.rs", types_rs, "impl SelfWrap", "ping");
    let shadow_arc_ping = find_site("src/shadow.rs", shadow_rs, "impl<T> Arc<T>", "ping");

    // 1. All negative / intercepted controls MUST stay unresolved ("method"), never falsely resolving to Inner/CowA/SelfWrap:
    for (file, src, fn_name, needle, method) in [
        ("src/caller.rs", caller_rs, "neg_cow_into_owned", "x.into_owned().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_cow_to_mut", "x.to_mut().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_ref_guard_borrowed_clone", "x.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_mutex_guard_borrowed_clone", "x.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_mutex_guard_arc_clone", "x.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_mut_refcell_borrow", "c.borrow().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_mut_refcell_borrow_mut", "c.borrow_mut().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_owned_refcell_borrow", "c.borrow().ping()", "ping"),
        ("src/types.rs", types_rs, "field_borrow_hijacked", "self.cell.borrow().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_mut_pin_as_ref", "p.as_ref().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_owned_pin_as_ref", "p.as_ref().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_pin_custom_ptr", "p.ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_pin_custom_ptr", "(*p).ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_pin_custom_ptr", "(&p).as_ref().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_arc_clone", "a.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_rc_clone", "r.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_box_clone", "b.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_arc_as_ref", "a.as_ref()", "as_ref"),
        ("src/caller.rs", caller_rs, "neg_box_as_ref", "b.as_ref()", "as_ref"),
        ("src/caller.rs", caller_rs, "neg_double_ref_clone", "rr.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_ref_mut_ref_clone", "r.clone()", "clone"),
        ("src/types.rs", types_rs, "via_arc_self", "self.clone()", "clone"),
        ("src/caller.rs", caller_rs, "neg_ref_box_opt_unwrap", "(&**b).unwrap().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_arc_opt_unwrap", "(&*a).unwrap().ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_custom_deref", "(*w).ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_box_turbofish_dyn", "b.ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_box_turbofish_dyn", "b2.ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_mut_slice_get_unchecked", "msl.get_unchecked(0).ping()", "ping"),
        ("src/caller.rs", caller_rs, "neg_shadowed_arc", "a.ping()", "ping"),
    ] {
        let sel = call_sel_in(file, src, fn_name, needle, method);
        let def = code.definition(&sel, &rev).unwrap();
        assert_eq!(
            def.answers.len(),
            1,
            "{fn_name} ({needle}) at {sel:?} expected 1 answer, got {:?}",
            def
        );
        assert_eq!(
            unresolved(&def),
            "method",
            "{fn_name} ({needle}) must stay unresolved, got {:?}",
            def.answers
        );
    }

    // 2. All positive controls MUST bind uniquely to their exact rustc targets:
    for (file, src, fn_name, needle, method, expected) in [
        ("src/caller.rs", caller_rs, "pos_cow_deref", "x.ping()", "ping", &cowa_ping),
        ("src/caller.rs", caller_rs, "pos_cow_deref", "(*x).ping()", "ping", &cowa_ping),
        ("src/caller.rs", caller_rs, "pos_ref_guard_direct_clone", "x.clone()", "clone", &inner_clone),
        ("src/caller.rs", caller_rs, "pos_ref_guard_direct_clone", "x.clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_ref_guard_peeled_clone", "(*x).clone()", "clone", &inner_clone),
        ("src/caller.rs", caller_rs, "pos_ref_guard_peeled_clone", "(*x).clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_ref_guard_mut_clone", "x.clone()", "clone", &inner_clone),
        ("src/caller.rs", caller_rs, "pos_ref_guard_mut_clone", "x.clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_mutex_guard_clone", "x.clone()", "clone", &inner_clone),
        ("src/caller.rs", caller_rs, "pos_mutex_guard_clone", "x.clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_immut_refcell_borrow", "c.borrow().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_immut_refcell_borrow", "c.borrow_mut().ping()", "ping", &inner_ping),
        ("src/types.rs", types_rs, "field_ref_borrow_safe", "(&self.cell).borrow().ping()", "ping", &inner_ping),
        ("src/types.rs", types_rs, "field_direct", "self.inner.ping()", "ping", &inner_ping),
        ("src/types.rs", types_rs, "via_arc_self", "self.ping()", "ping", &self_wrap_ping),
        ("src/caller.rs", caller_rs, "pos_owned_refcell_into_inner", "c.into_inner().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_immut_pin_as_ref", "p.as_ref().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_single_ref_clone", "r.clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_mut_ref_clone", "r.clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_mut_of_ref_clone", "r.clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_deref_clone", "(*a).clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_deref_clone", "(*b).clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_deref_clone", "(**rr).clone().tag()", "tag", &out_tag),
        ("src/caller.rs", caller_rs, "pos_wrapper_domain_ping", "a.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_wrapper_domain_ping", "r.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_wrapper_domain_ping", "b.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_wrapper_domain_ping", "p.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_wrapper_domain_ping", "md.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_wrapper_domain_ping", "rr.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_box_opt_deref_unwrap", "(*b).unwrap().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_arc_opt_match", "x.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_ref_usize_deref_index", "v[*i].ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_vec_deref_slice_index", "(&*v)[0].ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "a2.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "r2.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "(*b).unwrap().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "ManuallyDrop::into_inner(md).unwrap().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "rc.into_inner().unwrap().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "rf2.ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_constructors_and_clones", "(&p).as_ref().ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_slice_get_unchecked", "sl.get_unchecked(0).ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_slice_get_unchecked", "sl.get_unchecked(0..1).get_unchecked(0).ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_slice_get_unchecked", "msl.get_unchecked_mut(0).ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_slice_get_unchecked", "msl.get_unchecked_mut(r).get_unchecked_mut(0).ping()", "ping", &inner_ping),
        ("src/caller.rs", caller_rs, "pos_module_shadowed_arc", "a.ping()", "ping", &shadow_arc_ping),
    ] {
        let sel = call_sel_in(file, src, fn_name, needle, method);
        let def = code.definition(&sel, &rev).unwrap();
        assert!(
            matches!(def.answers.first().map(|a| &a.bound), Some(navigate::Bound::Declaration(_))),
            "{fn_name} ({needle}) at {sel:?} expected Declaration({expected}), got {:?}",
            def.answers
        );
        assert_eq!(
            bound(&def),
            *expected,
            "{fn_name} ({needle}) should bind uniquely to {expected}, got {:?}",
            def.answers
        );
    }

    // 3. Cross-file incremental invalidation through `Arc<T>` & `Arc::clone(&a)`:
    // (a) `make_arc().ping()` and `Arc::clone(&a).ping()` bind to `Inner::ping` in rev 1,
    //     then rebind cleanly to `Alt::ping` on untouched `src/caller.rs` when `src/reexport.rs`
    //     changes `make_arc() -> Arc<Alt>`;
    // (b) `SharedArc` stays unresolved under `pub use std::sync::Arc as SharedArc`,
    //     then rebinds cleanly to `shadow::Arc::ping` when `src/reexport.rs` repoints it.
    let alt_ping = find_site("src/types.rs", types_rs, "impl Alt", "ping");
    let make_arc_a_sel = call_sel_in(
        "src/caller.rs",
        caller_rs,
        "cross_file_arc_clone_chain",
        "a.ping()",
        "ping",
    );
    let make_arc_b_sel = call_sel_in(
        "src/caller.rs",
        caller_rs,
        "cross_file_arc_clone_chain",
        "b.ping()",
        "ping",
    );
    assert_eq!(bound(&code.definition(&make_arc_a_sel, &rev).unwrap()), inner_ping);
    assert_eq!(bound(&code.definition(&make_arc_b_sel, &rev).unwrap()), inner_ping);

    let reexport_sel = call_sel_in(
        "src/caller.rs",
        caller_rs,
        "cross_file_reexport_arc",
        "a.ping()",
        "ping",
    );
    let before = code.definition(&reexport_sel, &rev).unwrap();
    assert_eq!(unresolved(&before), "method");

    fs::write(
        fixture.repo.join("src/reexport.rs"),
        "use std::sync::Arc;\nuse crate::types::Alt;\n\npub use crate::shadow::Arc as SharedArc;\n\npub fn make_arc() -> Arc<Alt> {\n    Arc::new(Alt)\n}\n",
    )
    .unwrap();
    commit_tree(&fixture.repo, "repoint SharedArc to shadow::Arc and make_arc to Arc<Alt>");
    fixture.ingest();
    let rev2 = fixture.at_head();
    let after = code.definition(&reexport_sel, &rev2).unwrap();
    assert_eq!(
        bound(&after),
        shadow_arc_ping,
        "after cross-file edit, SharedArc should rebind to shadow::Arc::ping, got {:?}",
        after.answers
    );
    assert_eq!(
        bound(&code.definition(&make_arc_a_sel, &rev2).unwrap()),
        alt_ping,
        "after cross-file edit, make_arc().ping() should rebind to Alt::ping"
    );
    assert_eq!(
        bound(&code.definition(&make_arc_b_sel, &rev2).unwrap()),
        alt_ping,
        "after cross-file edit, Arc::clone(&a).ping() should rebind to Alt::ping"
    );
}
