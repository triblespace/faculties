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
fn hosted_rollover_archives_the_bound_predecessor_then_starts_one_fresh_context() {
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
        assert!(ended.context_occupancy.is_empty() && ended.context_limit.is_empty());
        assert_eq!(ended.exit_code, [1]);
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);

        let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
            panic!("the capacity end did not start a successor");
        };
        assert_eq!(second.spawn, first.spawn);
        assert_eq!(second.name, first.name);
        assert_ne!(second.run, first.run);
        let prompt = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
        assert!(prompt.contains("## Your previous context"));
        assert!(prompt.contains(&format!("in the Archive as `{locator}`")));
        assert!(!prompt.contains("--tail"), "no fixed read: {prompt}");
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
            NextContext::AlreadyStarted(run) if run == second.run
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
        assert!(!ended.provider_error_ended);
        assert!(f.launcher.waiters.lock().unwrap().is_empty());
    }
}

#[test]
fn codex_http_429_is_provider_error_not_capacity_limit_and_rolls_to_another_provider() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    record_fresh_quota(&f, PROVIDER_CLAUDE, 15.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 95.0);

    let mut request = f.request("A Codex run that hits HTTP 429.");
    request.provider = Provider::Codex;
    let first = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &first,
        Some(codex_end(json!({
            "codex_error_info": {"response_too_many_failed_attempts": {"http_status_code": 429}}
        }))),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();
    let ended = newest_run(&f.spawn, &first);
    assert!(!ended.limit_ended, "HTTP 429 is not a context limit end");
    assert!(ended.provider_error_ended);
    assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("HTTP 429 did not roll over to another provider");
    };
    assert_eq!(second.provider, Provider::Claude);
}

#[test]
fn repeated_non_provider_task_crash_never_rolls_over_or_switches_provider() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    record_fresh_quota(&f, PROVIDER_CLAUDE, 10.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 10.0);

    let mut request = f.request("A task that crashes twice on a non-provider error.");
    request.provider = Provider::Codex;
    let first = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &first,
        Some(codex_end(json!({"codex_error_info": "other"}))),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();
    assert!(!newest_run(&f.spawn, &first).provider_error_ended);
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
    assert!(next(&f, &first.name, first.run).is_err());

    let second = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &second,
        Some(codex_end(json!({"codex_error_info": "other"}))),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &second, provider_failure()).unwrap();
    assert!(!newest_run(&f.spawn, &second).provider_error_ended);
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
    assert!(next(&f, &second.name, second.run).is_err());
}

/// A Claude transcript of timed turns, `(uuid, parent, role, at, text)`.
fn claude_timed_transcript(
    f: &Fixture,
    session: &str,
    turns: &[(&str, Option<&str>, &str, Epoch, &str)],
) {
    let project = f.directory.path().join("claude-projects/-lane");
    std::fs::create_dir_all(&project).unwrap();
    let mut contents = String::new();
    for (uuid, parent, role, at, text) in turns {
        let (year, month, day, hour, minute, second, nanos) =
            Epoch::from_tai_duration(at.to_tai_duration()).to_gregorian_utc();
        let millis = nanos / 1_000_000;
        let at =
            format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}");
        let message = match *role {
            "user" => json!({"role": "user", "content": text}),
            _ => json!({
                "role": "assistant", "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": text}], "usage": {"input_tokens": 2}
            }),
        };
        contents.push_str(
            &json!({
                "type": role, "sessionId": session, "uuid": uuid, "parentUuid": parent,
                "timestamp": format!("{at}Z"), "message": message,
            })
            .to_string(),
        );
        contents.push('\n');
    }
    std::fs::write(project.join(format!("{session}.jsonl")), contents).unwrap();
}

/// The archived node a source record with `uuid` of `session` became.
fn node_of(f: &Fixture, session: &str, text: &str) -> Id {
    let thread = archive_thread(f, &format!("session/{session}"));
    assert!(thread.contains(text), "{thread}");
    let nodes = crate::spawn::operations::observe_scope(
        &f.storage,
        crate::schemas::blockdag::DEFAULT_SCOPE_ID,
        "Archive",
        |facts, reader, _| {
            use crate::schemas::blockdag as archive_schema;
            let found: std::collections::BTreeSet<Id> = find!(
                (node: Id, handle: TextHandle),
                pattern!(facts, [
                    { ?node @ archive_schema::block::holds: _?fact },
                    { _?fact @ archive_schema::content_fact::payload: ?handle }
                ])
            )
            .filter(|(_, handle)| read_text(reader, *handle).is_some_and(|stored| stored == text))
            .map(|(node, _)| node)
            .collect();
            Ok(found.into_iter().collect::<Vec<_>>())
        },
    )
    .unwrap();
    let [node] = nodes.as_slice() else {
        panic!("{} nodes hold {text:?}", nodes.len());
    };
    *node
}

