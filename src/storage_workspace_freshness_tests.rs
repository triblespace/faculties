//! Frozen selection and invocation boundaries over disposable local piles.
use super::*;
use crate::schemas::{config::config, workspace as attrs};
use triblespace::core::metadata;
use triblespace::core::repo::pile::PileSnapshot;
use triblespace::prelude::*;

struct Fixture {
    _directory: tempfile::TempDir,
    storage: Storage,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("node.pile");
        let key = directory.path().join("node.key");
        std::fs::File::create(&pile).unwrap();
        initialize_signer(&pile, Some(&key)).unwrap();
        Self {
            _directory: directory,
            storage: Storage::new(pile, Some(key)),
        }
    }

    fn publish(&self, fragment: Fragment) {
        self.storage
            .with_pile(|pile, signer| {
                let collection = crate::collection_names::open(
                    pile,
                    crate::schemas::config::DEFAULT_SCOPE_ID,
                    signer.verifying_key(),
                )?;
                pile.commit(collection, signer, fragment)?;
                Ok(())
            })
            .unwrap();
    }

    fn pin(&self, revision: Id) -> Storage {
        let (workspace, signer) = self
            .storage
            .with_pile(|pile, signer| {
                Ok((
                    crate::workspace::resolve_in(
                        &pile.snapshot()?,
                        signer.verifying_key(),
                        revision,
                    )?
                    .expect("fixture workspace"),
                    signer.verifying_key(),
                ))
            })
            .unwrap();
        self.storage.clone().with_workspace(workspace, signer)
    }
}

fn binding(revision: &ExclusiveId, anchor: Id) -> Fragment {
    entity! { revision @ metadata::tag: attrs::WORKSPACE, config::anchor: anchor,
    attrs::enrolled: true, metadata::name: "Pinned workspace" }
}

#[test]
fn both_operation_entry_points_reject_a_superseded_pin_before_the_callback() {
    for retained in [false, true] {
        let fixture = Fixture::new();
        let original = genid();
        let anchor = genid().id;
        fixture.publish(binding(&original, anchor));
        let pin = fixture.pin(original.id);
        let pin = if retained { pin.retained() } else { pin };
        pin.with_store(|_, _, _| Ok(())).unwrap();
        pin.with_pile(|_, _| Ok(())).unwrap();
        if retained {
            assert_eq!(pin.try_with_store(|_, _, _| Ok(())).unwrap(), Some(()));
        }
        let next = genid();
        fixture.publish(
            binding(&next, anchor) + entity! { &next @ metadata::supersedes: original.id },
        );
        assert!(pin
            .with_store(|_, _, _| -> Result<()> { panic!("stale store invocation admitted") })
            .is_err());
        assert!(pin
            .with_pile(|_, _| -> Result<()> { panic!("stale pile invocation admitted") })
            .is_err());
        if retained {
            assert!(pin
                .try_with_store(|_, _, _| -> Result<()> {
                    panic!("stale nonblocking invocation admitted")
                })
                .is_err());
        }
        assert_eq!(pin.selected_workspace().unwrap().id, original.id);
        assert!(pin.collection_routes().unwrap().is_empty());
        pin.close().unwrap();
    }
}

#[test]
fn an_admitted_operation_finishes_but_the_next_borrowed_boundary_refuses_withdrawal() {
    let fixture = Fixture::new();
    let revision = genid();
    let anchor = genid().id;
    fixture.publish(binding(&revision, anchor));
    let pin = fixture.pin(revision.id).retained();
    pin.with_store(|store, signer, _| {
        let before = store.snapshot()?;
        pin.validate_workspace_in(&before)?;
        let config_collection = crate::collection_names::open(
            store,
            crate::schemas::config::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )?;
        store.commit(
            config_collection,
            signer,
            entity! {
                metadata::tag: attrs::WORKSPACE, config::anchor: anchor,
                attrs::enrolled: false, metadata::supersedes: revision.id,
            },
        )?;
        // A frozen observation remains valid in its own frame. Validating a
        // later frame uses this borrowed owner, not a nested Storage lease.
        pin.validate_workspace_in(&before)?;
        assert!(pin.validate_workspace_at(store).is_err());
        Ok(())
    })
    .unwrap();
    assert!(pin
        .with_store(|_, _, _| -> Result<()> { panic!("withdrawn invocation admitted") })
        .is_err());
    assert_eq!(pin.selected_workspace().unwrap().id, revision.id);
    pin.close().unwrap();
}

