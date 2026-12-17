//! One opened [`Pile`] shared across threads and subsystems inside one owner.
//!
//! Each `Store` operation holds the inner `Mutex<Pile>` only for O(1) snapshot
//! capture, delta refresh, or microsecond append — never across Succinct,
//! Rank9, BM25, or `.await` work, which all run against owned immutable
//! [`PileSnapshot`]s.

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};

use triblespace::core::{
    blob::{BlobEncoding, Bytes, IntoBlob, encodings::UnknownBlob},
    budget::{Budget, Progress},
    capability::{CapabilityProof, keyed::KeyedCapabilityProof},
    collection::{
        CollectionHandle, CollectionRecord, KeyedFoundation,
        held::{HeldStore, HeldWork},
        store::CollectionStore,
    },
    inline::{Inline, InlineEncoding, encodings::hash::Handle},
    repo::{
        BlobStoreGet, BlobStoreList, BlobStorePut, CapabilityProofStore, KeyedAttachStore,
        KeyedCommitStore, KeyedMergeStore, KeyedProofStore, SnapshotSource, SnapshotStep,
        StorageClose, StorageFlush, WantRequest, WantStore,
        async_store::AsyncBlobStoreAcquire,
        pile::{Pile, PileSnapshot, ReadError},
    },
    signing::Signer,
};

/// Cloneable handle to one opened [`Pile`].
///
/// The owner creates one `SharedPile`, hands clones to its workers and
/// borrowed [`super::Storage`] instances, joins all workers and closes
/// borrowed wrappers first, and closes the sole underlying [`Pile`] once via
/// [`StorageClose::close`] (or [`Self::close_for_process_exit`]).
#[derive(Clone)]
pub struct SharedPile(Arc<Mutex<Pile>>);

#[derive(Debug)]
pub enum SharedPileCloseError {
    StillShared { strong_count: usize },
    Poisoned,
    Close(<Pile as StorageClose>::Error),
}

impl fmt::Display for SharedPileCloseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StillShared { strong_count } => write!(
                f,
                "cannot close shared pile while {strong_count} handle(s) remain live"
            ),
            Self::Poisoned => write!(f, "shared pile mutex was poisoned"),
            Self::Close(error) => write!(f, "{error}"),
        }
    }
}

impl std::error::Error for SharedPileCloseError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Close(error) => Some(error),
            Self::StillShared { .. } | Self::Poisoned => None,
        }
    }
}

#[derive(Debug)]
pub struct SharedPileAcquireError {
    operation: &'static str,
    source: Box<dyn std::error::Error + Send + Sync + 'static>,
}

impl SharedPileAcquireError {
    fn new(
        operation: &'static str,
        source: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self {
            operation,
            source: Box::new(source),
        }
    }
}

impl fmt::Display for SharedPileAcquireError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.operation, self.source)
    }
}

impl std::error::Error for SharedPileAcquireError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.source.as_ref())
    }
}

impl SharedPile {
    pub fn new(pile: Pile) -> Self {
        Self(Arc::new(Mutex::new(pile)))
    }

    pub fn refresh(&self) -> Result<(), ReadError> {
        self.0.lock().expect("shared pile mutex poisoned").refresh()
    }

    pub fn refresh_step(&self, budget: Budget) -> Result<Progress, ReadError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .refresh_step(budget)
    }

    pub fn snapshot_step(&self, budget: Budget) -> Result<(PileSnapshot, Progress), ReadError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .snapshot_step(budget)
    }

    pub fn replayed_length(&self) -> u64 {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .replayed_length()
    }

    pub fn strong_count(&self) -> usize {
        Arc::strong_count(&self.0)
    }

    /// Borrow the underlying [`Pile`] for one synchronous local operation.
    /// Never hold this across heavy computation or `.await`. A panicking
    /// callback drops the mutex guard before unwinding so it never poisons the
    /// shared pile for subsequent callers.
    pub fn with_pile<T>(&self, operation: impl FnOnce(&mut Pile) -> T) -> T {
        let mut pile = self.0.lock().expect("shared pile mutex poisoned");
        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| operation(&mut pile)));
        drop(pile);
        match result {
            Ok(value) => value,
            Err(panic) => std::panic::resume_unwind(panic),
        }
    }

    /// Close the sole underlying [`Pile`] via [`Pile::close_for_process_exit`].
    pub fn close_for_process_exit(self) -> Result<(), SharedPileCloseError> {
        match Arc::try_unwrap(self.0) {
            Ok(mutex) => match mutex.into_inner() {
                Ok(pile) => pile
                    .close_for_process_exit()
                    .map_err(SharedPileCloseError::Close),
                Err(_) => Err(SharedPileCloseError::Poisoned),
            },
            Err(arc) => Err(SharedPileCloseError::StillShared {
                strong_count: Arc::strong_count(&arc),
            }),
        }
    }
}

impl SnapshotSource for SharedPile {
    type Snapshot = PileSnapshot;
    type SnapshotError = <Pile as SnapshotSource>::SnapshotError;

