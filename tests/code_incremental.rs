//! Incremental binding resolution, held against resolving everything.
//!
//! A sequence of revisions of one fixture repository is ingested three ways:
//!
//! - INCREMENTAL: in order, into one pile, reusing stored answers whose
//!   evidence still holds (the default);
//! - FRESH: the same order into another pile, resolving every occurrence;
//! - CLEAN: each revision alone into an empty pile.
//!
//! At every revision, `code def` and `code refs` are asked at every occurrence
//! the parser finds in every Rust file, and what they report is compared as
//! observations (sites, kinds, names, reasons, relied facts, paths), never as
//! entity ids. Incremental must equal fresh exactly, and must equal clean
//! wherever the pile's history cannot matter. The revisions change a
//! re-export and revert it, edit a declaring file without changing what it
//! declares, add an import that a negative lookup relied on not existing,
//! make a glob ambiguous, delete a module and bring it back in directory
//! form, add a declaration that makes an unchanged file's spelling worth
//! storing, and keep `src/caller.rs` byte-identical throughout.

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::navigate::resolve::{Resolver, RESOLUTIONS};
use faculties::code::navigate::{Bound, Selection};
use faculties::code::operations::{Code, Filter, IngestOptions, RepoIngest, Revision};
use faculties::storage::initialize_signer;

const MANIFEST: &str = "[package]\nname = \"nav-demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n";

/// Never changes: every answer in it that moves, moves because of other files.
const CALLER: &str = r#"use crate::hub::helper;
use crate::hub::Item;
use crate::beta::helper as twice;

pub fn run(x: u8) -> u8 {
    helper(x) + twice(x)
}

pub fn make() -> Item {
    Item
}

pub fn direct() -> u8 {
    crate::alpha::helper(3)
}

pub fn missing() -> u8 {
    crate::hub::later(1)
}

pub fn fresh_use() -> u8 {
    crate::alpha::fresh(1)
}

pub fn shadowed(helper: u8) -> u8 {
    helper
}
"#;

const LIB: &str = "pub mod alpha;\npub mod beta;\npub mod caller;\npub mod globby;\npub mod hub;\n";
const ALPHA: &str = "pub fn helper(x: u8) -> u8 {\n    x + 1\n}\n\npub struct Thing;\n";
const BETA: &str = "pub fn helper(x: u8) -> u8 {\n    x * 2\n}\n";
const HUB: &str = "pub use crate::alpha::helper;\npub use crate::alpha::Thing as Item;\n";
const GLOBBY: &str = "use crate::alpha::*;\n\npub fn g() -> u8 {\n    helper(1)\n}\n";

type Files = BTreeMap<&'static str, String>;

fn base() -> Files {
    [
        ("Cargo.toml", MANIFEST),
        ("src/lib.rs", LIB),
        ("src/alpha.rs", ALPHA),
        ("src/beta.rs", BETA),
        ("src/hub.rs", HUB),
        ("src/caller.rs", CALLER),
        ("src/globby.rs", GLOBBY),
    ]
    .into_iter()
    .map(|(path, text)| (path, text.to_owned()))
    .collect()
}

/// The revisions, each a whole tree, with what it exercises.
fn revisions() -> Vec<(&'static str, Files)> {
    let mut out = Vec::new();
    let mut files = base();
    out.push(("base", files.clone()));

    files.insert("src/hub.rs", HUB.replace("alpha::helper", "beta::helper"));
    out.push(("re-export changed to beta", files.clone()));

    files.insert("src/hub.rs", HUB.to_owned());
    out.push(("re-export reverted", files.clone()));

    files.insert("src/hub.rs", format!("// the hub\n{HUB}"));
    out.push(("comment in the re-exporting file", files.clone()));

    files.insert(
        "src/hub.rs",
        format!("// the hub\n{HUB}pub use crate::alpha::helper as later;\n"),
    );
    out.push(("import a negative lookup relied on lacking", files.clone()));

    files.insert(
        "src/alpha.rs",
        format!("{ALPHA}\npub fn fresh(x: u8) -> u8 {{\n    x\n}}\n"),
    );
    out.push(("declaration an unchanged caller spells", files.clone()));

    files.insert(
        "src/lib.rs",
        LIB.replace("pub mod caller;", "pub mod caller;\npub mod gamma;"),
    );
    files.insert("src/gamma.rs", BETA.to_owned());
    files.insert(
        "src/globby.rs",
        GLOBBY.replace(
            "use crate::alpha::*;",
            "use crate::alpha::*;\nuse crate::gamma::*;",
        ),
    );
    out.push(("new module, ambiguous glob", files.clone()));

    files.insert(
        "src/lib.rs",
        files["src/lib.rs"].replace("pub mod beta;\n", ""),
    );
    files.remove("src/beta.rs");
    out.push(("module deleted", files.clone()));

    files.insert(
        "src/lib.rs",
        files["src/lib.rs"].replace("pub mod caller;", "pub mod beta;\npub mod caller;"),
    );
    files.insert("src/beta/mod.rs", BETA.replace("x * 2", "x * 3"));
    out.push(("module back in directory form", files.clone()));

    files.insert(
        "src/lib.rs",
        files["src/lib.rs"].replace("pub mod gamma;\n", ""),
    );
    files.remove("src/gamma.rs");
    files.insert("src/globby.rs", GLOBBY.to_owned());
    files.insert("src/hub.rs", HUB.to_owned());
    out.push(("glob unambiguous again, hub back to base", files.clone()));
    out
}

/// One pile and its signing key.
struct Pile {
    _directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
}

