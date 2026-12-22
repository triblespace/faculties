use anybytes::Bytes;
use clap::Parser;
use faculties::mcp::{Faculty, InvalidArguments, Server};
use faculties::orient::{mcp, NewsForm, Orient, ShowOptions, WaitOptions, WakeOptions};
use faculties::out::{Out, Part};
use faculties::schemas::swarm_health::{self as health, Component, Condition, Recorder, State};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use triblespace::core::collection::lww_register::register_coordinates;
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;
use triblespace::core::collection::{
    CollectionRead, CollectionRecord, CollectionStore, CollectionStoreExt,
};
use triblespace::core::metadata;
use triblespace::prelude::*;

struct Fixture {
    directory: tempfile::TempDir,
    pile: PathBuf,
    key: PathBuf,
    persona: Id,
    sender: Id,
}
impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("orient.pile");
        let key = directory.path().join("explicit.key");
        fs::File::create(&pile).unwrap();
        faculties::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let fixture = Self {
            directory,
            pile,
            key,
            persona: *fucid(),
            sender: *fucid(),
        };
        // Orient deliberately ignores inbox rows addressed to non-person
        // anchors. Real Message calls resolve registered Relations identities.
        fixture.person(fixture.persona);
        fixture.person(fixture.sender);
        fixture
    }
    fn orient(&self) -> Orient {
        Orient::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn adapter(&self) -> mcp::Orient {
        mcp::Orient::new(self.pile.clone(), Some(self.key.clone()))
    }
    fn who(&self) -> String {
        format!("{:x}", self.persona)
    }
    fn process(&self, trace: Option<&str>) -> std::process::Command {
        self.process_with_key(&self.key, trace)
    }
    fn process_with_key(&self, key: &Path, trace: Option<&str>) -> std::process::Command {
        let mut command = std::process::Command::new(env!("CARGO_BIN_EXE_orient"));
        command
            .args([
                "--pile",
                self.pile.to_str().unwrap(),
                "--key",
                key.to_str().unwrap(),
            ])
            .args(["--persona", &self.who()])
            .env_remove("ORIENT_TRACE_REFRESH");
        for (name, _) in std::env::vars_os() {
            if name
                .to_string_lossy()
                .starts_with(faculties::collection_names::COLLECTION_OVERRIDE_PREFIX)
            {
                command.env_remove(name);
            }
        }
        if let Some(trace) = trace {
            command.env("ORIENT_TRACE_REFRESH", trace);
        }
        command
    }
    fn cli(&self, args: &[&str]) -> Vec<Part> {
        let mut argv = vec![
            "orient",
            "--pile",
            self.pile.to_str().unwrap(),
            "--key",
            self.key.to_str().unwrap(),
        ];
        argv.extend_from_slice(args);
        let cli = faculties::orient::cli::Cli::try_parse_from(argv).unwrap();
        let mut parts = Vec::new();
        faculties::orient::cli::execute(
            cli,
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
        parts
    }
    fn publish(&self, scope: Id, fragment: Fragment) {
        let signer = faculties::storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile =
            faculties::storage::open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        let collection =
            faculties::collection_names::open_configured(&mut pile, scope, signer.verifying_key())
                .unwrap();
        pile.commit(collection, &signer, fragment).unwrap();
        // As every writer does: ensure the derived views Orient reads. Orient
        // itself does no upkeep.
        drop(
            pollster::block_on(faculties::storage::ensure_downstream(
                &mut pile, collection, &signer,
            ))
            .unwrap(),
        );
        pile.close().unwrap();
    }

    /// Model the independent maintenance worker, never an Orient call.
    fn maintain(&self) {
        let signer = faculties::storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut pile =
            faculties::storage::open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        pollster::block_on(async {
            for scope in [
                faculties::schemas::message::DEFAULT_SCOPE_ID,
                faculties::schemas::mail::DEFAULT_SCOPE_ID,
                faculties::schemas::teams::DEFAULT_SCOPE_ID,
                faculties::schemas::compass::DEFAULT_SCOPE_ID,
                faculties::schemas::relations::DEFAULT_SCOPE_ID,
                faculties::schemas::habit::DEFAULT_SCOPE_ID,
                faculties::schemas::memory::DEFAULT_SCOPE_ID,
                faculties::schemas::wiki::DEFAULT_SCOPE_ID,
                health::DEFAULT_SCOPE_ID,
            ] {
                let source = faculties::collection_names::open_configured(
                    &mut pile,
                    scope,
                    signer.verifying_key(),
                )
                .unwrap();
                let succinct = pile.attach(source, simple_to_succinct()).unwrap();
                let rank9 = pile.attach(source, raw_to_rank9(succinct)).unwrap();
                drop(pile.maintain_attached(succinct, &signer).await.unwrap());
                drop(pile.maintain_attached(rank9, &signer).await.unwrap());
                if scope == health::DEFAULT_SCOPE_ID {
                    let latest = pile
                        .attach(
                            source,
                            register_coordinates(
                                health::attrs::node.id(),
                                triblespace::core::metadata::created_at.id(),
                            ),
                        )
                        .unwrap();
                    drop(pile.maintain_attached(latest, &signer).await.unwrap());
                }
            }
            let status =
                faculties::goals::status_register_collection(&mut pile, signer.verifying_key())
                    .unwrap();
            drop(pile.maintain_attached(status, &signer).await.unwrap());
            let latest =
                faculties::knowledge::latest_collection(&mut pile, signer.verifying_key()).unwrap();
            drop(pile.maintain_attached(latest, &signer).await.unwrap());
        });
        pile.close().unwrap();
        self.maintain_receipts(&self.key);
    }

    /// Carry this signer's private receipts through the Succinct and Rank9
    /// chain Orient reads them from: a raw commit into the private receipt
    /// collection is the worker's to carry.
    fn maintain_receipts(&self, key: &Path) {
        let signer = faculties::storage::load_signer(&self.pile, Some(key)).unwrap();
        let mut pile =
            faculties::storage::open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        let source = pile
            .collection(
                faculties::schemas::orient::RECEIPT_COLLECTION_NAME,
                faculties::collection_names::private_policy(signer.verifying_key()),
            )
            .unwrap();
        faculties::storage::carry_facts(&mut pile, source, &signer);
        pile.close().unwrap();
    }

    fn records(&self) -> Vec<CollectionRecord> {
        let mut pile = faculties::storage::open_pile_strict(&self.pile).unwrap();
        let records = pile
            .snapshot()
            .unwrap()
            .records()
            .unwrap()
            .map(Result::unwrap)
            .collect();
        pile.close().unwrap();
        records
    }
    fn message(&self, text: &str, to: Id) -> Id {
        let mut fragment = Fragment::empty();
        let body = fragment.put(text.to_owned());
        let envelope = faculties::message::envelope_fragment(
            self.sender,
            to,
            body,
            faculties::clock::point_now().unwrap(),
            None,
            None,
        );
        let id = envelope.root().unwrap();
        fragment += envelope;
        self.publish(faculties::schemas::message::DEFAULT_SCOPE_ID, fragment);
        id
    }
    fn person(&self, person: Id) {
        let (fragment, _, _) = faculties::relations::person_fragment(
            person,
            faculties::relations::ProfileInput {
                label: format!("observer-{person:x}"),
                ..Default::default()
            },
        )
        .unwrap();
        self.publish(faculties::schemas::relations::DEFAULT_SCOPE_ID, fragment);
    }
    fn call(&self, tool: &str, args: Value) -> Vec<Part> {
        let mut parts = Vec::new();
        self.adapter()
            .call(
                tool,
                serde_json::to_vec(&args).unwrap().into(),
                &mut Out::new(&mut |part| {
                    parts.push(part);
                    Ok(())
                }),
            )
            .unwrap();
        parts
    }

    fn health_recorder(&self) -> Recorder {
        let signer = faculties::storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        Recorder::new(signer.verifying_key())
    }

    fn health(
        &self,
        recorder: &mut Recorder,
        at: hifitime::Epoch,
        state: State,
        alert: bool,
    ) -> Fragment {
        let facts = recorder
            .record(
                at,
                [Condition {
                    component: Component::Dht,
                    collection: None,
                    peer: None,
                    state,
                    alert,
                }],
            )
            .unwrap();
        self.publish(health::DEFAULT_SCOPE_ID, facts.clone());
        facts
    }

    fn presented(&self) -> std::collections::BTreeSet<Id> {
        self.presented_by(&self.key)
    }

    fn presented_by(&self, key: &Path) -> std::collections::BTreeSet<Id> {
        let signer = faculties::storage::load_signer(&self.pile, Some(key)).unwrap();
        let mut store = faculties::storage::open_pile_strict(&self.pile).unwrap();
        let collection = store
            .collection(
                faculties::schemas::orient::RECEIPT_COLLECTION_NAME,
                faculties::collection_names::private_policy(signer.verifying_key()),
            )
            .unwrap();
        let snapshot = store.snapshot().unwrap();
        let (facts, _) = faculties::storage::read_fact_collection(collection, &snapshot).unwrap();
        find!(event: Id, pattern!(&facts, [{
            _?receipt @ faculties::schemas::orient::presentation::event: ?event,
        }]))
        .collect()
    }
}
/// How long an in-process daemon test observes before its timeout closes it.
///
/// The daemon has no early exit, so this is also each such test's duration.
/// It is a load budget, not a latency claim: one ordinary refresh of the
/// fixture costs about 0.43 s in a debug build on sky run alone (2026-09-25),
/// a second arrival needs two, and a binary running its tests in parallel
/// slowed that past a 2 s window.
const DAEMON_WINDOW: Duration = Duration::from_secs(10);

fn text(parts: &[Part]) -> String {
    parts
        .iter()
        .map(|p| match p {
            Part::Text { text } => text.as_str(),
            _ => panic!("text expected, got {p:?}"),
        })
        .collect()
}

#[test]
fn daemon_keeps_observing_after_delivery_and_records_only_accepted_reports() {
    let f = Fixture::new();
    let first = f.message("daemon first delivery", f.persona);
    let mut second = None;
    let mut parts = Vec::new();
    f.orient()
        .daemon(
            &f.who(),
            &WaitOptions {
                timeout: Some(DAEMON_WINDOW),
                poll_interval: Duration::from_millis(10),
                form: NewsForm::Report,
                evaluate_habits: true,
                habit_root: None,
            },
            &mut Out::new(&mut |part| {
                let Part::Text { text } = &part else {
                    panic!("text expected, got {part:?}")
                };
                assert!(text.starts_with("News: "), "not a delivery: {text}");
                if second.is_none() {
                    assert!(text.contains("daemon first delivery"));
                    assert!(
                        !f.presented().contains(&first),
                        "receipt precedes acceptance"
                    );
                    // A real second Pile owner appends while the daemon remains
                    // inside the same operation. No external maintenance call.
                    second = Some(f.message("daemon subsequent arrival", f.persona));
                }
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(
        parts.len(),
        2,
        "neither receipt writes nor timeout are news: {parts:?}"
    );
    assert!(text(&parts[1..]).contains("daemon subsequent arrival"));
    let receipts = f.presented();
    assert!(receipts.contains(&first));
    assert!(receipts.contains(&second.unwrap()));
    let restarted = f.call("orient_poll", json!({"persona": f.who()}));
    assert!(
        restarted.is_empty(),
        "accepted reports must remain seen after close"
    );
}

#[test]
fn daemon_failed_delivery_is_not_seen_and_is_not_retried_in_process() {
    let f = Fixture::new();
    let event = f.message("daemon rejected report", f.persona);
    let mut calls = 0;
    let result = f.orient().daemon(
        &f.who(),
        &WaitOptions::default(),
        &mut Out::new(&mut |_| {
            calls += 1;
            anyhow::bail!("injected delivery failure")
        }),
    );
    assert!(format!("{:#}", result.unwrap_err()).contains("injected delivery failure"));
    assert_eq!(calls, 1);
    assert!(!f.presented().contains(&event));
    assert!(text(&f.call("orient_poll", json!({"persona": f.who()})))
        .contains("daemon rejected report"));
}

#[test]
fn daemon_retains_due_habit_baseline_across_other_news_and_own_receipts() {
    let f = Fixture::new();
    let (habit, _) = faculties::habits::habit_fragment(
        "daemon clock",
        "every 1h",
        "do the thing",
        None,
        &[],
        &[f.persona],
    )
    .unwrap();
    f.publish(faculties::schemas::habit::DEFAULT_SCOPE_ID, habit);
    // The worker carried the habit before the daemon arms; the daemon's
    // own upkeep then only has to carry what arrives while it runs.
    f.maintain();
    let mut parts = Vec::new();
    f.orient()
        .daemon(
            &f.who(),
            &WaitOptions {
                timeout: Some(DAEMON_WINDOW),
                poll_interval: Duration::from_millis(10),
                form: NewsForm::Report,
                evaluate_habits: true,
                habit_root: None,
            },
            &mut Out::new(&mut |part| {
                if parts.is_empty() {
                    assert!(text(std::slice::from_ref(&part)).contains("daemon clock"));
                    f.message("unrelated to unchanged due clock", f.persona);
                }
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    let report = text(&parts);
    assert_eq!(
        report.matches("News: habit became due: ").count(),
        1,
        "{report}"
    );
    assert!(report.contains("unrelated to unchanged due clock"));
    assert_eq!(
        parts.len(),
        2,
        "timeout must be silent and due state must not spin"
    );
}

#[test]
#[cfg(unix)]
fn daemon_cli_has_one_callback_channel_and_failure_does_not_acknowledge() {
    for success in [true, false] {
        let f = Fixture::new();
        let event = f.message("one callback, no stdout copy", f.persona);
        let report = f.directory.path().join("delivered");
        let code = if success { "0" } else { "7" };
        // The run-for clock starts before the store opens, so a short window
        // can expire on a loaded machine before any news is observed. Give
        // the daemon a long window and wait on the delivery itself: a failed
        // callback ends the daemon on its own, a successful one is stopped
        // with SIGTERM once its report exists.
        let child = f
            .process(None)
            .args([
                "daemon",
                "--poll-ms",
                "10",
                "--run-for",
                "60s",
                "--callback",
                "/bin/sh",
                "--callback-arg=-c",
                "--callback-arg",
                "cat >> \"$1\"; printf 'not another report'; exit \"$2\"",
                "--callback-arg",
                "delivery",
                "--callback-arg",
            ])
            .arg(&report)
            .args(["--callback-arg", code])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        if success {
            let started = std::time::Instant::now();
            while !report.exists() && started.elapsed() < Duration::from_secs(30) {
                std::thread::sleep(Duration::from_millis(10));
            }
            // The callback and receipt publication complete synchronously
            // before the observer yields to its signal boundary.
            assert_eq!(unsafe { libc::kill(child.id() as i32, libc::SIGTERM) }, 0);
        }
        let result = child.wait_with_output().unwrap();
        assert!(report.exists(), "daemon never delivered: {:?}", result);
        assert_eq!(result.status.success(), success, "{:?}", result);
        assert!(
            result.stdout.is_empty(),
            "callback output must not duplicate news"
        );
        let delivered = fs::read_to_string(report).unwrap();
        assert_eq!(delivered.matches("News: new message [").count(), 1);
        assert!(
            delivered.contains(&format!("] from observer-{:x}", f.sender)),
            "{delivered}"
        );
        assert_eq!(f.presented().contains(&event), success);
    }
}

#[test]
#[cfg(unix)]
fn daemon_sigterm_closes_normally_after_delivery() {
    let f = Fixture::new();
    let event = f.message("stop the persistent observer", f.persona);
    let report = f.directory.path().join("delivered");
    let child = f
        .process(None)
        .args([
            "daemon",
            "--poll-ms",
            "10",
            "--run-for",
            "10s",
            "--callback",
            "/bin/sh",
            "--callback-arg=-c",
            "--callback-arg",
            "cat > \"$1\"",
            "--callback-arg",
            "delivery",
            "--callback-arg",
        ])
        .arg(&report)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let started = std::time::Instant::now();
    while !report.exists() && started.elapsed() < Duration::from_secs(5) {
        std::thread::sleep(Duration::from_millis(10));
    }
    // The callback and receipt publication complete synchronously before the
    // observer yields to its signal boundary.
    let signalled = unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    let result = child.wait_with_output().unwrap();
    assert!(report.exists(), "daemon never delivered: {:?}", result);
    assert_eq!(signalled, 0);
    assert!(result.status.success(), "normal close: {:?}", result);
    assert!(result.stdout.is_empty());
    assert!(f.presented().contains(&event));
}

#[test]
fn refresh_probe_is_opt_in_stderr_only_and_preserves_peek() {
    let f = Fixture::new();
    f.message("diagnostic must not change the report", f.persona);
    f.maintain();
    let before = f.records();
    let plain = f.process(None).args(["poll", "--peek"]).output().unwrap();
    let disabled = f
        .process(Some("0"))
        .args(["poll", "--peek"])
        .output()
        .unwrap();
    let traced = f
        .process(Some("1"))
        .args(["poll", "--peek"])
        .output()
        .unwrap();
    for result in [&plain, &disabled, &traced] {
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(plain.stdout, traced.stdout);
    assert_eq!(plain.stdout, disabled.stdout);
    assert!(!String::from_utf8_lossy(&plain.stderr).contains("ORIENT_TRACE_REFRESH"));
    assert!(!String::from_utf8_lossy(&disabled.stderr).contains("ORIENT_TRACE_REFRESH"));
    let stderr = String::from_utf8(traced.stderr).unwrap();
    for stage in ["stage=attach", "stage=view", "stage=query"] {
        assert!(stderr.contains(stage), "{stderr}");
    }
    assert!(!stderr.contains("diagnostic must not change the report"));
    assert_eq!(f.records(), before);
}

#[test]
fn refresh_probe_skips_unrelated_blobs_and_collection_records() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;
    use triblespace::core::blob::encodings::UnknownBlob;

    let f = Fixture::new();
    f.maintain();
    let before = f.records();
    let mut child = f
        .process(Some("1"))
        // A first read slower than one poll interval is cut and read again,
        // which would count twice here; this test is about re-reads after it.
        .args(["wait", "--poll-ms", "500", "for", "2s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (ready, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut output = String::new();
        let mut signalled = false;
        for line in BufReader::new(stderr).lines() {
            let line = line.unwrap();
            if !signalled
                && line.contains("event=end")
                && line.contains("scope=ordinary outcome=ready")
            {
                let _ = ready.send(());
                signalled = true;
            }
            output.push_str(&line);
            output.push('\n');
        }
        output
    });
    if received.recv_timeout(Duration::from_secs(10)).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("wait did not become ready: {}", reader.join().unwrap());
    }
    // Neither append changes any collection this observation consulted.
    let mut pile = faculties::storage::open_pile_strict(&f.pile).unwrap();
    pile.put::<UnknownBlob, _>(Bytes::from(b"unrelated hydration probe".to_vec()))
        .unwrap();
    let signer = faculties::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let unrelated = pile
        .collection(
            "unrelated-refresh-probe",
            faculties::collection_names::private_policy(signer.verifying_key()),
        )
        .unwrap();
    let appended = pile
        .commit(unrelated, &signer, entity! { metadata::tag: f.persona })
        .unwrap();
    pile.close().unwrap();
    let result = child.wait_with_output().unwrap();
    let stderr = reader.join().unwrap();
    assert!(result.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&result.stdout).contains("No change detected"));
    for target in ["Message", "Swarm health"] {
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.contains("event=stage")
                    && line.contains(&format!("target={target:?}"))
                    && line.contains("stage=attach"))
                .count(),
            1,
            "an unrelated append must not repeat {target} attachment: {stderr}"
        );
    }
    let after = f.records();
    assert_eq!(after.len(), before.len() + 1);
    assert!(after.contains(&CollectionRecord::Commit(appended)));
    assert!(before.iter().all(|record| after.contains(record)));
}

#[test]
fn wait_refreshes_an_arriving_message_target_without_rebuilding_health() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    use std::sync::mpsc;

    let f = Fixture::new();
    f.maintain();
    let mut child = f
        .process(Some("1"))
        // See the poll note in refresh_probe_skips_unrelated_blobs_and_collection_records.
        .args(["wait", "--poll-ms", "500", "for", "10s"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let stderr = child.stderr.take().unwrap();
    let (ready, received) = mpsc::channel();
    let reader = std::thread::spawn(move || {
        let mut output = String::new();
        let mut signalled = false;
        for line in BufReader::new(stderr).lines() {
            let line = line.unwrap();
            if !signalled
                && line.contains("event=end")
                && line.contains("scope=ordinary outcome=ready")
            {
                let _ = ready.send(());
                signalled = true;
            }
            output.push_str(&line);
            output.push('\n');
        }
        output
    });
    if received.recv_timeout(Duration::from_secs(10)).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        panic!("wait did not become ready: {}", reader.join().unwrap());
    }
    let event = f.message("this target arrived after the wait observation", f.persona);
    // Only the raw source arrives: the active waiter owns its eager catch-up.
    let result = child.wait_with_output().unwrap();
    let stderr = reader.join().unwrap();
    assert!(result.status.success(), "{stderr}");
    assert!(String::from_utf8_lossy(&result.stdout)
        .contains("this target arrived after the wait observation"));
    for (target, count) in [("Message", 2), ("Swarm health", 1)] {
        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.contains("event=stage")
                    && line.contains(&format!("target={target:?}"))
                    && line.contains("stage=attach"))
                .count(),
            count,
            "only the changed target should be attached again: {stderr}"
        );
    }
    assert!(f.presented().contains(&event));
}

#[test]
fn reporting_frontends_read_stored_views_and_publish_nothing_for_their_inputs() {
    for frontend in ["poll", "show", "wake", "wait"] {
        let f = Fixture::new();
        // Registered targets, then writes as writers make them (commit and
        // ensure), then the node's maintainer. The frontend only reads.
        f.maintain();
        let body = "visible through the stored views";
        let title = "a goal carried by the reporting frontend";
        let event = f.message(body, f.persona);
        let (goal, _) = faculties::goals::goal_fragment(
            title,
            Vec::new(),
            None,
            faculties::clock::point_now().unwrap(),
        )
        .unwrap();
        f.publish(faculties::schemas::compass::DEFAULT_SCOPE_ID, goal);
        f.maintain();
        let before = f.records();
        let report = match frontend {
            "poll" => text(&f.call("orient_poll", json!({"persona": f.who()}))),
            "show" => text(&f.call("orient_show", json!({"persona": f.who()}))),
            "wake" => text(&f.call("orient_wake", json!({"chars": 0}))),
            "wait" => {
                let mut parts = Vec::new();
                f.orient()
                    .wait(
                        &f.who(),
                        &WaitOptions {
                            timeout: Some(Duration::from_secs(5)),
                            poll_interval: Duration::from_millis(2),
                            form: NewsForm::Report,
                            evaluate_habits: true,
                            habit_root: None,
                        },
                        &mut Out::new(&mut |part| {
                            parts.push(part);
                            Ok(())
                        }),
                    )
                    .unwrap();
                text(&parts)
            }
            _ => unreachable!(),
        };
        if frontend == "wake" {
            assert!(report.contains(title), "{frontend}: {report}");
        } else {
            assert!(report.contains(body), "{frontend}: {report}");
        }
        if frontend == "show" {
            assert!(report.contains(title), "{report}");
        }
        let after = f.records();
        let appended: Vec<_> = after
            .iter()
            .filter(|record| !before.contains(record))
            .collect();
        assert!(before.iter().all(|record| after.contains(record)));
        if matches!(frontend, "show" | "wait") {
            assert!(f.presented().contains(&event));
            // The receipt's writer ensured its projection; no upkeep call is
            // inserted, and a fresh reporting call does not repeat the event.
            assert!(f
                .call("orient_poll", json!({"persona": f.who()}))
                .is_empty());
        } else {
            assert!(
                f.presented().is_empty(),
                "{frontend} must remain non-consuming"
            );
            assert!(
                appended.is_empty(),
                "{frontend} reads stored views and publishes nothing: {appended:?}"
            );
        }
    }
}

#[test]
fn poll_defaults_to_peek_and_contact_routing_remains_exact() {
    let f = Fixture::new();
    let body = "@literal pending news";
    f.message(body, f.persona);
    f.maintain();
    let first = f.call("orient_poll", json!({"persona":f.who()}));
    assert!(text(&first).contains(body));
    assert_eq!(first, f.call("orient_poll", json!({"persona":f.who()})));
    let mut direct = Vec::new();
    f.orient()
        .poll(
            &f.who(),
            true,
            &mut Out::new(&mut |p| {
                direct.push(p);
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(first, direct);
    assert_eq!(first, f.cli(&["--persona", &f.who(), "poll", "--peek"]));
    assert_eq!(
        first,
        f.call("orient_poll", json!({"persona":f.who(),"peek":false}))
    );
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
    let other = *fucid();
    f.person(other);
    f.message("another observer", other);
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
    assert!(
        text(&f.call("orient_poll", json!({"persona":format!("{other:x}")})))
            .contains("another observer")
    );
}

#[test]
fn rejected_complete_report_is_retryable_and_does_not_present() {
    let f = Fixture::new();
    f.message("delivery must succeed", f.persona);
    f.maintain();
    let before = f.records();
    let expected = f.call("orient_poll", json!({"persona":f.who()}));
    let mut attempted = Vec::new();
    let error = f
        .orient()
        .poll(
            &f.who(),
            false,
            &mut Out::new(&mut |p| {
                attempted.push(p);
                anyhow::bail!("rejected delivery")
            }),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("rejected delivery"));
    assert_eq!(attempted, expected);
    assert_eq!(f.records(), before);
    assert!(f.presented().is_empty());
    assert_eq!(expected, f.call("orient_poll", json!({"persona":f.who()})));
    let mut accepted = Vec::new();
    f.orient()
        .poll(
            &f.who(),
            false,
            &mut Out::new(&mut |part| {
                assert_eq!(f.records(), before, "receipt COMMIT must follow acceptance");
                accepted.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(expected, accepted);
    let after = f.records();
    let appended: Vec<_> = after
        .iter()
        .filter(|record| !before.contains(record))
        .collect();
    // One receipt COMMIT, and the ATTACHes its writer's ensure published.
    assert_eq!(
        appended
            .iter()
            .filter(|record| matches!(record, CollectionRecord::Commit(_)))
            .count(),
        1
    );
    assert!(appended.iter().all(|record| matches!(
        record,
        CollectionRecord::Commit(_) | CollectionRecord::Attach(_)
    )));
    // No maintainer pass: the receipt counts at once.
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
}

/// Two recipients under one signer each hear a health episode once. Receipts
/// name their recipient, so the first reader's receipt does not silence the
/// second (on main it did: they were keyed by signer and event only). Each
/// reader's own receipt is still observed by eager upkeep without a daemon.
#[test]
fn recipients_under_one_signer_each_receive_projected_health_once() {
    let f = Fixture::new();
    let other = *fucid();
    f.person(other);
    let mut recorder = f.health_recorder();
    f.health(
        &mut recorder,
        faculties::clock::now().unwrap(),
        State::Stalled,
        true,
    );
    f.maintain();
    let alias = format!("{other:x}");
    for persona in [f.who(), alias.clone()] {
        assert!(text(&f.call("orient_poll", json!({"persona": persona})))
            .contains("DHT publication: stalled"));
    }
    assert!(
        text(&f.call("orient_poll", json!({"persona": f.who(), "peek": false})))
            .contains("DHT publication: stalled")
    );
    // The first reader's receipt is observed by its own eager upkeep.
    assert!(f
        .call("orient_poll", json!({"persona": f.who()}))
        .is_empty());
    // The second recipient has not been presented it yet.
    assert!(
        text(&f.call("orient_poll", json!({"persona": alias, "peek": false})))
            .contains("DHT publication: stalled")
    );
    assert!(f.call("orient_poll", json!({"persona": alias})).is_empty());
    assert!(f
        .call("orient_poll", json!({"persona": f.who()}))
        .is_empty());
}

#[test]
fn distinct_signers_keep_private_receipts_over_shared_domain_views() {
    use triblespace::core::collection::grant_collection_read;

    let f = Fixture::new();
    let event = f.message("one shared inbox, two zooids", f.persona);
    f.maintain();
    let other_key = f.directory.path().join("other-zooid.key");
    let other = faculties::storage::initialize_signer(&f.pile, Some(&other_key)).unwrap();
    let owner = faculties::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    assert_ne!(owner.verifying_key(), other.verifying_key());
    // Opened as the owner, whose ATTACHes this store believes.
    let mut pile = faculties::storage::open_pile_strict_as(&f.pile, owner.verifying_key()).unwrap();
    let mut overrides = Vec::new();
    let mut shared_sources = Vec::new();
    for scope in [
        faculties::schemas::message::DEFAULT_SCOPE_ID,
        faculties::schemas::relations::DEFAULT_SCOPE_ID,
    ] {
        let source =
            faculties::collection_names::open(&mut pile, scope, owner.verifying_key()).unwrap();
        shared_sources.push(source);
        // The source's READ is the only grant: the fact pair attached to it
        // names no policy, and every host builds its own attachments.
        grant_collection_read(&mut pile, source.handle(), &owner, other.verifying_key()).unwrap();
        overrides.push((
            faculties::collection_names::override_env_name(scope),
            hex::encode(source.handle().raw),
        ));
    }
    let first_receipts = pile
        .collection(
            faculties::schemas::orient::RECEIPT_COLLECTION_NAME,
            faculties::collection_names::private_policy(owner.verifying_key()),
        )
        .unwrap();
    let second_receipts = pile
        .collection(
            faculties::schemas::orient::RECEIPT_COLLECTION_NAME,
            faculties::collection_names::private_policy(other.verifying_key()),
        )
        .unwrap();
    assert_ne!(first_receipts, second_receipts);
    let snapshot = pile.snapshot().unwrap();
    for (collection, stranger) in [
        (first_receipts, other.verifying_key()),
        (second_receipts, owner.verifying_key()),
    ] {
        assert!(!collection.reader_is_admitted(&snapshot, stranger).unwrap());
        assert!(!collection.writer_is_admitted(&snapshot, stranger).unwrap());
    }

    // A readable old mixed-persona ledger is not the new zooid's receipt
    // source, even if deployment still supplies the legacy override.
    let legacy = faculties::collection_names::open(
        &mut pile,
        faculties::schemas::orient::DEFAULT_SCOPE_ID,
        owner.verifying_key(),
    )
    .unwrap();
    pile.commit(
        legacy,
        &owner,
        faculties::orient::presented_fragment(f.persona, [event]),
    )
    .unwrap();
    let succinct = pile.attach(legacy, simple_to_succinct()).unwrap();
    let rank9 = pile.attach(legacy, raw_to_rank9(succinct)).unwrap();
    pollster::block_on(async {
        drop(pile.maintain_attached(succinct, &owner).await.unwrap());
        drop(pile.maintain_attached(rank9, &owner).await.unwrap());
    });
    overrides.push((
        faculties::collection_names::override_env_name(
            faculties::schemas::orient::DEFAULT_SCOPE_ID,
        ),
        hex::encode(legacy.handle().raw),
    ));
    pile.close().unwrap();

    f.call("orient_poll", json!({"persona": f.who(), "peek": false}));
    f.maintain_receipts(&f.key);
    assert!(f
        .call("orient_poll", json!({"persona": f.who()}))
        .is_empty());
    // A store believes only its own host key's ATTACHes. The other zooid's
    // host builds its own attachments of the shared sources: its maintainer,
    // never its reads.
    {
        let mut pile =
            faculties::storage::open_pile_strict_as(&f.pile, other.verifying_key()).unwrap();
        for source in &shared_sources {
            let succinct = pile.attach(*source, simple_to_succinct()).unwrap();
            let rank9 = pile.attach(*source, raw_to_rank9(succinct)).unwrap();
            pollster::block_on(async {
                drop(pile.maintain_attached(succinct, &other).await.unwrap());
                drop(pile.maintain_attached(rank9, &other).await.unwrap());
            });
        }
        pile.close().unwrap();
    }
    let run_other = |consume: bool| {
        let mut command = f.process_with_key(&other_key, None);
        command.envs(overrides.iter().map(|(name, value)| (name, value)));
        command.arg("poll");
        if !consume {
            command.arg("--peek");
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        String::from_utf8(result.stdout).unwrap()
    };
    assert!(run_other(false).contains("one shared inbox, two zooids"));
    assert!(f.presented_by(&other_key).is_empty());
    assert!(run_other(true).contains("one shared inbox, two zooids"));
    assert_eq!(f.presented(), std::collections::BTreeSet::from([event]));
    assert_eq!(
        f.presented_by(&other_key),
        std::collections::BTreeSet::from([event])
    );
    f.maintain_receipts(&other_key);
    assert!(run_other(false).is_empty());
}

#[test]
fn missing_historical_receipt_payload_does_not_block_accepted_news() {
    use triblespace::core::collection::{records::empty_metadata_handle, CollectionCommit};
    use triblespace::core::repo::WantRead;

    let f = Fixture::new();
    let event = f.message("history is not a receipt barrier", f.persona);
    let signer = faculties::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut pile =
        faculties::storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let receipts = pile
        .collection(
            faculties::schemas::orient::RECEIPT_COLLECTION_NAME,
            faculties::collection_names::private_policy(signer.verifying_key()),
        )
        .unwrap();
    let earlier = *fucid();
    pile.commit(
        receipts,
        &signer,
        faculties::orient::receipt_fragment(
            f.persona,
            [earlier],
            faculties::clock::point_now().unwrap(),
        ),
    )
    .unwrap();
    pile.close().unwrap();
    f.maintain();

    let cold = faculties::orient::receipt_fragment(
        f.persona,
        [*fucid()],
        faculties::clock::point_now().unwrap(),
    );
    let cold = IntoBlob::<blobencodings::SimpleArchive>::to_blob(cold.facts().clone());
    let mut pile = faculties::storage::open_pile_strict(&f.pile).unwrap();
    pile.insert(CollectionRecord::Commit(CollectionCommit::sign(
        &signer,
        receipts.handle(),
        inlineencodings::Handle::<blobencodings::SimpleArchive>::to_hash(cold.get_handle()),
        empty_metadata_handle(),
    )))
    .unwrap();
    pile.close().unwrap();
    let before = f.records();
    let report = f.call("orient_poll", json!({"persona": f.who(), "peek": false}));
    assert!(text(&report).contains("history is not a receipt barrier"));
    assert_eq!(
        f.presented(),
        std::collections::BTreeSet::from([earlier, event])
    );
    let after = f.records();
    let appended: Vec<_> = after
        .iter()
        .filter(|record| !before.contains(record))
        .collect();
    // One receipt COMMIT, and the ATTACHes its writer's ensure could build
    // (the cold receipt's bytes are nowhere, so it stays unattached).
    let commits: Vec<_> = appended
        .iter()
        .filter(|record| matches!(record, CollectionRecord::Commit(_)))
        .collect();
    assert_eq!(commits.len(), 1);
    assert!(
        matches!(commits[0], CollectionRecord::Commit(commit) if commit.collection() == receipts.handle())
    );
    assert!(appended.iter().all(|record| matches!(
        record,
        CollectionRecord::Commit(_) | CollectionRecord::Attach(_)
    )));
    let mut pile = faculties::storage::open_pile_strict(&f.pile).unwrap();
    let snapshot = pile.snapshot().unwrap();
    assert!(!snapshot.contains_blob(cold.get_handle()).unwrap());
    assert!(snapshot.wants().unwrap().next().is_none());
    pile.close().unwrap();
}

#[test]
fn passive_show_never_executes_habit_conditions_and_opt_in_evaluates_once() {
    let f = Fixture::new();
    let marker = f.directory.path().join("habit-invocations");
    let (habit, _) = faculties::habits::habit_fragment(
        "probe",
        "when printf x >> habit-invocations",
        "probe due",
        None,
        &[],
        &[],
    )
    .unwrap();
    f.publish(faculties::schemas::habit::DEFAULT_SCOPE_ID, habit);
    f.maintain();
    let passive = f.call("orient_show", json!({}));
    assert!(text(&passive).contains("probe (not evaluated)"));
    assert!(!marker.exists());
    let mut direct = Vec::new();
    f.orient()
        .show(
            None,
            &ShowOptions {
                evaluate_habits: false,
                ..Default::default()
            },
            &mut Out::new(&mut |p| {
                direct.push(p);
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(direct, passive);
    assert!(!marker.exists());
    let active = f.call("orient_show", json!({"evaluate_habits":true}));
    assert!(text(&active).contains("probe due"));
    assert_eq!(fs::read(&marker).unwrap(), b"x");
    let cli = f.cli(&["show"]);
    assert_eq!(cli, active);
    assert_eq!(fs::read(&marker).unwrap(), b"xx");
    let wake = f.call("orient_wake", json!({"chars":0}));
    assert!(text(&wake).contains("Beliefs (cover):"));
    assert_eq!(fs::read(&marker).unwrap(), b"xx");
}

#[test]
fn show_only_loads_and_evaluates_global_or_matching_persona_habits() {
    let f = Fixture::new();
    for (label, targets) in [
        ("global-clock", vec![]),
        ("my-clock", vec![f.persona]),
        ("their-clock", vec![f.sender]),
    ] {
        let (habit, _) = faculties::habits::habit_fragment(
            label,
            format!("when printf x >> {label}"),
            format!("{label} due"),
            None,
            &[],
            &targets,
        )
        .unwrap();
        f.publish(faculties::schemas::habit::DEFAULT_SCOPE_ID, habit);
    }
    f.maintain();
    let passive = text(&f.call("orient_show", json!({"persona": f.who()})));
    assert!(passive.contains("global-clock (not evaluated)"));
    assert!(passive.contains("my-clock (not evaluated)"));
    assert!(!passive.contains("their-clock"));
    for label in ["global-clock", "my-clock", "their-clock"] {
        assert!(!f.directory.path().join(label).exists());
    }
    let global_only = text(&f.call("orient_show", json!({})));
    assert!(global_only.contains("global-clock"));
    assert!(!global_only.contains("my-clock"));
    assert!(!global_only.contains("their-clock"));
    let active = f.call(
        "orient_show",
        json!({"persona": f.who(), "evaluate_habits": true}),
    );
    f.maintain();
    let cli = f.cli(&["--persona", &f.who(), "show"]);
    assert_eq!(active, cli);
    assert!(text(&active).contains("my-clock due"));
    assert!(!text(&active).contains("their-clock"));
    assert_eq!(
        fs::read(f.directory.path().join("my-clock")).unwrap(),
        b"xx"
    );
    assert_eq!(
        fs::read(f.directory.path().join("global-clock")).unwrap(),
        b"xx"
    );
    assert!(!f.directory.path().join("their-clock").exists());
}

#[test]
fn show_limits_present_only_selected_events_and_baseline_discards_backlog_explicitly() {
    let f = Fixture::new();
    f.message("first item", f.persona);
    f.message("second item", f.persona);
    f.maintain();
    let report = f.call(
        "orient_show",
        json!({"persona":f.who(),"message_limit":1,"doing_limit":0,"todo_limit":0}),
    );
    let shown = text(&report);
    assert_eq!(
        usize::from(shown.contains("first item")) + usize::from(shown.contains("second item")),
        1
    );
    f.maintain();
    let pending = text(&f.call("orient_poll", json!({"persona":f.who()})));
    assert_eq!(
        usize::from(pending.contains("first item")) + usize::from(pending.contains("second item")),
        1
    );
    let receipt = f.orient().baseline(&f.who()).unwrap();
    assert_eq!(receipt.persona, f.persona);
    assert_eq!(
        receipt.events, 2,
        "baseline records the complete current attention set, including already presented entries"
    );
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
}

#[test]
fn a_one_shot_wait_reports_once_and_missing_persona_poll_remains_quiet() {
    let f = Fixture::new();
    assert!(f
        .call("orient_poll", json!({"persona":"not-yet-resident"}))
        .is_empty());
    f.message("ready before wait", f.persona);
    f.maintain();
    // One-shot means not continuous, not zero time: a zero deadline ends the
    // wait before its first view is read. The news returns it at once.
    let mut parts = Vec::new();
    f.orient()
        .wait(
            &f.who(),
            &WaitOptions {
                timeout: Some(Duration::from_secs(10)),
                poll_interval: Duration::from_millis(1),
                form: NewsForm::Report,
                evaluate_habits: true,
                habit_root: None,
            },
            &mut Out::new(&mut |p| {
                parts.push(p);
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(parts.len(), 1);
    assert!(text(&parts).contains("ready before wait"));
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
    let mut wake = Vec::new();
    f.orient()
        .wake(
            None,
            &WakeOptions {
                chars: 0,
                ..Default::default()
            },
            &mut Out::new(&mut |p| {
                wake.push(p);
                Ok(())
            }),
        )
        .unwrap();
    assert_eq!(wake, f.call("orient_wake", json!({"chars":0})));
}

#[test]
fn mcp_is_finite_and_rejects_host_config_waits_and_duplicate_fields() {
    let directory = tempfile::tempdir().unwrap();
    let adapter = mcp::Orient::new(directory.path().join("absent.pile"), None);
    assert_eq!(
        adapter
            .tools()
            .iter()
            .map(|tool| tool.name)
            .collect::<Vec<_>>(),
        [
            "orient_next",
            "orient_show",
            "orient_wake",
            "orient_poll",
            "orient_baseline"
        ]
    );
    Server::new(&[&adapter]).unwrap();
    assert!(!adapter.tools().iter().any(|t| t.name.contains("wait")));
    for (tool, args) in [
        ("orient_show", r#"{"pile":"/host/pile"}"#),
        (
            "orient_show",
            r#"{"evaluate_habits":false,"evaluate_habits":true}"#,
        ),
        ("orient_show", "[]"),
        // peek=true is valid; this case omits the required persona.
        ("orient_poll", r#"{"peek":true}"#),
        ("orient_poll", r#"{"persona":"p","poll_ms":10}"#),
        ("orient_wake", r#"{"key":"@/host/key"}"#),
        ("orient_baseline", r#"{"persona":"p","persona":"q"}"#),
    ] {
        let error = adapter
            .call(
                tool,
                Bytes::from(args),
                &mut Out::new(&mut |_| anyhow::bail!("unexpected output")),
            )
            .unwrap_err();
        assert!(
            error.downcast_ref::<InvalidArguments>().is_some(),
            "{tool}: {error:#}"
        );
    }
}

#[test]
fn local_health_episodes_are_peekable_and_cli_mcp_share_the_presentation_ledger() {
    let f = Fixture::new();
    let at = faculties::clock::now().unwrap();
    let mut recorder = f.health_recorder();
    let failure = f.health(&mut recorder, at + -30.0, State::Stalled, true);
    let issues: std::collections::BTreeSet<Id> = find!(event: Id, pattern!(failure.facts(), [{
        ?event @ triblespace::core::metadata::tag: &health::KIND_ALERT,
    }]))
    .collect();
    assert_eq!(issues.len(), 1);
    f.maintain();
    let cli = f.cli(&["--persona", &f.who(), "poll", "--peek"]);
    assert!(text(&cli).contains("DHT publication: stalled"));
    assert!(!text(&cli).contains("Swarm health (local observations)"));
    assert!(!text(&cli).contains("do not prove blob availability"));
    assert!(f.presented().is_empty());
    assert!(text(&f.call("orient_poll", json!({"persona":f.who()})))
        .contains("DHT publication: stalled"));
    assert!(f.presented().is_empty());
    f.call("orient_poll", json!({"persona":f.who(),"peek":false}));
    assert_eq!(f.presented(), issues);

    f.health(&mut recorder, at + -20.0, State::Stalled, true);
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
    // The recovery is an episode of its own: news once, peekable through the
    // CLI without being recorded, and recorded in the same ledger by the MCP
    // poll that accepts it.
    f.health(&mut recorder, at + -10.0, State::Current, false);
    f.maintain();
    let cli = f.cli(&["--persona", &f.who(), "poll", "--peek"]);
    assert!(
        text(&cli).contains("DHT publication: recovered; current"),
        "{}",
        text(&cli)
    );
    assert_eq!(f.presented(), issues);
    assert!(
        text(&f.call("orient_poll", json!({"persona":f.who(),"peek":false})))
            .contains("DHT publication: recovered; current")
    );
    let presented = f.presented();
    assert!(presented.is_superset(&issues));
    assert_eq!(presented.len(), issues.len() + 1);
    // A later report of the same recovered state is not news on either side.
    f.health(&mut recorder, at, State::Current, false);
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
    assert!(f.cli(&["--persona", &f.who(), "poll", "--peek"]).is_empty());
}

#[test]
fn health_is_visible_before_unavailable_message_bodies_and_wait_records_only_what_it_shows() {
    let f = Fixture::new();
    let mut recorder = f.health_recorder();
    let facts = f.health(
        &mut recorder,
        faculties::clock::now().unwrap() + -600.0,
        State::Current,
        false,
    );
    let report = facts.root().unwrap();
    // This attachment exists only in an uncommitted fixture fragment. Its
    // envelope is resident, so the ordinary attention path would need a fetch.
    let mut unattached = Fragment::empty();
    let body = unattached.put("test-only unavailable body".to_owned());
    let envelope = faculties::message::envelope_fragment(
        f.sender,
        f.persona,
        body,
        faculties::clock::point_now().unwrap(),
        None,
        None,
    );
    let message = envelope.root().unwrap();
    f.publish(faculties::schemas::message::DEFAULT_SCOPE_ID, envelope);
    f.maintain();
    let news = f.call("orient_poll", json!({"persona":f.who()}));
    assert!(text(&news).contains("report exceeds reader maximum age; current health unknown"));
    assert!(!text(&news).contains("unavailable body"));
    assert!(f.presented().is_empty());
    let mut parts = Vec::new();
    f.orient()
        .wait(
            &f.who(),
            &WaitOptions {
                timeout: Some(Duration::ZERO),
                poll_interval: Duration::from_millis(1),
                form: NewsForm::Report,
                evaluate_habits: true,
                habit_root: None,
            },
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert!(text(&parts).contains("report exceeds reader maximum age; current health unknown"));
    assert_eq!(f.presented(), std::collections::BTreeSet::from([report]));
    assert!(!f.presented().contains(&message));
}

#[test]
fn health_max_age_is_reader_owned_across_native_cli_mcp_and_baseline() {
    let f = Fixture::new();
    let mut recorder = f.health_recorder();
    let facts = f.health(
        &mut recorder,
        faculties::clock::now().unwrap() + -600.0,
        State::Current,
        false,
    );
    let report = facts.root().unwrap();

    f.maintain();
    assert!(f
        .cli(&[
            "--persona",
            &f.who(),
            "poll",
            "--peek",
            "--health-max-age",
            "3600",
        ])
        .is_empty());
    assert!(text(&f.cli(&[
        "--persona",
        &f.who(),
        "--health-max-age",
        "60",
        "poll",
        "--peek",
    ]))
    .contains("report exceeds reader maximum age"));
    assert!(f
        .call(
            "orient_poll",
            json!({
                "persona": f.who(), "health_max_age_secs": 3600,
            })
        )
        .is_empty());
    assert!(text(&f.call(
        "orient_poll",
        json!({
            "persona": f.who(), "health_max_age_secs": 60,
        })
    ))
    .contains("report exceeds reader maximum age"));
    assert!(
        text(&f.call("orient_show", json!({"health_max_age_secs": 60})))
            .contains("unknown (report too old)")
    );
    assert!(
        !text(&f.call("orient_show", json!({"health_max_age_secs": 3600})))
            .contains("report too old")
    );

    let mut parts = Vec::new();
    f.orient()
        .with_health_max_age(Duration::from_secs(3600))
        .poll(
            &f.who(),
            true,
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert!(parts.is_empty());
    assert!(f.presented().is_empty());
    f.call(
        "orient_baseline",
        json!({"persona": f.who(), "health_max_age_secs": 3600}),
    );
    assert!(!f.presented().contains(&report));
    f.call(
        "orient_baseline",
        json!({"persona": f.who(), "health_max_age_secs": 60}),
    );
    assert!(f.presented().contains(&report));
}

#[test]
fn wait_uses_the_same_reader_max_age_as_poll_and_show() {
    let f = Fixture::new();
    let mut recorder = f.health_recorder();
    let report = f
        .health(
            &mut recorder,
            faculties::clock::now().unwrap() + -600.0,
            State::Current,
            false,
        )
        .root()
        .unwrap();
    f.maintain();
    let options = WaitOptions {
        timeout: Some(Duration::ZERO),
        poll_interval: Duration::from_millis(1),
        form: NewsForm::Report,
        evaluate_habits: true,
        habit_root: None,
    };
    let mut parts = Vec::new();
    f.orient()
        .with_health_max_age(Duration::from_secs(3600))
        .wait(
            &f.who(),
            &options,
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert!(!text(&parts).contains("News:"));
    assert!(f.presented().is_empty());
    parts.clear();
    f.orient()
        .with_health_max_age(Duration::from_secs(60))
        .wait(
            &f.who(),
            &options,
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert!(text(&parts).contains("report exceeds reader maximum age"));
    assert_eq!(f.presented(), std::collections::BTreeSet::from([report]));
}

#[test]
fn quiet_health_does_not_wake_wait_and_show_acceptance_owns_its_alert_receipt() {
    let f = Fixture::new();
    assert!(text(&f.call("orient_show", json!({}))).contains("not observed / not configured"));
    let at = faculties::clock::now().unwrap();
    let mut recorder = f.health_recorder();
    f.health(&mut recorder, at + -10.0, State::Current, false);
    f.maintain();
    // "No change" is only known once the wait has read a view and run out:
    // a zero deadline ends it before the first read.
    let mut parts = Vec::new();
    f.orient()
        .wait(
            &f.who(),
            &WaitOptions {
                timeout: Some(Duration::from_secs(2)),
                poll_interval: Duration::from_millis(1),
                form: NewsForm::Report,
                evaluate_habits: true,
                habit_root: None,
            },
            &mut Out::new(&mut |part| {
                parts.push(part);
                Ok(())
            }),
        )
        .unwrap();
    assert!(text(&parts).contains("No change detected"));
    assert!(!text(&parts).contains("News:"));

    f.health(&mut recorder, at, State::Stalled, true);
    f.maintain();
    let error = f
        .orient()
        .show(
            Some(&f.who()),
            &ShowOptions {
                evaluate_habits: false,
                ..Default::default()
            },
            &mut Out::new(&mut |_| anyhow::bail!("health output rejected")),
        )
        .unwrap_err();
    assert!(format!("{error:#}").contains("health output rejected"));
    assert!(f.presented().is_empty());
    let show = f.call("orient_show", json!({"persona":f.who()}));
    assert!(text(&show).starts_with("\nSwarm health (local observations):"));
    assert!(text(&show).contains("DHT publication: stalled"));
    assert_eq!(f.presented().len(), 1);
    f.maintain();
    assert!(f.call("orient_poll", json!({"persona":f.who()})).is_empty());
}

// ── wake as command/result pairs ────────────────────────────────────────────

/// A fixed TAI instant on 2026-08-27, offset by `seconds`.
fn wake_at(seconds: i64) -> faculties::memory::IntervalValue {
    let epoch = hifitime::Epoch::from_gregorian_tai(2026, 8, 27, 0, 0, 0, 0)
        + hifitime::Duration::from_seconds(seconds as f64);
    (epoch, epoch).try_to_inline().unwrap()
}

impl Fixture {
    /// One deterministic self: memories (wide, point, closing arc), Knowledge
    /// beliefs (a sole head, a forked pair, an untagged entry) and goals.
    /// Every identity is intrinsic over fixed content and fixed times, so the
    /// rendered wake is the same bytes on every run.
    fn wake_self(&self) {
        use faculties::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
        use std::collections::BTreeSet;
        let chunk = |start: i64, end: i64, text: &str| {
            chunk_fragment(ChunkDraft {
                content: ChunkDraftContent::Text(text.to_owned()),
                start_at: wake_at(start),
                end_at: wake_at(end),
                tags: BTreeSet::new(),
                references: BTreeSet::new(),
                about_exec_result: None,
                about_archive_message: None,
                observed_at: BTreeSet::from([wake_at(end)]),
                aliases: BTreeSet::new(),
                corrects: None,
            })
            .unwrap()
            .0
        };
        let mut memories = chunk(
            0,
            7_200,
            "The coarse arc over the whole morning.\n\nIt has two paragraphs, because summaries do.\n",
        );
        memories += chunk(
            7_200,
            7_200,
            "A point memory: a journaled moment has no width.",
        );
        memories += chunk(7_200, 12_600, "The arc that closes the coverage.");
        memories += chunk(20_000, 20_100, "An outlier after a gap.");
        self.publish(faculties::schemas::memory::DEFAULT_SCOPE_ID, memories);

        let signer = faculties::storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        let (author_fragment, author) =
            faculties::knowledge::author_record(&signer.verifying_key());
        let (cover_fragment, cover, _) = faculties::knowledge::tag_record("cover").unwrap();
        let revision = |title: &str, content: &str, tagged: bool, after: &[Id], at: i64| {
            faculties::knowledge::revision_record(faculties::knowledge::RevisionDraft {
                title: title.to_owned(),
                content: content.to_owned(),
                tags: if tagged {
                    BTreeSet::from([cover])
                } else {
                    BTreeSet::new()
                },
                predecessors: after.iter().copied().collect(),
                author,
                authored_at: wake_at(at),
            })
            .unwrap()
        };
        let mut knowledge = author_fragment + cover_fragment;
        let (alpha, _) = revision(
            "Alpha belief",
            "= Alpha belief\n\nThe first standing belief, with a `literal` and $x$.\n",
            true,
            &[],
            100,
        );
        knowledge += alpha;
        let (root, root_id) = revision("Fork root", "= Fork root\n", false, &[], 200);
        knowledge += root;
        let (left, _) = revision(
            "Fork left",
            "= Fork\n\nThe left head.",
            true,
            &[root_id],
            300,
        );
        knowledge += left;
        let (right, _) = revision(
            "Fork right",
            "= Fork\n\nThe right head.",
            true,
            &[root_id],
            301,
        );
        knowledge += right;
        let (other, _) = revision("Not a belief", "= Not a belief\n", false, &[], 400);
        knowledge += other;
        self.publish(faculties::schemas::wiki::DEFAULT_SCOPE_ID, knowledge);

        let mut goals = Fragment::empty();
        let mut goal = |title: &str, tags: &[&str], at: i64, status: Option<&str>| {
            let (fragment, id) = faculties::goals::goal_fragment(
                title,
                tags.iter().map(|tag| (*tag).to_owned()).collect(),
                None,
                wake_at(at),
            )
            .unwrap();
            goals += fragment;
            if let Some(status) = status {
                goals +=
                    faculties::goals::status_fragment(id, status, None, wake_at(at + 1)).unwrap();
            }
        };
        goal("Doing the wake pairs", &["wake"], 1_000, Some("doing"));
        goal("Todo first", &[], 1_100, None);
        goal("Todo second", &["later"], 1_200, Some("todo"));
        goal("Already done", &[], 1_300, Some("done"));
        self.publish(faculties::schemas::compass::DEFAULT_SCOPE_ID, goals);
        self.maintain();
    }

    /// One faculty binary of this build, against this fixture's pile and key
    /// and none of the ambient routing overrides.
    fn faculty(&self, program: &str) -> std::process::Command {
        let mut command = std::process::Command::new(program);
        command.args([
            "--pile",
            self.pile.to_str().unwrap(),
            "--key",
            self.key.to_str().unwrap(),
        ]);
        for (name, _) in std::env::vars_os() {
            let name = name.to_string_lossy().into_owned();
            if name.starts_with(faculties::collection_names::COLLECTION_OVERRIDE_PREFIX)
                || name == "PERSONA"
                || name == "DRIVE_ENDPOINT"
            {
                command.env_remove(name);
            }
        }
        command
    }
}

/// The plain wake report on the deterministic fixture, captured from the
/// renderer as it was before wake selection was shared with `--pairs`. A
/// refactor of the selection must leave these bytes exactly as they are.
const PLAIN_WAKE_GOLDEN: &str = concat!(
    "\n",
    "2026-08-27T00:00:00..2026-08-27T02:00:00\n",
    "The coarse arc over the whole morning.\n",
    "\n",
    "It has two paragraphs, because summaries do.\n",
    "\n",
    "2026-08-27T02:00:00..2026-08-27T02:00:00\n",
    "A point memory: a journaled moment has no width.\n",
    "\n",
    "2026-08-27T02:00:00..2026-08-27T03:30:00\n",
    "The arc that closes the coverage.\n",
    "\n",
    "2026-08-27T05:33:20..2026-08-27T05:35:00\n",
    "An outlier after a gap.\n",
    "\n",
    "Beliefs (cover):\n",
    "- Alpha belief\n",
    "    = Alpha belief\n",
    "    \n",
    "    The first standing belief, with a `literal` and $x$.\n",
    "- Fork left\n",
    "    = Fork\n",
    "    \n",
    "    The left head.\n",
    "- Fork right\n",
    "    = Fork\n",
    "    \n",
    "    The right head.\n",
    "\n",
    "Goals:\n",
    "Doing (1 of 1):\n",
    "- [9abaeb01ceb998880a70f2c6c9488c4f] Doing the wake pairs #wake\n",
    "Todo (2 of 2):\n",
    "- [69933ebe77fb616624ea4d4c9580732b] Todo second #later\n",
    "- [23a1295caa279a9cf697d5e26032bd1c] Todo first\n",
    "Memory diagnostics (outside the charged cover text):\n",
    "memory context — 4 of 4 eligible memories recalled, ~360 of 800000 characters (0.0% full; oldest first; filled buckets)\n",
);

#[test]
fn plain_wake_report_is_byte_identical_to_the_captured_rendering() {
    let f = Fixture::new();
    f.wake_self();
    let parts = f.cli(&["wake"]);
    assert_eq!(text(&parts), PLAIN_WAKE_GOLDEN);
    let output = f
        .faculty(env!("CARGO_BIN_EXE_orient"))
        .arg("wake")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    assert_eq!(String::from_utf8(output.stdout).unwrap(), PLAIN_WAKE_GOLDEN);
}

/// `orient wake --pairs` stdout, parsed: exactly `command` and `output`.
fn wake_pairs(f: &Fixture, args: &[&str]) -> std::process::Output {
    f.faculty(env!("CARGO_BIN_EXE_orient"))
        .args(["wake", "--pairs"])
        .args(args)
        .output()
        .unwrap()
}

fn parse_pairs(stdout: &[u8]) -> Vec<(String, String)> {
    parse_pairs_with_ranges(stdout)
        .into_iter()
        .map(|(command, output, _)| (command, output))
        .collect()
}

/// Every line: exactly `command` and `output`, plus `range` on exactly the
/// memory recalls, and `"sealed": true` plus a non-increasing `"sealed_level"`
/// bucket integer on a leading run of them.
fn parse_pairs_with_ranges(stdout: &[u8]) -> Vec<(String, String, Option<String>)> {
    let mut sealing = true;
    let mut last_level: Option<u64> = None;
    std::str::from_utf8(stdout)
        .unwrap()
        .lines()
        .map(|line| {
            let Value::Object(object) = serde_json::from_str::<Value>(line).unwrap() else {
                panic!("one JSON object per line: {line}")
            };
            let recall = object["command"].as_str().unwrap().starts_with("memory ");
            let sealed = object.get("sealed").is_some();
            assert!(!sealed || (sealing && object["sealed"] == true), "{line}");
            if sealed {
                let level = object
                    .get("sealed_level")
                    .and_then(Value::as_u64)
                    .unwrap_or_else(|| panic!("sealed recall missing u64 sealed_level: {line}"));
                if let Some(prev) = last_level {
                    assert!(
                        level <= prev,
                        "sealed_level must be non-increasing ({level} > {prev}): {line}"
                    );
                }
                last_level = Some(level);
            }
            sealing = sealed;
            assert_eq!(
                object.keys().collect::<Vec<_>>(),
                match (recall, sealed) {
                    (true, true) => vec!["command", "output", "range", "sealed", "sealed_level"],
                    (true, false) => vec!["command", "output", "range"],
                    _ => vec!["command", "output"],
                },
                "{line}"
            );
            (
                object["command"].as_str().unwrap().to_owned(),
                object["output"].as_str().unwrap().to_owned(),
                object
                    .get("range")
                    .map(|range| range.as_str().unwrap().to_owned()),
            )
        })
        .collect()
}

/// `memory context` text as `(start, end, body)` blocks, the way a consumer
/// reads it: a range line, then everything up to the next range line.
fn context_blocks(text: &str) -> Vec<(String, String, String)> {
    let is_range = |line: &str| {
        line.len() == 40
            && &line[19..21] == ".."
            && line.bytes().filter(u8::is_ascii_digit).count() == 28
    };
    let mut blocks: Vec<(String, String, Vec<&str>)> = Vec::new();
    for line in text.lines() {
        if is_range(line) {
            blocks.push((line[..19].to_owned(), line[21..].to_owned(), Vec::new()));
        } else if let Some(block) = blocks.last_mut() {
            block.2.push(line);
        }
    }
    blocks
        .into_iter()
        .map(|(start, end, body)| {
            (
                start,
                end,
                body.join("\n").trim_end_matches('\n').to_owned(),
            )
        })
        .collect()
}

fn run_memory_in_process(f: &Fixture, args: &[&str]) -> anyhow::Result<String> {
    let mut argv = vec![
        "memory".to_owned(),
        "--pile".into(),
        f.pile.to_str().unwrap().into(),
        "--key".into(),
        f.key.to_str().unwrap().into(),
    ];
    argv.extend(args.iter().map(|arg| (*arg).to_owned()));
    let cli = faculties::memory::cli::Cli::try_parse_from(argv)?;
    let mut out = String::new();
    let code = faculties::memory::cli::execute(
        cli,
        &mut Out::new(&mut |part| {
            if let Part::Text { text } = part {
                out.push_str(&text);
            }
            Ok(())
        }),
    )?;
    anyhow::ensure!(code == 0, "memory exited {code}");
    Ok(out)
}

/// Run one emitted command exactly as a shell would split it: every word is
/// shell-inert, so splitting on spaces IS the shell's parse.
fn replay(f: &Fixture, command: &str) -> String {
    let mut words = command.split(' ');
    let program = words.next().unwrap();
    let args: Vec<&str> = words.collect();
    match program {
        "memory" => run_memory_in_process(f, &args).unwrap_or_else(|e| panic!("{command}: {e:#}")),
        "knowledge" => {
            let mut argv = vec![
                "knowledge".to_owned(),
                "--pile".into(),
                f.pile.to_str().unwrap().into(),
                "--key".into(),
                f.key.to_str().unwrap().into(),
            ];
            argv.extend(args.iter().map(|arg| (*arg).to_owned()));
            let mut out = String::new();
            faculties::knowledge::cli::execute_from(
                argv,
                &mut Out::new(&mut |part| {
                    if let Part::Text { text } = part {
                        out.push_str(&text);
                    }
                    Ok(())
                }),
            )
            .unwrap_or_else(|e| panic!("{command}: {e:#}"));
            out
        }
        "orient" => text(&f.cli(&args)),
        other => panic!("unexpected program {other}"),
    }
}

#[test]
fn wake_pairs_select_what_memory_context_selects_and_every_command_replays() {
    let f = Fixture::new();
    f.wake_self();
    // The overhead Drive declares for `memory <19>..<19>`. The tight budget
    // is chosen so that overhead changes what fits.
    for chars in ["800000", "300", "230"] {
        let args = ["--chars", chars, "--chunk-overhead", "47"];
        let pairs = wake_pairs(&f, &args);
        let context = run_memory_in_process(&f, &["context", "--chars", chars, "--chunk-overhead", "47"]);
        assert_eq!(
            pairs.status.success(),
            context.is_ok(),
            "{chars}: {pairs:?} / {context:?}"
        );
        let Ok(context_stdout) = context else {
            continue;
        };
        let ranged = parse_pairs_with_ranges(&pairs.stdout);
        let pairs = parse_pairs(&pairs.stdout);
        let memory: Vec<_> = pairs
            .iter()
            .take_while(|(command, _)| command.starts_with("memory "))
            .collect();
        let blocks = context_blocks(&context_stdout);
        assert!(!blocks.is_empty());
        assert_eq!(
            memory.len(),
            blocks.len(),
            "{chars}: one pair per cover entry"
        );
        for ((_, _, range), (start, end, _)) in ranged.iter().zip(&blocks) {
            assert_eq!(range.as_deref(), Some(format!("{start}..{end}").as_str()));
        }
        for ((command, output), (start, end, body)) in memory.iter().zip(&blocks) {
            if start == end {
                // A point has no range a lookup resolves to it alone: its id.
                assert_eq!(start, "2026-08-27T02:00:00");
                let id = command.strip_prefix("memory ").unwrap();
                assert!(id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()));
            } else {
                assert_eq!(command, &format!("memory {start}..{end}"));
            }
            assert_eq!(output, &format!("{body}\n"));
        }
        // The overhead is charged: without it the same budget selects
        // differently, so the equality above is not the trivial one.
        let unpriced_stdout = run_memory_in_process(&f, &["context", "--chars", chars]).unwrap();
        let unpriced = context_blocks(&unpriced_stdout);
        if chars != "800000" {
            assert!(
                blocks.len() < unpriced.len(),
                "{chars}: overhead must cost recalls"
            );
        }
        if chars == "800000" {
            assert!(memory
                .iter()
                .any(|(_, output)| output.starts_with("A point memory")));
        }

        // Then the beliefs, in wake order, then exactly one goals pair.
        let rest = &pairs[memory.len()..];
        let (goals, beliefs) = rest.split_last().unwrap();
        assert_eq!(goals.0, "orient goals --doing-limit 5 --todo-limit 5");
        assert!(goals.1.starts_with("Goals:\n"), "{}", goals.1);
        assert!(PLAIN_WAKE_GOLDEN.contains(&goals.1));
        // `knowledge show`: the title, the revision's identity lines, the content.
        let expected = [
            (
                false,
                "Alpha belief",
                "= Alpha belief\n\nThe first standing belief, with a `literal` and $x$.\n",
            ),
            (true, "Fork left", "= Fork\n\nThe left head."),
            (true, "Fork right", "= Fork\n\nThe right head."),
        ];
        assert_eq!(beliefs.len(), expected.len());
        for ((command, output), (forked, title, content)) in beliefs.iter().zip(expected) {
            let id = if forked {
                command.strip_prefix("knowledge show --exact ").unwrap()
            } else {
                command.strip_prefix("knowledge show ").unwrap()
            };
            assert_eq!(id.len(), 32, "{command}");
            assert!(
                output.starts_with(&format!("# {title}\nrevision: {id}\n")),
                "{output}"
            );
            assert!(output.contains("tags: [cover]\n"), "{output}");
            assert_eq!(output.contains("supersedes: "), forked, "{output}");
            assert!(output.ends_with(&format!("\n\n{content}")), "{output}");
        }

        // Every command, run, prints exactly its output.
        for (command, output) in &pairs {
            assert_eq!(&replay(&f, command), output, "{command}");
        }
    }
}

#[test]
fn wake_pairs_name_the_goal_limits_they_used_and_goals_defaults_match_wake() {
    let f = Fixture::new();
    f.wake_self();
    let output = wake_pairs(&f, &["--doing-limit", "0", "--todo-limit", "1"]);
    assert!(output.status.success(), "{output:?}");
    let pairs = parse_pairs(&output.stdout);
    let (command, goals) = pairs.last().unwrap();
    assert_eq!(command, "orient goals --doing-limit 0 --todo-limit 1");
    assert!(goals.contains("Doing (0 of 1):") && goals.contains("Todo (1 of 2):"));
    assert_eq!(&replay(&f, command), goals);
    // Bare `orient goals` uses wake's defaults.
    assert_eq!(
        replay(&f, "orient goals"),
        replay(&f, "orient goals --doing-limit 5 --todo-limit 5")
    );
    // The overhead belongs to the pairs' consumer; a report has none.
    let refused = f
        .faculty(env!("CARGO_BIN_EXE_orient"))
        .args(["wake", "--chunk-overhead", "47"])
        .output()
        .unwrap();
    assert!(!refused.status.success());
}

/// A sub-second instant `t` seconds into the fixture day.
fn wake_at_fraction(seconds: f64) -> faculties::memory::IntervalValue {
    let epoch = hifitime::Epoch::from_gregorian_tai(2026, 8, 27, 0, 0, 0, 0)
        + hifitime::Duration::from_seconds(seconds);
    (epoch, epoch).try_to_inline().unwrap()
}

#[test]
fn every_recall_and_belief_pair_resolves_to_exactly_what_it_shows() {
    use faculties::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
    use std::collections::BTreeSet;
    let f = Fixture::new();
    let chunk = |start: f64, end: f64, text: &str| {
        chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text(text.to_owned()),
            start_at: wake_at_fraction(start),
            end_at: wake_at_fraction(end),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([wake_at_fraction(end)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap()
        .0
    };
    // A point half a second past 01:00:00 and a memory spanning exactly that
    // second: the point's old widened recall `01:00:00..01:00:01` selects the
    // one-second memory (score 1 s against 0).
    let mut memories = chunk(3_600.5, 3_600.5, "The point inside a second.");
    memories += chunk(3_600.0, 3_601.0, "The memory of exactly one second.");
    // A range with sub-second ends prints as 02:00:00..02:00:05, which a
    // memory of exactly those five seconds matches better than it does.
    memories += chunk(7_200.3, 7_205.7, "The range with sub-second ends.");
    memories += chunk(7_200.0, 7_205.0, "The five whole seconds.");
    f.publish(faculties::schemas::memory::DEFAULT_SCOPE_ID, memories);

    // One revision id carrying two title/content projections.
    let signer = faculties::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let (author_fragment, author) = faculties::knowledge::author_record(&signer.verifying_key());
    let (cover_fragment, cover, _) = faculties::knowledge::tag_record("cover").unwrap();
    let (revision, revision_id) =
        faculties::knowledge::revision_record(faculties::knowledge::RevisionDraft {
            title: "Twice projected".to_owned(),
            content: "= Twice projected\n\nFirst text.".to_owned(),
            tags: BTreeSet::from([cover]),
            predecessors: BTreeSet::new(),
            author,
            authored_at: wake_at(100),
        })
        .unwrap();
    let mut knowledge = author_fragment + cover_fragment + revision;
    let title: faculties::schemas::wiki::TextHandle =
        knowledge.put("Twice projected, again".to_owned());
    let content: faculties::schemas::wiki::TextHandle =
        knowledge.put("= Twice projected\n\nSecond text.".to_owned());
    knowledge += entity! { ExclusiveId::force_ref(&revision_id) @
        faculties::schemas::wiki::attrs::title: title,
        faculties::schemas::wiki::attrs::content: content,
    };
    f.publish(faculties::schemas::wiki::DEFAULT_SCOPE_ID, knowledge);
    f.maintain();

    // The old spellings name the WRONG memory: what the previous pairs
    // claimed would print these bodies prints the competitors'.
    assert_eq!(
        replay(&f, "memory 2026-08-27T01:00:00..2026-08-27T01:00:01"),
        "The memory of exactly one second.\n"
    );
    assert_eq!(
        replay(&f, "memory 2026-08-27T02:00:00..2026-08-27T02:00:05"),
        "The five whole seconds.\n"
    );

    let output = wake_pairs(&f, &["--chars", "800000", "--chunk-overhead", "47"]);
    assert!(output.status.success(), "{output:?}");
    let pairs = parse_pairs(&output.stdout);
    let by_output = |text: &str| {
        pairs
            .iter()
            .find(|(_, output)| output == text)
            .unwrap_or_else(|| panic!("no pair shows {text:?}: {pairs:?}"))
            .0
            .clone()
    };
    let is_id_recall = |command: &str| {
        command
            .strip_prefix("memory ")
            .is_some_and(|id| id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    assert!(is_id_recall(&by_output("The point inside a second.\n")));
    // The id recall prints no time; the pair's range keeps where it sits.
    let ranged = parse_pairs_with_ranges(&output.stdout);
    let range_of = |text: &str| {
        ranged
            .iter()
            .find(|(_, output, _)| output == text)
            .and_then(|(_, _, range)| range.clone())
    };
    assert_eq!(
        range_of("The point inside a second.\n").as_deref(),
        Some("2026-08-27T01:00:00..2026-08-27T01:00:00")
    );
    assert_eq!(
        range_of("The range with sub-second ends.\n").as_deref(),
        Some("2026-08-27T02:00:00..2026-08-27T02:00:05")
    );
    assert!(is_id_recall(&by_output(
        "The range with sub-second ends.\n"
    )));
    assert_eq!(
        by_output("The memory of exactly one second.\n"),
        "memory 2026-08-27T01:00:00..2026-08-27T01:00:01"
    );
    assert_eq!(
        by_output("The five whole seconds.\n"),
        "memory 2026-08-27T02:00:00..2026-08-27T02:00:05"
    );

    // The doubly projected revision is ONE pair, showing both projections.
    let beliefs: Vec<_> = pairs
        .iter()
        .filter(|(command, _)| command.starts_with("knowledge "))
        .collect();
    assert_eq!(beliefs.len(), 1, "{beliefs:?}");
    assert_eq!(beliefs[0].0, format!("knowledge show {revision_id:x}"));
    assert!(beliefs[0].1.contains("First text.") && beliefs[0].1.contains("Second text."));
    // The plain report still lists each projection under its own title.
    let plain = text(&f.cli(&["wake"]));
    assert!(plain.contains("- Twice projected\n") && plain.contains("- Twice projected, again\n"));

    for (command, output) in &pairs {
        assert_eq!(&replay(&f, command), output, "{command}");
    }
}

/// `--about` chooses among recollections of exactly the same span by exact
/// BM25, in the pairs and in the plain report alike, and binds no model.
/// The cover's shape does not move: the same spans are recalled either way.
#[test]
fn wake_about_chooses_among_equal_span_recollections_by_bm25() {
    use faculties::memory::{chunk_fragment, ChunkDraft, ChunkDraftContent};
    use std::collections::BTreeSet;
    let f = Fixture::new();
    f.wake_self();
    let chunk = |text: &str| {
        chunk_fragment(ChunkDraft {
            content: ChunkDraftContent::Text(text.to_owned()),
            start_at: wake_at(30_000),
            end_at: wake_at(30_100),
            tags: BTreeSet::new(),
            references: BTreeSet::new(),
            about_exec_result: None,
            about_archive_message: None,
            observed_at: BTreeSet::from([wake_at(30_100)]),
            aliases: BTreeSet::new(),
            corrects: None,
        })
        .unwrap()
        .0
    };
    let orchard = "We picked apples in the orchard until the baskets were full.";
    let violin = "The violin rehearsal ran late and the concert hall was cold.";
    f.publish(
        faculties::schemas::memory::DEFAULT_SCOPE_ID,
        chunk(orchard) + chunk(violin),
    );
    f.maintain();

    let recalled = |args: &[&str]| -> (Vec<String>, String) {
        let output = wake_pairs(&f, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let pairs = parse_pairs_with_ranges(&output.stdout);
        let ranges = pairs
            .iter()
            .filter_map(|(_, _, range)| range.clone())
            .collect();
        let shown = pairs
            .iter()
            .map(|(_, output, _)| output.as_str())
            .collect::<String>();
        (ranges, shown)
    };
    let (plain_ranges, _) = recalled(&[]);
    for (about, chosen, other) in [
        ("violin concert", violin, orchard),
        ("apples orchard", orchard, violin),
    ] {
        let (ranges, shown) = recalled(&["--about", about]);
        assert_eq!(ranges, plain_ranges, "the tint moved the cover's shape");
        assert!(
            shown.contains(chosen),
            "--about {about:?} did not recall {chosen:?}"
        );
        assert!(
            !shown.contains(other),
            "--about {about:?} recalled both tellings"
        );

        let report = f
            .faculty(env!("CARGO_BIN_EXE_orient"))
            .args(["wake", "--about", about])
            .output()
            .unwrap();
        assert!(
            report.status.success(),
            "{}",
            String::from_utf8_lossy(&report.stderr)
        );
        let report = String::from_utf8(report.stdout).unwrap();
        assert!(
            report.contains(chosen) && !report.contains(other),
            "{report}"
        );
    }
}

/// A tinted wake keeps the standing cover and adds the topic's readings beside
/// it (JP, 3 Dec 2026: a task colours the cover, it doesn't remove its shared
/// context). The standing belief is one the cue would not pick; it stands
/// once, as `knowledge show <id>`, and the topical reading comes once, as
/// `knowledge show --exact <id>`. `--keep-standing-beliefs`, which deployed
/// Drive still passes, is accepted and changes nothing.
#[test]
fn a_tinted_wake_keeps_the_standing_beliefs_beside_its_readings() {
    use std::collections::BTreeSet;
    let f = Fixture::new();
    f.wake_self();
    let signer = faculties::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let (author_fragment, author) = faculties::knowledge::author_record(&signer.verifying_key());
    let (pruning, _) = faculties::knowledge::revision_record(faculties::knowledge::RevisionDraft {
        title: "Pruning".to_owned(),
        content: "= Pruning\n\nPrune an orchard after the leaves fall.\n".to_owned(),
        tags: BTreeSet::new(),
        predecessors: BTreeSet::new(),
        author,
        authored_at: wake_at(500),
    })
    .unwrap();
    f.publish(
        faculties::schemas::wiki::DEFAULT_SCOPE_ID,
        author_fragment + pruning,
    );
    f.maintain();
    let standing = "The first standing belief";
    let reading = "Prune an orchard";

    let tinted = wake_pairs(&f, &["--about", "prune orchard"]);
    assert!(
        tinted.status.success(),
        "{}",
        String::from_utf8_lossy(&tinted.stderr)
    );
    let pairs = parse_pairs(&tinted.stdout);
    let carrying = |body: &str| -> Vec<&str> {
        pairs
            .iter()
            .filter(|(_, output)| output.contains(body))
            .map(|(command, _)| command.as_str())
            .collect()
    };
    let standing_commands = carrying(standing);
    assert_eq!(standing_commands.len(), 1, "{pairs:?}");
    assert!(
        standing_commands[0].starts_with("knowledge show ")
            && !standing_commands[0].starts_with("knowledge show --exact "),
        "{pairs:?}"
    );
    let reading_commands = carrying(reading);
    assert_eq!(reading_commands.len(), 1, "{pairs:?}");
    assert!(
        reading_commands[0].starts_with("knowledge show --exact "),
        "{pairs:?}"
    );
    let kept = wake_pairs(&f, &["--about", "prune orchard", "--keep-standing-beliefs"]);
    assert!(kept.status.success());
    assert_eq!(kept.stdout, tinted.stdout);

    let report = f
        .faculty(env!("CARGO_BIN_EXE_orient"))
        .args(["wake", "--about", "prune orchard"])
        .output()
        .unwrap();
    assert!(
        report.status.success(),
        "{}",
        String::from_utf8_lossy(&report.stderr)
    );
    let report = String::from_utf8(report.stdout).unwrap();
    let (_, beliefs) = report.split_once("Beliefs (cover):").expect(&report);
    assert!(beliefs.contains(standing), "{report}");
    assert_eq!(report.matches(standing).count(), 1, "{report}");
    assert_eq!(report.matches(reading).count(), 1, "{report}");
}