fn tick() -> Epoch {
    std::thread::sleep(std::time::Duration::from_millis(20));
    crate::clock::now().unwrap()
}

/// A next context is told where its predecessor's journal stopped, as a
/// starting hint: the newest memory the predecessor wrote in its context, and
/// the first archived node after it. A sparse late memory leaves an earlier
/// turn unwritten, so the section still names the whole context and its
/// conversation. A predecessor that wrote no memory is told as such.
#[test]
fn a_next_context_is_told_where_its_predecessors_journal_stopped_as_a_hint() {
    for remembers in [true, false] {
        let f = fixture();
        let first = f
            .spawn
            .run(&f.request("A hosted life that writes one late memory."))
            .unwrap();
        let session = claude_session_in_script(&f, &first).unwrap();
        let early = tick();
        let early_reply = tick();
        let memory_start = tick();
        let memory_end = tick();
        let late = tick();
        let late_reply = tick();
        claude_timed_transcript(
            &f,
            &session,
            &[
                (
                    "u1",
                    None,
                    "user",
                    early,
                    "an earlier decision, never remembered",
                ),
                ("a1", Some("u1"), "assistant", early_reply, "decided early"),
                ("u2", Some("a1"), "user", late, "a turn after the memory"),
                ("a2", Some("u2"), "assistant", late_reply, "the last reply"),
            ],
        );
        let memory = remembers.then(|| {
            crate::memory::Memory::with_storage(f.storage.clone())
                .create_by(
                    "A late memory of this context.",
                    Some((memory_start, memory_end)),
                    &[],
                    Some(&first.name),
                )
                .unwrap()
        });
        // A memory the same persona wrote before this context is not its stop.
        claude_result(&first, &session, "prompt_too_long", true);
        set_unit(&f, "inactive");
        settle_as(&f, &first, provider_failure()).unwrap();
        let after = node_of(&f, &session, "a turn after the memory");

        let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
            panic!("no successor");
        };
        let prompt = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
        let section = &prompt[prompt.find("## Your previous context").unwrap()..];
        let section = &section[..section.find("# Brief").unwrap_or(section.len())];
        // The exact conversation and the whole context stay named.
        let locator = format!("session/{session}");
        assert!(section.contains(&format!("`{locator}`")), "{section}");
        let run = f
            .spawn
            .show(&first.name)
            .unwrap()
            .runs
            .into_iter()
            .find(|run| run.id == first.run)
            .unwrap();
        let (context_start, _) = run
            .started
            .unwrap()
            .try_from_inline::<(Epoch, Epoch)>()
            .unwrap();
        assert!(
            section.contains(&{
                let (year, month, day, hour, minute, second, _) =
                    Epoch::from_tai_duration(context_start.to_tai_duration()).to_gregorian_utc();
                format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
            }),
            "the context's start: {section}"
        );
        match memory {
            Some(memory) => {
                assert!(section.contains(&format!("{:x}", memory.id)), "{section}");
                assert!(section.contains(&format!("{after:X}")), "{section}");
                assert!(
                    section.contains("The newest memory it wrote in that context"),
                    "{section}"
                );
            }
            None => {
                assert!(
                    section.contains("wrote no memory in that context"),
                    "{section}"
                );
                assert!(!section.contains(&format!("{after:X}")), "{section}");
            }
        }
    }
}

/// A next context asks for the cover its predecessor asked for: the same
/// share of the same window, so the same journal budget.
#[test]
fn a_next_context_keeps_its_predecessors_cover_sizing() {
    let f = fixture_rendering(filled(1_000));
    let mut request = f.request("A sized hosted life.");
    request.cover = CoverWish {
        percent: Some(20.0),
        window: Some(100_000),
    };
    let first = f.spawn.run(&request).unwrap();
    let budget = first
        .cover
        .as_ref()
        .expect("a sized first context")
        .memory_budget;
    let session = claude_session_in_script(&f, &first).unwrap();
    claude_transcript(&f, &session, TEXT);
    claude_result(&first, &session, "prompt_too_long", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();
    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("no successor");
    };
    let cover = second
        .cover
        .as_ref()
        .expect("the next context sized its cover");
    assert_eq!(cover.percent, 20.0);
    assert_eq!(cover.window, Some(100_000));
    assert_eq!(cover.window_source, "--window");
    assert_eq!(cover.memory_budget, budget);
}

