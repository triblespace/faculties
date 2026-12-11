//! A fed Claude zooid (`claude -p --input-format stream-json`), fed by its
//! feeder as agy is. A fake `claude` speaks stream-json: it logs every line
//! as it arrives, mid-turn too, writes the session's transcript as the CLI does (a user line,
//! then the reply), and holds a turn open while a `hold` file is there. No
//! model runs.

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
    tokens = int(open(os.path.join(d, "tokens")).read()) if there("tokens") else 10
    out({"type": "assistant", "parent_tool_use_id": None,
         "message": {"usage": {"input_tokens": tokens, "output_tokens": 0}}})
    while there("hold"):
        time.sleep(0.02)
    out({"type": "result", "subtype": "success", "is_error": error is not None,
         "terminal_reason": error, "result": "turn %d" % n,
         "session_id": s, "usage": {"input_tokens": 999999},
         "modelUsage": {"claude-opus-5-5": {"contextWindow": 1000}}})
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
            claimed: false,
            provider: Provider::Claude,
            context_percent,
        };
        let stopping = stop.clone();
        // The agent's input closes when the feeder ends and drops it.
        let feeder =
            std::thread::spawn(move || spawn.feed_until(&request, &mut input, &stopping).unwrap());
        Self {
            dir,
            transcript,
            child,
            stop,
            feeder: Some(feeder),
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
/// and has no inbox hooks; its feeder is told it feeds Claude. A Claude
/// whose input a node holds is not fed, and keeps its hooks.
#[test]
fn a_fed_claude_streams_and_has_no_inbox_hooks_and_a_parented_one_keeps_them() {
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
    // A claimed Claude is not fed yet: its feeder refuses.
    let error = f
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
            &mut Vec::new(),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("not supported"), "{error:#}");

    let node = f.relaunch(|launch| launch.parent_owned = true);
    let parented = node.run(&f.request("Parented claude task.")).unwrap();
    let script = std::fs::read_to_string(node.launch.file(&parented.name, "sh")).unwrap();
    assert!(script.contains("--output-format json"), "{script}");
    assert!(!script.contains("stream-json"), "{script}");
    assert!(!script.contains("DISABLE_AUTO_COMPACT"), "{script}");
    let settings = node.launch.file(&parented.name, "settings.json");
    assert!(std::fs::read_to_string(settings)
        .unwrap()
        .contains("inbox post"));
}