impl Pile {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("code.pile");
        let key = directory.path().join("code.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            _directory: directory,
            pile,
            key,
        }
    }

    fn code(&self) -> Code {
        Code::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn ingest(&self, repo: &Path, fresh: bool) -> RepoIngest {
        let report = self
            .code()
            .ingest(
                &[repo.to_path_buf()],
                &IngestOptions {
                    fresh_bindings: fresh,
                    ..IngestOptions::default()
                },
            )
            .expect("ingest the fixture");
        report.repos.into_iter().next().unwrap()
    }
}

/// One revision checked out as its own repository named `nav-demo`; the step
/// number goes into a text file so a revision whose sources revert still gets
/// its own commit and scan.
struct Checkout {
    _directory: tempfile::TempDir,
    repo: PathBuf,
    commit: String,
}

fn checkout(step: usize, files: &Files) -> Checkout {
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path().join("nav-demo");
    for (path, text) in files {
        let target = repo.join(path);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::write(target, text).unwrap();
    }
    fs::write(repo.join("STEP.txt"), format!("{step}\n")).unwrap();
    code_git::initialize(&repo);
    let commit = git2::Repository::open(&repo)
        .unwrap()
        .head()
        .unwrap()
        .peel_to_commit()
        .unwrap()
        .id()
        .to_string();
    Checkout {
        _directory: directory,
        repo,
        commit,
    }
}

fn at(commit: &str) -> Filter {
    Filter {
        kind: None,
        repo: Some("nav-demo".to_owned()),
        revision: Revision::parse(Some(&format!("nav-demo@{}", &commit[..8]))),
    }
}

/// Every occurrence position the parser finds in the revision's Rust files.
/// The walk is the parser only; it never resolves.
fn positions(files: &Files) -> Vec<Selection> {
    let mut sources: std::collections::HashMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.clone()))
        .collect();
    let mut resolver = Resolver::new(&mut sources);
    let mut out = Vec::new();
    for path in files.keys().filter(|path| path.ends_with(".rs")) {
        for occurrence in resolver.occurrences(path).unwrap_or_default() {
            out.push(Selection {
                path: (*path).to_owned(),
                line: occurrence.site.start.line,
                column: occurrence.site.start.column,
            });
        }
    }
    out
}

fn bound_text(bound: &Bound) -> String {
    match bound {
        Bound::Declaration(declaration) => format!(
            "{} {} at {}",
            declaration.kind,
            declaration.name.clone().unwrap_or_default(),
            declaration.site.label()
        ),
        Bound::Unresolved(reason) => format!("unresolved: {reason}"),
    }
}

/// The spellings a revision's declarations give, as the binding producer
/// counts them: definitions, variants and import aliases. Only occurrences
/// with one of these are stored for that revision.
fn declared(files: &Files) -> std::collections::BTreeSet<String> {
    use faculties::code::navigate::resolve::Role;
    let mut sources: std::collections::HashMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.clone()))
        .collect();
    let mut resolver = Resolver::new(&mut sources);
    let mut out = std::collections::BTreeSet::new();
    for path in files.keys().filter(|path| path.ends_with(".rs")) {
        for occurrence in resolver.occurrences(path).unwrap_or_default() {
            if matches!(occurrence.role, Role::Definition | Role::Variant) {
                out.insert(occurrence.spelling().to_owned());
            }
            if let Some(alias) = &occurrence.binds {
                if Some(alias) != occurrence.segments.last() {
                    out.insert(alias.clone());
                }
            }
        }
    }
    out
}

/// What `code def` and `code refs` say at one position, without entity ids.
///
/// With `declared`, stored occurrences whose spelling the revision does not
/// declare are left out: a pile with history can hold them on an unchanged
/// unit (they were worth storing for an earlier revision) where a clean pile
/// holds none. That is the store's scan-dependent filter, not reuse, and the
/// comparison against fresh resolution in the same history is made without it.
fn observe(
    code: &Code,
    selection: &Selection,
    filter: &Filter,
    declared: Option<&std::collections::BTreeSet<String>>,
) -> String {
    let keep = |spelling: &str| declared.is_none_or(|declared| declared.contains(spelling));
    let mut lines = Vec::new();
    let definition = match code.definition(selection, filter) {
        Ok(definition) => definition,
        Err(error) => return format!("def refused: {error}"),
    };
    let mut on_line: Vec<(u64, String)> = definition
        .on_line
        .iter()
        .filter(|(_, spelling)| keep(spelling))
        .cloned()
        .collect();
    let spot = definition.spot.as_ref().filter(|spot| keep(&spot.spelling));
    if let (Some(stale), None) = (&definition.spot, spot) {
        if stale.site.start.line == selection.line {
            on_line.retain(|(column, _)| *column != stale.site.start.column);
        }
    }
    match spot {
        Some(spot) => lines.push(format!(
            "spot {} {} {}",
            spot.site.label(),
            spot.role,
            spot.spelling
        )),
        None => lines.push(format!("no spot; on line {on_line:?}")),
    }
    if spot.is_none() {
        return lines.join("\n");
    }
    let mut answers: Vec<String> = definition
        .answers
        .iter()
        .map(|answer| {
            format!(
                "answer {} | reads {:?} | present {:?} | absent {:?} | cross-file {}",
                bound_text(&answer.bound),
                answer.reads,
                answer.present,
                answer.absent,
                answer.binding.is_some()
            )
        })
        .collect();
    answers.sort();
    lines.extend(answers);
    if let Some(catalogued) = &definition.catalogued {
        lines.push(format!(
            "catalogued {}-{} {:?}",
            catalogued.line, catalogued.end_line, catalogued.kind
        ));
    }
    match code.references(selection, filter) {
        Ok(references) => {
            for reference in &references.references {
                lines.push(format!(
                    "ref {} {} {} within {:?}",
                    reference.spot.site.label(),
                    reference.spot.role,
                    reference.spot.spelling,
                    reference.within
                ));
            }
            for (site, what) in &references.elsewhere {
                lines.push(format!("elsewhere {} -> {what}", site.label()));
            }
            for (reason, sites) in &references.unbound {
                let sites: Vec<String> = sites.iter().map(|site| site.label()).collect();
                lines.push(format!("unbound {reason}: {sites:?}"));
            }
            lines.push(format!(
                "spellings {:?} units {}",
                references.spellings, references.units_in_scan
            ));
        }
        Err(error) => lines.push(format!("refs refused: {error}")),
    }
    lines.join("\n")
}