/// A message the predecessor never acknowledged is the first thing its
/// next context is told, by id and sender with the start of its text, before
/// the read of the predecessor's conversation; one it acknowledged is not.
#[test]
fn a_next_context_is_told_the_messages_its_predecessor_left_unacknowledged() {
    let f = fixture();
    let first = f
        .spawn
        .run(&f.request("A hosted life that receives two messages."))
        .unwrap();
    let session = claude_session_in_script(&f, &first).unwrap();
    let (asked, answered) = (tick(), tick());
    claude_timed_transcript(
        &f,
        &session,
        &[
            ("u1", None, "user", asked, "the work"),
            ("a1", Some("u1"), "assistant", answered, "working on it"),
        ],
    );
    let messages = crate::message::Message::with_storage(f.storage.clone());
    let send = |text: &str| {
        messages
            .send(&crate::message::SendOptions {
                from: "agent-cc",
                to: &first.name,
                text,
            })
            .unwrap()
    };
    let handled = send("Already handled.");
    let pending = send("worker finished, exit 0. `zooid show worker --run 0a` reads it.");
    crate::message::Message::with_storage(f.storage.clone())
        .ack(&format!("{:x}", handled.id), &first.name)
        .unwrap();
    claude_result(&first, &session, "prompt_too_long", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("no successor");
    };
    let prompt = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
    let section = &prompt[prompt.find("## Your previous context").unwrap()..];
    let told = section
        .find(&format!(
            "{:x} from agent-cc: \"worker finished, exit 0. `zooid show worker --run 0a` reads it.\"",
            pending.id
        ))
        .expect(section);
    let thread = section
        .find(&format!("`session/{session}`"))
        .expect(section);
    assert!(told < thread, "{section}");
    assert!(
        section.contains("1 message(s) sent to you are still unacknowledged"),
        "{section}"
    );
    assert!(!section.contains(&format!("{:x}", handled.id)), "{section}");
    assert!(section.contains("on demand"), "{section}");
    assert!(!section.contains("Then, read"), "{section}");
}

pub(super) fn record_fresh_quota(f: &Fixture, provider: Id, used_percent: f64) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64;
    crate::quota::operations::Quota::with_storage(f.storage.clone())
        .record(crate::quota::Observation {
            provider,
            account: "fixture-account".to_owned(),
            window_secs: 604_800,
            used_percent,
            resets_at: now + 86_400,
            observed_at: now,
            host: "test-host".to_owned(),
            bucket: None,
        })
        .unwrap();
}

#[test]
fn provider_error_rolls_codex_over_to_another_provider_preferring_quota_headroom() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    record_fresh_quota(&f, PROVIDER_CLAUDE, 20.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 100.0);

    let mut request = f.request("A Codex zooid that hits its usage limit.");
    request.provider = Provider::Codex;
    let first = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &first,
        Some(codex_end(
            json!({"codex_error_info": "usage_limit_exceeded"}),
        )),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();
    let ended = newest_run(&f.spawn, &first);
    assert!(!ended.limit_ended, "quota error is not a context limit end");
    assert_eq!(
        f.launcher.waiters.lock().unwrap().len(),
        1,
        "provider error must arm a next-context waiter"
    );

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("provider error did not start a successor on another provider");
    };
    assert_eq!(second.provider, Provider::Claude);
    let successor = newest_run(&f.spawn, &second);
    assert_eq!(successor.previous_context, [first.run]);
    assert_eq!(successor.provider, ["claude"]);
    assert!(
        successor
            .provider_reason
            .iter()
            .any(|r| r.contains("codex") && r.contains("usage_limit_exceeded")),
        "successor provider_reason must record why it switched: {:?}",
        successor.provider_reason
    );

    let prompt = std::fs::read_to_string(second.report.with_extension("prompt")).unwrap();
    let section = &prompt[prompt.find("## Your previous context").expect(&prompt)..];
    assert!(section.contains(&format!("{:x}", first.run)), "{section}");
    assert!(section.contains("codex"), "{section}");
    assert!(section.contains("usage_limit_exceeded"), "{section}");
    assert!(section.contains("claude"), "{section}");
    assert!(
        !section.contains("ended at its limit"),
        "provider-error rollover must not claim the context ended at its limit: {section}"
    );
    assert!(
        section.contains(&format!("`session/{CODEX_THREAD}`")),
        "{section}"
    );
}

#[test]
fn provider_error_falls_back_to_agy_when_quota_tracked_providers_are_exhausted_and_stops_when_all_fail(
) {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    record_fresh_quota(&f, PROVIDER_CLAUDE, 100.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 100.0);

    // 1. Claude hits rate_limit with Codex also at 100% -> rolls over to Agy.
    let mut request = f.request("A Claude zooid when both Claude and Codex are at 100%.");
    request.provider = Provider::Claude;
    let first = f.spawn.run(&request).unwrap();
    let session = claude_session_in_script(&f, &first).unwrap();
    claude_transcript(&f, &session, TEXT);
    claude_result(&first, &session, "rate_limit", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();
    assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("rate_limit did not roll over to Agy");
    };
    assert_eq!(second.provider, Provider::Agy);
    let second_run = newest_run(&f.spawn, &second);
    assert_eq!(second_run.previous_context, [first.run]);
    assert_eq!(second_run.provider, ["agy"]);

    // 2. Agy also hits quota -> all eligible providers are exhausted/failed, so stop.
    std::fs::write(
        &second.report,
        json!({
            "conversation_id": "agy-conv-1",
            "status": "ERROR",
            "error": "RESOURCE_EXHAUSTED: model quota exceeded",
            "usage": {}
        })
        .to_string(),
    )
    .unwrap();
    set_unit(&f, "inactive");
    settle_as(&f, &second, provider_failure()).unwrap();
    let second_ended = newest_run(&f.spawn, &second);
    assert!(
        second_ended.provider_error_ended,
        "agy RESOURCE_EXHAUSTED must record TAG_PROVIDER_ERROR_RUN"
    );
    let err = next(&f, &second.name, second.run).unwrap_err();
    let msg = format!("{err:#}");
    assert!(
        msg.contains("no eligible fallback provider"),
        "when every eligible provider has failed or is exhausted, rollover must refuse with no eligible fallback provider: {msg}"
    );
}