#[test]
fn annotations_that_change_the_binding_do_not_mutate_the_frozen_routes() {
    let fixture = Fixture::new();
    let revision = genid();
    fixture.publish(binding(&revision, genid().id));
    let pin = fixture.pin(revision.id);
    let route = entity! { config::anchor: crate::schemas::wiki::DEFAULT_SCOPE_ID,
    config::selects: CollectionHandle::new([7; 32]) };
    fixture.publish(entity! { &revision @ attrs::workspace_route*: route });
    let error = pin.with_pile(|_, _| Ok(())).unwrap_err();
    assert!(
        error.to_string().contains("changed or is unavailable"),
        "{error:#}"
    );
    assert!(pin.collection_routes().unwrap().is_empty());
    assert!(pin
        .collection_handle(crate::schemas::wiki::DEFAULT_SCOPE_ID)
        .is_err());
}

#[test]
fn concurrent_configuration_is_an_error_not_a_choice_of_another_revision() {
    let fixture = Fixture::new();
    let revision = genid();
    let anchor = genid().id;
    fixture.publish(binding(&revision, anchor));
    let pin = fixture.pin(revision.id);
    fixture.publish(binding(&genid(), anchor));
    let error = pin.with_pile(|_, _| Ok(())).unwrap_err();
    assert!(format!("{error:#}").contains("concurrent revisions"));
    assert_eq!(pin.selected_workspace().unwrap().id, revision.id);
}

#[test]
fn unchanged_binding_and_irrelevant_annotations_keep_the_pin_and_identity() {
    let fixture = Fixture::new();
    let revision = genid();
    fixture.publish(binding(&revision, genid().id));
    let pin = fixture.pin(revision.id);
    fixture.publish(entity! { &revision @ metadata::description: "not part of routing" });
    pin.with_pile(|pile, signer| {
        pin.validate_workspace_at(pile)?;
        // The pin is bound to the node identity: the same workspace pinned
        // to another node resolves in that node's configuration, and fails.
        let wrong = SigningKey::from_bytes(&[86; 32]).verifying_key();
        let elsewhere = pin.clone().with_expected_signer(wrong);
        assert!(elsewhere.validate_workspace_in(&pile.snapshot()?).is_err());
        let _ = signer;
        Ok(())
    })
    .unwrap();
    let retained = pin.clone().retained();
    assert_eq!(retained.selected_workspace(), pin.selected_workspace());
    assert_eq!(retained.collection_routes(), pin.collection_routes());
    retained.with_store(|_, _, _| Ok(())).unwrap();
    retained.close().unwrap();
}

#[test]
fn unpinned_storage_adds_no_snapshot_or_configuration_policy() {
    struct Unobserved;
    impl SnapshotSource for Unobserved {
        type Snapshot = PileSnapshot;
        type SnapshotError = std::io::Error;
        fn snapshot(&mut self) -> std::io::Result<Self::Snapshot> {
            panic!("unselected legacy operations must not pay for workspace snapshots")
        }
    }
    let storage = Storage::new(PathBuf::new(), None);
    storage.validate_workspace_at(&mut Unobserved).unwrap();
    storage
        .with_collections(BTreeMap::new())
        .validate_workspace_at(&mut Unobserved)
        .unwrap();
}

