//! A pend at [`Spawn::spawn`]'s first read, of the spawner's persona, comes
//! back typed as pending before the call wrote anything, with the original
//! cause kept. A recurring caller may ask again on exactly that error. Any
//! later read keeps its own error, the label included.
use super::*;
use crate::schemas::relations::DEFAULT_SCOPE_ID as RELATIONS_SCOPE;
use crate::spawn::declaration::AFTER_PERSONA_READ;
use crate::spawn::{DeclareWish, OccurrenceWish, PendingBeforeWrite, PlaceWish, SpawnRequest};
use crate::storage::residual_fixture::{strand_in, unrelated_fragment};
use crate::storage::IncompleteAttachedRead;
use triblespace::core::repo::BlobStorePut;

fn slot_request(spawner: &str, name: &str, slot: &str) -> SpawnRequest {
    SpawnRequest {
        brief: Some(format!("Recurring brief of {name}.")),
        name: Some(name.to_owned()),
        place: PlaceWish::Here,
        declare: DeclareWish::default(),
        spawner: spawner.to_owned(),
        occurrence: Some(OccurrenceWish {
            slot: slot.to_owned(),
            workdir: None,
            reason: None,
        }),
    }
}

/// The bytes of a commit stranded with [`strand_in`] arrive: everything
/// the same commit carries (its facts, metadata and attachments), as a
/// sync would bring them.
pub(super) fn bytes_arrive(storage: &Storage, scope: Id, late: &Fragment) {
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::repo::memoryrepo::MemoryRepo;
    use triblespace::core::repo::{BlobStoreGet, BlobStoreList, SnapshotSource};
    storage
        .with_pile(|pile, signer| {
            let source = storage.open_collection_local(pile, scope, signer.verifying_key())?;
            let mut elsewhere = MemoryRepo::default();
            elsewhere.commit(source, signer, late.clone())?;
            let carried = elsewhere.snapshot().unwrap();
            for blob in carried.blobs() {
                let handle = blob.unwrap().handle;
                pile.put::<UnknownBlob, _>(carried.get::<anybytes::Bytes, _>(handle).unwrap())?;
            }
            Ok(())
        })
        .unwrap();
}

/// A Relations write, which maintains the Relations views first.
fn maintained_past(storage: &Storage, label: &str) {
    Relations::with_storage(storage.clone())
        .add(
            ProfileInput {
                label: label.to_owned(),
                ..Default::default()
            },
            None,
            &[],
        )
        .unwrap();
}

fn pile_bytes(f: &Fixture) -> u64 {
    std::fs::metadata(f.directory.path().join("spawn.pile"))
        .unwrap()
        .len()
}

fn attested(error: &anyhow::Error) -> bool {
    error.downcast_ref::<PendingBeforeWrite>().is_some()
}

fn pending(error: &anyhow::Error) -> bool {
    error.downcast_ref::<IncompleteAttachedRead>().is_some()
}

