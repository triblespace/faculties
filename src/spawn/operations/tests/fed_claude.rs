//! A fed Claude zooid (`claude -p --input-format stream-json`), fed by its
//! feeder as agy is. A fake `claude` speaks stream-json: it logs every line
//! as it arrives, mid-turn too, writes the session's transcript as the CLI
//! does (a user line, then the reply), and holds a turn open while a `hold`
//! file is there (a tool running). What arrives meanwhile is taken into the
//! same turn as a `queued_command` attachment, as the CLI does, unless a
//! `spill` file makes it the next turn. No model runs.

use super::*;
use std::sync::atomic::{AtomicBool, Ordering};

/// News that the test adds to while the feeder runs.
#[derive(Clone, Default)]
struct LiveNews(Arc<Mutex<Vec<NewsItem>>>);

impl NewsSource for LiveNews {
    fn news(&self, _storage: &Storage, _persona: &str) -> Result<Vec<NewsItem>> {
        Ok(self.0.lock().unwrap().clone())
    }
}

impl LiveNews {
    fn push(&self, id: Id, text: &str) {
        self.0.lock().unwrap().push(item(id, text, true));
    }
}

const FAKE_CLAUDE: &str = r#"
import json, os, queue, sys, threading, time
d, t, s = os.environ["FAKE_DIR"], os.environ["FAKE_TRANSCRIPT"], os.environ["FAKE_SESSION"]
def out(value):
    sys.stdout.write(json.dumps(value) + "\n")
    sys.stdout.flush()
def transcript(value):
    os.makedirs(os.path.dirname(t), exist_ok=True)
    with open(t, "a") as f:
        f.write(json.dumps(value) + "\n")
def there(name):
    return os.path.exists(os.path.join(d, name))
# Input is read as it arrives, during a turn too, as the CLI reads it: the
# log shows every byte the feeder wrote when it wrote it.
lines = queue.Queue()
def read():
    while True:
        line = sys.stdin.readline()
        if line:
            with open(os.path.join(d, "stdin.log"), "a") as f:
                f.write(line)
        lines.put(line)
        if not line:
            return
threading.Thread(target=read, daemon=True).start()
# A `quiet` file holds the CLI's start: no `init` yet.
while there("quiet"):
    time.sleep(0.02)
out({"type": "system", "subtype": "init", "session_id": s, "model": "claude-opus-5-5"})
n, parent = 0, None
while True:
    line = lines.get()
    if not line:
        break
    n += 1
    event = json.loads(line)
    assert event["type"] == "user", line
    # An `error` file fails the turn with the reason it holds, as the CLI
    # does: its transcript gets a synthetic assistant line, not an answer.
    error = open(os.path.join(d, "error")).read().strip() if there("error") else None
    # A `late` file writes the transcript only after the result, once a
    # `flush` file is there: stdout can come before the session's file.
    late = there("late")
    def lines_of_turn():
        global parent
        if there("blind"):
            return
        at = "2026-12-10T00:00:%02d.000Z" % n
        transcript({"type": "user", "sessionId": s, "uuid": "u%d" % n, "parentUuid": parent,
                    "timestamp": at, "message": event["message"]})
        answer = {"type": "assistant", "sessionId": s, "uuid": "a%d" % n,
                  "parentUuid": "u%d" % n, "timestamp": at,
                  "message": {"role": "assistant", "model": "claude-opus-5-5",
                              "content": [{"type": "text", "text": "turn %d" % n}],
                              "usage": {"input_tokens": 2}}}
        if error and there("partial"):
            # The turn's first call answered; a later one failed.
            transcript(dict(answer, uuid="p%d" % n))
        if error:
            answer["isApiErrorMessage"] = True
            answer["message"]["content"] = [{"type": "text", "text": "API Error: " + error}]
        transcript(answer)
        parent = "a%d" % n
    if not late:
        lines_of_turn()
    # A `rate` file holds a utilization: the turn reports it as the CLI
    # does, in a `rate_limit_event` before its answer.
    if there("rate"):
        used = float(open(os.path.join(d, "rate")).read())
        out({"type": "rate_limit_event", "rate_limit_info": {
                "status": "allowed", "resetsAt": 1797678000, "rateLimitType": "seven_day",
                "unifiedWindows": {"seven_day": {"utilization": used, "resetsAt": 1797678000,
                                                 "status": "allowed"}}},
             "session_id": s, "written_at": "2026-12-14T20:00:%02d.000Z" % n})
    tokens = int(open(os.path.join(d, "tokens")).read()) if there("tokens") else 10
    out({"type": "assistant", "parent_tool_use_id": None,
         "message": {"usage": {"input_tokens": tokens, "output_tokens": 0}}})
    while there("hold"):
        time.sleep(0.02)
    # The hold is a tool running: what was written meanwhile reaches the
    # model once it ends, as a `queued_command` attachment answered in the
    # same turn (claude 2.1.341, probe-claude-stream.md). With a `spill`
    # file the turn's last call was running instead: what came stays
    # queued, and is the next turn.
    while not there("spill") and not lines.empty():
        line = lines.get()
        if not line:
            lines.put(line)
            break
        n += 1
        queued = json.loads(line)
        at = "2026-12-10T00:00:%02d.000Z" % n
        out({"type": "assistant", "parent_tool_use_id": None,
             "message": {"usage": {"input_tokens": tokens, "output_tokens": 0}}})
        if there("blind"):
            continue
        transcript({"type": "attachment", "sessionId": s, "uuid": "q%d" % n,
                    "parentUuid": parent, "timestamp": at,
                    "attachment": {"type": "queued_command",
                                   "prompt": queued["message"]["content"]}})
        transcript({"type": "assistant", "sessionId": s, "uuid": "a%d" % n,
                    "parentUuid": "q%d" % n, "timestamp": at,
                    "message": {"role": "assistant", "model": "claude-opus-5-5",
                                "content": [{"type": "text", "text": "turn %d" % n}],
                                "usage": {"input_tokens": 2}}})
        parent = "a%d" % n
    out({"type": "result", "subtype": "success", "is_error": error is not None,
         "terminal_reason": error, "result": "turn %d" % n,
         "session_id": s, "usage": {"input_tokens": 999999},
         "modelUsage": {"claude-opus-5-5": {"contextWindow": 1000}}})
    # A `gap` file holds the moment between a result and the next turn.
    while there("gap"):
        time.sleep(0.02)
    if late:
        while not there("flush"):
            time.sleep(0.02)
        lines_of_turn()