#[test]
fn auth_error_excludes_failed_provider_even_when_its_quota_headroom_is_highest() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    // Claude has HIGHER quota headroom (90% left) than Codex (40% left),
    // yet Claude failed with authentication_failed -> must exclude Claude and
    // switch to Codex, never re-picking Claude!
    record_fresh_quota(&f, PROVIDER_CLAUDE, 10.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 60.0);

    std::fs::write(
        f.directory.path().join("codex-models.json"),
        r#"{"models":[{"slug":"gpt-test","context_window":272000,"effective_context_window_percent":95}]}"#,
    )
    .unwrap();
    let mut request = covered(
        &f,
        "A Claude zooid whose auth expired while quota is high.",
        75.0,
        Some(1_000_000),
    );
    request.provider = Provider::Claude;
    let first = f.spawn.run(&request).unwrap();
    let session = claude_session_in_script(&f, &first).unwrap();
    claude_transcript(&f, &session, TEXT);
    claude_result(&first, &session, "authentication_failed", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();
    assert!(newest_run(&f.spawn, &first).provider_error_ended);

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("authentication_failed did not roll over to Codex");
    };
    assert_eq!(
        second.provider,
        Provider::Codex,
        "must exclude the failed provider even when its quota reading is highest"
    );
    let cover = second.cover.unwrap();
    assert_eq!(cover.percent, 75.0);
    assert_eq!(cover.window, Some(258_400));
    assert!(cover.window_source.contains("codex model catalog"));
}

/// JP, 14 Dec 2026 (goal e0473dcb): accounts are a flat list. A codex run
/// that hits the usage limit of its account rolls over onto another codex
/// account with headroom, through that account's login, rather than
/// leaving codex because one of its accounts is spent.
#[test]
fn provider_error_on_one_codex_account_rolls_over_to_another_codex_account() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let mut f = fixture();
    let (spent_login, spent) = codex_login(f.directory.path(), "spent.json", "acct-spent");
    let (free_login, free) = codex_login(f.directory.path(), "free.json", "acct-free");
    f.spawn = f.relaunch(|launch| {
        launch.codex_auth = vec![spent_login.clone(), free_login.clone()];
    });
    read_quota(&f, PROVIDER_CLAUDE, "claude-account", 80.0);
    read_quota(&f, PROVIDER_CODEX, &spent, 100.0);
    read_quota(&f, PROVIDER_CODEX, &free, 10.0);

    let mut request = f.request("A Codex zooid whose first account runs out.");
    request.provider = Provider::Codex;
    let first = f.spawn.run(&request).unwrap();
    assert_eq!(newest_run(&f.spawn, &first).account, [spent.clone()]);
    codex_transcript(
        &f,
        &first,
        Some(codex_end(
            json!({"codex_error_info": "usage_limit_exceeded"}),
        )),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("provider error did not start a successor");
    };
    assert_eq!(second.provider, Provider::Codex);
    let successor = newest_run(&f.spawn, &second);
    assert_eq!(successor.account, [free.clone()]);
    assert!(
        successor
            .provider_reason
            .iter()
            .any(|r| r.contains(&format!("codex account {} excluded (failed)", &spent[..8]))),
        "{:?}",
        successor.provider_reason
    );
    let home =
        crate::spawn::hosted::codex_home(&f.spawn.launch.state_dir, &second.name, second.run);
    assert_eq!(
        std::fs::read_link(home.join("auth.json")).unwrap(),
        free_login
    );
}

