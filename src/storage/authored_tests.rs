//! The keyed writer on scratch piles with throwaway keys: what a switched
//! node signs, what it refuses to append, what stays readable, and that an
//! unswitched node writes exactly as before.

use super::*;
use crate::storage::Storage;
use std::collections::BTreeSet;
use std::path::PathBuf;
use tempfile::TempDir;
use triblespace::core::collection::{
    CollectionRecord, CollectionRecordSelector, CollectionSnapshotExt, CollectionStoreExt,
};
use triblespace::core::id::Id;
use triblespace::core::metadata;
use triblespace::core::repo::pile::Pile;
use triblespace::core::repo::{KeyedCommitRead, SnapshotSource, StorageClose};
use triblespace::core::signing::SCHEME_ML_DSA_44;
use triblespace::core::signing_key_file;
use triblespace::core::trible::TribleSet;
use triblespace::prelude::*;

const SPAWN: Id = crate::schemas::spawn::DEFAULT_SCOPE_ID;

struct Node {
    _dir: TempDir,
    pile: PathBuf,
    key: PathBuf,
}

/// An unswitched node: a scratch pile and an untyped legacy `self.key`.
fn node() -> Node {
    let dir = tempfile::tempdir().unwrap();
    let pile = dir.path().join("self.pile");
    std::fs::File::create(&pile).unwrap();
    let key = dir.path().join("self.key");
    signing_key_file::init(&key).unwrap();
    Node {
        _dir: dir,
        pile,
        key,
    }
}

impl Node {
    /// The finished switch: the legacy key retained, a typed key in its place.
    fn switch(&self) {
        std::fs::rename(&self.key, self.key.with_file_name(RETIRED_NAME)).unwrap();
        signing_key_file::init_typed(&self.key, SCHEME_ML_DSA_44).unwrap();
    }

    fn storage(&self) -> Storage {
        Storage::new(self.pile.clone(), Some(self.key.clone()))
    }

    fn id(&self) -> NodeId {
        NodeKey::load(&self.pile, Some(&self.key)).unwrap().id()
    }

    /// The legacy and keyed claims the pile holds for `collection`.
    fn claims(&self, collection: CollectionHandle) -> (usize, Vec<KeyedCommit>) {
        let mut pile = Pile::open(&self.pile).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let selection = [CollectionRecordSelector::Collection(collection)]
            .into_iter()
            .collect();
        let legacy =
            triblespace::core::collection::CollectionRead::select_records(&snapshot, &selection)
                .unwrap()
                .into_iter()
                .filter(|record| matches!(record, CollectionRecord::Commit(_)))
                .count();
        let keyed = snapshot.keyed_commits(collection).unwrap();
        drop(snapshot);
        pile.close().unwrap();
        (legacy, keyed)
    }

    /// What a cold reader of the pile admits in `collection`.
    fn facts(&self, collection: CollectionHandle) -> TribleSet {
        let mut pile = Pile::open(&self.pile).unwrap();
        let snapshot = pile.snapshot().unwrap();
        let source = Collection::<SimpleArchive>::open(&snapshot, collection).unwrap();
        let facts = snapshot.collection(source).unwrap().view().unwrap();
        drop(snapshot);
        pile.close().unwrap();
        facts
    }
}

fn row(tag: u8) -> Fragment {
    entity! { metadata::tag: Id::new([tag; 16]).unwrap() }
}

fn tags(facts: &TribleSet) -> BTreeSet<Id> {
    find!(tag: Id, pattern!(facts, [{ metadata::tag: ?tag }])).collect()
}

/// One write through the keyed writer, to the collection `storage` names
/// for Spawn.
fn write(storage: &Storage, fragment: Fragment) -> Result<(CollectionHandle, Commit)> {
    storage.with_authored(|authored, runtime| {
        let node = authored.key().id();
        let collection =
            storage.open_collection_write_as(authored.store(), SPAWN, &node, runtime)?;
        let commit = authored.commit(collection, fragment)?;
        Ok((collection.handle(), commit))
    })
}

fn routed(n: &Node, collection: CollectionHandle) -> Storage {
    n.storage()
        .with_collections([(SPAWN, collection)].into_iter().collect())
}

