//! Resident inputs and CLI/MCP parity; no model/network execution is needed.
use std::fs;
use std::io::{Cursor, Write};
use std::path::PathBuf;

use anybytes::Bytes;
use anyhow::{Result, anyhow};
use clap::Parser;
use faculties::collection_names::open_configured;
use faculties::mcp::{Faculty, InvalidArguments};
use faculties::out::{Out, Part};
use faculties::posture::{self, DocumentInput, FileOutcome, ListOptions, Posture, cli, mcp};
use faculties::schemas::posture::{
    DEFAULT_POLICY_SCOPE_ID, DEFAULT_SCAN_SCOPE_ID, DOC_UNSUPPORTED, OUTCOME_EXAMINED,
    OUTCOME_PARSE_FAILED, modality,
};
use faculties::storage::{initialize_signer, load_signer, open_pile_strict};
use triblespace::prelude::*;

struct Fixture {
    _directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
}
impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("posture.pile");
        let key = directory.path().join("posture.key");
        fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            _directory: directory,
            pile,
            key,
        }
    }
    fn operations(&self) -> Posture {
        Posture::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn adapter(&self) -> mcp::Posture {
        mcp::Posture::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn commits(&self, scope: Id) -> usize {
        let signer = load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile = open_pile_strict(&self.pile).unwrap();
        let collection = open_configured(&mut pile, scope, signer.verifying_key()).unwrap();
        let count = collection
            .admitted(&pile.snapshot().unwrap())
            .unwrap()
            .len();
        pile.close().unwrap();
        count
    }
    fn cli(&self, args: &[&str]) -> cli::Cli {
        cli::Cli::try_parse_from(
            [
                "posture".into(),
                "--pile".into(),
                self.pile.as_os_str().to_owned(),
                "--key".into(),
                self.key.as_os_str().to_owned(),
            ]
            .into_iter()
            .chain(args.iter().map(std::ffi::OsString::from)),
        )
        .unwrap()
    }
}

fn office() -> Vec<u8> {
    let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
    zip.start_file(
        "docProps/core.xml",
        zip::write::SimpleFileOptions::default(),
    )
    .unwrap();
    zip.write_all(b"<cp:coreProperties xmlns:cp='cp' xmlns:dc='dc'><dc:creator>Fixture Author</dc:creator></cp:coreProperties>").unwrap();
    zip.finish().unwrap().into_inner()
}
fn collect(operation: impl FnOnce(&mut Out<'_>) -> Result<()>) -> Result<String> {
    let mut text = String::new();
    operation(&mut Out::new(&mut |part| {
        let Part::Text { text: part } = part else {
            panic!("Posture emits text");
        };
        text.push_str(&part);
        Ok(())
    }))?;
    Ok(text)
}
fn json(value: serde_json::Value) -> Bytes {
    Bytes::from(serde_json::to_vec(&value).unwrap())
}

#[test]
fn resident_scan_is_model_free_and_dry_run_needs_no_store() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("never-opened.pile");
    let posture = Posture::new(missing.clone(), None);
    let bytes = office();
    let report = posture
        .scan(
            "@-/literal-label",
            &[
                DocumentInput {
                    name: "/not/an/input/path.bin",
                    bytes: &bytes,
                },
                DocumentInput {
                    name: "notes.txt",
                    bytes: b"unsupported fixture",
                },
                DocumentInput {
                    name: "broken.pdf",
                    bytes: b"%PDF malformed fixture",
                },
            ],
            true,
        )
        .unwrap();
    assert!(report.scan_id.is_none());
    assert!(!missing.exists());
    assert!(matches!(report.files[0].outcome, FileOutcome::Examined));
    assert_eq!(report.files[0].findings[0].value, "Fixture Author");
    assert!(matches!(report.files[1].outcome, FileOutcome::Unsupported));
    assert!(matches!(
        report.files[2].outcome,
        FileOutcome::ParseFailed(_)
    ));
    assert!(report.checked.contains(&modality::PDF_REDACTION_RECT));
    assert!(!report.unchecked.is_empty());
    let text = collect(|out| posture::presentation::scan(&report, out)).unwrap();
    assert!(text.contains("1 unsupported, 1 failed to parse"));
    assert!(text.contains("NOT CHECKED"));
}

#[test]
fn resident_and_path_scans_share_content_located_findings_and_coverage() {
    let fixture = Fixture::new();
    let posture = fixture.operations();
    let bytes = office();
    let input = fixture._directory.path().join("opaque.dat");
    fs::write(&input, &bytes).unwrap();
    let resident = posture
        .scan(
            "resident batch",
            &[
                DocumentInput {
                    name: "@-/different-name.bin",
                    bytes: &bytes,
                },
                DocumentInput {
                    name: "unsupported.bin",
                    bytes: b"plain text",
                },
                DocumentInput {
                    name: "broken.pdf",
                    bytes: b"%PDF malformed fixture",
                },
            ],
            false,
        )
        .unwrap();
    let local = posture.scan_path(&input, false).unwrap();
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 2);
    assert_eq!(
        resident.files[0].findings[0].location,
        local.files[0].findings[0].location
    );
    let resident_list = posture
        .list(ListOptions {
            scan: resident.scan_id,
            ..Default::default()
        })
        .unwrap();
    let local_list = posture
        .list(ListOptions {
            scan: local.scan_id,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        resident_list.groups[0].examples[0].id,
        local_list.groups[0].examples[0].id
    );
    assert_ne!(resident.scan_id, local.scan_id);
    assert_ne!(resident.files[0].path, local.files[0].path);
    let coverage = posture.coverage(resident.scan_id).unwrap().value.unwrap();
    assert_eq!(coverage.outcomes.get(&OUTCOME_EXAMINED), Some(&1));
    assert_eq!(coverage.outcomes.get(&DOC_UNSUPPORTED), Some(&1));
    assert_eq!(coverage.outcomes.get(&OUTCOME_PARSE_FAILED), Some(&1));
    assert_eq!(posture.scans().unwrap().len(), 2);
}

#[test]
fn native_mcp_names_are_literal_and_read_frontends_agree() {
    let fixture = Fixture::new();
    let adapter = fixture.adapter();
    let sentinel = fixture._directory.path().join("untouched.bin");
    fs::write(&sentinel, b"sentinel is not a document input").unwrap();
    let document = fixture._directory.path().join("document.docx");
    fs::write(&document, office()).unwrap();
    let output = collect(|out| {
        adapter.call(
            "posture_scan",
            json(serde_json::json!({
                "label": "@-",
                "documents": [{
                    "name": sentinel.to_str().unwrap(),
                    "path": document,
                }],
            })),
            out,
        )
    })
    .unwrap();
    assert!(output.contains("Fixture Author"));
    assert_eq!(
        fs::read(&sentinel).unwrap(),
        b"sentinel is not a document input"
    );
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 1);
    let scan = fixture.operations().scans().unwrap().value.remove(0).id;
    let scan = format!("{scan:x}");
    for (tool, args, cli_args) in [
        (
            "posture_list",
            serde_json::json!({"scan": scan, "examples": 2}),
            vec!["list", "--scan", &scan, "--examples", "2", "--ids"],
        ),
        (
            "posture_coverage",
            serde_json::json!({"scan": scan}),
            vec!["coverage", &scan],
        ),
        ("posture_scans", serde_json::json!({}), vec!["scans"]),
    ] {
        let mcp = collect(|out| adapter.call(tool, json(args), out)).unwrap();
        let cli = collect(|out| cli::execute(fixture.cli(&cli_args), out)).unwrap();
        assert_eq!(mcp, cli, "{tool}");
    }
}

