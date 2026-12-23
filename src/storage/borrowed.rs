//! A call borrows the application's existing store only for synchronous local
//! operations. Exact-byte acquisition uses its snapshot reader outside that
//! borrow. This owns neither a second peer nor a second set of indexes.

use super::*;
use anybytes::Bytes;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use triblespace::core::blob::{BlobEncoding, IntoBlob};
use triblespace::core::capability::CapabilityProof;
use triblespace::core::collection::CollectionStore;
use triblespace::core::inline::Inline;
use triblespace::core::repo::async_store::{AcquiringReadControl, AsyncBlobStoreGet};
use triblespace::core::repo::{BlobStorePut, CapabilityProofStore};

/// The existing Orient state machine also needs explicitly resident-only
/// health upkeep. That operation stays on the same Pile, with no network
/// await inside its short borrow.
pub(crate) trait FacultyAccess:
    Store + SnapshotSource<Snapshot = FacultySnapshot> + AsyncBlobStoreAcquire + Send
{
    fn with_local<T>(&mut self, operation: impl FnOnce(&mut Pile) -> Result<T>) -> Result<T>;

    fn read_control(&self) -> Option<AcquiringReadControl> {
        None
    }

    #[cfg(test)]
    fn before_orient_rank9_registration(&self, _label: &'static str) -> Result<()> {
        Ok(())
    }

    #[cfg(test)]
    fn before_orient_status_registration(&self) -> Result<()> {
        Ok(())
    }

    #[cfg(test)]
    fn before_orient_maintenance(
        &self,
        _label: &'static str,
        _projection: &'static str,
    ) -> Result<()> {
        Ok(())
    }
}

impl FacultyAccess for FacultyStore {
    fn with_local<T>(&mut self, operation: impl FnOnce(&mut Pile) -> Result<T>) -> Result<T> {
        let shared = self.store().clone();
        shared.with_pile(operation)
    }
}

/// A validation belongs to one exact revision and frozen read set; the
/// node key is checked on every entry. A new borrow takes a fresh snapshot. Reuse
/// only when every store lookup behind the original validation is unchanged.
pub(crate) struct CheckedWorkspace {
    workspace: Arc<crate::workspace::Workspace>,
    host: Host,
    snapshot: FacultySnapshot,
    dependencies: triblespace::core::repo::StoreDependencies,
    #[cfg(test)]
    pub(crate) validations: usize,
}

impl CheckedWorkspace {
    pub(crate) fn validate(
        previous: &mut Option<Self>,
        storage: &Storage,
        snapshot: FacultySnapshot,
        host: Host,
    ) -> Result<()> {
        use triblespace::core::{collection::observed_store::ObservedStore, repo::StoreSnapshot};
        let Some(Selection::Pinned(workspace)) = &storage.selection else {
            *previous = None;
            return Ok(());
        };
        if let Some(old) = previous.as_mut() {
            if Arc::ptr_eq(&old.workspace, workspace)
                && old.host == host
                && storage.expected_node.as_ref().map(NodeId::host) == Some(host)
                && snapshot
                    .changes_for(&old.snapshot, &old.dependencies)
                    .is_empty()
            {
                old.snapshot = snapshot;
                return Ok(());
            }
        }
        #[cfg(test)]
        let prev_validations = previous.as_ref().map_or(0, |old| old.validations);
        *previous = None;
        let observed = ObservedStore::new(snapshot);
        storage.validate_workspace_in(&observed)?;
        *previous = Some(Self {
            workspace: workspace.clone(),
            host,
            dependencies: observed.dependencies(),
            snapshot: observed.into_inner(),
            #[cfg(test)]
            validations: prev_validations + 1,
        });
        Ok(())
    }
}

/// Each operation uses the original Storage owner. The cached snapshot
/// only validates dependencies. Reads always use a fresh view.
pub(crate) struct BorrowedStore {
    storage: Storage,
    checked: Option<CheckedWorkspace>,
    /// The node every borrow runs as, read once at [`Self::open`].
    host: Host,
    control: AcquiringReadControl,
    prepared: Arc<AtomicBool>,
    runtime: Arc<tokio::runtime::Runtime>,
    remote: bool,
    #[cfg(test)]
    pub(crate) registration: Option<registration_test::Rendezvous>,
    /// Borrows until the call cancels itself, for a deterministic
    /// interruption at each store operation of one step.
    #[cfg(test)]
    pub(crate) cancel_in: Option<std::sync::atomic::AtomicUsize>,
}

#[derive(Debug)]
pub(crate) struct BorrowError(anyhow::Error);

#[cfg(test)]
impl BorrowError {
    /// Classifier fixture only; does not simulate a failed store operation.
    pub(crate) fn for_classification_test(cause: anyhow::Error) -> Self {
        Self(cause)
    }
}