/// Every position's observation at one revision of one pile.
fn observations(
    pile: &Pile,
    files: &Files,
    commit: &str,
    declared: Option<&std::collections::BTreeSet<String>>,
) -> BTreeMap<String, String> {
    let code = pile.code();
    let filter = at(commit);
    positions(files)
        .into_iter()
        .map(|selection| {
            let key = format!("{}:{}:{}", selection.path, selection.line, selection.column);
            (key, observe(&code, &selection, &filter, declared))
        })
        .collect()
}

fn differences(left: &BTreeMap<String, String>, right: &BTreeMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    for (position, observed) in left {
        let other = right.get(position).cloned().unwrap_or_default();
        if *observed != other {
            out.push(format!(
                "{position}\n--- one\n{observed}\n--- other\n{other}"
            ));
        }
    }
    out
}

#[test]
fn incremental_equals_fresh_and_clean_at_every_revision() {
    let incremental = Pile::new();
    let fresh = Pile::new();
    let mut reused_own = 0;
    let mut reused_bindings = 0;
    let mut rechecked = 0;
    let mut not_held = 0;
    let mut answered = 0;
    let mut history_artifacts = 0;
    for (step, (label, files)) in revisions().into_iter().enumerate() {
        let checkout = checkout(step, &files);
        let row = incremental.ingest(&checkout.repo, false);
        let pass = row.binding_pass.clone().expect("a binding pass ran");
        println!(
            "step {step} ({label}): {} answered, {} resolved, {} own reused, {} cross-file reused, facts rechecked {:?}",
            pass.stored, pass.fresh, pass.reused_own, pass.reused_bindings, pass.facts_rechecked
        );
        reused_own += pass.reused_own;
        reused_bindings += pass.reused_bindings;
        rechecked += pass.facts_rechecked.0;
        not_held += pass.facts_rechecked.1;
        assert_eq!(
            pass.stored,
            pass.fresh + pass.reused_own + pass.reused_bindings,
            "every answered occurrence is either resolved or reused"
        );
        if step == 0 {
            assert_eq!(
                pass.fresh, pass.stored,
                "an empty pile has nothing to reuse"
            );
        }
        let fresh_row = fresh.ingest(&checkout.repo, true);
        let fresh_pass = fresh_row.binding_pass.clone().unwrap();
        assert_eq!(fresh_pass.fresh, fresh_pass.stored);
        assert_eq!(
            pass.stored, fresh_pass.stored,
            "{label}: answered sets differ"
        );
        answered += pass.stored;

        let clean = Pile::new();
        clean.ingest(&checkout.repo, false);

        let before = RESOLUTIONS.load(Ordering::SeqCst);
        let seen_incremental = observations(&incremental, &files, &checkout.commit, None);
        let seen_fresh = observations(&fresh, &files, &checkout.commit, None);
        let names = declared(&files);
        let normalised = observations(&incremental, &files, &checkout.commit, Some(&names));
        let seen_clean = observations(&clean, &files, &checkout.commit, Some(&names));
        let raw_clean = observations(&clean, &files, &checkout.commit, None);
        assert_eq!(
            seen_clean, raw_clean,
            "a clean pile stores only declared spellings"
        );
        let history_only = differences(&seen_incremental, &normalised).len();
        history_artifacts += history_only;
        assert_eq!(
            RESOLUTIONS.load(Ordering::SeqCst),
            before,
            "{label}: a query resolved"
        );
        assert!(!seen_incremental.is_empty());
        let against_fresh = differences(&seen_incremental, &seen_fresh);
        assert!(
            against_fresh.is_empty(),
            "step {step} ({label}): incremental differs from fresh resolution in the same history at {} position(s):\n{}",
            against_fresh.len(),
            against_fresh.join("\n\n")
        );
        let against_clean = differences(&normalised, &seen_clean);
        assert!(
            against_clean.is_empty(),
            "step {step} ({label}): incremental differs from a clean pile at {} position(s):\n{}",
            against_clean.len(),
            against_clean.join("\n\n")
        );
        println!(
            "step {step}: {} positions; incremental = fresh at all; = clean at all once {history_only} position(s) holding history-only occurrences are normalised",
            seen_incremental.len()
        );
    }
    println!(
        "totals: {answered} answered; {reused_own} own and {reused_bindings} cross-file reused; facts rechecked {rechecked} held, {not_held} not; {history_artifacts} position-observations normalised for history-only occurrences"
    );
    // The gate is only evidence if reuse actually happened, on both paths.
    assert!(reused_own > 0, "no own-file answer was reused");
    assert!(reused_bindings > 0, "no cross-file binding was reused");
    assert!(
        rechecked > 0,
        "no relied fact was rechecked on changed text"
    );
    assert!(not_held > 0, "no relied fact failed its recheck");
}