#[test]
fn vocabulary_receipts_are_typed_idempotent_and_mcp_prose_is_literal() {
    let fixture = Fixture::new();
    let posture = fixture.operations();
    let first = posture
        .vocab_add("@-", " Public-Release ", Some("@/literal-rationale"))
        .unwrap();
    assert!(first.published);
    assert!(first.revision.is_none(), "a term state is its own register");
    let again = posture
        .vocab_add("@-", "public-release", Some("another rationale"))
        .unwrap();
    assert!(!again.published);
    assert_eq!(first.member, again.member);
    assert_eq!(fixture.commits(DEFAULT_POLICY_SCOPE_ID), 1);
    let response = collect(|out| {
        fixture.adapter().call(
            "posture_vocab_add",
            json(serde_json::json!({
                "term": "@/literal-protected-term", "channel": "public-release", "why": "@-",
            })),
            out,
        )
    })
    .unwrap();
    assert!(response.contains("@/literal-protected-term"));
    let channels = posture.vocab_list(Some("public-release")).unwrap();
    let terms = channels[0]
        .terms
        .iter()
        .filter(|register| register.protected())
        .map(|register| (register.term.clone(), register.why()))
        .collect::<Vec<_>>();
    assert!(terms.contains(&("@-".into(), "@/literal-rationale".into())));
    assert!(terms.contains(&("@/literal-protected-term".into(), "@-".into())));
    let mcp = collect(|out| {
        fixture.adapter().call(
            "posture_vocab_list",
            json(serde_json::json!({"channel":"public-release"})),
            out,
        )
    })
    .unwrap();
    let cli = collect(|out| {
        cli::execute(
            fixture.cli(&["vocab", "list", "--channel", "public-release"]),
            out,
        )
    })
    .unwrap();
    assert_eq!(mcp, cli);
}