/// Goal e0473dcb (Astra notes 0e47daab, 79912d50): rollover shares the host
/// capability filter (executable + configured login), sends at most one refusal
/// notice per unchanged blocker across repeated placement passes (including
/// fresh 0%-left quota readings), and recovers automatically when an agy 1.5.32
/// unified file-storage login appears.
#[test]
fn provider_error_rollover_filters_unrunnable_agy_notifies_once_and_recovers_on_unified_login() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX, PROVIDER_GEMINI};
    use crate::spawn::agy::{TOKEN_FILE, UNIFIED_SESSION_FILE, UNIFIED_TOKEN_FILE};

    let mut f = fixture();
    let default_agy_token = f.directory.path().join(TOKEN_FILE);
    f.spawn = f.relaunch(|launch| {
        launch.agy_token = Some(default_agy_token.clone());
    });
    // Global Gemini headroom exists (e.g. from Sky), while Claude and Codex are exhausted,
    // and this host has NO agy login file yet.
    record_fresh_quota(&f, PROVIDER_CLAUDE, 100.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 100.0);
    record_fresh_quota(&f, PROVIDER_GEMINI, 47.0);

    let mut request = f.request("A Codex zooid on a host without an agy login yet.");
    request.provider = Provider::Codex;
    let first = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &first,
        Some(codex_end(
            json!({"codex_error_info": "usage_limit_exceeded"}),
        )),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();

    // Pass 1: agy is skipped as unrunnable (no login), never launched; 1 notice sent.
    let err1 = format!("{:#}", next(&f, &first.name, first.run).unwrap_err());
    assert!(err1.contains("no eligible fallback provider"), "{err1}");
    assert!(err1.contains("agy (no login)"), "{err1}");
    let notices = told_otherwise(&f, &first.name);
    assert_eq!(
        notices.len(),
        1,
        "first refusal must notify once: {notices:?}"
    );
    // Verify the committed Message stores the attrs::reason blob bytes (not a dangling handle).
    let stored_reason = observe_scope(
        &f.storage,
        crate::schemas::message::DEFAULT_SCOPE_ID,
        "read refusal reason",
        |facts, reader, _| {
            let handles: Vec<TextHandle> = find!(
                (_msg: Id, reason: TextHandle),
                pattern!(facts, [{ ?_msg @
                    metadata::tag: crate::schemas::message::KIND_MESSAGE_ID,
                    attrs::previous_life: first.run,
                    attrs::reason: ?reason,
                }])
            )
            .map(|(_, reason)| reason)
            .collect();
            assert_eq!(handles.len(), 1, "expected 1 refusal reason handle");
            let text: View<str> = reader.get(handles[0])?;
            Ok(text.as_ref().to_owned())
        },
    )
    .unwrap();
    assert!(
        stored_reason.starts_with("no-eligible-fallback|"),
        "{stored_reason}"
    );
    assert!(stored_reason.contains("agy (no login)"), "{stored_reason}");

    // Pass 2 (same ended run, unchanged blocker): still refuses, ZERO new notices.
    let err2 = format!("{:#}", next(&f, &first.name, first.run).unwrap_err());
    assert!(err2.contains("no eligible fallback provider"), "{err2}");
    assert_eq!(
        told_otherwise(&f, &first.name).len(),
        1,
        "repeated pass on unchanged blocker must not send a second message"
    );

    // Pass 3 (fresh 0%-left quota reading with a new reading event ID): still 1 notice.
    read_quota(&f, PROVIDER_CLAUDE, "claude-refresh", 100.0);
    let err3 = format!("{:#}", next(&f, &first.name, first.run).unwrap_err());
    assert!(err3.contains("no eligible fallback provider"), "{err3}");
    assert_eq!(
        told_otherwise(&f, &first.name).len(),
        1,
        "new 0%-left quota reading ID must not defeat refusal deduplication"
    );

    // Pass 4: agy 1.5.32 unified file login appears (no legacy antigravity-oauth-token file).
    let unified = f.directory.path().join(UNIFIED_TOKEN_FILE);
    let session = f.directory.path().join(UNIFIED_SESSION_FILE);
    std::fs::create_dir_all(unified.parent().unwrap()).unwrap();
    std::fs::write(
        &unified,
        json!({
            "token": {
                "access_token": "tok",
                "token_type": "Bearer",
                "refresh_token": "ref",
                "expiry": "2026-12-17T12:00:00Z"
            },
            "auth_method": "oauth",
            "id_token_email": "a@example.org",
            "unified": true
        })
        .to_string(),
    )
    .unwrap();
    std::fs::write(&session, "").unwrap();
    assert!(!default_agy_token.exists());

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("rollover did not recover once unified agy login became available");
    };
    assert_eq!(second.provider, Provider::Agy);
    let agy_home = f.spawn.launch.agy_home(&second.name);
    assert_eq!(
        std::fs::read_link(agy_home.join(UNIFIED_TOKEN_FILE)).unwrap(),
        unified
    );
    assert_eq!(
        std::fs::read_link(agy_home.join(UNIFIED_SESSION_FILE)).unwrap(),
        session
    );
    assert_eq!(
        std::fs::read_link(agy_home.join(TOKEN_FILE)).unwrap(),
        unified
    );
    // Still only the original 1 failure notice.
    assert_eq!(told_otherwise(&f, &first.name).len(), 1);
}

