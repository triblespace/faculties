use super::*;
use crate::spawn::handoff::{Answer, Handoff, Offer, OfferState};
use std::process::Stdio;

const THREAD: &str = "11111111-2222-4333-8444-555555555555";

// A script, not a model: deliberately completes the old turn just as a
// steer arrives, and rejects it without ever writing that input to rollout.
const FAKE: &str = r#"#!/usr/bin/env python3
import json, sys, pathlib, time
assert sys.argv[1] == 'app-server'
root, mode = pathlib.Path(sys.argv[2]), sys.argv[3]
key = pathlib.Path(sys.argv[4])
thread = '11111111-2222-4333-8444-555555555555'
t1 = '11111111-2222-4333-8444-555555555551'
t2 = '11111111-2222-4333-8444-555555555552'
roll = root / ('sessions/2026/12/12/rollout-2026-12-12T00-00-00-' + thread + '.jsonl')
roll.parent.mkdir(parents=True, exist_ok=True)
def record(kind, payload):
    with roll.open('a') as f:
        f.write(json.dumps(dict(timestamp='2026-12-12T00:00:00Z', type=kind, payload=payload)) + '\n')
def emit(v):
    print(json.dumps(v), flush=True)
def notify(method, **params):
    emit(dict(method=method, params=dict(threadId=thread, **params)))
def response(q, **result):
    emit(dict(id=q['id'], result=result))
def user(text):
    record('response_item', dict(type='message', role='user', content=[dict(type='input_text', text=text)]))
def output(turn=t1):
    record('response_item', dict(type='message', role='assistant', content=[dict(type='output_text', text='scripted answer')]))
    notify('item/completed', turnId=turn, item=dict(type='agentMessage', id='item-1', text='scripted answer'))
def complete(turn, error=None):
    record('event_msg', dict(type='task_complete', turn_id=turn, error=error))
    err = None if error is None else dict(message='scripted provider failure', codexErrorInfo={'usage_limit_exceeded':'usageLimitExceeded', 'context_window_exceeded':'contextWindowExceeded', 'other':'other'}[error['codex_error_info']])
    notify('turn/completed', turn=dict(id=turn, status='completed' if err is None else 'failed', error=err))
for line in sys.stdin:
    q = json.loads(line)
    with (root/'calls').open('a') as f: f.write(json.dumps(q)+'\n')
    method = q.get('method')
    if method == 'initialize': response(q, userAgent='scripted codex')
    elif method == 'initialized': pass
    elif method == 'thread/start':
        assert q['params']['approvalPolicy'] == 'never'
        assert q['params']['sandbox'] == 'danger-full-access'
        record('session_meta', dict(id=thread, source='vscode'))
        response(q, thread=dict(id=thread))
        notify('thread/started', thread=dict(id=thread))
    elif method == 'turn/start':
        text = q['params']['input'][0]['text']
        if 'Orient delivery ' not in text:
            record('event_msg', dict(type='task_started', turn_id=t1))
            user(text)
            response(q, turn=dict(id=t1, status='inProgress'))
            notify('turn/started', turn=dict(id=t1, status='inProgress'))
            if mode not in ('race', 'race-before', 'race-over', 'steered', 'idle'):
                output()
                if mode == 'record': key.rename(key.with_suffix('.away'))
                if mode == 'compact': notify('thread/compacted', turnId=t1)
                if mode == 'compact-item':
                    item = dict(type='contextCompaction', id='compaction-1')
                    notify('item/started', turnId=t1, item=item)
                    notify('item/completed', turnId=t1, item=item)
                notify('thread/tokenUsage/updated', turnId=t1, tokenUsage=dict(last=dict(totalTokens=851 if mode in ('full','record') else 10), total=dict(totalTokens=99999), modelContextWindow=1000))
                complete(t1, dict(message='scripted provider failure', codex_error_info={'failed':'usage_limit_exceeded','limit':'context_window_exceeded','other':'other'}[mode]) if mode in ('failed','limit','other') else None)
                if mode == 'record':
                    time.sleep(0.4)
                    key.with_suffix('.away').rename(key)
            elif mode == 'idle':
                output()
                complete(t1)
        else:
            assert mode in ('race', 'race-before', 'idle')
            record('event_msg', dict(type='task_started', turn_id=t2))
            user(text)
            response(q, turn=dict(id=t2, status='inProgress'))
            notify('turn/started', turn=dict(id=t2, status='inProgress'))
            output(t2)
            notify('thread/tokenUsage/updated', turnId=t2, tokenUsage=dict(last=dict(totalTokens=900), modelContextWindow=1000))
            complete(t2)
    elif method == 'turn/steer':
        assert mode in ('race', 'race-before', 'race-over', 'steered')
        assert q['params']['expectedTurnId'] == t1
        error = dict(id=q['id'], error=dict(code=-32600, message='no active turn to steer'))
        if mode == 'steered':
            user(q['params']['input'][0]['text'])
            output()
            response(q, turnId=t1)
            notify('thread/tokenUsage/updated', turnId=t1, tokenUsage=dict(last=dict(totalTokens=900), modelContextWindow=1000))
            complete(t1)
        elif mode == 'race-before':
            emit(error)
            time.sleep(0.1)
            complete(t1)
        elif mode == 'race-over':
            notify('thread/tokenUsage/updated', turnId=t1, tokenUsage=dict(last=dict(totalTokens=900), total=dict(totalTokens=99999), modelContextWindow=1000))
            complete(t1)
            time.sleep(0.1)
            emit(error)
        else:
            complete(t1)
            emit(error)
    else:
        raise AssertionError(q)
