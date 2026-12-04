//! A claimed owner on scratch piles and scratch signers only: each report is
//! durably offered before its first byte, is presented only by its own
//! binding's confirmation, and an offer nobody confirmed holds the persona on
//! this host against every owner until an operator reconciles it.
use super::delivery::{
    run_claimed_owner, ClaimedReport, ClaimedTransport, OwnerCancel, OwnerExit, OwnerOptions,
    OwnerStop,
};
use super::ledger::{
    Binding, DeliveryLedger, DeliveryState, HeldDeliveries, Settlement, UnknownDelivery,
};
use super::owner_tests::{
    cli_daemon, deliveries, library_owner, recording_callback, Fixture, BODY,
};
use super::ReceiptRouteWithdrawn;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;
use tokio::sync::oneshot;
use triblespace::prelude::*;

/// Records every offer, checks the ledger held it before the send, and
/// hands each acceptance to the test.
struct Recording {
    ledger: std::path::PathBuf,
    offers: mpsc::Sender<(ClaimedReport, oneshot::Sender<()>)>,
    admitted: Arc<Mutex<usize>>,
    refuse: bool,
}

impl ClaimedTransport for Recording {
    fn admit(&mut self, _: &ClaimedReport) -> anyhow::Result<()> {
        *self.admitted.lock().unwrap() += 1;
        if self.refuse {
            anyhow::bail!("frame too large");
        }
        Ok(())
    }
    fn send(&mut self, report: ClaimedReport) -> anyhow::Result<oneshot::Receiver<()>> {
        let file = self.ledger.join(format!("{:x}.json", report.delivery));
        assert!(file.exists(), "the offer is durable before its first byte");
        let (accept, accepted) = oneshot::channel();
        self.offers.send((report, accept)).unwrap();
        Ok(accepted)
    }
}

fn binding(persona: Id) -> Binding {
    Binding {
        id: *ufoid(),
        workspace: *ufoid(),
        persona,
        run: Some(*ufoid()),
        conversation: "scratch-conversation".to_owned(),
    }
}

struct Owner {
    thread: std::thread::JoinHandle<anyhow::Result<OwnerExit>>,
    offers: mpsc::Receiver<(ClaimedReport, oneshot::Sender<()>)>,
    cancel: OwnerCancel,
    admitted: Arc<Mutex<usize>>,
}

fn start(f: &Fixture, binding: &Binding, refuse: bool) -> Owner {
    let (offers, received) = mpsc::channel();
    let cancel = OwnerCancel::new();
    let admitted = Arc::new(Mutex::new(0));
    let (pile, key, owners, binding, stop, count) = (
        f.pile.clone(),
        f.key.clone(),
        f.path("owners"),
        binding.clone(),
        cancel.clone(),
        admitted.clone(),
    );
    let thread = std::thread::spawn(move || {
        let orient = super::Orient::new(pile.clone(), Some(key));
        let ledger = DeliveryLedger::open(&owners, &pile, binding.persona)?;
        let mut transport = Recording {
            ledger: ledger.dir().to_owned(),
            offers,
            admitted: count,
            refuse,
        };
        run_claimed_owner(
            &orient,
            &binding,
            &ledger,
            &mut transport,
            &OwnerOptions {
                poll_interval: Duration::from_millis(10),
                run_for: Some(Duration::from_secs(30)),
                evaluate_habits: false,
            },
            &owners,
            OwnerStop::Cancel(stop),
        )
    });
    Owner {
        thread,
        offers: received,
        cancel,
        admitted,
    }
}

fn ledger(f: &Fixture, persona: Id) -> DeliveryLedger {
    DeliveryLedger::open(&f.path("owners"), &f.pile, persona).unwrap()
}

fn settle(f: &Fixture, binding: &Binding, delivery: Id) -> anyhow::Result<Settlement> {
    let orient = f.orient();
    ledger(f, binding.persona).settle(binding, delivery, |claim| orient.present(claim))
}

#[test]
fn a_claimed_owner_offers_exact_events_and_presents_only_on_confirmation() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_eq!(offer.events, vec![f.event], "exactly the selected event");
    assert!(offer.report.contains(BODY), "{}", offer.report);
    let entry = ledger(&f, f.ada).get(offer.delivery).unwrap().unwrap();
    assert_eq!(entry.state, DeliveryState::Offered);
    assert_eq!(
        (entry.claim.observer, &entry.claim.events),
        (f.ada, &vec![f.event])
    );
    assert_eq!(entry.report, offer.report, "the exact complete report");
    assert!(
        f.receipts().is_empty(),
        "nothing is Presented before the confirmation"
    );

    assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
    accept.send(()).unwrap();
    assert_eq!(
        settle(&f, &a, offer.delivery).unwrap(),
        Settlement::AlreadySettled
    );
    assert_eq!(
        f.receipts(),
        vec![Some(f.ada)],
        "presented once, to ada only"
    );
    // The owner selects again and, nothing being news, offers nothing more.
    assert!(owner
        .offers
        .recv_timeout(Duration::from_millis(500))
        .is_err());
    owner.cancel.cancel();
    assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    // Bea's news was never ada's to take.
    assert!(f.poll(f.bea, true).contains(BODY));
}