#[test]
fn mcp_rejects_bad_arguments_before_any_store_access_or_partial_batch() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing.pile");
    let adapter = mcp::Posture::new(missing.clone(), None);
    let ok = directory.path().join("ok.txt");
    fs::write(&ok, b"fine").unwrap();
    let partial = format!(
        r#"{{"label":"x","documents":[{{"name":"ok","path":{:?}}},{{"name":"bad","path":"relative.txt"}}]}}"#,
        ok.to_str().unwrap()
    );
    let requests = [
        (
            "posture_scan",
            r#"{"label":"x","documents":[{"name":"x","data_base64":"AA=="}]}"#,
        ),
        (
            "posture_scan",
            r#"{"label":"x","documents":[{"name":"x","file_id":"0123456789abcdef0123456789abcdef","path":"/host"}]}"#,
        ),
        (
            "posture_scan",
            r#"{"label":"x","documents":[{"name":"x"}]}"#,
        ),
        ("posture_scan", partial.as_str()),
        (
            "posture_scan",
            r#"{"label":"x","label":"duplicate","documents":[]}"#,
        ),
        (
            "posture_scan",
            r#"{"label":"x","documents":[{"name":"same","path":"/no/such/a"},{"name":"same","path":"/no/such/b"}]}"#,
        ),
        (
            "posture_semantic",
            r#"{"documents":[{"name":"x","text":"literal","path":"/host"}],"channel":"x"}"#,
        ),
        ("posture_exemplar", r#"{"text":"too short","channel":"x"}"#),
        ("posture_vocab_add", r#"{"term":"x","channel":"  "}"#),
        ("posture_vocab_list", r#"{"channel":"x","pile":"/host"}"#),
        ("posture_list", r#"{"examples":-1}"#),
        ("posture_coverage", r#"{"scan":"not-an-id"}"#),
        ("posture_scans", r#"{"repo":"/host"}"#),
        (
            "posture_git",
            r#"{"repo":"relative/repo","revisions":["HEAD"],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":[],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["HEAD"],"channel":"  "}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["--output=/tmp/out","HEAD"],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["-n","0","HEAD"],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["HEAD","--","README.md"],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["--channel=private","HEAD"],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["HEAD"],"channel":"github-public","extra":true}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host\u0000bad","revisions":["HEAD"],"channel":"github-public"}"#,
        ),
        (
            "posture_git",
            r#"{"repo":"/host","revisions":["HEAD\u0000bad"],"channel":"github-public"}"#,
        ),
    ];
    for (tool, arguments) in requests {
        let mut emitted = 0;
        let error = adapter
            .call(
                tool,
                Bytes::from(arguments.as_bytes().to_vec()),
                &mut Out::new(&mut |_| {
                    emitted += 1;
                    Ok(())
                }),
            )
            .unwrap_err();
        assert!(
            error.downcast_ref::<InvalidArguments>().is_some(),
            "{tool}: {error:#}"
        );
        assert_eq!(emitted, 0);
        assert!(!missing.exists());
    }
}

#[test]
fn output_failure_does_not_retry_a_scan_publication() {
    let fixture = Fixture::new();
    let document = fixture._directory.path().join("opaque.bin");
    fs::write(&document, office()).unwrap();
    let mut emissions = 0;
    let error = fixture
        .adapter()
        .call(
            "posture_scan",
            json(serde_json::json!({
                "label":"one publication",
                "documents":[{"name":"opaque.bin","path":document}],
            })),
            &mut Out::new(&mut |_| {
                emissions += 1;
                Err(anyhow!("emitter closed"))
            }),
        )
        .unwrap_err();
    assert!(error.to_string().contains("emitter closed"));
    assert_eq!(emissions, 1);
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 1);
    assert_eq!(fixture.operations().scans().unwrap().len(), 1);
}

#[test]
fn discovery_exposes_resident_and_git_tools_not_hooks_sweeps_or_model_side_effects() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("no-store.pile");
    let adapter = mcp::Posture::new(missing.clone(), None);
    let names = adapter
        .tools()
        .iter()
        .map(|tool| tool.name)
        .collect::<Vec<_>>();
    assert_eq!(names.len(), 10);
    for expected in [
        "posture_git",
        "posture_scan",
        "posture_list",
        "posture_coverage",
        "posture_scans",
        "posture_vocab_add",
        "posture_vocab_release",
        "posture_vocab_list",
        "posture_exemplar",
        "posture_semantic",
    ] {
        assert!(names.contains(&expected));
    }
    for tool in adapter.tools() {
        let schema: serde_json::Value = serde_json::from_str(tool.input_schema).unwrap();
        for forbidden in ["pile", "key", "path", "command"] {
            assert!(
                schema["properties"].get(forbidden).is_none(),
                "{} exposes {forbidden}",
                tool.name
            );
        }
        if tool.name == "posture_git" {
            let repo_desc = schema["properties"]["repo"]["description"]
                .as_str()
                .unwrap_or_default();
            assert!(repo_desc.contains("MCP server's host"), "{repo_desc}");
        } else {
            assert!(
                schema["properties"].get("repo").is_none(),
                "{} exposes repo",
                tool.name
            );
        }
    }
    assert!(!missing.exists());
}

#[cfg(not(feature = "local-embed"))]
#[test]
fn semantic_unavailability_is_explicit_without_opening_a_model_or_store() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("no-store.pile");
    let posture = Posture::new(missing.clone(), None);
    let error = posture.semantic(&[], "public-release", 0.55).unwrap_err();
    assert!(error.to_string().contains("semantic tier is unavailable"));
    assert!(!missing.exists());
}

/// files_add a host path through its MCP tool and return the Import id.
fn files_add(fixture: &Fixture, path: &std::path::Path) -> String {
    let files = faculties::files::mcp::Files::new(fixture.pile.clone(), Some(fixture.key.clone()));
    collect(|out| files.call("files_add", json(serde_json::json!({ "path": path })), out))
        .unwrap()
        .lines()
        .find_map(|line| line.strip_prefix("Import: "))
        .unwrap()
        .trim()
        .to_owned()
}

#[test]
fn scans_by_file_id_and_by_path_report_what_the_byte_route_reports() {
    let host = tempfile::tempdir().unwrap();
    let docx = host.path().join("report.docx");
    fs::write(&docx, office()).unwrap();
    let notes = host.path().join("notes.txt");
    fs::write(&notes, b"plain unsupported text").unwrap();
    let docx_bytes = fs::read(&docx).unwrap();
    let notes_bytes = fs::read(&notes).unwrap();
    let byte_documents = [
        DocumentInput {
            name: "report.docx",
            bytes: &docx_bytes,
        },
        DocumentInput {
            name: "notes.txt",
            bytes: &notes_bytes,
        },
    ];
    let by_id = Fixture::new();
    let docx_id = files_add(&by_id, &docx);
    let notes_id = files_add(&by_id, &notes);
    let id_documents = serde_json::json!([
        {"name": "report.docx", "file_id": docx_id},
        {"name": "notes.txt", "file_id": notes_id},
    ]);
    let path_documents = serde_json::json!([
        {"name": "report.docx", "path": docx},
        {"name": "notes.txt", "path": notes},
    ]);
    let scan = |fixture: &Fixture, documents: &serde_json::Value, dry_run: bool| {
        collect(|out| {
            fixture.adapter().call(
                "posture_scan",
                json(serde_json::json!({"label": "batch", "documents": documents, "dry_run": dry_run})),
                out,
            )
        })
        .unwrap()
    };

    // Dry run: no scan id, so the three reports must be byte-identical.
    let by_path = Fixture::new();
    let by_bytes = Fixture::new();
    let expected = collect(|out| {
        posture::presentation::scan(
            &by_bytes
                .operations()
                .scan("batch", &byte_documents, true)
                .unwrap(),
            out,
        )
    })
    .unwrap();
    assert!(expected.contains("Fixture Author"), "{expected}");
    assert_eq!(scan(&by_id, &id_documents, true), expected, "file_id route");
    assert_eq!(
        scan(&by_path, &path_documents, true),
        expected,
        "path route"
    );
    assert_eq!(by_id.commits(DEFAULT_SCAN_SCOPE_ID), 0);

    // Published: one scan per pile; everything but the scan's own id agrees,
    // including the content-located finding ids.
    let published_bytes = by_bytes
        .operations()
        .scan("batch", &byte_documents, false)
        .unwrap();
    let byte_text = collect(|out| posture::presentation::scan(&published_bytes, out)).unwrap();
    let id_text = scan(&by_id, &id_documents, false);
    let path_text = scan(&by_path, &path_documents, false);
    let normalized = |fixture: &Fixture, text: &str| {
        let scan = fixture.operations().scans().unwrap().value.remove(0).id;
        text.replace(&format!("{scan:x}"), "<scan>")
    };
    let byte_text = normalized(&by_bytes, &byte_text);
    assert!(byte_text.contains("<scan>"), "{byte_text}");
    assert_eq!(normalized(&by_id, &id_text), byte_text, "file_id route");
    assert_eq!(normalized(&by_path, &path_text), byte_text, "path route");
    for fixture in [&by_id, &by_path] {
        assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 1);
        let scan = fixture.operations().scans().unwrap().value.remove(0).id;
        let scan = format!("{scan:x}");
        let mcp_text = collect(|out| {
            fixture.adapter().call(
                "posture_coverage",
                json(serde_json::json!({ "scan": scan })),
                out,
            )
        })
        .unwrap();
        let byte_scan = by_bytes.operations().scans().unwrap().value.remove(0).id;
        let byte_coverage = collect(|out| {
            by_bytes.adapter().call(
                "posture_coverage",
                json(serde_json::json!({ "scan": format!("{byte_scan:x}") })),
                out,
            )
        })
        .unwrap();
        assert_eq!(
            normalized(fixture, &mcp_text),
            normalized(&by_bytes, &byte_coverage)
        );
        let list = |fixture: &Fixture, scan: String| {
            normalized(
                fixture,
                &collect(|out| {
                    fixture.adapter().call(
                        "posture_list",
                        json(serde_json::json!({ "scan": scan, "examples": 5 })),
                        out,
                    )
                })
                .unwrap(),
            )
        };
        let listed = list(fixture, scan.clone());
        assert!(listed.contains("Fixture Author"), "{listed}");
        assert_eq!(listed, list(&by_bytes, format!("{byte_scan:x}")));
        // The report the MCP route printed is the byte route's report.
        let mcp_report = {
            let report = fixture
                .operations()
                .coverage(Some(Id::from_hex(&scan).unwrap()))
                .unwrap()
                .value
                .unwrap();
            report.outcomes
        };
        assert_eq!(
            mcp_report,
            by_bytes
                .operations()
                .coverage(published_bytes.scan_id)
                .unwrap()
                .value
                .unwrap()
                .outcomes
        );
    }

    // A folder import id is a tree, not a document: refused, nothing recorded.
    let folder = host.path().join("docs");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("report.docx"), office()).unwrap();
    let folder_id = files_add(&by_id, &folder);
    let mut emitted = 0;
    let error = by_id
        .adapter()
        .call(
            "posture_scan",
            json(serde_json::json!({
                "label": "folder",
                "documents": [
                    {"name": "report.docx", "file_id": docx_id},
                    {"name": "docs", "file_id": folder_id},
                ],
            })),
            &mut Out::new(&mut |_| {
                emitted += 1;
                Ok(())
            }),
        )
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("is a directory or folder import"),
        "{error:#}"
    );
    assert!(error.downcast_ref::<InvalidArguments>().is_some());
    assert_eq!(emitted, 0);
    assert_eq!(by_id.commits(DEFAULT_SCAN_SCOPE_ID), 1, "nothing recorded");
}