    fn snapshot(&mut self) -> Result<Self::Snapshot, Self::SnapshotError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .snapshot()
    }
}

impl SnapshotStep for SharedPile {
    fn snapshot_step(&mut self, budget: Budget) -> Result<(Self::Snapshot, Progress), Self::SnapshotError> {
        SharedPile::snapshot_step(self, budget)
    }
}

impl BlobStorePut for SharedPile {
    type PutError = <Pile as BlobStorePut>::PutError;

    fn put<S, T>(&mut self, item: T) -> Result<Inline<Handle<S>>, Self::PutError>
    where
        S: BlobEncoding + 'static,
        T: IntoBlob<S>,
        Handle<S>: InlineEncoding,
    {
        self.0.lock().expect("shared pile mutex poisoned").put(item)
    }
}

impl CollectionStore for SharedPile {
    type InsertError = <Pile as CollectionStore>::InsertError;

    fn insert(&mut self, record: CollectionRecord) -> Result<(), Self::InsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert(record)
    }
}

impl CapabilityProofStore for SharedPile {
    type InsertError = <Pile as CapabilityProofStore>::InsertError;

    fn insert_proof(&mut self, proof: CapabilityProof) -> Result<(), Self::InsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert_proof(proof)
    }
}

impl KeyedProofStore for SharedPile {
    type KeyedInsertError = <Pile as KeyedProofStore>::KeyedInsertError;

    fn insert_keyed_proof(
        &mut self,
        proof: &KeyedCapabilityProof,
    ) -> Result<(), Self::KeyedInsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert_keyed_proof(proof)
    }
}

impl KeyedCommitStore for SharedPile {
    type KeyedCommitInsertError = <Pile as KeyedCommitStore>::KeyedCommitInsertError;

    fn insert_keyed_foundation(
        &mut self,
        claim: &KeyedFoundation,
    ) -> Result<(), Self::KeyedCommitInsertError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .insert_keyed_foundation(claim)
    }
}

impl KeyedAttachStore for SharedPile {
    type KeyedAttachError = <Pile as KeyedAttachStore>::KeyedAttachError;

    fn attach_keyed(
        &mut self,
        signer: &Signer,
        attached: CollectionHandle,
        node: triblespace::core::collection::CollectionData,
        attachment: triblespace::core::collection::CollectionData,
    ) -> Result<triblespace::core::collection::KeyedAttach, Self::KeyedAttachError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .attach_keyed(signer, attached, node, attachment)
    }
}

impl KeyedMergeStore for SharedPile {
    type KeyedMergeError = <Pile as KeyedMergeStore>::KeyedMergeError;

    fn merge_keyed(
        &mut self,
        signer: &Signer,
        collection: CollectionHandle,
        inputs: [triblespace::core::collection::CollectionData;
            triblespace::core::collection::MERGE_INPUTS],
        result: triblespace::core::collection::CollectionData,
    ) -> Result<triblespace::core::collection::KeyedMerge, Self::KeyedMergeError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .merge_keyed(signer, collection, inputs, result)
    }
}

impl WantStore for SharedPile {
    type WantError = <Pile as WantStore>::WantError;

    fn want(&mut self, request: WantRequest) -> Result<(), Self::WantError> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .want(request)
    }
}

impl HeldStore for SharedPile {
    fn track_held(&mut self, collections: impl IntoIterator<Item = CollectionHandle>) {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .track_held(collections);
    }

    fn note_held(&mut self, collection: CollectionHandle, handle: Inline<Handle<UnknownBlob>>) {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .note_held(collection, handle);
    }

    fn drive_held(&mut self) -> Option<HeldWork> {
        self.0
            .lock()
            .expect("shared pile mutex poisoned")
            .drive_held()
    }
}

impl StorageFlush for SharedPile {
    type Error = <Pile as StorageFlush>::Error;

    fn flush(&mut self) -> Result<(), Self::Error> {
        self.0.lock().expect("shared pile mutex poisoned").flush()
    }
}

impl StorageClose for SharedPile {
    type Error = SharedPileCloseError;

    fn close(self) -> Result<(), Self::Error> {
        match Arc::try_unwrap(self.0) {
            Ok(mutex) => match mutex.into_inner() {
                Ok(pile) => pile.close().map_err(SharedPileCloseError::Close),
                Err(_) => Err(SharedPileCloseError::Poisoned),
            },
            Err(arc) => Err(SharedPileCloseError::StillShared {
                strong_count: Arc::strong_count(&arc),
            }),
        }
    }
}

impl AsyncBlobStoreAcquire for SharedPile {
    type AcquireError = SharedPileAcquireError;