"#;

fn scripted(
    mode: &str,
) -> (
    Fixture,
    Launched,
    FeedEnd,
    Vec<(Id, String)>,
    Vec<serde_json::Value>,
) {
    scripted_with(mode, None::<fn(&mut LaunchConfig)>)
}

/// [`scripted`] on a host whose launch settings `change` alters.
fn scripted_with(
    mode: &str,
    change: Option<impl FnOnce(&mut LaunchConfig)>,
) -> (
    Fixture,
    Launched,
    FeedEnd,
    Vec<(Id, String)>,
    Vec<serde_json::Value>,
) {
    let f = fixture();
    let relaunched;
    let spawn = match change {
        Some(change) => {
            relaunched = f.relaunch(change);
            &relaunched
        }
        None => &f.spawn,
    };
    let mut request = named(&f, "Scripted fed Codex", "codex-feed-test", true);
    request.provider = Provider::Codex;
    let launched = spawn.run(&request).unwrap();
    let home = hosted::codex_home(&spawn.launch.state_dir, &launched.name, launched.run);
    let fake = f.directory.path().join("codex");
    std::fs::write(&fake, FAKE).unwrap();
    let mut child = Command::new("/usr/bin/python3")
        .arg(&fake)
        .arg("app-server")
        .arg(&home)
        .arg(mode)
        .arg(f.directory.path().join("spawn.key"))
        .stdin(Stdio::piped())
        .stdout(File::create(&launched.report).unwrap())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut seen = Vec::new();
    let handoff = Handoff::new(&spawn.launch.state_dir, &launched.name);
    let run = launched.run;
    let end = spawn.feed_until_observed(
        &FeedRequest {
            name: launched.name.clone(),
            run,
            interval: Duration::from_millis(5),
            rounds: Some(200),
            claimed: true,
            provider: Provider::Codex,
            context_percent: 85,
        },
        &mut input,
        &stop,
        &mut |run, conversation| {
            seen.push((run, conversation.to_owned()));
            if matches!(
                mode,
                "race" | "race-before" | "race-over" | "steered" | "idle"
            ) {
                assert_eq!(
                    handoff.deliver(Offer {
                        delivery: byte_id(91),
                        binding: byte_id(92),
                        run,
                        conversation: conversation.into(),
                        from: 0,
                        report: "scripted news".into(),
                        state: OfferState::Prepared,
                    })?,
                    Answer::Pending
                );
            }
            Ok(())
        },
    );
    let key_present_at_close = f.directory.path().join("spawn.key").is_file();
    drop(input);
    assert!(
        child.wait().unwrap().success(),
        "scripted provider protocol"
    );
    if mode == "record" {
        assert!(
            key_present_at_close,
            "input closed before the end could be recorded"
        );
    }
    let end = end.unwrap();
    let calls = std::fs::read_to_string(home.join("calls"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (f, launched, end, seen, calls)
}

/// A host that asks for a raw context window gets it into the thread's
/// configuration, beside the compaction limit; a host that asks for none
/// leaves codex its catalog's default.
#[test]
fn codex_thread_start_asks_for_the_hosts_context_window() {
    let start = |calls: &[serde_json::Value]| {
        calls
            .iter()
            .find(|call| call["method"] == "thread/start")
            .cloned()
            .unwrap()
    };
    let (.., calls) = scripted_with(
        "full",
        Some(|launch: &mut LaunchConfig| launch.codex_context_window = Some(872_000)),
    );
    let config = &start(&calls)["params"]["config"];
    assert_eq!(config["model_context_window"], 872_000, "{config}");
    assert_eq!(
        config["model_auto_compact_token_limit"],
        i64::MAX,
        "{config}"
    );
    let (.., calls) = scripted("full");
    let config = &start(&calls)["params"]["config"];
    assert!(config.get("model_context_window").is_none(), "{config}");
}

#[test]
fn codex_stale_steer_is_reoffered_once_as_a_turn_and_proven_in_rollout() {
    let (f, launched, end, seen, calls) = scripted("race");
    assert_eq!(
        end,
        FeedEnd::ContextOver,
        "stale steer must not strand the offer"
    );
    assert_eq!(seen, [(launched.run, THREAD.into())]);
    let methods: Vec<_> = calls.iter().filter_map(|q| q["method"].as_str()).collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "thread/start",
            "turn/start",
            "turn/steer",
            "turn/start"
        ]
    );
    assert_eq!(
        calls[4]["params"]["clientUserMessageId"],
        calls[5]["params"]["clientUserMessageId"]
    );
    let handoff = Handoff::new(&f.spawn.launch.state_dir, &launched.name);
    let offer = handoff.offer().unwrap().unwrap();
    assert!(matches!(offer.state, OfferState::Handing(_)));
    // The node's lookup is what accepts, never the successful RPC response.
    let home = hosted::codex_home(&f.spawn.launch.state_dir, &launched.name, launched.run);
    let roll = home.join(format!(
        "sessions/2026/12/12/rollout-2026-12-12T00-00-00-{THREAD}.jsonl"
    ));
    let text = std::fs::read_to_string(roll).unwrap();
    assert_eq!(text.matches("Orient delivery").count(), 1);
    assert_eq!(handoff.custody().unwrap(), None);
}

