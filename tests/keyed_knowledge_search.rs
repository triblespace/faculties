//! W12: an ordinary Knowledge search over a keyed successor finds a known
//! document under a host's ML-DSA-44 key.
//!
//! The search is the real `knowledge search` binary, on the no-workspace CLI
//! path, with the successor selected by the explicit configured handle
//! (`TRIBLESPACE_COLLECTION_WIKI`) and the host chosen by its typed key file.
//! Maintenance is the direct helper [`Knowledge::maintain_keyed`] on
//! routed storage, in process: no operator command maintains keyed indexes.
//!
//! READ is constant throughout: one ML-DSA-44 READ binding by a separate
//! root, with direct keyed grants to hosts A and B. Host C's key is resident
//! with no grant (not admitted); host D's key is not resident (undecided).
//!
//! Scratch piles and throwaway keys in temporary directories only.

use std::path::{Path, PathBuf};

use faculties::knowledge::{self, Knowledge};
use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::storage::{CollectionRoutes, Storage};
use serde_json::json;
use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::capability::capability_action;
use triblespace::core::capability::keyed::KeyedCapabilityProof;
use triblespace::core::collection::successor::quorum_binding;
use triblespace::core::collection::{
    descriptor, Collection, CollectionData, CollectionRead, CollectionStoreExt, ACTION_READ,
    ACTION_WRITE,
};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::hash::Handle;
use triblespace::core::inline::Inline;
use triblespace::core::repo::pile::{Pile, PileFile};
use triblespace::core::repo::{BlobStorePut, SnapshotSource, StorageClose};
use triblespace::core::signing::{
    Signer, SigningPublicKey, SigningSignature, SCHEME_ED25519, SCHEME_ML_DSA_44,
};
use triblespace::core::signing_key_file;
use triblespace::prelude::entity;

const TITLE: &str = "W12 keyed witness";
const NEEDLE: &str = "quillwortkeyedneedle";

struct Fixture {
    _dir: tempfile::TempDir,
    dir: PathBuf,
    pile: PathBuf,
    successor: Collection<SimpleArchive>,
    /// The known document's revision, as `knowledge search` prints it.
    revision: String,
    /// The keyed COMMIT's data blob: the successor's one foundation.
    node: CollectionData,
}

impl Fixture {
    fn key(&self, name: &str) -> PathBuf {
        self.dir.join(format!("{name}.key"))
    }

    fn routes(&self) -> CollectionRoutes {
        CollectionRoutes::from([(
            faculties::schemas::wiki::DEFAULT_SCOPE_ID,
            self.successor.handle(),
        )])
    }

    fn knowledge_as(&self, name: &str) -> Knowledge {
        Knowledge::with_storage(
            Storage::new(self.pile.clone(), Some(self.key(name))).with_collections(self.routes()),
        )
    }

    /// `knowledge_search` through the MCP adapter with the successor selected
    /// explicitly via `CollectionRoutes` and `key` as the host's key file.
    fn search(&self, key: &Path) -> SearchOutcome {
        let storage =
            Storage::new(self.pile.clone(), Some(key.to_path_buf())).with_collections(self.routes());
        run_mcp_search(knowledge::mcp::Knowledge::with_storage(storage), NEEDLE)
    }

    /// The keyed ATTACH records `host` signed for the successor's Rank9
    /// index, read from a fresh hostless open.
    fn keyed_attaches_by(&self, host: Inline<Handle<SigningPublicKey>>) -> usize {
        let mut pile = Pile::open(&self.pile).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let mut count = 0;
        for attached in
            triblespace::core::collection::attached_to(&snapshot, self.successor.handle()).unwrap()
        {
            count += snapshot
                .inner()
                .keyed_attaches(attached.handle)
                .unwrap()
                .iter()
                .filter(|record| record.public_key() == host)
                .count();
        }
        drop(snapshot);
        pile.close().unwrap();
        count
    }

    fn len(&self) -> u64 {
        std::fs::metadata(&self.pile).unwrap().len()
    }
}

fn typed(path: &Path) -> Signer {
    signing_key_file::init_typed(path, SCHEME_ML_DSA_44).unwrap()
}

fn handle(signer: &Signer) -> Inline<Handle<SigningPublicKey>> {
    signer.public_key().get_handle()
}