/// The faculties tree itself, through a sequence of edits, into two piles:
/// one reusing stored answers, one resolving everything. Prints per step the
/// whole ingest's time, the binding pass's walk and resolution times, what
/// was resolved and reused, and the pile's growth; then compares `code def`
/// and `code refs` between the two piles at a sample of the final revision's
/// occurrences. `NAV_REAL_DIR` defaults to this package's own directory;
/// `NAV_SAMPLE_EVERY` (default 400) thins the compared positions.
#[test]
#[ignore = "real-tree measurement; reads the package's own sources"]
fn real_tree_incremental_against_fresh() {
    let source = PathBuf::from(std::env::var("NAV_REAL_DIR").unwrap_or_else(|_| ".".to_owned()));
    let every: usize = std::env::var("NAV_SAMPLE_EVERY")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(400);
    let directory = tempfile::tempdir().unwrap();
    let repo = directory.path().join("faculties");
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
                let relative = path.strip_prefix(&source).unwrap();
                let target = repo.join(relative);
                fs::create_dir_all(target.parent().unwrap()).unwrap();
                fs::write(target, fs::read(&path).unwrap()).unwrap();
            }
        }
    }
    code_git::initialize(&repo);

    let piles = [
        ("incremental", Pile::new(), false),
        ("fresh", Pile::new(), true),
    ];
    let append = |path: &str, text: &str| {
        let target = repo.join(path);
        let mut body = fs::read_to_string(&target).unwrap();
        body.push_str(text);
        fs::write(target, body).unwrap();
    };
    let commit_all = |message: &str| {
        let git = git2::Repository::open(&repo).unwrap();
        let mut index = git.index().unwrap();
        index
            .add_all(["."], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = git.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = git.head().unwrap().peel_to_commit().unwrap();
        let signature = git2::Signature::new(
            "fixture",
            "fixture@example.invalid",
            &git2::Time::new(7200, 0),
        )
        .unwrap();
        git.commit(
            Some("HEAD"),
            &signature,
            &signature,
            message,
            &tree,
            &[&parent],
        )
        .unwrap();
    };

    let mut steps: Vec<(&str, Box<dyn Fn()>)> = Vec::new();
    steps.push(("first scan", Box::new(|| {})));
    steps.push(("identical re-ingest", Box::new(|| {})));
    steps.push((
        "new commit, Rust unchanged (a toml comment)",
        Box::new(|| {
            append("Cargo.toml", "\n# step\n");
            commit_all("toml only");
        }),
    ));
    steps.push((
        "leaf comment (src/code/navigate/render.rs)",
        Box::new(|| append("src/code/navigate/render.rs", "\n// an edit\n")),
    ));
    steps.push((
        "root comment (src/lib.rs)",
        Box::new(|| append("src/lib.rs", "\n// an edit at the root\n")),
    ));
    steps.push((
        "body edit in a widely imported file (src/code/operations.rs)",
        Box::new(|| {
            append(
                "src/code/operations.rs",
                "\nfn zilis_body_probe() -> u8 {\n    1\n}\n",
            )
        }),
    ));
    steps.push((
        "new declaration at the crate root (src/lib.rs)",
        Box::new(|| append("src/lib.rs", "\npub fn zilis_root_probe() {}\n")),
    ));

    let size = |pile: &Pile| fs::metadata(&pile.pile).unwrap().len();
    let mut last_commit = String::new();
    for (label, edit) in &steps {
        edit();
        for (name, pile, fresh) in &piles {
            let before = size(pile);
            let started = std::time::Instant::now();
            let row = pile.ingest(&repo, *fresh);
            let total = started.elapsed();
            let growth = size(pile) - before;
            last_commit = row.commit.clone();
            match &row.binding_pass {
                Some(pass) => println!(
                    "{label} [{name}]: ingest {total:.2?}, walk {:.2?}, resolution {:.2?}; {} answered: {} resolved, {} own reused, {} cross-file reused; facts rechecked {} held / {} not; pile +{growth} bytes",
                    pass.parse,
                    pass.resolve,
                    pass.stored,
                    pass.fresh,
                    pass.reused_own,
                    pass.reused_bindings,
                    pass.facts_rechecked.0,
                    pass.facts_rechecked.1,
                ),
                None => println!(
                    "{label} [{name}]: ingest {total:.2?}, no binding pass (scan already resolved); pile +{growth} bytes"
                ),
            }
        }
    }

    // The final revision is the uncommitted worktree; compare the two piles
    // there, at every `every`-th occurrence the parser finds.
    let mut files: BTreeMap<&'static str, String> = BTreeMap::new();
    let mut stack = vec![repo.clone()];
    let mut owned: Vec<(String, String)> = Vec::new();
    while let Some(dir) = stack.pop() {
        for entry in fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if path.is_dir() {
                if !name.starts_with('.') {
                    stack.push(path);
                }
            } else if name.ends_with(".rs") {
                let relative = path
                    .strip_prefix(&repo)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned();
                owned.push((relative, fs::read_to_string(&path).unwrap()));
            }
        }
    }
    for (path, text) in owned {
        files.insert(Box::leak(path.into_boxed_str()), text);
    }
    let all = positions(&files);
    let sample: Vec<Selection> = all.iter().step_by(every.max(1)).cloned().collect();
    let filter = Filter {
        kind: None,
        repo: Some("faculties".to_owned()),
        revision: Revision::parse(Some(&format!("faculties@{last_commit}"))),
    };
    let before = RESOLUTIONS.load(Ordering::SeqCst);
    let started = std::time::Instant::now();
    let mut seen: Vec<BTreeMap<String, String>> = Vec::new();
    for (_, pile, _) in &piles {
        let code = pile.code();
        seen.push(
            sample
                .iter()
                .map(|selection| {
                    let key = format!("{}:{}:{}", selection.path, selection.line, selection.column);
                    (key, observe(&code, selection, &filter, None))
                })
                .collect(),
        );
    }
    assert_eq!(
        RESOLUTIONS.load(Ordering::SeqCst),
        before,
        "a query resolved"
    );
    let answered = seen[0]
        .values()
        .filter(|text| text.contains("\nanswer "))
        .count();
    let differing = differences(&seen[0], &seen[1]);
    println!(
        "compared {} of {} positions ({answered} with a stored answer) in {:.2?}: {} differ",
        sample.len(),
        all.len(),
        started.elapsed(),
        differing.len()
    );
    assert!(answered > 0, "the sample reached no stored answer");
    assert!(
        differing.is_empty(),
        "incremental and fresh piles differ:\n{}",
        differing
            .iter()
            .take(5)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n\n")
    );
}