#[test]
fn an_abandoned_offer_is_held_against_every_owner_until_its_binding_settles() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    // The stream broke after the frame left: its acceptance never comes.
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err(), "the owner run ends");
    assert!(f.receipts().is_empty());
    assert_eq!(ledger(&f, f.ada).unresolved().unwrap().len(), 1);

    // A successor binding of the same persona, a window without a run:
    // refused, and it may not see or confirm the predecessor's delivery.
    let successor = Binding {
        id: *ufoid(),
        run: None,
        ..a.clone()
    };
    let held = start(&f, &successor, false)
        .thread
        .join()
        .unwrap()
        .unwrap_err();
    assert!(held.is::<HeldDeliveries>(), "{held:#}");
    let foreign = settle(&f, &successor, offer.delivery).unwrap_err();
    assert!(foreign.is::<UnknownDelivery>(), "{foreign:#}");
    // The legacy owners on this host are held too, the library and the CLI.
    let record = recording_callback(f.dir.path());
    let legacy = library_owner(
        &f,
        f.ada,
        &record,
        Some(Duration::from_millis(300)),
        false,
        OwnerStop::Signals,
    )
    .unwrap_err();
    assert!(legacy.is::<HeldDeliveries>(), "{legacy:#}");
    let cli = cli_daemon(&f, f.ada, "300ms", &[]).unwrap_err();
    assert!(cli.is::<HeldDeliveries>(), "{cli:#}");
    assert!(deliveries(f.dir.path()).is_empty(), "nothing re-offered");
    // Another persona is not held by ada's ledger.
    library_owner(
        &f,
        f.bea,
        &record,
        Some(Duration::from_millis(1500)),
        false,
        OwnerStop::Signals,
    )
    .unwrap();
    // Bea gets the crew message, and the colony's existing swarm health
    // presents her the end of ada's news path: an abandoned offer is not a
    // quiet colony.
    let bea = deliveries(f.dir.path());
    assert_eq!(
        bea.iter().filter(|report| report.contains(BODY)).count(),
        1,
        "{bea:#?}"
    );
    assert!(
        bea.iter()
            .any(|report| report.contains("news path of scratch-ada exited")),
        "{bea:#?}"
    );
    assert_eq!(bea.len(), 2, "{bea:#?}");

    // The original binding confirms after a restart (its write had flushed).
    assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
    let mut both = vec![Some(f.ada), Some(f.bea)];
    both.sort();
    assert_eq!(f.receipts(), both, "ada presented exactly once");
    // Nothing is held now, and nothing for ada is news.
    let owner = start(&f, &successor, false);
    assert!(owner
        .offers
        .recv_timeout(Duration::from_millis(800))
        .is_err());
    owner.cancel.cancel();
    assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
}

#[test]
fn an_operator_release_returns_the_events_and_ends_the_old_delivery() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (first, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    ledger(&f, f.ada).release(&a, first.delivery).unwrap();
    let error = settle(&f, &a, first.delivery).unwrap_err();
    assert!(error.is::<super::ledger::ReleasedDelivery>(), "{error:#}");

    let owner = start(&f, &a, false);
    let (second, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_ne!(second.delivery, first.delivery, "a new delivery");
    assert_eq!(second.events, first.events, "the same events again");
    settle(&f, &a, second.delivery).unwrap();
    accept.send(()).unwrap();
    owner.cancel.cancel();
    owner.thread.join().unwrap().unwrap();
    assert_eq!(f.receipts(), vec![Some(f.ada)]);
}

#[test]
fn a_refused_admission_claims_nothing_and_a_passive_owner_is_required() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, true);
    assert!(owner.thread.join().unwrap().is_err());
    assert_eq!(*owner.admitted.lock().unwrap(), 1);
    assert!(
        ledger(&f, f.ada).entries().unwrap().is_empty(),
        "nothing offered"
    );
    assert!(f.poll(f.ada, true).contains(BODY), "still pending");

    let orient = f.orient();
    let ledger = ledger(&f, f.ada);
    let (offers, _) = mpsc::channel();
    let error = run_claimed_owner(
        &orient,
        &a,
        &ledger,
        &mut Recording {
            ledger: ledger.dir().to_owned(),
            offers,
            admitted: Arc::default(),
            refuse: false,
        },
        &OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: None,
            evaluate_habits: true,
        },
        &f.path("owners"),
        OwnerStop::Signals,
    )
    .unwrap_err();
    assert!(format!("{error:#}").contains("passive"), "{error:#}");
}