#[test]
fn an_unswitched_node_writes_exactly_as_the_compatibility_path() {
    let n = node();
    let legacy = match NodeKey::load(&n.pile, Some(&n.key)).unwrap() {
        NodeKey::Legacy(key) => key,
        NodeKey::Keyed(_) => panic!("an untyped self.key is a legacy node"),
    };
    let (collection, commit) = write(&n.storage(), row(1)).unwrap();
    let Commit::Legacy(record) = commit else {
        panic!("an unswitched node signs legacy COMMITs");
    };
    assert_eq!(record.public_key(), legacy.verifying_key().to_inline());

    // The same assertion through the compatibility path is the same record:
    // Ed25519 signing is deterministic, so nothing new is appended.
    n.storage()
        .with_store(|store, signer, runtime| {
            let destination =
                n.storage()
                    .open_collection_write(store, SPAWN, signer.verifying_key(), runtime)?;
            assert_eq!(destination.handle(), collection);
            store.commit(destination, signer, row(1))?;
            Ok(())
        })
        .unwrap();
    let (legacy_claims, keyed) = n.claims(collection);
    assert_eq!(legacy_claims, 1);
    assert!(keyed.is_empty());
}

#[test]
fn a_switched_node_signs_only_keyed_commits_and_a_cold_reader_admits_them() {
    let n = node();
    n.switch();
    let id = n.id();
    let NodeId::Keyed { public, place } = &id else {
        panic!("a typed self.key is a keyed node");
    };
    assert!(place.is_some(), "the retained key names the place");

    let (collection, commit) = write(&n.storage(), row(2)).unwrap();
    let Commit::Keyed(record) = commit else {
        panic!("a switched node never signs a legacy COMMIT");
    };
    assert_eq!(record.public_key(), public.get_handle());
    assert_eq!(
        collection,
        triblespace::core::collection::successor::keyed_private_handle("spawn", public).unwrap(),
        "without routes the node writes its own keyed private collection"
    );

    let (legacy_claims, keyed) = n.claims(collection);
    assert_eq!(legacy_claims, 0, "nothing new is signed with Ed25519");
    assert_eq!(keyed.len(), 1);
    assert!(tags(&n.facts(collection)).contains(&Id::new([2; 16]).unwrap()));

    // A cold reopen reads it back through the keyed READ decision.
    let storage = n.storage();
    let read = storage
        .with_authored(|authored, runtime| {
            let node = authored.key().id();
            let source =
                storage.open_collection_read_as(authored.store(), SPAWN, &node, runtime)?;
            Ok(source.handle())
        })
        .unwrap();
    assert_eq!(read, collection);
}

#[test]
fn a_keyed_write_to_a_legacy_collection_appends_nothing_and_legacy_content_stays_readable() {
    let n = node();
    let (legacy, _) = write(&n.storage(), row(3)).unwrap();
    n.switch();

    let refused = write(&routed(&n, legacy), row(4)).unwrap_err();
    assert!(
        refused.downcast_ref::<KeyedWriteRefused>().is_some(),
        "{refused:#}"
    );
    let (legacy_claims, keyed) = n.claims(legacy);
    assert_eq!((legacy_claims, keyed.len()), (1, 0), "nothing was appended");

    // Read as the node's retained key, the historical subject.
    let storage = routed(&n, legacy);
    storage
        .with_authored(|authored, runtime| {
            let node = authored.key().id();
            storage.open_collection_read_as(authored.store(), SPAWN, &node, runtime)?;
            Ok(())
        })
        .unwrap();
    assert!(tags(&n.facts(legacy)).contains(&Id::new([3; 16]).unwrap()));
}

#[test]
fn another_keys_keyed_collection_admits_no_write_from_this_node() {
    let n = node();
    n.switch();
    let other = Signer::ml_dsa_44_from_seed(&[9; 32]).unwrap();
    let foreign = {
        let mut pile = Pile::open(&n.pile).unwrap();
        let descriptor = triblespace::core::collection::successor::keyed_private_descriptor(
            "spawn",
            &other.public_key(),
        )
        .unwrap();
        let handle = pile
            .register_collection::<SimpleArchive>(descriptor)
            .unwrap()
            .handle();
        pile.close().unwrap();
        handle
    };
    let refused = write(&routed(&n, foreign), row(5)).unwrap_err();
    assert!(
        refused.downcast_ref::<KeyedWriteRefused>().is_some(),
        "{refused:#}"
    );
    assert_eq!(n.claims(foreign), (0, Vec::new()), "nothing was appended");
}