/// The mechanical test of "derived ids are opaque", made concrete: a
/// catalogue whose unit, occurrence and resolution ids could not have come
/// from their cores still lets the next ingest reuse its work.
///
/// One pile is built by the ordinary ingest of the base revision. Another is
/// built from the same staged facts, every unit, occurrence and resolution
/// renamed to a fresh `genid` wherever it appears, as subject or as value.
/// The next revision (a comment in `src/hub.rs`) is then ingested into both.
/// Reuse must not depend on which ids the catalogue happens to use: the
/// opaque pile parses only the changed files, reuses exactly what the
/// ordinary one reuses, and answers `code def` and `code refs` the same.
#[test]
fn reuse_finds_stored_work_by_its_facts_not_by_rebuilt_ids() {
    use faculties::code::{self as catalogue, extract, ingest::CodeImportWriter};
    use faculties::schemas::code::{Language, KIND_OCCURRENCE, KIND_RESOLUTION, KIND_UNIT};
    use std::collections::HashMap;
    use triblespace::core::metadata;
    use triblespace::core::trible::Trible;
    use triblespace::prelude::*;

    let revisions = revisions();
    let (_, base) = &revisions[0];
    let (label, next) = &revisions[3];
    let base_checkout = checkout(0, base);
    let next_checkout = checkout(3, next);

    // The ordinary history: base, then the next revision.
    let ordinary = crate::Pile::new();
    let base_row = ordinary.ingest(&base_checkout.repo, false);
    let ordinary_row = ordinary.ingest(&next_checkout.repo, false);
    let ordinary_pass = ordinary_row.binding_pass.clone().unwrap();

    // The base revision's catalogue, staged as the ingest stages it.
    let mut staged = Fragment::empty();
    let scan_core = catalogue::scan_core(
        staged.put::<blobencodings::UTF8String, _>(base_row.repo.clone()),
        staged.put::<blobencodings::UTF8String, _>(base_row.commit.clone()),
    );
    let scan = scan_core.root().unwrap();
    staged += scan_core;
    let mut sources: Vec<(String, Vec<u8>)> = base
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.clone().into_bytes()))
        .collect();
    sources.push(("STEP.txt".to_owned(), b"0\n".to_vec()));
    sources.retain(|(path, _)| Language::of_path(path).is_some());
    sources.sort();
    let mut units = HashMap::new();
    for (path, bytes) in &sources {
        let language = Language::of_path(path).unwrap();
        let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
        let (fragment, unit) =
            catalogue::unit_fragment(&base_row.repo, path, language, bytes, &extracted);
        staged += fragment;
        staged += catalogue::scan_holds(scan, unit);
        units.insert(path.clone(), unit);
    }
    catalogue::navigate::store::stage_scan(
        scan,
        &sources,
        &units,
        &catalogue::navigate::store::Fresh,
        |fragment| {
            staged += fragment;
            Ok(())
        },
    )
    .unwrap();

    // Every unit, occurrence and resolution gets a fresh id.
    let (_, facts, metafacts, blobs) = staged.into_parts();
    let renamed: HashMap<[u8; 16], [u8; 16]> = [KIND_UNIT, KIND_OCCURRENCE, KIND_RESOLUTION]
        .into_iter()
        .flat_map(|kind| {
            find!(entity: Id, pattern!(&facts, [{ ?entity @ metadata::tag: &kind }]))
                .collect::<Vec<_>>()
        })
        .map(|entity| {
            let fresh: Id = *genid();
            (*entity, *fresh)
        })
        .collect();
    let units_renamed = units
        .values()
        .filter(|unit| renamed.contains_key(&***unit))
        .count();
    assert_eq!(units_renamed, units.len(), "every unit is renamed");
    assert!(
        renamed.len() > units.len() + 1,
        "occurrences and the mark are renamed too"
    );
    let mut opaque = TribleSet::new();
    for trible in facts.iter() {
        let mut raw = *trible.as_raw();
        let entity: [u8; 16] = raw[0..16].try_into().unwrap();
        if let Some(fresh) = renamed.get(&entity) {
            raw[0..16].copy_from_slice(fresh);
        }
        let value: [u8; 16] = raw[48..64].try_into().unwrap();
        if raw[32..48] == [0u8; 16] {
            if let Some(fresh) = renamed.get(&value) {
                raw[48..64].copy_from_slice(fresh);
            }
        }
        opaque.insert(&Trible::force_raw(raw).unwrap());
    }

    let renaming = crate::Pile::new();
    let mut writer = CodeImportWriter::open(&renaming.pile, Some(&renaming.key)).unwrap();
    writer
        .stage_fragment(Fragment::from_parts(opaque, metafacts, blobs))
        .unwrap();
    writer.commit_unit().unwrap();
    writer.close(Ok(())).unwrap();

    let opaque_row = renaming.ingest(&next_checkout.repo, false);
    let opaque_pass = opaque_row.binding_pass.clone().unwrap();
    println!(
        "{label}: ordinary parsed {} files, {} resolved, {} own reused, {} cross-file reused, facts rechecked {:?}; opaque parsed {} files, {} resolved, {} own reused, {} cross-file reused, facts rechecked {:?}",
        ordinary_row.files_parsed,
        ordinary_pass.fresh,
        ordinary_pass.reused_own,
        ordinary_pass.reused_bindings,
        ordinary_pass.facts_rechecked,
        opaque_row.files_parsed,
        opaque_pass.fresh,
        opaque_pass.reused_own,
        opaque_pass.reused_bindings,
        opaque_pass.facts_rechecked,
    );
    assert!(ordinary_pass.reused_own > 0 && ordinary_pass.reused_bindings > 0);
    assert_eq!(
        opaque_row.files_parsed, ordinary_row.files_parsed,
        "an unchanged file under an opaque unit id is found, not parsed again"
    );
    assert_eq!(
        (
            opaque_pass.fresh,
            opaque_pass.reused_own,
            opaque_pass.reused_bindings,
            opaque_pass.facts_rechecked
        ),
        (
            ordinary_pass.fresh,
            ordinary_pass.reused_own,
            ordinary_pass.reused_bindings,
            ordinary_pass.facts_rechecked
        ),
        "work stored under opaque ids is reused exactly as work stored under derived ids"
    );

    let seen_ordinary = observations(&ordinary, next, &next_checkout.commit, None);
    let seen_opaque = observations(&renaming, next, &next_checkout.commit, None);
    let differ = differences(&seen_opaque, &seen_ordinary);
    assert!(
        differ.is_empty(),
        "answers over the opaque catalogue differ at {} position(s):\n{}",
        differ.len(),
        differ.join("\n\n")
    );
}