/// A keyed-only `wiki` successor: WRITE and READ each a 1-of-1 ML-DSA-44
/// binding by `root`, direct READ grants to A and B, the key blobs of A, B
/// and C resident (not D's), and one revision committed by the root.
fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let pile = path.join("w12.pile");
    std::fs::File::create(&pile).unwrap();
    let a = typed(&path.join("a.key"));
    let b = typed(&path.join("b.key"));
    let c = typed(&path.join("c.key"));
    let _d = typed(&path.join("d.key"));
    let root = Signer::ml_dsa_44_from_seed(&[0x12; 32]).unwrap();

    let mut store = PileFile::open(&pile).unwrap();
    let read_definition = entity! { capability_action: ACTION_READ };
    let bindings = quorum_binding(
        entity! { capability_action: ACTION_WRITE },
        [root.public_key()],
        1,
    )
    .unwrap()
        + quorum_binding(read_definition.clone(), [root.public_key()], 1).unwrap();
    let successor = store
        .register_collection::<SimpleArchive>(descriptor::named_with_policies::<SimpleArchive>(
            "wiki", bindings,
        ))
        .unwrap();
    let read = store
        .put::<SimpleArchive, _>(read_definition.facts().clone())
        .unwrap();
    for host in [&root, &a, &b, &c] {
        store.put::<SigningPublicKey, _>(host.public_key()).unwrap();
    }
    for reader in [&a, &b] {
        let (proof, signature) =
            KeyedCapabilityProof::new(successor.handle().into(), &root, read, handle(reader))
                .unwrap();
        store.put::<SigningSignature, _>(signature).unwrap();
        store.insert_keyed_proof(&proof).unwrap();
    }
    let author = Id::new([0x5a; 16]).unwrap();
    let fragment = faculties::schemas::wiki::revision_fragment(
        author,
        TITLE,
        &format!("= {TITLE}\n\nThe {NEEDLE} is found under a typed key.\n"),
        &[],
        &[],
    );
    let exports: Vec<Id> = fragment.exports().collect();
    assert_eq!(exports.len(), 1, "one revision entity");
    let revision = format!("{:x}", exports[0]);
    let node = store
        .commit_keyed(successor, &root, fragment)
        .unwrap()
        .data();
    store.close().unwrap();
    Fixture {
        _dir: dir,
        dir: path,
        pile,
        successor,
        revision,
        node,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct SearchOutcome {
    ok: bool,
    stdout: String,
    stderr: String,
}

fn run_mcp_search(adapter: knowledge::mcp::Knowledge, query: &str) -> SearchOutcome {
    let mut stdout = String::new();
    let mut notes = String::new();
    match adapter.call(
        "knowledge_search",
        serde_json::to_vec(&json!({"query": query})).unwrap().into(),
        &mut Out::new(&mut |part| {
            match part {
                Part::Text { text } => stdout.push_str(&text),
                Part::Note { text } => {
                    notes.push_str("note: ");
                    notes.push_str(&text);
                    notes.push('\n');
                }
                other => panic!("unexpected part: {other:?}"),
            }
            Ok(())
        }),
    ) {
        Ok(()) => SearchOutcome {
            ok: true,
            stdout,
            stderr: notes,
        },
        Err(error) => {
            if !notes.is_empty() {
                notes.push('\n');
            }
            notes.push_str(&format!("{error:#}"));
            SearchOutcome {
                ok: false,
                stdout,
                stderr: notes,
            }
        }
    }
}

fn text(output: &SearchOutcome) -> String {
    format!(
        "ok={}\nstdout:\n{}\nstderr:\n{}",
        output.ok, output.stdout, output.stderr
    )
}

/// The search answered, without the revision, and named the successor's
/// one foundation as unread.
fn assert_unread(output: &SearchOutcome, fixture: &Fixture, who: &str) {
    let all = text(output);
    assert!(output.ok, "{who}: search must answer: {all}");
    assert!(
        !output.stdout.contains(&fixture.revision),
        "{who}: found the revision without its own attachment: {all}"
    );
    assert!(
        all.contains("could not be loaded") && all.contains(&hex::encode(fixture.node.raw)),
        "{who}: the unread foundation must be named: {all}"
    );
}

fn assert_found(output: &SearchOutcome, fixture: &Fixture, who: &str) {
    let all = text(output);
    assert!(output.ok, "{who}: search must answer: {all}");
    assert!(
        output
            .stdout
            .lines()
            .any(|line| line.starts_with(&fixture.revision) && line.contains(TITLE)),
        "{who}: the known revision must be found: {all}"
    );
    assert!(
        !all.contains("could not be loaded"),
        "{who}: nothing may be left unread: {all}"
    );
}

#[test]
fn hosts_a_and_b_each_find_the_document_through_their_own_keyed_maintenance() {
    let fixture = fixture();
    let a = signing_key_file::load_typed(&fixture.key("a")).unwrap();
    let b = signing_key_file::load_typed(&fixture.key("b")).unwrap();

    // A: nothing attached yet.
    assert_unread(
        &fixture.search(&fixture.key("a")),
        &fixture,
        "host A before",
    );
    let upkeep = fixture.knowledge_as("a").maintain_keyed().unwrap();
    assert!(
        upkeep.not_maintained.is_empty(),
        "nothing else is attached to the fixture's successor: {upkeep:?}"
    );
    assert_eq!(
        upkeep.maintained.len(),
        3,
        "Succinct, Rank9 and Latest: {upkeep:?}"
    );
    assert!(fixture.keyed_attaches_by(handle(&a)) >= 3);
    // A fresh process reopens the pile as A.
    assert_found(&fixture.search(&fixture.key("a")), &fixture, "host A after");
    // The strict in-process read agrees.
    let hits = fixture
        .knowledge_as("a")
        .search_hits(NEEDLE, false, false)
        .unwrap();
    assert_eq!(hits.hits.len(), 1);
    assert_eq!(hits.hits[0].revision, fixture.revision);

    // B opens A's populated pile. The indexes are listed (A attached them),
    // but B does not believe A's attachments.
    {
        let mut pile = Pile::open(&fixture.pile).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let listed = snapshot.collections().unwrap();
        for attached in
            triblespace::core::collection::attached_to(&snapshot, fixture.successor.handle())
                .unwrap()
        {
            assert!(
                listed.contains(&attached.handle),
                "A's attachment is discoverable"
            );
        }
        drop(snapshot);
        pile.close().unwrap();
    }
    assert_eq!(fixture.keyed_attaches_by(handle(&b)), 0);
    assert_unread(
        &fixture.search(&fixture.key("b")),
        &fixture,
        "host B before",
    );
    let Err(strict) = fixture.knowledge_as("b").search_hits(NEEDLE, false, false) else {
        panic!("B's strict read must refuse before B's own maintenance");
    };
    assert!(
        strict
            .chain()
            .any(|cause| cause.is::<faculties::storage::IncompleteAttachedRead>()),
        "B's strict read refuses the unread foundation: {strict:#}"
    );

    // B's own first maintenance is not suppressed by A's listing.
    let upkeep = fixture.knowledge_as("b").maintain_keyed().unwrap();
    assert_eq!(upkeep.maintained.len(), 3, "{upkeep:?}");
    assert!(fixture.keyed_attaches_by(handle(&b)) >= 3);
    assert_found(&fixture.search(&fixture.key("b")), &fixture, "host B after");
    assert_found(&fixture.search(&fixture.key("a")), &fixture, "host A still");
}

#[test]
fn read_is_decided_for_the_keyed_signer_before_any_attachment() {
    let fixture = fixture();
    // A has a grant and maintains, so attachments exist in the pile.
    fixture.knowledge_as("a").maintain_keyed().unwrap();
    assert_found(&fixture.search(&fixture.key("a")), &fixture, "host A");

    // C: key resident, no grant. Refused as not admitted, by search and by
    // maintenance, before anything is attached.
    let output = fixture.search(&fixture.key("c"));
    let all = text(&output);
    assert!(!output.ok, "C must be refused: {all}");
    assert!(all.contains("not admitted to READ"), "{all}");
    assert!(!all.contains(&fixture.revision), "{all}");
    let before = fixture.len();
    let refused = fixture.knowledge_as("c").maintain_keyed().unwrap_err();
    assert!(
        format!("{refused:#}").contains("not admitted to READ"),
        "{refused:#}"
    );
    let c = signing_key_file::load_typed(&fixture.key("c")).unwrap();
    assert_eq!(fixture.keyed_attaches_by(handle(&c)), 0);
    assert_eq!(fixture.len(), before, "a refused READ writes nothing");

    // D: key not resident. Undecided: missing evidence, also refused.
    let output = fixture.search(&fixture.key("d"));
    let all = text(&output);
    assert!(!output.ok, "D must be refused: {all}");
    assert!(all.contains("cannot decide READ"), "{all}");
    let d = signing_key_file::load_typed(&fixture.key("d")).unwrap();
    assert!(
        all.contains(&hex::encode(handle(&d).raw)),
        "the missing key is named: {all}"
    );
    assert!(
        !all.contains("not admitted to READ"),
        "undecided is not denied: {all}"
    );
}

#[test]
fn legacy_and_hostless_readers_keep_their_behaviour() {
    let fixture = fixture();
    let legacy_key = fixture.dir.join("legacy.key");
    faculties::storage::initialize_signer(&fixture.pile, Some(&legacy_key)).unwrap();

    // A legacy Ed25519 host on the keyed successor, before and after keyed
    // maintenance: the same answer, without the revision.
    let before = fixture.search(&legacy_key);
    fixture.knowledge_as("a").maintain_keyed().unwrap();
    fixture.knowledge_as("b").maintain_keyed().unwrap();
    let after = fixture.search(&legacy_key);
    assert_eq!(
        text(&before),
        text(&after),
        "keyed attaches change nothing for a legacy host"
    );
    assert!(!after.stdout.contains(&fixture.revision));

    // A hostless reader believes no keyed attachment either.
    let mut pile = Pile::open(&fixture.pile).unwrap();
    let snapshot = pile.snapshot().unwrap();
    let (_, unread) = faculties::storage::stored_facts_read(&snapshot, fixture.successor).unwrap();
    assert!(
        unread.members().any(|node| node.raw == fixture.node.raw),
        "a hostless read leaves the keyed foundation unread"
    );
    drop(snapshot);
    pile.close().unwrap();

    // A typed Ed25519 key file is refused by name, not read as legacy.
    let typed_ed25519 = fixture.dir.join("typed-ed25519.key");
    signing_key_file::init_typed(&typed_ed25519, SCHEME_ED25519).unwrap();
    let output = fixture.search(&typed_ed25519);
    let all = text(&output);
    assert!(!output.ok, "{all}");
    assert!(all.contains("typed Ed25519"), "{all}");
}

#[test]
fn a_legacy_store_keeps_working() {
    let dir = tempfile::tempdir().unwrap();
    let pile = dir.path().join("legacy.pile");
    let key = dir.path().join("legacy.key");
    std::fs::File::create(&pile).unwrap();
    faculties::storage::initialize_signer(&pile, Some(&key)).unwrap();
    let knowledge = Knowledge::new(pile.clone(), Some(key.clone()));
    let created = knowledge
        .create(
            "Legacy witness",
            "= Legacy witness\n\nlegacyneedle\n",
            &[],
            false,
        )
        .unwrap();
    let output = run_mcp_search(
        knowledge::mcp::Knowledge::new(pile, Some(key)),
        "legacyneedle",
    );
    let all = text(&output);
    assert!(output.ok, "{all}");
    assert!(output.stdout.contains(&format!("{created:x}")), "{all}");
}

#[test]
fn a_keyed_seed_by_a_key_the_store_does_not_believe_fails() {
    let fixture = fixture();
    let a = signing_key_file::load_typed(&fixture.key("a")).unwrap();
    let b = signing_key_file::load_typed(&fixture.key("b")).unwrap();
    let pile = Pile::open_as_keyed(&fixture.pile, handle(&a)).unwrap();
    let mut store = triblespace_net::peer::Leech::local(pile);
    let rank9 = faculties::storage::attach_fact_indexes(&mut store, fixture.successor)
        .unwrap()
        .1;
    let error = faculties::storage::runtime()
        .unwrap()
        .block_on(faculties::storage::seed_attached_keyed(
            &mut store, rank9, &b,
        ))
        .unwrap_err();
    assert!(
        format!("{error:#}").contains("seed a keyed attached collection"),
        "{error:#}"
    );
    store.close().unwrap();
    assert_eq!(
        fixture.keyed_attaches_by(handle(&b)),
        0,
        "a refused seed signs no ATTACH"
    );
    assert_eq!(
        fixture.keyed_attaches_by(handle(&a)),
        0,
        "nor under the store's own key"
    );
}

/// Count the opens of `path` while `operation` runs, by an inotify watch on
/// the key file itself: the operating system's count, not the code's account
/// of its own loads. The watch takes closes too, because inotify merges an
/// event identical to the last unread one: six back-to-back opens of a file
/// would read as one IN_OPEN, while open/close pairs alternate and do not.
#[cfg(target_os = "linux")]
fn opens_of<T>(path: &Path, operation: impl FnOnce() -> T) -> (usize, T) {
    use std::os::unix::ffi::OsStrExt;
    let name = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    // SAFETY: plain libc calls on a descriptor this function owns.
    let fd = unsafe { libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC) };
    assert!(
        fd >= 0,
        "inotify_init1: {}",
        std::io::Error::last_os_error()
    );
    let mask = libc::IN_OPEN | libc::IN_CLOSE_NOWRITE | libc::IN_CLOSE_WRITE;
    let watch = unsafe { libc::inotify_add_watch(fd, name.as_ptr(), mask) };
    assert!(
        watch >= 0,
        "inotify_add_watch: {}",
        std::io::Error::last_os_error()
    );
    let value = operation();
    let (mut opens, mut closes) = (0, 0);
    let mut buffer = [0u8; 4096];
    loop {
        let read = unsafe { libc::read(fd, buffer.as_mut_ptr().cast(), buffer.len()) };
        if read <= 0 {
            break;
        }
        let mut offset = 0;
        while offset < read as usize {
            // SAFETY: the kernel wrote whole events into `buffer`.
            let event: libc::inotify_event =
                unsafe { std::ptr::read_unaligned(buffer[offset..].as_ptr().cast()) };
            assert_eq!(
                event.mask & libc::IN_Q_OVERFLOW,
                0,
                "inotify queue overflowed"
            );
            if event.mask & libc::IN_OPEN != 0 {
                opens += 1;
            }
            if event.mask & (libc::IN_CLOSE_NOWRITE | libc::IN_CLOSE_WRITE) != 0 {
                closes += 1;
            }
            offset += std::mem::size_of::<libc::inotify_event>() + event.len as usize;
        }
    }
    unsafe { libc::close(fd) };
    // Overlapping opens could still merge; every open here closes before
    // the next, which equal counts confirm.
    assert_eq!(opens, closes, "{} opens, {} closes", opens, closes);
    (opens, value)
}

