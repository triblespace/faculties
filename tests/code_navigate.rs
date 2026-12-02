//! `code def` and `code refs` over a fixture repository and a scratch pile.
//!
//! The fixture's point: `gamma.rs` and `delta.rs` hold a byte-identical
//! `pub fn run(x: u8) -> u8 { helper(x) }`, so the catalogue holds ONE item
//! with two placements and identical mentions, but `gamma` imports
//! `alpha::helper` and `delta` imports `beta::helper`. Only the occurrence's
//! own position and its file's imports can tell the two callers apart.
//!
//! Bindings are resolved at ingest and stored; the queries read them only.
//! Tests are serialized because one of them reads the process-wide count of
//! resolutions.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::Mutex;

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::navigate::resolve::RESOLUTIONS;
use faculties::code::navigate::{self, Bound, Selection};
use faculties::code::operations::{Code, Filter, IngestOptions, Revision};
use faculties::out::{Out, Part};
use faculties::storage::initialize_signer;

static SERIAL: Mutex<()> = Mutex::new(());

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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    assert!(alpha
        .elsewhere
        .iter()
        .any(
            |(site, declaration)| site.label() == "src/delta.rs:4:5-4:11"
                && declaration == "fn helper src/beta.rs:2:8-2:14"
        ));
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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    assert!(before.answers[0]
        .reads
        .contains(&"src/middle.rs helper = use:crate::alpha::helper".to_owned()));
    assert!(after.answers[0]
        .reads
        .contains(&"src/middle.rs helper = use:crate::beta::helper".to_owned()));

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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
    let fixture = Fixture::new(demo());
    fixture.ingest();
    let filter = fixture.at_head();
    let resolved_at_ingest = RESOLUTIONS.load(Ordering::SeqCst);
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
        RESOLUTIONS.load(Ordering::SeqCst),
        resolved_at_ingest,
        "a query ran the resolver"
    );
}

#[test]
fn unresolved_negative_and_wrong_inputs_say_so() {
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
    let resolved = RESOLUTIONS.load(Ordering::SeqCst);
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
    assert_eq!(
        RESOLUTIONS.load(Ordering::SeqCst),
        resolved,
        "a query resolved"
    );
}

/// What each ingest scenario adds, by record type: the facts and blob bytes
/// the binding producer and the catalogue stage that the previous revisions
/// did not, next to the pile's actual growth and a catalogue-only control.
#[test]
#[ignore = "real-tree attribution; reads the package's own sources"]
fn attribute_growth_by_record_type() {
    use faculties::code::{self as catalogue, extract, ingest::CodeImportWriter};
    use faculties::schemas::code::{attrs, Language};
    use std::collections::{BTreeMap, HashMap, HashSet};
    use triblespace::core::metadata;
    use triblespace::prelude::blobencodings::UTF8String;
    use triblespace::prelude::{Id, TribleSet};

    let _serial = SERIAL.lock().unwrap_or_else(|e| e.into_inner());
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
        let before = RESOLUTIONS.load(Ordering::SeqCst);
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
        let resolved = RESOLUTIONS.load(Ordering::SeqCst) - before;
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