impl std::fmt::Display for BorrowError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for BorrowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.0.as_ref())
    }
}

impl BorrowedStore {
    pub(crate) fn open(
        storage: Storage,
        control: AcquiringReadControl,
        prepared: Arc<AtomicBool>,
    ) -> Result<(Self, NodeKey, Arc<tokio::runtime::Runtime>)> {
        let mut checked = None;
        // The signer is read once here and held: every later borrow uses it.
        let key = storage.node_key()?;
        let host = key.id().host();
        let remote = borrow(&storage, &mut checked, host, &control, |store| {
            Ok(store.acquires_remotely())
        })?;
        // Each borrowed observer drives its own current-thread Tokio runtime so
        // concurrent daemons, `orient next`, and `present()` sharing one
        // `Storage` never serialize or deadlock on `Session`'s reactor.
        let runtime = Arc::new(crate::storage::runtime()?);
        Ok((
            Self {
                storage,
                checked,
                host,
                control,
                prepared,
                runtime: runtime.clone(),
                remote,
                #[cfg(test)]
                registration: None,
                #[cfg(test)]
                cancel_in: None,
            },
            key,
            runtime,
        ))
    }

    fn control(&self) -> AcquiringReadControl {
        // Selection has one absolute deadline. Once its complete report is
        // owned by the caller, token admission/publication and Presented keep
        // the same cancellation but do not restart or expire that selection.
        if self.prepared.load(Ordering::Acquire) {
            self.control.without_deadline()
        } else {
            self.control.clone()
        }
    }

    fn local<T>(&mut self, operation: impl FnOnce(&mut FacultyStore) -> Result<T>) -> Result<T> {
        #[cfg(test)]
        if let Some(left) = &self.cancel_in {
            if left.fetch_sub(1, Ordering::Relaxed) == 1 {
                self.control.cancel();
            }
        }
        let control = self.control();
        borrow(
            &self.storage,
            &mut self.checked,
            self.host,
            &control,
            operation,
        )
    }
}