#[test]
fn settlement_records_only_into_the_route_its_claim_was_prepared_for() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    // The same delivery, as if the workspace's receipt route had been
    // replaced while it was in flight: re-written with another route.
    let ledger = ledger(&f, f.ada);
    let mut moved = ledger.get(offer.delivery).unwrap().unwrap();
    moved.claim.collection = triblespace::core::collection::records::CollectionHandle::new([7; 32]);
    std::fs::remove_file(ledger.dir().join(format!("{:x}.json", offer.delivery))).unwrap();
    ledger.offer(&moved).unwrap();
    let error = settle(&f, &a, offer.delivery).unwrap_err();
    assert!(error.is::<ReceiptRouteWithdrawn>(), "{error:#}");
    assert_eq!(ledger.unresolved().unwrap().len(), 1, "it stays held");
    assert!(f.receipts().is_empty(), "nothing recorded");
}

/// Runs the `orient` CLI exactly as its binary's `main` does, in a child
/// process of this test binary, when the parent names its argv.
#[test]
fn cli_child() {
    let Ok(argv) = std::env::var("FACULTIES_TEST_CLI_ARGV") else {
        return;
    };
    use clap::Parser;
    let argv: Vec<String> = serde_json::from_str(&argv).unwrap();
    let result = super::cli::Cli::try_parse_from(argv)
        .map_err(anyhow::Error::from)
        .and_then(|cli| crate::cli::with_output("orient", |out| super::cli::execute(cli, out)));
    match result {
        Ok(()) => std::process::exit(0),
        Err(error) => {
            eprintln!("Error: {error:#}");
            std::process::exit(super::delivery::exit_code(&error) as i32)
        }
    }
}

/// One `orient` CLI run in a child process, with `env` set on that child
/// only. Bounded: a guard that failed to refuse a wait would block here.
fn run_cli(argv: &[String], env: &[(&str, std::path::PathBuf)]) -> std::process::Output {
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "orient::claimed_tests::cli_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "FACULTIES_TEST_CLI_ARGV",
            serde_json::to_string(argv).unwrap(),
        )
        .env_remove("TRIBLESPACE_ORIENT_OWNER_DIR")
        .env_remove("PILE")
        .env_remove("PERSONA")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = command.spawn().unwrap();
    let deadline = std::time::Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if std::time::Instant::now() > deadline {
            child.kill().unwrap();
            panic!("orient {argv:?} did not end: a held persona was not refused");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    child.wait_with_output().unwrap()
}

/// The consuming CLI paths a watcher runs refuse loudly while a delivery is
/// held: a non-zero exit and an error naming the held delivery, never a
/// quiet stop. Peeking stays allowed; another persona is unaffected.
#[test]
fn the_consuming_cli_paths_refuse_loudly_while_a_delivery_is_held() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    let held = format!("{:x}", offer.delivery);
    let base = |persona: Id| -> Vec<String> {
        vec![
            "orient".into(),
            "--pile".into(),
            f.pile.display().to_string(),
            "--key".into(),
            f.key.display().to_string(),
            "--persona".into(),
            format!("{persona:x}"),
        ]
    };
    let owners = vec![("TRIBLESPACE_ORIENT_OWNER_DIR", f.path("owners"))];
    // The default directory, $XDG_STATE_HOME/orient, set on the child only.
    let state = f.path("xdg-state");
    std::fs::create_dir_all(&state).unwrap();
    std::os::unix::fs::symlink(f.path("owners"), state.join("orient")).unwrap();
    let xdg = vec![("XDG_STATE_HOME", state)];
    for (args, env) in [
        (vec!["wait", "for", "5s"], &owners),
        (vec!["wait", "for", "5s"], &xdg),
        (vec!["wait", "--stream", "for", "5s"], &owners),
        (vec!["poll"], &owners),
        (vec!["poll"], &xdg),
    ] {
        let mut argv = base(f.ada);
        argv.extend(args.iter().map(|arg| arg.to_string()));
        let output = run_cli(&argv, env);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(
            stderr.contains("Error: ") && stderr.contains(&held),
            "{args:?}: {stderr}"
        );
        assert!(
            !String::from_utf8_lossy(&output.stdout).contains(BODY),
            "{args:?}"
        );
    }
    // A peek consumes nothing, so it is not held.
    let mut peek = base(f.ada);
    peek.extend(["poll".to_owned(), "--peek".to_owned()]);
    let output = run_cli(&peek, &owners);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains(BODY));
    // Bea is not held by ada's ledger.
    // Her first poll may be the swarm-health notice that ada's news path
    // ended (health comes before ordinary news); her message follows.
    let mut bea = base(f.bea);
    bea.push("poll".to_owned());
    let mut seen = String::new();
    for _ in 0..3 {
        let output = run_cli(&bea, &owners);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        seen.push_str(&String::from_utf8_lossy(&output.stdout));
        if seen.contains(BODY) {
            break;
        }
    }
    assert!(seen.contains(BODY), "{seen}");
    assert_eq!(f.receipts(), vec![Some(f.bea)], "ada still unpresented");
}