"#;

/// A fake `claude` on a fed run's report, and its feeder on a thread.
struct FakeClaude {
    dir: PathBuf,
    transcript: PathBuf,
    child: std::process::Child,
    stop: Arc<AtomicBool>,
    feeder: Option<std::thread::JoinHandle<FeedEnd>>,
    /// What a claimed feeder told the node: each run and its conversation.
    told: Arc<Mutex<Vec<(Id, String)>>>,
}

impl FakeClaude {
    /// `setup` places the fake's switches (`hold`, `blind`, `tokens`) before
    /// it starts.
    fn start(
        f: &Fixture,
        launched: &Launched,
        news: &LiveNews,
        context_percent: u8,
        setup: impl FnOnce(&Path),
    ) -> Self {
        Self::start_every(
            f,
            launched,
            news,
            context_percent,
            Duration::from_millis(5),
            setup,
        )
    }

    /// [`Self::start`], its feeder reading every `interval`.
    fn start_every(
        f: &Fixture,
        launched: &Launched,
        news: &LiveNews,
        context_percent: u8,
        interval: Duration,
        setup: impl FnOnce(&Path),
    ) -> Self {
        Self::launch(f, launched, news, context_percent, interval, false, setup)
    }

    /// A fake whose feeder is claimed: the node delivers through the run's
    /// offer sidecar, and the feeder tells it the run's conversation.
    fn start_claimed(f: &Fixture, launched: &Launched, setup: impl FnOnce(&Path)) -> Self {
        let news = LiveNews::default();
        let interval = Duration::from_millis(5);
        Self::launch(f, launched, &news, 100, interval, true, setup)
    }

    fn launch(
        f: &Fixture,
        launched: &Launched,
        news: &LiveNews,
        context_percent: u8,
        interval: Duration,
        claimed: bool,
        setup: impl FnOnce(&Path),
    ) -> Self {
        let dir = f.directory.path().join(format!("{}.fake", launched.name));
        std::fs::create_dir_all(&dir).unwrap();
        setup(&dir);
        let script = dir.join("claude.py");
        std::fs::write(&script, FAKE_CLAUDE).unwrap();
        let session = claude_session_for(launched.run);
        let transcript = f
            .directory
            .path()
            .join(format!("claude-projects/-lane/{session}.jsonl"));
        let report = f.spawn.launch.file(&launched.name, "report");
        let mut child = std::process::Command::new("python3")
            .arg("-I")
            .arg(&script)
            .env("FAKE_DIR", &dir)
            .env("FAKE_TRANSCRIPT", &transcript)
            .env("FAKE_SESSION", &session)
            .stdin(std::process::Stdio::piped())
            .stdout(std::fs::File::create(&report).unwrap())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let spawn = f.spawn.clone().with_news(Arc::new(news.clone()));
        let request = FeedRequest {
            name: launched.name.clone(),
            run: launched.run,
            interval,
            rounds: None,
            claimed,
            provider: Provider::Claude,
            context_percent,
        };
        let stopping = stop.clone();
        let told = Arc::new(Mutex::new(Vec::new()));
        let telling = told.clone();
        // The agent's input closes when the feeder ends and drops it.
        let feeder = std::thread::spawn(move || {
            if !claimed {
                return spawn.feed_until(&request, &mut input, &stopping).unwrap();
            }
            spawn
                .feed_until_observed(
                    &request,
                    &mut input,
                    &stopping,
                    &mut |run, conversation: &str| {
                        telling.lock().unwrap().push((run, conversation.to_owned()));
                        Ok(())
                    },
                )
                .unwrap()
        });
        Self {
            dir,
            transcript,
            child,
            stop,
            feeder: Some(feeder),
            told,
        }
    }

    /// Each line the fake read, as the text of its user message.
    fn texts(&self) -> Vec<String> {
        std::fs::read_to_string(self.dir.join("stdin.log"))
            .unwrap_or_default()
            .lines()
            .map(|line| {
                let event: serde_json::Value = serde_json::from_str(line).unwrap();
                assert_eq!(event["type"], "user", "{line}");
                event["message"]["content"][0]["text"]
                    .as_str()
                    .unwrap()
                    .to_owned()
            })
            .collect()
    }

    fn wait_for(&self, lines: usize) -> Vec<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let texts = self.texts();
            if texts.len() >= lines {
                return texts;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "the fake read {} line(s), not {lines}",
                texts.len()
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn release(&self) {
        std::fs::remove_file(self.dir.join("hold")).unwrap();
    }

    /// Stop the feeder if it still runs, and wait for the fake to exit.
    fn finish(mut self) -> (FeedEnd, std::process::ExitStatus) {
        self.stop.store(true, Ordering::SeqCst);
        let end = self.feeder.take().unwrap().join().unwrap();
        (end, self.child.wait().unwrap())
    }

    fn feeder_ended(&self) -> bool {
        self.feeder
            .as_ref()
            .is_none_or(|feeder| feeder.is_finished())
    }
}

fn inbox_state(f: &Fixture, launched: &Launched) -> InboxState {
    f.spawn
        .with_inbox_state(&launched.name, launched.run, |state| state.clone())
        .unwrap()
}

fn fed_claude(f: &Fixture, name: &str) -> Launched {
    f.spawn
        .run(&named(
            f,
            &format!("Resident {name}, fed claude."),
            name,
            true,
        ))
        .unwrap()
}

/// The flood of 9 Dec, for Claude: news that arrives while a turn is under
/// way puts no byte into the agent's input. Once the turn's result is there,
/// all of it goes in as one event, and nothing more.
#[test]
fn a_fed_claude_mid_turn_reads_nothing_then_one_event_after_its_result() {
    let f = fixture();
    let launched = fed_claude(&f, "midturn-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 100, |dir| {
        std::fs::write(dir.join("hold"), "").unwrap();
    });
    let texts = fake.wait_for(1);
    assert_eq!(
        texts[0],
        std::fs::read_to_string(f.spawn.launch.file(&launched.name, "prompt")).unwrap()
    );
    let ids = [byte_id(21), byte_id(22), byte_id(23)];
    for (n, id) in ids.iter().enumerate() {
        news.push(*id, &format!("News: message {n} from cc"));
        std::thread::sleep(Duration::from_millis(60));
    }
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(
        std::fs::read_to_string(fake.dir.join("stdin.log"))
            .unwrap()
            .lines()
            .count(),
        1,
        "no byte while the turn is under way"
    );
    fake.release();
    let texts = fake.wait_for(2);
    std::thread::sleep(Duration::from_millis(300));
    let texts_now = fake.texts();
    assert_eq!(texts_now.len(), 2, "exactly one event: {texts_now:?}");
    for n in 0..3 {
        assert!(
            texts[1].contains(&format!("message {n} from cc")),
            "{}",
            texts[1]
        );
    }
    // The fake presented it and answered: delivered, and nothing in flight.
    let state = inbox_state(&f, &launched);
    assert!(ids.iter().all(|id| state.shown.contains(id)), "{state:?}");
    assert_eq!(state.offer, None);
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
    assert!(status.success());
}