/// Re-ingesting a revision whose scan and ref mark live under opaque (non-derived)
/// ids must find them by their facts, skip re-resolution, write nothing when the
/// ref already points at that scan, and reuse the existing opaque ref mark when
/// the ref later moves back to it.
#[test]
fn reingest_reuses_opaque_scan_and_ref_mark_by_their_facts() {
    use faculties::code::{self as catalogue, extract, ingest::CodeImportWriter};
    use faculties::schemas::code::{
        attrs, Language, KIND_OCCURRENCE, KIND_REF_MARK, KIND_RESOLUTION, KIND_SCAN, KIND_UNIT,
    };
    use std::collections::HashMap;
    use triblespace::core::metadata;
    use triblespace::core::trible::Trible;
    use triblespace::prelude::*;

    let revisions = revisions();
    let (_, base) = &revisions[0];
    let (_, next) = &revisions[3];
    let base_checkout = checkout(0, base);
    let next_checkout = checkout(3, next);

    let mut staged = Fragment::empty();
    let repo_h = staged.put::<blobencodings::UTF8String, _>("nav-demo".to_owned());
    let commit_h = staged.put::<blobencodings::UTF8String, _>(base_checkout.commit.clone());
    let ref_h = staged.put::<blobencodings::UTF8String, _>("main".to_owned());
    let scan_core = catalogue::scan_core(repo_h, commit_h);
    let scan = scan_core.root().unwrap();
    staged += scan_core;
    staged += catalogue::scan_annotation(
        scan,
        faculties::clock::point(hifitime::Epoch::from_unix_seconds(1_700_000_000.0)).unwrap(),
        "commit",
    );
    let mark_core = catalogue::ref_mark_core(scan, ref_h);
    let mark = mark_core.root().unwrap();
    staged += mark_core;
    staged += catalogue::ref_mark_seen(
        mark,
        faculties::clock::point(hifitime::Epoch::from_unix_seconds(1_700_000_001.0)).unwrap(),
    );

    let mut sources: Vec<(String, Vec<u8>)> = base
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.clone().into_bytes()))
        .collect();
    sources.push(("STEP.txt".to_owned(), b"0\n".to_vec()));
    sources.retain(|(path, _)| Language::of_path(path).is_some());
    sources.sort();
    let mut units = HashMap::new();
    for (path, bytes) in &sources {
        let language = Language::of_path(path).unwrap();
        let extracted = extract::extract(&String::from_utf8_lossy(bytes), language);
        let (fragment, unit) =
            catalogue::unit_fragment("nav-demo", path, language, bytes, &extracted);
        staged += fragment;
        staged += catalogue::scan_holds(scan, unit);
        units.insert(path.clone(), unit);
    }
    catalogue::navigate::store::stage_scan(
        scan,
        &sources,
        &units,
        &catalogue::navigate::store::Fresh,
        |fragment| {
            staged += fragment;
            Ok(())
        },
    )
    .unwrap();

    // Rename EVERY scan, ref mark, unit, occurrence, and resolution id to fresh genids.
    let (_, facts, metafacts, blobs) = staged.into_parts();
    let renamed: HashMap<[u8; 16], [u8; 16]> = [
        KIND_SCAN,
        KIND_REF_MARK,
        KIND_UNIT,
        KIND_OCCURRENCE,
        KIND_RESOLUTION,
    ]
    .into_iter()
    .flat_map(|kind| {
        find!(entity: Id, pattern!(&facts, [{ ?entity @ metadata::tag: &kind }]))
            .collect::<Vec<_>>()
    })
    .map(|entity| (*entity, **genid()))
    .collect();
    let opaque_scan = Id::new(renamed[&*scan]).unwrap();
    let opaque_mark = Id::new(renamed[&*mark]).unwrap();

    let mut opaque = TribleSet::new();
    for trible in facts.iter() {
        let mut raw = *trible.as_raw();
        let entity: [u8; 16] = raw[0..16].try_into().unwrap();
        if let Some(fresh) = renamed.get(&entity) {
            raw[0..16].copy_from_slice(fresh);
        }
        let value: [u8; 16] = raw[48..64].try_into().unwrap();
        if raw[32..48] == [0u8; 16] {
            if let Some(fresh) = renamed.get(&value) {
                raw[48..64].copy_from_slice(fresh);
            }
        }
        opaque.insert(&Trible::force_raw(raw).unwrap());
    }

    let pile = crate::Pile::new();
    let mut writer = CodeImportWriter::open(&pile.pile, Some(&pile.key)).unwrap();
    writer
        .stage_fragment(Fragment::from_parts(opaque, metafacts, blobs))
        .unwrap();
    writer.commit_unit().unwrap();
    writer.close(Ok(())).unwrap();

    let ingest_ref = |repo: &Path| -> RepoIngest {
        pile.code()
            .ingest(
                &[repo.to_path_buf()],
                &IngestOptions {
                    refs: vec!["main".to_owned()],
                    ..IngestOptions::default()
                },
            )
            .unwrap()
            .repos
            .into_iter()
            .next()
            .unwrap()
    };

    // 1. Re-ingesting the identical revision on `main` must write nothing and skip resolution.
    let re = ingest_ref(&base_checkout.repo);
    assert_eq!(re.files_parsed, 0, "opaque scan units must be reused");
    assert!(
        re.binding_pass.is_none(),
        "opaque scan resolution mark must be found by scan id, not rebuilt"
    );
    assert_eq!(
        re.commits, 0,
        "re-ingesting an already-marked opaque scan on main must write nothing"
    );

    let count_kind = |kind: Id| -> Vec<Id> {
        let writer = CodeImportWriter::open(&pile.pile, Some(&pile.key)).unwrap();
        let mut ids: Vec<Id> =
            find!(e: Id, pattern!(writer.published(), [{ ?e @ metadata::tag: &kind }])).collect();
        ids.sort();
        ids.dedup();
        writer.close(Ok(())).unwrap();
        ids
    };
    assert_eq!(count_kind(KIND_SCAN), vec![opaque_scan]);
    assert_eq!(count_kind(KIND_REF_MARK), vec![opaque_mark]);

    // 2. Move `main` forward to a new commit, then reset `main` back to base:
    //    must reuse BOTH the opaque scan and its existing opaque ref mark.
    let forward = ingest_ref(&next_checkout.repo);
    assert_eq!(forward.commits, 1);
    assert_eq!(count_kind(KIND_SCAN).len(), 2);
    assert_eq!(count_kind(KIND_REF_MARK).len(), 2);

    let reset = ingest_ref(&base_checkout.repo);
    assert_eq!(reset.files_parsed, 0);
    assert!(reset.binding_pass.is_none());
    assert_eq!(
        reset.commits, 1,
        "resetting main back to the opaque scan stamps one fresh seen time"
    );
    assert_eq!(
        count_kind(KIND_SCAN).len(),
        2,
        "resetting main must not mint a duplicate scan"
    );
    assert_eq!(
        count_kind(KIND_REF_MARK).len(),
        2,
        "resetting main must reuse the existing opaque ref mark"
    );

    // Default `--repo nav-demo` selects the newest `main`, now back on `base_checkout`.
    let def = pile
        .code()
        .definition(
            &Selection::parse("src/caller.rs:6:5").unwrap(),
            &Filter {
                repo: Some("nav-demo".to_owned()),
                ..Filter::default()
            },
        )
        .unwrap();
    assert_eq!(def.scan.id, opaque_scan);
    assert_eq!(def.scan.commit, base_checkout.commit);
    let _ = attrs::scan;
}