#[test]
fn one_call_reads_its_documents_within_one_budget() {
    use faculties::mcp::input::MAX_CALL_INPUT_BYTES;
    let fixture = Fixture::new();
    // A sparse file just over half the budget: each document alone fits,
    // the same file named twice does not, and the second is refused by
    // its size before it is read.
    let host = tempfile::tempdir().unwrap();
    let half = host.path().join("half.bin");
    fs::File::create(&half)
        .unwrap()
        .set_len(MAX_CALL_INPUT_BYTES / 2 + 1)
        .unwrap();
    let mut emitted = 0;
    let error = fixture
        .adapter()
        .call(
            "posture_scan",
            json(serde_json::json!({
                "label": "budget",
                "documents": [
                    {"name": "one.bin", "path": half},
                    {"name": "two.bin", "path": half},
                ],
            })),
            &mut Out::new(&mut |_| {
                emitted += 1;
                Ok(())
            }),
        )
        .unwrap_err();
    assert!(error.downcast_ref::<InvalidArguments>().is_some());
    let message = format!("{error:#}");
    assert!(message.contains("\"two.bin\""), "{message}");
    assert!(
        message.contains(&format!("{MAX_CALL_INPUT_BYTES}-byte input budget")),
        "{message}"
    );
    assert_eq!(emitted, 0);
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 0);
}

