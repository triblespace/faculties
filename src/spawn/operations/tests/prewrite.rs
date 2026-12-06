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

/// The bytes of a commit stranded with [`strand_in`] arrive.
fn bytes_arrive(storage: &Storage, late: &Fragment) {
    storage
        .with_pile(|pile, _| {
            pile.put::<blobencodings::SimpleArchive, _>(late.facts().clone())?;
            pile.put::<blobencodings::SimpleArchive, _>(TribleSet::new())?;
            Ok(())
        })
        .unwrap();
}

/// A Relations write, which maintains the Relations views first.
fn maintained_past(storage: &Storage) {
    Relations::with_storage(storage.clone())
        .add(
            ProfileInput {
                label: "agent-other".to_owned(),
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
    maintained_past(&f.storage);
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

    // Asked again once the bytes are here, the same spawn writes its
    // occurrence, once.
    bytes_arrive(&f.storage, &late);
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