#[test]
fn a_swapped_key_under_the_same_alias_is_refused() {
    let n = node();
    n.switch();
    let pinned = n.storage().with_expected_signer(n.id());
    write(&pinned, row(6)).unwrap();

    // Another typed key at the same path, beside the same retained key.
    std::fs::remove_file(&n.key).unwrap();
    signing_key_file::init_typed(&n.key, SCHEME_ML_DSA_44).unwrap();
    let refused = write(&pinned, row(7)).unwrap_err();
    assert!(
        format!("{refused:#}").contains("signer changed"),
        "{refused:#}"
    );
}

#[test]
fn an_unfinished_switch_is_never_a_typed_only_node() {
    // Legacy self.key beside the prepared next key.
    let n = node();
    signing_key_file::init_typed(&n.key.with_file_name(NEXT_NAME), SCHEME_ML_DSA_44).unwrap();
    assert!(NodeKey::load(&n.pile, Some(&n.key)).is_err());

    // Typed self.key with the next key still present.
    let n = node();
    n.switch();
    signing_key_file::init_typed(&n.key.with_file_name(NEXT_NAME), SCHEME_ML_DSA_44).unwrap();
    assert!(NodeKey::load(&n.pile, Some(&n.key)).is_err());

    // Legacy self.key beside a retained key.
    let n = node();
    signing_key_file::init(&n.key.with_file_name(RETIRED_NAME)).unwrap();
    assert!(NodeKey::load(&n.pile, Some(&n.key)).is_err());

    // A typed-only node is its own state, with no placement name, and it
    // cannot read a legacy collection.
    let n = node();
    let (legacy, _) = write(&n.storage(), row(8)).unwrap();
    n.switch();
    std::fs::remove_file(n.key.with_file_name(RETIRED_NAME)).unwrap();
    let id = n.id();
    assert_eq!(id.place(), None);
    let storage = routed(&n, legacy);
    let refused = storage
        .with_authored(|authored, runtime| {
            storage.open_collection_read_as(authored.store(), SPAWN, &id, runtime)?;
            Ok(())
        })
        .unwrap_err();
    assert!(
        format!("{refused:#}").contains("legacy policy"),
        "{refused:#}"
    );
}

/// A switched node's store believes what the compatibility path (goal
/// 5924d7ad) still signs with the retained key on a legacy collection: its
/// write is indexed by the retained key's own ATTACHes, which the same
/// storage's store believes, so an indexed read finds it. A typed-only node
/// opens H alone.
#[test]
fn a_switched_nodes_store_believes_its_retained_keys_attaches_on_a_legacy_collection() {
    let n = node();
    let (legacy, _) = write(&n.storage(), row(10)).unwrap();
    n.switch();
    let id = n.id();
    let NodeId::Keyed {
        public,
        place: Some(place),
    } = &id
    else {
        panic!("a finished switch keeps the retained key");
    };
    assert_eq!(
        id.host(),
        Host::Switched {
            place: *place,
            handle: public.get_handle(),
        }
    );

    let storage = routed(&n, legacy);
    let unattached = storage
        .with_store(|store, signer, runtime| {
            assert_eq!(signer.verifying_key(), *place);
            let destination =
                storage.open_collection_write(store, SPAWN, signer.verifying_key(), runtime)?;
            store.commit(destination, signer, row(11))?;
            runtime.block_on(crate::storage::ensure_downstream(
                store,
                destination,
                signer,
            ))?;
            let succinct = store.attach(
                destination,
                triblespace::core::collection::succinctarchive_union::simple_to_succinct(),
            )?;
            let snapshot = store
                .snapshot()
                .map_err(|error| anyhow!("freeze the store: {error:?}"))?;
            let lineage = BTreeSet::from([destination.handle(), succinct.handle()]);
            let index = triblespace::core::collection::CoverageRead::index(&snapshot, &lineage)
                .map_err(|error| anyhow!("{error:?}"))?;
            let coverage = index.published();
            let frontier: Vec<_> = coverage.frontier(destination.handle()).collect();
            anyhow::ensure!(
                !frontier.is_empty(),
                "the legacy collection has foundations"
            );
            Ok(frontier
                .into_iter()
                .filter(|node| coverage.attachments(succinct.handle(), *node).is_empty())
                .count())
        })
        .unwrap();
    assert_eq!(
        unattached, 0,
        "every frontier node of the legacy collection is indexed by a believed ATTACH"
    );
    let (legacy_claims, keyed) = n.claims(legacy);
    assert_eq!((legacy_claims, keyed.len()), (2, 0));

    // A typed-only node has no retained key to believe.
    std::fs::remove_file(n.key.with_file_name(RETIRED_NAME)).unwrap();
    let typed_only = n.id();
    let NodeId::Keyed { public, .. } = &typed_only else {
        panic!("a typed self.key is a keyed node");
    };
    assert_eq!(typed_only.host(), Host::Keyed(public.get_handle()));
}

