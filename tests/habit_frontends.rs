use std::path::{Path, PathBuf};
use std::process::Command;

use faculties::habits::{self, DeclaredState, Habits};
use faculties::mcp::{Faculty, InvalidArguments};
use faculties::out::{Out, Part};
use faculties::relations::{ProfileInput, Relations};
use faculties::storage::initialize_signer;
use serde_json::json;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("habit.pile");
    let key = directory.path().join("habit.key");
    std::fs::File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    (directory, pile, key)
}

fn call(faculty: &dyn Faculty, name: &str, args: serde_json::Value) -> String {
    let mut text = String::new();
    faculty
        .call(
            name,
            serde_json::to_vec(&args).unwrap().into(),
            &mut Out::new(&mut |part| {
                let Part::Text { text: emitted } = part else {
                    panic!("unexpected media");
                };
                text.push_str(&emitted);
                Ok(())
            }),
        )
        .unwrap();
    text
}

fn cli(pile: &Path, key: &Path, args: &[&str]) -> String {
    let result = Command::new(env!("CARGO_BIN_EXE_habit"))
        .arg("--pile")
        .arg(pile)
        .arg("--key")
        .arg(key)
        .args(args)
        .env("PERSONA", "ambient-not-a-target")
        .env_remove("PILE")
        .env_remove("DRIVE_ENDPOINT")
        .env_remove("DRIVE_KEY")
        .output()
        .unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    String::from_utf8(result.stdout).unwrap()
}