/// When two distinct stored occurrences cover the same source position in a unit:
/// - conflicting bindings surface every answer and refuse a single declaration;
/// - agreeing bindings keep one unambiguous declaration and deterministic refs.
#[test]
fn multiple_occurrences_at_one_position_surface_both_answers_and_preserve_refs() {
    use faculties::code::{self as catalogue, ingest::CodeImportWriter};
    use faculties::schemas::code::{attrs, KIND_OCCURRENCE};
    use triblespace::core::metadata;
    use triblespace::prelude::*;

    let revisions = revisions();
    let (_, base) = &revisions[0];
    let base_checkout = checkout(0, base);
    let sel_call = Selection::parse("src/caller.rs:6:5").unwrap();
    let sel_beta_def = Selection::parse("src/beta.rs:1:8").unwrap();
    let filter = at(&base_checkout.commit);

    // Case A: conflicting second occurrence at src/caller.rs:6:5 pointing to beta::helper.
    {
        let pile = crate::Pile::new();
        let _ = pile.ingest(&base_checkout.repo, false);
        let original = pile.code().definition(&sel_call, &filter).unwrap();
        let alpha_decl = original
            .declaration()
            .expect("original binds to alpha::helper")
            .clone();
        let beta_decl = pile
            .code()
            .definition(&sel_beta_def, &filter)
            .unwrap()
            .declaration()
            .expect("beta::helper declaration")
            .clone();
        assert_ne!(alpha_decl.id, beta_decl.id);

        let orig_occ = original.spot.expect("original spot").id;
        let mut writer = CodeImportWriter::open(&pile.pile, Some(&pile.key)).unwrap();
        let (unit, range, role, spelling) = find!(
            (u: Id, r: catalogue::SpanValue, role: catalogue::TextHandle, s: catalogue::TextHandle),
            pattern!(writer.published(), [{ orig_occ @
                attrs::unit: ?u,
                attrs::source_range: ?r,
                attrs::role: ?role,
                attrs::mentions: ?s,
            }])
        )
        .next()
        .expect("original occurrence facts");

        let extra_occ = genid();
        let extra = entity! { &extra_occ @
            metadata::tag: &KIND_OCCURRENCE,
            attrs::unit: &unit,
            attrs::source_range: range,
            attrs::role: role,
            attrs::mentions: spelling,
            attrs::binds: &beta_decl.id,
        };
        writer.stage_fragment(extra).unwrap();
        writer.commit_unit().unwrap();
        writer.close(Ok(())).unwrap();

        let def = pile.code().definition(&sel_call, &filter).unwrap();
        let decl_ids: std::collections::BTreeSet<Id> = def
            .answers
            .iter()
            .filter_map(|a| match &a.bound {
                Bound::Declaration(d) => Some(d.id),
                Bound::Unresolved(_) => None,
            })
            .collect();
        assert_eq!(
            decl_ids,
            std::collections::BTreeSet::from([alpha_decl.id, beta_decl.id]),
            "conflicting stored occurrences at one position must both appear in def answers"
        );
        assert!(
            def.declaration().is_none(),
            "conflicting declarations at one position must not silently pick one winner"
        );

        let refs = pile.code().references(&sel_call, &filter).unwrap();
        assert!(
            refs.references.is_empty(),
            "refs must refuse to pick one declaration when occurrences at the position conflict"
        );
        assert_eq!(refs.definition.answers.len(), def.answers.len());
    }

    // Case B: agreeing second occurrence at src/caller.rs:6:5 pointing to alpha::helper.
    {
        let pile = crate::Pile::new();
        let _ = pile.ingest(&base_checkout.repo, false);
        let original = pile.code().definition(&sel_call, &filter).unwrap();
        let alpha_decl = original
            .declaration()
            .expect("original binds to alpha::helper")
            .clone();
        let orig_occ = original.spot.expect("original spot").id;

        let mut writer = CodeImportWriter::open(&pile.pile, Some(&pile.key)).unwrap();
        let (unit, range, role, spelling) = find!(
            (u: Id, r: catalogue::SpanValue, role: catalogue::TextHandle, s: catalogue::TextHandle),
            pattern!(writer.published(), [{ orig_occ @
                attrs::unit: ?u,
                attrs::source_range: ?r,
                attrs::role: ?role,
                attrs::mentions: ?s,
            }])
        )
        .next()
        .expect("original occurrence facts");

        let extra_occ = genid();
        let extra = entity! { &extra_occ @
            metadata::tag: &KIND_OCCURRENCE,
            attrs::unit: &unit,
            attrs::source_range: range,
            attrs::role: role,
            attrs::mentions: spelling,
            attrs::binds: &alpha_decl.id,
        };
        writer.stage_fragment(extra).unwrap();
        writer.commit_unit().unwrap();
        writer.close(Ok(())).unwrap();

        let def = pile.code().definition(&sel_call, &filter).unwrap();
        assert_eq!(
            def.declaration().map(|d| d.id),
            Some(alpha_decl.id),
            "agreeing occurrences at one position keep one unambiguous declaration"
        );
        let refs = pile.code().references(&sel_call, &filter).unwrap();
        let ref_ids: std::collections::BTreeSet<Id> =
            refs.references.iter().map(|r| r.spot.id).collect();
        assert!(
            ref_ids.contains(&orig_occ) && ref_ids.contains(&*extra_occ),
            "refs must include both distinct agreeing occurrences at the position"
        );
    }
}