/// READ agrees with the fold on what a keyed successor is: a descriptor
/// whose own policy links a binding tagged as an ML-DSA-44 quorum is one,
/// however malformed the binding, even beside a legacy READ policy naming
/// the retained key; it is decided for H, which nothing admits here, and
/// never read as the retained key. An unlinked tag counts for nothing, and
/// that collection is read as the retained key.
#[test]
fn a_linked_malformed_quorum_binding_is_read_as_a_successor_and_an_unlinked_tag_is_not() {
    use triblespace::core::collection::successor::KIND_ML_DSA_44_QUORUM;
    use triblespace::core::collection::{descriptor, AdmissionPolicy, CollectionPolicy};
    let n = node();
    n.switch();
    let id = n.id();
    let place = id
        .place()
        .expect("a finished switch keeps the retained key");
    let policy = CollectionPolicy::new(
        AdmissionPolicy::direct(place),
        AdmissionPolicy::direct(place),
    );
    let tag = || entity! { metadata::tag: KIND_ML_DSA_44_QUORUM };
    let (malformed, control) = {
        let mut pile = Pile::open(&n.pile).unwrap();
        let linked =
            descriptor::named_with_policies::<SimpleArchive>("spawn", policy.fragment() + tag());
        let unlinked =
            descriptor::named_with_policies::<SimpleArchive>("spawn", policy.fragment()) + tag();
        let malformed = pile
            .register_collection::<SimpleArchive>(linked)
            .unwrap()
            .handle();
        let control = pile
            .register_collection::<SimpleArchive>(unlinked)
            .unwrap()
            .handle();
        pile.close().unwrap();
        (malformed, control)
    };
    let read = |collection| {
        let storage = routed(&n, collection);
        storage.with_authored(|authored, runtime| {
            storage.open_collection_read_as(authored.store(), SPAWN, &id, runtime)?;
            Ok(())
        })
    };
    assert!(
        read(malformed).is_err(),
        "a linked quorum binding was read as the retained key"
    );
    read(control).unwrap();
}

#[cfg(feature = "wemm")]
#[test]
fn frozen_model_read_checks_the_configured_name_and_the_routed_reader() -> Result<()> {
    use crate::schemas::models::COLLECTION_SCOPE_ID as MODELS;
    use crate::storage::{AcquiringReader, KeyedReadRefused};
    let owner = node();
    let other = node();
    owner.switch();
    other.switch();
    let storage = owner.storage();
    let (handle, _) = write(&storage, row(1))?;
    let routed = storage
        .clone()
        .with_collections([(MODELS, handle)].into_iter().collect());
    storage.with_authored(|writer, runtime| {
        let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
        let subject = writer.key().id();
        let err = storage
            .read_selected_in(&reader, &subject, MODELS, handle)
            .unwrap_err();
        assert!(
            err.to_string().contains("not expected faculty collection"),
            "{err:#}"
        );
        // An explicit workspace role may name a different root. It grants no READ.
        let source = routed.read_selected_in(&reader, &subject, MODELS, handle)?;
        assert_eq!(source.handle(), handle);
        let err = routed
            .read_selected_in(&reader, &other.id(), MODELS, handle)
            .unwrap_err();
        assert!(err.downcast_ref::<KeyedReadRefused>().is_some(), "{err:#}");
        Ok(())
    })
}