#[test]
fn borrowed_reads_recheck_a_pin_when_its_observed_config_changes() {
    let fixture = Fixture::new();
    let original = genid();
    let anchor = genid().id;
    fixture.publish(binding(&original, anchor));
    let pin = fixture.pin(original.id).retained();
    {
        let (mut reader, _, _runtime) = BorrowedStore::open(
            pin.clone(),
            triblespace::core::repo::async_store::AcquiringReadControl::new(None),
            Arc::new(std::sync::atomic::AtomicBool::new(false)),
        )
        .unwrap();
        reader.snapshot().unwrap();
        reader.snapshot().unwrap();
        fixture.publish(entity! { &original @ metadata::description: "unchanged routes" });
        reader.snapshot().unwrap();
        let next = genid();
        fixture.publish(
            binding(&next, anchor) + entity! { &next @ metadata::supersedes: original.id },
        );
        let err = reader.snapshot().err().expect("obsolete pin was admitted");
        assert!(
            err.to_string().contains("changed or is unavailable"),
            "{err}"
        );
    }
    pin.close().unwrap();
}

#[test]
fn checked_workspace_reuses_and_rejects_different_pin_or_withdrawal() {
    let fixture = Fixture::new();
    let rev_a = genid();
    let anchor_a = genid().id;
    let rev_b = genid();
    let anchor_b = genid().id;
    fixture.publish(binding(&rev_a, anchor_a));
    fixture.publish(binding(&rev_b, anchor_b));
    let pin_a = fixture.pin(rev_a.id).retained();
    let pin_b = fixture.pin(rev_b.id).retained();

    pin_a
        .with_store(|store, signer, _| {
            let mut checked = None;
            pin_a.validate_workspace_checked(store, signer.verifying_key(), &mut checked)?;
            assert_eq!(checked.as_ref().unwrap().validations, 1);

            // Repeated check on unchanged store reuses CheckedWorkspace.
            pin_a.validate_workspace_checked(store, signer.verifying_key(), &mut checked)?;
            assert_eq!(checked.as_ref().unwrap().validations, 1);

            // Different pinned workspace on the same signer misses and re-validates.
            pin_b.validate_workspace_checked(store, signer.verifying_key(), &mut checked)?;
            assert_eq!(checked.as_ref().unwrap().validations, 2);

            // Re-pin A, then withdraw A in Config without touching any other collection.
            pin_a.validate_workspace_checked(store, signer.verifying_key(), &mut checked)?;
            assert_eq!(checked.as_ref().unwrap().validations, 3);
            let config_collection = crate::collection_names::open(
                store,
                crate::schemas::config::DEFAULT_SCOPE_ID,
                signer.verifying_key(),
            )?;
            store.commit(
                config_collection,
                signer,
                entity! {
                    metadata::tag: attrs::WORKSPACE, config::anchor: anchor_a,
                    attrs::enrolled: false, metadata::supersedes: rev_a.id,
                },
            )?;
            assert!(pin_a
                .validate_workspace_checked(store, signer.verifying_key(), &mut checked)
                .is_err());
            assert!(checked.is_none());
            Ok(())
        })
        .unwrap();
    pin_a.close().unwrap();
    pin_b.close().unwrap();
}

#[test]
fn scope_watch_reuses_unchanged_and_invalidates_on_record_signer_or_clear() {
    let fixture = Fixture::new();
    let retained = fixture.storage.clone().retained();
    retained
        .with_store(|store, signer, _| {
            let key = signer.verifying_key();
            let other = SigningKey::from_bytes(&[99; 32]).verifying_key();
            let col = crate::collection_names::open(
                store,
                crate::schemas::config::DEFAULT_SCOPE_ID,
                key,
            )?;
            let mut watch = ScopeWatch::default();
            let s0 = store.snapshot()?;
            assert!(!watch.is_unchanged(&s0, key));

            let observed0 =
                triblespace::core::collection::observed_store::ObservedStore::new(s0.clone());
            let _ = observed0.collection(col)?;
            watch.record_dependencies(s0.clone(), key, observed0.dependencies());
            let s1 = store.snapshot()?;
            assert!(watch.is_unchanged(&s1, key));
            assert_eq!(watch.hits, 1);
            // Wrong signer misses without incrementing hits.
            assert!(!watch.is_unchanged(&s1, other));
            assert_eq!(watch.hits, 1);

            // An unrelated blob written elsewhere in the pile must NOT invalidate.
            store.put::<triblespace::core::blob::encodings::UnknownBlob, _>(
                triblespace::core::blob::Blob::new(anybytes::Bytes::from_source(
                    b"unrelated-scope-watch-blob".to_vec(),
                )),
            )?;
            let s_unrelated = store.snapshot()?;
            assert!(watch.is_unchanged(&s_unrelated, key));
            assert_eq!(watch.hits, 2);

            // Committing to the watched collection invalidates the watch.
            store.commit(
                col,
                signer,
                entity! { metadata::description: "watch-invalidator" },
            )?;
            let s2 = store.snapshot()?;
            assert!(!watch.is_unchanged(&s2, key));

            // Re-anchoring restores hits; clear() forces a miss.
            let observed2 =
                triblespace::core::collection::observed_store::ObservedStore::new(s2.clone());
            let _ = observed2.collection(col)?;
            watch.record_dependencies(s2, key, observed2.dependencies());
            let s3 = store.snapshot()?;
            assert!(watch.is_unchanged(&s3, key));
            assert_eq!(watch.hits, 3);
            watch.clear();
            assert!(!watch.is_unchanged(&s3, key));
            Ok(())
        })
        .unwrap();
    retained.close().unwrap();
}