#[test]
fn codex_rollover_records_last_occupancy_or_compaction_after_a_turn() {
    for mode in ["full", "compact", "compact-item"] {
        let (f, launched, end, _, _) = scripted(mode);
        assert_eq!(end, FeedEnd::ContextOver, "{mode}");
        let run = newest_run(&f.spawn, &launched);
        if mode == "full" {
            assert_eq!(run.context_occupancy, [851]);
            assert_eq!(run.context_limit, [850]);
        } else {
            assert!(run.compacted);
            assert_eq!(run.context_occupancy, [10]);
            assert_eq!(run.context_limit, [850]);
        }
        if mode == "full" {
            f.spawn.publish(entity! { ExclusiveId::force_ref(&launched.run) @ metadata::tag: TAG_STOPPED_UNEXITED_RUN }).unwrap();
        }
        set_unit(&f, "inactive");
        let exit = if mode == "full" {
            Exit::from_systemd("killed", "TERM", "signal")
        } else {
            Exit::from_systemd("exited", "0", "success")
        };
        settle_as(&f, &launched, exit).unwrap();
        let ended = newest_run(&f.spawn, &launched);
        assert!(reached_its_limit(&ended).is_ok(), "{ended:?}");
        assert!(ended_clean(&ended, false), "{ended:?}");
        assert_eq!(ended.report_text.as_deref(), Some("scripted answer"));
        let told = f.told("codex-feed-test");
        if mode == "full" {
            assert!(
                told.contains("851 tokens, past its context limit of 850"),
                "{told}"
            );
        } else {
            assert!(told.contains("provider summarised"), "{told}");
            assert!(
                told.contains("10 tokens, with a context limit of 850"),
                "{told}"
            );
        }
        assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
    }
}

#[test]
fn codex_failed_fed_turn_closes_input_and_settles_after_feeder_stop() {
    let (f, launched, end, _, _) = scripted("failed");
    assert_eq!(end, FeedEnd::TurnFailed);
    f.spawn
        .publish(entity! { ExclusiveId::force_ref(&launched.run) @
            metadata::tag: TAG_STOPPED_UNEXITED_RUN,
        })
        .unwrap();
    set_unit(&f, "inactive");
    settle_as(
        &f,
        &launched,
        Exit::from_systemd("killed", "TERM", "signal"),
    )
    .unwrap();
    let run = newest_run(&f.spawn, &launched);
    assert!(run.provider_error_ended, "{run:?}");
    assert!(!ended_clean(&run, false));
    assert_eq!(run.archive_end, run.archive_imported);
    assert!(run.archive_imported.iter().any(|&n| n > 0));
    assert_eq!(
        f.launcher.waiters.lock().unwrap().len(),
        1,
        "provider error rollover"
    );
}

