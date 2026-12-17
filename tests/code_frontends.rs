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
use clap::Parser;
use faculties::code::operations::{Code, Filter, IngestOptions};
use faculties::code::{cli, mcp};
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

    fn cli(&self, args: &[&str]) -> cli::Cli {
        cli::Cli::try_parse_from(
            [
                "code".into(),
                "--pile".into(),
                self.pile.as_os_str().to_owned(),
                "--key".into(),
                self.key.as_os_str().to_owned(),
            ]
            .into_iter()
            .chain(args.iter().map(std::ffi::OsString::from)),
        )
        .expect("parse CLI arguments")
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
fn the_cli_and_the_rust_api_answer_the_same_question() {
    let fixture = Fixture::new();
    let native = fixture
        .operations()
        .find("force_step_kernel", &Filter::default())
        .unwrap();
    assert_eq!(native.hits.len(), 1);

    let rendered =
        render_to_string(|out| cli::execute(fixture.cli(&["find", "force_step_kernel"]), out));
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
fn an_absence_is_the_same_verdict_on_every_surface() {
    let fixture = Fixture::new();
    let cli_text =
        render_to_string(|out| cli::execute(fixture.cli(&["find", "LearnerBuilder"]), out));
    let adapter = fixture.adapter();
    let mcp_text = render_to_string(|out| {
        adapter.call(
            "code_find",
            Bytes::from_source(br#"{"name":"LearnerBuilder"}"#.to_vec()),
            out,
        )
    });
    assert!(cli_text.contains("ABSENT"), "{cli_text}");
    assert_eq!(cli_text, mcp_text);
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
    assert_eq!(fixture.adapter().tools().len(), 14);
}

#[test]
fn named_revision_ingest_uses_native_git_on_both_frontends() {
    let fixture = Fixture::new();
    let dir = fixture.repo.to_str().unwrap();
    let cli_text = render_to_string(|out| {
        cli::execute(
            fixture.cli(&["ingest", dir, "--commit", "HEAD", "--dry-run"]),
            out,
        )
    });
    let arguments = serde_json::to_vec(&serde_json::json!({
        "dirs": [dir], "commit": "HEAD", "dry_run": true,
    }))
    .unwrap();
    let mcp_text = render_to_string(|out| {
        fixture
            .adapter()
            .call("code_ingest", Bytes::from_source(arguments), out)
    });
    assert_eq!(cli_text, mcp_text);
    assert!(!cli_text.is_empty());
}

#[test]
fn history_uses_native_git_on_both_frontends() {
    let fixture = Fixture::new();
    let dir = fixture.repo.to_str().unwrap();
    let cli_text = render_to_string(|out| {
        cli::execute(fixture.cli(&["blame", "force_step_kernel", dir]), out)
    });
    let arguments = serde_json::to_vec(&serde_json::json!({
        "identifier": "force_step_kernel", "dirs": [dir],
    }))
    .unwrap();
    let mcp_text = render_to_string(|out| {
        fixture
            .adapter()
            .call("code_blame", Bytes::from_source(arguments), out)
    });
    assert_eq!(cli_text, mcp_text);
    assert!(cli_text.contains("src/lattice.rs"), "{cli_text}");
    assert!(cli_text.contains("fixture"), "{cli_text}");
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
        let cli_text = render_to_string(|out| {
            cli::execute(
                fixture.cli(&[
                    "show",
                    selector,
                    "--source",
                    "--repo",
                    &scan.repo,
                    "--at",
                    &scan.commit,
                ]),
                out,
            )
        });
        let args = serde_json::to_vec(&serde_json::json!({
            "selector": selector, "source": true, "repo": scan.repo, "at": scan.commit,
        }))
        .unwrap();
        let mcp_text = render_to_string(|out| {
            fixture
                .adapter()
                .call("code_show", Bytes::from_source(args), out)
        });
        assert_eq!(cli_text, mcp_text);
        assert!(cli_text.contains("    n\n"), "{cli_text}");
        assert!(cli_text.contains(&id), "{cli_text}");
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

    // Historical `show --at <old_commit>` recovers exact v1 Lean source on both CLI and MCP.
    for selector in ["orderRows", old_id.as_str()] {
        let cli_text = render_to_string(|out| {
            cli::execute(
                fixture.cli(&[
                    "show",
                    selector,
                    "--source",
                    "--repo",
                    &scan.repo,
                    "--at",
                    &scan.commit,
                ]),
                out,
            )
        });
        let args = serde_json::to_vec(&serde_json::json!({
            "selector": selector, "source": true, "repo": scan.repo, "at": scan.commit,
        }))
        .unwrap();
        let mcp_text = render_to_string(|out| {
            fixture
                .adapter()
                .call("code_show", Bytes::from_source(args), out)
        });
        assert_eq!(cli_text, mcp_text);
        assert!(cli_text.contains("@[export goals_order]"), "{cli_text}");
        assert!(cli_text.contains(&old_id), "{cli_text}");
        assert!(!cli_text.contains("xs.reverse"), "{cli_text}");
    }
}