#[test]
fn retry_after_an_unobserved_success_reuses_the_signed_batch() -> Result<()> {
    let n = node();
    n.switch();
    let mut batch = triblespace::core::collection::PreparedCollectionCommit::from_fragment(row(7));
    let mut attempt = |scope| {
        let storage = n.storage();
        storage.with_authored(|writer, runtime| {
            let id = writer.key().id();
            let root = storage.open_collection_write_as(writer.store(), scope, &id, runtime)?;
            writer.commit_prepared(root, &mut batch)
        })
    };
    let first = attempt(SPAWN)?;
    assert_eq!(first, attempt(SPAWN)?);
    let (legacy, keyed) = n.claims(first.collection());
    assert_eq!((legacy, keyed.len()), (0, 1));
    let other = attempt(crate::schemas::cognition::DEFAULT_SCOPE_ID)?;
    assert_ne!(other.collection(), first.collection());
    assert_eq!(other.data(), first.data());
    assert_eq!(n.claims(other.collection()).1.len(), 1);
    Ok(())
}

#[test]
fn authenticated_runs_share_data_but_sign_distinct_metadata() -> Result<()> {
    use crate::schemas::spawn::spawn as attrs;
    for keyed in [false, true] {
        let n = node();
        if keyed {
            n.switch();
        }
        let (root, baseline) = write(&n.storage(), row(1))?;
        let owner = Storage::shared_local(n.pile.clone(), Some(n.key.clone()));
        let persona = *genid();
        let other = *genid();
        let mut previous = None;
        for run in [*genid(), *genid()] {
            let scoped = owner
                .with_run_scope(persona, run, true)
                .with_collections([(SPAWN, root)].into_iter().collect());
            assert_eq!(owner.run_scope(), None);
            assert_eq!(scoped.clone().run_scope(), Some((persona, run, true)));
            let (_, result) = write(&scoped, row(1))?;
            assert_eq!(baseline.data(), result.data());
            scoped.with_authored(|writer, _| {
                let snap = writer.store().snapshot()?;
                let handle = match result {
                    Commit::Keyed(record) => {
                        record.verify(&snap).unwrap();
                        record.metadata()
                    }
                    Commit::Legacy(record) => {
                        record.verify_strict().unwrap();
                        record.metadata()
                    }
                };
                assert_ne!(previous, Some(handle));
                previous = Some(handle);
                let facts: TribleSet =
                    triblespace::core::repo::BlobStoreGet::get(&snap, handle).unwrap();
                let links: Vec<_> =
                    find!((r:Id,p:Id),pattern!(&facts,[{ ?r @ attrs::persona: ?p }])).collect();
                assert_eq!(links, vec![(run, persona)]);
                Ok(())
            })?;
            let mut forged = row(2);
            forged.describe_with(entity! { ExclusiveId::force_ref(&run) @ attrs::persona: other });
            assert!(write(&scoped, forged)
                .unwrap_err()
                .to_string()
                .contains("attribution"));
            let rebound = scoped.with_run_scope(other, run, true);
            assert_eq!(rebound.run_scope(), Some((persona, run, false)));
        }
        owner.close()?;
        assert_eq!(
            tags(&n.facts(root)),
            BTreeSet::from([Id::new([1; 16]).unwrap()])
        );
    }
    Ok(())
}

#[test]
fn read_only_run_refuses_direct_prepared_and_reborrowed_commits() -> Result<()> {
    for keyed in [false, true] {
        let n = node();
        if keyed {
            n.switch();
        }
        let (root, _) = write(&n.storage(), row(1))?;
        let run = *genid();
        let persona = *genid();
        let storage = routed(&n, root)
            .with_run_scope(persona, run, false)
            .with_run_scope(persona, run, true);
        assert!(write(&storage, row(2))
            .unwrap_err()
            .to_string()
            .contains("read-only"));
        storage.with_authored(|writer, rt| {
            let id = writer.key().id();
            let source = storage.open_collection_read_as(writer.store(), SPAWN, &id, rt)?;
            assert!(writer.preflight_write(source, rt).is_err());
            assert!(writer
                .commit_after(source, row(2), || panic!("no publication callback"))
                .is_err());
            assert!(writer.reborrow().commit(source, row(2)).is_err());
            let mut batch =
                triblespace::core::collection::PreparedCollectionCommit::from_fragment(row(2));
            assert!(writer.commit_prepared(source, &mut batch).is_err());
            if keyed {
                let key = writer.key().clone();
                assert!(Authored::new(writer.store(), &key)
                    .commit(source, row(2))
                    .is_err());
            }
            Ok(())
        })?;
        let (legacy, claims) = n.claims(root);
        assert_eq!(legacy + claims.len(), 1);
    }
    Ok(())
}