#[test]
fn codex_parented_launch_uses_app_server_and_85_percent() {
    let f = fixture();
    let spawn = f.relaunch(|launch| launch.parent_owned = true);
    let mut request = f.request("Scripted parented Codex");
    request.provider = Provider::Codex;
    let launched = spawn.run(&request).unwrap();
    let child = launched.child.as_ref().unwrap();
    assert!(child.fed);
    assert_eq!(child.feed_request(Duration::ZERO).context_percent, 85);
    let script = std::fs::read_to_string(spawn.launch.file(&launched.name, "sh")).unwrap();
    assert!(
        script.contains(&format!("{} app-server", spawn.launch.codex.display())),
        "{script}"
    );
    assert!(script.contains(&format!("> {}", launched.report.display())));
}

#[test]
fn codex_rejection_before_completion_waits_then_starts_once() {
    let (_, _, end, _, calls) = scripted("race-before");
    assert_eq!(end, FeedEnd::ContextOver);
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "turn/steer").count(),
        1
    );
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "turn/start").count(),
        2
    );
}

#[test]
fn codex_successful_steer_and_idle_start_each_submit_the_offer_once() {
    for mode in ["steered", "idle"] {
        let (_, _, end, _, calls) = scripted(mode);
        assert_eq!(end, FeedEnd::ContextOver, "{mode}");
        assert_eq!(
            calls.iter().filter(|q| q["method"] == "turn/steer").count(),
            usize::from(mode == "steered")
        );
        assert_eq!(
            calls.iter().filter(|q| q["method"] == "turn/start").count(),
            if mode == "idle" { 2 } else { 1 }
        );
    }
}

#[test]
fn codex_failed_terminal_cause_survives_eof_and_its_feeders_stop() {
    for (mode, stopped) in [("failed", false), ("limit", true), ("other", false)] {
        let (f, launched, end, _, _) = scripted(mode);
        assert_eq!(end, FeedEnd::TurnFailed);
        if stopped {
            f.spawn.publish(entity! { ExclusiveId::force_ref(&launched.run) @ metadata::tag: TAG_STOPPED_UNEXITED_RUN }).unwrap();
        }
        set_unit(&f, "inactive");
        let exit = if stopped {
            Exit::from_systemd("killed", "TERM", "signal")
        } else {
            Exit::from_systemd("exited", "0", "success")
        };
        settle_as(&f, &launched, exit).unwrap();
        let ended = newest_run(&f.spawn, &launched);
        assert_eq!(ended.limit_ended, mode == "limit", "{ended:?}");
        assert_eq!(ended.provider_error_ended, mode == "failed", "{ended:?}");
        assert_eq!(ended_clean(&ended, false), mode == "limit", "{ended:?}");
        assert_eq!(
            f.launcher.waiters.lock().unwrap().len(),
            usize::from(mode != "other")
        );
    }
}

#[test]
fn codex_rollover_retries_recording_before_it_closes_input() {
    let (f, launched, end, _, _) = scripted("record");
    assert_eq!(end, FeedEnd::ContextOver);
    let run = newest_run(&f.spawn, &launched);
    assert_eq!(run.context_occupancy, [851]);
    assert!(f.directory.path().join("spawn.key").is_file());
}

#[test]
fn codex_rejected_steer_on_context_over_turn_returns_to_prepared_before_closing() {
    let (f, launched, end, _, calls) = scripted("race-over");
    assert_eq!(end, FeedEnd::ContextOver);
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "turn/steer").count(),
        1
    );
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "turn/start").count(),
        1,
        "context is already over, so rejected steer returns to Prepared without starting turn 2"
    );
    let handoff = Handoff::new(&f.spawn.launch.state_dir, &launched.name);
    let answer = handoff
        .lookup_by(byte_id(92), byte_id(91), true, |offer| {
            crate::spawn::handoff::codex_turn(&f.spawn.launch.state_dir, &launched.name, offer)
                .map(crate::spawn::handoff::Evidence::from)
        })
        .unwrap();
    assert_eq!(
        answer,
        Answer::NotSubmitted,
        "rejected steer before close must not be fenced as Held"
    );
}

