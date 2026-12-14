//! Notification ownership on scratch piles, scratch signers and recording
//! callbacks only: two recipients behind one signing key, legacy receipt
//! continuity, and one owner handing over to another without a second
//! delivery. Nothing here opens an installed pile or names a live owner.
use super::delivery::{
    run_callback_owner, Callback, CallbackCancelled, CallbackFailed, OwnerBusy, OwnerCancel,
    OwnerExit, OwnerLock, OwnerOptions, OwnerStop,
};
use super::Orient;
use crate::{clock, collection_names, message, relations, schemas, storage};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};
use triblespace::core::metadata;
use triblespace::macros::{entity, pattern};
use triblespace::prelude::*;

pub(crate) struct Fixture {
    pub(crate) dir: tempfile::TempDir,
    pub pile: PathBuf,
    pub key: PathBuf,
    pub ada: Id,
    pub bea: Id,
    pub event: Id,
}

pub(crate) const BODY: &str = "synthetic news for the whole crew";

/// The node maintainer's pass over the swarm-health latest register, which
/// the node registers as a maintenance target (`maintenance::workspace`): an
/// attached register joins its parent's listing only with its first ATTACH,
/// so a writer's ensure cannot find it before the maintainer has seeded it.
pub(crate) fn maintain_health_latest(f: &Fixture) {
    use triblespace::core::collection::lww_register::register_coordinates;
    let signer = storage::load_signer(&f.pile, Some(&f.key)).unwrap();
    let mut store = storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
    let health = collection_names::open_configured(
        &mut store,
        schemas::swarm_health::DEFAULT_SCOPE_ID,
        signer.verifying_key(),
    )
    .unwrap();
    let latest = store
        .attach(
            health,
            register_coordinates(
                schemas::swarm_health::attrs::node.id(),
                metadata::created_at.id(),
            ),
        )
        .unwrap();
    ensured(&mut store, health, &signer);
    storage::tolerate_own_lag(pollster::block_on(store.maintain_attached(latest, &signer)))
        .unwrap();
    store.close().unwrap();
}

/// What a writer does after its commit (or the host's maintainer, for facts
/// an older binary left raw): ensure the source's derived views, which is
/// all an Orient reader reads.
pub(crate) fn ensured<S>(
    store: &mut S,
    source: triblespace::core::collection::Collection<blobencodings::SimpleArchive>,
    signer: &ed25519_dalek::SigningKey,
) where
    S: triblespace::core::repo::Store
        + triblespace::core::repo::async_store::AsyncBlobStoreAcquire
        + Send,
{
    pollster::block_on(storage::ensure_downstream(store, source, signer)).unwrap();
}