#[test]
fn explicit_persona_targets_are_literal_and_shared_by_cli_and_mcp() {
    let (_directory, pile, key) = fixture();
    let relations = Relations::new(pile.clone(), Some(key.clone()));
    let cc = relations
        .add(
            ProfileInput {
                label: "@cc".into(),
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .person;
    let gpt = relations
        .add(
            ProfileInput {
                label: "gpt".into(),
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap()
        .person;
    let cc_id = format!("{cc:x}");
    let gpt_id = format!("{gpt:x}");
    let added = cli(
        &pile,
        &key,
        &[
            "add",
            "scoped",
            "--when",
            "every 1h",
            "--nudge",
            "inspect me",
            "--persona",
            "@cc",
            "--persona",
            &gpt_id,
            "--persona",
            "@cc",
        ],
    );
    assert!(added.contains(&cc_id) && added.contains(&gpt_id), "{added}");
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    let observed = operations.show("scoped").unwrap();
    let mut expected = vec![cc, gpt];
    expected.sort_unstable();
    assert_eq!(observed.definition.personas, expected);

    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    let repeated = call(
        &mcp,
        "habit_add",
        json!({
            "label":"scoped", "when":"every 1h", "nudge":"inspect me",
            "personas":["gpt", "@cc", cc_id],
        }),
    );
    assert!(repeated.contains("already present"), "{repeated}");
    assert!(
        repeated.contains(&cc_id) && repeated.contains(&gpt_id),
        "{repeated}"
    );
    assert_eq!(operations.list(false).unwrap().entries.len(), 1);
    let shown = call(&mcp, "habit_show", json!({"habit":"scoped"}));
    assert_eq!(shown, cli(&pile, &key, &["show", "scoped"]));
    assert!(shown.contains("personas:") && shown.contains(&cc_id) && shown.contains(&gpt_id));
}

#[test]
fn absent_or_empty_persona_targets_are_global_even_with_ambient_persona() {
    let (_directory, pile, key) = fixture();
    let added = cli(
        &pile,
        &key,
        &[
            "add",
            "cli-global",
            "--when",
            "every 1h",
            "--nudge",
            "everyone",
        ],
    );
    assert!(added.contains("personas: everyone"), "{added}");
    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    let omitted = call(
        &mcp,
        "habit_add",
        json!({"label":"mcp-global", "when":"every 1h", "nudge":"everyone"}),
    );
    assert!(omitted.contains("personas: everyone"), "{omitted}");
    let empty = call(
        &mcp,
        "habit_add",
        json!({"label":"mcp-empty", "when":"every 1h", "nudge":"everyone", "personas":[]}),
    );
    assert!(empty.contains("personas: everyone"), "{empty}");
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    for label in ["cli-global", "mcp-global", "mcp-empty"] {
        assert!(operations
            .show(label)
            .unwrap()
            .definition
            .personas
            .is_empty());
        let shown = call(&mcp, "habit_show", json!({"habit":label}));
        assert!(shown.contains("personas:    everyone"), "{shown}");
    }
    let schema: serde_json::Value = serde_json::from_str(
        mcp.tools()
            .iter()
            .find(|tool| tool.name == "habit_add")
            .unwrap()
            .input_schema,
    )
    .unwrap();
    assert_eq!(schema["properties"]["personas"]["default"], json!([]));
}

#[test]
fn mcp_listing_is_passive_and_evaluation_is_explicit() {
    let (directory, pile, key) = fixture();
    let marker = directory.path().join("predicate-runs");
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    operations
        .add(
            "observe",
            &format!("when printf x >> '{}'", marker.display()),
            "inspect me",
            None,
            &[],
            &[],
        )
        .unwrap();
    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    let passive = call(&mcp, "habit_list", json!({}));
    assert!(passive.contains("unevaluated"), "{passive}");
    assert!(!marker.exists());
    assert!(operations.list(false).unwrap().entries[0].state.is_none());
    assert!(!marker.exists());
    assert!(call(&mcp, "habit_show", json!({"habit":"observe"})).contains("inspect me"));
    assert!(!marker.exists());
    let due = call(&mcp, "habit_due", json!({}));
    assert!(due.contains("observe: inspect me"), "{due}");
    assert_eq!(std::fs::read(&marker).unwrap(), b"x");
    call(&mcp, "habit_list", json!({"evaluate_conditions":true}));
    assert_eq!(std::fs::read(&marker).unwrap(), b"xx");
    let cli = Command::new(env!("CARGO_BIN_EXE_habit"))
        .arg("--pile")
        .arg(&pile)
        .arg("--key")
        .arg(&key)
        .arg("list")
        .env_remove("DRIVE_ENDPOINT")
        .env_remove("DRIVE_KEY")
        .output()
        .unwrap();
    assert!(
        cli.status.success(),
        "{}",
        String::from_utf8_lossy(&cli.stderr)
    );
    assert_eq!(
        std::fs::read(&marker).unwrap(),
        b"xxx",
        "CLI list retains evaluation"
    );
}

#[test]
fn literal_prose_and_resident_script_bytes_are_preserved_without_execution() {
    let (_directory, pile, key) = fixture();
    let script = b"#!/bin/sh\nprintf 'should not run'\n";
    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    let host = _directory.path().join("check.sh");
    std::fs::write(&host, script).unwrap();
    let files = faculties::files::Files::new(pile.clone(), Some(key.clone()));
    let mut report = String::new();
    files
        .add_path(
            &host,
            None,
            &[],
            false,
            &mut faculties::out::Out::new(&mut |part| {
                if let Part::Text { text } = part {
                    report.push_str(&text);
                }
                Ok(())
            }),
        )
        .unwrap();
    let file_id = report
        .lines()
        .find_map(|line| line.strip_prefix("Import: "))
        .unwrap()
        .trim()
        .to_owned();
    for (label, source) in [
        ("literal", json!({"script_path": host})),
        ("by-file", json!({"script_file_id": file_id})),
        (
            "by-text",
            json!({"script": std::str::from_utf8(script).unwrap()}),
        ),
    ] {
        let mut args = json!({"label":label, "when":"when @script", "nudge":"@/not-a-file"});
        args.as_object_mut()
            .unwrap()
            .extend(source.as_object().unwrap().clone());
        call(&mcp, "habit_add", args);
    }
    let operations = Habits::new(pile, Some(key));
    for label in ["literal", "by-file", "by-text"] {
        let observed = operations.show(label).unwrap();
        assert_eq!(observed.definition.nudge, "@/not-a-file");
        assert_eq!(observed.definition.condition, "when @script");
        assert_eq!(observed.definition.script.unwrap().bytes, script, "{label}");
    }
    assert!(call(&mcp, "habit_check", json!({})).contains("3 definitions"));
}

#[test]
fn definition_history_label_ambiguity_and_state_noops_survive_both_frontends() {
    let (_directory, pile, key) = fixture();
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    let first = operations
        .add("repeat", "every 1h", "first", None, &[], &[])
        .unwrap();
    let duplicate = operations
        .add("repeat", "every 1h", "first", None, &[], &[])
        .unwrap();
    assert_eq!(first.id, duplicate.id);
    assert!(duplicate.already_present);
    let second = operations
        .add("repeat", "every 1h", "second", None, &[], &[])
        .unwrap();
    assert!(operations.show("repeat").is_err());
    let joined = operations
        .add(
            "repeat",
            "every 1h",
            "joined",
            None,
            &[format!("{:x}", first.id), format!("{:x}", second.id)],
            &[],
        )
        .unwrap();
    assert_eq!(operations.list(false).unwrap().entries.len(), 1);
    assert!(
        operations
            .show(&format!("{:x}", first.id))
            .unwrap()
            .superseded
    );
    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    assert!(call(&mcp, "habit_pause", json!({"habit":"repeat"})).contains("paused"));
    assert!(operations
        .set_state("repeat", DeclaredState::Paused)
        .unwrap()
        .event
        .is_none());
    assert!(call(&mcp, "habit_resume", json!({"habit":"repeat"})).contains("active"));
    assert!(operations
        .set_state("repeat", DeclaredState::Active)
        .unwrap()
        .event
        .is_none());
    assert!(call(&mcp, "habit_done", json!({"habit":"repeat"})).contains("done repeat"));
    // Historical lookup keeps every definition (each stays showable by id), but
    // a label names its live revision: once `joined` supersedes both heads,
    // `show` by label resolves to it, as the state-changing calls above do.
    assert_eq!(operations.show("repeat").unwrap().definition.id, joined.id);
    assert_eq!(
        operations
            .show(&format!("{:x}", joined.id))
            .unwrap()
            .definition
            .id,
        joined.id
    );
    assert!(!operations.list(true).unwrap().entries[0]
        .state
        .as_ref()
        .unwrap()
        .is_due());
}

#[test]
fn invalid_transport_arguments_do_not_touch_absent_storage() {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("absent.pile");
    let mcp = habits::mcp::Habits::new(pile.clone(), None);
    assert_eq!(mcp.tools().len(), 8);
    for (name, input) in [
        ("habit_list", r#"{"evaluate_conditions":"true"}"#),
        (
            "habit_list",
            r#"{"evaluate_conditions":true,"evaluate_conditions":false}"#,
        ),
        (
            "habit_add",
            r#"{"label":"x","when":"every 1h","nudge":"n","script_base64":"Yg=="}"#,
        ),
        (
            "habit_add",
            r#"{"label":"x","when":"every 1h","nudge":"n","script_path":"/no/such/script"}"#,
        ),
        (
            "habit_add",
            r#"{"label":"x","when":"every 1h","nudge":"n","script_path":"relative.sh"}"#,
        ),
        (
            "habit_add",
            r#"{"label":"x","when":"every 1h","nudge":"n","script":"true","script_path":"/a"}"#,
        ),
        (
            "habit_add",
            r#"{"label":"x","when":"every 1h","nudge":"n","personas":"cc"}"#,
        ),
        (
            "habit_add",
            r#"{"label":"x","when":"every 1h","nudge":"n","personas":[42]}"#,
        ),
        ("habit_due", r#"{"persona":"server"}"#),
        ("habit_show", r#"{}"#),
    ] {
        let error = mcp
            .call(
                name,
                input.to_owned().into(),
                &mut Out::new(&mut |_| panic!("invalid input emitted")),
            )
            .unwrap_err();
        assert!(
            error.downcast_ref::<InvalidArguments>().is_some(),
            "{error:#}"
        );
        assert!(!pile.exists());
    }
}

#[test]
fn delivery_failure_does_not_repeat_an_authored_definition() {
    let (_directory, pile, key) = fixture();
    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    let error = mcp
        .call(
            "habit_add",
            serde_json::to_vec(&json!({"label":"one", "when":"every 1h", "nudge":"once"}))
                .unwrap()
                .into(),
            &mut Out::new(&mut |_| anyhow::bail!("broken transport")),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("broken transport"));
    let operations = Habits::new(pile, Some(key));
    let report = operations.list(false).unwrap();
    assert_eq!(report.entries.len(), 1);
    let repeated = operations
        .add("one", "every 1h", "once", None, &[], &[])
        .unwrap();
    assert_eq!(repeated.id, report.entries[0].row.id);
    assert!(repeated.already_present);
}

/// Set union has no order, so `habit check` must read a completion that
/// arrived before its definition, and say so beside the answer rather than
/// call the collection invalid.
#[test]
fn check_reads_a_completion_that_arrives_before_its_definition() {
    let (_directory, pile, key) = fixture();
    let (definition, habit) =
        habits::habit_fragment("early", "every 1h", "do it", None, &[], &[]).unwrap();
    let (completion, _) =
        habits::completion_fragment(habit, faculties::clock::point_now().unwrap()).unwrap();
    habits::publish(&pile, Some(&key), completion).unwrap();

    let result = Command::new(env!("CARGO_BIN_EXE_habit"))
        .arg("--pile")
        .arg(&pile)
        .arg("--key")
        .arg(&key)
        .arg("check")
        .env_remove("DRIVE_ENDPOINT")
        .env_remove("DRIVE_KEY")
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&result.stderr);
    assert!(result.status.success(), "{stderr}");
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains("0 definitions"), "{stdout}");
    assert!(stdout.contains("1 completions"), "{stdout}");
    assert!(stderr.contains(&format!("{habit:x}")), "{stderr}");
    assert!(stderr.contains("no known definition"), "{stderr}");

    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    let mut parts = Vec::new();
    mcp.call(
        "habit_check",
        serde_json::to_vec(&json!({})).unwrap().into(),
        &mut Out::new(&mut |part| {
            parts.push(part);
            Ok(())
        }),
    )
    .unwrap();
    assert!(parts.iter().any(|part| matches!(
        part,
        Part::Note { text } if text.contains("no known definition")
    )));

    habits::publish(&pile, Some(&key), definition).unwrap();
    let checked = cli(&pile, &key, &["check"]);
    assert!(checked.contains("1 definitions (1 live"), "{checked}");
    let listed = Habits::new(pile, Some(key)).list(false).unwrap();
    assert_eq!(listed.entries.len(), 1);
    assert_eq!(listed.entries[0].row.completed_at.len(), 1);
}

#[test]
fn explicit_cli_pile_reaches_predicate_without_ambient_pile() {
    let (_directory, pile, key) = fixture();
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    let quoted = |path: &Path| format!("'{}'", path.display().to_string().replace('\'', "'\\''"));
    operations
        .add(
            "pile-context",
            &format!(
                "when test \"$PILE\" = {} && test \"$PWD\" = {}",
                quoted(&pile),
                quoted(pile.parent().unwrap())
            ),
            "context reached predicate",
            None,
            &[],
            &[],
        )
        .unwrap();
    let due = cli(&pile, &key, &["due"]);
    assert!(due.contains("context reached predicate"), "{due}");
}

#[test]
fn failed_predicate_is_diagnostic_and_pause_still_short_circuits_it() {
    let (_directory, pile, key) = fixture();
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    operations
        .add(
            "unreadable",
            "when echo 'status unavailable' >&2; exit 2",
            "must not be announced as due",
            None,
            &[],
            &[],
        )
        .unwrap();
    assert!(matches!(
        operations.list(true).unwrap().entries[0].state.as_ref(),
        Some(habits::State::Failed(error)) if error.contains("status unavailable")
    ));
    let due = Command::new(env!("CARGO_BIN_EXE_habit"))
        .arg("--pile")
        .arg(&pile)
        .arg("--key")
        .arg(&key)
        .arg("due")
        .env_remove("PILE")
        .env_remove("DRIVE_ENDPOINT")
        .output()
        .unwrap();
    assert!(!due.status.success());
    assert!(String::from_utf8_lossy(&due.stderr).contains("status unavailable"));
    assert!(!String::from_utf8_lossy(&due.stdout).contains("must not be announced as due"));
    operations
        .set_state("unreadable", DeclaredState::Paused)
        .unwrap();
    assert_eq!(
        operations.list(true).unwrap().entries[0].state,
        Some(habits::State::Paused)
    );
}

#[test]
fn deferred_is_neutral_in_both_frontends_and_does_not_hide_due_or_errors() {
    let (_directory, pile, key) = fixture();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let payload = json!({"version":1,"result":"deferred","reason":"refresh pending",
        "attempt":"fixture-attempt","started_at":0,"expires_at":now + 3600});
    let mcp = habits::mcp::Habits::new(pile.clone(), Some(key.clone()));
    call(
        &mcp,
        "habit_add",
        json!({
            "label":"pending", "when":format!("when-result-v1 printf '%s' '{payload}'"),
            "nudge":"not confirmed"
        }),
    );
    let passive = call(&mcp, "habit_list", json!({}));
    assert!(passive.contains("unevaluated"));
    assert!(!passive.contains("deferred:"));
    for text in [
        call(&mcp, "habit_list", json!({"evaluate_conditions":true})),
        call(&mcp, "habit_due", json!({})),
        cli(&pile, &key, &["list"]),
        cli(&pile, &key, &["due"]),
    ] {
        assert!(
            text.contains("deferred") && text.contains("refresh pending"),
            "{text}"
        );
        assert!(!text.contains("nothing due"), "{text}");
        assert!(!text.contains("ERROR"), "{text}");
    }
    let due = call(&mcp, "habit_due", json!({}));
    assert!(
        due.contains("no confirmed due; 1 deferred reading(s)"),
        "{due}"
    );
    let operations = Habits::new(pile.clone(), Some(key.clone()));
    operations
        .add("confirmed", "when true", "confirmed action", None, &[], &[])
        .unwrap();
    operations
        .add(
            "broken",
            "when echo genuine-failure >&2; exit 2",
            "never announce",
            None,
            &[],
            &[],
        )
        .unwrap();
    let mut text = String::new();
    let error = mcp
        .call(
            "habit_due",
            b"{}".to_vec().into(),
            &mut Out::new(&mut |part| {
                if let Part::Text { text: emitted } = part {
                    text.push_str(&emitted);
                }
                Ok(())
            }),
        )
        .unwrap_err();
    assert!(error.to_string().contains("could not be evaluated"));
    assert!(text.contains("refresh pending"), "{text}");
    assert!(text.contains("confirmed action"), "{text}");
    assert!(text.contains("genuine-failure"), "{text}");
    assert!(!text.contains("never announce"), "{text}");
    let result = Command::new(env!("CARGO_BIN_EXE_habit"))
        .arg("--pile")
        .arg(&pile)
        .arg("--key")
        .arg(&key)
        .arg("due")
        .env_remove("PILE")
        .env_remove("DRIVE_ENDPOINT")
        .env_remove("DRIVE_KEY")
        .output()
        .unwrap();
    assert!(!result.status.success());
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(stdout.contains("refresh pending") && stdout.contains("confirmed action"));
    assert!(String::from_utf8_lossy(&result.stderr).contains("genuine-failure"));
}
