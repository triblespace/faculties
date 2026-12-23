//! One fixture, three surfaces: the Rust operations, the CLI grammar, and the
//! MCP adapter must answer the same question the same way.
//!
//! Env hygiene is mandatory and not decoration. On 2026-09-13 inherited live
//! descriptors caused 226 unrelated fixture failures, so every ambient
//! collection override, key, pile and endpoint is removed before a fixture runs.

use std::fs;
use std::path::PathBuf;

#[path = "support/code_git.rs"]
mod code_git;

use anybytes::Bytes;
use faculties::code::mcp;
use faculties::code::operations::{Code, Filter, IngestOptions};
use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::storage::initialize_signer;

const SOURCE: &str = r#"//! A fixture module.
use cubecl::wgpu::WgpuRuntime;

/// One integration step of the force-directed layout, on GPU.
pub fn force_step_kernel(n: u8) -> u8 {
    n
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
        // Ambient deployment state must never reach a fixture.
        for variable in [
            "DRIVE_ENDPOINT",
            "DRIVE_KEY",
            "TRIBLESPACE_COLLECTION_CODE",
            "TRIBLESPACE_KEY",
            "PILE",
        ] {
            std::env::remove_var(variable);
        }
        std::env::set_var("PERSONA", "ambient-not-a-target");

        let directory = tempfile::tempdir().unwrap();
        let repo = directory.path().join("fixture-repo");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::write(repo.join("src/lattice.rs"), SOURCE).unwrap();
        code_git::initialize(&repo);

        let pile = directory.path().join("code.pile");
        let key = directory.path().join("code.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();

        let fixture = Self {
            _directory: directory,
            repo,
            pile,
            key,
        };
        fixture
            .operations()
            .ingest(&[fixture.repo.clone()], &IngestOptions::default())
            .unwrap();
        fixture
    }

    fn operations(&self) -> Code {
        Code::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn adapter(&self) -> mcp::Code {
        mcp::Code::new(self.pile.clone(), Some(self.key.clone()))
    }
}

fn render_to_string(render: impl FnOnce(&mut Out<'_>) -> anyhow::Result<()>) -> String {
    let mut text = String::new();
    {
        let mut emit = |part: Part| {
            if let Part::Text { text: part } = part {
                text.push_str(&part);
            }
            Ok(())
        };
        let mut out = Out::new(&mut emit);
        render(&mut out).unwrap();
    }
    text
}

#[test]
fn the_mcp_and_the_rust_api_answer_the_same_question() {
    let fixture = Fixture::new();
    let native = fixture
        .operations()
        .find("force_step_kernel", &Filter::default())
        .unwrap();
    assert_eq!(native.hits.len(), 1);

    let adapter = fixture.adapter();
    let rendered = render_to_string(|out| {
        adapter.call(
            "code_find",
            Bytes::from_source(br#"{"name":"force_step_kernel"}"#.to_vec()),
            out,
        )
    });
    assert!(rendered.contains("force_step_kernel"), "{rendered}");
    assert!(rendered.contains("src/lattice.rs"), "{rendered}");
    // Every read carries the revisions it was true at.
    assert!(rendered.contains("searched"), "{rendered}");
    assert!(rendered.contains("extractor rust-syn-v2"), "{rendered}");
}

#[test]
fn the_mcp_adapter_answers_through_the_same_operations() {
    let fixture = Fixture::new();
    let adapter = fixture.adapter();
    let rendered = render_to_string(|out| {
        adapter.call(
            "code_find",
            Bytes::from_source(br#"{"name":"force_step_kernel"}"#.to_vec()),
            out,
        )
    });
    assert!(rendered.contains("src/lattice.rs"), "{rendered}");
    assert!(rendered.contains("searched"), "{rendered}");
}

#[test]
fn an_absence_is_the_same_verdict_on_mcp() {
    let fixture = Fixture::new();
    let adapter = fixture.adapter();
    let mcp_text = render_to_string(|out| {
        adapter.call(
            "code_find",
            Bytes::from_source(br#"{"name":"LearnerBuilder"}"#.to_vec()),
            out,
        )
    });
    assert!(mcp_text.contains("ABSENT"), "{mcp_text}");
}

#[test]
fn an_mcp_tool_refuses_an_argument_it_does_not_model() {
    let fixture = Fixture::new();
    let adapter = fixture.adapter();
    let mut sink = |_: Part| Ok(());
    let mut out = Out::new(&mut sink);
    let error = adapter
        .call(
            "code_find",
            Bytes::from_source(br#"{"name":"f","nonsense":true}"#.to_vec()),
            &mut out,
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("nonsense"),
        "unexpected error: {error:#}"
    );
}

#[test]
fn the_adapter_declares_one_tool_per_verb() {
    let fixture = Fixture::new();
    assert_eq!(fixture.adapter().tools().len(), 16);
}

#[test]
fn named_revision_ingest_uses_native_git_on_mcp() {
    let fixture = Fixture::new();
    let dir = fixture.repo.to_str().unwrap();
    let arguments = serde_json::to_vec(&serde_json::json!({
        "dirs": [dir], "commit": "HEAD", "dry_run": true,
    }))
    .unwrap();
    let mcp_text = render_to_string(|out| {
        fixture
            .adapter()
            .call("code_ingest", Bytes::from_source(arguments), out)
    });
    assert!(!mcp_text.is_empty());
}

#[test]
fn history_uses_native_git_on_mcp() {
    let fixture = Fixture::new();
    let dir = fixture.repo.to_str().unwrap();
    let arguments = serde_json::to_vec(&serde_json::json!({
        "identifier": "force_step_kernel", "dirs": [dir],
    }))
    .unwrap();
    let mcp_text = render_to_string(|out| {
        fixture
            .adapter()
            .call("code_blame", Bytes::from_source(arguments), out)
    });
    assert!(mcp_text.contains("src/lattice.rs"), "{mcp_text}");
    assert!(mcp_text.contains("fixture"), "{mcp_text}");
}

#[test]
fn show_recovers_the_selected_source_after_replacement() {
    let fixture = Fixture::new();
    let code = fixture.operations();
    let name = "force_step_kernel";
    let old = code.show(name, true).unwrap();
    let scan = &old.provenance.scans[0];
    let id = format!("{:x}", old.hit.item);
    fs::write(
        fixture.repo.join("src/lattice.rs"),
        SOURCE.replace("    n\n", "    0\n"),
    )
    .unwrap();
    code.ingest(
        std::slice::from_ref(&fixture.repo),
        &IngestOptions {
            refs: vec!["main".into()],
            ..Default::default()
        },
    )
    .unwrap();
    fs::remove_dir_all(&fixture.repo).unwrap();
    assert!(code
        .show(name, true)
        .unwrap()
        .source
        .unwrap()
        .contains("    0"));
    assert!(code.show(&id, true).is_err());
    for selector in [name, id.as_str()] {
        let args = serde_json::to_vec(&serde_json::json!({
            "selector": selector, "source": true, "repo": scan.repo, "at": scan.commit,
        }))
        .unwrap();
        let mcp_text = render_to_string(|out| {
            fixture
                .adapter()
                .call("code_show", Bytes::from_source(args), out)
        });
        assert!(mcp_text.contains("    n\n"), "{mcp_text}");
        assert!(mcp_text.contains(&id), "{mcp_text}");
    }
}

#[test]
fn lean_items_ingest_query_and_recover_across_revisions() {
    const LEAN_V1: &str = r#"/-!
Native Lean ordering module.
-/
import Init.Data.List

namespace Goals

/-- Keep rows in original order. -/
@[export goals_order]
def orderRows (xs : List Nat) : List Nat :=
  xs

theorem order_preserves_len (xs : List Nat) : (orderRows xs).length = xs.length := by
  rfl

end Goals
"#;
    const LEAN_V2: &str = r#"import Init.Data.List

namespace Goals

@[export goals_order]
def orderRows (xs : List Nat) : List Nat :=
  xs.reverse

end Goals
"#;

    let commit_all = |dir: &std::path::Path, msg: &str, time: i64| {
        let repo = git2::Repository::open(dir).unwrap();
        let mut index = repo.index().unwrap();
        index
            .add_all(["."], git2::IndexAddOption::DEFAULT, None)
            .unwrap();
        index.write().unwrap();
        let tree = repo.find_tree(index.write_tree().unwrap()).unwrap();
        let sig = git2::Signature::new(
            "fixture",
            "fixture@example.invalid",
            &git2::Time::new(time, 0),
        )
        .unwrap();
        let parent = repo.head().unwrap().peel_to_commit().unwrap();
        repo.commit(Some("HEAD"), &sig, &sig, msg, &tree, &[&parent])
            .unwrap();
    };

    let fixture = Fixture::new();
    let code = fixture.operations();
    fs::create_dir_all(fixture.repo.join("goals")).unwrap();
    fs::write(fixture.repo.join("goals/Order.lean"), LEAN_V1).unwrap();
    commit_all(&fixture.repo, "lean v1", 3700);
    code.ingest(
        std::slice::from_ref(&fixture.repo),
        &IngestOptions {
            refs: vec!["main".into()],
            ..Default::default()
        },
    )
    .unwrap();

    // `find` sees native Lean declarations directly with `language == Lean`.
    for (name, expected_kind) in [
        ("Goals", faculties::schemas::code::ItemKind::Mod),
        ("orderRows", faculties::schemas::code::ItemKind::Fn),
        (
            "order_preserves_len",
            faculties::schemas::code::ItemKind::Fn,
        ),
    ] {
        let found = code.find(name, &Filter::default()).unwrap();
        assert!(
            found.hits.iter().any(|hit| {
                hit.name.as_deref() == Some(name)
                    && hit.kind.as_deref() == Some(expected_kind.name())
                    && hit.path == "goals/Order.lean"
            }),
            "missing Lean item {name}: {:?}",
            found.hits
        );
    }

    // `uses` finds the theorem referencing `orderRows`.
    let uses = code.uses("orderRows", &Filter::default()).unwrap();
    assert!(
        uses.hits
            .iter()
            .any(|hit| hit.name.as_deref() == Some("order_preserves_len")),
        "expected order_preserves_len to reference orderRows: {:?}",
        uses.hits
    );

    // Capture exact historical revision + item ID before replacing `goals/Order.lean`.
    let old = code.show("orderRows", true).unwrap();
    let old_source = old.source.as_deref().unwrap();
    assert!(old_source.contains("@[export goals_order]"), "{old_source}");
    assert!(old_source.contains("def orderRows"), "{old_source}");
    assert!(!old_source.contains("xs.reverse"), "{old_source}");
    let scan = &old.provenance.scans[0];
    let old_id = format!("{:x}", old.hit.item);

    // Replace with v2, commit, ingest, and delete the working tree completely.
    fs::write(fixture.repo.join("goals/Order.lean"), LEAN_V2).unwrap();
    commit_all(&fixture.repo, "lean v2", 3800);
    code.ingest(
        std::slice::from_ref(&fixture.repo),
        &IngestOptions {
            refs: vec!["main".into()],
            ..Default::default()
        },
    )
    .unwrap();
    fs::remove_dir_all(&fixture.repo).unwrap();

    // Default `show` sees v2; old item ID is absent from the latest scan.
    let latest = code.show("orderRows", true).unwrap();
    assert!(latest.source.as_deref().unwrap().contains("xs.reverse"));
    assert!(code.show(&old_id, true).is_err());

    // Historical `show --at <old_commit>` recovers exact v1 Lean source on MCP.
    for selector in ["orderRows", old_id.as_str()] {
        let args = serde_json::to_vec(&serde_json::json!({
            "selector": selector, "source": true, "repo": scan.repo, "at": scan.commit,
        }))
        .unwrap();
        let mcp_text = render_to_string(|out| {
            fixture
                .adapter()
                .call("code_show", Bytes::from_source(args), out)
        });
        assert!(mcp_text.contains("@[export goals_order]"), "{mcp_text}");
        assert!(mcp_text.contains(&old_id), "{mcp_text}");
        assert!(!mcp_text.contains("xs.reverse"), "{mcp_text}");
    }
}

fn tool(fixture: &Fixture, name: &str, args: serde_json::Value) -> String {
    use faculties::mcp::catalog::{Catalog, Config};
    let mut config = Config::new(fixture.pile.clone());
    config.key = Some(fixture.key.clone());
    let catalog = Catalog::new(config);
    let response = catalog
        .invoke(
            name,
            Bytes::from_source(serde_json::to_vec(&args).unwrap()),
            Default::default(),
            &std::sync::atomic::AtomicBool::new(false),
        )
        .unwrap();
    catalog.close().unwrap();
    let mut answer = String::new();
    for part in response.parts {
        if let Part::Text { text } = part {
            answer.push_str(&text);
        }
    }
    assert!(!response.is_error, "{answer}");
    answer
}

// Build trees without checking them out. All commits have the same timestamp.
fn revision(repo: &git2::Repository, files: &[(&str, &str)], parents: &[git2::Oid]) -> git2::Oid {
    let mut tree = repo.treebuilder(None).unwrap();
    for (path, body) in files {
        tree.insert(*path, repo.blob(body.as_bytes()).unwrap(), 0o100644)
            .unwrap();
    }
    let tree = repo.find_tree(tree.write().unwrap()).unwrap();
    let sig = git2::Signature::new("tester", "t@example.invalid", &git2::Time::new(1, 0)).unwrap();
    let commits: Vec<_> = parents
        .iter()
        .map(|p| repo.find_commit(*p).unwrap())
        .collect();
    repo.commit(
        None,
        &sig,
        &sig,
        "change",
        &tree,
        &commits.iter().collect::<Vec<_>>(),
    )
    .unwrap()
}

fn field<'a>(line: &'a str, key: &str) -> &'a str {
    line.split_whitespace()
        .find_map(|s| s.strip_prefix(key))
        .unwrap()
}

#[test]
fn git_history_after_checkout_removal() {
    use serde_json::json;
    let fixture = Fixture::new();
    let repo = git2::Repository::open(&fixture.repo).unwrap();
    let a = "fn value() -> u8 { 1 }";
    let b = "fn value() -> u8 { 2 }";
    let c = "fn value() -> u8 { 3 }";
    let root = revision(&repo, &[("x.rs", a)], &[]);
    let edit = revision(&repo, &[("x.rs", b)], &[root]);
    let revert = revision(&repo, &[("x.rs", a)], &[edit]);
    let copy = revision(&repo, &[("x.rs", a), ("y.rs", a)], &[revert]);
    let left = revision(&repo, &[("x.rs", b), ("y.rs", c)], &[copy]);
    let right = revision(&repo, &[("x.rs", c), ("y.rs", c)], &[copy]);
    let merge = revision(&repo, &[("x.rs", c), ("y.rs", c)], &[left, right]);
    repo.reference("refs/heads/topic", merge, true, "fixture")
        .unwrap();
    let import = json!({"repository": fixture.repo, "reference": "refs/heads/topic"});
    let first = tool(&fixture, "code_git_import", import.clone());
    assert!(first.contains("imported=7 reused=0 parsed=5"), "{first}");
    let retry = tool(&fixture, "code_git_import", import);
    assert!(
        retry.contains("imported=0 reused=7 parsed=0 publications=0"),
        "{retry}"
    );
    drop(repo);
    fs::remove_dir_all(&fixture.repo).unwrap();

    let result = tool(
        &fixture,
        "code_history",
        json!({
            "name":"value", "at":"fixture-repo@ref:topic"
        }),
    );
    assert!(
        result.contains(&format!("commit {merge} parents [{left},{right}]")),
        "{result}"
    );
    assert!(result.contains("7 reachable Git commits"));
    let row = |oid: git2::Oid, file: &str| {
        result
            .split(&format!("commit {oid} "))
            .nth(1)
            .unwrap()
            .split("commit ")
            .next()
            .unwrap()
            .lines()
            .find(|line| line.contains(file))
            .unwrap()
    };
    let v = |oid, path: &str| field(row(oid, path), "version=");
    assert_eq!(
        field(row(root, "x.rs"), "body="),
        field(row(revert, "x.rs"), "body=")
    );
    assert_ne!(v(root, "x.rs"), v(revert, "x.rs"));
    assert_ne!(v(edit, "x.rs"), v(left, "x.rs"));
    assert_eq!(v(revert, "x.rs"), v(copy, "y.rs"));
    assert!(row(copy, "y.rs").contains("possible-copy-or-move"));
    assert_ne!(v(left, "x.rs"), v(left, "y.rs"));
    assert_eq!(v(left, "y.rs"), v(right, "y.rs"));
    assert_eq!(v(left, "y.rs"), v(merge, "y.rs"));
    assert_ne!(v(right, "x.rs"), v(merge, "x.rs"));
    assert!(row(merge, "x.rs").contains(&format!(
        "p1=different({}) p2=same({})",
        v(left, "x.rs"),
        v(right, "x.rs")
    )));
    // Independently express the version core, reversing parent order.
    use faculties::schemas::code::attrs;
    use triblespace::prelude::*;
    let body = Id::from_hex(field(row(merge, "x.rs"), "body=")).unwrap();
    let parents = [right, left].map(|p| Id::from_hex(v(p, "x.rs")).unwrap());
    let expected = entity! {
        attrs::version_body: &body,
        attrs::predecessor*: parents.iter(),
    };
    assert_eq!(Id::from_hex(v(merge, "x.rs")), expected.root());
    let old = tool(
        &fixture,
        "code_show",
        json!({
            "selector":"value", "at":edit.to_string(), "source":true
        }),
    );
    assert!(old.contains(b), "{old}");
    let earlier = tool(
        &fixture,
        "code_history",
        json!({"name":"value","at":edit.to_string()}),
    );
    assert!(earlier.contains("2 reachable Git commits"));
    assert!(!earlier.contains(&merge.to_string()));
}

#[test]
fn history_reports_gaps_and_collisions_and_rejects_shallow_roots() {
    use serde_json::json;
    let fixture = Fixture::new();
    let repo = git2::Repository::open(&fixture.repo).unwrap();
    let collisions = "mod a { fn f() {} } mod b { fn f() {} }";
    let root = revision(&repo, &[("x.rs", collisions)], &[]);
    let ambiguous = revision(&repo, &[("x.rs", "fn f() {}")], &[root]);
    let broken = revision(&repo, &[("x.rs", "fn f(")], &[ambiguous]);
    let end = revision(&repo, &[("x.rs", "fn f() {}")], &[broken]);
    repo.reference("refs/heads/topic", end, true, "fixture")
        .unwrap();
    let code = fixture.operations();
    let shallow = repo.path().join("shallow");
    fs::write(&shallow, format!("{ambiguous}\n")).unwrap();
    let err = code
        .git_import(&fixture.repo, "refs/heads/topic")
        .err()
        .unwrap();
    assert!(err.to_string().contains("shallow"));
    fs::remove_file(shallow).unwrap();
    code.git_import(&fixture.repo, "refs/heads/topic").unwrap();
    let history = tool(
        &fixture,
        "code_history",
        json!({"name":"f","at":end.to_string()}),
    );
    assert!(history.contains("ambiguous current slot"), "{history}");
    assert!(
        history.contains("p1=ambiguous-parent version unknown"),
        "{history}"
    );
    assert!(history.contains("parse_errors=1 matches=0"), "{history}");
    assert!(history.contains("p1=gap"), "{history}");
}

#[test]
fn a_single_scan_is_not_a_git_root_and_extending_a_ref_reuses_history() {
    use serde_json::json;
    let fixture = Fixture::new();
    let repo = git2::Repository::open(&fixture.repo).unwrap();
    let root = repo.head().unwrap().target().unwrap();
    let code = fixture.operations();
    let before = code.show("force_step_kernel", true).unwrap();
    let selected = Filter {
        revision: faculties::code::operations::Revision::Selector(root.to_string()),
        ..Default::default()
    };
    assert!(code.history("force_step_kernel", &selected).is_err());
    let first = code.git_import(&fixture.repo, "refs/heads/main").unwrap();
    assert_eq!((first.imported, first.parsed), (1, 0));
    let next = revision(&repo, &[("moved.rs", SOURCE)], &[root]);
    repo.reference("refs/heads/main", next, true, "fixture")
        .unwrap();
    let result = code.git_import(&fixture.repo, "refs/heads/main").unwrap();
    assert_eq!((result.imported, result.reused, result.parsed), (1, 1, 1));
    let after = tool(
        &fixture,
        "code_show",
        json!({
            "selector":"force_step_kernel", "at":root.to_string(), "source":true
        }),
    );
    assert!(after.contains(&format!("{:x}", before.hit.item)));
    assert!(after.contains("src/lattice.rs"));
    assert!(!after.contains("moved.rs"));
    let history = tool(
        &fixture,
        "code_history",
        json!({
            "name":"force_step_kernel", "at":"ref:main"
        }),
    );
    assert!(history.contains("possible-copy-or-move"), "{history}");
}