impl Fixture {
    /// Two recipients and one sender behind ONE signing key, as every zooid on
    /// sky shares one key today, and one group message that both may see.
    pub fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let pile = dir.path().join("scratch.pile");
        let key = dir.path().join("scratch.key");
        fs::File::create(&pile).unwrap();
        let signer = storage::initialize_signer(&pile, Some(&key)).unwrap();
        let mut store = storage::open_pile_strict_as(&pile, signer.verifying_key()).unwrap();
        let (ada, bea, sender, crew) = (*fucid(), *fucid(), *fucid(), *fucid());
        let people = collection_names::open_configured(
            &mut store,
            schemas::relations::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        for (person, label) in [
            (ada, "scratch-ada"),
            (bea, "scratch-bea"),
            (sender, "scratch-sender"),
        ] {
            let (fragment, _, _) = relations::person_fragment(
                person,
                relations::ProfileInput {
                    label: label.to_owned(),
                    ..Default::default()
                },
            )
            .unwrap();
            store.commit(people, &signer, fragment).unwrap();
        }
        let (mut group, empty) = relations::group_create_fragment(crew, "scratch-crew").unwrap();
        let members =
            relations::group_snapshot_fragment(crew, "scratch-crew", &[ada, bea], &[empty])
                .unwrap();
        let snapshot = members.root().unwrap();
        group += members;
        store.commit(people, &signer, group).unwrap();
        let messages = collection_names::open_configured(
            &mut store,
            schemas::message::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let (fragment, event) = message::message_fragment(
            sender,
            &message::Recipient::Group {
                anchor: crew,
                snapshot,
                basis: snapshot,
            },
            BODY,
            clock::point_now().unwrap(),
        );
        store.commit(messages, &signer, fragment).unwrap();
        // Written as every writer writes: commit, then ensure the views.
        for source in [people, messages] {
            ensured(&mut store, source, &signer);
        }
        store.close().unwrap();
        Self {
            dir,
            pile,
            key,
            ada,
            bea,
            event,
        }
    }

    pub fn orient(&self) -> Orient {
        Orient::new(self.pile.clone(), Some(self.key.clone()))
    }

    /// One consuming (or peeking) poll; only the report text, not notes.
    pub fn poll(&self, persona: Id, peek: bool) -> String {
        let mut text = String::new();
        let mut emit = |part| {
            if let crate::out::Part::Text { text: part } = part {
                text.push_str(&part);
            }
            Ok(())
        };
        self.orient()
            .poll(
                &format!("{persona:x}"),
                peek,
                &mut crate::out::Out::new(&mut emit),
            )
            .unwrap();
        text
    }

    /// Commit facts into the signer's private receipt collection directly,
    /// the way a binary built from main writes them.
    pub fn commit_receipts(&self, fragment: Fragment) {
        let signer = storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut store = storage::open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        let collection = store
            .collection(
                schemas::orient::RECEIPT_COLLECTION_NAME,
                collection_names::private_policy(signer.verifying_key()),
            )
            .unwrap();
        store.commit(collection, &signer, fragment).unwrap();
        // The host's maintainer attaches what an older writer left raw.
        ensured(&mut store, collection, &signer);
        store.close().unwrap();
    }

    /// Commit facts into the legacy mixed-persona Orient ledger.
    pub fn commit_legacy(&self, fragment: Fragment) {
        let signer = storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut store = storage::open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        let legacy = collection_names::open_configured(
            &mut store,
            schemas::orient::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        store.commit(legacy, &signer, fragment).unwrap();
        ensured(&mut store, legacy, &signer);
        store.close().unwrap();
    }

    /// Every receipt in the private collection naming this event, with the
    /// persona it names, if any.
    pub fn receipts(&self) -> Vec<Option<Id>> {
        let signer = storage::load_signer(&self.pile, Some(&self.key)).unwrap();
        let mut store = storage::open_pile_strict_as(&self.pile, signer.verifying_key()).unwrap();
        let collection = store
            .collection(
                schemas::orient::RECEIPT_COLLECTION_NAME,
                collection_names::private_policy(signer.verifying_key()),
            )
            .unwrap();
        let snapshot = store.snapshot().unwrap();
        let (facts, _) = storage::read_fact_collection(collection, &snapshot).unwrap();
        let event = self.event;
        let mut seen = Vec::new();
        for receipt in triblespace::macros::find!(
            receipt: Id,
            pattern!(&facts, [{ ?receipt @ schemas::orient::presentation::event: &event }])
        ) {
            let named: Vec<Id> = triblespace::macros::find!(
                persona: Id,
                pattern!(&facts, [{ receipt @ schemas::orient::presentation::persona: ?persona }])
            )
            .collect();
            match named.as_slice() {
                [] => seen.push(None),
                named => seen.extend(named.iter().map(|id| Some(*id))),
            }
        }
        drop(facts);
        drop(snapshot);
        store.close().unwrap();
        seen.sort();
        seen
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }
}

/// A receipt exactly as main writes it: tag and event, no recipient.
pub(super) fn main_receipt(event: Id) -> Fragment {
    let receipt = entity! {
        metadata::tag: &schemas::orient::KIND_PRESENTED,
        schemas::orient::presentation::event: &event,
    };
    let id = receipt.root().unwrap();
    let mut fragment = Fragment::empty();
    fragment += receipt;
    fragment += entity! { ExclusiveId::force_ref(&id) @ metadata::created_at: &clock::point_now().unwrap() };
    fragment
}

/// A recording callback: each invocation stores its whole stdin as one file.
pub(crate) fn recording_callback(dir: &Path) -> PathBuf {
    let script = dir.join("record.sh");
    fs::write(
        &script,
        "set -eu\nf=$(mktemp \"$1/delivery.XXXXXX\")\ncat > \"$f\"\n",
    )
    .unwrap();
    script
}

pub(crate) fn deliveries(dir: &Path) -> Vec<String> {
    let mut found: Vec<_> = fs::read_dir(dir)
        .unwrap()
        .filter_map(|entry| {
            let entry = entry.unwrap();
            entry
                .file_name()
                .to_string_lossy()
                .starts_with("delivery.")
                .then(|| fs::read_to_string(entry.path()).unwrap())
        })
        .collect();
    found.sort();
    found
}

/// The CLI daemon, exactly as a unit runs it, against the scratch pile.
pub(crate) fn cli_daemon(
    fixture: &Fixture,
    persona: Id,
    run_for: &str,
    extra: &[&str],
) -> anyhow::Result<()> {
    use clap::Parser;
    let script = recording_callback(fixture.dir.path());
    let mut argv: Vec<String> = vec![
        "orient".into(),
        "--pile".into(),
        fixture.pile.display().to_string(),
        "--key".into(),
        fixture.key.display().to_string(),
        "--persona".into(),
        format!("{persona:x}"),
        "daemon".into(),
        "--callback".into(),
        "/bin/sh".into(),
        "--callback-arg".into(),
        script.display().to_string(),
        "--callback-arg".into(),
        fixture.dir.path().display().to_string(),
        "--run-for".into(),
        run_for.into(),
        "--poll-ms".into(),
        "10".into(),
        "--owner-dir".into(),
        fixture.path("owners").display().to_string(),
    ];
    argv.extend(extra.iter().map(|arg| arg.to_string()));
    let cli = super::cli::Cli::try_parse_from(argv)?;
    let mut emit = |_| Ok(());
    super::cli::execute(cli, &mut crate::out::Out::new(&mut emit))
}

/// The library owner, as the node runs it, against the scratch pile.
pub(crate) fn library_owner(
    fixture: &Fixture,
    persona: Id,
    script: &Path,
    run_for: Option<Duration>,
    evaluate_habits: bool,
    stop: OwnerStop,
) -> anyhow::Result<OwnerExit> {
    run_callback_owner(
        &fixture.orient(),
        &format!("{persona:x}"),
        &Callback {
            executable: PathBuf::from("/bin/sh"),
            args: vec![script.into(), fixture.dir.path().into()],
            timeout: Duration::from_secs(30),
            retry_known_not_submitted: false,
        },
        &OwnerOptions {
            poll_interval: Duration::from_millis(10),
            run_for,
            evaluate_habits,
            habit_root: None,
        },
        &fixture.path("owners"),
        stop,
    )
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    fs::write(&path, body).unwrap();
    path
}

/// Condition 1: two recipients behind one signing key are each presented the
/// event once. Ada's receipt names ada and no longer stands in for bea.
#[test]
fn each_recipient_behind_one_key_is_presented_the_event_once() {
    let f = Fixture::new();
    assert!(f.poll(f.ada, false).contains(BODY), "ada is presented it");
    assert_eq!(f.receipts(), vec![Some(f.ada)], "ada's receipt names ada");
    assert!(
        f.poll(f.bea, false).contains(BODY),
        "bea is presented it too"
    );
    let mut both = vec![Some(f.ada), Some(f.bea)];
    both.sort();
    assert_eq!(f.receipts(), both);
    assert!(!f.poll(f.ada, false).contains(BODY), "never twice for ada");
    assert!(!f.poll(f.bea, false).contains(BODY), "never twice for bea");
}

/// Condition 1 through the owners themselves: ada's CLI daemon delivers to
/// ada, and bea's library owner on the same key still delivers to bea.
#[test]
fn a_second_recipients_owner_on_the_same_key_still_delivers() {
    let f = Fixture::new();
    cli_daemon(&f, f.ada, "1500ms", &[]).unwrap();
    assert_eq!(deliveries(f.dir.path()).len(), 1);
    let record = recording_callback(f.dir.path());
    let exit = library_owner(
        &f,
        f.bea,
        &record,
        Some(Duration::from_millis(1500)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap();
    assert_eq!(exit, OwnerExit::Deadline);
    let found = deliveries(f.dir.path());
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found.iter().all(|report| report.contains(BODY)));
}

/// Condition 2: a legacy mixed-persona receipt imported into this key's
/// history keeps the event from being presented again, to anyone. Import is
/// unchanged: it still writes receipts naming nobody.
#[test]
fn imported_legacy_receipts_are_not_presented_again() {
    let f = Fixture::new();
    f.commit_legacy(crate::orient::presented_fragment(f.ada, [f.event]));
    f.orient().maintain_legacy_receipts_for_test().unwrap();
    assert_eq!(
        f.orient().import_receipts(&format!("{:x}", f.ada)).unwrap(),
        1
    );
    assert_eq!(
        f.receipts(),
        vec![None],
        "import copies the receipt without a persona"
    );
    assert!(
        !f.poll(f.ada, false).contains(BODY),
        "ada is not re-presented"
    );
    assert!(
        !f.poll(f.bea, false).contains(BODY),
        "an imported receipt names nobody"
    );
    f.orient().import_receipts(&format!("{:x}", f.ada)).unwrap();
    assert_eq!(f.receipts(), vec![None]);
}

/// Condition 2: a receipt a main binary wrote (no recipient) keeps
/// suppressing the event for every persona of its signer, and the library
/// owner taking over from that binary delivers nothing again.
#[test]
fn a_main_written_receipt_counts_for_every_persona_of_its_signer() {
    let f = Fixture::new();
    f.commit_receipts(main_receipt(f.event));
    let record = recording_callback(f.dir.path());
    for persona in [f.ada, f.bea] {
        library_owner(
            &f,
            persona,
            &record,
            Some(Duration::from_millis(800)),
            false,
            OwnerStop::Cancel(OwnerCancel::new()),
        )
        .unwrap();
    }
    assert!(deliveries(f.dir.path()).is_empty());
    assert!(!f.poll(f.ada, false).contains(BODY));
    assert!(!f.poll(f.bea, false).contains(BODY));
    assert_eq!(f.receipts(), vec![None], "no new receipt was needed");
}

/// Condition 3: the CLI daemon delivers once, then the library owner takes
/// over the same persona and delivers nothing twice; and the reverse.
#[test]
fn a_handoff_between_cli_and_library_owner_never_delivers_twice() {
    let f = Fixture::new();
    cli_daemon(&f, f.ada, "1500ms", &[]).unwrap();
    let first = deliveries(f.dir.path());
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains(BODY));
    let record = recording_callback(f.dir.path());
    library_owner(
        &f,
        f.ada,
        &record,
        Some(Duration::from_millis(1000)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap();
    assert_eq!(
        deliveries(f.dir.path()).len(),
        1,
        "CLI to library: nothing again"
    );
    cli_daemon(&f, f.ada, "800ms", &[]).unwrap();
    assert_eq!(
        deliveries(f.dir.path()).len(),
        1,
        "library to CLI: nothing again"
    );
    assert_eq!(f.receipts(), vec![Some(f.ada)]);
}

/// Condition 3 as on main: a restarted CLI daemon delivers nothing again.
#[test]
fn a_restarted_cli_daemon_does_not_deliver_again() {
    let f = Fixture::new();
    cli_daemon(&f, f.ada, "1500ms", &[]).unwrap();
    assert_eq!(deliveries(f.dir.path()).len(), 1);
    cli_daemon(&f, f.ada, "800ms", &[]).unwrap();
    assert_eq!(deliveries(f.dir.path()).len(), 1);
}

/// One owner per (pile, persona): a held lock refuses both the library owner
/// and the CLI daemon before either observes or delivers anything; another
/// persona is unaffected; a symlink to the pile is the same domain.
#[test]
fn a_held_owner_lock_refuses_a_second_owner_before_any_delivery() {
    let f = Fixture::new();
    let owners = f.path("owners");
    let held = OwnerLock::acquire(&owners, &f.pile, f.ada).unwrap();
    let link = f.path("linked.pile");
    std::os::unix::fs::symlink(&f.pile, &link).unwrap();
    assert_eq!(OwnerLock::path(&owners, &link, f.ada).unwrap(), held.file());
    assert!(OwnerLock::acquire(&owners, &link, f.ada)
        .unwrap_err()
        .is::<OwnerBusy>());
    let record = recording_callback(f.dir.path());
    let error = library_owner(
        &f,
        f.ada,
        &record,
        Some(Duration::from_millis(800)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap_err();
    let busy = error.downcast_ref::<OwnerBusy>().expect("typed refusal");
    assert_eq!(busy.recorded_pid, Some(std::process::id()));
    let error = cli_daemon(&f, f.ada, "800ms", &[]).unwrap_err();
    assert!(error.is::<OwnerBusy>(), "{error:#}");
    assert!(
        deliveries(f.dir.path()).is_empty(),
        "nothing delivered while refused"
    );
    assert!(f.receipts().is_empty(), "nothing presented while refused");
    // Bea's owner is a different domain and runs.
    library_owner(
        &f,
        f.bea,
        &record,
        Some(Duration::from_millis(1000)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap();
    assert_eq!(deliveries(f.dir.path()).len(), 1);
    // Released with its holder; the file stays.
    drop(held);
    let path = OwnerLock::path(&owners, &f.pile, f.ada).unwrap();
    assert!(path.exists());
    library_owner(
        &f,
        f.ada,
        &record,
        Some(Duration::from_millis(1000)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap();
    assert_eq!(deliveries(f.dir.path()).len(), 2);
    assert!(path.exists(), "the lock file is never unlinked");
}

/// Two concurrent owners of one persona: exactly one runs, and the event is
/// delivered exactly once.
#[test]
fn two_concurrent_owners_of_one_persona_deliver_once() {
    let f = std::sync::Arc::new(Fixture::new());
    let record = recording_callback(f.dir.path());
    let runs: Vec<_> = (0..2)
        .map(|_| {
            let (f, record) = (f.clone(), record.clone());
            std::thread::spawn(move || {
                library_owner(
                    &f,
                    f.ada,
                    &record,
                    Some(Duration::from_millis(1500)),
                    false,
                    OwnerStop::Cancel(OwnerCancel::new()),
                )
            })
        })
        .collect();
    let results: Vec<_> = runs.into_iter().map(|run| run.join().unwrap()).collect();
    let refused = results
        .iter()
        .filter(|r| r.as_ref().is_err_and(|e| e.is::<OwnerBusy>()))
        .count();
    let ran = results.iter().filter(|r| r.is_ok()).count();
    // Each either ran or was refused; if the first finished before the second
    // started, both ran, and the receipt kept the second from delivering.
    assert_eq!(refused + ran, 2, "{results:?}");
    assert_eq!(deliveries(f.dir.path()).len(), 1);
}

/// Cancel kills a hung callback well inside its 30 s timeout; the report is
/// uncertain and keeps no receipt, so the next owner presents it again.
#[test]
fn cancel_bounds_a_hung_callback_and_keeps_no_receipt() {
    let f = Fixture::new();
    let hang = script(
        f.dir.path(),
        "hang.sh",
        "set -eu\nf=$(mktemp \"$1/delivery.XXXXXX\")\ncat > \"$f\"\nexec sleep 60\n",
    );
    let cancel = OwnerCancel::new();
    let started = Instant::now();
    let error = std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            library_owner(
                &f,
                f.ada,
                &hang,
                None,
                false,
                OwnerStop::Cancel(cancel.clone()),
            )
        });
        while deliveries(f.dir.path()).is_empty() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "callback not reached"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        let cancelled_at = Instant::now();
        cancel.cancel();
        let result = run.join().unwrap();
        assert!(cancelled_at.elapsed() < Duration::from_secs(5));
        result.unwrap_err()
    });
    assert!(error.is::<CallbackCancelled>(), "{error:#}");
    assert!(f.receipts().is_empty(), "uncertain: no receipt");
    assert!(
        f.poll(f.ada, true).contains(BODY),
        "still news for the next owner"
    );
}

/// Cancel while idle ends the run as Stopped, not as an error.
#[test]
fn cancel_while_idle_stops_cleanly() {
    let f = Fixture::new();
    f.commit_receipts(main_receipt(f.event));
    let record = recording_callback(f.dir.path());
    let cancel = OwnerCancel::new();
    let exit = std::thread::scope(|scope| {
        let run = scope.spawn(|| {
            library_owner(
                &f,
                f.ada,
                &record,
                None,
                false,
                OwnerStop::Cancel(cancel.clone()),
            )
        });
        std::thread::sleep(Duration::from_millis(800));
        cancel.cancel();
        run.join().unwrap()
    });
    assert_eq!(exit.unwrap(), OwnerExit::Stopped);
    assert!(cancel.is_cancelled());
}

/// A trusted adapter's own exit code (an operator pause is 78 on Stars) is
/// typed, ends the run, and keeps no receipt.
#[test]
fn a_callback_exit_status_is_typed_and_keeps_no_receipt() {
    let f = Fixture::new();
    let pause = script(f.dir.path(), "pause.sh", "cat >/dev/null\nexit 78\n");
    let error = library_owner(
        &f,
        f.ada,
        &pause,
        Some(Duration::from_secs(5)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap_err();
    assert_eq!(
        error
            .downcast_ref::<CallbackFailed>()
            .expect("typed")
            .code(),
        Some(78),
        "{error:#}"
    );
    assert!(f.receipts().is_empty());
}

/// A passive owner runs no Habit condition; the CLI daemon (control) does.
#[test]
fn a_passive_owner_runs_no_habit_condition() {
    let f = Fixture::new();
    f.commit_receipts(main_receipt(f.event));
    let marker = f.path("condition-ran");
    {
        let signer = storage::load_signer(&f.pile, Some(&f.key)).unwrap();
        let mut store = storage::open_pile_strict_as(&f.pile, signer.verifying_key()).unwrap();
        let habits = collection_names::open_configured(
            &mut store,
            schemas::habit::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let (fragment, _) = crate::habits::habit_fragment(
            "scratch-probe",
            format!("when touch '{}'", marker.display()),
            "probe",
            None,
            &[],
            &[],
        )
        .unwrap();
        store.commit(habits, &signer, fragment).unwrap();
        ensured(&mut store, habits, &signer);
        store.close().unwrap();
    }
    let record = recording_callback(f.dir.path());
    library_owner(
        &f,
        f.ada,
        &record,
        Some(Duration::from_millis(1500)),
        false,
        OwnerStop::Cancel(OwnerCancel::new()),
    )
    .unwrap();
    assert!(!marker.exists(), "no condition ran");
    assert!(deliveries(f.dir.path()).is_empty(), "no habit news either");
    cli_daemon(&f, f.ada, "2s", &[]).unwrap();
    assert!(
        marker.exists(),
        "control: the CLI daemon still evaluates habits"
    );
}