fn cli_argv(f: &Fixture, persona: Id, args: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = vec![
        "orient".into(),
        "--pile".into(),
        f.pile.display().to_string(),
        "--key".into(),
        f.key.display().to_string(),
        "--persona".into(),
        format!("{persona:x}"),
    ];
    argv.extend(args.iter().map(|arg| arg.to_string()));
    argv
}

/// The legacy watcher runs `orient wait --stream`: a continuous consumer is
/// an owner. Running first, it holds the persona's owner lock for the whole
/// stream, so a claimed owner started beside it is refused with OwnerBusy
/// before it offers anything.
#[test]
fn a_stream_watcher_first_refuses_a_claimed_owner() {
    use std::io::BufRead;
    let f = Fixture::new();
    let argv = cli_argv(&f, f.ada, &["wait", "--stream", "for", "6s"]);
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args([
            "--exact",
            "orient::claimed_tests::cli_child",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(
            "FACULTIES_TEST_CLI_ARGV",
            serde_json::to_string(&argv).unwrap(),
        )
        .env("TRIBLESPACE_ORIENT_OWNER_DIR", f.path("owners"))
        .env_remove("PILE")
        .env_remove("PERSONA")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut watcher = command.spawn().unwrap();
    let (lines, streamed) = mpsc::channel();
    let stdout = watcher.stdout.take().unwrap();
    std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            if lines.send(line.unwrap()).is_err() {
                break;
            }
        }
    });
    // Its first streamed line proves it observes, so it holds the lock.
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        let line = streamed
            .recv_timeout(remaining)
            .expect("the watcher streamed ada's message");
        if line.contains(BODY) {
            break;
        }
    }
    let owner = start(&f, &binding(f.ada), false);
    let error = owner.thread.join().unwrap().unwrap_err();
    assert!(
        error.is::<super::delivery::OwnerBusy>(),
        "the stream holds the owner lock: {error:#}"
    );
    assert_eq!(*owner.admitted.lock().unwrap(), 0, "nothing was admitted");
    assert!(owner.offers.try_recv().is_err(), "nothing was offered");
    let output = watcher.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// The other way round: while a claimed owner runs, `orient wait --stream`
/// for the same persona and pile is refused with OwnerBusy before it streams
/// anything; once that owner has ended and its offer settled, the stream
/// runs.
#[test]
fn a_claimed_owner_first_refuses_a_stream_watcher() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    let owners = vec![("TRIBLESPACE_ORIENT_OWNER_DIR", f.path("owners"))];
    let stream = cli_argv(&f, f.ada, &["wait", "--stream", "for", "5s"]);
    let output = run_cli(&stream, &owners);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("another Orient owner already delivers"),
        "OwnerBusy, not a later refusal: {stderr}"
    );
    assert!(!String::from_utf8_lossy(&output.stdout).contains(BODY));

    assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
    accept.send(()).unwrap();
    owner.cancel.cancel();
    owner.thread.join().unwrap().unwrap();
    let after = cli_argv(&f, f.ada, &["wait", "--stream", "for", "1s"]);
    let output = run_cli(&after, &owners);
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A window's binding has no run. Its offer is its own: the same
/// conversation with a run can neither confirm nor release it, and its own
/// confirmation presents it.
#[test]
fn a_runless_binding_confirms_only_its_own_delivery() {
    let f = Fixture::new();
    let window = Binding {
        run: None,
        ..binding(f.ada)
    };
    let spawned = Binding {
        run: Some(*ufoid()),
        ..window.clone()
    };
    let owner = start(&f, &window, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    let entry = ledger(&f, f.ada).get(offer.delivery).unwrap().unwrap();
    assert_eq!(entry.binding.run, None, "stored without a run");
    let foreign = settle(&f, &spawned, offer.delivery).unwrap_err();
    assert!(foreign.is::<UnknownDelivery>(), "{foreign:#}");
    assert!(f.receipts().is_empty(), "nothing presented by a stranger");
    assert_eq!(
        settle(&f, &window, offer.delivery).unwrap(),
        Settlement::Settled
    );
    accept.send(()).unwrap();
    owner.cancel.cancel();
    assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    assert_eq!(f.receipts(), vec![Some(f.ada)]);
}