#[test]
fn edit_between_admission_and_write_never_redirects_the_write() -> Result<()> {
    let f = Fixture::new();
    let first = genid();
    let next = genid();
    let anchor = genid().id;
    let role = crate::schemas::compass::DEFAULT_SCOPE_ID;
    let (a, b) = f.storage.with_pile(|pile, signer| {
        let key = signer.verifying_key();
        Ok((
            crate::collection_names::open(pile, role, key)?,
            crate::collection_names::open(pile, crate::schemas::wiki::DEFAULT_SCOPE_ID, key)?,
        ))
    })?;
    assert_ne!(a.handle(), b.handle());
    let routed = |revision: &ExclusiveId, root: CollectionHandle| {
        let route = entity! { config::anchor: role, config::selects: root };
        binding(revision, anchor) + entity! { revision @ attrs::workspace_route*: route }
    };
    f.publish(routed(&first, a.handle()));
    let pin = f.pin(first.id).retained();
    let marker = genid();
    pin.with_store(|store, signer, _| {
        let snapshot = store.snapshot()?;
        let key = signer.verifying_key();
        let config =
            crate::collection_names::open(store, crate::schemas::config::DEFAULT_SCOPE_ID, key)?;
        store.commit(
            config,
            signer,
            routed(&next, b.handle()) + entity! { &next @ metadata::supersedes: first.id },
        )?;
        pin.validate_workspace_in(&snapshot)?;
        let destination = crate::collection_names::open_workspace_write_in(
            &snapshot,
            key,
            pin.collection_handle(role)?.unwrap(),
        )?;
        store.commit(
            destination,
            signer,
            entity! { &marker @ metadata::name: "written after edit" },
        )?;
        Ok(())
    })?;
    let error = pin
        .with_store(|_, _, _| -> Result<()> { panic!("superseded pin admitted") })
        .unwrap_err();
    assert!(
        error.to_string().contains("changed or is unavailable"),
        "{error:#}"
    );
    pin.close()?;
    let replacement = f.pin(next.id);
    assert_eq!(replacement.collection_handle(role)?, Some(b.handle()));
    replacement.with_pile(|pile, _| {
        let snapshot = pile.snapshot()?;
        for (root, expected) in [(a, true), (b, false)] {
            let facts: TribleSet = snapshot.collection(root)?.view()?;
            let id = marker.id;
            assert_eq!(
                exists!(pattern!(&facts, [{ id @ metadata::name: _?text }])),
                expected
            );
        }
        Ok(())
    })
}

#[test]
fn pinned_storage_borrows_the_workspace_routes() {
    let f = Fixture::new();
    let revision = genid();
    f.publish(binding(&revision, genid().id));
    let pin = f.pin(revision.id);
    assert!(std::ptr::eq(
        pin.collection_routes().unwrap(),
        &pin.selected_workspace().unwrap().routes
    ));
}