#[test]
fn codex_wake_uses_the_assembled_character_limit() {
    // The limit counts Unicode characters, including the surrounding prompt.
    for parent_owned in [true, false] {
        let preamble =
            crate::spawn::preamble("codex-wake", "agent-cc", false, parent_owned, false, None);
        let base = crate::spawn::assemble_prompt("STUB-WAKE about Reading.", &preamble, "Reading.");
        for (count, inline) in [(1_048_576, true), (1_048_577, false)] {
            let fixed = "🌌".repeat(count - base.chars().count());
            let f = fixture();
            let spawn = f
                .relaunch(|launch| launch.parent_owned = parent_owned)
                .with_renderer(Arc::new(StubRenderer {
                    fixed: fixed.clone(),
                    ..Default::default()
                }));
            let mut request = named(&f, "Reading.", "codex-wake", true);
            request.provider = Provider::Codex;
            let launched = spawn.run(&request).unwrap();
            assert_eq!(launched.child.as_ref().is_some_and(|c| c.fed), parent_owned);
            let first = std::fs::read_to_string(launched.report.with_extension("prompt")).unwrap();
            let run = &f.spawn.show("codex-wake").unwrap().runs[0];
            assert_eq!(run.prompt, [crate::spawn::text_handle(&first)]);
            if inline {
                assert_eq!(first.chars().count(), count);
                assert!(first.contains(&fixed));
            }
            assert!(first.chars().count() <= 1_048_576);
            assert_eq!(run.wake.is_empty(), inline);
            assert_eq!(spawn.launch.wake_dir(&launched.name).exists(), !inline);
        }
    }
}

#[test]
fn codex_feeder_waits_through_incomplete_spawn_index_before_initial_prompt() {
    let f = fixture();
    let mut request = named(&f, "Scripted Codex retry", "codex-incomplete-start", true);
    request.provider = Provider::Codex;
    let launched = f.spawn.run(&request).unwrap();
    let home = hosted::codex_home(&f.spawn.launch.state_dir, &launched.name, launched.run);
    let fake = f.directory.path().join("codex");
    std::fs::write(&fake, FAKE).unwrap();

    // Commit a resident but unindexed foundation onto the Spawn collection
    // right before the Codex feeder starts (exact D_private Zozar race).
    let root = f
        .spawn
        .storage
        .with_authored(|writer, runtime| {
            let signer = writer.key().id();
            let root = f.spawn.storage.open_collection_write_as(
                writer.store(),
                crate::schemas::spawn::DEFAULT_SCOPE_ID,
                &signer,
                runtime,
            )?;
            writer.commit(root, entity! { metadata::name: "concurrent health tick" })?;
            writer.store().flush()?;
            Ok(root)
        })
        .unwrap();
    assert!(
        f.spawn
            .show(&launched.name)
            .unwrap_err()
            .chain()
            .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
        "ordinary show must remain strictly read-only and report IncompleteAttachedRead"
    );

    let mut child = Command::new("/usr/bin/python3")
        .arg(&fake)
        .arg("app-server")
        .arg(&home)
        .arg("full")
        .arg(f.directory.path().join("spawn.key"))
        .stdin(Stdio::piped())
        .stdout(File::create(&launched.report).unwrap())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let feed_spawn = f.spawn.clone();
    let feed_stop = stop.clone();
    let feed_name = launched.name.clone();
    let run = launched.run;
    let feeder = std::thread::spawn(move || {
        let mut seen = Vec::new();
        let end = feed_spawn.feed_until_observed(
            &FeedRequest {
                name: feed_name,
                run,
                interval: Duration::from_millis(10),
                rounds: Some(200),
                claimed: true,
                provider: Provider::Codex,
                context_percent: 85,
            },
            &mut input,
            &feed_stop,
            &mut |run, conversation| {
                seen.push((run, conversation.to_owned()));
                Ok(())
            },
        );
        drop(input);
        (end, seen)
    });

    // While the Spawn index remains uncovered, the feeder must keep waiting
    // rather than exiting before submitting the first turn.
    std::thread::sleep(Duration::from_millis(60));
    assert!(
        !feeder.is_finished(),
        "Codex feeder exited early on transient IncompleteAttachedRead"
    );

    // Background maintainer catches up the single foundation durably.
    f.spawn
        .storage
        .with_authored(|writer, _| {
            writer.prepare_fact_indexes(
                root,
                triblespace::core::budget::Budget::SourceBytes(16 * 1024 * 1024),
            )?;
            writer.store().flush()?;
            Ok(())
        })
        .unwrap();

    let (end, seen) = feeder.join().unwrap();
    assert!(
        child.wait().unwrap().success(),
        "scripted provider protocol"
    );
    assert_eq!(end.unwrap(), FeedEnd::ContextOver);
    assert_eq!(seen, vec![(run, THREAD.to_owned())]);
    let calls: Vec<serde_json::Value> = std::fs::read_to_string(home.join("calls"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(
        calls.iter().filter(|q| q["method"] == "turn/start").count(),
        1
    );
}