    fn acquire(
        &mut self,
        handle: Inline<Handle<UnknownBlob>>,
    ) -> impl Future<Output = Result<Option<Bytes>, Self::AcquireError>> + Send {
        // Freeze the snapshot under the mutex, then read and validate blob bytes
        // outside the mutex on the owned PileSnapshot.
        let result = (|| {
            let snapshot = self
                .snapshot()
                .map_err(|error| SharedPileAcquireError::new("freeze a local snapshot", error))?;
            if !snapshot
                .contains_blob(handle)
                .map_err(|error| SharedPileAcquireError::new("inspect local residency", error))?
            {
                return Ok(None);
            }
            snapshot
                .get::<Bytes, UnknownBlob>(handle)
                .map(Some)
                .map_err(|error| {
                    SharedPileAcquireError::new("read validated local bytes", error)
                })
        })();
        std::future::ready(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::{Storage, initialize_signer};
    use ed25519_dalek::SigningKey;
    use triblespace::core::{
        collection::{AdmissionPolicy, CollectionPolicy, CollectionSnapshotExt, CollectionStoreExt},
        metadata,
    };
    use triblespace::prelude::*;

    #[test]
    fn shared_pile_retains_the_exact_signed_derived_leaf_once() {
        use triblespace::core::collection::{KeyedDerive, SourceLocator};
        use triblespace::core::repo::KeyedCommitRead;

        let path = tempfile::NamedTempFile::new().unwrap();
        let mut shared = SharedPile::new(Pile::open(path.path()).unwrap());
        let signer = Signer::ml_dsa_44_from_seed(&[81; 32]).unwrap();
        let target = Inline::new([82; 32]);
        let (derive, _, _) = KeyedDerive::sign(
            &signer,
            target,
            SourceLocator::of([83; 32]),
            Inline::new([84; 32]),
        )
        .unwrap();
        let claim = KeyedFoundation::Derive(derive);
        shared.insert_keyed_foundation(&claim).unwrap();
        shared.insert_keyed_foundation(&claim).unwrap();
        let view = shared.snapshot().unwrap();
        assert_eq!(view.keyed_foundations(target).unwrap(), [claim]);
        assert!(view.keyed_commits(target).unwrap().is_empty());
        drop(view);
        shared.close().unwrap();
    }

    #[test]
    fn shared_pile_close_refuses_while_second_handle_is_still_live() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("still-shared.pile");
        std::fs::File::create(&path).unwrap();
        let signer = SigningKey::from_bytes(&[9u8; 32]);
        let pile = Pile::open_as(&path, signer.verifying_key()).unwrap();
        let primary = SharedPile::new(pile);
        let leaked = primary.clone();

        let err = primary.close().unwrap_err();
        assert!(
            matches!(err, SharedPileCloseError::StillShared { strong_count: 2 }),
            "expected StillShared(2), got {err:?}"
        );
        leaked.close().unwrap();
    }

    #[test]
    fn borrowed_storage_shares_pile_without_closing_it_and_refuses_reopen_after_close() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("borrowed.pile");
        let key = dir.path().join("borrowed.key");
        std::fs::File::create(&path).unwrap();
        let signer = initialize_signer(&path, Some(&key)).unwrap();
        let host = signer.verifying_key();

        let mut pile = Pile::open_as(&path, host).unwrap();
        pile.refresh().unwrap();
        let shared_pile = SharedPile::new(pile);

        let borrowed =
            Storage::shared_from_pile(path.clone(), Some(key.clone()), shared_pile.clone(), host);
        let local_borrowed =
            Storage::shared_local_from_pile(path.clone(), Some(key.clone()), shared_pile.clone(), host);

        let source = borrowed
            .with_store(|store, signer, _rt| {
                let col = store.collection(
                    "borrowed-test",
                    CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
                )?;
                let fact = entity! { metadata::name: "visible-in-memory".to_owned() };
                store.commit(col, signer, fact)?;
                Ok(col)
            })
            .unwrap();

        // Second borrowed local storage sees the write immediately on the shared handle.
        let found: Vec<String> = local_borrowed
            .with_store(|store, _signer, _rt| {
                let snap = store.snapshot()?;
                let facts: TribleSet = snap.collection(source)?.view()?;
                let mut out = Vec::new();
                for name in find!(
                    name: Inline<Handle<blobencodings::UTF8String>>,
                    pattern!(&facts, [{ _?e @ metadata::name: ?name }])
                ) {
                    out.push(
                        (*snap)
                            .get::<View<str>, blobencodings::UTF8String>(name)?
                            .as_ref()
                            .to_owned(),
                    );
                }
                Ok(out)
            })
            .unwrap();
        assert_eq!(found, vec!["visible-in-memory"]);

        // Closing borrowed wrappers releases their SharedPile clones without closing the Pile,
        // and refuses any subsequent reopen rather than silently opening a second Pile FD.
        borrowed.close().unwrap();
        local_borrowed.close().unwrap();
        assert!(
            borrowed.with_store(|_s, _k, _rt| Ok(())).is_err(),
            "closed borrowed storage must refuse reopen"
        );
        assert_eq!(shared_pile.strong_count(), 1);
        shared_pile.close().unwrap();
    }
}
