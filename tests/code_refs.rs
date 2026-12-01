//! Which scan answers by default, once lane commits are catalogued too.
//!
//! A scan can be marked with the refs it was catalogued for (`main`, `lane/x`).
//! The mark annotates the scan and never enters its identity, so one commit
//! on `main` and on a lane is one scan. The default view is the scan most
//! recently marked `main`, so a zooid committing on its lane does not become
//! everyone's answer; `ref:<name>` asks for a lane explicitly.

use std::fs;
use std::path::{Path, PathBuf};

#[path = "support/code_git.rs"]
mod code_git;

use faculties::code::operations::{Code, Filter, IngestOptions, Revision, ScanSummary};
use faculties::code::render;
use faculties::out::{Out, Part};
use faculties::storage::initialize_signer;

const REPO: &str = "ref-fixture";

struct Fixture {
    _directory: tempfile::TempDir,
    repo: PathBuf,
    pile: PathBuf,
    key: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join(REPO);
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/lib.rs"), "pub fn on_main() {}\n").unwrap();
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

    fn head(&self) -> String {
        head(&self.repo)
    }

    /// Commit one more file on top of HEAD and return the new commit.
    fn commit_file(&self, path: &str, content: &str) -> String {
        fs::write(self.repo.join(path), content).unwrap();
        let repo = git2::Repository::open(&self.repo).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new(path)).unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        let signature = git2::Signature::new(
            "fixture",
            "fixture@example.invalid",
            &git2::Time::new(7200, 0),
        )
        .unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "more",
            &tree,
            &[&parent],
        )
        .unwrap()
        .to_string()
    }

    fn ingest(&self, commit: &str, refs: &[&str]) {
        self.code()
            .ingest(
                &[self.repo.clone()],
                &IngestOptions {
                    commit: Some(commit.to_owned()),
                    refs: refs.iter().map(|name| (*name).to_owned()).collect(),
                    dry_run: false,
                    ..IngestOptions::default()
                },
            )
            .expect("ingest the fixture repository");
    }

    fn scans(&self, revision: Revision) -> Vec<ScanSummary> {
        self.code()
            .stats(&Filter {
                revision,
                ..Filter::default()
            })
            .unwrap()
            .provenance
            .scans
    }

    fn default_commit(&self) -> String {
        let scans = self.scans(Revision::Latest);
        assert_eq!(scans.len(), 1, "{scans:?}");
        scans[0].commit.clone()
    }

    fn finds(&self, name: &str, revision: Revision) -> usize {
        self.code()
            .find(
                name,
                &Filter {
                    revision,
                    ..Filter::default()
                },
            )
            .unwrap()
            .hits
            .len()
    }

    fn pile_len(&self) -> u64 {
        fs::metadata(&self.pile).unwrap().len()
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

fn selector(raw: &str) -> Revision {
    Revision::Selector(raw.to_owned())
}

#[test]
fn a_lane_scan_observed_after_the_main_scan_does_not_change_the_default() {
    let fixture = Fixture::new();
    let main = fixture.head();
    fixture.ingest(&main, &["main"]);
    let lane = fixture.commit_file("src/lane.rs", "pub fn lane_only() {}\n");
    fixture.ingest(&lane, &["lane/x"]);

    assert_eq!(fixture.default_commit(), main);
    assert_eq!(fixture.finds("lane_only", Revision::Latest), 0);
    assert_eq!(fixture.finds("on_main", Revision::Latest), 1);

    let shown = collect(|out| {
        render::provenance(
            &fixture.code().stats(&Filter::default()).unwrap().provenance,
            out,
        )
    });
    assert!(shown.contains("(main)"), "{shown}");
}

#[test]
fn a_ref_selector_answers_from_the_scan_catalogued_for_that_ref() {
    let fixture = Fixture::new();
    let main = fixture.head();
    fixture.ingest(&main, &["main"]);
    let lane = fixture.commit_file("src/lane.rs", "pub fn lane_only() {}\n");
    fixture.ingest(&lane, &["lane/x"]);

    for raw in [format!("{REPO}@ref:lane/x"), "ref:lane/x".to_owned()] {
        let scans = fixture.scans(selector(&raw));
        assert_eq!(scans.len(), 1, "{raw}: {scans:?}");
        assert_eq!(scans[0].commit, lane, "{raw}");
        assert_eq!(fixture.finds("lane_only", selector(&raw)), 1, "{raw}");
    }
    assert_eq!(
        fixture.scans(selector(&format!("{REPO}@ref:main")))[0].commit,
        main
    );
    assert!(fixture.scans(selector("ref:lane/nope")).is_empty());
}

#[test]
fn the_same_commit_under_main_and_a_lane_is_one_scan_with_both_refs() {
    let fixture = Fixture::new();
    let commit = fixture.head();
    fixture.ingest(&commit, &["main"]);
    fixture.ingest(&commit, &["lane/y"]);

    let main = fixture.scans(selector("ref:main"));
    let lane = fixture.scans(selector("ref:lane/y"));
    assert_eq!(main.len(), 1);
    assert_eq!(lane.len(), 1);
    assert_eq!(main[0].id, lane[0].id, "one commit is one scan");
    assert_eq!(main[0].refs, vec!["lane/y".to_owned(), "main".to_owned()]);

    let all = fixture.scans(selector(&commit[..8]));
    assert_eq!(all.len(), 1, "{all:?}");

    // Re-ingesting the scan that is already the newest `main` writes nothing.
    let before = fixture.pile_len();
    fixture.ingest(&commit, &["main"]);
    assert_eq!(fixture.pile_len(), before);
}

#[test]
fn a_fast_forward_onto_a_lane_commit_makes_that_commit_main() {
    let fixture = Fixture::new();
    let first = fixture.head();
    let lane = fixture.commit_file("src/lane.rs", "pub fn lane_only() {}\n");
    // The lane commit is seen first, under its lane, before main is scanned.
    fixture.ingest(&lane, &["lane/x"]);
    fixture.ingest(&first, &["main"]);
    assert_eq!(fixture.default_commit(), first);

    // Main fast-forwards to the lane commit, already known as a scan.
    fixture.ingest(&lane, &["main"]);
    assert_eq!(fixture.default_commit(), lane);
    assert_eq!(fixture.finds("lane_only", Revision::Latest), 1);
}

#[test]
fn a_reset_back_to_an_older_marked_commit_makes_it_main_again() {
    let fixture = Fixture::new();
    let first = fixture.head();
    fixture.ingest(&first, &["main"]);
    let second = fixture.commit_file("src/later.rs", "pub fn later() {}\n");
    fixture.ingest(&second, &["main"]);
    assert_eq!(fixture.default_commit(), second);

    fixture.ingest(&first, &["main"]);
    assert_eq!(fixture.default_commit(), first);
    assert_eq!(fixture.finds("later", Revision::Latest), 0);

    let before = fixture.pile_len();
    fixture.ingest(&first, &["main"]);
    assert_eq!(
        fixture.pile_len(),
        before,
        "an unchanged main writes nothing"
    );
}

#[test]
fn a_repository_with_no_main_scan_falls_back_to_its_newest_scan_and_says_so() {
    let fixture = Fixture::new();
    let first = fixture.head();
    fixture.ingest(&first, &[]);
    let lane = fixture.commit_file("src/lane.rs", "pub fn lane_only() {}\n");
    fixture.ingest(&lane, &["lane/x"]);

    let scans = fixture.scans(Revision::Latest);
    assert_eq!(scans.len(), 1);
    assert_eq!(scans[0].commit, lane);
    let why = scans[0].chosen_as.clone().unwrap_or_default();
    assert!(why.contains("no scan") && why.contains("main"), "{why}");

    let shown = collect(|out| {
        render::provenance(
            &fixture.code().stats(&Filter::default()).unwrap().provenance,
            out,
        )
    });
    assert!(shown.contains("no scan"), "{shown}");
}

#[test]
fn commit_prefix_and_worktree_selectors_are_unchanged_by_refs() {
    let fixture = Fixture::new();
    let first = fixture.head();
    fixture.ingest(&first, &["main"]);
    let second = fixture.commit_file("src/later.rs", "pub fn later() {}\n");
    fixture.ingest(&second, &["lane/x"]);

    let at_first = fixture.scans(selector(&first[..10]));
    assert_eq!(at_first.len(), 1);
    assert_eq!(at_first[0].commit, first);
    let at_second = fixture.scans(selector(&format!("{REPO}@{}", &second[..10])));
    assert_eq!(at_second.len(), 1);
    assert_eq!(at_second[0].commit, second);

    // A dirty working tree is still its own `worktree` scan.
    fs::write(
        fixture.repo.join("src/lib.rs"),
        "pub fn on_main() {}\npub fn dirty() {}\n",
    )
    .unwrap();
    fixture
        .code()
        .ingest(&[fixture.repo.clone()], &IngestOptions::default())
        .unwrap();
    let worktree = fixture.scans(Revision::Worktree);
    assert_eq!(worktree.len(), 1);
    assert!(worktree[0].commit.starts_with("worktree:"));
    assert_eq!(fixture.default_commit(), first);
}