/// The 10 Dec failure: 41 deliveries settled on a flush and never seen. A
/// write is no delivery: news whose turn ended with no sign in the session's
/// transcript is not delivered. It is offered again, each time with a new
/// nonce, and after [`MAX_UNSEEN_OFFERS`] such turns in a row it is held:
/// nothing more goes in. Once the transcript shows it presented and
/// answered, it is delivered, and the next goes in.
#[test]
fn a_fed_claude_offer_without_transcript_evidence_stays_held() {
    let f = fixture();
    let launched = fed_claude(&f, "evidence-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 100, |dir| {
        std::fs::write(dir.join("blind"), "").unwrap();
    });
    fake.wait_for(1);
    let (first, second) = (byte_id(31), byte_id(32));
    news.push(first, "News: the first message");
    // Each of its turns ends, and the transcript shows nothing of it.
    let offers = MAX_UNSEEN_OFFERS as usize;
    fake.wait_for(1 + offers);
    std::thread::sleep(Duration::from_millis(400));
    let texts = fake.texts();
    assert_eq!(texts.len(), 1 + offers, "held after {offers}: {texts:?}");
    for (n, text) in texts[1..].iter().enumerate() {
        assert!(text.contains("the first message"), "{text}");
        assert!(
            !texts[1..n + 1].contains(text),
            "a new nonce each time: {text}"
        );
    }
    let state = inbox_state(&f, &launched);
    assert!(!state.shown.contains(&first), "not delivered: {state:?}");
    assert_eq!(state.unseen, MAX_UNSEEN_OFFERS);
    let offer = state.offer.clone().expect("the last offer is held");
    assert_eq!(offer.ids, [first]);
    let last = texts.last().unwrap().clone();
    assert!(last.contains(&offer.nonce), "{last}");
    news.push(second, "News: the second message");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(fake.texts().len(), 1 + offers, "held: nothing more goes in");
    // A receipt is not presentation either.
    std::fs::create_dir_all(fake.transcript.parent().unwrap()).unwrap();
    append_text(
        &fake.transcript,
        &format!(
            "{}\n{}\n",
            serde_json::json!({"type": "queue-operation", "operation": "enqueue",
                "content": last}),
            serde_json::json!({"type": "assistant", "message": {"content": []}}),
        ),
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(fake.texts().len(), 1 + offers);
    assert!(!inbox_state(&f, &launched).shown.contains(&first));
    // The transcript shows it presented, then answered.
    append_text(
        &fake.transcript,
        &format!(
            "{}\n{}\n",
            serde_json::json!({"type": "user", "message": {"role": "user",
                "content": [{"type": "text", "text": last}]}}),
            serde_json::json!({"type": "assistant", "message": {"content": []}}),
        ),
    );
    let texts = fake.wait_for(2 + offers);
    let next = texts.last().unwrap();
    assert!(
        next.contains("the second message") && !next.contains("the first message"),
        "{next}"
    );
    let state = inbox_state(&f, &launched);
    assert!(state.shown.contains(&first), "{state:?}");
    let (end, _) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
}

/// A turn whose last call used more than the declared share of the window
/// ends the context: the feeder records where it ended and closes the
/// agent's input after the completed turn, the agent exits, and once it is
/// settled and archived its next context is due and starts by itself.
#[test]
fn a_fed_claude_past_its_share_closes_its_input_and_its_next_context_is_due() {
    let f = fixture();
    let launched = fed_claude(&f, "fill-test");
    let news = LiveNews::default();
    news.push(byte_id(41), "News: never fed");
    let fake = FakeClaude::start(&f, &launched, &news, 90, |dir| {
        std::fs::write(dir.join("tokens"), "950").unwrap();
    });
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !fake.feeder_ended() {
        assert!(
            std::time::Instant::now() < deadline,
            "the feeder did not end"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    let texts = fake.texts();
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::ContextOver);
    assert!(status.success(), "the agent exits once its input closes");
    assert_eq!(texts.len(), 1, "the prompt only: {texts:?}");
    let run = newest_run(&f.spawn, &launched);
    assert_eq!(run.context_occupancy, [950]);
    assert_eq!(run.context_limit, [900]);
    set_unit(&f, "deactivating");
    settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
    let run = newest_run(&f.spawn, &launched);
    assert_eq!(
        run.report_text.as_deref(),
        Some("turn 1"),
        "the last result's text"
    );
    assert!(ended_clean(&run, false), "{}", describe_end(&run));
    assert_eq!(reached_its_limit(&run), Ok(()), "{:?}", run.archive_outcome);
    let told = f.told("fill-test");
    assert!(told.contains("past its context limit of 900"), "{told}");
    assert!(told.contains("Its next context starts by itself"), "{told}");
    assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
}

/// A fed Claude ended below its share (it despawned, or was stopped) is
/// not at its limit: no next context.
#[test]
fn a_fed_claude_below_its_share_is_not_at_its_limit() {
    let f = fixture();
    let launched = fed_claude(&f, "below-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 90, |dir| {
        std::fs::write(dir.join("tokens"), "900").unwrap();
    });
    fake.wait_for(1);
    std::thread::sleep(Duration::from_millis(200));
    assert!(!fake.feeder_ended(), "900 of 1000 is not past 90%");
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
    assert!(status.success());
    set_unit(&f, "deactivating");
    settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
    let run = newest_run(&f.spawn, &launched);
    assert!(run.context_occupancy.is_empty(), "{run:?}");
    assert!(reached_its_limit(&run).is_err());
    assert!(f.launcher.waiters.lock().unwrap().is_empty());
}