#[test]
fn a_pending_persona_read_is_attested_before_this_spawn_wrote_anything() {
    let f = fixture();
    f.existing_named("Recurring brief of steady.", "steady");
    // A person record arrives ahead of its bytes, and a Relations write
    // maintains the views past it, as other traffic does on a host (a read
    // never maintains).
    let (late, _, _) = crate::relations::person_fragment(
        triblespace::prelude::genid().id,
        ProfileInput {
            label: "agent-late".to_owned(),
            ..Default::default()
        },
    )
    .unwrap();
    let away = strand_in(&f.storage, RELATIONS_SCOPE, late.clone());
    maintained_past(&f.storage, "agent-other");
    let before = pile_bytes(&f);

    let error = f
        .spawn
        .spawn(&slot_request("agent-cc", "steady", "first"))
        .unwrap_err();
    assert!(attested(&error), "{error:#}");
    assert!(pending(&error), "the typed cause is kept: {error:#}");
    let shown = format!("{error:#}");
    assert!(
        shown.starts_with("pending before this call wrote anything (reading the spawner's persona): read Relations Rank9 projection: cannot read 1 selected foundation(s)"),
        "{shown}"
    );
    assert!(shown.contains(&away), "{shown}");
    assert_eq!(pile_bytes(&f), before, "the refused spawn wrote nothing");

    // The bytes arriving alone doesn't change the answer: a read never
    // maintains, so the views still select the foundation as unread.
    bytes_arrive(&f.storage, RELATIONS_SCOPE, &late);
    let before = pile_bytes(&f);
    let error = f
        .spawn
        .spawn(&slot_request("agent-cc", "steady", "first"))
        .unwrap_err();
    assert!(attested(&error), "{error:#}");
    assert_eq!(pile_bytes(&f), before, "the refused spawn wrote nothing");

    // Once a write has maintained the views past them, the same spawn asked
    // again writes its occurrence, once.
    maintained_past(&f.storage, "agent-third");
    let spawned = f
        .spawn
        .spawn(&slot_request("agent-cc", "steady", "first"))
        .unwrap();
    let submitted = spawned.submitted.unwrap();
    assert!(!submitted.already, "the refused call submitted nothing");
    let occurrences = f.spawn.occurrences(spawned.zooid).unwrap();
    assert_eq!(occurrences.len(), 1, "{occurrences:?}");
    assert_eq!(occurrences[0].id, submitted.occurrence);
}

#[test]
fn a_pend_after_the_persona_read_carries_no_attestation() {
    let f = fixture();
    f.existing_named("Recurring brief of steady.", "steady");
    let storage = f.storage.clone();
    // A Spawn record arrives ahead of its bytes once the persona is read:
    // Spawn's next read pends.
    AFTER_PERSONA_READ.with(|seam| {
        *seam.borrow_mut() = Some(Box::new(move || {
            strand_in(&storage, DEFAULT_SCOPE_ID, unrelated_fragment());
        }))
    });

    let error = f
        .spawn
        .spawn(&slot_request("agent-cc", "steady", "first"))
        .unwrap_err();
    assert!(pending(&error), "{error:#}");
    assert!(!attested(&error), "{error:#}");
    assert!(
        !format!("{error:#}").contains("pending before this call wrote anything"),
        "{error:#}"
    );
}

#[test]
fn a_persona_that_is_not_there_is_not_attested() {
    let f = fixture();
    let error = f
        .spawn
        .spawn(&slot_request("nobody-here", "steady", "first"))
        .unwrap_err();
    assert!(!attested(&error), "{error:#}");
    assert!(!pending(&error), "{error:#}");
    assert_eq!(format!("{error:#}"), "no persona matches nobody-here");
}

#[test]
fn previous_context_archived_preserves_typed_incomplete_read() {
    let f = fixture();
    let launched = f.spawn.run(&f.request("Check archived error type.")).unwrap();
    let person = f.persona(&launched.name).unwrap().person;
    let away = strand_in(&f.storage, DEFAULT_SCOPE_ID, unrelated_fragment());

    let error = f
        .spawn
        .previous_context_archived(person)
        .expect_err("stranded Spawn foundation must preserve typed IncompleteAttachedRead");
    assert!(pending(&error), "{error:#}");
    let shown = format!("{error:#}");
    assert!(shown.contains("reading its previous context failed"), "{shown}");
    assert!(shown.contains(&away), "{shown}");
}