#[test]
fn parallel_thread_resolution_does_not_perturb_query_count() {
    let files = base();
    let checkout = checkout(0, &files);
    let pile = Pile::new();
    pile.ingest(&checkout.repo, false);

    // Positive control: resolving on this thread moves this thread's count.
    let mut local_sources: std::collections::HashMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.clone()))
        .collect();
    let mut local_resolver = Resolver::new(&mut local_sources);
    let local_occs = local_resolver.occurrences("src/caller.rs").unwrap();
    assert!(!local_occs.is_empty());
    let local_before = RESOLUTIONS.load(Ordering::SeqCst);
    let _ = local_resolver.resolve(&local_occs[0]);
    assert!(
        RESOLUTIONS.load(Ordering::SeqCst) > local_before,
        "local resolve must advance the counter"
    );

    // Regression: resolving on a sibling thread during our query must not move
    // our thread's resolution count (goal 29f85bad).
    let start_query = std::sync::Arc::new(std::sync::Barrier::new(2));
    let done_resolve = std::sync::Arc::new(std::sync::Barrier::new(2));
    let bg_start = std::sync::Arc::clone(&start_query);
    let bg_done = std::sync::Arc::clone(&done_resolve);
    let bg_files: std::collections::HashMap<String, String> = files
        .iter()
        .map(|(path, text)| ((*path).to_owned(), text.clone()))
        .collect();
    let handle = std::thread::spawn(move || {
        let mut sources = bg_files;
        let mut resolver = Resolver::new(&mut sources);
        let occs = resolver.occurrences("src/caller.rs").unwrap();
        bg_start.wait();
        for occ in &occs {
            let _ = resolver.resolve(occ);
        }
        bg_done.wait();
    });

    let before = RESOLUTIONS.load(Ordering::SeqCst);
    start_query.wait();
    let seen = observations(&pile, &files, &checkout.commit, None);
    done_resolve.wait();
    let after = RESOLUTIONS.load(Ordering::SeqCst);
    handle.join().unwrap();

    assert!(!seen.is_empty());
    assert_eq!(
        after, before,
        "concurrent resolution on another thread perturbed this thread's query resolution count"
    );
}