#[test]
fn posture_git_mcp_matches_cli_and_blocks_on_findings_or_missing_vocabulary() {
    use std::process::Command;

    let fixture = Fixture::new();
    let repo_dir = tempfile::tempdir().unwrap();
    let repo = repo_dir.path().join("repo");
    fs::create_dir_all(&repo).unwrap();

    let git = |dir: &std::path::Path, args: &[&str]| -> String {
        let out = Command::new("git")
            .env("LC_ALL", "C")
            .env("GIT_AUTHOR_NAME", "Sol Test")
            .env("GIT_AUTHOR_EMAIL", "sol@example.test")
            .env("GIT_COMMITTER_NAME", "Sol Test")
            .env("GIT_COMMITTER_EMAIL", "sol@example.test")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8_lossy(&out.stdout).trim().to_owned()
    };

    git(&repo, &["init", "-q"]);
    fs::write(repo.join("notes.txt"), "initial benign line\n").unwrap();
    git(&repo, &["add", "notes.txt"]);
    git(&repo, &["commit", "-q", "-m", "initial commit"]);
    let base = git(&repo, &["rev-parse", "HEAD"]);

    fs::write(
        repo.join("notes.txt"),
        "initial benign line\nsecond benign line\n",
    )
    .unwrap();
    git(&repo, &["add", "notes.txt"]);
    git(&repo, &["commit", "-q", "-m", "clean change"]);
    let clean = git(&repo, &["rev-parse", "HEAD"]);

    fs::write(
        repo.join("notes.txt"),
        "initial benign line\nsecond benign line\nsecret-canary-token\n",
    )
    .unwrap();
    git(&repo, &["add", "notes.txt"]);
    git(&repo, &["commit", "-q", "-m", "dirty change"]);
    let dirty = git(&repo, &["rev-parse", "HEAD"]);

    // Separate linked worktree on the clean commit to verify worktree-scoped auditing.
    let worktree = repo_dir.path().join("wt-clean");
    git(
        &repo,
        &[
            "worktree",
            "add",
            "-q",
            "--detach",
            worktree.to_str().unwrap(),
            &clean,
        ],
    );

    let call_mcp = |repo_path: &std::path::Path, revisions: Vec<String>, channel: &str| {
        let mut parts = Vec::new();
        let result = fixture.adapter().call(
            "posture_git",
            json(serde_json::json!({
                "repo": repo_path.to_str().unwrap(),
                "revisions": revisions,
                "channel": channel,
            })),
            &mut Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    parts.push(text);
                }
                Ok(())
            }),
        );
        (result, parts.join(""))
    };

    // 1. Missing channel vocabulary: scan is recorded, report explains missing vocabulary, call blocks.
    let (res, out) = call_mcp(&repo, vec![format!("{base}..{clean}")], "github-public");
    assert!(res.is_err(), "missing vocabulary must block");
    assert!(out.contains("NOT CHECKED"), "{out}");
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 1);

    // 2. Add protected term; clean range passes and matches CLI output verbatim.
    fixture
        .operations()
        .vocab_add("secret-canary-token", "github-public", Some("test canary"))
        .unwrap();
    let range = format!("{base}..{clean}");
    let (res, mcp_out) = call_mcp(&repo, vec![range.clone()], "github-public");
    res.expect("clean range should pass");
    let mut cli_parts = Vec::new();
    let cli_cmd = fixture.cli(&[
        "git",
        "--channel",
        "github-public",
        "--repo",
        repo.to_str().unwrap(),
        &range,
    ]);
    cli::execute(
        cli_cmd,
        &mut Out::new(&mut |part| {
            if let Part::Text { text } = part {
                cli_parts.push(text);
            }
            Ok(())
        }),
    )
    .expect("CLI clean range should pass");
    assert_eq!(mcp_out, cli_parts.join(""));
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 3);

    // 3. Worktree-scoped audit on the clean commit passes.
    let (res, wt_out) = call_mcp(&worktree, vec![format!("{base}..HEAD")], "github-public");
    res.expect("clean worktree range should pass");
    assert!(wt_out.contains("1 commit message(s)"), "{wt_out}");

    // 4. Dirty range with multi-arg selector (`<head> --not <base>`): scan recorded, finding reported, call blocks.
    let (res, dirty_out) = call_mcp(
        &repo,
        vec![dirty.clone(), "--not".into(), clean.clone()],
        "github-public",
    );
    assert!(res.is_err(), "protected term finding must block");
    assert!(dirty_out.contains("secret-canary-token"), "{dirty_out}");
    assert_eq!(fixture.commits(DEFAULT_SCAN_SCOPE_ID), 5);
}