#[test]
fn commit_realise_and_next_attest_prewrite_incomplete_without_writing_or_messaging() {
    use super::super::parent::{ChildExit, Commit, LaunchRequest};
    use crate::spawn::RealiseRequest;

    let f = fixture();
    let parent = f.relaunch(|launch| launch.parent_owned = true);
    let workdir = f.directory.path().to_path_buf();
    let spawned = parent
        .spawn(&SpawnRequest {
            brief: Some("Parent-owned prewrite check.".to_owned()),
            name: None,
            place: PlaceWish::Here,
            declare: DeclareWish::default(),
            spawner: "agent-cc".to_owned(),
            occurrence: None,
        })
        .unwrap();

    // 1. Stranded Spawn foundation before LaunchRequest::Realise -> attested, zero writes.
    let late_realise = unrelated_fragment();
    let away_realise = strand_in(&f.storage, DEFAULT_SCOPE_ID, late_realise.clone());
    let before = pile_bytes(&f);
    let err = parent
        .commit(&LaunchRequest::Realise(RealiseRequest {
            name: spawned.name.clone(),
            declaration: Some(spawned.declaration()),
            workdir: Some(workdir.clone()),
            workdir_root: None,
            provider: Some(Provider::Codex),
            effort: None,
            spawner: None,
            cover: CoverWish::default(),
            first_only: true,
            resident: false,
            occurrence: None,
        }))
        .unwrap_err();
    assert!(attested(&err), "{err:#}");
    assert!(pending(&err), "{err:#}");
    assert!(format!("{err:#}").contains(&away_realise), "{err:#}");
    assert_eq!(pile_bytes(&f), before, "pre-write Realise pend wrote nothing");

    // Let the stranded bytes arrive and maintain Spawn Rank9, then commit the first run.
    bytes_arrive(&f.storage, DEFAULT_SCOPE_ID, &late_realise);
    f.storage
        .with_authored(|writer, runtime| {
            let node = writer.key().id();
            let root = f
                .storage
                .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
            let _ = writer.prepare_fact_indexes(
                root,
                triblespace::core::budget::Budget::SourceBytes(1 << 20),
            )?;
            writer.store().flush()?;
            Ok(())
        })
        .unwrap();
    let committed = parent
        .commit(&LaunchRequest::Realise(RealiseRequest {
            name: spawned.name.clone(),
            declaration: Some(spawned.declaration()),
            workdir: Some(workdir),
            workdir_root: None,
            provider: Some(Provider::Codex),
            effort: None,
            spawner: None,
            cover: CoverWish::default(),
            first_only: true,
            resident: false,
            occurrence: None,
        }))
        .unwrap();
    let Commit::Committed(launched) = committed else {
        panic!("expected committed first run");
    };
    let _ = parent
        .finish(&spawned.name, launched.run, ChildExit::Lost)
        .unwrap();

    // 2. Stranded Spawn foundation before LaunchRequest::Next -> attested, zero writes,
    // and NO failure message published to the spawner before caller retries.
    let late_next = entity! { metadata::name: "stranded-before-next" };
    let away_next = strand_in(&f.storage, DEFAULT_SCOPE_ID, late_next.clone());
    let before_next = pile_bytes(&f);
    let err = parent
        .commit(&LaunchRequest::Next {
            name: spawned.name.clone(),
            after: launched.run,
        })
        .unwrap_err();
    assert!(attested(&err), "{err:#}");
    assert!(pending(&err), "{err:#}");
    assert!(format!("{err:#}").contains(&away_next), "{err:#}");
    assert_eq!(
        pile_bytes(&f),
        before_next,
        "pre-write Next pend must not write or spam a failure Message"
    );

    // Negative control: once wrote == true, attest_prewrite_incomplete never marks PendingBeforeWrite.
    let raw_incomplete = anyhow::Error::new(IncompleteAttachedRead {
        unread: err
            .downcast_ref::<IncompleteAttachedRead>()
            .unwrap()
            .unread
            .clone(),
    });
    let post_write = crate::spawn::declaration::attest_prewrite_incomplete(
        raw_incomplete,
        true,
        "post-write check",
    );
    assert!(pending(&post_write));
    assert!(!attested(&post_write));

    // After bytes arrive and Rank9 prepares, LaunchRequest::Next commits cleanly.
    bytes_arrive(&f.storage, DEFAULT_SCOPE_ID, &late_next);
    f.storage
        .with_authored(|writer, runtime| {
            let node = writer.key().id();
            let root = f
                .storage
                .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
            let _ = writer.prepare_fact_indexes(
                root,
                triblespace::core::budget::Budget::SourceBytes(1 << 20),
            )?;
            writer.store().flush()?;
            Ok(())
        })
        .unwrap();
    let next = parent
        .commit(&LaunchRequest::Next {
            name: spawned.name.clone(),
            after: launched.run,
        })
        .unwrap();
    assert!(matches!(next, Commit::Committed(_)));
}
