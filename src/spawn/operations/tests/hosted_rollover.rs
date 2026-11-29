use super::*;
use serde_json::{json, Value};

const CODEX_THREAD: &str = "019c3438-070a-7070-9080-000000000001";
const CODEX_ROLLOUT: &str = "019c3438-070a-7070-9080-000000000002";
const CODEX_TURN: &str = "019c3438-070a-7070-9080-000000000003";
const TEXT: &str = "A disposable predecessor turn.";

fn provider_failure() -> Exit {
    Exit::from_systemd("exited", "1", "exit-code")
}

fn claude_result(launched: &Launched, session: &str, reason: &str, is_error: bool) {
    std::fs::write(
        &launched.report,
        json!({
            "type": "result", "subtype": "success", "session_id": session,
            "terminal_reason": reason, "is_error": is_error,
            "result": TEXT, "usage": {}, "modelUsage": {}
        })
        .to_string(),
    )
    .unwrap();
}

fn codex_transcript(f: &Fixture, launched: &Launched, terminal: Option<Value>) {
    let home =
        crate::spawn::hosted::codex_home(&f.spawn.launch.state_dir, &launched.name, launched.run);
    assert!(
        home.join("config.toml").is_file(),
        "Spawn did not make this home"
    );
    let day = home.join("sessions/2026/11/29");
    std::fs::create_dir_all(&day).unwrap();
    let record = |kind: &str, payload: Value| json!({"timestamp": "2026-11-29T11:00:00Z", "type": kind, "payload": payload});
    let mut rows = vec![
        record(
            "session_meta",
            json!({
                "id": CODEX_ROLLOUT, "session_id": CODEX_THREAD, "source": "exec",
            }),
        ),
        record(
            "event_msg",
            json!({"type": "task_started", "turn_id": CODEX_TURN}),
        ),
        record(
            "response_item",
            json!({
                "type": "message", "role": "user",
                "content": [{"type": "input_text", "text": TEXT}],
            }),
        ),
    ];
    if let Some(terminal) = terminal {
        rows.push(record("event_msg", terminal));
    }
    let mut contents = rows
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    contents.push('\n');
    std::fs::write(
        day.join(format!("rollout-2026-11-29T11-00-00-{CODEX_ROLLOUT}.jsonl")),
        contents,
    )
    .unwrap();
}

fn codex_end(error: Value) -> Value {
    json!({"type": "task_complete", "turn_id": CODEX_TURN, "error": error})
}

#[test]
fn hosted_rollover_archives_the_bound_predecessor_then_starts_one_fresh_life() {
    for provider in [Provider::Claude, Provider::Codex] {
        let f = fixture();
        let mut request = f.request("A disposable hosted rollover brief.");
        request.provider = provider;
        let first = f.spawn.run(&request).unwrap();
        let session = match provider {
            Provider::Claude => {
                let session = claude_session_in_script(&f, &first).unwrap();
                claude_transcript(&f, &session, TEXT);
                claude_result(&first, &session, "prompt_too_long", true);
                session
            }
            Provider::Codex => {
                codex_transcript(
                    &f,
                    &first,
                    Some(codex_end(
                        json!({"codex_error_info": "context_window_exceeded"}),
                    )),
                );
                CODEX_THREAD.to_owned()
            }
            _ => unreachable!(),
        };
        let locator = format!("session/{session}");
        set_unit(&f, "inactive");
        settle_as(&f, &first, provider_failure()).unwrap();
        let ended = newest_run(&f.spawn, &first);
        assert_eq!(ended.source_locator, [locator.clone()]);
        assert_eq!(ended.archive_end, ended.archive_imported);
        assert!(ended.archive_imported.iter().any(|&bytes| bytes > 0));
        assert!(archive_thread(&f, &locator).contains(TEXT));
        assert!(ended.life_occupancy.is_empty() && ended.life_limit.is_empty());
        assert_eq!(ended.exit_code, [1]);
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);

        let NextLife::Started(second) = next(&f, &first.name, first.run).unwrap() else {
            panic!("the capacity end did not start a successor");
        };
        assert_eq!(second.spawn, first.spawn);
        assert_eq!(second.name, first.name);
        assert_ne!(second.run, first.run);
        let prompt = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
        assert!(prompt.contains("## Your previous life"));
        assert!(prompt.contains(&format!("archive thread {locator} --tail 40")));
        match provider {
            Provider::Claude => assert_ne!(claude_session_in_script(&f, &second), Some(session)),
            Provider::Codex => {
                let home = crate::spawn::hosted::codex_home(
                    &f.spawn.launch.state_dir,
                    &second.name,
                    second.run,
                );
                assert!(home.join("config.toml").is_file());
                assert!(!home.join("sessions").exists());
            }
            _ => unreachable!(),
        }
        set_unit(&f, "inactive");
        assert!(matches!(
            next(&f, &first.name, first.run).unwrap(),
            NextLife::AlreadyStarted(run) if run == second.run
        ));
        assert_eq!(f.launcher.started.lock().unwrap().len(), 2);
    }
}

#[test]
fn hosted_rollover_refuses_a_claude_capacity_result_without_a_readable_archive() {
    let f = fixture();
    let first = f
        .spawn
        .run(&f.request("A Claude transcript still away."))
        .unwrap();
    let session = claude_session_in_script(&f, &first).unwrap();
    claude_result(&first, &session, "prompt_too_long", true);
    set_unit(&f, "inactive");
    let _ = settle_as(&f, &first, provider_failure());
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
    assert!(next(&f, &first.name, first.run).is_err());
    claude_transcript(&f, &session, TEXT);
    settle_as(&f, &first, provider_failure()).unwrap();
    assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
}

#[test]
fn hosted_rollover_keeps_normal_error_and_operator_stops_distinct() {
    for (error, exit) in [
        (
            Some(json!({"codex_error_info": "other"})),
            provider_failure(),
        ),
        (
            Some(
                json!({"codex_error_info": {"response_too_many_failed_attempts": {
                    "http_status_code": 429
                }}}),
            ),
            provider_failure(),
        ),
        (
            Some(json!({"codex_error_info": "context_window_exceeded"})),
            Exit::from_systemd("killed", "TERM", "signal"),
        ),
        (None, clean()),
    ] {
        let f = fixture();
        let mut request = f.request("A disposable ordinary Codex run.");
        request.provider = Provider::Codex;
        let first = f.spawn.run(&request).unwrap();
        codex_transcript(&f, &first, Some(codex_end(error.unwrap_or(Value::Null))));
        set_unit(&f, "inactive");
        settle_as(&f, &first, exit).unwrap();
        let ended = newest_run(&f.spawn, &first);
        assert_eq!(ended.source_locator, [format!("session/{CODEX_THREAD}")]);
        assert_eq!(ended.archive_imported, ended.archive_end);
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
    }
}