#[test]
fn provider_error_rollover_sends_one_new_notice_when_blocker_changes() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};
    use crate::spawn::agy::TOKEN_FILE;

    let mut f = fixture();
    let default_agy_token = f.directory.path().join(TOKEN_FILE);
    f.spawn = f.relaunch(|launch| {
        launch.agy_token = Some(default_agy_token.clone());
    });
    record_fresh_quota(&f, PROVIDER_CLAUDE, 100.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 100.0);

    let mut request = f.request("A Codex zooid whose rollover blocker changes.");
    request.provider = Provider::Codex;
    let first = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &first,
        Some(codex_end(
            json!({"codex_error_info": "usage_limit_exceeded"}),
        )),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();

    // Pass 1 & 2: claude runnable (0% left), agy missing login -> 1 notice total.
    assert!(next(&f, &first.name, first.run).is_err());
    assert!(next(&f, &first.name, first.run).is_err());
    assert_eq!(told_otherwise(&f, &first.name).len(), 1);

    // Blocker changes: claude executable disappears on this host.
    std::fs::remove_file(&f.spawn.launch.claude).unwrap();
    let err = format!("{:#}", next(&f, &first.name, first.run).unwrap_err());
    assert!(err.contains("claude (executable not found)"), "{err}");
    assert_eq!(told_otherwise(&f, &first.name).len(), 2);

    // Repeat with the new unchanged blocker -> stays at 2 notices.
    assert!(next(&f, &first.name, first.run).is_err());
    assert_eq!(told_otherwise(&f, &first.name).len(), 2);
}

