//! End-to-end tests for compiler-backed Avalanche architecture boundary rules
//! (`code::arch`, `code_arch` MCP tool, and `Bound::External` in `code_definition`).

use std::fs;
use std::path::Path;
use std::process::Command;

use faculties::code::arch::{ArchRequest, ArchRule};
use faculties::code::mcp::Code as CodeMcp;
use faculties::code::navigate::store::{
    CompilerExternalResolution, CompilerExternalTarget, CompilerResolution, CompilerSite,
    CompilerTarget,
};
use faculties::code::navigate::{Bound, Selection};
use faculties::code::operations::{Code, Filter, IngestOptions};
use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::storage::initialize_signer;
use serde_json::json;
use tempfile::tempdir;
use triblespace::core::reactive::analysis::TerminationVerdict;
use triblespace::prelude::*;

fn run_git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .output()
        .expect("run git");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .expect("utf8")
        .trim()
        .to_owned()
}

fn unit_id(repo_name: &str, rel_path: &str, bytes: &[u8]) -> Id {
    faculties::code::unit_core(
        faculties::code::text_handle(repo_name),
        faculties::code::text_handle(rel_path),
        faculties::code::bytes_handle(bytes),
    )
    .root()
    .expect("unit core has root")
}

#[test]
fn arch_rules_refuse_without_rustc_v1_and_enforce_direct_transitive_and_coverage_boundaries() {
    let tmp = tempdir().expect("tempdir");
    let repo = tmp.path().join("demo");
    fs::create_dir_all(repo.join("src/importer")).expect("mkdir importer");
    fs::create_dir_all(repo.join("src/mcp")).expect("mkdir mcp");

    run_git(&repo, &["init", "-b", "main"]);
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write Cargo.toml");

    let imp_src = "pub fn load_json(raw: &str) -> u32 {\n    serde_json::from_str(raw)\n}\n";
    let mcp_src = "pub fn start_server() {\n    axum::serve();\n}\n";
    let hlp_src = "pub fn pure_math(x: u32) -> u32 {\n    x + 1\n}\n\n\
         pub fn leaky_parse(raw: &str) -> u32 {\n    serde_json::from_str(raw)\n}\n\n\
         pub struct Service;\n\
         impl Service {\n\
             pub fn ok_method(&self) -> u32 { 7 }\n\
             pub fn bad_method(&self, raw: &str) -> u32 { serde_json::from_str(raw) }\n\
         }\n";
    let app_src = "pub mod serde_json { pub fn from_str(_: &str) -> u32 { 0 } }\n\n\
         pub fn via_allowed_importer(s: &str) -> u32 {\n    crate::importer::json::load_json(s)\n}\n\n\
         pub fn via_pure_helper(x: u32) -> u32 {\n    crate::helper::pure_math(x)\n}\n\n\
         pub fn via_ok_method(svc: &crate::helper::Service) -> u32 {\n    svc.ok_method()\n}\n\n\
         pub fn local_shadow(s: &str) -> u32 {\n    serde_json::from_str(s)\n}\n\n\
         pub fn bad_transitive(s: &str) -> u32 {\n    crate::helper::leaky_parse(s)\n}\n\n\
         pub fn bad_direct_renamed(s: &str) -> u32 {\n    my_alias::parse(s)\n}\n\n\
         pub fn bad_axum_type() -> axum::http::StatusCode {\n    todo!()\n}\n";
    let dead_src = "pub fn dormant() -> u32 { 42 }\n";
    let lib_src = "pub mod importer { pub mod json; }\npub mod mcp { pub mod http; }\npub mod helper;\npub mod app;\n";

    fs::write(repo.join("src/importer/json.rs"), imp_src).expect("write importer");
    fs::write(repo.join("src/mcp/http.rs"), mcp_src).expect("write mcp");
    fs::write(repo.join("src/helper.rs"), hlp_src).expect("write helper");
    fs::write(repo.join("src/app.rs"), app_src).expect("write app");
    fs::write(repo.join("src/dead_cfg.rs"), dead_src).expect("write dead_cfg");
    fs::write(repo.join("src/lib.rs"), lib_src).expect("write lib.rs");

    run_git(&repo, &["add", "."]);
    run_git(&repo, &["commit", "-m", "initial"]);
    let commit = run_git(&repo, &["rev-parse", "HEAD"]);

    let pile = tmp.path().join("code.pile");
    let key = tmp.path().join("self.key");
    fs::File::create(&pile).expect("create pile");
    initialize_signer(&pile, Some(&key)).expect("init signer");

    let code = Code::new(pile.clone(), Some(key.clone()));
    code.ingest(&[repo.clone()], &IngestOptions::default())
        .expect("ingest demo");

    let filter = Filter {
        repo: Some("demo".to_owned()),
        ..Filter::default()
    };

    // 1. Before rustc-v1 facts are recorded, code_arch MUST refuse loudly.
    let err = code
        .arch(&ArchRequest {
            filter: filter.clone(),
            rules: vec![ArchRule {
                crate_name: "serde_json".to_owned(),
                symbol_prefix: None,
                allow: vec!["src/importer".to_owned()],
                roles: vec![],
                transitive: true,
            }],
            lean_certificate: false,
        })
        .expect_err("must refuse without rustc-v1 coverage");
    assert!(
        err.to_string().contains("rustc-v1"),
        "error should name rustc-v1: {err}"
    );

    // 2. Obtain exact scan ID and unit IDs, then record compiler-backed facts
    //    (attesting 5/6 Rust units, deliberately leaving src/dead_cfg.rs uncovered).
    let probe_sel = Selection::parse("src/helper.rs:1:8").expect("parse select");
    let scan = code
        .definition(&probe_sel, &filter)
        .expect("probe def")
        .scan
        .id;

    let u_imp = unit_id("demo", "src/importer/json.rs", imp_src.as_bytes());
    let u_mcp = unit_id("demo", "src/mcp/http.rs", mcp_src.as_bytes());
    let u_hlp = unit_id("demo", "src/helper.rs", hlp_src.as_bytes());
    let u_app = unit_id("demo", "src/app.rs", app_src.as_bytes());
    let u_lib = unit_id("demo", "src/lib.rs", lib_src.as_bytes());

    let local_res = vec![
        // app::via_allowed_importer -> importer::json::load_json
        CompilerResolution {
            site: CompilerSite {
                unit: u_app,
                range: (4, 27, 4, 36),
                role: "call".to_owned(),
                spelling: "load_json".to_owned(),
            },
            target: CompilerTarget {
                unit: u_imp,
                range: (1, 7, 1, 16),
                kind: "fn".to_owned(),
                name: "load_json".to_owned(),
                qualified: Some("demo::importer::json::load_json".to_owned()),
            },
        },
        // app::via_pure_helper -> helper::pure_math
        CompilerResolution {
            site: CompilerSite {
                unit: u_app,
                range: (8, 19, 8, 28),
                role: "call".to_owned(),
                spelling: "pure_math".to_owned(),
            },
            target: CompilerTarget {
                unit: u_hlp,
                range: (1, 7, 1, 16),
                kind: "fn".to_owned(),
                name: "pure_math".to_owned(),
                qualified: Some("demo::helper::pure_math".to_owned()),
            },
        },
        // app::via_ok_method -> helper::Service::ok_method
        CompilerResolution {
            site: CompilerSite {
                unit: u_app,
                range: (12, 8, 12, 17),
                role: "method".to_owned(),
                spelling: "ok_method".to_owned(),
            },
            target: CompilerTarget {
                unit: u_hlp,
                range: (11, 11, 11, 20),
                kind: "method".to_owned(),
                name: "ok_method".to_owned(),
                qualified: Some("demo::helper::Service::ok_method".to_owned()),
            },
        },
        // app::local_shadow -> local app::serde_json::from_str (NOT external!)
        CompilerResolution {
            site: CompilerSite {
                unit: u_app,
                range: (16, 16, 16, 24),
                role: "call".to_owned(),
                spelling: "from_str".to_owned(),
            },
            target: CompilerTarget {
                unit: u_app,
                range: (1, 28, 1, 36),
                kind: "fn".to_owned(),
                name: "from_str".to_owned(),
                qualified: Some("demo::app::serde_json::from_str".to_owned()),
            },
        },
        // app::bad_transitive -> helper::leaky_parse
        CompilerResolution {
            site: CompilerSite {
                unit: u_app,
                range: (20, 19, 20, 30),
                role: "call".to_owned(),
                spelling: "leaky_parse".to_owned(),
            },
            target: CompilerTarget {
                unit: u_hlp,
                range: (5, 7, 5, 18),
                kind: "fn".to_owned(),
                name: "leaky_parse".to_owned(),
                qualified: Some("demo::helper::leaky_parse".to_owned()),
            },
        },
    ];

    let ext_res = vec![
        // Allowed: src/importer/json.rs calls serde_json::from_str
        CompilerExternalResolution {
            site: CompilerSite {
                unit: u_imp,
                range: (2, 16, 2, 24),
                role: "call".to_owned(),
                spelling: "from_str".to_owned(),
            },
            target: CompilerExternalTarget {
                crate_name: "serde_json".to_owned(),
                qualified: "serde_json::from_str".to_owned(),
                kind: "fn".to_owned(),
            },
        },
        // Allowed: src/mcp/http.rs calls axum::serve
        CompilerExternalResolution {
            site: CompilerSite {
                unit: u_mcp,
                range: (2, 10, 2, 15),
                role: "call".to_owned(),
                spelling: "serve".to_owned(),
            },
            target: CompilerExternalTarget {
                crate_name: "axum".to_owned(),
                qualified: "axum::serve".to_owned(),
                kind: "fn".to_owned(),
            },
        },
        // Disallowed: src/helper.rs::leaky_parse calls serde_json::from_str
        CompilerExternalResolution {
            site: CompilerSite {
                unit: u_hlp,
                range: (6, 16, 6, 24),
                role: "call".to_owned(),
                spelling: "from_str".to_owned(),
            },
            target: CompilerExternalTarget {
                crate_name: "serde_json".to_owned(),
                qualified: "serde_json::from_str".to_owned(),
                kind: "fn".to_owned(),
            },
        },
        // Disallowed: src/helper.rs::Service::bad_method calls serde_json::from_str
        CompilerExternalResolution {
            site: CompilerSite {
                unit: u_hlp,
                range: (12, 49, 12, 70),
                role: "call".to_owned(),
                spelling: "from_str".to_owned(),
            },
            target: CompilerExternalTarget {
                crate_name: "serde_json".to_owned(),
                qualified: "serde_json::from_str".to_owned(),
                kind: "fn".to_owned(),
            },
        },
        // Disallowed renamed call: src/app.rs::bad_direct_renamed calls my_alias::parse -> serde_json::from_str
        CompilerExternalResolution {
            site: CompilerSite {
                unit: u_app,
                range: (24, 14, 24, 19),
                role: "call".to_owned(),
                spelling: "parse".to_owned(),
            },
            target: CompilerExternalTarget {
                crate_name: "serde_json".to_owned(),
                qualified: "serde_json::from_str".to_owned(),
                kind: "fn".to_owned(),
            },
        },
        // Disallowed type reference: src/app.rs::bad_axum_type uses axum::http::StatusCode
        CompilerExternalResolution {
            site: CompilerSite {
                unit: u_app,
                range: (27, 38, 27, 48),
                role: "type".to_owned(),
                spelling: "StatusCode".to_owned(),
            },
            target: CompilerExternalTarget {
                crate_name: "axum".to_owned(),
                qualified: "axum::http::StatusCode".to_owned(),
                kind: "struct".to_owned(),
            },
        },
    ];

    code.record_compiler_facts(
        scan,
        &[u_imp, u_mcp, u_hlp, u_app, u_lib],
        &local_res,
        &ext_res,
    )
    .expect("record compiler facts");

    // 3. Verify `code_definition` resolves external crate call via `Bound::External`.
    let ext_sel = Selection::parse("src/app.rs:24:15").expect("parse ext select");
    let def = code
        .definition(&ext_sel, &filter)
        .expect("code definition on external call");
    assert_eq!(def.answers.len(), 1);
    match &def.answers[0].bound {
        Bound::External(ext) => {
            assert_eq!(ext.crate_name, "serde_json");
            assert_eq!(ext.qualified, "serde_json::from_str");
            assert_eq!(ext.kind, "fn");
        }
        other => panic!("expected Bound::External, got {other:?}"),
    }

    // 4. Evaluate 3 architecture rules at once via `Code::arch` (with Lean certificate export).
    let report = code
        .arch(&ArchRequest {
            filter: filter.clone(),
            rules: vec![
                ArchRule {
                    crate_name: "serde_json".to_owned(),
                    symbol_prefix: None,
                    allow: vec!["src/importer".to_owned()],
                    roles: vec![],
                    transitive: true,
                },
                ArchRule {
                    crate_name: "axum".to_owned(),
                    symbol_prefix: None,
                    allow: vec!["src/mcp".to_owned()],
                    roles: vec![],
                    transitive: true,
                },
                ArchRule {
                    crate_name: "axum".to_owned(),
                    symbol_prefix: Some("axum::serve".to_owned()),
                    allow: vec!["src/mcp".to_owned()],
                    roles: vec![],
                    transitive: true,
                },
            ],
            lean_certificate: true,
        })
        .expect("arch check");

    let cert = report
        .lean_certificate
        .as_deref()
        .expect("lean certificate emitted");
    assert!(cert.contains("import CodeArchCert"), "{cert}");
    assert!(cert.contains("def snapshot : ArchFacts where"), "{cert}");
    assert!(
        cert.contains("theorem snapshot_coherent : SnapshotCoherent snapshot"),
        "{cert}"
    );
    assert!(cert.contains("theorem cert_r0_d0_accepted :"), "{cert}");
    assert!(cert.contains("theorem cert_r0_d2_accepted :"), "{cert}");
    assert!(cert.contains("theorem cert_r0_t0_accepted :"), "{cert}");
    assert!(cert.contains("theorem cert_r0_t0_no_allowed :"), "{cert}");
    assert!(cert.contains("theorem cert_r1_d0_accepted :"), "{cert}");
    assert!(
        !cert.contains("theorem cert_r2_"),
        "clean rule_2 must emit zero violation certs: {cert}"
    );
    assert!(
        cert.contains("\"src/dead_cfg.rs\", false"),
        "uncovered unit must be marked covered=false: {cert}"
    );

    assert!(matches!(
        report.verdict,
        TerminationVerdict::WeaklyAcyclic { .. }
    ));
    assert_eq!(report.total_rust_units, 6);
    assert_eq!(report.rustc_covered_units, 5);
    assert_eq!(report.uncovered_rust_units, vec!["src/dead_cfg.rs"]);

    // R1: serde_json
    let r_json = &report.rules[0];
    assert_eq!(r_json.allowed_uses, 1);
    let direct_items: Vec<(&str, &str, &str)> = r_json
        .direct
        .iter()
        .map(|d| {
            (
                d.path.as_str(),
                d.enclosing_item.as_str(),
                d.spelling.as_str(),
            )
        })
        .collect();
    assert_eq!(
        direct_items,
        vec![
            ("src/app.rs", "bad_direct_renamed", "parse"),
            ("src/helper.rs", "leaky_parse", "from_str"),
            ("src/helper.rs", "bad_method", "from_str"),
        ],
        "direct serde_json violations must catch renamed direct + helper leaky + bad_method ONLY"
    );
    // Transitive: ONLY app::bad_transitive -> helper::leaky_parse!
    // MUST NOT include via_allowed_importer, via_pure_helper, via_ok_method, or local_shadow!
    assert_eq!(r_json.transitive.len(), 1);
    assert_eq!(r_json.transitive[0].path, "src/app.rs");
    assert_eq!(r_json.transitive[0].item, "bad_transitive");
    assert_eq!(
        r_json.transitive[0].witness,
        vec!["leaky_parse (src/helper.rs:5)"]
    );
    assert_eq!(
        r_json.transitive[0].terminal_qualified,
        "serde_json::from_str"
    );

    // R2: whole-crate axum catches src/app.rs::bad_axum_type
    let r_axum = &report.rules[1];
    assert_eq!(r_axum.allowed_uses, 1);
    assert_eq!(r_axum.direct.len(), 1);
    assert_eq!(r_axum.direct[0].enclosing_item, "bad_axum_type");
    assert_eq!(r_axum.direct[0].role, "type");
    assert_eq!(r_axum.direct[0].qualified, "axum::http::StatusCode");

    // R3: symbol-scoped axum::serve is clean in covered units (StatusCode does not match axum::serve!)
    let r_serve = &report.rules[2];
    assert_eq!(r_serve.allowed_uses, 1);
    assert!(r_serve.direct.is_empty());
    assert!(r_serve.transitive.is_empty());

    // 5. MCP `code_arch` dispatch (default `lean_certificate: false`) renders coverage,
    //    uncovered units, direct, and transitive cleanly without leaking safe items.
    let mcp = CodeMcp::new(pile, Some(key));
    let mut rendered = String::new();
    {
        let mut emit = |part: Part| -> anyhow::Result<()> {
            if let Part::Text { text } = part {
                rendered.push_str(&text);
            }
            Ok(())
        };
        let mut out = Out::new(&mut emit);
        let args = anybytes::Bytes::from_source(
            serde_json::to_vec(&json!({
                "repo": "demo",
                "at": commit,
                "rules": [
                    {"crate": "serde_json", "allow": ["src/importer"]},
                    {"crate": "axum", "symbol_prefix": "axum::serve", "allow": ["src/mcp"]}
                ]
            }))
            .expect("encode args"),
        );
        mcp.call("code_arch", args, &mut out)
            .expect("mcp code_arch");
    }
    assert!(
        !rendered.contains("lean certificate (import CodeArchCert):"),
        "default code_arch must omit Lean certificate: {rendered}"
    );
    assert!(
        rendered.contains("coverage: 5/6 Rust units compiler-covered (rustc-v1)"),
        "{rendered}"
    );
    assert!(
        rendered.contains("uncovered Rust units (unknown, 1): src/dead_cfg.rs"),
        "{rendered}"
    );
    assert!(
        rendered.contains("bad_direct_renamed  spelled `parse` [call] -> serde_json::from_str"),
        "{rendered}"
    );
    assert!(
        rendered
            .contains("bad_transitive  via leaky_parse (src/helper.rs:5) -> serde_json::from_str"),
        "{rendered}"
    );
    assert!(
        rendered.contains("NO VIOLATIONS IN COVERED UNITS (incomplete coverage)"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("via_allowed_importer"),
        "allowed importer caller must not appear: {rendered}"
    );
    assert!(
        !rendered.contains("via_pure_helper"),
        "pure helper caller must not appear: {rendered}"
    );
    assert!(
        !rendered.contains("via_ok_method"),
        "ok_method caller must not appear: {rendered}"
    );
    assert!(
        !rendered.contains("local_shadow"),
        "same-named local module must not appear: {rendered}"
    );

    // 6. MCP `code_arch` with `lean_certificate: true` appends the verbatim CodeArchCert module.
    let mut rendered_lean = String::new();
    {
        let mut emit = |part: Part| -> anyhow::Result<()> {
            if let Part::Text { text } = part {
                rendered_lean.push_str(&text);
            }
            Ok(())
        };
        let mut out = Out::new(&mut emit);
        let args = anybytes::Bytes::from_source(
            serde_json::to_vec(&json!({
                "repo": "demo",
                "at": commit,
                "lean_certificate": true,
                "rules": [
                    {"crate": "serde_json", "allow": ["src/importer"]},
                    {"crate": "axum", "symbol_prefix": "axum::serve", "allow": ["src/mcp"]}
                ]
            }))
            .expect("encode args"),
        );
        mcp.call("code_arch", args, &mut out)
            .expect("mcp code_arch with lean_certificate");
    }
    assert!(
        rendered_lean.contains("lean certificate (import CodeArchCert):"),
        "{rendered_lean}"
    );
    assert!(
        rendered_lean.contains("evalExplanation snapshot rule_0"),
        "{rendered_lean}"
    );
    assert!(
        rendered_lean.contains("#print axioms cert_r0_t0_no_allowed"),
        "{rendered_lean}"
    );
}
