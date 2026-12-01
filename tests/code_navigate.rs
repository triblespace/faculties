//! `code def` and `code refs` over a fixture repository and a scratch pile.
//!
//! The fixture's point: `gamma.rs` and `delta.rs` hold a byte-identical
//! `pub fn run(x: u8) -> u8 { helper(x) }`, so the catalogue holds ONE item
//! with two placements and identical mentions, but `gamma` imports
//! `alpha::helper` and `delta` imports `beta::helper`. Only the occurrence's
//! own position and its file's imports can tell the two callers apart.

use std::fs;
use std::path::{Path, PathBuf};

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::navigate::resolve::{Binding, Reason, Role};
use faculties::code::navigate::{self, Selection};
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

struct Fixture {
    _directory: tempfile::TempDir,
    repo: PathBuf,
    pile: PathBuf,
    key: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("nav-demo");
        fs::create_dir_all(repo.join("src")).unwrap();
        for (path, text) in [
            ("Cargo.toml", MANIFEST),
            ("src/lib.rs", LIB),
            ("src/alpha.rs", ALPHA),
            ("src/beta.rs", BETA),
            ("src/gamma.rs", GAMMA),
            ("src/delta.rs", DELTA),
            ("src/epsilon.rs", EPSILON),
        ] {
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
    match &definition.binding {
        Some(Binding::Item { target, .. }) => target.site.label(),
        other => panic!("expected a binding, got {other:?}"),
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

#[test]
fn one_spelling_in_identical_bodies_binds_to_two_definitions_by_import() {
    let fixture = Fixture::new();
    fixture.ingest();
    let commit = fixture.head();
    let filter = at(&format!("nav-demo@{}", &commit[..8]));
    let code = fixture.code();

    let gamma = code
        .definition(&select("src/gamma.rs:4:5"), &filter)
        .unwrap();
    let delta = code
        .definition(&select("src/delta.rs:4:5"), &filter)
        .unwrap();
    assert_eq!(bound(&gamma), "src/alpha.rs:2:8-2:14");
    assert_eq!(bound(&delta), "src/beta.rs:2:8-2:14");
    assert_eq!(
        gamma.occurrence.as_ref().unwrap().site.label(),
        "src/gamma.rs:4:5-4:11"
    );
    assert_eq!(gamma.occurrence.as_ref().unwrap().role, Role::Call);

    // The catalogue agrees these are two declarations, each one placement.
    let (alpha, beta) = (
        gamma.catalogued.clone().unwrap(),
        delta.catalogued.clone().unwrap(),
    );
    assert_ne!(alpha.item, beta.item);
    assert_eq!((alpha.line, alpha.end_line), (2, 4));
    // And that the two callers are ONE item placed twice: identity is tokens,
    // so nothing stored per item could have split them.
    let run = code.find("run", &filter).unwrap();
    assert_eq!(run.hits.len(), 2);
    assert_eq!(run.hits[0].item, run.hits[1].item);

    let text = collect(|out| navigate::render::definition(&gamma, out));
    assert!(text.contains("fn helper  src/alpha.rs:2:8-2:14"), "{text}");
    assert!(
        text.contains("via src/gamma.rs:1:19-1:25 `use crate::alpha::helper`"),
        "{text}"
    );
    assert!(text.contains("not compiler-checked"), "{text}");
    println!("--- code def src/gamma.rs:4:5\n{text}");
}

#[test]
fn references_select_the_true_callers_and_count_what_did_not_bind() {
    let fixture = Fixture::new();
    fixture.ingest();
    let filter = at(&format!("nav-demo@{}", &fixture.head()[..8]));
    let code = fixture.code();

    let alpha = code
        .references(&select("src/gamma.rs:4:5"), &filter)
        .unwrap();
    let sites: Vec<(String, Role)> = alpha
        .references
        .iter()
        .map(|r| (r.site.label(), r.role))
        .collect();
    assert_eq!(
        sites,
        vec![
            ("src/alpha.rs:2:8-2:14".to_owned(), Role::Definition),
            ("src/epsilon.rs:8:19-8:25".to_owned(), Role::Call),
            ("src/gamma.rs:1:19-1:25".to_owned(), Role::Import),
            ("src/gamma.rs:4:5-4:11".to_owned(), Role::Call),
        ]
    );
    assert_eq!(alpha.references[3].within.as_deref(), Some("fn run"));
    // delta.rs's identical `helper(x)` is beta's: bound elsewhere, not dropped.
    assert!(alpha
        .elsewhere
        .iter()
        .any(|(site, path)| site.label() == "src/delta.rs:4:5-4:11"
            && path == "src/lib.rs::beta::helper"));
    assert_eq!(alpha.unbound["local"].len(), 1); // `shadowed`'s parameter use
    assert_eq!(alpha.unbound[Reason::Method.name()].len(), 1);
    assert_eq!(alpha.unbound[Reason::Macro.name()].len(), 1);

    // From the definition site itself, beta's references include the alias.
    let beta = code
        .references(&select("src/beta.rs:2:8"), &filter)
        .unwrap();
    let sites: Vec<String> = beta.references.iter().map(|r| r.site.label()).collect();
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
    let fixture = Fixture::new();
    fixture.ingest();
    let commit = fixture.head();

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

    let before = code
        .definition(&selection, &at(&format!("nav-demo@{}", &commit[..8])))
        .unwrap();
    assert_eq!(bound(&before), "src/alpha.rs:2:8-2:14");
    assert_eq!(before.scan.commit, commit);

    // References at each revision follow that revision's imports.
    let alpha_now = code
        .references(&select("src/alpha.rs:2:8"), &at("nav-demo@worktree"))
        .unwrap();
    assert!(alpha_now
        .references
        .iter()
        .all(|r| !r.site.path.ends_with("gamma.rs")));
    let alpha_then = code
        .references(
            &select("src/alpha.rs:2:8"),
            &at(&format!("nav-demo@{}", &commit[..8])),
        )
        .unwrap();
    assert!(alpha_then
        .references
        .iter()
        .any(|r| r.site.label() == "src/gamma.rs:4:5-4:11"));
}

#[test]
fn unresolved_and_wrong_inputs_say_so() {
    let fixture = Fixture::new();
    fixture.ingest();
    let filter = at(&format!("nav-demo@{}", &fixture.head()[..8]));
    let code = fixture.code();

    // A method of the same name is not bound to the free function.
    let method = code
        .definition(&select("src/epsilon.rs:16:11"), &filter)
        .unwrap();
    assert!(matches!(
        method.binding,
        Some(Binding::Unresolved {
            reason: Reason::Method,
            ..
        })
    ));
    let text = collect(|out| navigate::render::definition(&method, out));
    assert!(text.starts_with("UNRESOLVED (method)"), "{text}");
    println!("--- code def src/epsilon.rs:16:11\n{text}");

    // A parameter shadows the import.
    let local = code
        .definition(&select("src/epsilon.rs:12:5"), &filter)
        .unwrap();
    assert!(matches!(local.binding, Some(Binding::Local { .. })));

    // Whitespace is not an occurrence; the line's identifiers are offered.
    let blank = code
        .definition(&select("src/gamma.rs:4:1"), &filter)
        .unwrap();
    assert!(blank.binding.is_none());
    assert_eq!(
        blank.on_line,
        vec![(5, "helper".to_owned()), (12, "x".to_owned())]
    );

    // A path this revision does not hold, and an ambiguous revision.
    let missing = code
        .definition(&select("src/zeta.rs:1:1"), &filter)
        .unwrap_err();
    assert!(
        missing.to_string().contains("not a file of nav-demo@"),
        "{missing}"
    );
    assert!(Selection::parse("src/gamma.rs:4").is_err());
}