#[test]
fn provider_error_rollover_uses_existing_second_unnamed_codex_login_when_first_is_absent() {
    use crate::schemas::quota::PROVIDER_CLAUDE;

    let mut f = fixture();
    let absent_first = f.directory.path().join("absent-codex-auth.json");
    let unnamed_second = f.directory.path().join("unnamed-codex-auth.json");
    std::fs::write(&unnamed_second, r#"{"tokens":{}}"#).unwrap();
    assert_eq!(login_account(&unnamed_second), None);
    f.spawn = f.relaunch(|launch| {
        launch.codex_auth = vec![absent_first.clone(), unnamed_second.clone()];
        launch.agy_token = Some(f.directory.path().join("absent-agy-token"));
    });
    record_fresh_quota(&f, PROVIDER_CLAUDE, 100.0);

    let mut request = f.request("A Claude zooid rolling over to a second unnamed Codex login.");
    request.provider = Provider::Claude;
    let first = f.spawn.run(&request).unwrap();
    let session = claude_session_in_script(&f, &first).unwrap();
    claude_transcript(&f, &session, TEXT);
    claude_result(&first, &session, "rate_limit", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();

    let NextContext::Started(second) = next(&f, &first.name, first.run).unwrap() else {
        panic!("rollover did not launch using the existing second unnamed codex login");
    };
    assert_eq!(second.provider, Provider::Codex);
    let home =
        crate::spawn::hosted::codex_home(&f.spawn.launch.state_dir, &second.name, second.run);
    assert_eq!(
        std::fs::read_link(home.join("auth.json")).unwrap(),
        unnamed_second
    );
}

#[test]
fn independent_short_runs_do_not_trip_crash_loop_guard_or_leak_failed_providers() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    let host = f.spawn.local_host().unwrap();
    record_fresh_quota(&f, PROVIDER_CLAUDE, 20.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 20.0);

    // 1. Independent short Claude run ends on rate_limit.
    let mut request = f.request("A daily digest zooid across independent runs.");
    request.provider = Provider::Claude;
    let first = f.spawn.run(&request).unwrap();
    let s1 = claude_session_in_script(&f, &first).unwrap();
    claude_transcript(&f, &s1, TEXT);
    claude_result(&first, &s1, "rate_limit", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, provider_failure()).unwrap();

    // 2. Independent short Codex run succeeds cleanly (like Dec 16's 2m 51s digest).
    request.provider = Provider::Codex;
    let second = f.spawn.run(&request).unwrap();
    codex_transcript(&f, &second, Some(codex_end(Value::Null)));
    set_unit(&f, "inactive");
    settle_as(&f, &second, clean()).unwrap();

    // 3. Independent short Claude run fails with rate_limit (like Dec 17).
    request.provider = Provider::Claude;
    let third = f.spawn.run(&request).unwrap();
    let s3 = claude_session_in_script(&f, &third).unwrap();
    claude_transcript(&f, &s3, TEXT);
    claude_result(&third, &s3, "rate_limit", true);
    set_unit(&f, "inactive");
    settle_as(&f, &third, provider_failure()).unwrap();

    // 4. Independent short Codex run fails with usage_limit_exceeded (like Dec 18).
    // Even with four quick runs on this zooid name, this independent start has
    // chain length 1: neither the 3-context loop guard nor run 3's Claude
    // failure may carry across independent starts.
    request.provider = Provider::Codex;
    let fourth = f.spawn.run(&request).unwrap();
    codex_transcript(
        &f,
        &fourth,
        Some(codex_end(
            json!({"codex_error_info": "usage_limit_exceeded"}),
        )),
    );
    set_unit(&f, "inactive");
    settle_as(&f, &fourth, provider_failure()).unwrap();

    let view = f.spawn.show(&fourth.name).unwrap();
    assert_eq!(view.runs.len(), 4);
    let (_, cause) = next_context_due_with_cause(&view, fourth.run, host).unwrap();
    let NextContextCause::ProviderError {
        failed_provider,
        excluded,
        ..
    } = cause
    else {
        panic!("expected ProviderError cause, got {cause:?}");
    };
    assert_eq!(failed_provider, Provider::Codex);
    assert_eq!(
        excluded,
        vec![Offer {
            provider: Provider::Codex,
            account: None,
        }],
        "independent earlier Claude failure must not be excluded on a fresh start"
    );

    let NextContext::Started(fifth) = next(&f, &fourth.name, fourth.run).unwrap() else {
        panic!("fourth run did not roll over to Claude");
    };
    assert_eq!(fifth.provider, Provider::Claude);
    assert_eq!(newest_run(&f.spawn, &fifth).previous_context, [fourth.run]);

    // 5. Linked successor fails on Claude -> now both linked offers are excluded
    // (chain length 2 < QUICK_CONTEXTS), so rollover moves to Agy.
    let s5 = claude_session_in_script(&f, &fifth).unwrap();
    claude_transcript(&f, &s5, TEXT);
    claude_result(&fifth, &s5, "rate_limit", true);
    set_unit(&f, "inactive");
    settle_as(&f, &fifth, provider_failure()).unwrap();

    let view = f.spawn.show(&fifth.name).unwrap();
    let (_, cause) = next_context_due_with_cause(&view, fifth.run, host).unwrap();
    let NextContextCause::ProviderError { excluded, .. } = cause else {
        panic!("expected ProviderError cause on linked successor, got {cause:?}");
    };
    assert_eq!(
        excluded,
        vec![
            Offer {
                provider: Provider::Claude,
                account: None,
            },
            Offer {
                provider: Provider::Codex,
                account: None,
            },
        ]
    );
    let NextContext::Started(sixth) = next(&f, &fifth.name, fifth.run).unwrap() else {
        panic!("linked successor did not roll over to Agy");
    };
    assert_eq!(sixth.provider, Provider::Agy);
    assert_eq!(newest_run(&f.spawn, &sixth).previous_context, [fifth.run]);
}

#[test]
fn linked_quick_context_limit_loop_still_stops_at_guard() {
    let f = fixture();
    let host = f.spawn.local_host().unwrap();
    let mut request = f.request("A zooid that rapidly hits its context limit cleanly.");
    request.provider = Provider::Claude;
    let mut current = f.spawn.run(&request).unwrap();

    for round in 1..=QUICK_CONTEXTS {
        let session = claude_session_in_script(&f, &current).unwrap();
        claude_transcript(&f, &session, TEXT);
        claude_result(&current, &session, "prompt_too_long", true);
        set_unit(&f, "inactive");
        settle_as(&f, &current, clean()).unwrap();
        let view = f.spawn.show(&current.name).unwrap();
        let due = next_context_due_with_cause(&view, current.run, host);
        if round < QUICK_CONTEXTS {
            assert!(
                matches!(due, Ok((_, NextContextCause::LimitReached))),
                "round {round}: {due:?}"
            );
            let NextContext::Started(successor) = next(&f, &current.name, current.run).unwrap()
            else {
                panic!("round {round} did not start a successor");
            };
            assert_eq!(
                newest_run(&f.spawn, &successor).previous_context,
                [current.run]
            );
            current = successor;
        } else {
            let why = due.unwrap_err();
            assert!(
                why.contains("within"),
                "round {round} rapid exit-0 limit loop must stop at guard: {why}"
            );
        }
    }
}

#[test]
fn linked_predecessor_chain_skips_sibling_relaunch_and_handles_skew_and_cycles() {
    let f = fixture();
    let host = f.spawn.local_host().unwrap();
    let mut request = f.request("A zooid with a shared predecessor relaunch.");
    request.provider = Provider::Claude;
    let first = f.spawn.run(&request).unwrap();
    let session = claude_session_in_script(&f, &first).unwrap();
    claude_transcript(&f, &session, TEXT);
    claude_result(&first, &session, "prompt_too_long", true);
    set_unit(&f, "inactive");
    settle_as(&f, &first, clean()).unwrap();

    let mut view = f.spawn.show(&first.name).unwrap();
    let base = view.runs[0].clone();

    // Sibling B and relaunch C both point to predecessor A (as local relaunches
    // can when no new history exists). Chain from C must be [C, A] (len 2), not
    // [C, B, A] (len 3), so the 3-context loop guard does not fire prematurely.
    let mut run_b = base.clone();
    run_b.id = *genid();
    run_b.previous_context = vec![base.id];
    let mut run_c = base.clone();
    run_c.id = *genid();
    run_c.previous_context = vec![base.id];
    view.runs = vec![base.clone(), run_b.clone(), run_c.clone()];

    let chain: Vec<Id> = linked_predecessor_chain(&view, 2)
        .into_iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(chain, vec![run_c.id, base.id]);
    assert!(matches!(
        next_context_due_with_cause(&view, run_c.id, host),
        Ok((_, NextContextCause::LimitReached))
    ));

    // Clock-skew ordering (predecessor appears after successor in runs) still links.
    view.runs = vec![run_c.clone(), base.clone()];
    let skewed: Vec<Id> = linked_predecessor_chain(&view, 0)
        .into_iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(skewed, vec![run_c.id, base.id]);

    // Open-world cycle terminates cleanly.
    let mut cyc_a = base.clone();
    cyc_a.id = *genid();
    let mut cyc_b = base.clone();
    cyc_b.id = *genid();
    cyc_a.previous_context = vec![cyc_b.id];
    cyc_b.previous_context = vec![cyc_a.id];
    view.runs = vec![cyc_a.clone(), cyc_b.clone()];
    let cyc: Vec<Id> = linked_predecessor_chain(&view, 1)
        .into_iter()
        .map(|run| run.id)
        .collect();
    assert_eq!(cyc, vec![cyc_b.id, cyc_a.id]);
}

#[test]
fn demand_offer_excludes_contiguous_failures_on_same_declaration_head_only() {
    use crate::schemas::quota::{PROVIDER_CLAUDE, PROVIDER_CODEX};

    let f = fixture();
    // Give Claude the most headroom so selecting Codex / Agy proves exclusion.
    record_fresh_quota(&f, PROVIDER_CLAUDE, 10.0);
    record_fresh_quota(&f, PROVIDER_CODEX, 50.0);

    let mut request = f.request("An addressed demand listener.");
    request.provider = Provider::Claude;
    let template_launch = f.spawn.run(&request).unwrap();
    let session = claude_session_in_script(&f, &template_launch).unwrap();
    claude_transcript(&f, &session, TEXT);
    claude_result(&template_launch, &session, "rate_limit", true);
    set_unit(&f, "inactive");
    settle_as(&f, &template_launch, provider_failure()).unwrap();

    let mut view = f.spawn.show(&template_launch.name).unwrap();
    let failed_template = view.runs[0].clone();
    let head_old = *genid();
    let head_new = *genid();

    let failed_on = |head: Id, provider: &str| {
        let mut run = failed_template.clone();
        run.id = *genid();
        run.previous_context.clear();
        run.realises = vec![head];
        run.provider = vec![provider.to_owned()];
        run.provider_error_ended = true;
        run
    };

    // Failure on an older declaration does not leak into head_new.
    let r_old = failed_on(head_old, "claude");
    view.runs = vec![r_old.clone()];
    assert!(demand_excluded_offers(&view, head_new).is_empty());
    assert_eq!(
        f.spawn.demand_offer(&view, head_new).unwrap().provider,
        Provider::Claude
    );

    // First failure on head_new excludes only Claude (not an unrelated earlier head_old failure).
    let r_old_agy = failed_on(head_old, "agy");
    let r1 = failed_on(head_new, "claude");
    view.runs = vec![r_old_agy.clone(), r1.clone()];
    assert_eq!(
        demand_excluded_offers(&view, head_new),
        vec![Offer {
            provider: Provider::Claude,
            account: None,
        }]
    );
    assert_eq!(
        f.spawn.demand_offer(&view, head_new).unwrap().provider,
        Provider::Codex
    );

    // Second contiguous failure on head_new (no previous_context link) excludes both Codex & Claude.
    let r2 = failed_on(head_new, "codex");
    view.runs = vec![r_old_agy, r1.clone(), r2.clone()];
    assert_eq!(
        demand_excluded_offers(&view, head_new),
        vec![
            Offer {
                provider: Provider::Codex,
                account: None,
            },
            Offer {
                provider: Provider::Claude,
                account: None,
            },
        ]
    );
    // Demand offer filters out providers without known positive quota headroom, so
    // record fresh quota or inspect demand_excluded_offers directly; verify
    // demand_offer refuses when only Claude and Codex have known positive headroom.
    assert!(f.spawn.demand_offer(&view, head_new).is_err());

    // A clean run on head_new resets the exclusion list.
    let mut r3 = failed_template;
    r3.id = *genid();
    r3.previous_context.clear();
    r3.realises = vec![head_new];
    r3.provider = vec!["codex".to_owned()];
    r3.provider_error_ended = false;
    view.runs = vec![r1, r2, r3];
    assert!(demand_excluded_offers(&view, head_new).is_empty());
    assert_eq!(
        f.spawn.demand_offer(&view, head_new).unwrap().provider,
        Provider::Claude
    );
}