/// One ordinary Knowledge view loads its signer once: one open of a legacy
/// key file and one of a typed ML-DSA-44 key file, the same validated signer
/// choosing the path and running the read. A typed Ed25519 key file is opened
/// once and refused by name, never read as legacy.
#[cfg(target_os = "linux")]
#[test]
fn one_view_opens_its_key_file_once() {
    // Legacy: the ordinary fast path, one open as before keyed storage.
    let dir = tempfile::tempdir().unwrap();
    let pile = dir.path().join("legacy.pile");
    let key = dir.path().join("legacy.key");
    std::fs::File::create(&pile).unwrap();
    faculties::storage::initialize_signer(&pile, Some(&key)).unwrap();
    let knowledge = Knowledge::new(pile.clone(), Some(key.clone()));
    knowledge
        .create(
            "Legacy opens",
            "= Legacy opens\n\nopencountneedle\n",
            &[],
            false,
        )
        .unwrap();
    let (legacy, hits) = opens_of(&key, || {
        knowledge.search_hits("opencountneedle", false, false)
    });
    assert_eq!(hits.unwrap().hits.len(), 1);

    // Keyed: one decoded ML-DSA-44 signer for the dispatch and the read.
    let fixture = fixture();
    fixture.knowledge_as("a").maintain_keyed().unwrap();
    let knowledge = fixture.knowledge_as("a");
    let (keyed, hits) = opens_of(&fixture.key("a"), || {
        knowledge.search_hits(NEEDLE, false, false)
    });
    assert_eq!(hits.unwrap().hits.len(), 1);

    // Typed Ed25519: classified by its format, unsupported in this slice.
    let typed_ed25519 = fixture.dir.join("typed-ed25519.key");
    signing_key_file::init_typed(&typed_ed25519, SCHEME_ED25519).unwrap();
    let knowledge = Knowledge::with_storage(
        Storage::new(fixture.pile.clone(), Some(typed_ed25519.clone()))
            .with_collections(fixture.routes()),
    );
    let (ed25519, refused) = opens_of(&typed_ed25519, || {
        knowledge.search_hits(NEEDLE, false, false)
    });
    let Err(refused) = refused else {
        panic!("a typed Ed25519 key file must be refused");
    };
    assert!(
        format!("{refused:#}").contains("typed Ed25519"),
        "{refused:#}"
    );

    eprintln!("key-file opens: legacy {legacy}, keyed {keyed}, typed Ed25519 {ed25519}");
    assert_eq!(
        (legacy, keyed, ed25519),
        (1, 1, 1),
        "key-file opens for one legacy view, one keyed view, one typed Ed25519 refusal"
    );
}