fn borrow<T>(
    storage: &Storage,
    checked: &mut Option<CheckedWorkspace>,
    host: Host,
    control: &AcquiringReadControl,
    operation: impl FnOnce(&mut FacultyStore) -> Result<T>,
) -> Result<T> {
    let mut operation = Some(operation);
    loop {
        control.check()?;
        if let Some(value) = storage.try_with_workspace(checked, host, |store, _| {
            control.check()?;
            operation.take().expect("a borrow executes at most once")(store)
        })? {
            return Ok(value);
        }
        // Called only by the owned blocking worker. A busy shared owner does
        // not trap cancellation behind Mutex::lock. Synchronous work already
        // executing in either owner remains cooperatively, not forcibly, bounded.
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl SnapshotSource for BorrowedStore {
    type Snapshot = FacultySnapshot;
    type SnapshotError = BorrowError;
    fn snapshot(&mut self) -> std::result::Result<FacultySnapshot, BorrowError> {
        self.local(|store| Ok(store.snapshot()?))
            .map_err(BorrowError)
    }
}

impl BlobStorePut for BorrowedStore {
    type PutError = BorrowError;
    fn put<S, T>(&mut self, item: T) -> std::result::Result<Inline<Handle<S>>, BorrowError>
    where
        S: BlobEncoding + 'static,
        T: IntoBlob<S>,
        Handle<S>: InlineEncoding,
    {
        self.local(|store| Ok(store.put(item)?))
            .map_err(BorrowError)
    }
}

impl CollectionStore for BorrowedStore {
    type InsertError = BorrowError;
    fn insert(&mut self, record: CollectionRecord) -> std::result::Result<(), BorrowError> {
        self.local(|store| Ok(CollectionStore::insert(store, record)?))
            .map_err(BorrowError)
    }
}

impl triblespace::core::repo::KeyedAttachStore for BorrowedStore {
    type KeyedAttachError = BorrowError;

    fn attach_keyed(
        &mut self,
        signer: &Signer,
        attached: CollectionHandle,
        node: triblespace::core::collection::CollectionData,
        attachment: triblespace::core::collection::CollectionData,
    ) -> std::result::Result<triblespace::core::collection::KeyedAttach, BorrowError> {
        self.local(|store| Ok(store.attach_keyed(signer, attached, node, attachment)?))
            .map_err(BorrowError)
    }
}

impl triblespace::core::repo::KeyedMergeStore for BorrowedStore {
    type KeyedMergeError = BorrowError;

    fn merge_keyed(
        &mut self,
        signer: &Signer,
        collection: CollectionHandle,
        inputs: [triblespace::core::collection::CollectionData;
            triblespace::core::collection::MERGE_INPUTS],
        result: triblespace::core::collection::CollectionData,
    ) -> std::result::Result<triblespace::core::collection::KeyedMerge, BorrowError> {
        self.local(|store| Ok(store.merge_keyed(signer, collection, inputs, result)?))
            .map_err(BorrowError)
    }
}

impl CapabilityProofStore for BorrowedStore {
    type InsertError = BorrowError;
    fn insert_proof(&mut self, proof: CapabilityProof) -> std::result::Result<(), BorrowError> {
        self.local(|store| Ok(store.insert_proof(proof)?))
            .map_err(BorrowError)
    }
}

impl AsyncBlobStoreAcquire for BorrowedStore {
    type AcquireError = BorrowError;
    async fn acquire(
        &mut self,
        handle: Inline<Handle<UnknownBlob>>,
    ) -> std::result::Result<Option<Bytes>, BorrowError> {
        let snapshot = self.snapshot()?;
        let reader =
            AcquiringReader::new(snapshot, self.runtime.clone()).with_control(self.control());
        match AsyncBlobStoreGet::get::<Bytes, UnknownBlob>(&reader, handle).await {
            Ok(bytes) => Ok(Some(bytes)),
            Err(error) if triblespace::core::repo::is_missing_blob(&error) => Ok(None),
            Err(error) => Err(BorrowError(error.into())),
        }
    }

    fn acquires_remotely(&self) -> bool {
        self.remote
    }

    /// The borrowed owner's store kept the reason its owner gave.
    fn explain_miss(&self, handle: Inline<Handle<UnknownBlob>>) -> Option<String> {
        // Not a counted store operation: the reason is bookkeeping, read
        // after the acquisition it explains. It takes `&self`, so it checks
        // the workspace afresh instead of reusing this store's validation.
        let mut checked = None;
        borrow(
            &self.storage,
            &mut checked,
            self.host,
            &self.control(),
            |store| Ok(store.explain_miss(handle)),
        )
        .ok()
        .flatten()
    }
}

impl FacultyAccess for BorrowedStore {
    fn with_local<T>(&mut self, operation: impl FnOnce(&mut Pile) -> Result<T>) -> Result<T> {
        self.local(|store| {
            let shared = store.store().clone();
            shared.with_pile(operation)
        })
    }

    fn read_control(&self) -> Option<AcquiringReadControl> {
        Some(self.control())
    }

    #[cfg(test)]
    fn before_orient_rank9_registration(&self, label: &'static str) -> Result<()> {
        if let Some(hook) = &self.registration {
            hook.pause(label, "register Rank9")?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn before_orient_status_registration(&self) -> Result<()> {
        if let Some(hook) = &self.registration {
            hook.pause("Goals status", "register")?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn before_orient_maintenance(
        &self,
        label: &'static str,
        projection: &'static str,
    ) -> Result<()> {
        if let Some(hook) = &self.registration {
            hook.pause(label, projection)?;
        }
        Ok(())
    }
}

/// Per-call equipment for the real registration and maintenance paths, never a
/// global hook. A call pauses at one named step, once.
#[cfg(test)]
pub(crate) mod registration_test {
    use super::*;
    use std::sync::mpsc::{self, Receiver, Sender};

    pub(crate) struct Rendezvous {
        label: &'static str,
        step: &'static str,
        entered: Sender<&'static str>,
        release: std::sync::Mutex<Option<Receiver<()>>>,
    }

    pub(crate) struct Release(pub(crate) Option<Sender<()>>);
    impl Drop for Release {
        fn drop(&mut self) {
            if let Some(send) = self.0.take() {
                let _ = send.send(());
            }
        }
    }

    impl Rendezvous {
        pub(crate) fn new() -> (Self, Receiver<&'static str>, Sender<()>) {
            Self::at("Relations", "register Rank9")
        }

        pub(crate) fn at(
            label: &'static str,
            step: &'static str,
        ) -> (Self, Receiver<&'static str>, Sender<()>) {
            let (entered, ready) = mpsc::channel();
            let (release, go) = mpsc::channel();
            (
                Self {
                    label,
                    step,
                    entered,
                    release: std::sync::Mutex::new(Some(go)),
                },
                ready,
                release,
            )
        }

        pub(super) fn pause(&self, label: &'static str, step: &'static str) -> Result<()> {
            if (label, step) != (self.label, self.step) {
                return Ok(());
            }
            // Neither this mutex nor the Storage owner spans the wait.
            let go = self.release.lock().unwrap().take();
            let Some(go) = go else {
                return Ok(());
            };
            self.entered
                .send(label)
                .context("observe Orient step rendezvous")?;
            go.recv_timeout(Duration::from_secs(10))
                .context("Orient step rendezvous release")?;
            // Do not check cancellation here: the real store operation must observe it.
            Ok(())
        }
    }
}