/// Wait until the feeder has ended, or fail.
fn until_ended(fake: &FakeClaude) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !fake.feeder_ended() {
        assert!(
            std::time::Instant::now() < deadline,
            "the feeder did not end"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until `check` holds of the run's inbox state, or fail.
fn until_state(f: &Fixture, launched: &Launched, what: &str, check: impl Fn(&InboxState) -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let state = inbox_state(f, launched);
        if check(&state) {
            return;
        }
        assert!(std::time::Instant::now() < deadline, "{what}: {state:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// The report's `result` lines so far.
fn results(f: &Fixture, launched: &Launched) -> usize {
    std::fs::read_to_string(f.spawn.launch.file(&launched.name, "report"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains(r#""type": "result""#))
        .count()
}

/// A turn that ended in an error result ended an unfed Claude's run; a fed
/// one still waits for input. Its feeder closes it, so it ends the same way,
/// and settlement reads its terminal result, whatever its exit code: a
/// prompt too long is its context's end, and its next context starts.
#[test]
fn a_fed_claude_whose_turn_failed_has_its_input_closed() {
    let f = fixture();
    let launched = fed_claude(&f, "failed-test");
    let news = LiveNews::default();
    news.push(byte_id(51), "News: never fed");
    let fake = FakeClaude::start(&f, &launched, &news, 100, |dir| {
        std::fs::write(dir.join("error"), "prompt_too_long").unwrap();
    });
    until_ended(&fake);
    assert_eq!(fake.texts().len(), 1);
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::TurnFailed);
    assert!(
        status.success(),
        "stdin's end after an error result: exit 0"
    );
    set_unit(&f, "deactivating");
    settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
    let run = newest_run(&f.spawn, &launched);
    assert!(run.limit_ended, "{}", describe_end(&run));
    assert!(!run.provider_error_ended);
    assert_eq!(reached_its_limit(&run), Ok(()), "{:?}", run.archive_outcome);
    assert!(ended_clean(&run, false), "{}", describe_end(&run));
    assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
}

/// A failed turn is no delivery, though the CLI writes the news, and an
/// answer may come before the call that failed (its API error is an
/// assistant line too); and a provider's error
/// ends the run as one, whatever its exit code, so its next context goes
/// to another provider.
#[test]
fn a_fed_claude_turn_that_failed_delivers_nothing_and_ends_as_a_provider_error() {
    let f = fixture();
    // Somewhere to go: the next context needs another provider with room.
    super::hosted_rollover::record_fresh_quota(&f, crate::schemas::quota::PROVIDER_CODEX, 15.0);
    let launched = fed_claude(&f, "rate-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 100, |_| {});
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no first result");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::write(fake.dir.join("error"), "rate_limit").unwrap();
    // Its first call answered, then a later call failed: the turn failed.
    std::fs::write(fake.dir.join("partial"), "").unwrap();
    let id = byte_id(52);
    news.push(id, "News: in a failed turn");
    until_ended(&fake);
    let texts = fake.texts();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[1].contains("in a failed turn"), "{}", texts[1]);
    let state = inbox_state(&f, &launched);
    assert!(!state.shown.contains(&id), "not delivered: {state:?}");
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::TurnFailed);
    assert!(status.success());
    set_unit(&f, "deactivating");
    settle_as(&f, &launched, Exit::from_systemd("exited", "0", "success")).unwrap();
    let run = newest_run(&f.spawn, &launched);
    assert!(run.provider_error_ended, "{}", describe_end(&run));
    assert!(!run.limit_ended);
    assert!(!ended_clean(&run, false), "{}", describe_end(&run));
    assert_eq!(f.launcher.waiters.lock().unwrap().len(), 1);
}

/// Stdout can come before the session's transcript: a turn whose result is
/// there while its transcript is not yet is waited for one read before its
/// news is offered again, so a late file does not bring the news twice.
#[test]
fn a_fed_claude_offer_waits_one_read_for_a_late_transcript() {
    let f = fixture();
    let launched = fed_claude(&f, "late-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start_every(&f, &launched, &news, 100, Duration::from_secs(1), |_| {});
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no first result");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::write(fake.dir.join("late"), "").unwrap();
    let id = byte_id(53);
    news.push(id, "News: written before its transcript");
    fake.wait_for(2);
    until_state(&f, &launched, "the turn ended unseen once", |state| {
        state.offer.as_ref().is_some_and(|offer| offer.ended)
    });
    assert_eq!(fake.texts().len(), 2, "not offered again yet");
    std::fs::write(fake.dir.join("flush"), "").unwrap();
    until_state(&f, &launched, "delivered", |state| {
        state.shown.contains(&id)
    });
    std::thread::sleep(Duration::from_millis(1_500));
    let texts = fake.texts();
    assert_eq!(texts.len(), 2, "offered once: {texts:?}");
    let (end, _) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
}

/// A context's end that could not be recorded does not close the input:
/// closed, its run would settle as a plain end, and a standing zooid would
/// rest with no next context. The feeder tries again at its next read.
#[test]
fn a_fed_claude_end_not_recorded_keeps_its_input_open_and_is_tried_again() {
    let f = fixture();
    let launched = fed_claude(&f, "record-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 90, |dir| {
        std::fs::write(dir.join("tokens"), "950").unwrap();
        std::fs::write(dir.join("hold"), "").unwrap();
    });
    fake.wait_for(1);
    // The feeder has read its run's start; now its writes fail.
    std::thread::sleep(Duration::from_millis(300));
    let key = f.directory.path().join("spawn.key");
    let away = f.directory.path().join("spawn.key.away");
    std::fs::rename(&key, &away).unwrap();
    fake.release();
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no first result");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::thread::sleep(Duration::from_millis(300));
    let open = !fake.feeder_ended();
    std::fs::rename(&away, &key).unwrap();
    assert!(open, "the input closed with nothing recorded");
    until_ended(&fake);
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::ContextOver);
    assert!(status.success());
    let run = newest_run(&f.spawn, &launched);
    assert_eq!(run.context_occupancy, [950]);
    assert_eq!(run.context_limit, [900]);
}

/// A fed Claude reads stream-json from its feeder, writes it to its report,
/// and has no inbox hooks; its feeder is told it feeds Claude, and feeds it
/// claimed too. A Claude whose input a node holds is fed as well: it reads
/// stream-json from its parent, the node's claimed feeder, and has no hooks.
#[test]
fn a_fed_claude_streams_and_has_no_inbox_hooks_and_a_parented_one_is_fed_by_its_node() {
    let f = fixture();
    let launched = f.spawn.run(&f.request("Fed claude task.")).unwrap();
    let script = f.script(0);
    let settings = f.spawn.launch.file(&launched.name, "settings.json");
    assert!(
        script.contains(&format!(
            "--settings {} --input-format stream-json --verbose --output-format stream-json < <(",
            settings.display()
        )),
        "{script}"
    );
    assert!(
        script.contains(&format!(
            "feed {} --run {:x} --agent $$ --provider claude --context-percent 90 2>> ",
            launched.name, launched.run
        )),
        "{script}"
    );
    assert_eq!(std::fs::read_to_string(&settings).unwrap(), "{}\n");
    // Its context ends at its share, after a turn: Claude does not compact
    // it mid-turn first.
    assert!(
        script.contains("export DISABLE_AUTO_COMPACT=1\n"),
        "{script}"
    );
    // A claimed Claude is fed too: its feeder writes the prompt, as stream-json.
    let mut out = Vec::new();
    let end = f
        .spawn
        .feed(
            &FeedRequest {
                name: launched.name.clone(),
                run: launched.run,
                interval: Duration::from_millis(1),
                rounds: Some(1),
                claimed: true,
                provider: Provider::Claude,
                context_percent: 100,
            },
            &mut out,
        )
        .unwrap();
    assert_eq!(end, FeedEnd::Rounds);
    let out = String::from_utf8(out).unwrap();
    assert_eq!(out.lines().count(), 1, "{out}");
    let event: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(event["type"], "user", "{out}");

    let node = f.relaunch(|launch| launch.parent_owned = true);
    let parented = node.run(&f.request("Parented claude task.")).unwrap();
    let script = std::fs::read_to_string(node.launch.file(&parented.name, "sh")).unwrap();
    assert!(
        script.contains("--input-format stream-json --verbose --output-format stream-json"),
        "{script}"
    );
    assert!(
        script.contains("export DISABLE_AUTO_COMPACT=1\n"),
        "{script}"
    );
    // The node holds its input: no feeder of its own runs in the script.
    assert!(!script.contains("< <("), "{script}");
    let settings = node.launch.file(&parented.name, "settings.json");
    assert_eq!(std::fs::read_to_string(settings).unwrap(), "{}\n");
}

/// The node's side of a claimed fed Claude: its adapter's recipient file
/// names Claude and the projects its sessions are in, and each call is the
/// node's JSON, as `zooid delivery-adapter` answers it.
struct Node {
    recipient: crate::spawn::handoff::Recipient,
    delivery: Id,
    binding: Id,
    run: Id,
    session: String,
    _data: tempfile::TempDir,
}

impl Node {
    fn new(f: &Fixture, launched: &Launched) -> Self {
        use std::os::unix::fs::PermissionsExt as _;
        let data = tempfile::tempdir().unwrap();
        std::fs::set_permissions(data.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let file = data.path().join(crate::spawn::handoff::RECIPIENT_FILE);
        let value = serde_json::json!({
            "zooid": launched.name,
            "state_dir": f.spawn.launch.state_dir,
            "provider": "claude",
            "claude_projects": f.directory.path().join("claude-projects"),
        });
        std::fs::write(&file, value.to_string()).unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
        Self {
            recipient: crate::spawn::handoff::Recipient::load(data.path()).unwrap(),
            delivery: *ufoid(),
            binding: *ufoid(),
            run: launched.run,
            session: claude_session_for(launched.run),
            _data: data,
        }
    }

    fn call(
        &self,
        call: crate::spawn::handoff::Call,
        extra: serde_json::Value,
    ) -> serde_json::Value {
        let mut value = serde_json::json!({
            "delivery": format!("{:x}", self.delivery),
            "binding": format!("{:x}", self.binding),
            "workspace": format!("{:x}", *ufoid()),
            "persona": format!("{:x}", *ufoid()),
            "run": format!("{:x}", self.run),
            "conversation": self.session,
        });
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        crate::spawn::handoff::answer(&self.recipient, call, &serde_json::to_vec(&value).unwrap())
            .unwrap()
    }

    fn deliver(&self, report: &str) -> serde_json::Value {
        self.call(
            crate::spawn::handoff::Call::Deliver,
            serde_json::json!({ "report": report }),
        )
    }

    fn lookup(&self, predecessor: bool) -> serde_json::Value {
        self.call(
            crate::spawn::handoff::Call::Lookup,
            serde_json::json!({ "predecessor": predecessor }),
        )
    }

    /// The text the feeder writes for this delivery.
    fn presented(&self, report: &str) -> String {
        crate::spawn::handoff::presented_text(self.delivery, report)
    }
}

fn offer_state(f: &Fixture, launched: &Launched) -> Option<crate::spawn::handoff::OfferState> {
    crate::spawn::handoff::Handoff::new(&f.spawn.launch.state_dir, &launched.name)
        .offer()
        .unwrap()
        .map(|offer| offer.state)
}

fn custody(f: &Fixture, launched: &Launched) -> Option<Id> {
    crate::spawn::handoff::Handoff::new(&f.spawn.launch.state_dir, &launched.name)
        .custody()
        .unwrap()
}

/// Wait until the node's lookup answers `status`, or fail.
fn until_status(node: &Node, status: &str) -> serde_json::Value {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let answer = node.lookup(false);
        if answer["status"] == status {
            return answer;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "not {status}: {answer}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Some sixty of a feeder's reads.
fn some_reads() {
    std::thread::sleep(Duration::from_millis(300));
}

/// A claimed fed Claude hears news mid-turn, between two steps, as the old
/// windows did (goal 9757224f, JP 14 Dec): its feeder tells the node the
/// run's session as its Claude names it, and writes the node's offer while
/// the prompt's turn is under way, not held for its result. The CLI takes
/// it in once the running tool ends, as a `queued_command` attachment, and
/// answers it in the same turn: one result for both. The node's lookup
/// accepts it at that attachment, once and for all. One offer is in flight:
/// another delivery meanwhile is held, and nothing more is written.
#[test]
fn a_claimed_fed_claude_takes_an_offer_mid_turn_and_it_settles_once() {
    let f = fixture();
    let launched = fed_claude(&f, "claimed-claude-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |dir| {
        std::fs::write(dir.join("hold"), "").unwrap();
    });
    let node = Node::new(&f, &launched);
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while fake.told.lock().unwrap().is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the node was not told"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        *fake.told.lock().unwrap(),
        [(launched.run, node.session.clone())]
    );
    assert_eq!(custody(&f, &launched), Some(launched.run));
    let report = "News: JP on Discord.\n";
    assert_eq!(node.deliver(report)["status"], "pending");
    // The prompt's turn is under way, and the offer goes in all the same.
    let texts = fake.wait_for(2);
    assert_eq!(texts[1], node.presented(report));
    assert_eq!(results(&f, &launched), 0, "written mid-turn");
    assert_eq!(
        offer_state(&f, &launched),
        Some(crate::spawn::handoff::OfferState::Handing(
            crate::spawn::handoff::Path::Stdin
        ))
    );
    // Taken in by the CLI is not presented: no evidence before the tool ends.
    assert_eq!(node.lookup(false)["status"], "pending");
    let second = Node {
        delivery: *ufoid(),
        ..Node::new(&f, &launched)
    };
    assert_eq!(
        second.deliver("News: a second line.\n")["status"],
        "held",
        "one offer in flight"
    );
    some_reads();
    assert_eq!(fake.texts().len(), 2, "once: {:?}", fake.texts());
    fake.release();
    let accepted = until_status(&node, "accepted");
    // The turn is the session's, at the attachment that presented it.
    let whole = std::fs::read_to_string(&fake.transcript).unwrap();
    let at = whole
        .find(&crate::spawn::handoff::delivery_line(node.delivery))
        .unwrap();
    let start = whole[..at].rfind('\n').map_or(0, |end| end + 1);
    assert!(
        whole[start..].starts_with(r#"{"type": "attachment""#),
        "a queued_command: {whole}"
    );
    assert_eq!(accepted["turn"], format!("{}:{start}", node.session));
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no result");
        std::thread::sleep(Duration::from_millis(10));
    }
    some_reads();
    assert_eq!(results(&f, &launched), 1, "one turn answered both");
    assert_eq!(fake.texts().len(), 2, "once: {:?}", fake.texts());
    assert_eq!(node.lookup(false), accepted);
    assert_eq!(
        node.deliver(report),
        accepted,
        "delivered again, settled once"
    );
    // Settled, the slot takes the next delivery, and it goes in between turns.
    assert_eq!(
        second.deliver("News: a second line.\n")["status"],
        "pending"
    );
    let texts = fake.wait_for(3);
    assert_eq!(texts[2], second.presented("News: a second line.\n"));
    let settled = until_status(&second, "accepted");
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
    assert!(status.success());
    assert_eq!(custody(&f, &launched), None);
    // The slot holds the newest offer; its run fenced, it stays settled.
    assert_eq!(second.lookup(true), settled);
}

/// An offer written mid-turn while the turn's last call runs is not taken
/// in by that turn: the CLI holds it queued, and it is the next turn. The
/// turn's result then follows the write, yet the agent is not idle, so a
/// context past its share does not close its input with the offer still
/// queued. Only once the session's transcript shows it taken in, and its
/// own turn has ended, does the context end; and the offer settles.
#[test]
fn a_claimed_fed_claude_offer_queued_past_its_turn_is_heard_before_its_context_ends() {
    let f = fixture();
    let launched = fed_claude(&f, "spill-claude-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |dir| {
        for switch in ["hold", "spill", "gap"] {
            std::fs::write(dir.join(switch), "").unwrap();
        }
        // Every turn is past the whole window.
        std::fs::write(dir.join("tokens"), "2000").unwrap();
    });
    let node = Node::new(&f, &launched);
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while custody(&f, &launched).is_none() {
        assert!(std::time::Instant::now() < deadline, "no custody");
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = "News: late in a turn.\n";
    assert_eq!(node.deliver(report)["status"], "pending");
    let texts = fake.wait_for(2);
    assert_eq!(texts[1], node.presented(report));
    fake.release();
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no first result");
        std::thread::sleep(Duration::from_millis(10));
    }
    // The prompt's turn ended past its share, with the offer still queued.
    some_reads();
    assert!(
        !fake.feeder_ended(),
        "its input stays open while it is queued"
    );
    let delivery = crate::spawn::handoff::delivery_line(node.delivery);
    assert!(
        !std::fs::read_to_string(&fake.transcript)
            .unwrap()
            .contains(&delivery),
        "not taken in yet"
    );
    std::fs::remove_file(fake.dir.join("gap")).unwrap();
    until_ended(&fake);
    assert_eq!(results(&f, &launched), 2);
    until_status(&node, "accepted");
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::ContextOver);
    assert!(status.success());
    assert_eq!(custody(&f, &launched), None);
}

/// Mid-turn writes wait for the run's own `init`: before it, the report
/// does not show that this CLI has started, so nothing but the prompt is
/// written. Once it has, the offer goes in mid-turn, during the prompt's
/// turn.
#[test]
fn a_claimed_fed_claude_takes_no_offer_before_its_init() {
    let f = fixture();
    let launched = fed_claude(&f, "quiet-claude-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |dir| {
        for switch in ["hold", "quiet"] {
            std::fs::write(dir.join(switch), "").unwrap();
        }
    });
    let node = Node::new(&f, &launched);
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while custody(&f, &launched).is_none() {
        assert!(std::time::Instant::now() < deadline, "no custody");
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = "News: before the start.\n";
    assert_eq!(node.deliver(report)["status"], "pending");
    some_reads();
    assert_eq!(fake.texts().len(), 1, "before init: {:?}", fake.texts());
    assert_eq!(
        offer_state(&f, &launched),
        Some(crate::spawn::handoff::OfferState::Prepared)
    );
    std::fs::remove_file(fake.dir.join("quiet")).unwrap();
    let texts = fake.wait_for(2);
    assert_eq!(texts[1], node.presented(report));
    assert_eq!(results(&f, &launched), 0, "written mid-turn");
    fake.release();
    until_status(&node, "accepted");
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
    assert!(status.success());
}

/// A session whose transcript cannot be found leaves nothing to wait for:
/// after a mid-turn write its turns are judged from the report alone, as
/// before mid-turn writes, so a context past its share still ends after
/// its turn, and the offer, with no evidence, stays held.
#[test]
fn a_claimed_fed_claude_without_a_transcript_still_ends_its_context() {
    let f = fixture();
    let launched = fed_claude(&f, "blind-steer-claude-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |dir| {
        for switch in ["hold", "blind"] {
            std::fs::write(dir.join(switch), "").unwrap();
        }
        std::fs::write(dir.join("tokens"), "2000").unwrap();
    });
    let node = Node::new(&f, &launched);
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while custody(&f, &launched).is_none() {
        assert!(std::time::Instant::now() < deadline, "no custody");
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = "News: nowhere to be read.\n";
    assert_eq!(node.deliver(report)["status"], "pending");
    let texts = fake.wait_for(2);
    assert_eq!(texts[1], node.presented(report));
    fake.release();
    until_ended(&fake);
    assert!(!fake.transcript.exists(), "no transcript was written");
    let (end, _) = fake.finish();
    assert_eq!(end, FeedEnd::ContextOver);
    assert_eq!(node.lookup(true)["status"], "held");
}

/// The rule of 10 Dec, claimed: an offer whose turn ended with nothing in
/// the session's transcript showing it is not settled. It stays handed off
/// and is not written again; the node's lookup answers pending, and held
/// once the run is its predecessor: never accepted, never not_submitted.
#[test]
fn a_claimed_fed_claude_offer_with_no_evidence_stays_held() {
    let f = fixture();
    let launched = fed_claude(&f, "blind-claude-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |dir| {
        std::fs::write(dir.join("blind"), "").unwrap();
    });
    let node = Node::new(&f, &launched);
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no first result");
        std::thread::sleep(Duration::from_millis(10));
    }
    let report = "News: unseen.\n";
    assert_eq!(node.deliver(report)["status"], "pending");
    let texts = fake.wait_for(2);
    assert_eq!(texts[1], node.presented(report));
    while results(&f, &launched) < 2 {
        assert!(std::time::Instant::now() < deadline, "no second result");
        std::thread::sleep(Duration::from_millis(10));
    }
    some_reads();
    assert_eq!(
        fake.texts().len(),
        2,
        "not written again: {:?}",
        fake.texts()
    );
    assert_eq!(
        offer_state(&f, &launched),
        Some(crate::spawn::handoff::OfferState::Handing(
            crate::spawn::handoff::Path::Stdin
        ))
    );
    assert_eq!(node.lookup(false)["status"], "pending");
    assert_eq!(node.lookup(true)["status"], "held");
    let (end, _) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
    assert_eq!(custody(&f, &launched), None);
    assert_eq!(
        node.lookup(true)["status"],
        "held",
        "fenced, and still held"
    );
}

/// A claimed fed Claude whose turn failed: the CLI writes the offer to the
/// session's transcript, then the failed call's synthetic answer
/// (`isApiErrorMessage`), which is no evidence. The feeder ends as an
/// unclaimed one does, with the run's custody, and the offer stays held.
#[test]
fn a_claimed_fed_claude_turn_that_failed_settles_nothing() {
    let f = fixture();
    let launched = fed_claude(&f, "failed-claude-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |_| {});
    let node = Node::new(&f, &launched);
    fake.wait_for(1);
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while results(&f, &launched) < 1 {
        assert!(std::time::Instant::now() < deadline, "no first result");
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::write(fake.dir.join("error"), "rate_limit").unwrap();
    let report = "News: in a failed turn.\n";
    assert_eq!(node.deliver(report)["status"], "pending");
    until_ended(&fake);
    let texts = fake.texts();
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert_eq!(texts[1], node.presented(report));
    let transcript = std::fs::read_to_string(&fake.transcript).unwrap();
    assert!(
        transcript.contains(&crate::spawn::handoff::delivery_line(node.delivery)),
        "the CLI wrote it: {transcript}"
    );
    assert!(transcript.contains("isApiErrorMessage"), "{transcript}");
    let (end, status) = fake.finish();
    assert_eq!(end, FeedEnd::TurnFailed);
    assert!(status.success());
    assert_eq!(custody(&f, &launched), None);
    assert_eq!(node.lookup(false)["status"], "pending");
    assert_eq!(node.lookup(true)["status"], "held");
}

/// luzuv's open item: a fed Claude whose turn failed has its input closed;
/// if it does not exit, its feeder has its unit stopped
/// ([`Spawn::outlive_input`]), and it ends by a signal. The signal is the
/// stop's: settlement reads the bound result before it. A provider's error
/// ends it as one, and its next context goes to another provider; a prompt
/// too long is its context's end, a clean one, and its next context starts.
#[test]
fn a_fed_claude_stopped_after_its_turn_failed_ends_as_its_result_says() {
    for (reason, provider_error) in [("rate_limit", true), ("prompt_too_long", false)] {
        let f = fixture();
        super::hosted_rollover::record_fresh_quota(&f, crate::schemas::quota::PROVIDER_CODEX, 15.0);
        let name = format!("stopped-{}", reason.replace('_', "-"));
        let launched = fed_claude(&f, &name);
        let news = LiveNews::default();
        let fake = FakeClaude::start(&f, &launched, &news, 100, |dir| {
            std::fs::write(dir.join("error"), reason).unwrap();
        });
        until_ended(&fake);
        let (end, _) = fake.finish();
        assert_eq!(end, FeedEnd::TurnFailed, "{reason}");
        // Its agent did not exit: the feeder tags the run, then stops it.
        let mut agent = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        set_unit(&f, "active");
        let ended = f
            .spawn
            .outlive_input(&super::watch(
                &name,
                launched.run,
                agent.id(),
                Duration::from_millis(100),
            ))
            .unwrap();
        assert_eq!(ended, AgentEnd::Stopped);
        agent.kill().unwrap();
        agent.wait().unwrap();
        set_unit(&f, "deactivating");
        settle_as(
            &f,
            &launched,
            Exit::from_systemd("killed", "TERM", "signal"),
        )
        .unwrap();
        let run = newest_run(&f.spawn, &launched);
        let end = describe_end(&run);
        assert!(run.stopped_unexited, "{reason}: {end}");
        assert_eq!(run.provider_error_ended, provider_error, "{reason}: {end}");
        assert_eq!(run.limit_ended, !provider_error, "{reason}: {end}");
        assert_eq!(ended_clean(&run, false), !provider_error, "{reason}: {end}");
        if !provider_error {
            assert!(end.contains("its context ended (a clean end)"), "{end}");
        }
        assert_eq!(
            f.launcher.waiters.lock().unwrap().len(),
            1,
            "{reason}: its next context is due: {end}"
        );
    }
}

/// Claude Code's stream-json stdin parser rejects a single input line past
/// 64 KiB (SyntaxError at 65,381 chars on 2.1.346). A fed Claude run whose
/// inline prompt exceeds 32 KiB splits its wake into part files under
/// `<name>.wake/`, keeping the first stream-json line well under 60 KiB.
#[test]
fn a_fed_claude_with_a_large_wake_splits_it_into_part_files_under_64k() {
    let f = fixture_rendering(StubRenderer {
        fixed: "w".repeat(90_000),
        ..Default::default()
    });
    let mut request = named(&f, "Large wake fed Claude.", "claude-large-wake", true);
    request.provider = Provider::Claude;
    let launched = f.spawn.run(&request).unwrap();
    let prompt = std::fs::read_to_string(f.spawn.launch.file(&launched.name, "prompt")).unwrap();
    let line = crate::spawn::claude_feed::user_message(&prompt);
    assert!(
        line.len() <= 60_000,
        "first stream-json line {} bytes must stay under Claude's 64 KiB cap",
        line.len()
    );
    assert!(
        prompt.contains("Your wake is not in this message."),
        "{prompt}"
    );
    assert!(
        prompt.contains("in the files named under # Wake below"),
        "{prompt}"
    );
    let wake_dir = f.spawn.launch.wake_dir(&launched.name);
    assert!(
        wake_dir.join("part-1-of-3.md").is_file() || wake_dir.join("part-01-of-03.md").is_file(),
        "wake part files must exist in {}",
        wake_dir.display()
    );
}

/// How many `rate_limit_event`s the fake has written to its report.
fn rate_events(f: &Fixture, launched: &Launched) -> usize {
    std::fs::read_to_string(f.spawn.launch.file(&launched.name, "report"))
        .unwrap_or_default()
        .lines()
        .filter(|line| line.contains("\"rate_limit_event\""))
        .count()
}

fn wait_rate_events(f: &Fixture, launched: &Launched, count: usize) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while rate_events(f, launched) < count {
        assert!(
            std::time::Instant::now() < deadline,
            "no {count} rate events"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Goal 85c7eae5: a headless Claude's quota was recorded by nothing after
/// the interactive status line retired. The feeder records the readings
/// its run reports (`rate_limit_event`) as quota observations of the
/// configured account: once per change, not once per event.
#[test]
fn a_fed_claude_records_its_rate_limit_readings_as_quota() {
    let f = fixture();
    std::fs::write(
        f.directory.path().join("claude-account.sha256"),
        "a1b2c3d4\n",
    )
    .unwrap();
    let launched = fed_claude(&f, "quota-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 100, |dir| {
        std::fs::write(dir.join("rate"), "0.36").unwrap();
    });
    fake.wait_for(1);
    wait_rate_events(&f, &launched, 1);
    // The same reading a turn later: no new record.
    news.push(byte_id(41), "News: the first message");
    fake.wait_for(2);
    wait_rate_events(&f, &launched, 2);
    std::thread::sleep(Duration::from_millis(200));
    std::fs::write(fake.dir.join("rate"), "0.29").unwrap();
    news.push(byte_id(42), "News: the second message");
    fake.wait_for(3);
    wait_rate_events(&f, &launched, 3);
    std::thread::sleep(Duration::from_millis(300));
    let (end, _) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);

    let view = crate::quota::Quota::with_storage(f.storage.clone())
        .show()
        .unwrap();
    assert_eq!(view.examined, 2, "one record per change: {:?}", view.groups);
    assert_eq!(view.groups.len(), 1, "{:?}", view.groups);
    let group = &view.groups[0];
    assert_eq!(group.provider, crate::schemas::quota::PROVIDER_CLAUDE);
    assert_eq!(group.account, "a1b2c3d4");
    assert_eq!(group.window_secs, 604_800);
    assert_eq!(group.used_percent, [29.0]);
    assert_eq!(
        group.resets_at,
        [crate::quota::unix_to_tai_ns(1_797_678_000)]
    );
    // The event's own time, from the third turn's event.
    assert_eq!(group.observed, crate::quota::unix_to_tai_ns(1_797_278_403));
    assert_eq!(group.host, [crate::quota::local_host().unwrap()]);
}

/// Without the account file the feeder records nothing, rather than invent
/// an account, and the feed goes on as before.
#[test]
fn a_fed_claude_without_an_account_records_no_quota() {
    let f = fixture();
    let launched = fed_claude(&f, "quota-none-test");
    let news = LiveNews::default();
    let fake = FakeClaude::start(&f, &launched, &news, 100, |dir| {
        std::fs::write(dir.join("rate"), "0.36").unwrap();
    });
    fake.wait_for(1);
    wait_rate_events(&f, &launched, 1);
    news.push(byte_id(43), "News: still fed");
    let texts = fake.wait_for(2);
    assert!(texts[1].contains("still fed"), "{}", texts[1]);
    let (end, _) = fake.finish();
    assert_eq!(end, FeedEnd::Stopped);
    let view = crate::quota::Quota::with_storage(f.storage.clone())
        .show()
        .unwrap();
    assert_eq!(view.examined, 0, "{:?}", view.groups);
}

/// A node delivering news still needs the provider's own quota reading.
/// Ending on the first result makes the assertion independent of wall time.
#[test]
fn a_claimed_fed_claude_records_quota_before_ending_its_context() {
    let f = fixture();
    std::fs::write(
        f.directory.path().join("claude-account.sha256"),
        "a1b2c3d4\n",
    )
    .unwrap();
    let launched = fed_claude(&f, "claimed-quota-test");
    let fake = FakeClaude::start_claimed(&f, &launched, |dir| {
        std::fs::write(dir.join("rate"), "0.36").unwrap();
        std::fs::write(dir.join("tokens"), "2000").unwrap();
    });
    until_ended(&fake);
    assert_eq!(fake.finish().0, FeedEnd::ContextOver);
    assert_eq!(rate_events(&f, &launched), 1);
    let view = crate::quota::Quota::with_storage(f.storage.clone())
        .show()
        .unwrap();
    assert_eq!(view.examined, 1);
    let group = &view.groups[0];
    assert_eq!(group.account, "a1b2c3d4");
    assert_eq!(group.used_percent, [36.0]);
    assert_eq!(group.observed, crate::quota::unix_to_tai_ns(1_797_278_401));
}
