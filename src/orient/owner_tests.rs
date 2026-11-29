//! Notification ownership on scratch piles, scratch signers and recording
//! callbacks only: two recipients behind one signing key, legacy receipt
//! continuity, and one owner handing over to another without a second
//! delivery. Nothing here opens an installed pile or names a live owner.
use super::Orient;
use crate::{clock, collection_names, message, relations, schemas, storage};
use std::fs;
use std::path::{Path, PathBuf};
use triblespace::core::metadata;
use triblespace::macros::{entity, pattern};
use triblespace::prelude::*;

pub(super) struct Fixture {
    pub dir: tempfile::TempDir,
    pub pile: PathBuf,
    pub key: PathBuf,
    pub ada: Id,
    pub bea: Id,
    pub event: Id,
}

pub(super) const BODY: &str = "synthetic news for the whole crew";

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
pub(super) fn recording_callback(dir: &Path) -> PathBuf {
    let script = dir.join("record.sh");
    fs::write(
        &script,
        "set -eu\nf=$(mktemp \"$1/delivery.XXXXXX\")\ncat > \"$f\"\n",
    )
    .unwrap();
    script
}

pub(super) fn deliveries(dir: &Path) -> Vec<String> {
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
pub(super) fn cli_daemon(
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
    ];
    argv.extend(extra.iter().map(|arg| arg.to_string()));
    let cli = super::cli::Cli::try_parse_from(argv)?;
    let mut emit = |_| Ok(());
    super::cli::execute(cli, &mut crate::out::Out::new(&mut emit))
}

/// Condition 1, as main behaves: receipts are keyed by (signer, event), so
/// presenting the crew message to ada leaves bea, behind the same key, never
/// shown it. This pins main; the recipient-scoped change replaces it.
#[test]
fn main_one_recipients_receipt_hides_the_event_from_the_other() {
    let f = Fixture::new();
    assert!(f.poll(f.ada, true).contains(BODY), "ada can see it");
    assert!(f.poll(f.bea, true).contains(BODY), "bea can see it too");
    assert!(f.poll(f.ada, false).contains(BODY), "ada is presented it");
    assert_eq!(f.receipts(), vec![None], "one receipt naming nobody");
    assert!(
        !f.poll(f.bea, false).contains(BODY),
        "main: bea is never presented it"
    );
}

/// Condition 2: a legacy mixed-persona receipt imported into this key's
/// history keeps the event from being presented again.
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
    // Importing again adds nothing new.
    f.orient().import_receipts(&format!("{:x}", f.ada)).unwrap();
    assert_eq!(f.receipts(), vec![None]);
}

/// Condition 2: a receipt written by a main binary (no recipient) keeps
/// suppressing the event for every persona of the signer.
#[test]
fn a_main_written_receipt_counts_for_every_persona_of_its_signer() {
    let f = Fixture::new();
    f.commit_receipts(main_receipt(f.event));
    assert!(!f.poll(f.ada, false).contains(BODY));
    assert!(!f.poll(f.bea, false).contains(BODY));
}

/// Condition 3 on main: the CLI daemon delivers once, and a second CLI
/// daemon on the same pile and key delivers nothing again.
#[test]
fn a_restarted_cli_daemon_does_not_deliver_again() {
    let f = Fixture::new();
    cli_daemon(&f, f.ada, "1500ms", &[]).unwrap();
    let first = deliveries(f.dir.path());
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].contains(BODY));
    cli_daemon(&f, f.ada, "800ms", &[]).unwrap();
    assert_eq!(deliveries(f.dir.path()).len(), 1);
}
