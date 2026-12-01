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
        run: *ufoid(),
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

    // A successor binding of the same persona: refused, and it may not see
    // or confirm the predecessor's delivery.
    let successor = Binding {
        id: *ufoid(),
        run: *ufoid(),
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
