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
    start_with(f, binding, refuse, false)
}

/// With `evaluate_habits`, the owner trusts the fixture's own Habit
/// collection as its habit root.
fn start_with(f: &Fixture, binding: &Binding, refuse: bool, evaluate_habits: bool) -> Owner {
    let root = evaluate_habits.then(|| habit_root(f));
    start_rooted(f, binding, refuse, evaluate_habits, root)
}

/// The handle of the scratch pile's Habit collection: the root a host
/// would trust for it.
fn habit_root(f: &Fixture) -> triblespace::core::collection::records::CollectionHandle {
    use crate::{collection_names, schemas, storage};
    let signer = storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let habits = collection_names::open_configured(
        &mut store,
        schemas::habit::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )
    .unwrap();
    store.close().unwrap();
    habits.handle()
}

fn start_rooted(
    f: &Fixture,
    binding: &Binding,
    refuse: bool,
    evaluate_habits: bool,
    habit_root: Option<triblespace::core::collection::records::CollectionHandle>,
) -> Owner {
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
                evaluate_habits,
                habit_root,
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
    // The node's maintainer carries the swarm-health latest register (a
    // registered maintenance target there); here the fixture stands in for it.
    super::owner_tests::maintain_health_latest(&f);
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
fn a_refused_admission_claims_nothing() {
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

/// An `every 2s` intention addressed to ada, completed just now, so it falls
/// due on the owner's clock about two seconds after arm. Returns its id.
fn commit_cooling_habit(f: &Fixture, persona: Id) -> Id {
    use crate::{collection_names, schemas, storage};
    let signer = storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let habits = collection_names::open_configured(
        &mut store,
        schemas::habit::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )
    .unwrap();
    let (mut fragment, habit) = crate::habits::habit_fragment(
        "scratch-stretch",
        "every 2s",
        "stand up and stretch",
        None,
        &[],
        &[persona],
    )
    .unwrap();
    let (done, _) =
        crate::habits::completion_fragment(habit, crate::clock::point_now().unwrap()).unwrap();
    fragment += done;
    store.commit(habits, &signer, fragment).unwrap();
    super::owner_tests::ensured(&mut store, habits, &signer);
    store.close().unwrap();
    habit
}

/// Every habit receipt in the private collection naming this intention.
fn habit_receipts(f: &Fixture, habit: Id) -> usize {
    use crate::{collection_names, schemas, storage};
    let signer = storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let collection = store
        .collection(
            schemas::orient::RECEIPT_COLLECTION_NAME,
            collection_names::private_policy(signer.verifying_key()),
        )
        .unwrap();
    let snapshot = store.snapshot().unwrap();
    let (facts, _) = storage::read_fact_collection(collection, &snapshot).unwrap();
    let count = triblespace::macros::find!(
        receipt: Id,
        triblespace::macros::pattern!(&facts, [{ ?receipt @ crate::schemas::orient::presentation::habit: &habit }])
    )
    .count();
    drop(facts);
    drop(snapshot);
    store.close().unwrap();
    count
}

/// A bound conversation with a due intention and no other news gets exactly
/// one delivery carrying it, on the owner's own clock, presented only by its
/// confirmation, and not a second time while the same occurrence stays due.
#[test]
fn a_due_habit_reaches_a_claimed_owner_once_through_its_confirmation() {
    let f = Fixture::new();
    // The group message is already presented: the habit is the only news.
    f.commit_receipts(super::owner_tests::main_receipt(f.event));
    let habit = commit_cooling_habit(&f, f.ada);
    let a = binding(f.ada);
    let owner = start_with(&f, &a, false, true);
    let (offer, accept) = owner
        .offers
        .recv_timeout(Duration::from_secs(20))
        .expect("the due habit is delivered within its cadence");
    assert!(
        offer.report.contains("stand up and stretch"),
        "{}",
        offer.report
    );
    assert!(
        offer.events.is_empty(),
        "a habit occurrence has no event id"
    );
    let entry = ledger(&f, f.ada).get(offer.delivery).unwrap().unwrap();
    assert_eq!(entry.state, DeliveryState::Offered);
    // The durable offer names the occurrence it will receipt.
    let file = ledger(&f, f.ada)
        .dir()
        .join(format!("{:x}.json", offer.delivery));
    let stored: serde_json::Value = serde_json::from_slice(&std::fs::read(file).unwrap()).unwrap();
    let named = stored["habits"]
        .as_array()
        .expect("the offer names its habits");
    assert_eq!(named.len(), 1, "{stored}");
    assert_eq!(
        named[0]["habit"].as_str(),
        Some(format!("{habit:x}").as_str())
    );
    assert_eq!(
        habit_receipts(&f, habit),
        0,
        "nothing Presented before confirmation"
    );

    assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
    accept.send(()).unwrap();
    assert_eq!(
        habit_receipts(&f, habit),
        1,
        "presented by the confirmation"
    );
    // The same occurrence stays due (nobody marked it done) but is not news
    // again: past a full cadence and the 60 s sweep's share, nothing more.
    assert!(owner.offers.recv_timeout(Duration::from_secs(5)).is_err());
    owner.cancel.cancel();
    assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    assert!(f.receipts().len() == 1, "the message receipt is untouched");
}

/// The (habit, due_at) occurrences a stored offer will receipt.
fn offered_habits(f: &Fixture, delivery: Id) -> Vec<(Id, i64)> {
    ledger(f, f.ada)
        .get(delivery)
        .unwrap()
        .unwrap()
        .claim
        .habits
}

/// Two occurrences of one intention are two deliveries and two receipts: the
/// second falls due after the first was confirmed and the habit done again,
/// and it is offered and settled as its own (habit, due_at) pair.
#[test]
fn two_occurrences_of_one_habit_settle_as_two() {
    let f = Fixture::new();
    f.commit_receipts(super::owner_tests::main_receipt(f.event));
    let habit = commit_cooling_habit(&f, f.ada);
    let a = binding(f.ada);
    let owner = start_with(&f, &a, false, true);
    let (first, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    let first_due = offered_habits(&f, first.delivery);
    assert_eq!(first_due.len(), 1);
    assert_eq!(first_due[0].0, habit);
    assert_eq!(settle(&f, &a, first.delivery).unwrap(), Settlement::Settled);
    accept.send(()).unwrap();
    assert_eq!(habit_receipts(&f, habit), 1);

    // Done again: the next occurrence is due two seconds later.
    {
        use crate::{collection_names, schemas, storage};
        let signer = storage::load_signer(&f.pile, Some(&f.key)).unwrap();
        let mut store = storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
        let habits = collection_names::open_configured(
            &mut store,
            schemas::habit::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let (done, _) =
            crate::habits::completion_fragment(habit, crate::clock::point_now().unwrap()).unwrap();
        store.commit(habits, &signer, done).unwrap();
        super::owner_tests::ensured(&mut store, habits, &signer);
        store.close().unwrap();
    }
    let (second, accept) = owner
        .offers
        .recv_timeout(Duration::from_secs(70))
        .expect("the next occurrence is delivered");
    let second_due = offered_habits(&f, second.delivery);
    assert_eq!(second_due.len(), 1);
    assert_eq!(second_due[0].0, habit);
    assert!(
        second_due[0].1 > first_due[0].1,
        "a later occurrence: {first_due:?} then {second_due:?}"
    );
    assert_eq!(habit_receipts(&f, habit), 1, "not before its confirmation");
    assert_eq!(
        settle(&f, &a, second.delivery).unwrap(),
        Settlement::Settled
    );
    accept.send(()).unwrap();
    assert_eq!(
        habit_receipts(&f, habit),
        2,
        "two occurrences, two receipts"
    );
    owner.cancel.cancel();
    assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
}

/// The owner ends with a habit offer unconfirmed. Restarted, it is held by
/// that offer and records nothing; the confirmation then settles the
/// occurrence exactly once, a retried confirmation finds it settled, and the
/// next owner does not offer that occurrence again.
#[test]
fn a_habit_confirmation_and_its_retry_after_a_restart_settle_once() {
    let f = Fixture::new();
    f.commit_receipts(super::owner_tests::main_receipt(f.event));
    let habit = commit_cooling_habit(&f, f.ada);
    let a = binding(f.ada);
    let owner = start_with(&f, &a, false, true);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err(), "the stream ended");

    let restarted = start_with(&f, &a, false, true);
    let held = restarted.thread.join().unwrap().unwrap_err();
    assert!(held.is::<HeldDeliveries>(), "{held:#}");
    assert_eq!(habit_receipts(&f, habit), 0, "nothing before confirmation");

    assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
    assert_eq!(habit_receipts(&f, habit), 1);
    assert_eq!(
        settle(&f, &a, offer.delivery).unwrap(),
        Settlement::AlreadySettled
    );
    assert_eq!(habit_receipts(&f, habit), 1, "the retry records nothing");

    let next = start_with(&f, &a, false, true);
    assert!(
        next.offers.recv_timeout(Duration::from_secs(5)).is_err(),
        "the settled occurrence is not offered again"
    );
    next.cancel.cancel();
    assert_eq!(next.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    assert_eq!(habit_receipts(&f, habit), 1);
}

/// Nothing is recorded before the confirmation: an offer released instead
/// leaves the occurrence unpresented, and the next owner offers the same
/// (habit, due_at) pair again.
#[test]
fn a_released_habit_offer_records_nothing_and_is_offered_again() {
    let f = Fixture::new();
    f.commit_receipts(super::owner_tests::main_receipt(f.event));
    let habit = commit_cooling_habit(&f, f.ada);
    let a = binding(f.ada);
    let owner = start_with(&f, &a, false, true);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    let due = offered_habits(&f, offer.delivery);
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    ledger(&f, f.ada).release(&a, offer.delivery).unwrap();
    assert_eq!(habit_receipts(&f, habit), 0, "a release records nothing");

    let again = start_with(&f, &a, false, true);
    let (retry, accept) = again.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    assert_ne!(retry.delivery, offer.delivery, "a new delivery");
    assert_eq!(
        offered_habits(&f, retry.delivery),
        due,
        "the same occurrence"
    );
    assert_eq!(settle(&f, &a, retry.delivery).unwrap(), Settlement::Settled);
    accept.send(()).unwrap();
    assert_eq!(habit_receipts(&f, habit), 1);
    again.cancel.cancel();
    assert_eq!(again.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
}

/// `orient wait --stream` exactly as main d378cfc4 runs it (cli.rs there):
/// the held-ledger check, then the continuous observation, and no owner
/// lock. Each streamed report is sent to the returned receiver.
fn old_lockless_stream(
    f: &Fixture,
    run_for: Duration,
) -> (
    std::thread::JoinHandle<anyhow::Result<()>>,
    mpsc::Receiver<String>,
) {
    let (lines, streamed) = mpsc::channel();
    let (pile, key, owners, persona) = (
        f.pile.clone(),
        f.key.clone(),
        f.path("owners"),
        format!("{:x}", f.ada),
    );
    let thread = std::thread::spawn(move || {
        let orient = super::Orient::new(pile, Some(key));
        super::delivery::refuse_if_held_in(&orient, &persona, &owners)?;
        let mut emit = |part| {
            if let crate::out::Part::Text { text } = part {
                let _ = lines.send(text);
            }
            Ok(())
        };
        orient.daemon(
            &persona,
            &super::WaitOptions {
                timeout: Some(run_for),
                poll_interval: Duration::from_millis(10),
                form: super::NewsForm::Stream,
                evaluate_habits: true,
                habit_root: None,
            },
            &mut crate::out::Out::new(&mut emit),
        )
    });
    (thread, streamed)
}

/// Handoff from the old watcher to the updated one. The old `wait --stream`
/// takes no lock, so nothing can see it: an updated stream (and so any
/// lock-taking owner) started while it runs is admitted beside it. The only safe order is
/// procedural: stop the old one, then start the new. Started that way, the
/// updated stream holds the lock and a claimed owner gets OwnerBusy.
#[test]
fn an_old_lockless_stream_is_invisible_so_the_handoff_stops_it_first() {
    let f = Fixture::new();
    let owners = vec![("TRIBLESPACE_ORIENT_OWNER_DIR", f.path("owners"))];
    let (old, streamed) = old_lockless_stream(&f, Duration::from_secs(6));
    let line = streamed
        .recv_timeout(Duration::from_secs(30))
        .expect("the old stream delivers");
    assert!(line.contains(BODY), "{line}");

    // Beside the old one: admitted, because there is no lock to see.
    let updated = run_cli(
        &cli_argv(&f, f.ada, &["wait", "--stream", "for", "1s"]),
        &owners,
    );
    assert_eq!(
        updated.status.code(),
        Some(0),
        "the updated stream cannot exclude the old one: {}",
        String::from_utf8_lossy(&updated.stderr)
    );
    old.join().unwrap().unwrap();

    // The safe order: the old one has stopped; the updated one starts.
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
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let watcher = command.spawn().unwrap();
    // It holds the lock once its pid is written into the lock file.
    let lock = super::delivery::OwnerLock::path(&f.path("owners"), &f.pile, f.ada).unwrap();
    let pid = watcher.id().to_string();
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    while std::fs::read_to_string(&lock).unwrap_or_default().trim() != pid {
        assert!(
            std::time::Instant::now() < deadline,
            "the updated stream took the lock"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
    let owner = start(&f, &binding(f.ada), false);
    let error = owner.thread.join().unwrap().unwrap_err();
    assert!(error.is::<super::delivery::OwnerBusy>(), "{error:#}");
    let output = watcher.wait_with_output().unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// A delivery offered and left unresolved by the old binaries stays held
/// for the updated ones. The file is written exactly as main d378cfc4 writes
/// it (run as hex, no later keys). The updated claimed owner and stream
/// refuse on it, its binding settles it exactly once through its recorded
/// route, and delivery then resumes.
#[test]
fn an_offer_left_by_the_old_binaries_is_held_and_settles_once() {
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    let entry = ledger(&f, f.ada).get(offer.delivery).unwrap().unwrap();
    let old = serde_json::json!({
        "delivery": format!("{:x}", entry.delivery),
        "state": "offered",
        "binding": {
            "id": format!("{:x}", a.id),
            "workspace": format!("{:x}", a.workspace),
            "persona": format!("{:x}", a.persona),
            "run": format!("{:x}", a.run.unwrap()),
            "conversation": a.conversation,
        },
        "observer": format!("{:x}", entry.claim.observer),
        "collection": ::hex::encode(entry.claim.collection.raw),
        "events": entry.claim.events.iter().map(|e| format!("{e:x}")).collect::<Vec<_>>(),
        "report": entry.report,
        "claimed_at": entry.claimed_at,
    });
    std::fs::write(
        ledger(&f, f.ada)
            .dir()
            .join(format!("{:x}.json", offer.delivery)),
        serde_json::to_vec(&old).unwrap(),
    )
    .unwrap();

    assert!(
        !ledger(&f, f.ada)
            .get(offer.delivery)
            .unwrap()
            .unwrap()
            .claim
            .messages_only
    );
    let restarted = start(&f, &a, false);
    let held = restarted.thread.join().unwrap().unwrap_err();
    assert!(held.is::<HeldDeliveries>(), "{held:#}");
    let owners = vec![("TRIBLESPACE_ORIENT_OWNER_DIR", f.path("owners"))];
    let held_id = format!("{:x}", offer.delivery);
    for args in [&["wait", "--stream", "for", "5s"][..], &["poll"][..]] {
        let output = run_cli(&cli_argv(&f, f.ada, args), &owners);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(&held_id), "{args:?}: {stderr}");
    }
    assert!(f.receipts().is_empty(), "nothing presented while held");

    assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
    assert_eq!(f.receipts(), vec![Some(f.ada)]);
    assert_eq!(
        settle(&f, &a, offer.delivery).unwrap(),
        Settlement::AlreadySettled
    );
    assert_eq!(f.receipts(), vec![Some(f.ada)], "settled once");
    let output = run_cli(
        &cli_argv(&f, f.ada, &["wait", "--stream", "for", "1s"]),
        &owners,
    );
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// One pile under two spellings is one owner domain: the watcher's symlink
/// and the app's real path name the same lock file and the same ledger,
/// because both hash the canonical path (`std::fs::canonicalize`, the
/// realpath; not device and inode). An owner on the real path refuses a
/// stream on the link, its held offer refuses the link too, and the link's
/// ledger settles it.
#[test]
fn a_symlinked_pile_and_its_real_path_share_one_lock_and_one_ledger() {
    let f = Fixture::new();
    let owners = f.path("owners");
    let link = f.path("linked.pile");
    std::os::unix::fs::symlink(&f.pile, &link).unwrap();
    assert_eq!(
        super::delivery::OwnerLock::path(&owners, &link, f.ada).unwrap(),
        super::delivery::OwnerLock::path(&owners, &f.pile, f.ada).unwrap()
    );
    assert_eq!(
        DeliveryLedger::path(&owners, &link, f.ada).unwrap(),
        DeliveryLedger::path(&owners, &f.pile, f.ada).unwrap()
    );
    let mut on_link = cli_argv(&f, f.ada, &["wait", "--stream", "for", "5s"]);
    on_link[2] = link.display().to_string();
    let env = vec![("TRIBLESPACE_ORIENT_OWNER_DIR", owners.clone())];

    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    let output = run_cli(&on_link, &env);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains("another Orient owner already delivers"),
        "{stderr}"
    );

    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    let output = run_cli(&on_link, &env);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(
        stderr.contains(&format!("{:x}", offer.delivery)),
        "held through the link: {stderr}"
    );

    let orient = f.orient();
    let through_link = DeliveryLedger::open(&owners, &link, f.ada).unwrap();
    assert_eq!(
        through_link
            .settle(&a, offer.delivery, |claim| orient.present(claim))
            .unwrap(),
        Settlement::Settled
    );
    assert_eq!(f.receipts(), vec![Some(f.ada)]);
}

/// A host's habit opt-in names the one Habit collection it trusts. With
/// that root a due habit is delivered (the tests above); a due habit in any
/// other collection never becomes news through the owner, and without a
/// root the owner is passive and delivers no habit at all. Evaluating
/// without a root is refused before anything is observed.
#[test]
fn a_claimed_owner_evaluates_habits_only_from_its_trusted_root() {
    let f = Fixture::new();
    f.commit_receipts(super::owner_tests::main_receipt(f.event));
    let _habit = commit_cooling_habit(&f, f.ada);
    let a = binding(f.ada);
    let elsewhere = triblespace::core::collection::records::CollectionHandle::new([0x76; 32]);
    assert_ne!(elsewhere, habit_root(&f));
    for (evaluate, root, case) in [
        (true, Some(elsewhere), "another root"),
        (false, None, "passive"),
    ] {
        let owner = start_rooted(&f, &a, false, evaluate, root);
        assert!(
            owner.offers.recv_timeout(Duration::from_secs(5)).is_err(),
            "{case}: the due habit is never news"
        );
        owner.cancel.cancel();
        assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    }
    let unrooted = start_rooted(&f, &a, false, true, None);
    let error = unrooted.thread.join().unwrap().unwrap_err();
    assert!(
        format!("{error:#}").contains("trusted habit root"),
        "{error:#}"
    );
    assert!(f.receipts().len() == 1, "nothing presented");

    // The same pile, its own root trusted: the habit is delivered.
    let owner = start_with(&f, &a, false, true);
    let (offer, accept) = owner
        .offers
        .recv_timeout(Duration::from_secs(20))
        .expect("delivered from the trusted root");
    assert!(
        offer.report.contains("stand up and stretch"),
        "{}",
        offer.report
    );
    drop(accept);
    let _ = owner.thread.join();
}

fn start_on_storage(
    f: &Fixture,
    storage: crate::storage::Storage,
    binding: &Binding,
    options: OwnerOptions,
) -> Owner {
    let (offers, received) = mpsc::channel();
    let cancel = OwnerCancel::new();
    let admitted = Arc::new(Mutex::new(0));
    let (pile, owners, binding, stop, count) = (
        f.pile.clone(),
        f.path("owners"),
        binding.clone(),
        cancel.clone(),
        admitted.clone(),
    );
    let thread = std::thread::spawn(move || {
        let orient = super::Orient::with_storage(storage);
        let ledger = DeliveryLedger::open(&owners, &pile, binding.persona)?;
        let mut transport = Recording {
            ledger: ledger.dir().to_owned(),
            offers,
            admitted: count,
            refuse: false,
        };
        run_claimed_owner(
            &orient,
            &binding,
            &ledger,
            &mut transport,
            &options,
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

fn settle_on_storage(
    f: &Fixture,
    storage: &crate::storage::Storage,
    binding: &Binding,
    delivery: Id,
) -> anyhow::Result<Settlement> {
    let orient = super::Orient::with_storage(storage.clone());
    ledger(f, binding.persona).settle(binding, delivery, |claim| orient.present(claim))
}

#[test]
fn two_claimed_owners_on_shared_storage_progress_and_confirm_independently() {
    let f = Fixture::new();
    let shared = crate::storage::Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
    let habits = habit_root(&f);
    let a = binding(f.ada);
    let b = binding(f.bea);

    let owner_a = start_on_storage(
        &f,
        shared.clone(),
        &a,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    let (offer_a, accept_a) = owner_a
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("ada's owner offers initial message");

    // Hold ada's offer unaccepted while starting bea on the SAME shared Storage.
    let owner_b = start_on_storage(
        &f,
        shared.clone(),
        &b,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: true,
            habit_root: Some(habits),
        },
    );
    let (offer_b, accept_b) = owner_b
        .offers
        .recv_timeout(Duration::from_secs(5))
        .expect("bea's owner progresses while ada holds an unaccepted offer");

    // Confirm bea's delivery via present() on the SAME shared Storage while
    // both daemons are alive and ada's offer is still held.
    let (done_tx, done_rx) = mpsc::channel();
    {
        let pile = f.pile.clone();
        let owners = f.path("owners");
        let storage_b = shared.clone();
        let binding_b = b.clone();
        let delivery_b = offer_b.delivery;
        std::thread::spawn(move || {
            let orient = super::Orient::with_storage(storage_b);
            let led = DeliveryLedger::open(&owners, &pile, binding_b.persona).unwrap();
            let res = led.settle(&binding_b, delivery_b, |claim| orient.present(claim));
            let _ = done_tx.send(res);
        });
    }
    let settled_b = done_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("concurrent present() on shared Storage must not block")
        .unwrap();
    assert_eq!(settled_b, Settlement::Settled);
    accept_b.send(()).unwrap();

    // Continuous habit delivery still fires on bea while ada's offer stays held.
    let habit_b = commit_cooling_habit(&f, f.bea);
    let (offer_b2, accept_b2) = owner_b
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("bea receives due habit while ada still holds her offer");
    assert!(
        offer_b2.report.contains("stand up and stretch"),
        "{}",
        offer_b2.report
    );
    assert_eq!(
        settle_on_storage(&f, &shared, &b, offer_b2.delivery).unwrap(),
        Settlement::Settled
    );
    accept_b2.send(()).unwrap();

    // Now settle ada's held offer on the same shared Storage.
    assert_eq!(
        settle_on_storage(&f, &shared, &a, offer_a.delivery).unwrap(),
        Settlement::Settled
    );
    accept_a.send(()).unwrap();

    owner_a.cancel.cancel();
    owner_b.cancel.cancel();
    assert_eq!(owner_a.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    assert_eq!(owner_b.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    shared.close().unwrap();

    let mut receipts = f.receipts();
    receipts.sort();
    let mut expected = vec![Some(f.ada), Some(f.bea)];
    expected.sort();
    assert_eq!(receipts, expected);
    assert_eq!(habit_receipts(&f, habit_b), 1);
}

#[test]
fn daemon_cancel_stops_while_shared_storage_is_held() {
    let f = Fixture::new();
    let shared = crate::storage::Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
    let (locked_tx, locked_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let holder = {
        let shared = shared.clone();
        std::thread::spawn(move || {
            shared
                .with_store(|_, _, _| {
                    locked_tx.send(()).unwrap();
                    let _ = release_rx.recv_timeout(Duration::from_secs(10));
                    Ok(())
                })
                .unwrap();
        })
    };
    locked_rx.recv_timeout(Duration::from_secs(5)).unwrap();

    let a = binding(f.ada);
    let owner = start_on_storage(
        &f,
        shared.clone(),
        &a,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    std::thread::sleep(Duration::from_millis(50));
    owner.cancel.cancel();

    let (exited_tx, exited_rx) = mpsc::channel();
    let joiner = std::thread::spawn(move || {
        let res = owner.thread.join().unwrap();
        let _ = exited_tx.send(res);
    });
    let exited = exited_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("OwnerCancel must stop daemon even while shared Storage lock is held");
    let _ = release_tx.send(());
    holder.join().unwrap();
    joiner.join().unwrap();
    assert_eq!(exited.unwrap(), OwnerExit::Stopped);
    shared.close().unwrap();
}

fn settle_on_storage_bounded(
    f: &Fixture,
    storage: &crate::storage::Storage,
    binding: &Binding,
    delivery: Id,
    timeout: Duration,
) -> anyhow::Result<Settlement> {
    let (tx, rx) = mpsc::channel();
    let pile = f.pile.clone();
    let owners = f.path("owners");
    let storage = storage.clone();
    let binding = binding.clone();
    std::thread::spawn(move || {
        let orient = super::Orient::with_storage(storage);
        let led = DeliveryLedger::open(&owners, &pile, binding.persona).unwrap();
        let _ = tx.send(led.settle(&binding, delivery, |claim| orient.present(claim)));
    });
    rx.recv_timeout(timeout)
        .expect("settle/present on shared Storage timed out")
}

#[test]
fn daemon_deadline_still_fires_after_delivering_a_report_on_shared_storage() {
    let f = Fixture::new();
    let shared = crate::storage::Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
    let a = binding(f.ada);
    let owner = start_on_storage(
        &f,
        shared.clone(),
        &a,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_millis(800)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    let (offer, accept) = owner
        .offers
        .recv_timeout(Duration::from_secs(5))
        .expect("initial offer");
    assert_eq!(
        settle_on_storage_bounded(&f, &shared, &a, offer.delivery, Duration::from_secs(5)).unwrap(),
        Settlement::Settled
    );
    accept.send(()).unwrap();

    let (exited_tx, exited_rx) = mpsc::channel();
    let joiner = std::thread::spawn(move || {
        let _ = exited_tx.send(owner.thread.join().unwrap());
    });
    let exited = exited_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("run_for deadline must still fire after a delivered report");
    joiner.join().unwrap();
    assert_eq!(exited.unwrap(), OwnerExit::Deadline);
    shared.close().unwrap();
}

#[test]
fn concurrent_present_and_daemons_make_progress_under_contended_storage_lease() {
    let f = Fixture::new();
    let shared = crate::storage::Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
    let a = binding(f.ada);
    let b = binding(f.bea);
    let stop_contender = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let contender = {
        let shared = shared.clone();
        let stop = stop_contender.clone();
        std::thread::spawn(move || {
            while !stop.load(std::sync::atomic::Ordering::Relaxed) {
                let _ = shared.with_store(|_, _, _| {
                    std::thread::sleep(Duration::from_millis(15));
                    Ok(())
                });
                std::thread::sleep(Duration::from_millis(5));
            }
        })
    };

    let owner_a = start_on_storage(
        &f,
        shared.clone(),
        &a,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    let owner_b = start_on_storage(
        &f,
        shared.clone(),
        &b,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );

    let (offer_a, accept_a) = owner_a
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("ada offer under contended lease");
    let (offer_b, accept_b) = owner_b
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("bea offer under contended lease");

    // Settle both concurrently while the contender keeps taking short leases.
    let (ta_tx, ta_rx) = mpsc::channel();
    let (tb_tx, tb_rx) = mpsc::channel();
    for (tx, bnd, del) in [
        (ta_tx, a.clone(), offer_a.delivery),
        (tb_tx, b.clone(), offer_b.delivery),
    ] {
        let pile = f.pile.clone();
        let owners = f.path("owners");
        let storage = shared.clone();
        std::thread::spawn(move || {
            let orient = super::Orient::with_storage(storage);
            let led = DeliveryLedger::open(&owners, &pile, bnd.persona).unwrap();
            let _ = tx.send(led.settle(&bnd, del, |claim| orient.present(claim)));
        });
    }
    assert_eq!(
        ta_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("ada present under contention")
            .unwrap(),
        Settlement::Settled
    );
    assert_eq!(
        tb_rx
            .recv_timeout(Duration::from_secs(10))
            .expect("bea present under contention")
            .unwrap(),
        Settlement::Settled
    );
    accept_a.send(()).unwrap();
    accept_b.send(()).unwrap();

    owner_a.cancel.cancel();
    owner_b.cancel.cancel();
    stop_contender.store(true, std::sync::atomic::Ordering::Relaxed);
    assert_eq!(owner_a.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    assert_eq!(owner_b.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    contender.join().unwrap();
    shared.close().unwrap();
}

#[test]
fn shared_storage_route_withdrawal_rejects_one_binding_without_blocking_peer() {
    use std::collections::BTreeMap;

    let f = Fixture::new();
    let shared = crate::storage::Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
    let other_collection = habit_root(&f);
    let a = binding(f.ada);
    let b = binding(f.bea);

    let owner_a = start_on_storage(
        &f,
        shared.clone(),
        &a,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    let (offer_a, accept_a) = owner_a
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("ada offer");

    let owner_b = start_on_storage(
        &f,
        shared.clone(),
        &b,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    let (offer_b, accept_b) = owner_b
        .offers
        .recv_timeout(Duration::from_secs(5))
        .expect("bea offer");

    let withdrawn = shared.clone().with_collections(BTreeMap::from([(
        crate::schemas::orient::RECEIPTS_SCOPE_ID,
        other_collection,
    )]));
    let err =
        settle_on_storage_bounded(&f, &withdrawn, &a, offer_a.delivery, Duration::from_secs(5))
            .unwrap_err();
    assert!(err.is::<ReceiptRouteWithdrawn>(), "{err:#}");

    // Bea still settles cleanly on the same shared Storage.
    assert_eq!(
        settle_on_storage_bounded(&f, &shared, &b, offer_b.delivery, Duration::from_secs(5))
            .unwrap(),
        Settlement::Settled
    );
    accept_b.send(()).unwrap();

    // Settle ada on her valid route and stop cleanly.
    assert_eq!(
        settle_on_storage_bounded(&f, &shared, &a, offer_a.delivery, Duration::from_secs(5))
            .unwrap(),
        Settlement::Settled
    );
    accept_a.send(()).unwrap();

    owner_a.cancel.cancel();
    owner_b.cancel.cancel();
    assert_eq!(owner_a.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    assert_eq!(owner_b.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
    shared.close().unwrap();
}

#[test]
fn workspace_pinned_shared_storage_daemons_deliver_fast_and_stop_on_withdrawal() {
    use crate::schemas::{config::config, workspace as ws_attrs};
    use std::collections::BTreeMap;
    use triblespace::core::metadata;
    use triblespace::macros::entity;

    let f = Fixture::new();
    let signer = crate::storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let vk = signer.verifying_key();
    let mut store = crate::storage::open_pile_strict_as(&f.pile, vk).unwrap();
    let mut routes = BTreeMap::new();
    for (scope, _) in crate::collection_names::table() {
        let col = crate::collection_names::open_configured(&mut store, scope, vk).unwrap();
        routes.insert(scope, col.handle());
    }
    let config_col =
        crate::collection_names::open(&mut store, crate::schemas::config::DEFAULT_SCOPE_ID, vk)
            .unwrap();
    let ws_rev = genid();
    let ws_anchor = genid().id;
    let mut frag = entity! { &ws_rev @
        metadata::tag: ws_attrs::WORKSPACE,
        config::anchor: ws_anchor,
        ws_attrs::enrolled: true,
        metadata::name: "SharedDeliveryTest",
    };
    for (&scope, &handle) in &routes {
        let route = entity! { config::anchor: scope, config::selects: handle };
        frag += entity! { &ws_rev @ ws_attrs::workspace_route*: route };
    }
    store.commit(config_col, &signer, frag).unwrap();
    let resolved = crate::workspace::resolve_in(&store.snapshot().unwrap(), vk, ws_rev.id)
        .unwrap()
        .expect("workspace resolves");
    store.close().unwrap();

    let shared = crate::storage::Storage::shared_local(f.pile.clone(), Some(f.key.clone()));
    let pinned = shared.clone().with_workspace(resolved, vk);
    let a = binding(f.ada);
    let b = binding(f.bea);

    let owner_a = start_on_storage(
        &f,
        pinned.clone(),
        &a,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );
    let owner_b = start_on_storage(
        &f,
        pinned.clone(),
        &b,
        OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for: Some(Duration::from_secs(30)),
            evaluate_habits: false,
            habit_root: None,
        },
    );

    let (offer_a, accept_a) = owner_a
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("workspace-pinned ada delivers promptly");
    let (offer_b, accept_b) = owner_b
        .offers
        .recv_timeout(Duration::from_secs(10))
        .expect("workspace-pinned bea delivers promptly");

    assert_eq!(
        settle_on_storage_bounded(&f, &pinned, &a, offer_a.delivery, Duration::from_secs(5))
            .unwrap(),
        Settlement::Settled
    );
    assert_eq!(
        settle_on_storage_bounded(&f, &pinned, &b, offer_b.delivery, Duration::from_secs(5))
            .unwrap(),
        Settlement::Settled
    );
    accept_a.send(()).unwrap();
    accept_b.send(()).unwrap();

    // Now withdraw the workspace in Config: both retained observers must fail
    // at their next observation boundary instead of running on a stale pin.
    shared
        .with_pile(|pile, signer| {
            let config_col = crate::collection_names::open(
                pile,
                crate::schemas::config::DEFAULT_SCOPE_ID,
                signer.verifying_key(),
            )?;
            pile.commit(
                config_col,
                signer,
                entity! {
                    metadata::tag: ws_attrs::WORKSPACE,
                    config::anchor: ws_anchor,
                    ws_attrs::enrolled: false,
                    metadata::supersedes: ws_rev.id,
                },
            )?;
            Ok(())
        })
        .unwrap();

    let err_a = owner_a.thread.join().unwrap().unwrap_err();
    let err_b = owner_b.thread.join().unwrap().unwrap_err();
    assert!(
        format!("{err_a:#}").contains("changed or is unavailable"),
        "{err_a:#}"
    );
    assert!(
        format!("{err_b:#}").contains("changed or is unavailable"),
        "{err_b:#}"
    );
    shared.close().unwrap();
}

#[test]
fn independent_reads_finish_only_the_exact_message_offer_without_presentation() {
    use super::delivery::OwnerLock;
    use crate::message::operations::Message;
    let f = Fixture::new();
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
    drop(accept);
    assert!(owner.thread.join().unwrap().is_err());
    let ledger = ledger(&f, f.ada);
    let entry = ledger.get(offer.delivery).unwrap().unwrap();
    assert!(entry.claim.messages_only);
    let lock = OwnerLock::acquire(&f.path("owners"), &f.pile, f.ada).unwrap();
    let orient = f.orient();
    let messages = Message::new(f.pile.clone(), Some(f.key.clone()));
    let ack = |reader: Id| {
        messages
            .ack(&format!("{:x}", f.event), &format!("{reader:x}"))
            .unwrap()
    };
    ack(f.bea);
    assert!(ledger
        .finish_read_messages(&lock, &entry, &orient, || panic!("wrong reader"))
        .is_err());
    ack(f.ada);
    assert!(orient.messages_read(&entry.claim).unwrap());
    let mut mixed = entry.claim.clone();
    mixed.messages_only = false;
    assert!(!orient.messages_read(&mixed).unwrap());
    let mut partial = entry.claim.clone();
    partial.events.push(*ufoid());
    assert!(!orient.messages_read(&partial).unwrap());
    partial.events.clear();
    assert!(!orient.messages_read(&partial).unwrap());
    let mut habit = entry.claim.clone();
    habit.habits.push((*ufoid(), 42));
    assert!(!orient.messages_read(&habit).unwrap());
    let mut foreign = entry.claim.clone();
    foreign.collection.raw[0] ^= 1;
    assert!(orient
        .messages_read(&foreign)
        .unwrap_err()
        .is::<ReceiptRouteWithdrawn>());
    let wrong = OwnerLock::acquire(&f.path("owners"), &f.pile, f.bea).unwrap();
    assert!(ledger
        .finish_read_messages(&wrong, &entry, &orient, || panic!("wrong owner"))
        .is_err());
    assert!(ledger
        .finish_read_messages(&lock, &entry, &orient, || anyhow::bail!("interrupted"))
        .is_err());
    assert_eq!(ledger.unresolved().unwrap(), vec![entry.clone()]);
    ledger
        .finish_read_messages(&lock, &entry, &orient, || Ok(()))
        .unwrap();
    assert!(ledger.unresolved().unwrap().is_empty());
    assert_eq!(
        ledger.get(offer.delivery).unwrap().unwrap().state,
        DeliveryState::Handled
    );
    assert!(ledger
        .settle(&a, offer.delivery, |_| panic!("no presentation"))
        .is_err());
    assert!(ledger.release(&a, offer.delivery).is_err());
    assert!(ledger.withdraw(&lock, &a, offer.delivery, "no").is_err());
    assert!(f.receipts().is_empty());
}

#[test]
fn a_borrowed_owner_lock_must_match_and_stays_held_after_the_loop_returns() {
    use super::delivery::{run_claimed_owner_locked, OwnerBusy, OwnerLock};
    let f = Fixture::new();
    let dir = f.path("owners");
    let binding = binding(f.ada);
    let ledger = ledger(&f, f.ada);
    let mut transport = Recording {
        ledger: ledger.dir().to_owned(),
        offers: mpsc::channel().0,
        admitted: Arc::new(Mutex::new(0)),
        refuse: true,
    };
    let mut run = |lock: &mut OwnerLock| {
        let cancel = OwnerCancel::new();
        cancel.cancel();
        run_claimed_owner_locked(
            &f.orient(),
            &binding,
            &ledger,
            &mut transport,
            &OwnerOptions {
                poll_interval: Duration::from_millis(10),
                run_for: Some(Duration::from_secs(2)),
                evaluate_habits: false,
                habit_root: None,
            },
            lock,
            OwnerStop::Cancel(cancel),
        )
    };
    let mut other = OwnerLock::acquire(&dir, &f.pile, f.bea).unwrap();
    assert!(run(&mut other)
        .unwrap_err()
        .to_string()
        .contains("owner lock"));
    let mut owner = OwnerLock::acquire(&dir, &f.pile, f.ada).unwrap();
    run(&mut owner).unwrap();
    assert!(OwnerLock::acquire(&dir, &f.pile, f.ada)
        .unwrap_err()
        .is::<OwnerBusy>());
}

#[test]
fn claimed_backlog_delivers_whole_events_and_settles_only_its_page() {
    use crate::message::operations::{Message, SendOptions};
    let f = Fixture::new();
    let messages = Message::new(f.pile.clone(), Some(f.key.clone()));
    let mut remaining = std::collections::BTreeMap::from([(f.event, BODY.to_owned())]);
    for label in ["first", "second", "third"] {
        let body = format!("{label} {} end-{label}", "🌱".repeat(6_000));
        let sent = messages
            .send(&SendOptions {
                from: "scratch-sender",
                to: "scratch-ada",
                text: &body,
            })
            .unwrap();
        remaining.insert(sent.id, body);
    }
    let a = binding(f.ada);
    let owner = start(&f, &a, false);
    let mut pages = 0;
    while !remaining.is_empty() {
        let (offer, accept) = owner.offers.recv_timeout(Duration::from_secs(20)).unwrap();
        assert!(offer.report.len() < 48 * 1024);
        assert!(!offer.events.is_empty());
        for (id, body) in &remaining {
            assert_eq!(offer.report.contains(body), offer.events.contains(id));
        }
        for id in &offer.events {
            assert!(remaining.remove(id).is_some());
        }
        assert_eq!(settle(&f, &a, offer.delivery).unwrap(), Settlement::Settled);
        accept.send(()).unwrap();
        pages += 1;
    }
    assert!(pages >= 3);
    owner.cancel.cancel();
    assert_eq!(owner.thread.join().unwrap().unwrap(), OwnerExit::Stopped);
}
