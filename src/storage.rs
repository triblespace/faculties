//! Durable signing identity and native-collection plumbing shared by every faculty.
//!
//! Three concerns that every faculty needs before it can read or write
//! anything, and that none of them should re-implement:
//!
//! - **Signing identity.** [`signer_path`], [`load_signer`], and [`initialize_signer`]
//!   resolve one durable signing key per pile. Ordinary commands load; only an
//!   explicit initialization mints. No faculty falls back to an ephemeral
//!   identity.
//! - **Opening.** A faculty opens a pile as a host exactly when what it does
//!   depends on which MERGEs and ATTACHes the fold believes: it publishes them (a
//!   carry, or attaching after a write) or reads through them (an attached
//!   read). It then opens as the key it signs with, whose MERGEs and ATTACHes the
//!   fold believes and no other key's: [`Storage`] does so for every
//!   operation, and [`open_pile_signed`] loads the signer and opens as it in
//!   one step, so the host is the signing key by construction.
//!   [`open_store_as`] and [`open_pile_strict_as`] take the host explicitly.
//!   [`open_store`] and [`open_pile_strict`] open with no host and believe no
//!   MERGE or ATTACH: right for a reader that holds no key (attached reads report
//!   the unrepresented foundations as pending), and for a record writer that neither
//!   publishes nor reads merges or attachments, such as the
//!   `faculties-migrations` crate. [`open_store`] and [`open_store_as`]
//!   supply the live store: a foreground process has no transport identity,
//!   so it asks the pile's owner to acquire a miss over the owner's local
//!   socket, and says `owner unavailable` when none answers
//!   ([`FacultyStore`]); the `open_pile_*` functions are the plain
//!   local boundary. All of them report a malformed suffix as evidence
//!   through [`pile_read_error`] rather than silently truncating it.
//! - **Publication and discovery.** [`publish_fragment`] / [`publish_fragments`]
//!   commit whole fragments into one scoped collection; [`discover_target`]
//!   reports what a scope already holds.
//! - **Attached upkeep.** Every faculty source is read through the Succinct
//!   and Rank9 indexes attached to it ([`attach_fact_indexes`]): indexes of the source's
//!   own nodes that this host builds for itself, signed with its own key and
//!   believed by nobody else. A write calls [`ensure_downstream`] after its
//!   commit so the source's current frontier, the commit included, has its
//!   attachments; the maintenance daemon, or [`carry_facts`] standing in for
//!   it, calls [`maintain_downstream`], which carries the source first and
//!   attaches what the carry leaves. A read ([`FactRead::read_facts`]) takes the
//!   stored attached cover only. Foundations no usable attachment reaches remain
//!   pending, even when their raw bytes are resident; [`FactLag`] counts them.
//!   Explicit upkeep publishes attachments before a fresh read. Derived collections -- the Files
//!   semantic index -- still derive their leaves, found from the same
//!   listing, and carry their own leaves into the host's merges.
//!
//! This module was carved out of the storage cutover, which is where these
//! primitives were first written. The cutover itself now lives in the separate
//! `faculties-migrations` crate and depends on this module rather than the
//! other way round.

use std::collections::{BTreeMap, BTreeSet};
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use triblespace::core::collection::succinctarchive_union::raw_to_rank9;
use triblespace::core::collection::succinctarchive_union::simple_to_succinct;

use anyhow::{anyhow, bail, Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};

use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
use triblespace::core::blob::encodings::succinctarchive::{
    OrderedUniverse, Rank9AcceleratedSuccinctArchiveBlob, SuccinctArchive, SuccinctArchiveBlob,
    UnionArchive,
};
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::blob::Blob;
use triblespace::core::capability::keyed::Principal;
use triblespace::core::capability::{CapabilityResource, QuorumOutcome};
use triblespace::core::collection::successor::{decide_authenticated_peer, AdmissionDependency};
use triblespace::core::collection::ACTION_READ;
use triblespace::core::collection::{
    ensure_downstream as core_ensure_downstream, maintain_downstream as core_maintain_downstream,
    realize_attached_as, succinctarchive_union, Attached, AttachedRead, AttachedSnapshot,
    Collection, CollectionAttachment, CollectionCommit, CollectionData, CollectionDerive,
    CollectionEncoding, CollectionHandle, CollectionMerge, CollectionRead,
    CollectionRealizationError, CollectionRecord, CollectionRecordSelector, CollectionSnapshotExt,
    CollectionStoreExt, CoreRealizer, Derived, RealizeDerived, Realized, Support, Upkeep,
    UpkeepReport,
};
use triblespace::core::id::Id;
use triblespace::core::inline::encodings::hash::Handle;
use triblespace::core::inline::Inline;
use triblespace::core::inline::InlineEncoding;
use triblespace::core::metadata::MetaDescribe;
use triblespace::core::repo::async_store::AsyncBlobStoreAcquire;
use triblespace::core::repo::pile::{Pile, ReadError};
use triblespace::core::repo::{
    BlobStoreGet, BlobStoreList, CapabilityProofRead, MissingBlob, SnapshotSource, StorageClose,
    Store, StoreRead,
};
use triblespace::core::repo::{KeyedAttachStore, KeyedMergeStore, KeyedProofRead};
use triblespace::core::signing::{Signer, SigningPublicKey, SCHEME_ED25519, SCHEME_ML_DSA_44};
use triblespace::core::signing_key_file;
use triblespace::core::trible::{Fragment, TribleSet};
use triblespace_search::portable_bm25::PortableBM25Blob;

/// The shard-preserving logical view used for ordinary Faculty fact queries.
pub type FactArchive = UnionArchive<OrderedUniverse>;

/// A live faculty store. Its snapshots freeze collection records, proofs, and
/// residency observations while permitting shared async exact-blob reads.
/// A foreground process has no transport identity of its own: no store a
/// faculty opens binds, dials or discovers. A store opened for a pile asks
/// the pile's owner -- the process that holds the node's network identity --
/// to acquire an exact miss, over the owner's local socket for that pile
/// ([`triblespace_net::peer::Leech::delegating`], [`triblespace_net::owner`]):
/// the owner lands the verified bytes in the pile, or says that its completed
/// lookup found no provider among the peers it names. When no owner answers,
/// the miss is `owner unavailable`, never "no provider". A store opened
/// [`Storage::shared_local`] stays resident-only
/// ([`triblespace_net::peer::Leech::local`]). Local writes remain available;
/// foreground operations never serve the pile's resident inventory or
/// activate collection replication. The store is a [`SharedPile`], so an
/// owner that already opened the pile lends it ([`Storage::shared_from_pile`])
/// rather than opening a second one.
pub type FacultyStore = triblespace_net::peer::Leech<SharedPile>;

/// The live store's frozen observation with an async exact-blob reader.
pub type FacultySnapshot = <FacultyStore as SnapshotSource>::Snapshot;

pub use triblespace::core::repo::async_store::AcquiringReader;

mod authored;
mod borrowed;
mod shared_pile;
pub(crate) use authored::decide_keyed_write_for;
pub use authored::{Author, Authored, Commit, Host, KeyedNode, KeyedWriteRefused, NodeId, NodeKey};
#[cfg(test)]
pub(crate) use borrowed::registration_test;
pub(crate) use borrowed::{BorrowedStore, CheckedWorkspace, FacultyAccess};
pub use shared_pile::{SharedPile, SharedPileAcquireError, SharedPileCloseError};

/// Explicit application bindings from a faculty role to one exact descriptor.
/// Roles are the schema IDs in [`crate::collection_names::table`], not names
/// discovered from the pile. An absent role is unconfigured, never a default.
pub type CollectionRoutes = BTreeMap<Id, CollectionHandle>;

#[cfg(test)]
#[path = "storage_workspace_tests.rs"]
mod workspace_tests;

#[cfg(test)]
#[path = "storage_workspace_freshness_tests.rs"]
mod workspace_freshness_tests;

/// Standalone routes or one revision fixed by the caller. A pin already
/// contains the routes, so it cannot disagree with a second copy.
#[derive(Clone)]
enum Selection {
    Explicit(Arc<CollectionRoutes>),
    Pinned(Arc<crate::workspace::Workspace>),
}

/// Explicit storage ownership for native faculty operations.
///
/// A one-shot caller uses [`Self::new`]: each operation opens and closes its
/// pile, reporting close errors before returning. A long-lived application
/// uses [`Self::shared`] and passes clones to its faculties. Those clones
/// share one leech (asking the pile's owner on a miss, or resident-only for
/// [`Self::shared_local`]), pile indexes and I/O runtime, not collection views or
/// snapshots. Construction and tool discovery perform no I/O in either case.
///
/// A shared owner must call [`Self::close`] (or [`Self::finish`]) at shutdown
/// to report persistence errors. Like any long-lived store, its successful
/// appends are not implicitly flushed after each operation. The last owner's
/// drop is a cleanup fallback, not a substitute for checking close errors.
#[derive(Clone)]
pub struct Storage {
    // Belongs to this caller, never to the session shared between callers.
    run_scope: Option<authored::RunScope>,
    pile: PathBuf,
    key: Option<PathBuf>,
    selection: Option<Selection>,
    /// The node a pinned workspace was resolved for; every operation checks
    /// that the key file still names it.
    expected_node: Option<NodeId>,
    local_only: bool,
    /// Where the pile's owner listens, when not at
    /// [`triblespace_net::owner::socket_path`] of the pile.
    owner_socket: Option<PathBuf>,
    shared: Option<Arc<Mutex<SharedState>>>,
    protected_access: Option<Arc<ProtectedResolver>>,
    /// Host-local `models` collection handle supplied outside workspace Config.
    /// Survives `with_workspace` / `with_collections` without mutating
    /// `Workspace.routes`, so workspace revision validation stays exact.
    host_models_collection: Option<CollectionHandle>,
}

/// An application-owned local prompt. Called only outside a store lease by
/// explicit Secrets operations; never by raw snapshots or delivery maintenance.
pub type ProtectedResolver = dyn Fn(&crate::secrets::protected::ProtectedAccess) -> Result<crate::secrets::protected::Unlocked>
    + Send
    + Sync;

enum Backing {
    Owned,
    Borrowed(Option<(SharedPile, Host)>),
}

struct SharedState {
    session: Option<Session>,
    backing: Backing,
}

impl SharedState {
    fn owned() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            session: None,
            backing: Backing::Owned,
        }))
    }

    fn borrowed(shared_pile: SharedPile, host: Host) -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self {
            session: None,
            backing: Backing::Borrowed(Some((shared_pile, host))),
        }))
    }
}

struct Session {
    store: Option<FacultyStore>,
    runtime: Arc<tokio::runtime::Runtime>,
    /// The key the store was opened as. Constant for the session's life: the
    /// fold's host cannot change under an open store.
    host: Host,
    owns_pile: bool,
    checked: Option<CheckedWorkspace>,
}

impl Session {
    fn close(mut self) -> Result<()> {
        let mut store = self.store.take().expect("an open session owns its store");
        let shutdown = store
            .shutdown_and_join()
            .context("stop shared faculty acquisition host");
        if self.owns_pile {
            finish_close(
                shutdown,
                store.close().context("close shared faculty store"),
            )
        } else {
            drop(store.into_store());
            shutdown
        }
    }

    /// [`Self::close`], abandoning the pile's memory to process exit once its
    /// close has succeeded ([`Pile::close_for_process_exit`]). If stopping the
    /// host fails, the pile closes the ordinary way.
    fn close_for_process_exit(mut self) -> Result<()> {
        let mut store = self.store.take().expect("an open session owns its store");
        let shutdown = store
            .shutdown_and_join()
            .context("stop shared faculty acquisition host");
        if !self.owns_pile {
            drop(store.into_store());
            return shutdown;
        }
        let close = if shutdown.is_ok() {
            store
                .into_store()
                .close_for_process_exit()
                .map_err(anyhow::Error::from)
        } else {
            store.close().map_err(anyhow::Error::from)
        };
        finish_close(shutdown, close.context("close shared faculty store"))
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if let Some(mut store) = self.store.take() {
            if self.owns_pile {
                if let Err(error) = store.close() {
                    eprintln!("closing shared faculty store failed: {error}");
                }
            } else {
                let _ = store.shutdown_and_join();
                drop(store.into_store());
            }
        }
    }
}

impl std::fmt::Debug for Storage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Storage")
            .field("pile", &self.pile)
            .field("key", &self.key)
            .field("collections", &self.collection_routes())
            .field(
                "workspace",
                &self.selected_workspace().map(|workspace| workspace.id),
            )
            .field("expected_node", &self.expected_node)
            .field("local_only", &self.local_only)
            .field("shared", &self.shared.is_some())
            .field("host_models_collection", &self.host_models_collection)
            .finish()
    }
}

/// Process-local change guard for one or more observed store reads on a
/// retained [`Storage`]. Checks `StoreSnapshot::changes_for` over the exact
/// `StoreDependencies` captured by `ObservedStore` (records, exact blob
/// handles including misses, locators, and capability proofs) in microseconds,
/// avoiding repeated cover selection and Rank9 attachment reads when nothing
/// relevant changed -- even while unrelated blobs land elsewhere in the pile.
#[derive(Default)]
pub struct ScopeWatch {
    state: Option<(
        FacultySnapshot,
        triblespace::core::repo::StoreDependencies,
        Host,
    )>,
    #[cfg(test)]
    pub(crate) hits: usize,
}

impl ScopeWatch {
    /// Returns `true` when `snapshot` has zero changes across the recorded
    /// `StoreDependencies` relative to the last watched snapshot for `host`.
    /// Rebases the retained watermark on hit so older snapshots are released.
    pub fn is_unchanged(&mut self, snapshot: &FacultySnapshot, host: impl Into<Host>) -> bool {
        use triblespace::core::repo::StoreSnapshot;
        let host = host.into();
        let Some((prev, deps, prev_host)) = &mut self.state else {
            return false;
        };
        let unchanged = *prev_host == host && snapshot.changes_for(prev, deps).is_empty();
        if unchanged {
            *prev = snapshot.clone();
            #[cfg(test)]
            {
                self.hits += 1;
            }
        }
        unchanged
    }

    /// Clear any retained watch state (call before re-evaluating so an error
    /// or incomplete observation never leaves an older watermark active).
    pub fn clear(&mut self) {
        self.state = None;
    }

    /// Record `snapshot` as clean for the exact `dependencies` captured via
    /// `ObservedStore` under `host`. Always watches capability proofs so a
    /// late legacy or keyed proof cannot be missed across a cached index read.
    pub fn record_dependencies(
        &mut self,
        snapshot: FacultySnapshot,
        host: impl Into<Host>,
        mut dependencies: triblespace::core::repo::StoreDependencies,
    ) {
        dependencies.capability_proofs = true;
        self.state = Some((snapshot, dependencies, host.into()));
    }
}

impl Storage {
    /// Keep a network owner alive for readers retained beyond one callback.
    /// Existing shared ownership is preserved; a one-shot configuration gains
    /// one lazy shared owner without opening it yet.
    pub fn retained(&self) -> Self {
        if self.shared.is_some() {
            self.clone()
        } else {
            let mut retained = self.clone();
            retained.shared = Some(SharedState::owned());
            retained
        }
    }
    /// Configure operation-scoped storage, suitable for a short-lived CLI.
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self {
            pile,
            key,
            selection: None,
            expected_node: None,
            local_only: false,
            owner_socket: None,
            shared: None,
            run_scope: None,
            protected_access: None,
            host_models_collection: None,
        }
    }

    /// Configure one application-owned store. Clones share this owner even
    /// when passed to different faculty adapters or MCP protocol sessions.
    /// Independently constructed owners never share implicitly by path.
    pub fn shared(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self {
            pile,
            key,
            selection: None,
            expected_node: None,
            local_only: false,
            owner_socket: None,
            shared: Some(SharedState::owned()),
            run_scope: None,
            protected_access: None,
            host_models_collection: None,
        }
    }

    /// Share an already-opened [`SharedPile`] owned by the host application.
    /// Its store asks the pile's owner on a miss, as every foreground store
    /// does ([`FacultyStore`]; [`Self::with_owner_socket`] names a socket
    /// other than the pile's default), and mints no endpoint. Closing this
    /// storage releases its [`SharedPile`] clone without closing the
    /// underlying [`Pile`], and refuses any subsequent reopen.
    pub fn shared_from_pile(
        pile: PathBuf,
        key: Option<PathBuf>,
        shared_pile: SharedPile,
        host: impl Into<Host>,
    ) -> Self {
        Self {
            pile,
            key,
            selection: None,
            expected_node: None,
            local_only: false,
            owner_socket: None,
            shared: Some(SharedState::borrowed(shared_pile, host.into())),
            run_scope: None,
            protected_access: None,
            host_models_collection: None,
        }
    }

    /// Resident-only storage borrowing an already-opened [`SharedPile`]: never
    /// opens a second pile FD, never asks the pile's owner, and releases its
    /// [`SharedPile`] clone on [`Self::close`] without closing the underlying
    /// [`Pile`].
    pub fn shared_local_from_pile(
        pile: PathBuf,
        key: Option<PathBuf>,
        shared_pile: SharedPile,
        host: impl Into<Host>,
    ) -> Self {
        let mut storage = Self::shared_from_pile(pile, key, shared_pile, host);
        storage.local_only = true;
        storage
    }

    pub fn path(&self) -> &Path {
        &self.pile
    }

    /// Ask the pile's owner at `socket` rather than at the pile's default
    /// owner socket ([`triblespace_net::owner::socket_path`]); for an owner
    /// that serves a scratch pile at a scratch socket.
    pub fn with_owner_socket(mut self, socket: PathBuf) -> Self {
        self.owner_socket = Some(socket);
        self
    }

    pub fn with_protected_access(mut self, resolver: Arc<ProtectedResolver>) -> Self {
        self.protected_access = Some(resolver);
        self
    }

    pub(crate) fn resolve_protected(
        &self,
        access: &crate::secrets::protected::ProtectedAccess,
    ) -> Result<crate::secrets::protected::Unlocked> {
        self.protected_access.as_ref().ok_or_else(|| {
            anyhow!("protected secret needs a local Erlkonig unlock; no node-key fallback")
        })?(access)
    }

    /// One resident-only application owner: its leech never starts a host,
    /// dials, or discovers, and does not ask the pile's owner either. Exact
    /// missing bytes are missing at once, so a partial read names them
    /// unread; neither an absent daemon nor ambient discovery is treated as
    /// network consent.
    pub fn shared_local(pile: PathBuf, key: Option<PathBuf>) -> Self {
        let mut storage = Self::shared(pile, key);
        storage.local_only = true;
        storage
    }

    pub(crate) fn open_owned_store(&self, host: Host) -> Result<FacultyStore> {
        let pile = match host {
            Host::Legacy(key) => open_pile_strict_as(&self.pile, key)?,
            Host::Keyed(handle) => open_pile_strict_as_keyed(&self.pile, handle)?,
            Host::Switched { place, handle } => {
                open_pile_strict_as_switched(&self.pile, place, handle)?
            }
        };
        self.store_over(SharedPile::new(pile))
    }

    /// This owner's store over `pile`: resident-only for
    /// [`shared_local`](Self::shared_local), otherwise asking the pile's
    /// owner on a miss.
    fn store_over(&self, pile: SharedPile) -> Result<FacultyStore> {
        if self.local_only {
            return Ok(FacultyStore::local(pile));
        }
        #[cfg(unix)]
        if let Some(socket) = &self.owner_socket {
            return Ok(FacultyStore::delegating_at(pile, &self.pile, socket));
        }
        foreground_store(pile, &self.pile)
    }

    pub fn key_path(&self) -> Option<&Path> {
        self.key.as_deref()
    }

    /// Bind a tool invocation to the authenticated persona and run. Narrowing
    /// a clone cannot elevate it or substitute another caller. The node still
    /// must be admitted by the selected collection on every keyed write.
    pub fn with_run_scope(&self, persona: Id, run: Id, writable: bool) -> Self {
        let mut scoped = self.clone();
        scoped.run_scope = Some(match self.run_scope {
            Some(prior) => authored::RunScope {
                writable: prior.writable
                    && writable
                    && (persona, run) == (prior.persona, prior.run),
                ..prior
            },
            None => authored::RunScope {
                persona,
                run,
                writable,
            },
        });
        scoped
    }

    /// The authenticated caller, independent of any persona in tool arguments.
    pub fn run_scope(&self) -> Option<(Id, Id, bool)> {
        self.run_scope.map(|s| (s.persona, s.run, s.writable))
    }

    fn require_run_write(&self) -> Result<()> {
        if let Some(scope) = self.run_scope {
            scope.require_write()?;
        }
        Ok(())
    }

    /// Bind this value to an immutable set of exact collection descriptors.
    /// Clones may share one live store while selecting different collections;
    /// changing this value never retargets any existing clone or observation.
    /// An empty map deliberately leaves every role unconfigured. Explicit
    /// routing never reads collection environment variables or creates roots.
    pub fn with_collections(mut self, routes: CollectionRoutes) -> Self {
        self.selection = Some(Selection::Explicit(Arc::new(routes)));
        self
    }

    /// Pin one resolved workspace and its node identity. Each operation checks
    /// that exact binding before admission; it never follows a replacement.
    /// The routes and pin survive clones and retained/shared ownership.
    pub fn with_workspace(
        mut self,
        workspace: impl Into<Arc<crate::workspace::Workspace>>,
        node: impl Into<NodeId>,
    ) -> Self {
        self.selection = Some(Selection::Pinned(workspace.into()));
        self.expected_node = Some(node.into());
        self
    }

    pub fn selected_workspace(&self) -> Option<&crate::workspace::Workspace> {
        match &self.selection {
            Some(Selection::Pinned(workspace)) => Some(workspace),
            _ => None,
        }
    }

    /// Check a new observation boundary against the frozen selection. This
    /// reads only the supplied snapshot: no acquisition, relocking, or reopen.
    /// An admitted operation may finish against its frozen routes; retained
    /// observers call again before admitting their next observation cycle.
    pub fn validate_workspace_in<S: StoreRead>(&self, snapshot: &S) -> Result<()> {
        let Some(selected) = self.selected_workspace() else {
            return Ok(());
        };
        let node = self
            .expected_node
            .as_ref()
            .ok_or_else(|| anyhow!("a pinned workspace names no node identity"))?;
        let current = crate::workspace::config_at(snapshot, node.config_handle()?)
            .with_context(|| format!("validate selected workspace {:X}", selected.id))?;
        anyhow::ensure!(
            selected.matches_revision(&current)?,
            "selected workspace {:X} changed or is unavailable; choose a current exact revision before continuing",
            selected.id,
        );
        Ok(())
    }

    /// Freeze a boundary on an already-borrowed store. Legacy/unpinned storage
    /// does no work, including no extra snapshot. Never enters a Storage lease.
    pub fn validate_workspace_at<S>(&self, store: &mut S) -> Result<()>
    where
        S: SnapshotSource,
        S::Snapshot: StoreRead,
    {
        if self.selected_workspace().is_some() {
            self.validate_workspace_in(&store.snapshot()?)?;
        }
        Ok(())
    }

    /// Reuse [`CheckedWorkspace`]'s exact `ObservedStore` dependency tracking
    /// across repeated observation ticks inside one long-lived observer loop.
    pub(crate) fn validate_workspace_checked<S>(
        &self,
        store: &mut S,
        host: impl Into<Host>,
        checked: &mut Option<CheckedWorkspace>,
    ) -> Result<()>
    where
        S: SnapshotSource<Snapshot = FacultySnapshot>,
    {
        if self.selected_workspace().is_none() {
            *checked = None;
            return Ok(());
        }
        CheckedWorkspace::validate(checked, self, store.snapshot()?, host.into())
    }

    pub fn collection_routes(&self) -> Option<&CollectionRoutes> {
        match self.selection.as_ref()? {
            Selection::Explicit(routes) => Some(routes),
            Selection::Pinned(workspace) => Some(&workspace.routes),
        }
    }

    /// Attach a host-local `models` collection handle to this storage and its
    /// clones without mutating any pinned `Workspace.routes`. Takes precedence
    /// over workspace/collection `models` bindings while leaving workspace
    /// revision validation faithful to Config.
    pub fn with_host_models_collection(mut self, root: CollectionHandle) -> Self {
        self.host_models_collection = Some(root);
        self
    }

    /// Host-local `models` collection handle configured on this storage, if any.
    pub fn host_models_collection(&self) -> Option<CollectionHandle> {
        self.host_models_collection
    }

    /// Effective `models` collection handle for this storage: an explicit
    /// host-local override first, then an explicit `models` workspace/collection
    /// route, or `None` when neither is configured.
    pub fn models_collection(&self) -> Option<CollectionHandle> {
        if let Some(host) = self.host_models_collection {
            return Some(host);
        }
        self.collection_routes().and_then(|routes| {
            routes
                .get(&crate::schemas::models::COLLECTION_SCOPE_ID)
                .copied()
        })
    }

    /// Model-asset routing is not part of workspace collection bindings yet.
    /// Refuse only operations that would otherwise discover ambient models.
    pub(crate) fn require_ambient_models(&self, operation: &str) -> Result<()> {
        anyhow::ensure!(
            self.selection.is_none(),
            "{operation}: workspace model-asset routing is unconfigured"
        );
        Ok(())
    }

    /// Pin a saved workspace's signing identity even before its first open.
    /// A replacement key at the same path is never a workspace retarget.
    pub fn with_expected_signer(mut self, node: impl Into<NodeId>) -> Self {
        self.expected_node = Some(node.into());
        self
    }

    /// The node key, checked against the pinned node. Read from the key
    /// directory on every entry, so a key replaced under a running process
    /// is refused rather than served.
    pub fn node_key(&self) -> Result<NodeKey> {
        let mut key = NodeKey::load(&self.pile, self.key.as_deref())?;
        self.check_expected_node(&key.id())?;
        if let NodeKey::Keyed(node) = &mut key {
            node.run_scope = self.run_scope;
        }
        Ok(key)
    }

    /// Open an existing Ed25519 delivery envelope. The delivery identity
    /// stays with the old wraps even when a different key signs new facts.
    pub(crate) fn envelope_key(&self) -> Result<SigningKey> {
        self.envelope_key_for(&self.node_key()?)
    }

    pub(crate) fn envelope_key_for(&self, key: &NodeKey) -> Result<SigningKey> {
        let expected = key
            .id()
            .place()
            .context("no Ed25519 delivery key for this node")?;
        let opening = self.compat_signer(key)?;
        anyhow::ensure!(
            opening.verifying_key() == expected,
            "delivery key changed while opening credentials"
        );
        Ok(opening)
    }

    /// Read-only check that this node has a valid encryption key for X25519
    /// envelope wrapping (without performing any signing or pile write).
    pub fn check_envelope_key(&self, key: &NodeKey) -> Result<()> {
        self.envelope_key_for(key).map(|_| ())
    }

    /// The compatibility path's signer (goal 5924d7ad): the legacy key
    /// itself, or on a switched node the retained `self.ed25519.key`, loaded
    /// and signed with explicitly. A typed-only node has none and refuses.
    fn compat_signer(&self, key: &NodeKey) -> Result<SigningKey> {
        match key {
            NodeKey::Legacy(legacy) => Ok(legacy.clone()),
            NodeKey::Keyed(_) => {
                let path = signer_path(&self.pile, self.key.as_deref())
                    .with_file_name(triblespace::core::signing_key_file::switch::RETIRED_NAME);
                let retained = signing_key_file::load_existing(&path).with_context(|| {
                    format!(
                        "this faculty has not moved to the keyed writer (goal 5924d7ad) and \
                         signs with the retained legacy key {}",
                        path.display()
                    )
                })?;
                Ok(retained)
            }
        }
    }

    /// The pin: the key file must still name the node the workspace was
    /// resolved for.
    fn check_expected_node(&self, found: &NodeId) -> Result<()> {
        if let Some(expected) = &self.expected_node {
            let same = match (expected, found) {
                (NodeId::Legacy(a), NodeId::Legacy(b)) => a == b,
                (
                    NodeId::Keyed {
                        public: a,
                        place: ap,
                    },
                    NodeId::Keyed {
                        public: b,
                        place: bp,
                    },
                ) => a.get_handle() == b.get_handle() && (ap.is_none() || ap == bp),
                _ => false,
            };
            anyhow::ensure!(
                same,
                "workspace signer changed at {}; expected {:?}, found {:?}",
                signer_path(&self.pile, self.key.as_deref()).display(),
                expected.author(),
                found.author()
            );
        }
        Ok(())
    }

    fn check_expected_signer(&self, signer: &SigningKey) -> Result<()> {
        self.check_expected_node(&NodeId::Legacy(signer.verifying_key()))
    }

    /// The durable node signer by its key file's validated format
    /// ([`load_node_signer`]), loaded once. A legacy key keeps the workspace
    /// pin check. Within the crate an operation passes it on to
    /// `with_store_as` or `with_keyed_store_as` rather than loading it again.
    pub fn node_signer(&self) -> Result<NodeSigner> {
        let signer = load_node_signer(&self.pile, self.key.as_deref())?;
        if let NodeSigner::Legacy(legacy) = &signer {
            self.check_expected_signer(legacy)?;
        }
        Ok(signer)
    }

    /// Borrow a store opened as the typed ML-DSA-44 node key for one
    /// operation. The store believes that key's keyed ATTACHes and no other
    /// key's; it never starts a host, dials or discovers, and asks the pile's
    /// owner on a miss as every foreground store does ([`FacultyStore`]). One-shot
    /// storage only: a shared owner, a pinned workspace or an expected legacy
    /// signer is refused, as is a legacy key.
    pub fn with_keyed_store<T>(
        &self,
        operation: impl FnOnce(&mut FacultyStore, &Signer, &Arc<tokio::runtime::Runtime>) -> Result<T>,
    ) -> Result<T> {
        let NodeSigner::Keyed(signer) = load_node_signer(&self.pile, self.key.as_deref())? else {
            anyhow::bail!(
                "keyed storage opens as a typed ML-DSA-44 key; {} holds a legacy Ed25519 key",
                signer_path(&self.pile, self.key.as_deref()).display()
            );
        };
        self.with_keyed_store_as(signer, operation)
    }

    /// [`Self::with_keyed_store`] as a typed signer already loaded by
    /// [`Self::node_signer`], so one operation loads its key once.
    pub(crate) fn with_keyed_store_as<T>(
        &self,
        signer: Signer,
        operation: impl FnOnce(&mut FacultyStore, &Signer, &Arc<tokio::runtime::Runtime>) -> Result<T>,
    ) -> Result<T> {
        anyhow::ensure!(
            self.shared.is_none(),
            "a shared storage owner does not open as a typed ML-DSA-44 key"
        );
        anyhow::ensure!(
            self.selected_workspace().is_none() && self.expected_node.is_none(),
            "a pinned workspace does not open as a typed ML-DSA-44 key"
        );
        let runtime = Arc::new(runtime()?);
        let host = signer.public_key().get_handle();
        let pile = refreshed(
            &self.pile,
            Pile::open_as_keyed(&self.pile, host)
                .with_context(|| format!("open pile {}", self.pile.display()))?,
        )?;
        let mut store = self.store_over(SharedPile::new(pile))?;
        let result = operation(&mut store, &signer, &runtime);
        finish_close(result, store.close().context("close keyed faculty store"))
    }

    /// Open the exact selected root of `scope` for a keyed READ: the explicit
    /// route, or without routes the explicit configured handle
    /// ([`crate::collection_names::configured_handle`]). With neither it is
    /// refused: a keyed read never registers a default descriptor. The
    /// descriptor is checked like the legacy opener (route: a named root; no
    /// route: the faculty's own name), then READ is decided for the keyed
    /// signer on the store's resident evidence ([`decide_keyed_read`]).
    pub fn open_collection_read_keyed(
        &self,
        store: &mut FacultyStore,
        scope: Id,
        signer: &Signer,
    ) -> Result<Collection<SimpleArchive>> {
        let handle = self.collection_handle(scope)?.ok_or_else(|| {
            anyhow!(
                "a keyed read opens only an explicitly configured collection; set {} to the \
                 {:?} collection descriptor handle",
                crate::collection_names::override_env_name(scope),
                crate::collection_names::require_name(scope),
            )
        })?;
        let snapshot = store
            .snapshot()
            .context("freeze the store for the keyed READ decision")?;
        let collection = if self.selection.is_some() {
            crate::collection_names::open_workspace_in(&*snapshot, handle)?
        } else {
            crate::collection_names::open_exact_in(&*snapshot, scope, handle)?
        };
        decide_keyed_read(&*snapshot, collection, signer)?;
        Ok(collection)
    }

    /// The collection `scope` names for a keyed node: the explicit route, the
    /// configured handle, or with neither the node's own keyed private
    /// descriptor for the role, registered as the legacy default registers
    /// its private one. Nothing is decided here: READ in
    /// [`Self::open_collection_read_as`], WRITE in [`Authored::commit`].
    fn keyed_destination(
        &self,
        store: &mut FacultyStore,
        scope: Id,
        public: &Blob<SigningPublicKey>,
    ) -> Result<Collection<SimpleArchive>> {
        if let Some(handle) = self.collection_handle(scope)? {
            let snapshot = store
                .snapshot()
                .context("freeze the store for the keyed destination")?;
            return if self.selection.is_some() {
                crate::collection_names::open_workspace_in(&*snapshot, handle)
            } else {
                crate::collection_names::open_exact_in(&*snapshot, scope, handle)
            };
        }
        Self::register_keyed_private(store, scope, public)
    }

    pub(crate) fn register_keyed_private(
        store: &mut impl CollectionStoreExt,
        scope: Id,
        public: &Blob<SigningPublicKey>,
    ) -> Result<Collection<SimpleArchive>> {
        Self::register_keyed_private_named(
            store,
            crate::collection_names::require_name(scope),
            public,
        )
    }

    pub fn register_keyed_private_named(
        store: &mut impl CollectionStoreExt,
        name: &str,
        public: &Blob<SigningPublicKey>,
    ) -> Result<Collection<SimpleArchive>> {
        let descriptor =
            triblespace::core::collection::successor::keyed_private_descriptor(name, public)
                .map_err(|error| anyhow!("build the keyed {name} descriptor: {error}"))?;
        store
            .register_collection::<SimpleArchive>(descriptor)
            .map_err(|error| anyhow!("register the keyed {name} collection: {error:?}"))
    }

    /// Open the exact selected root of `scope` for READ as `node`.
    ///
    /// A legacy node: [`Self::open_collection_read`]. A keyed node: on a
    /// descriptor linking an ML-DSA-44 quorum binding
    /// ([`links_ml_dsa_44_quorum`](triblespace::core::collection::successor::links_ml_dsa_44_quorum),
    /// however malformed) READ is decided for H; on a legacy
    /// descriptor it is the legacy READ of the node's retained public key, the
    /// historical subject the node's own key directory binds to it, which
    /// signs nothing. A typed-only node has no historical subject and cannot
    /// read a legacy collection.
    pub fn open_collection_read_as(
        &self,
        store: &mut FacultyStore,
        scope: Id,
        node: &NodeId,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Collection<SimpleArchive>> {
        let (public, place) = match node {
            NodeId::Legacy(key) => return self.open_collection_read(store, scope, *key, runtime),
            NodeId::Keyed { public, place } => (public, place),
        };
        let collection = self.keyed_destination(store, scope, public)?;
        let snapshot = store
            .snapshot()
            .context("freeze the store for the READ decision")?;
        let facts: TribleSet = BlobStoreGet::get(&*snapshot, collection.handle())
            .map_err(|error| anyhow!("read the collection descriptor: {error:?}"))?;
        // The fold's own predicate, so READ and the fold agree on what a
        // successor is: a linked quorum binding, however malformed.
        if !triblespace::core::collection::successor::links_ml_dsa_44_quorum(&facts) {
            let Some(old) = place else {
                bail!(
                    "collection {} has a legacy policy, and this node has a typed key with no \
                     retained legacy key to read it as",
                    hex::encode(collection.handle().raw)
                );
            };
            let reader = AcquiringReader::new(snapshot, runtime.clone());
            if !collection.reader_is_admitted_acquiring(&reader, *old)? {
                bail!(
                    "the node's retained key is not admitted to READ legacy collection {}",
                    hex::encode(collection.handle().raw)
                );
            }
        } else {
            decide_keyed_read_for(&*snapshot, collection, public.get_handle())?;
        }
        Ok(collection)
    }

    /// Open the exact selected root of `scope` as a publication destination
    /// for `node`. A legacy node: [`Self::open_collection_write`]. A keyed
    /// node: the destination only; [`Authored::commit`] decides WRITE for H
    /// before it appends anything.
    pub fn open_collection_write_as(
        &self,
        store: &mut FacultyStore,
        scope: Id,
        node: &NodeId,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Collection<SimpleArchive>> {
        self.require_run_write()?;
        match node {
            NodeId::Legacy(key) => self.open_collection_write(store, scope, *key, runtime),
            NodeId::Keyed { public, .. } => self.keyed_destination(store, scope, public),
        }
    }

    /// Exact configured handle, or `None` for the standalone CLI default.
    /// Missing explicit roles are errors before any descriptor can be written.
    pub fn collection_handle(&self, scope: Id) -> Result<Option<CollectionHandle>> {
        if scope == crate::schemas::models::COLLECTION_SCOPE_ID {
            if let Some(host) = self.host_models_collection {
                return Ok(Some(host));
            }
        }
        match self.collection_routes() {
            Some(routes) => routes.get(&scope).copied().map(Some).ok_or_else(|| {
                let label = crate::collection_names::name_for(scope)
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("{scope:X}"));
                anyhow!("workspace collection role {label:?} is unconfigured")
            }),
            None => crate::collection_names::configured_handle(scope),
        }
    }

    /// READ for a selected handle on a caller's frozen evidence. A workspace
    /// maps roles to named roots. A standalone override must also match the
    /// faculty's own descriptor name.
    #[cfg(any(
        feature = "voice-breeze",
        feature = "discord-hearing",
        feature = "wemm"
    ))]
    pub(crate) fn read_selected_in<S: StoreRead + KeyedProofRead>(
        &self,
        snapshot: &S,
        node: &NodeId,
        scope: Id,
        handle: CollectionHandle,
    ) -> Result<Collection<SimpleArchive>> {
        if self.collection_routes().is_none() && self.host_models_collection != Some(handle) {
            crate::collection_names::open_exact_in(snapshot, scope, handle)?;
        }
        crate::collection_names::open_workspace_read_as(snapshot, node, handle)
    }

    #[cfg(feature = "wemm")]
    pub(crate) fn read_selected_legacy_in<S: StoreRead>(
        &self,
        snapshot: &S,
        subject: VerifyingKey,
        scope: Id,
        handle: CollectionHandle,
    ) -> Result<Collection<SimpleArchive>> {
        if self.collection_routes().is_none() && self.host_models_collection != Some(handle) {
            crate::collection_names::open_exact_in(snapshot, scope, handle)?;
        }
        crate::collection_names::open_workspace_read_in(snapshot, subject, handle)
    }

    /// Open the exact selected root for a native read using frozen admission
    /// evidence. CLI behavior remains the existing configured/default opener.
    pub fn open_collection_read<S>(
        &self,
        store: &mut S,
        scope: Id,
        subject: VerifyingKey,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Collection<SimpleArchive>>
    where
        S: CollectionStoreExt + SnapshotSource,
        S::Snapshot: StoreRead + triblespace::core::repo::async_store::AsyncBlobStoreGet,
    {
        if self.selection.is_none() {
            return crate::collection_names::open_configured_acquiring(
                store, scope, subject, runtime,
            );
        }
        let handle = self.collection_handle(scope)?.expect("explicit route");
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        crate::collection_names::open_workspace_read_in(&reader, subject, handle)
    }

    /// Resident counterpart for code already inside a runtime boundary.
    /// Its acquiring preflight must happen outside that boundary.
    pub fn open_collection_local<S>(
        &self,
        store: &mut S,
        scope: Id,
        subject: VerifyingKey,
    ) -> Result<Collection<SimpleArchive>>
    where
        S: CollectionStoreExt + SnapshotSource,
        S::Snapshot: BlobStoreGet + CollectionRead,
    {
        if self.selection.is_none() {
            return crate::collection_names::open_configured(store, scope, subject);
        }
        let handle = self.collection_handle(scope)?.expect("explicit route");
        crate::collection_names::open_workspace_in(&store.snapshot()?, handle)
    }

    /// Open a publication destination. Explicit workspaces require WRITE at
    /// the action boundary, while raw collection publication remains an
    /// unconditional grow-only ledger operation and CLI behavior is unchanged.
    pub fn open_collection_write<S>(
        &self,
        store: &mut S,
        scope: Id,
        subject: VerifyingKey,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<Collection<SimpleArchive>>
    where
        S: CollectionStoreExt + SnapshotSource,
        S::Snapshot: StoreRead + triblespace::core::repo::async_store::AsyncBlobStoreGet,
    {
        self.require_run_write()?;
        if self.selection.is_none() {
            return crate::collection_names::open_configured_acquiring(
                store, scope, subject, runtime,
            );
        }
        let handle = self.collection_handle(scope)?.expect("explicit route");
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        crate::collection_names::open_workspace_write_in(&reader, subject, handle)
    }

    /// Secrets keeps its separate key-delivery policy and local-wrap
    /// possession semantics. Routing must not create a plain private root in
    /// place of that policy, nor add a READ gate to an already delivered wrap.
    pub fn open_secrets_collection<S>(
        &self,
        store: &mut S,
        subject: VerifyingKey,
        runtime: &Arc<tokio::runtime::Runtime>,
        write: bool,
    ) -> Result<crate::secrets::storage::SecretsCollection>
    where
        S: CollectionStoreExt + SnapshotSource,
        S::Snapshot: StoreRead + triblespace::core::repo::async_store::AsyncBlobStoreGet,
    {
        if write {
            self.require_run_write()?;
        }
        if self.selection.is_none() {
            return open_secrets_collection_acquiring(store, subject, runtime);
        }
        let scope = crate::secrets::DEFAULT_SCOPE_ID;
        let handle = self.collection_handle(scope)?.expect("explicit route");
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let source = if write {
            crate::collection_names::open_workspace_write_in(&reader, subject, handle)?
        } else {
            crate::collection_names::open_workspace_in(&reader, handle)?
        };
        crate::secrets::storage::SecretsCollection::from_source(store, source)
            .context("register maintained Secrets descriptors")
    }

    /// READ controls replication, not possession of delivered wraps. A
    /// switched node can still name its original private Secrets root. Without
    /// a historical identity the root must be selected explicitly: an ordinary
    /// keyed private descriptor would omit the separate delivery policy.
    pub(crate) fn open_secrets_read_as(
        &self,
        store: &mut FacultyStore,
        node: &NodeId,
        runtime: &Arc<tokio::runtime::Runtime>,
    ) -> Result<crate::secrets::storage::SecretsCollection> {
        if let Some(place) = node.place() {
            return self.open_secrets_collection(store, place, runtime, false);
        }
        let scope = crate::secrets::DEFAULT_SCOPE_ID;
        let handle = self
            .collection_handle(scope)?
            .context("a typed-only node needs an explicit Secrets collection")?;
        let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
        let source = if self.selection.is_some() {
            crate::collection_names::open_workspace_in(&reader, handle)?
        } else {
            crate::collection_names::open_exact_in(&reader, scope, handle)?
        };
        crate::secrets::storage::SecretsCollection::from_source(store, source)
    }

    /// Retain one store across a compound operation without holding a borrow
    /// over parsing, external I/O or output. A CLI creates and closes a local
    /// owner for this scope; an already-shared application owner is reused and
    /// remains open afterward. Nested scopes therefore preserve ownership.
    pub fn scope<T>(&self, operation: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        if self.shared.is_some() {
            return operation(self);
        }
        let storage = self.retained();
        let result = operation(&storage);
        storage.finish(result)
    }

    /// [`Self::scope`] for the whole body of a one-shot CLI process, which
    /// exits once this returns. Its store is closed with
    /// [`Pile::close_for_process_exit`]: flushed and unlocked as usual, its
    /// memory then left to process exit rather than freed leaf by leaf.
    /// An application owner is reused and stays open, as with [`Self::scope`],
    /// and only the first such scope in a process abandons anything, so a
    /// repeated call never accumulates abandoned stores.
    pub fn scope_to_exit<T>(&self, operation: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        use std::sync::atomic::{AtomicBool, Ordering};
        static ABANDONED: AtomicBool = AtomicBool::new(false);
        if self.shared.is_some() || ABANDONED.swap(true, Ordering::Relaxed) {
            return self.scope(operation);
        }
        let storage = self.retained();
        let result = operation(&storage);
        let session = {
            let mut state = storage
                .shared
                .as_ref()
                .expect("a retained owner is shared")
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            let session = state.session.take();
            if let Backing::Borrowed(slot) = &mut state.backing {
                slot.take();
            }
            session
        };
        let close = match session {
            Some(session) => session.close_for_process_exit(),
            None => Ok(()),
        };
        finish_close(result, close)
    }

    /// Enter the shared session, opening its store as `host` the first time.
    ///
    /// Every entry loads the signer again from the same paths, so the host is
    /// one key for the session's life unless the key file itself is replaced
    /// under a running process. That is refused rather than served: the
    /// store's fold would keep believing the old key's merges while every
    /// carry signed with the new one failed, reads quietly wide and writes
    /// loudly broken. Restarting opens the store as the new key.
    fn with_session<T>(
        &self,
        host: Host,
        operation: impl FnOnce(&mut Session) -> Result<T>,
    ) -> Result<T> {
        let session = self
            .shared
            .as_ref()
            .expect("shared storage owner")
            .lock()
            .map_err(|_| anyhow!("shared faculty store is poisoned"))?;
        self.with_session_guard(session, host, operation)
    }

    fn with_session_guard<T>(
        &self,
        mut state: std::sync::MutexGuard<'_, SharedState>,
        host: Host,
        operation: impl FnOnce(&mut Session) -> Result<T>,
    ) -> Result<T> {
        if state.session.is_none() {
            let runtime = Arc::new(runtime()?);
            let (store, owns_pile) = match &state.backing {
                Backing::Owned => (self.open_owned_store(host)?, true),
                Backing::Borrowed(Some((shared_pile, expected_host))) => {
                    anyhow::ensure!(
                        *expected_host == host,
                        "borrowed pile host key mismatch (opened as {expected_host}, requested {host})",
                    );
                    (self.store_over(shared_pile.clone())?, false)
                }
                Backing::Borrowed(None) => {
                    anyhow::bail!("borrowed shared pile storage has already been closed");
                }
            };
            state.session = Some(Session {
                store: Some(store),
                runtime,
                host,
                owns_pile,
                checked: None,
            });
        }
        let opened_as = state.session.as_ref().expect("initialized above").host;
        if opened_as != host {
            anyhow::bail!(
                "the durable signing key changed while the shared faculty store was open \
                 (opened as {opened_as}, now {host}); restart the process to open it as the new key",
            );
        }
        // MCP reports a handler panic and keeps serving. Drop the ownership
        // guard normally before resuming that panic so a failed handler does
        // not poison the connection for every later tool call.
        let result = catch_unwind(AssertUnwindSafe(|| {
            operation(state.session.as_mut().expect("initialized above"))
        }));
        drop(state);
        match result {
            Ok(result) => result,
            Err(panic) => resume_unwind(panic),
        }
    }

    /// Borrow the live store and its runtime for one operation.
    /// Take fresh snapshots at the point of use; never retain a selected view
    /// here. Do not recursively enter this owner from the callback.
    pub fn with_store<T>(
        &self,
        operation: impl FnOnce(
            &mut FacultyStore,
            &SigningKey,
            &Arc<tokio::runtime::Runtime>,
        ) -> Result<T>,
    ) -> Result<T> {
        let key = self.node_key()?;
        let signer = self.compat_signer(&key)?;
        self.with_store_on(key.id().host(), signer, operation)
    }

    /// [`Self::with_store`] as a legacy signer already loaded and pin-checked
    /// by [`Self::node_signer`], so one operation loads its key once.
    pub(crate) fn with_store_as<T>(
        &self,
        signer: SigningKey,
        operation: impl FnOnce(
            &mut FacultyStore,
            &SigningKey,
            &Arc<tokio::runtime::Runtime>,
        ) -> Result<T>,
    ) -> Result<T> {
        self.with_store_on(Host::Legacy(signer.verifying_key()), signer, operation)
    }

    /// The compatibility path's body: a store whose fold is the node's
    /// `host`, and `signer` handed to the faculty.
    fn with_store_on<T>(
        &self,
        host: Host,
        signer: SigningKey,
        operation: impl FnOnce(
            &mut FacultyStore,
            &SigningKey,
            &Arc<tokio::runtime::Runtime>,
        ) -> Result<T>,
    ) -> Result<T> {
        if self.shared.is_some() {
            return self.with_session(host, |session| {
                let store = session.store.as_mut().expect("open store");
                self.validate_workspace_checked(store, host, &mut session.checked)?;
                operation(store, &signer, &session.runtime)
            });
        }
        let runtime = Arc::new(runtime()?);
        let mut store = self.open_owned_store(host)?;
        let result = self
            .validate_workspace_at(&mut store)
            .and_then(|()| operation(&mut store, &signer, &runtime));
        finish_close(result, store.close().context("close faculty store"))
    }

    /// The keyed writer's entry point. The operation gets the store and the
    /// node key the Storage writes as, never a key of its own:
    /// [`Authored::commit`] signs as the node, legacy or keyed. There is no
    /// fallback to the compatibility path on any failure.
    pub fn with_authored<T>(
        &self,
        operation: impl FnOnce(&mut Authored<'_>, &Arc<tokio::runtime::Runtime>) -> Result<T>,
    ) -> Result<T> {
        let key = self.node_key()?;
        let host = key.id().host();
        if self.shared.is_some() {
            return self.with_session(host, |session| {
                let store = session.store.as_mut().expect("open store");
                self.validate_workspace_checked(store, host, &mut session.checked)?;
                let runtime = session.runtime.clone();
                operation(&mut Authored::for_storage(store, &key, self), &runtime)
            });
        }
        let runtime = Arc::new(runtime()?);
        let mut store = self.open_owned_store(host)?;
        let result = self
            .validate_workspace_at(&mut store)
            .and_then(|()| operation(&mut Authored::for_storage(&mut store, &key, self), &runtime));
        finish_close(result, store.close().context("close faculty store"))
    }

    /// One observation step over an existing shared owner. A busy owner is
    /// not an error and does not wait on the mutex: the caller can check its
    /// cancellation/deadline before retrying. This never creates a second store.
    /// First opening and synchronous work inside the callback are not preempted.
    pub fn try_with_store<T>(
        &self,
        operation: impl FnOnce(
            &mut FacultyStore,
            &SigningKey,
            &Arc<tokio::runtime::Runtime>,
        ) -> Result<T>,
    ) -> Result<Option<T>> {
        let key = self.node_key()?;
        let signer = self.compat_signer(&key)?;
        self.try_with_workspace(&mut None, key.id().host(), |store, runtime| {
            operation(store, &signer, runtime)
        })
    }

    /// [`Self::try_with_store`] as the node `host` loaded once: an observer
    /// borrows many times a second, and reading the key file on every borrow
    /// is work no borrow needs.
    fn try_with_workspace<T>(
        &self,
        checked: &mut Option<borrowed::CheckedWorkspace>,
        host: Host,
        operation: impl FnOnce(&mut FacultyStore, &Arc<tokio::runtime::Runtime>) -> Result<T>,
    ) -> Result<Option<T>> {
        let shared = self
            .shared
            .as_ref()
            .ok_or_else(|| anyhow!("observation steps require a retained storage owner"))?;
        let session = match shared.try_lock() {
            Ok(session) => session,
            Err(std::sync::TryLockError::WouldBlock) => return Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => {
                anyhow::bail!("shared faculty store is poisoned");
            }
        };
        self.with_session_guard(session, host, |session| {
            if self.selected_workspace().is_some() {
                let snapshot = session.store.as_mut().expect("open store").snapshot()?;
                borrowed::CheckedWorkspace::validate(checked, self, snapshot, host)?;
            }
            operation(
                session.store.as_mut().expect("open store"),
                &session.runtime,
            )
        })
        .map(Some)
    }

    /// Borrow the same local backend for operations which use resident-only
    /// Pile/PileSnapshot APIs. This does not start the peer or silently add
    /// network acquisition to such operations. Do not re-enter the peer while
    /// its local-backend guard is held.
    pub fn with_pile<T>(
        &self,
        operation: impl FnOnce(&mut Pile, &SigningKey) -> Result<T>,
    ) -> Result<T> {
        let key = self.node_key()?;
        let host = key.id().host();
        let signer = self.compat_signer(&key)?;
        if self.shared.is_some() {
            return self.with_session(host, |session| {
                let shared = session.store.as_ref().expect("open store").store().clone();
                shared.with_pile(|pile| {
                    pile.refresh()
                        .map_err(|error| pile_read_error(&self.pile, error))?;
                    self.validate_workspace_at(pile)?;
                    let result = catch_unwind(AssertUnwindSafe(|| operation(pile, &signer)));
                    match result {
                        Ok(result) => result,
                        Err(panic) => resume_unwind(panic),
                    }
                })
            });
        }
        let mut pile = match host {
            Host::Legacy(legacy) => open_pile_strict_as(&self.pile, legacy)?,
            Host::Keyed(handle) => open_pile_strict_as_keyed(&self.pile, handle)?,
            Host::Switched { place, handle } => {
                open_pile_strict_as_switched(&self.pile, place, handle)?
            }
        };
        let result = self
            .validate_workspace_at(&mut pile)
            .and_then(|()| operation(&mut pile, &signer));
        finish_pile(pile, result)
    }

    /// Close an initialized shared store once, leaving unopened configuration
    /// untouched. One-shot operations already report their own close errors.
    pub fn close(&self) -> Result<()> {
        let Some(shared) = &self.shared else {
            return Ok(());
        };
        // A failed/panicking handler must not prevent shutdown from attempting
        // to close the owned file and report a persistence error.
        let session = {
            let mut state = shared.lock().unwrap_or_else(|error| error.into_inner());
            let session = state.session.take();
            if let Backing::Borrowed(slot) = &mut state.backing {
                slot.take();
            }
            session
        };
        match session {
            Some(session) => session.close(),
            None => Ok(()),
        }
    }

    /// Preserve both a transport/operation failure and any shutdown failure.
    pub fn finish<T>(&self, result: Result<T>) -> Result<T> {
        finish_close(result, self.close())
    }
}

fn finish_close<T>(result: Result<T>, close: Result<()>) -> Result<T> {
    match (result, close) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) | (Err(error), Ok(())) => Err(error),
        (Err(error), Err(close_error)) => {
            Err(error.context(format!("closing storage also failed: {close_error:#}")))
        }
    }
}

/// Exercise actual close aggregation from owned-call tests without live I/O failure.
#[cfg(test)]
pub(crate) fn finish_close_for_test<T>(result: Result<T>, close: Result<()>) -> Result<T> {
    finish_close(result, close)
}

/// Enter the async I/O boundary of a foreground command.
pub fn runtime() -> Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("create faculty I/O runtime")
}

/// Run a pure read, acquiring only the exact blobs that it asks for.
///
/// Capture the command's already-frozen facts/support in `read`. The argument
/// is its blob reader: acquisition may replace this reader with a later
/// resident snapshot. It must not be used to choose a newer collection frontier
/// or application evaluation time. Report output and publish facts
/// only after this function succeeds, since the read may run more than once.
pub async fn read<S, T>(
    store: &mut S,
    snapshot: &S::Snapshot,
    mut read: impl FnMut(&S::Snapshot) -> Result<T>,
) -> Result<T>
where
    S: SnapshotSource + AsyncBlobStoreAcquire,
    S::Snapshot: BlobStoreList,
{
    let mut reader = snapshot.clone();
    loop {
        let error = match read(&reader) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        // A blob missing beneath a Resolution is that fault's diagnosis, not
        // a blob to acquire.
        let cause: &(dyn std::error::Error + 'static) = error.as_ref();
        let Some(missing) = triblespace::core::repo::recovery_chain(cause)
            .find_map(|error| error.downcast_ref::<MissingBlob>())
            .copied()
        else {
            return Err(error);
        };
        // A closure still consulting an older snapshot must fail, not acquire
        // the same already-resident bytes forever. Only an actual miss from
        // the supplied blob reader can advance this operation.
        if reader.contains_blob(missing.handle)? {
            return Err(error);
        }
        if store.acquire(missing.handle).await?.is_none() {
            return Err(error);
        }
        reader = store.snapshot()?;
    }
}

/// Asked of the error of ONE payload read by a presentation: `Some(reason)`
/// when that payload cannot be had in this observation, so the presentation
/// leaves out what depends on it and reports `reason`; None when the error
/// must fail the presentation.
pub type Unreadable<'a> = dyn Fn(&anyhow::Error) -> Option<String> + 'a;

/// [`read`] for a presentation that shows what it can.
///
/// `render` receives an [`Unreadable`] test for the error of each payload
/// read it makes. Exactly two kinds of error may leave a payload out:
///
/// - a missing blob whose acquisition was attempted and lost, reported as
///   `no provider` (from a store that asks other holders; one that asks the
///   pile's owner names the peers the owner's completed lookup contacted),
///   `owner unavailable: <cause>` (no owner answered, so nothing was looked
///   up), `not resident` (from a store that answers from its own blobs
///   alone, which says nothing of other holders) or
///   `acquisition failed: <cause>`;
/// - bytes that cannot be decoded as the payload's encoding, reported as
///   `undecodable: <cause>`.
///
/// Every other error fails the presentation.
///
/// A blob missing for the first time is left out of that pass provisionally
/// and recorded. After the pass, every missing blob the closure SURFACED in
/// it (asked `unreadable` about, or propagated) is acquired, one after
/// another since acquisition borrows the store, and the presentation renders
/// again with what arrived. The number of passes therefore depends on the
/// closure: one that asks about every payload it needs surfaces them all at
/// once, while one that stops at its first error, nests a strict reader, or
/// only reaches some payloads through others that just arrived, surfaces
/// them a few at a time and needs a pass for each round.
pub async fn read_presentable<S, T>(
    store: &mut S,
    snapshot: &S::Snapshot,
    mut render: impl FnMut(&S::Snapshot, &Unreadable<'_>) -> Result<T>,
) -> Result<T>
where
    S: SnapshotSource + AsyncBlobStoreAcquire,
    S::Snapshot: BlobStoreList,
{
    // Neither looks beneath a Resolution: its cause is that fault's diagnosis.
    let missing = |error: &anyhow::Error| {
        let error: &(dyn std::error::Error + 'static) = error.as_ref();
        triblespace::core::repo::recovery_chain(error)
            .find_map(|error| error.downcast_ref::<MissingBlob>())
            .map(|missing| missing.handle)
    };
    let undecodable = |error: &anyhow::Error| {
        let error: &(dyn std::error::Error + 'static) = error.as_ref();
        triblespace::core::repo::recovery_chain(error)
            .find_map(|error| error.downcast_ref::<anybytes::view::ViewError>())
            .map(|error| format!("undecodable: {error}"))
    };
    // Why each blob whose acquisition was attempted and lost is absent.
    let mut lost = BTreeMap::new();
    let mut reader = snapshot.clone();
    loop {
        let pending = std::cell::RefCell::new(BTreeSet::new());
        let result = render(&reader, &|error| match missing(error) {
            Some(handle) => Some(lost.get(&handle).cloned().unwrap_or_else(|| {
                pending.borrow_mut().insert(handle);
                "acquisition pending".to_owned()
            })),
            None => undecodable(error),
        });
        let mut pending = pending.into_inner();
        match result {
            Ok(value) if pending.is_empty() => return Ok(value),
            Ok(_) => {}
            Err(error) => match missing(&error) {
                Some(handle) if !lost.contains_key(&handle) => {
                    pending.insert(handle);
                }
                _ => return Err(error),
            },
        }
        let mut arrived = false;
        for handle in pending {
            // As in `read`: a closure reading through another reader must
            // fail rather than acquire resident bytes forever.
            if reader.contains_blob(handle)? {
                anyhow::bail!(
                    "presentation missed blob {} that its own reader holds",
                    hex::encode(handle.raw)
                );
            }
            // A store that asks an owner knows more than its result: whether
            // the owner was there at all, and whom its lookup contacted.
            match store.acquire(handle).await {
                Ok(Some(_)) => arrived = true,
                Ok(None) => {
                    let reason = store.explain_miss(handle).unwrap_or_else(|| {
                        if store.acquires_remotely() {
                            "no provider".to_owned()
                        } else {
                            "not resident, and this process fetches nothing from elsewhere"
                                .to_owned()
                        }
                    });
                    lost.insert(handle, reason);
                }
                Err(error) => {
                    let reason = store
                        .explain_miss(handle)
                        .unwrap_or_else(|| format!("acquisition failed: {error}"));
                    lost.insert(handle, reason);
                }
            }
        }
        if arrived {
            reader = store.snapshot()?;
        }
    }
}

/// Open the live store over a pile, with no host: the fold believes no
/// MERGE, so every believed foundation is its own frontier node. Right for a
/// reader that holds no key; anything that publishes or reads through merges
/// opens with [`open_store_as`].
///
/// This process has no transport identity: a miss is asked of the pile's
/// owner, or is `owner unavailable` ([`FacultyStore`]).
pub fn open_store(path: &Path) -> Result<FacultyStore> {
    foreground_store(SharedPile::new(open_pile_strict(path)?), path)
}

/// A foreground store over `pile`, opened from `path`, that asks the pile's
/// owner to acquire what is not here. It mints no endpoint.
fn foreground_store(pile: SharedPile, path: &Path) -> Result<FacultyStore> {
    #[cfg(unix)]
    {
        FacultyStore::delegating(pile, path)
            .with_context(|| format!("name the owner socket of {}", path.display()))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        Ok(FacultyStore::local(pile))
    }
}

/// [`open_store`] as `host`, the durable key the caller signs with: the fold
/// believes the MERGEs `host` signed and no other key's, so the caller's own
/// carries are believed and its reads attach its own merges. A miss is asked
/// of the pile's owner, as in [`open_store`].
pub fn open_store_as(path: &Path, host: VerifyingKey) -> Result<FacultyStore> {
    foreground_store(SharedPile::new(open_pile_strict_as(path, host)?), path)
}

/// Open the explicitly configured Secrets policy boundary for publication.
///
/// `TRIBLESPACE_COLLECTION_SECRETS` selects an exact shared source descriptor;
/// otherwise a signer-private `secrets` descriptor is registered with an
/// explicit, separate key-delivery policy under that owner.
/// This selects the exact descriptor but deliberately performs no admission
/// check: local publication is unconditional, and WRITE admission is applied
/// when collection snapshots admit commits.
pub fn open_secrets_collection<S>(
    store: &mut S,
    subject: VerifyingKey,
) -> Result<crate::secrets::storage::SecretsCollection>
where
    S: CollectionStoreExt + SnapshotSource,
    S::Snapshot: BlobStoreGet,
{
    let scope = crate::secrets::DEFAULT_SCOPE_ID;
    let Some(handle) = crate::collection_names::configured_handle(scope)? else {
        return crate::secrets::storage::SecretsCollection::register(
            store,
            crate::collection_names::require_name(scope),
            crate::collection_names::private_policy(subject).with_capability(
                crate::secrets::key_delivery_definition(),
                triblespace::core::collection::AdmissionPolicy::direct(subject),
            ),
        )
        .context("register signer-private Secrets descriptor with key-delivery policy");
    };
    let snapshot = store
        .snapshot()
        .context("freeze configured Secrets descriptor")?;
    let source = crate::collection_names::open_exact_in(&snapshot, scope, handle)
        .context("open configured Secrets source collection")?;
    drop(snapshot);
    crate::secrets::storage::SecretsCollection::from_source(store, source)
        .context("register maintained Secrets collection descriptors")
}

/// Open the explicitly configured Secrets policy boundary for local reads.
///
/// Collection READ controls encrypted-evidence replication, not opening an
/// already-delivered local wrap. This retains exact descriptor/type/name
/// selection and ordinary signed WRITE admission of the facts, but adds no
/// READ or key-delivery expiry check to decryption by possession. An unset
/// override registers an explicit signer-private key-delivery policy.
pub fn open_secrets_collection_read<S>(
    store: &mut S,
    subject: VerifyingKey,
) -> Result<crate::secrets::storage::SecretsCollection>
where
    S: CollectionStoreExt + SnapshotSource,
    S::Snapshot: BlobStoreGet,
{
    open_secrets_collection(store, subject)
}

/// Open Secrets at a synchronous acquisition boundary. This preserves its
/// explicit private key-delivery policy and local-wrap possession semantics:
/// acquiring exact descriptor/name bytes adds no READ or expiry check.
pub fn open_secrets_collection_acquiring<S>(
    store: &mut S,
    subject: VerifyingKey,
    runtime: &Arc<tokio::runtime::Runtime>,
) -> Result<crate::secrets::storage::SecretsCollection>
where
    S: CollectionStoreExt + SnapshotSource,
    S::Snapshot: BlobStoreGet + triblespace::core::repo::async_store::AsyncBlobStoreGet,
{
    let scope = crate::secrets::DEFAULT_SCOPE_ID;
    let Some(handle) = crate::collection_names::configured_handle(scope)? else {
        return open_secrets_collection(store, subject);
    };
    let snapshot = store
        .snapshot()
        .context("freeze configured Secrets descriptor")?;
    let reader = AcquiringReader::new(snapshot, Arc::clone(runtime));
    let source = crate::collection_names::open_exact_in(&reader, scope, handle)
        .context("open configured Secrets source collection")?;
    crate::secrets::storage::SecretsCollection::from_source(store, source)
        .context("register maintained Secrets collection descriptors")
}

/// Canonical records currently known for one scoped target collection.
///
/// Discovery classifies trusted local records without repeating signature
/// verification. It does not assign WRITE authority: collection observation
/// decides which writers' signed assertions and equations are usable.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TargetDiscovery {
    commits: Vec<CollectionCommit>,
    merges: Vec<CollectionMerge>,
    derives: Vec<CollectionDerive>,
}

impl TargetDiscovery {
    /// Retained signed commits targeting this collection, in deterministic
    /// store order.
    pub fn commits(&self) -> &[CollectionCommit] {
        &self.commits
    }

    /// Retained signed merge claims, in deterministic store order.
    /// WRITE admission has not been evaluated here.
    pub fn merges(&self) -> &[CollectionMerge] {
        &self.merges
    }

    /// Retained signed derive claims whose target is this collection,
    /// in deterministic store order. WRITE admission is not evaluated here.
    pub fn derives(&self) -> &[CollectionDerive] {
        &self.derives
    }
}

/// Discover one target directly through the native collection-record store.
///
/// `scope` resolves the faculty's canonical name. Without an exact override,
/// `authority` seeds the descriptor's direct READ and WRITE policies; with an
/// override, the selected descriptor keeps its own immutable policies. The
/// returned handle selects records. No definition registry, blob scan, or
/// legacy pin lookup participates in target discovery.
pub fn discover_target<S>(
    store: &mut S,
    scope: Id,
    authority: VerifyingKey,
) -> Result<TargetDiscovery>
where
    S: CollectionStoreExt + SnapshotSource,
    <S as SnapshotSource>::Snapshot: BlobStoreGet + CapabilityProofRead + CollectionRead,
{
    let collection = crate::collection_names::open_configured(store, scope, authority)
        .context("open target collection descriptor")?;
    let snapshot = store
        .snapshot()
        .context("freeze target collection store snapshot")?;
    let selectors = std::collections::BTreeSet::from([CollectionRecordSelector::Collection(
        collection.handle(),
    )]);
    let records = snapshot
        .select_records(&selectors)
        .context("discover native collection records")?;
    let mut commits = Vec::new();
    let mut merges = Vec::new();
    let mut derives = Vec::new();
    for record in records {
        match record {
            CollectionRecord::Commit(commit) => commits.push(commit),
            CollectionRecord::Merge(merge) => merges.push(merge),
            CollectionRecord::Derive(derive) => derives.push(derive),
            // A root collection holds no ATTACH of its own.
            CollectionRecord::Attach(_) => {}
        }
    }

    Ok(TargetDiscovery {
        commits,
        merges,
        derives,
    })
}

/// Read the realized SimpleArchive collection through one coherent store
/// snapshot, returning the support certified by that actual target cover.
pub fn read_fact_collection<S>(
    collection: Collection<SimpleArchive>,
    snapshot: &S,
) -> Result<(TribleSet, Support)>
where
    S: StoreRead,
{
    let observed = snapshot
        .collection(collection)
        .context("attach realized collection")?;
    let support = observed
        .support()
        .context("resolve realized fact collection support")?
        .clone();
    let facts = observed
        .view::<TribleSet>()
        .context("read authorized collection facts")?;
    Ok((facts, support))
}

/// How many foundations `source` stands for in `snapshot` that `view` has no
/// usable leaf for: a view's freshness against its immediate source, as a
/// count.
///
/// Every admitted foundation counts, whether or not its payload is here. A
/// commit whose payload this reader never received, because it holds no
/// source READ or the payload is simply elsewhere, is still missing from the
/// view until its writer derives it, and a reader that could not count it
/// would call a view current that is missing it. A leaf counts only when its
/// output is here: one whose record arrived before its bytes answers for
/// nothing yet, which is also how maintenance schedules it. Each foundation
/// is looked up by its locator in the view's own leaves; two collections'
/// supports are never compared.
pub fn underived<R, S, T>(snapshot: &R, source: Collection<S>, view: Collection<T>) -> Result<usize>
where
    R: StoreRead,
    S: CollectionEncoding,
    T: CollectionEncoding,
{
    let foundations = source
        .admitted(snapshot)
        .context("read the foundations a view's source stands for")?;
    let coverage = snapshot
        .coverage(&BTreeSet::from([view.handle()]))
        .context("read a view's leaves")?;
    let mut underived = 0;
    for locator in foundations.locators().locators() {
        let mut usable = false;
        for output in coverage.leaf_outputs(view.handle(), locator) {
            if snapshot
                .metadata(Handle::<UnknownBlob>::from_hash(output))
                .context("inspect a view leaf's output")?
                .is_some()
            {
                usable = true;
                break;
            }
        }
        if !usable {
            underived += 1;
        }
    }
    Ok(underived)
}

/// How far the Succinct and Rank9 pair attached to a source lags it in one
/// store snapshot: the source foundations no usable attachment reaches yet,
/// per attached collection.
///
/// A foundation without a usable stored attachment remains outside the
/// ordinary fact value, even when its raw bytes are resident. The structured
/// [`attached_facts_read`] reports that pending support. There is no globally
/// consistent state to be current against: a read attaches what is present
/// and reports this, it never waits or refuses.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct FactLag {
    /// Source foundations no Succinct attachment reaches.
    pub succinct: usize,
    /// Source foundations no Rank9 attachment reaches.
    pub rank9: usize,
}

impl FactLag {
    /// Measure the pair attached to `source` in `snapshot`.
    pub fn of<R>(
        snapshot: &R,
        _source: Collection<SimpleArchive>,
        succinct: Collection<SuccinctArchiveBlob>,
        rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    ) -> Result<Self>
    where
        R: StoreRead,
    {
        Ok(Self {
            succinct: snapshot
                .attached(succinct)
                .context("read the Succinct attachments")?
                .residual()
                .len(),
            rank9: snapshot
                .attached(rank9)
                .context("read the Rank9 attachments")?
                .residual()
                .len(),
        })
    }

    /// Whether every source foundation the snapshot knows of is reached by
    /// an attachment in both collections.
    pub const fn is_current(self) -> bool {
        self.succinct == 0 && self.rank9 == 0
    }
}

impl std::fmt::Display for FactLag {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "{} source foundation(s) not yet attached to Succinct, {} not yet attached to Rank9",
            self.succinct, self.rank9
        )
    }
}

/// Read the facts a source holds here through its attached Rank9 cover.
///
/// The stored attached cover is taken as the snapshot has it. A foundation
/// without a usable attachment is left out, even when its raw bytes are here.
/// Use [`attached_facts_read`] to retain the explicit pending support, or
/// [`acquire_facts`] where a partial answer would invalidate a decision.
/// Reads never construct an index or publish an attachment.
///
/// A trait so the read is a method on whatever snapshot the caller holds,
/// owned or borrowed; [`attached_facts`] reads an attached read already
/// taken.
pub trait FactRead: StoreRead + Sized {
    /// The facts of the source `rank9` is attached to, as this snapshot
    /// holds them.
    fn read_facts(
        &self,
        rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    ) -> Result<FactArchive> {
        attached_facts(
            &self
                .attached(rank9)
                .context("attach the Rank9 fact cover")?,
        )
    }
}

impl<R: StoreRead> FactRead for R {}

/// Select once and read stored fact attachments through an exact-byte reader.
/// The support/cover never changes while selected payloads are acquired;
/// unrepresented foundations cause this strict read to refuse.
pub fn acquire_facts<R: StoreRead>(
    reader: &R,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<FactArchive> {
    acquire_attached_facts(
        &reader
            .attached_acquiring(rank9)
            .context("select Rank9 fact cover")?,
    )
}

/// [`acquire_facts`] for a caller that answers from what is here rather than
/// refusing: the facts, and the foundations this observation omits beside
/// them. Acquisition reads the selected stored cover, as in [`acquire_facts`].
/// A foundation without a usable persisted attachment stays unread even when
/// its raw bytes are resident. Reads do not build or maintain attachments.
/// Storage errors and invalid selected attachment bytes still fail the read.
///
/// This is the ordinary read: answer with what was read,
/// and say what could not be loaded ([`unread_foundations_note`]) instead of
/// refusing the whole collection for one absent foundation. A count, a list
/// or a cover read this way is the answer over what is here, and the note
/// beside it keeps it from claiming more. Keep [`acquire_facts`] only where
/// absence would invalidate a decision that cannot be taken back -- a write
/// that supersedes what it saw, or a side effect such as speaking a say
/// request no outcome has settled.
pub fn acquire_facts_read<R: StoreRead>(
    reader: &R,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<AttachedRead<FactArchive>> {
    succinctarchive_union::read_attached_acquiring(
        &reader
            .attached_acquiring(rank9)
            .context("select Rank9 fact cover")?,
    )
    .context("acquire the selected Rank9 facts")
}

/// [`acquire_attached_facts`] over what is here: the facts of an already
/// selected observation, and the foundations it omits beside them, as
/// [`acquire_facts_read`] answers.
pub fn acquire_attached_facts_read<R: StoreRead>(
    attached: &AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<AttachedRead<FactArchive>> {
    Ok(succinctarchive_union::read_attached_acquiring(attached)?)
}

/// An answer read over what is here, with the notes of what the read could
/// not load ([`unread_foundations_note`]) carried beside it. It reads as the
/// answer itself; a frontend delivers the notes with it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Noted<T> {
    pub value: T,
    pub notes: Vec<String>,
}

impl<T> Noted<T> {
    /// An answer whose read was complete.
    pub fn complete(value: T) -> Self {
        Self {
            value,
            notes: Vec::new(),
        }
    }

    /// The same notes beside another answer derived from this one.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> Noted<U> {
        Noted {
            value: f(self.value),
            notes: self.notes,
        }
    }
}

impl<T> std::ops::Deref for Noted<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.value
    }
}

impl<T: std::fmt::Display> std::fmt::Display for Noted<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.value.fmt(formatter)
    }
}

impl PartialEq<Noted<String>> for String {
    fn eq(&self, other: &Noted<String>) -> bool {
        *self == other.value
    }
}

impl PartialEq<String> for Noted<String> {
    fn eq(&self, other: &String) -> bool {
        self.value == *other
    }
}

impl PartialEq<&str> for Noted<String> {
    fn eq(&self, other: &&str) -> bool {
        self.value == *other
    }
}

/// [`acquire_facts_read`] for a caller collecting notes: the facts read here,
/// and a note in `notes` naming `label`'s foundations that could not be
/// loaded ([`unread_foundations_note`]).
pub fn acquire_facts_noted<R: StoreRead>(
    reader: &R,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    label: &str,
    notes: &mut Vec<String>,
) -> Result<FactArchive> {
    let (facts, unread) = acquire_facts_read(reader, rank9)?.into_parts();
    notes.extend(unread_foundations_note(label, &unread));
    Ok(facts)
}

/// [`acquire_attached_facts_read`] for a caller collecting notes, as
/// [`acquire_facts_noted`] does.
pub fn acquire_attached_facts_noted<R: StoreRead>(
    attached: &AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>,
    label: &str,
    notes: &mut Vec<String>,
) -> Result<FactArchive> {
    let (facts, unread) = acquire_attached_facts_read(attached)?.into_parts();
    notes.extend(unread_foundations_note(label, &unread));
    Ok(facts)
}

/// `error`, with each note of what its read could not load as context: a
/// thing not found may be in one of them.
pub fn with_unread_notes(error: anyhow::Error, notes: &[String]) -> anyhow::Error {
    notes
        .iter()
        .fold(error, |error, note| error.context(note.clone()))
}

/// A note naming the foundations of `label`'s collection a read could not
/// load, for the caller to deliver beside its answer, or `None` when the read
/// was complete. Names at most eight, as [`IncompleteAttachedRead`] does.
pub fn unread_foundations_note(label: &str, unread: &Support<SimpleArchive>) -> Option<String> {
    unread_handles_note(label, unread.members(), unread.len())
}

/// [`unread_foundations_note`] for foundations a caller found unreadable one
/// by one rather than through an attached read: `count` handles, of which
/// `handles` yields at least the first eight.
pub fn unread_handles_note(
    label: &str,
    handles: impl IntoIterator<Item = triblespace::core::inline::Inline<Handle<SimpleArchive>>>,
    count: usize,
) -> Option<String> {
    if count == 0 {
        return None;
    }
    let named = handles
        .into_iter()
        .take(8)
        .map(|handle| hex::encode(handle.raw))
        .collect::<Vec<_>>()
        .join(", ");
    let more = count.saturating_sub(8);
    Some(format!(
        "{} foundation(s) of {label} could not be loaded, so this answer omits whatever \
         they hold: {named}{}",
        count,
        if more > 0 {
            format!(" (+{more} more)")
        } else {
            String::new()
        },
    ))
}

/// Acquire selected stored bytes of an already-selected fact observation, without
/// selecting again after a cache fill. Refuse a partial operational value;
/// core's `read_attached_acquiring` retains structured unread support for
/// callers deliberately reporting partial observations.
pub fn acquire_attached_facts<R: StoreRead>(
    attached: &AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<FactArchive> {
    require_complete_attached_read(succinctarchive_union::read_attached_acquiring(attached)?)
}

/// Extract an operational value only when every selected foundation was read.
/// This is completeness of this frozen observation, not network synchronization
/// or knowledge of records a peer has not supplied.
pub fn require_complete_attached_read<V>(read: AttachedRead<V>) -> Result<V> {
    let (value, unread) = read.into_parts();
    if unread.is_empty() {
        Ok(value)
    } else {
        Err(IncompleteAttachedRead { unread }.into())
    }
}

/// A selected operational value omits these foundations. Bytes or mapping
/// dependencies may be unavailable, or the mapping may not represent them.
/// This is not `MissingBlob`: actual read/validation failures stay separate.
#[derive(Debug)]
pub struct IncompleteAttachedRead {
    pub unread: Support<SimpleArchive>,
}

impl std::fmt::Display for IncompleteAttachedRead {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let named = self
            .unread
            .members()
            .take(8)
            .map(|handle| hex::encode(handle.raw))
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            formatter,
            "cannot read {} selected foundation(s) of collection {}: {}{}",
            self.unread.len(),
            hex::encode(self.unread.collection().handle().raw),
            named,
            if self.unread.len() > 8 { ", ..." } else { "" },
        )
    }
}

impl std::error::Error for IncompleteAttachedRead {}

/// Async boundary for an already-selected observation. The storage owner
/// remains with the caller; only the exact byte reads run on a blocking task.
pub async fn acquire_attached_facts_async<R>(
    attached: &AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<FactArchive>
where
    R: StoreRead + triblespace::core::repo::async_store::AsyncBlobStoreGet + 'static,
{
    let attached = attached.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || acquire_attached_facts(&attached.acquiring(runtime)))
        .await
        .context("join selected fact acquisition")?
}

/// Async counterpart of the core fixed-observation attached view: the value
/// of the selected stored cover and the residual it leaves unread. This never
/// obtains another store snapshot or silently advances an attention watermark.
pub async fn acquire_attached_read_async<E, V>(
    attached: &AttachedSnapshot<
        impl StoreRead + triblespace::core::repo::async_store::AsyncBlobStoreGet + 'static,
        E,
    >,
) -> Result<(V, Support<SimpleArchive>)>
where
    E: CollectionAttachment + Send,
    V: triblespace::core::collection::TryFromCover<E> + Send + 'static,
{
    let attached = attached.clone();
    let runtime = tokio::runtime::Handle::current();
    tokio::task::spawn_blocking(move || {
        let value = attached
            .acquiring(runtime)
            .view::<V>()
            .map_err(anyhow::Error::new)?;
        Ok((value, attached.residual().clone()))
    })
    .await
    .context("join selected attached acquisition")?
}

/// The facts of an attached Rank9 read already taken, as
/// [`attached_facts`] reads them: the method form, so a caller holding the
/// read retains the stored cover; callers needing pending support use the
/// structured read rather than discarding its `unread` field.
pub trait FactView {
    /// The stored attached cover as one fact archive, without residual building.
    fn facts(&self) -> Result<FactArchive>;
}

impl<R: StoreRead> FactView for AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob> {
    fn facts(&self) -> Result<FactArchive> {
        attached_facts(self)
    }
}

/// [`FactRead::read_facts`] over an attached read already taken: its cover,
/// without building residual foundations from their raw bytes
/// ([`succinctarchive_union::read_attached`]).
pub fn attached_facts<R>(
    attached: &AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<FactArchive>
where
    R: StoreRead,
{
    attached_facts_read(attached).map(AttachedRead::into_value)
}

/// [`attached_facts`], with the residual foundations the read could not
/// include named beside the facts: every foundation without a usable stored
/// attachment. A caller that must tell a
/// complete read from a partial one -- a cache key, a lag report -- reads
/// this.
pub fn attached_facts_read<R>(
    attached: &AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>,
) -> Result<AttachedRead<FactArchive>>
where
    R: StoreRead,
{
    Ok(succinctarchive_union::read_attached(attached)?)
}

/// Settle one read-path upkeep result: what upkeep could not do is the
/// view's lag, not a failure of the read. For a derived view that is an own
/// foundation the mapping could not represent
/// ([`CollectionRealizationError::Unmappable`], raised only after everything
/// else was derived and carried), or own commits owed to a view the signer
/// may not write ([`CollectionRealizationError::UnauthorizedProducer`],
/// which only the per-write ensure raises; maintenance carries such a view
/// and reports nothing); for
/// an attached one, a key that is not the store's host
/// ([`CollectionRealizationError::HostMismatch`]), which attaches nothing. In
/// every case the read selects what is stored and counts the rest
/// ([`FactRead::read_facts`], [`underived`]). Explicit maintenance and a
/// write's [`ensure_downstream`] still name them. Every other error is
/// returned unchanged.
pub fn tolerate_own_lag<T>(
    result: std::result::Result<T, CollectionRealizationError>,
) -> std::result::Result<(), CollectionRealizationError> {
    match result {
        Ok(_)
        | Err(CollectionRealizationError::Unmappable { .. })
        | Err(CollectionRealizationError::UnauthorizedProducer { .. })
        | Err(CollectionRealizationError::HostMismatch { .. }) => Ok(()),
        Err(error) => Err(error),
    }
}

/// Resolve the durable signer path for a pile without touching the filesystem.
pub fn signer_path(pile: &Path, explicit: Option<&Path>) -> PathBuf {
    signing_key_file::resolve_path(explicit, pile)
}

/// Strictly load an existing durable legacy Ed25519 signer.
///
/// This never creates a key and never substitutes an ephemeral identity. A
/// typed ML-DSA-44 key file is refused by name: this operation has no keyed
/// path ([`load_node_signer`] is the form that has one).
pub fn load_signer(pile: &Path, explicit: Option<&Path>) -> Result<SigningKey> {
    match load_node_signer(pile, explicit)? {
        NodeSigner::Legacy(signer) => Ok(signer),
        NodeSigner::Keyed(signer) => Err(anyhow!(
            "durable signing key {} is a typed ML-DSA-44 key ({}); this operation \
             reads and writes only as a legacy Ed25519 key",
            signer_path(pile, explicit).display(),
            hex::encode(signer.public_key().get_handle().raw),
        )),
    }
}

/// A durable node signer, chosen by its key file's validated format.
pub enum NodeSigner {
    /// An untyped legacy Ed25519 seed: every faculty's existing path.
    Legacy(SigningKey),
    /// A typed ML-DSA-44 key: a foreground store opened as its handle, for
    /// keyed reads and keyed attachment upkeep.
    Keyed(Signer),
}

/// Strictly load an existing durable signer by its validated file format,
/// with one open and one read ([`signing_key_file::load_any`]).
///
/// Only a genuine untyped legacy file ([`signing_key_file::Error::LegacyUntyped`])
/// takes the legacy decoding. A typed ML-DSA-44 file is a keyed signer. A
/// typed Ed25519 file is refused by name: no faculty opens one yet, and it is
/// not read as the legacy key it may have been converted from.
pub fn load_node_signer(pile: &Path, explicit: Option<&Path>) -> Result<NodeSigner> {
    let path = signer_path(pile, explicit);
    let loaded = match signing_key_file::load_any(&path) {
        Ok(signing_key_file::LoadedKey::Legacy(signer)) => Ok(NodeSigner::Legacy(signer)),
        Ok(signing_key_file::LoadedKey::Typed(signer)) if signer.scheme() == SCHEME_ML_DSA_44 => {
            Ok(NodeSigner::Keyed(signer))
        }
        Ok(signing_key_file::LoadedKey::Typed(signer)) if signer.scheme() == SCHEME_ED25519 => {
            Err(anyhow!(
                "a typed Ed25519 key file is not supported; faculties open an untyped legacy \
                 Ed25519 key file or a typed ML-DSA-44 key file"
            ))
        }
        Ok(signing_key_file::LoadedKey::Typed(signer)) => Err(anyhow!(
            "a typed key file of scheme {:X} is not supported",
            signer.scheme()
        )),
        Err(error) => Err(anyhow::Error::from(error)),
    };
    loaded.with_context(|| format!("load durable signing key {}", path.display()))
}

/// Explicitly initialize a durable signer, or load the concurrent winner.
///
/// Initialization is separate from ordinary reads and writes so publication
/// cannot silently mint a new identity.
pub fn initialize_signer(pile: &Path, explicit: Option<&Path>) -> Result<SigningKey> {
    let path = signer_path(pile, explicit);
    signing_key_file::init(&path)
        .with_context(|| format!("initialize durable signing key {}", path.display()))
}

/// Open and refresh an existing pile without automatic repair, with no host:
/// the fold believes no MERGE, and every believed foundation stays on its
/// collection's frontier. Correct for any read, only wider, and for a writer
/// of COMMITs, grants or descriptors, which WRITE admits whatever the host; a
/// carry on it refuses to publish, since nothing would believe its merges.
/// Anything that publishes or reads through merges opens as its signer
/// ([`open_pile_signed`]).
pub fn open_pile_strict(path: &Path) -> Result<Pile> {
    refreshed(
        path,
        Pile::open(path).with_context(|| format!("open pile {}", path.display()))?,
    )
}

/// [`open_pile_strict`] as `host`, the durable key the caller signs with: the
/// fold believes the MERGEs `host` signed and no other key's, so the caller's
/// own carries are believed and its reads attach its own merges.
pub fn open_pile_strict_as(path: &Path, host: VerifyingKey) -> Result<Pile> {
    refreshed(
        path,
        Pile::open_as(path, host).with_context(|| format!("open pile {}", path.display()))?,
    )
}

/// [`open_pile_strict_as`] for a keyed host: the fold believes H's keyed
/// ATTACHes only ([`Pile::open_as_keyed`]).
pub fn open_pile_strict_as_keyed(path: &Path, host: Principal) -> Result<Pile> {
    refreshed(
        path,
        Pile::open_as_keyed(path, host).with_context(|| format!("open pile {}", path.display()))?,
    )
}

/// [`open_pile_strict_as`] for a switched node: the fold believes H's keyed
/// ATTACHes, and the MERGEs and legacy ATTACHes of `place`, the retained key
/// from the node's own key directory, on legacy collections only
/// ([`Pile::open_as_switched`]).
pub fn open_pile_strict_as_switched(
    path: &Path,
    place: VerifyingKey,
    host: Principal,
) -> Result<Pile> {
    refreshed(
        path,
        Pile::open_as_switched(path, place, host)
            .with_context(|| format!("open pile {}", path.display()))?,
    )
}

/// Load the durable signer and open the pile as it, in one step: the way a
/// faculty that publishes or reads through merges opens a local pile. The
/// store's host is the key its carries and attachments sign with by
/// construction, so the two cannot drift apart at a call site.
pub fn open_pile_signed(pile: &Path, key: Option<&Path>) -> Result<(Pile, SigningKey)> {
    let signer = load_signer(pile, key)?;
    let opened = open_pile_strict_as(pile, signer.verifying_key())?;
    Ok((opened, signer))
}

fn refreshed(path: &Path, mut pile: Pile) -> Result<Pile> {
    if let Err(error) = pile.refresh() {
        let close = pile.close();
        let mut failure = pile_read_error(path, error);
        if let Err(close_error) = close {
            failure = failure.context(format!(
                "closing pile after failed refresh also failed: {close_error}"
            ));
        }
        return Err(failure);
    }
    Ok(pile)
}

/// Publish one complete fragment into one scoped native collection.
///
/// The signer is loaded before the pile is touched. Facts become collection
/// data, metafacts become signed commit metadata, and the fragment's shared
/// blob store supplies attachments referenced by either channel. Publication
/// is performed only by [`CollectionStoreExt::commit`]; equality of its exact
/// canonical record makes replay idempotent.
pub fn publish_fragment(
    pile_path: &Path,
    key_path: Option<&Path>,
    scope: Id,
    fragment: Fragment,
) -> Result<CollectionCommit> {
    let mut commits = publish_fragments(pile_path, key_path, scope, [fragment])?;
    Ok(commits
        .pop()
        .expect("one input fragment produces one collection commit"))
}

/// Publish a deterministic sequence of complete fragments into one collection.
///
/// This is the authored-commit migration path: the target pile is opened once,
/// each input crosses the same narrow
/// [`CollectionStoreExt::commit`] boundary, and the
/// pile is closed even if a later publication fails. Replaying a prefix or the
/// whole sequence is idempotent because both blobs and collection records are
/// content addressed.
/// Stand in for the maintenance worker on one pile file: open it, carry the
/// `scope` collection's commits through its derived chain with the pile's
/// signer, and close it. A read that follows sees what a write before it
/// published, exactly as it would after the daemon's next pass.
pub fn carry_scope(pile_path: &Path, key_path: Option<&Path>, scope: Id) -> Result<()> {
    let (mut pile, signer) = open_pile_signed(pile_path, key_path)?;
    let collection =
        crate::collection_names::open_configured(&mut pile, scope, signer.verifying_key())
            .context("open native collection descriptor")?;
    carry_facts(&mut pile, collection, &signer);
    finish_pile(pile, Ok(()))
}

pub fn publish_fragments(
    pile_path: &Path,
    key_path: Option<&Path>,
    scope: Id,
    fragments: impl IntoIterator<Item = Fragment>,
) -> Result<Vec<CollectionCommit>> {
    let (mut pile, signer) = open_pile_signed(pile_path, key_path)?;
    let collection =
        crate::collection_names::open_configured(&mut pile, scope, signer.verifying_key())
            .context("open native collection descriptor")?;
    let result = (|| {
        let mut commits = Vec::new();
        for fragment in fragments {
            commits.push(
                pile.commit(collection, &signer, fragment)
                    .context("publish native collection fragment")?,
            );
        }
        if !commits.is_empty() {
            drop(
                pollster::block_on(ensure_downstream(&mut pile, collection, &signer))
                    .context("fragments were committed, but ensuring their derived views failed")?,
            );
        }
        Ok(commits)
    })();
    finish_pile(pile, result)
}

/// Render one non-mutating pile read failure without presenting data loss as
/// routine repair.
///
/// A malformed known record and an interrupted append share the same
/// conservative core error. Only an operator inspecting the bytes can decide
/// whether the suffix is disposable, so faculties report evidence and stop.
pub fn pile_read_error(path: &Path, error: ReadError) -> anyhow::Error {
    match error {
        ReadError::CorruptPile { valid_length } => anyhow!(
            "pile {} has a malformed or incomplete known record at byte {valid_length}; this \
             reader cannot prove that the remaining bytes are a disposable torn write. The pile \
             was left unchanged. Upgrade `trible` to the matching current source cohort, then \
             inspect that boundary with `trible pile diagnose record-at {} {valid_length}` before \
             considering any destructive action",
            path.display(),
            path.display()
        ),
        ReadError::UnsupportedRecord { .. } => anyhow!(
            "pile {} contains a record format unsupported by this binary ({error}); this is \
             likely version skew. Upgrade to a reader that recognizes the marker. The pile was \
             left unchanged",
            path.display()
        ),
        other => anyhow!("refresh pile {}: {other}", path.display()),
    }
}

fn finish_pile<T>(pile: Pile, result: Result<T>) -> Result<T> {
    let close = pile.close();
    match (result, close) {
        (Ok(value), Ok(())) => Ok(value),
        (Ok(_), Err(error)) => Err(anyhow!("close pile: {error}")),
        (Err(error), Ok(())) => Err(error),
        (Err(error), Err(close_error)) => {
            Err(error.context(format!("closing pile also failed: {close_error}")))
        }
    }
}

/// Foundations a read cannot simply read, planted in a test pile: one this
/// pile has the signed record of but not the bytes (a commit stranded on
/// another host), and one whose bytes are here and
/// form no archive.
#[cfg(test)]
pub(crate) mod residual_fixture {
    use anyhow::Result;
    use ed25519_dalek::SigningKey;
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::blob::encodings::UnknownBlob;
    use triblespace::core::collection::{
        empty_metadata_handle, Collection, CollectionCommit, CollectionData, CollectionRecord,
        CollectionStore, CollectionStoreExt,
    };
    use triblespace::core::inline::encodings::hash::Handle;
    use triblespace::core::inline::Inline;
    use triblespace::core::repo::memoryrepo::MemoryRepo;
    use triblespace::core::repo::BlobStorePut;
    use triblespace::core::trible::Fragment;

    /// Commit `fragment` into `source` elsewhere and give `pile` only the
    /// signed record: the foundation is admitted here, its bytes are not.
    pub fn strand<S>(
        pile: &mut S,
        source: Collection<SimpleArchive>,
        signer: &SigningKey,
        fragment: Fragment,
    ) -> Result<Inline<Handle<SimpleArchive>>>
    where
        S: CollectionStore,
        S::InsertError: std::error::Error + Send + Sync + 'static,
    {
        let arriving = MemoryRepo::default().commit(source, signer, fragment)?;
        pile.insert(CollectionRecord::Commit(arriving))?;
        Ok(Handle::<SimpleArchive>::from_hash(arriving.data()))
    }

    /// A signed commit into `source` whose bytes are here but are no
    /// archive at all.
    pub fn malformed<S>(
        pile: &mut S,
        source: Collection<SimpleArchive>,
        signer: &SigningKey,
    ) -> Result<Inline<Handle<SimpleArchive>>>
    where
        S: CollectionStore + BlobStorePut,
        S::InsertError: std::error::Error + Send + Sync + 'static,
        S::PutError: std::error::Error + Send + Sync + 'static,
    {
        let bytes = triblespace::core::blob::Bytes::from_source(vec![0xEE; 63]);
        let data: CollectionData = Inline::new(pile.put::<UnknownBlob, _>(bytes)?.raw);
        pile.put::<SimpleArchive, _>(triblespace::core::trible::TribleSet::new())?;
        pile.insert(CollectionRecord::Commit(CollectionCommit::sign(
            signer,
            source.handle(),
            data,
            empty_metadata_handle(),
        )))?;
        Ok(Handle::<SimpleArchive>::from_hash(data))
    }

    /// A fresh pile and signer in `directory`, and a storage owner over it
    /// which, like every owner, is resident-only: a foundation whose bytes are
    /// not here is fetched from nowhere, so a read reports it unread at once
    /// instead of waiting out a fetch deadline. Close it with [`super::Storage::close`].
    pub fn storage(directory: &std::path::Path) -> super::Storage {
        let pile = directory.join("residual.pile");
        let key = directory.join("residual.key");
        std::fs::File::create(&pile).unwrap();
        super::initialize_signer(&pile, Some(&key)).unwrap();
        super::Storage::shared(pile, Some(key))
    }

    /// [`strand`] into the collection `storage` selects for `scope`, by its
    /// signer: the foundation's hex handle.
    pub fn strand_in(
        storage: &super::Storage,
        scope: triblespace::prelude::Id,
        fragment: Fragment,
    ) -> String {
        let handle = storage
            .with_pile(|pile, signer| {
                let source = storage.open_collection_local(pile, scope, signer.verifying_key())?;
                strand(pile, source, signer, fragment)
            })
            .unwrap();
        hex::encode(handle.raw)
    }

    /// [`malformed`] into the collection `storage` selects for `scope`.
    pub fn malformed_in(storage: &super::Storage, scope: triblespace::prelude::Id) -> String {
        let handle = storage
            .with_pile(|pile, signer| {
                let source = storage.open_collection_local(pile, scope, signer.verifying_key())?;
                malformed(pile, source, signer)
            })
            .unwrap();
        hex::encode(handle.raw)
    }

    /// Valid source facts, but a host-signed ATTACH selects malformed Rank9
    /// bytes. This tests ordinary readers' validation of their actual cover,
    /// separately from a malformed raw foundation they correctly leave pending.
    pub fn malformed_attachment_in(storage: &super::Storage, scope: triblespace::prelude::Id) {
        storage
            .with_pile(|pile, signer| {
                let source = storage.open_collection_local(pile, scope, signer.verifying_key())?;
                malformed_attachment(pile, source, signer)
            })
            .unwrap();
    }

    pub fn malformed_attachment<S>(
        pile: &mut S,
        source: Collection<SimpleArchive>,
        signer: &SigningKey,
    ) -> Result<()>
    where
        S: triblespace::core::repo::Store
            + triblespace::core::repo::async_store::AsyncBlobStoreAcquire
            + Send,
    {
        let (_, rank9) = super::attach_fact_indexes(pile, source)?;
        let commit = pile.commit(source, signer, unrelated_fragment())?;
        let bytes = triblespace::core::blob::Bytes::from_source(vec![0xEE; 63]);
        let attachment = pile.put::<UnknownBlob, _>(bytes)?;
        pile.insert(CollectionRecord::Attach(
            triblespace::core::collection::CollectionAttach::sign(
                signer,
                rank9.handle(),
                commit.data(),
                Handle::<UnknownBlob>::to_hash(attachment),
            ),
        ))?;
        Ok(())
    }

    /// A fragment of one tagged entity: enough to be a foundation of any
    /// collection without meaning anything to its faculty.
    pub fn unrelated_fragment() -> Fragment {
        use triblespace::core::metadata;
        let tag = triblespace::prelude::Id::new([0x5A; 16]).unwrap();
        let entity = triblespace::prelude::ufoid();
        triblespace::macros::entity! { &entity @ metadata::tag: &tag }
    }

    /// Whether `error` is a fault (bytes here that form no archive), not an
    /// unread gap.
    pub fn is_fault(error: &anyhow::Error) -> bool {
        error
            .downcast_ref::<super::IncompleteAttachedRead>()
            .is_none()
    }

    /// Whether `error` refuses an incomplete read naming `handle`.
    pub fn refuses_incomplete(error: &anyhow::Error, handle: &str) -> bool {
        error
            .chain()
            .any(|cause| cause.is::<super::IncompleteAttachedRead>())
            && format!("{error:#}").contains(handle)
    }
}

#[cfg(test)]
mod tests {
    use std::fs::{self, File};
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    use anybytes::View;
    use ed25519_dalek::SigningKey;
    use triblespace::core::blob::encodings::simplearchive::SimpleArchive;
    use triblespace::core::blob::encodings::utf8string::UTF8String;
    use triblespace::core::collection::{empty_metadata_handle, CollectionRecord, CollectionStore};
    use triblespace::core::inline::encodings::hash::Handle;
    use triblespace::core::inline::Inline;
    use triblespace::core::metadata;
    use triblespace::core::repo::memoryrepo::MemoryRepo;
    use triblespace::core::repo::{BlobStoreGet, SnapshotSource, StorageFlush};
    use triblespace::core::trible::TribleSet;
    use triblespace::macros::entity;

    use super::*;

    #[test]
    fn keyed_writes_advance_attribute_search_and_defer_archive_bm25_on_one_source() -> Result<()> {
        use crate::archive_bm25::{ArchiveBM25View, ArchiveTextBm25Mapping};
        use crate::schemas::blockdag::content_fact;
        use triblespace::core::collection::{CollectionSnapshotExt, CollectionStoreExt};
        use triblespace::core::metadata;
        use triblespace::core::signing::SCHEME_ML_DSA_44;
        use triblespace::core::signing_key_file;
        use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};
        use triblespace_search::tokens::hash_tokens;

        let dir = tempfile::tempdir()?;
        let pile = dir.path().join("shared.pile");
        std::fs::File::create(&pile)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::shared_local(pile, Some(key));
        storage.with_authored(|writer, runtime| {
            let NodeKey::Keyed(node) = writer.key() else {
                unreachable!()
            };
            let source =
                Storage::register_keyed_private_named(writer.store(), "shared", node.public_key())?;
            writer.commit(source, entity! { metadata::name: "seed" })?;
            let archive = writer.store().attach(source, ArchiveTextBm25Mapping)?;
            let text = writer.store().attach(
                source,
                TextAttributeToBm25 {
                    attribute: metadata::description.id(),
                    tokenizer: Bm25Tokenizer::Word,
                },
            )?;
            runtime.block_on(
                writer
                    .store()
                    .ensure_attached_keyed_with::<ArchiveTextBm25Mapping>(archive, node.signer()),
            )?;
            runtime.block_on(writer.store().ensure_attached_keyed(text, node.signer()))?;

            writer.commit(
                source,
                entity! {
                    content_fact::payload: "juniper",
                    metadata::description: "willow",
                },
            )?;
            writer.commit(source, entity! { metadata::name: "unrelated" })?;
            let archive_hex = hex::encode(archive.handle().raw);
            for _ in 0..2 {
                let not_maintained = runtime.block_on(writer.ensure_downstream_report(source))?;
                assert!(
                    not_maintained
                        .iter()
                        .any(|entry| entry.contains(&archive_hex)),
                    "Archive BM25 must stay deferred on foreground writes: {not_maintained:?}"
                );
                let snap = writer.store().snapshot()?;
                let text_attached = snap.attached(text)?;
                assert!(text_attached.residual().is_empty());
                let text_view = text_attached.view::<ArchiveBM25View>()?;
                let text_query = text_view.query()?;
                assert_eq!(text_query.query_multi(&hash_tokens("willow"))?.len(), 1);
                assert!(text_query.query_multi(&hash_tokens("juniper"))?.is_empty());

                let archive_attached = snap.attached(archive)?;
                assert!(
                    !archive_attached.residual().is_empty(),
                    "foreground ensure_downstream must not synchronously map ArchiveTextBm25Mapping"
                );
            }

            // Bounded maintenance / explicit Archive mapping still indexes the deferred Archive commits cleanly.
            runtime.block_on(
                writer
                    .store()
                    .ensure_attached_keyed_with::<ArchiveTextBm25Mapping>(archive, node.signer()),
            )?;
            let snap = writer.store().snapshot()?;
            for (target, hit, miss) in [(archive, "juniper", "willow"), (text, "willow", "juniper")]
            {
                let attached = snap.attached(target)?;
                assert!(attached.residual().is_empty());
                let view = attached.view::<ArchiveBM25View>()?;
                let query = view.query()?;
                assert_eq!(query.query_multi(&hash_tokens(hit))?.len(), 1);
                assert!(query.query_multi(&hash_tokens(miss))?.is_empty());
            }
            Ok(())
        })?;
        storage.close()
    }

    static NEXT_TEST: AtomicU64 = AtomicU64::new(0);

    struct TestFiles {
        directory: PathBuf,
        pile: PathBuf,
        key: PathBuf,
    }

    impl TestFiles {
        fn new() -> Self {
            let serial = NEXT_TEST.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "faculties-native-collection-{}-{serial}",
                std::process::id()
            ));
            let _ = fs::remove_dir_all(&directory);
            fs::create_dir_all(&directory).unwrap();
            let pile = directory.join("test.pile");
            File::create(&pile).unwrap();
            let key = directory.join("test.key");
            Self {
                directory,
                pile,
                key,
            }
        }
    }

    impl Drop for TestFiles {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.directory);
        }
    }

    fn id(byte: u8) -> Id {
        Id::new([byte; 16]).unwrap()
    }

    #[test]
    fn shared_configuration_is_inert_and_thread_shareable() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Storage>();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("not-opened.pile");
        let storage = Storage::shared(path.clone(), Some(dir.path().join("missing.key")));
        let clone = storage.clone();
        assert_eq!(storage.path(), path);
        clone.close().unwrap();
        assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    }

    #[test]
    fn shared_operations_keep_the_peer_runtime_and_local_backend() {
        use triblespace::core::repo::BlobStorePut;

        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let storage = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let clone = storage.clone();
        let (peer, runtime) = storage
            .with_store(|store, _, runtime| Ok((store.id(), Arc::clone(runtime))))
            .unwrap();
        // A reopen would create a different file and lose the original index.
        let moved = files.directory.join("still-open.pile");
        fs::rename(&files.pile, &moved).unwrap();
        let handle = clone
            .with_pile(|pile, _| Ok(pile.put::<UTF8String, _>("shared resident bytes")?))
            .unwrap();
        storage
            .scope(|storage| {
                storage.with_store(|store, _, current_runtime| {
                    assert_eq!(store.id(), peer);
                    assert!(Arc::ptr_eq(current_runtime, &runtime));
                    let snapshot = store.snapshot()?;
                    let text: View<str> = current_runtime.block_on(snapshot.get(handle))?;
                    assert_eq!(&*text, "shared resident bytes");
                    Ok(())
                })
            })
            .unwrap();
        clone
            .with_store(|store, _, _| {
                assert_eq!(
                    store.id(),
                    peer,
                    "nested scope must not close its application owner"
                );
                Ok(())
            })
            .unwrap();
        assert!(
            !files.pile.exists(),
            "no operation may reopen the configured pathname"
        );
        storage.close().unwrap();
        clone.close().unwrap();
        let mut reopened = open_pile_strict(&moved).unwrap();
        assert!(reopened.snapshot().unwrap().contains_blob(handle).unwrap());
        reopened.close().unwrap();
    }

    #[test]
    fn retained_store_observes_external_appends_without_changing_old_snapshots() {
        use triblespace::core::repo::BlobStorePut;

        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let storage = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let before = storage
            .with_store(|store, _, _| Ok(store.snapshot()?))
            .unwrap();
        let mut other = open_pile_strict(&files.pile).unwrap();
        let handle = other
            .put::<UTF8String, _>("appended by another process")
            .unwrap();
        other.close().unwrap();
        let after = storage
            .with_store(|store, _, _| Ok(store.snapshot()?))
            .unwrap();
        assert!(!before.contains_blob(handle).unwrap());
        assert!(after.contains_blob(handle).unwrap());
        assert!(
            !before.contains_blob(handle).unwrap(),
            "refresh must not mutate an earlier observation"
        );
        storage.close().unwrap();
    }

    #[test]
    fn shared_operation_errors_do_not_discard_the_connection() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let storage = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let peer = storage.with_store(|store, _, _| Ok(store.id())).unwrap();
        let error = storage
            .with_store::<()>(|_, _, _| anyhow::bail!("operation failed"))
            .unwrap_err();
        assert_eq!(error.to_string(), "operation failed");
        storage
            .with_store(|store, _, _| {
                assert_eq!(store.id(), peer);
                Ok(())
            })
            .unwrap();
        storage.close().unwrap();
    }

    #[test]
    fn panicking_local_handler_does_not_poison_shared_storage() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let storage = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let peer = storage.with_store(|store, _, _| Ok(store.id())).unwrap();
        let result = catch_unwind(AssertUnwindSafe(|| {
            storage.with_pile::<()>(|_, _| panic!("handler panic"))
        }));
        assert!(result.is_err());
        storage
            .with_store(|store, _, _| {
                assert_eq!(store.id(), peer);
                Ok(())
            })
            .unwrap();
        storage.close().unwrap();
    }

    #[test]
    fn independent_owners_do_not_share_by_path() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let first = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let second = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let first_peer = first.with_store(|store, _, _| Ok(store.id())).unwrap();
        let second_peer = second.with_store(|store, _, _| Ok(store.id())).unwrap();
        assert_ne!(
            first_peer, second_peer,
            "sharing is explicit, never an ambient path cache"
        );
        first.close().unwrap();
        second.close().unwrap();
    }

    #[test]
    fn compound_cli_scope_reuses_and_closes_its_own_store() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let cli = Storage::new(files.pile.clone(), Some(files.key.clone()));
        let owner = cli
            .scope(|storage| {
                let peer = storage.with_store(|store, _, _| Ok(store.id()))?;
                storage.with_store(|store, _, _| {
                    assert_eq!(store.id(), peer);
                    Ok(())
                })?;
                Ok(storage.clone())
            })
            .unwrap();
        assert!(owner
            .shared
            .as_ref()
            .unwrap()
            .lock()
            .unwrap()
            .session
            .is_none());
        assert!(cli.shared.is_none());
    }

    #[test]
    fn process_exit_scope_persists_writes_and_leaves_application_owners_open() {
        use triblespace::core::repo::BlobStorePut;

        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let cli = Storage::new(files.pile.clone(), Some(files.key.clone()));
        // The first scope abandons its closed store; a repeated one closes normally.
        let mut handles = Vec::new();
        for text in ["first exit scope", "repeated exit scope"] {
            let (owner, handle) = cli
                .scope_to_exit(|storage| {
                    let handle =
                        storage.with_pile(|pile, _| Ok(pile.put::<UTF8String, _>(text)?))?;
                    Ok((storage.clone(), handle))
                })
                .unwrap();
            assert!(owner
                .shared
                .as_ref()
                .unwrap()
                .lock()
                .unwrap()
                .session
                .is_none());
            handles.push(handle);
        }
        assert!(cli.shared.is_none());

        let application = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let peer = application
            .scope_to_exit(|storage| storage.with_store(|store, _, _| Ok(store.id())))
            .unwrap();
        application
            .with_store(|store, _, _| {
                assert_eq!(store.id(), peer, "an application owner stays open");
                Ok(())
            })
            .unwrap();
        application.close().unwrap();

        let mut reopened = open_pile_strict(&files.pile).unwrap();
        let snapshot = reopened.snapshot().unwrap();
        for handle in handles {
            assert!(snapshot.contains_blob(handle).unwrap());
        }
        drop(snapshot);
        reopened.close().unwrap();
    }

    #[test]
    fn live_read_fetches_only_demanded_bytes_and_preserves_its_observation() {
        use anybytes::Bytes;
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::repo::{BlobStorePut, WantRead};

        struct Supply {
            pile: Pile,
            payload: Bytes,
            requested: Vec<Inline<Handle<UnknownBlob>>>,
        }
        impl SnapshotSource for Supply {
            type Snapshot = triblespace::core::repo::pile::PileSnapshot;
            type SnapshotError = <Pile as SnapshotSource>::SnapshotError;

            fn snapshot(&mut self) -> Result<Self::Snapshot, Self::SnapshotError> {
                self.pile.snapshot()
            }
        }
        impl AsyncBlobStoreAcquire for Supply {
            type AcquireError = std::io::Error;

            async fn acquire(
                &mut self,
                handle: Inline<Handle<UnknownBlob>>,
            ) -> Result<Option<Bytes>, Self::AcquireError> {
                self.requested.push(handle);
                let stored = self
                    .pile
                    .put::<UnknownBlob, _>(self.payload.clone())
                    .unwrap();
                assert_eq!(stored, handle);
                Ok(Some(self.payload.clone()))
            }
        }

        let files = TestFiles::new();
        let payload: Bytes = Vec::from("selected body").into();
        let mut source = MemoryRepo::default();
        let handle = source.put::<UnknownBlob, _>(payload.clone()).unwrap();
        let mut store = Supply {
            pile: open_pile_strict(&files.pile).unwrap(),
            payload,
            requested: Vec::new(),
        };
        let before = store.snapshot().unwrap();
        let value = pollster::block_on(read(&mut store, &before, |reader| {
            let bytes = reader.get::<Bytes, UnknownBlob>(handle)?;
            Ok(bytes)
        }))
        .unwrap();
        assert_eq!(&*value, b"selected body");
        assert_eq!(store.requested, [handle]);
        assert!(!before.contains_blob(handle).unwrap());
        assert!(store.snapshot().unwrap().wants().unwrap().next().is_none());
        let resident = store.snapshot().unwrap();
        let result = pollster::block_on(read(&mut store, &resident, |_| {
            // Accidentally capturing the old reader cannot spin forever.
            Ok(before.get::<Bytes, UnknownBlob>(handle)?)
        }));
        assert!(result.is_err());
        assert_eq!(store.requested, [handle]);
        drop(resident);
        drop(before);
        store.pile.close().unwrap();
    }

    /// A presentation acquires what it is missing exactly as `read` does, and
    /// leaves out, after that one attempt, what no provider can supply.
    #[test]
    fn presentable_read_acquires_first_and_skips_only_what_stays_missing() {
        use anybytes::Bytes;
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::repo::BlobStorePut;

        struct Supply {
            pile: Pile,
            available: BTreeMap<Inline<Handle<UnknownBlob>>, Bytes>,
            requested: Vec<Inline<Handle<UnknownBlob>>>,
        }
        impl SnapshotSource for Supply {
            type Snapshot = triblespace::core::repo::pile::PileSnapshot;
            type SnapshotError = <Pile as SnapshotSource>::SnapshotError;

            fn snapshot(&mut self) -> Result<Self::Snapshot, Self::SnapshotError> {
                self.pile.snapshot()
            }
        }
        impl AsyncBlobStoreAcquire for Supply {
            type AcquireError = std::io::Error;

            async fn acquire(
                &mut self,
                handle: Inline<Handle<UnknownBlob>>,
            ) -> Result<Option<Bytes>, Self::AcquireError> {
                self.requested.push(handle);
                let Some(payload) = self.available.get(&handle).cloned() else {
                    return Ok(None);
                };
                self.pile.put::<UnknownBlob, _>(payload.clone()).unwrap();
                Ok(Some(payload))
            }
        }

        let files = TestFiles::new();
        let mut source = MemoryRepo::default();
        let fetched_bytes: Bytes = Vec::from("fetched").into();
        let fetched = source.put::<UnknownBlob, _>(fetched_bytes.clone()).unwrap();
        let gone = source
            .put::<UnknownBlob, _>(Bytes::from(Vec::from("never arrives")))
            .unwrap();
        let mut store = Supply {
            pile: open_pile_strict(&files.pile).unwrap(),
            available: BTreeMap::from([(fetched, fetched_bytes)]),
            requested: Vec::new(),
        };
        let here = store
            .pile
            .put::<UnknownBlob, _>(Bytes::from(Vec::from("resident")))
            .unwrap();
        let before = store.snapshot().unwrap();
        let (shown, skipped) = pollster::block_on(read_presentable(
            &mut store,
            &before,
            |reader, unreadable| {
                let mut shown = Vec::new();
                let mut skipped = Vec::new();
                for handle in [here, fetched, gone] {
                    match reader.get::<Bytes, UnknownBlob>(handle) {
                        Ok(bytes) => shown.push(String::from_utf8(bytes.to_vec()).unwrap()),
                        Err(error) => {
                            let error = anyhow::Error::from(error);
                            if unreadable(&error).is_none() {
                                return Err(error);
                            }
                            skipped.push(handle);
                        }
                    }
                }
                Ok((shown, skipped))
            },
        ))
        .unwrap();
        assert_eq!(shown, ["resident", "fetched"]);
        assert_eq!(skipped, [gone]);
        // One acquisition per missing payload, the fetchable one included,
        // in no particular order: they are acquired together after a pass.
        let mut requested = store.requested.clone();
        requested.sort();
        let mut expected = [fetched, gone];
        expected.sort();
        assert_eq!(requested, expected);

        // A closure that does not skip what it may skip fails, never spins.
        let resident = store.snapshot().unwrap();
        let result = pollster::block_on(read_presentable(&mut store, &resident, |reader, _| {
            Ok(reader.get::<Bytes, UnknownBlob>(gone)?)
        }));
        assert!(result.is_err());
        assert_eq!(store.requested[2..], [gone]);
        drop(resident);
        drop(before);
        store.pile.close().unwrap();
    }

    /// A store for presentable reads: some payloads are supplied, some
    /// acquisitions fail, and everything else has no provider.
    struct Presentable {
        pile: Pile,
        available: BTreeMap<Inline<Handle<UnknownBlob>>, anybytes::Bytes>,
        failing: BTreeSet<Inline<Handle<UnknownBlob>>>,
        requested: Vec<Inline<Handle<UnknownBlob>>>,
        /// Whether it asks other holders, as a network store does.
        remote: bool,
    }
    impl SnapshotSource for Presentable {
        type Snapshot = triblespace::core::repo::pile::PileSnapshot;
        type SnapshotError = <Pile as SnapshotSource>::SnapshotError;

        fn snapshot(&mut self) -> Result<Self::Snapshot, Self::SnapshotError> {
            self.pile.snapshot()
        }
    }
    impl AsyncBlobStoreAcquire for Presentable {
        type AcquireError = std::io::Error;

        async fn acquire(
            &mut self,
            handle: Inline<Handle<UnknownBlob>>,
        ) -> Result<Option<anybytes::Bytes>, Self::AcquireError> {
            use triblespace::core::repo::BlobStorePut;
            self.requested.push(handle);
            if self.failing.contains(&handle) {
                return Err(std::io::Error::other("link down"));
            }
            let Some(payload) = self.available.get(&handle).cloned() else {
                return Ok(None);
            };
            self.pile.put::<UnknownBlob, _>(payload.clone()).unwrap();
            Ok(Some(payload))
        }

        fn acquires_remotely(&self) -> bool {
            self.remote
        }
    }
    impl Presentable {
        fn new(files: &TestFiles) -> Self {
            Self {
                pile: open_pile_strict(&files.pile).unwrap(),
                available: BTreeMap::new(),
                failing: BTreeSet::new(),
                requested: Vec::new(),
                remote: true,
            }
        }
    }

    /// Text payloads read the way a presentation reads them: each value, or
    /// the reason it was left out.
    fn present_texts(
        store: &mut Presentable,
        handles: &[Inline<Handle<UTF8String>>],
        renders: &mut usize,
    ) -> Result<Vec<Result<String, String>>> {
        let snapshot = store.snapshot().unwrap();
        pollster::block_on(read_presentable(store, &snapshot, |reader, unreadable| {
            *renders += 1;
            handles
                .iter()
                .map(
                    |handle| match reader.get::<View<str>, UTF8String>(*handle) {
                        Ok(text) => Ok(Ok(text.to_string())),
                        Err(error) => {
                            let error = anyhow::Error::from(error);
                            match unreadable(&error) {
                                Some(reason) => Ok(Err(reason)),
                                None => Err(error),
                            }
                        }
                    },
                )
                .collect()
        }))
    }

    /// Only an absent payload or one that cannot be decoded may be left out,
    /// and its omission says which: no provider, a failed acquisition with
    /// its cause, or undecodable bytes with theirs.
    #[test]
    fn presentable_read_names_why_each_payload_is_left_out() {
        use triblespace::core::repo::BlobStorePut;
        let files = TestFiles::new();
        let mut store = Presentable::new(&files);
        let mut source = MemoryRepo::default();
        let nobody = source.put::<UTF8String, _>("no provider has me").unwrap();
        let failing = source.put::<UTF8String, _>("my fetch fails").unwrap();
        store.failing.insert(Inline::new(failing.raw));
        let invalid = store
            .pile
            .put::<UnknownBlob, _>(anybytes::Bytes::from(vec![0xff, 0xfe]))
            .unwrap();
        let invalid = Inline::<Handle<UTF8String>>::new(invalid.raw);
        let mut renders = 0;
        let texts = present_texts(&mut store, &[nobody, failing, invalid], &mut renders).unwrap();
        let reasons: Vec<String> = texts.into_iter().map(Result::unwrap_err).collect();
        assert!(reasons[0].starts_with("no provider"), "{reasons:?}");
        assert!(
            reasons[1].starts_with("acquisition failed") && reasons[1].contains("link down"),
            "{reasons:?}"
        );
        assert!(reasons[2].starts_with("undecodable"), "{reasons:?}");

        // Any other error is the presentation's own failure, not an omission.
        let snapshot = store.snapshot().unwrap();
        let result =
            pollster::block_on(read_presentable(&mut store, &snapshot, |_, unreadable| {
                let error = anyhow::anyhow!("the store could not be inspected");
                match unreadable(&error) {
                    Some(_) => Ok(()),
                    None => Err(error),
                }
            }));
        assert!(result.is_err());
        drop(snapshot);
        store.pile.close().unwrap();
    }

    /// From a store that asks no other holder, a missing payload is only
    /// not here: its omission says so, and never claims that no provider
    /// has it.
    #[test]
    fn presentable_read_says_a_resident_only_miss_is_not_resident() {
        use triblespace::core::repo::BlobStorePut;
        let files = TestFiles::new();
        let mut store = Presentable::new(&files);
        store.remote = false;
        let elsewhere = MemoryRepo::default()
            .put::<UTF8String, _>("held elsewhere")
            .unwrap();
        let mut renders = 0;
        let texts = present_texts(&mut store, &[elsewhere], &mut renders).unwrap();
        let reason = texts[0].as_ref().unwrap_err();
        assert!(reason.starts_with("not resident"), "{reason}");
        assert!(!reason.contains("no provider"), "{reason}");
        store.pile.close().unwrap();
    }

    /// A foreground store mints no endpoint: it asks the pile's owner for a
    /// miss. With no owner serving the pile, the miss is promptly "owner
    /// unavailable" -- never "no provider", which only a completed lookup
    /// can say. A `shared_local` owner stays resident-only.
    #[test]
    fn foreground_stores_ask_the_pile_owner_and_say_when_none_answers() {
        let files = TestFiles::new();
        let signer = initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let missing = Inline::<Handle<UnknownBlob>>::new([233; 32]);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let prompt = std::time::Duration::from_secs(5);
        for mut store in [
            open_store(&files.pile).unwrap(),
            open_store_as(&files.pile, signer.verifying_key()).unwrap(),
        ] {
            assert!(store.acquires_remotely());
            let acquired = runtime
                .block_on(async { tokio::time::timeout(prompt, store.acquire(missing)).await })
                .expect("an absent owner is reported at once");
            // A miss, as on a resident-only store: callers that tolerate
            // absent blobs keep working with no owner running.
            assert!(acquired.unwrap().is_none(), "nothing was looked up");
            assert!(matches!(
                store.owner_answer(missing),
                Some(triblespace_net::owner::OwnerAcquired::Unavailable(_))
            ));
            let reason = store.explain_miss(missing).unwrap();
            assert!(reason.starts_with("owner unavailable"), "{reason}");
            assert!(!reason.contains("no provider"), "{reason}");
            store.close().unwrap();
        }
        for (storage, remote) in [
            (
                Storage::new(files.pile.clone(), Some(files.key.clone())),
                true,
            ),
            (
                Storage::shared(files.pile.clone(), Some(files.key.clone())),
                true,
            ),
            (
                Storage::shared_local(files.pile.clone(), Some(files.key.clone())),
                false,
            ),
        ] {
            storage
                .with_store(|store, _, _| {
                    assert_eq!(store.acquires_remotely(), remote);
                    Ok(())
                })
                .unwrap();
            storage.close().unwrap();
        }
    }

    /// A presentation read through a store that asks the pile's owner says
    /// what the owner answered: a payload it landed is shown, a completed
    /// lookup names the peers it contacted, a failure carries its cause, and
    /// once the owner is gone a miss is "owner unavailable".
    #[cfg(unix)]
    #[test]
    fn presentable_read_reports_the_owner_s_answer_for_each_payload() {
        use std::future::Future;
        use std::pin::Pin;
        use triblespace::core::repo::BlobStorePut;
        use triblespace_net::owner::{OwnerAcquisition, OwnerAnswer};
        type Answer = Pin<Box<dyn Future<Output = OwnerAnswer> + Send>>;
        let files = TestFiles::new();
        let socket = files.directory.join("run").join("acquire.sock");
        let mut source = MemoryRepo::default();
        let landed = source.put::<UTF8String, _>("landed by the owner").unwrap();
        let nobody = source.put::<UTF8String, _>("no provider has me").unwrap();
        let failing = source.put::<UTF8String, _>("my fetch fails").unwrap();
        let pile = files.pile.clone();
        let acquirer = move |hash: [u8; 32]| -> Answer {
            let answer = if hash == landed.raw {
                let mut owner = open_pile_strict(&pile).unwrap();
                owner
                    .put::<UnknownBlob, _>(anybytes::Bytes::from(b"landed by the owner".to_vec()))
                    .unwrap();
                owner.close().unwrap();
                OwnerAnswer::Readable
            } else if hash == nobody.raw {
                OwnerAnswer::NoProvider {
                    contacted: vec![[7; 32], [8; 32]],
                }
            } else {
                OwnerAnswer::Failed("routing window closed".into())
            };
            Box::pin(async move { answer })
        };
        let owner = OwnerAcquisition::serve_at(&files.pile, &socket, acquirer).unwrap();
        let mut store = FacultyStore::delegating_at(
            SharedPile::new(open_pile_strict(&files.pile).unwrap()),
            &files.pile,
            &socket,
        );
        let present = |store: &mut FacultyStore, handles: &[Inline<Handle<UTF8String>>]| {
            let snapshot = store.snapshot().unwrap();
            pollster::block_on(read_presentable(store, &snapshot, |reader, unreadable| {
                Ok(handles
                    .iter()
                    .map(|handle| {
                        let read = pollster::block_on(reader.get::<View<str>, UTF8String>(*handle));
                        match read {
                            Ok(text) => Ok(text.to_string()),
                            Err(error) => {
                                let error = anyhow::Error::from(error);
                                Err(unreadable(&error)
                                    .unwrap_or_else(|| format!("FATAL {error:#}")))
                            }
                        }
                    })
                    .collect::<Vec<_>>())
            }))
            .unwrap()
        };
        let texts = present(&mut store, &[landed, nobody, failing]);
        assert_eq!(texts[0], Ok("landed by the owner".to_owned()), "{texts:?}");
        let no_provider = texts[1].clone().unwrap_err();
        assert!(no_provider.starts_with("no provider"), "{no_provider}");
        assert!(
            no_provider.contains(&hex::encode([7; 32]))
                && no_provider.contains(&hex::encode([8; 32])),
            "{no_provider}"
        );
        let failed = texts[2].clone().unwrap_err();
        assert!(
            failed.starts_with("acquisition failed") && failed.contains("routing window closed"),
            "{failed}"
        );

        owner.stop_and_join();
        let gone = present(&mut store, &[nobody]);
        let unavailable = gone[0].clone().unwrap_err();
        assert!(
            unavailable.starts_with("owner unavailable"),
            "{unavailable}"
        );
        store.close().unwrap();
    }

    /// Every payload missing in one pass is acquired before the next, so a
    /// presentation renders twice however many payloads it lacked.
    #[test]
    fn presentable_read_acquires_every_missing_payload_between_two_renders() {
        use triblespace::core::repo::BlobStorePut;
        let files = TestFiles::new();
        let mut store = Presentable::new(&files);
        let mut source = MemoryRepo::default();
        let mut handles = Vec::new();
        for text in ["first", "second"] {
            let handle = source.put::<UTF8String, _>(text).unwrap();
            store.available.insert(
                Inline::new(handle.raw),
                anybytes::Bytes::from(text.as_bytes().to_vec()),
            );
            handles.push(handle);
        }
        handles.push(source.put::<UTF8String, _>("never arrives").unwrap());
        let mut renders = 0;
        let texts = present_texts(&mut store, &handles, &mut renders).unwrap();
        assert_eq!(renders, 2);
        assert_eq!(texts[0], Ok("first".to_owned()));
        assert_eq!(texts[1], Ok("second".to_owned()));
        assert!(texts[2].as_ref().unwrap_err().starts_with("no provider"));
        assert_eq!(store.requested.len(), 3);
        store.pile.close().unwrap();
    }

    #[test]
    fn strict_open_reports_evidence_without_prescribing_data_loss() {
        let files = TestFiles::new();
        fs::write(&files.pile, [0xFF; 8]).unwrap();
        let before = fs::read(&files.pile).unwrap();

        let error = open_pile_strict(&files.pile)
            .err()
            .expect("malformed pile must fail strict open");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("malformed or incomplete known record at byte 0"));
        assert!(rendered.contains("cannot prove"));
        assert!(rendered.contains("matching current source cohort"));
        assert!(rendered.contains("pile diagnose record-at"));
        assert!(!rendered.contains("pile amputate"));
        assert_eq!(fs::read(&files.pile).unwrap(), before);

        let mut unsupported = [0u8; 256];
        unsupported[..16].fill(0xA5);
        fs::write(&files.pile, unsupported).unwrap();
        let error = open_pile_strict(&files.pile)
            .err()
            .expect("unsupported marker must fail strict open");
        let rendered = format!("{error:#}");
        assert!(rendered.contains("unsupported by this binary"));
        assert!(rendered.contains("likely version skew"));
        assert!(!rendered.contains("pile amputate"));
        assert_eq!(fs::read(&files.pile).unwrap(), unsupported);
    }

    #[test]
    fn target_discovery_registers_descriptor_without_definition_record() {
        // Two REAL scopes rather than two arbitrary ids: a root is anchored by
        // a name now, and an id this build has never named is one it cannot
        // open at all. Any two distinct faculties prove the same thing.
        let signer = SigningKey::from_bytes(&[7; 32]);
        let team = signer.verifying_key();
        let target_scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
        let other_scope = crate::schemas::compass::DEFAULT_SCOPE_ID;
        let mut store = MemoryRepo::default();
        let target = crate::collection_names::open(&mut store, target_scope, team)
            .unwrap()
            .handle();
        let other = crate::collection_names::open(&mut store, other_scope, team)
            .unwrap()
            .handle();

        let target_commit = CollectionCommit::sign(
            &signer,
            target,
            Inline::new([1; 32]),
            empty_metadata_handle(),
        );
        let other_commit = CollectionCommit::sign(
            &signer,
            other,
            Inline::new([2; 32]),
            empty_metadata_handle(),
        );
        // A MERGE joins exactly eight distinct inputs: each scope's commit
        // payload and seven opaque handles of its own.
        let target_merge = CollectionMerge::sign(
            &signer,
            target,
            [target_commit.data()]
                .into_iter()
                .chain([4, 20, 21, 22, 23, 24, 25].map(|input| Inline::new([input; 32]))),
            Inline::new([5; 32]),
        )
        .unwrap();
        let other_merge = CollectionMerge::sign(
            &signer,
            other,
            [other_commit.data()]
                .into_iter()
                .chain([7, 30, 31, 32, 33, 34, 35].map(|input| Inline::new([input; 32]))),
            Inline::new([8; 32]),
        )
        .unwrap();
        let derive_to_target = CollectionDerive::sign(
            &signer,
            target,
            triblespace::core::collection::SourceLocator::of(other_commit.data().raw),
            Inline::new([10; 32]),
        );
        let derive_from_target = CollectionDerive::sign(
            &signer,
            other,
            triblespace::core::collection::SourceLocator::of(target_commit.data().raw),
            Inline::new([12; 32]),
        );

        for record in [
            CollectionRecord::Commit(target_commit),
            CollectionRecord::Commit(other_commit),
            CollectionRecord::Merge(target_merge),
            CollectionRecord::Merge(other_merge),
            CollectionRecord::Derive(derive_to_target),
            CollectionRecord::Derive(derive_from_target),
        ] {
            store.insert(record).unwrap();
        }

        let discovered = discover_target(&mut store, target_scope, team).unwrap();
        assert_eq!(discovered.commits(), &[target_commit]);
        assert_eq!(discovered.merges(), &[target_merge]);
        assert_eq!(discovered.derives(), &[derive_to_target]);
        assert!(
            !store.blobs.is_empty(),
            "registration retains the descriptor attachment closure"
        );
    }

    #[test]
    fn operational_fact_read_names_unread_selected_foundations() {
        use triblespace::core::repo::BlobStorePut;

        let signer = SigningKey::from_bytes(&[7; 32]);
        let mut source = MemoryRepo::for_host(signer.verifying_key());
        let root = crate::collection_names::open(
            &mut source,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let (_, rank9) = attach_fact_indexes(&mut source, root).unwrap();
        let committed = source
            .commit(root, &signer, entity! { metadata::tag: &id(9) })
            .unwrap();
        let selected_payload = committed.data();
        let full = source.snapshot().unwrap();
        let mut local = MemoryRepo::for_host(signer.verifying_key());
        for blob in full.blobs() {
            let handle = blob.unwrap().handle;
            if handle.raw != selected_payload.raw {
                local
                    .put::<UnknownBlob, _>(full.get::<anybytes::Bytes, _>(handle).unwrap())
                    .unwrap();
            }
        }
        for record in full.records().unwrap() {
            local.insert(record.unwrap()).unwrap();
        }
        let frozen = local.snapshot().unwrap();
        let selected = frozen.attached(rank9).unwrap();
        let partial = attached_facts_read(&selected).unwrap();
        assert_eq!(partial.unread().len(), 1);
        let error = acquire_attached_facts(&selected).err().unwrap();
        assert!(error.downcast_ref::<IncompleteAttachedRead>().is_some());
        assert!(error
            .to_string()
            .contains(&hex::encode(selected_payload.raw)));
        assert!(selected.support().is_empty());
        assert_eq!(selected.residual().len(), 1);

        // The lookup entry point attempts the same acquisition and names the
        // same omission; only the strict one refuses.
        let read = acquire_facts_read(&frozen, rank9).unwrap();
        assert_eq!(read.unread().len(), 1);
        assert!(read.unread().contains(selected_payload.into()));
        assert!(acquire_facts(&frozen, rank9)
            .err()
            .unwrap()
            .downcast_ref::<IncompleteAttachedRead>()
            .is_some());
    }

    /// With no Rank9 index stored yet, every admitted foundation of the
    /// source is the read's lag, including one whose bytes are not here: a
    /// commit synced from another host before anything here attached it.
    /// The noted read names it and the strict read refuses, rather than
    /// answering over nothing as if complete.
    #[test]
    fn an_unindexed_source_names_every_admitted_foundation_even_one_away() {
        use triblespace::core::repo::BlobStorePut;
        let signer = SigningKey::from_bytes(&[7; 32]);
        let mut source = MemoryRepo::for_host(signer.verifying_key());
        let root = crate::collection_names::open(
            &mut source,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let resident = source
            .commit(root, &signer, entity! { metadata::tag: &id(10) })
            .unwrap()
            .data();
        let away = source
            .commit(root, &signer, entity! { metadata::tag: &id(11) })
            .unwrap()
            .data();
        let full = source.snapshot().unwrap();
        let mut local = MemoryRepo::for_host(signer.verifying_key());
        for blob in full.blobs() {
            let handle = blob.unwrap().handle;
            if handle.raw != away.raw {
                local
                    .put::<UnknownBlob, _>(full.get::<anybytes::Bytes, _>(handle).unwrap())
                    .unwrap();
            }
        }
        for record in full.records().unwrap() {
            local.insert(record.unwrap()).unwrap();
        }
        let frozen = local.snapshot().unwrap();
        assert!(stored_facts(&frozen, root)
            .err()
            .unwrap()
            .downcast_ref::<NoStoredFactIndex>()
            .is_some());

        let (_, unread) = stored_facts_read(&frozen, root).unwrap();
        assert_eq!(unread.len(), 2);
        assert!(unread.contains(resident.into()));
        assert!(unread.contains(away.into()));
        let error = stored_facts_complete(&frozen, root).err().unwrap();
        let incomplete = error
            .downcast_ref::<IncompleteAttachedRead>()
            .unwrap_or_else(|| panic!("{error:#}"));
        assert_eq!(incomplete.unread.len(), 2);
    }

    #[test]
    fn stored_canonical_facts_queries_stored_rank9_only_and_exposes_positive_coverage() {
        use triblespace::core::budget::{Budget, Progress};
        use triblespace::core::collection::prepare_attached;
        use triblespace::core::repo::BlobStorePut;
        use triblespace::prelude::{find, pattern};

        let signer = SigningKey::from_bytes(&[0x5A; 32]);
        let mut store = MemoryRepo::for_host(signer.verifying_key());
        let source = crate::collection_names::open(
            &mut store,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let (succinct, rank9) = attach_fact_indexes(&mut store, source).unwrap();

        let tag = id(42);
        let mut historical_blobs = BTreeSet::new();
        for idx in 1..=3u8 {
            let frag = entity! {
                metadata::tag: &tag,
                metadata::name: format!("item-{idx}").as_str(),
            };
            let data = store.commit(source, &signer, frag).unwrap().data();
            historical_blobs.insert(data.raw);
        }
        let full = pollster::block_on(async {
            drop(store.ensure(source, &signer).await.unwrap());
            maintain_downstream(&mut store, source, &signer)
                .await
                .unwrap();
            store.snapshot().unwrap()
        });

        // Copy all records and ONLY non-historical blobs into `local`: the 3
        // historical SimpleArchive payload blobs are physically absent, so any
        // attempt to read them fails hard.
        let mut local = MemoryRepo::for_host(signer.verifying_key());
        for blob in full.blobs() {
            let handle = blob.unwrap().handle;
            if !historical_blobs.contains(&handle.raw) {
                local
                    .put::<UnknownBlob, _>(full.get::<anybytes::Bytes, _>(handle).unwrap())
                    .unwrap();
            }
        }
        for record in full.records().unwrap() {
            local.insert(record.unwrap()).unwrap();
        }

        // 1. Fully maintained Rank9: plain view returns all 3 entities, and
        // AttachedSnapshot exposes all 3 foundations in positive `support()`.
        let snap_3 = local.snapshot().unwrap();
        let attached_3 = stored_canonical_facts(&snap_3, source)
            .unwrap()
            .expect("canonical Rank9 attached");
        assert_eq!(attached_3.support().len(), 3);
        assert!(attached_3.residual().is_empty());
        let facts_3 = stored_canonical_facts_view(&snap_3, source).unwrap();
        let count_3 = find!(e: Id, pattern!(&facts_3, [{ ?e @ metadata::tag: &tag }])).count();
        assert_eq!(count_3, 3);

        // 2. Commit 1 un-indexed foundation (no maintenance yet): ordinary
        // stored-only view MUST NOT fold the raw blob transiently — it still
        // returns the 3 stored entities, `AttachedSnapshot::support()` stays 3
        // with 1 residual, and strict `stored_canonical_facts_complete` refuses
        // immediately with `IncompleteAttachedRead`.
        let frag4 = entity! {
            metadata::tag: &tag,
            metadata::name: "item-4",
        };
        let fourth = local.commit(source, &signer, frag4).unwrap().data();
        let snap_p = local.snapshot().unwrap();
        let attached_p = stored_canonical_facts(&snap_p, source)
            .unwrap()
            .expect("canonical Rank9 attached");
        assert_eq!(attached_p.support().len(), 3);
        assert_eq!(attached_p.residual().len(), 1);
        assert!(attached_p.residual().contains(fourth.into()));
        let facts_pending = stored_canonical_facts_view(&snap_p, source).unwrap();
        let count_pending =
            find!(e: Id, pattern!(&facts_pending, [{ ?e @ metadata::tag: &tag }])).count();
        assert_eq!(count_pending, 3);
        let strict_err = stored_canonical_facts_complete(&snap_p, source)
            .err()
            .expect("unindexed foundation must refuse strict stored-only read");
        assert!(strict_err
            .downcast_ref::<IncompleteAttachedRead>()
            .is_some());

        // 3. Explicit bounded durable maintenance indexes the 4th foundation
        // durably, after which stored-only reads see all 4 entities with 0 unread.
        let budget = Budget::SourceBytes(16 * 1024 * 1024);
        let snap_s = local.snapshot().unwrap();
        let prep_s = prepare_attached(&snap_s, succinct, &signer, budget).unwrap();
        assert_eq!(prep_s.progress(), Progress::Complete);
        prep_s.publish(&mut local, &signer).unwrap();
        let snap_r = local.snapshot().unwrap();
        let prep_r = prepare_attached(&snap_r, rank9, &signer, budget).unwrap();
        assert_eq!(prep_r.progress(), Progress::Complete);
        prep_r.publish(&mut local, &signer).unwrap();

        let facts_4 = stored_canonical_facts_complete(&local.snapshot().unwrap(), source).unwrap();
        let count_4 = find!(e: Id, pattern!(&facts_4, [{ ?e @ metadata::tag: &tag }])).count();
        assert_eq!(count_4, 4);
    }

    #[test]
    fn stored_canonical_facts_preserves_observed_store_locality_and_never_decodes_raw_residual() {
        use triblespace::core::collection::observed_store::ObservedStore;
        use triblespace::core::repo::BlobStorePut;
        use triblespace::prelude::{find, pattern};

        let signer = SigningKey::from_bytes(&[0x5B; 32]);
        let mut store = MemoryRepo::for_host(signer.verifying_key());
        let source = crate::collection_names::open(
            &mut store,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let unrelated = crate::collection_names::open(
            &mut store,
            crate::schemas::compass::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();

        // 1. Fresh unattached source: ObservedStore stays scope-local, returns
        // empty facts (never decodes raw SimpleArchive).
        let tag = id(43);
        let _first = store
            .commit(source, &signer, entity! { metadata::tag: &tag })
            .unwrap()
            .data();
        let observed_unattached = ObservedStore::new(store.snapshot().unwrap());
        assert!(stored_canonical_facts(&observed_unattached, source)
            .unwrap()
            .is_none());
        let facts_u = stored_canonical_facts_view(&observed_unattached, source).unwrap();
        assert_eq!(
            find!(e: Id, pattern!(&facts_u, [{ ?e @ metadata::tag: &tag }])).count(),
            0
        );
        assert!(
            !observed_unattached.dependencies().all_records,
            "unattached stored-only read must not scan all collections"
        );

        // 2. Maintained Rank9 source: ObservedStore stays scope-local and ignores unrelated commits.
        let (_succinct, _rank9) = attach_fact_indexes(&mut store, source).unwrap();
        pollster::block_on(async {
            drop(store.ensure(source, &signer).await.unwrap());
            maintain_downstream(&mut store, source, &signer)
                .await
                .unwrap();
        });
        let observed_maintained = ObservedStore::new(store.snapshot().unwrap());
        let facts_m = stored_canonical_facts_complete(&observed_maintained, source).unwrap();
        assert_eq!(
            find!(e: Id, pattern!(&facts_m, [{ ?e @ metadata::tag: &tag }])).count(),
            1
        );
        let deps = observed_maintained.dependencies();
        assert!(
            !deps.all_records && !deps.all_blobs,
            "maintained Rank9 read must stay scope-local (no full collection/blob scans)"
        );
        let unrelated_sel =
            triblespace::core::collection::CollectionRecordSelector::Collection(unrelated.handle());
        assert!(
            !deps.records.contains(&unrelated_sel),
            "unrelated collection must not enter ObservedStore record dependencies"
        );

        // 3. Unindexed resident or corrupt residual blob: stored-only read never
        // decodes raw residual bytes; strict read refuses with IncompleteAttachedRead,
        // ordinary view keeps the 1 indexed fact.
        let base_maintained = store.snapshot().unwrap();
        let mut only_corrupt = MemoryRepo::for_host(signer.verifying_key());
        for blob in base_maintained.blobs() {
            let handle = blob.unwrap().handle;
            only_corrupt
                .put::<UnknownBlob, _>(base_maintained.get::<anybytes::Bytes, _>(handle).unwrap())
                .unwrap();
        }
        for record in base_maintained.records().unwrap() {
            only_corrupt.insert(record.unwrap()).unwrap();
        }
        residual_fixture::malformed(&mut only_corrupt, source, &signer).unwrap();
        let snap_c = only_corrupt.snapshot().unwrap();
        let attached_c = stored_canonical_facts(&snap_c, source)
            .expect("stored-only read must not decode unindexed raw blobs")
            .expect("canonical Rank9 attached");
        assert_eq!(attached_c.support().len(), 1);
        assert_eq!(attached_c.residual().len(), 1);
        let facts_c = stored_canonical_facts_view(&snap_c, source).unwrap();
        assert_eq!(
            find!(e: Id, pattern!(&facts_c, [{ ?e @ metadata::tag: &tag }])).count(),
            1
        );
        let err = stored_canonical_facts_complete(&snap_c, source)
            .err()
            .expect("unindexed foundation must refuse strict read");
        assert!(err.downcast_ref::<IncompleteAttachedRead>().is_some());
    }

    #[test]
    fn the_attached_pair_maintains_a_shard_preserving_rank9_view() {
        let signer = SigningKey::from_bytes(&[7; 32]);
        let mut store = MemoryRepo::for_host(signer.verifying_key());
        let source = crate::collection_names::open(
            &mut store,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            signer.verifying_key(),
        )
        .unwrap();
        let (_succinct, rank9) = attach_fact_indexes(&mut store, source).unwrap();
        let fragment = entity! {
            metadata::tag: &id(9),
            metadata::name: "maintained facts",
        };
        let expected = fragment.facts().clone();
        store.commit(source, &signer, fragment).unwrap();

        let after = pollster::block_on(async {
            drop(store.ensure(source, &signer).await.unwrap());
            maintain_downstream(&mut store, source, &signer)
                .await
                .unwrap();
            store.snapshot().unwrap()
        });
        let observed = after.attached(rank9).unwrap();
        let view = observed.view::<FactArchive>().unwrap();
        let actual: TribleSet = view.iter().collect();

        assert_eq!(actual, expected);
        assert_eq!(observed.support().len(), 1);
        assert!(observed.residual().is_empty());
        assert_eq!(view.segment_count(), 1);
        assert_eq!(discovered_records(&after).unwrap().attaches().len(), 2);
    }

    /// Raw arrival and a non-host write remain pending. Only explicit upkeep
    /// by the host makes their stored attachments visible to ordinary reads.
    #[test]
    fn raw_and_non_host_commits_wait_for_stored_host_attachments() {
        use triblespace::core::collection::grant_collection_write;

        let owner = SigningKey::from_bytes(&[11; 32]);
        let writer = SigningKey::from_bytes(&[12; 32]);
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let source = crate::collection_names::open(
            &mut store,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            owner.verifying_key(),
        )
        .unwrap();
        let (succinct, rank9) = attach_fact_indexes(&mut store, source).unwrap();
        let lag = |store: &mut MemoryRepo| {
            FactLag::of(&store.snapshot().unwrap(), source, succinct, rank9).unwrap()
        };
        let facts = |store: &mut MemoryRepo| -> TribleSet {
            store
                .snapshot()
                .unwrap()
                .read_facts(rank9)
                .unwrap()
                .iter()
                .collect()
        };

        grant_collection_write(&mut store, source.handle(), &owner, writer.verifying_key())
            .unwrap();
        let written = entity! { metadata::name: "another key's write" };
        store.commit(source, &writer, written.clone()).unwrap();
        // Raw bytes are present, but nothing is attached yet.
        assert_eq!(
            lag(&mut store),
            FactLag {
                succinct: 1,
                rank9: 1
            }
        );
        assert!(facts(&mut store).is_empty());
        let pending = store.snapshot().unwrap();
        let partial = acquire_facts_read(&pending, rank9).unwrap();
        assert_eq!(partial.unread().len(), 1);
        assert!(acquire_facts(&pending, rank9).is_err());

        let own = entity! { metadata::name: "owner" };
        store.commit(source, &owner, own.clone()).unwrap();
        drop(pollster::block_on(ensure_downstream(&mut store, source, &owner)).unwrap());
        assert!(lag(&mut store).is_current(), "{:?}", lag(&mut store));
        assert_eq!(
            facts(&mut store),
            (written.clone() + own.clone()).facts().clone()
        );

        // A key that is not the store's host attaches nothing -- its ATTACHes
        // would be believed nowhere -- and its write remains pending.
        let later = entity! { metadata::name: "later" };
        store.commit(source, &writer, later.clone()).unwrap();
        let before = store.snapshot().unwrap().records().unwrap().count();
        drop(pollster::block_on(ensure_downstream(&mut store, source, &writer)).unwrap());
        assert_eq!(store.snapshot().unwrap().records().unwrap().count(), before);
        assert_eq!(
            facts(&mut store),
            (written.clone() + own.clone()).facts().clone()
        );
        let pending = store.snapshot().unwrap();
        assert_eq!(
            acquire_facts_read(&pending, rank9).unwrap().unread().len(),
            1
        );
        assert!(acquire_facts(&pending, rank9).is_err());
        drop(pollster::block_on(ensure_downstream(&mut store, source, &owner)).unwrap());
        assert_eq!(facts(&mut store), (written + own + later).facts().clone());
        assert!(acquire_facts_read(&store.snapshot().unwrap(), rank9)
            .unwrap()
            .unread()
            .is_empty());
    }

    /// A keyless reader cannot borrow another host's ATTACH authority. Raw facts
    /// and copied stored attachments do not make its attached view complete.
    #[test]
    fn keyless_attached_read_reports_gap_without_publishing_or_building() {
        use triblespace::core::repo::BlobStorePut;
        let owner = SigningKey::from_bytes(&[14; 32]);
        let mut host = MemoryRepo::for_host(owner.verifying_key());
        let source = crate::collection_names::open(
            &mut host,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            owner.verifying_key(),
        )
        .unwrap();
        let (_, rank9) = attach_fact_indexes(&mut host, source).unwrap();
        host.commit(source, &owner, entity! { metadata::name: "stored by host" })
            .unwrap();
        drop(pollster::block_on(ensure_downstream(&mut host, source, &owner)).unwrap());
        assert!(acquire_facts(&host.snapshot().unwrap(), rank9)
            .unwrap()
            .iter()
            .next()
            .is_some());
        let full = host.snapshot().unwrap();
        let mut keyless = MemoryRepo::default();
        for blob in full.blobs() {
            let handle = blob.unwrap().handle;
            keyless
                .put::<UnknownBlob, _>(full.get::<anybytes::Bytes, _>(handle).unwrap())
                .unwrap();
        }
        for record in full.records().unwrap() {
            keyless.insert(record.unwrap()).unwrap();
        }
        let frozen = keyless.snapshot().unwrap();
        let before = frozen.records().unwrap().count();
        let read = acquire_facts_read(&frozen, rank9).unwrap();
        assert!(read.value().iter().next().is_none());
        assert_eq!(read.unread().len(), 1);
        assert!(acquire_facts(&frozen, rank9).is_err());
        assert_eq!(
            keyless.snapshot().unwrap().records().unwrap().count(),
            before
        );
    }

    /// A write is done once its commit is, whatever else is attached to its
    /// source: upkeep passes over a descriptor no attached read here serves
    /// (one naming a second parent), and goes on past an attached index
    /// whose mapping fails on a commit, so the fact pair still attaches
    /// every commit.
    #[test]
    fn a_write_is_done_whatever_an_unrelated_attached_collection_does() {
        use anybytes::Bytes;
        use triblespace::core::blob::encodings::succinctarchive::SuccinctArchiveBlob;
        use triblespace::core::blob::encodings::UnknownBlob;
        use triblespace::core::blob::{Blob, IntoBlob};
        use triblespace::core::collection::records::{
            collection_mapping, collection_parent, collection_representation,
            KIND_COLLECTION_DESCRIPTOR,
        };
        use triblespace::core::collection::{CollectionAttachment, CollectionCommit};
        use triblespace::core::metadata::MetaDescribe;
        use triblespace::core::repo::BlobStorePut;
        use triblespace::core::trible::Fragment;

        use triblespace_search::text_bm25::{Bm25Tokenizer, TextAttributeToBm25};

        let owner = SigningKey::from_bytes(&[13; 32]);
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let source = crate::collection_names::open(
            &mut store,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            owner.verifying_key(),
        )
        .unwrap();
        let (succinct, rank9) = attach_fact_indexes(&mut store, source).unwrap();
        let described = |store: &mut MemoryRepo, text: Blob<UTF8String>| {
            let text = store.put::<UTF8String, _>(text).unwrap();
            let mut fragment = Fragment::empty();
            fragment += entity! { metadata::description: text };
            store.commit(source, &owner, fragment).unwrap();
        };
        let write = |store: &mut MemoryRepo, name: &'static str| {
            store
                .commit(source, &owner, entity! { metadata::name: name })
                .unwrap();
            pollster::block_on(ensure_downstream(store, source, &owner))
        };

        // A descriptor naming the source and a second parent, listed by a
        // record naming it.
        let second = crate::collection_names::open(
            &mut store,
            crate::schemas::compass::DEFAULT_SCOPE_ID,
            owner.verifying_key(),
        )
        .unwrap();
        let (facts, mut blobs) = entity! {
            metadata::tag: KIND_COLLECTION_DESCRIPTOR,
            collection_parent*: [source.handle(), second.handle()],
            collection_representation*: <SuccinctArchiveBlob as MetaDescribe>::describe(),
            collection_mapping*: <SuccinctArchiveBlob as CollectionAttachment>::fragment(&()),
        }
        .into_facts_and_blobs();
        for (_, blob) in blobs.snapshot().unwrap() {
            store.put::<UnknownBlob, _>(blob).unwrap();
        }
        let both = store.put::<SimpleArchive, _>(facts).unwrap();
        let stray = store
            .put::<SimpleArchive, _>(TribleSet::new().to_blob())
            .unwrap();
        store
            .insert(CollectionRecord::Commit(CollectionCommit::sign(
                &owner,
                both,
                Handle::<SimpleArchive>::to_hash(stray),
                empty_metadata_handle(),
            )))
            .unwrap();
        assert!(store
            .snapshot()
            .unwrap()
            .collections()
            .unwrap()
            .contains(&both));
        let report = write(&mut store, "beside a second parent").unwrap();
        assert!(!report.realized.contains(&both));
        assert!(report.failed_attached.is_empty());
        assert!(
            FactLag::of(&store.snapshot().unwrap(), source, succinct, rank9)
                .unwrap()
                .is_current()
        );

        // A text index over descriptions, seeded while every text is well
        // formed; then a commit whose description is not UTF-8, which its
        // mapping refuses.
        let index = store
            .attach(
                source,
                TextAttributeToBm25 {
                    attribute: metadata::description.id(),
                    tokenizer: Bm25Tokenizer::Word,
                },
            )
            .unwrap();
        described(&mut store, "well formed".to_blob());
        pollster::block_on(seed_attached(&mut store, index, &owner)).unwrap();
        described(&mut store, Blob::new(Bytes::from(vec![0xFF, 0xFE])));
        let report = write(&mut store, "beside a failing index").unwrap();
        assert_eq!(
            report
                .failed_attached
                .iter()
                .map(|(attached, _)| attached.handle)
                .collect::<Vec<_>>(),
            [index.handle()]
        );
        assert!(report.realized.contains(&rank9.handle()));
        assert!(
            FactLag::of(&store.snapshot().unwrap(), source, succinct, rank9)
                .unwrap()
                .is_current()
        );
    }

    #[test]
    fn fact_read_stands_for_nothing_beneath_unadmitted_commits_and_reads_the_rollup_once_they_are_admitted(
    ) {
        use triblespace::core::blob::IntoBlob;
        use triblespace::core::collection::MERGE_INPUTS;
        use triblespace::core::repo::BlobStorePut;

        let owner = SigningKey::from_bytes(&[7; 32]);
        let author = SigningKey::from_bytes(&[8; 32]);
        // Opened as the owner, whose MERGE below the fold therefore believes.
        let mut store = MemoryRepo::for_host(owner.verifying_key());
        let collection = crate::collection_names::open(
            &mut store,
            crate::schemas::wiki::DEFAULT_SCOPE_ID,
            owner.verifying_key(),
        )
        .unwrap();
        // A MERGE joins exactly eight distinct inputs: eight commits, all
        // signed by the same unadmitted author.
        let names = [
            "left", "right", "third", "fourth", "fifth", "sixth", "seventh", "eighth",
        ];
        assert_eq!(names.len(), MERGE_INPUTS);
        let fragments = names.map(|name| entity! { metadata::name: name });
        let expected = fragments.iter().fold(TribleSet::new(), |union, fragment| {
            union + fragment.facts().clone()
        });
        let commits: Vec<_> = fragments
            .into_iter()
            .map(|fragment| {
                let blob = IntoBlob::<SimpleArchive>::to_blob(fragment.facts().clone());
                CollectionCommit::sign(
                    &author,
                    collection.handle(),
                    Handle::<SimpleArchive>::to_hash(blob.get_handle()),
                    empty_metadata_handle(),
                )
            })
            .collect();
        for commit in &commits {
            store.insert(CollectionRecord::Commit(*commit)).unwrap();
        }
        let joined = store.put::<SimpleArchive, _>(expected.clone()).unwrap();
        store
            .insert(CollectionRecord::Merge(
                CollectionMerge::sign(
                    &owner,
                    collection.handle(),
                    commits.iter().map(|commit| commit.data()),
                    Handle::<SimpleArchive>::to_hash(joined),
                )
                .unwrap(),
            ))
            .unwrap();
        let snapshot = store.snapshot().unwrap();
        assert!(collection.admitted(&snapshot).unwrap().is_empty());
        for commit in &commits {
            assert!(!snapshot
                .contains_blob(Handle::<SimpleArchive>::from_hash(commit.data()))
                .unwrap());
        }
        // The owner's MERGE is believed, but the commits it joins are signed
        // by a key nothing here admits, so the node it produces has no row to
        // stand on: the collection stands for nothing, and the read says so.
        let (facts, support) = read_fact_collection(collection, &snapshot).unwrap();
        assert_eq!(facts.len(), 0);
        assert!(support.is_empty());

        // Admitted commits for the same payloads make the rollup stand. The
        // input payloads never become resident: the read is the joined blob,
        // and its support is what the commits stand for.
        for commit in &commits {
            store
                .insert(CollectionRecord::Commit(CollectionCommit::sign(
                    &owner,
                    collection.handle(),
                    commit.data(),
                    empty_metadata_handle(),
                )))
                .unwrap();
        }
        let snapshot = store.snapshot().unwrap();
        assert_eq!(collection.admitted(&snapshot).unwrap().len(), MERGE_INPUTS);
        for commit in &commits {
            assert!(!snapshot
                .contains_blob(Handle::<SimpleArchive>::from_hash(commit.data()))
                .unwrap());
        }
        let (facts, support) = read_fact_collection(collection, &snapshot).unwrap();
        assert_eq!(facts, expected);
        assert_eq!(support.len(), MERGE_INPUTS);
    }

    #[test]
    fn storage_opens_as_its_signer_so_its_own_merges_are_read_and_a_keyless_open_reads_wider() {
        use triblespace::core::collection::MERGE_FAN_IN;

        let files = TestFiles::new();
        let signer = initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        assert_eq!(names.len(), MERGE_FAN_IN);
        publish_fragments(
            &files.pile,
            Some(&files.key),
            scope,
            names.map(|name| entity! { _ @ metadata::name: name }),
        )
        .unwrap();
        // The maintenance pass carries the root as the signer: one merge of
        // the whole tier.
        let mut pile = open_pile_strict_as(&files.pile, signer.verifying_key()).unwrap();
        let collection =
            crate::collection_names::open_configured(&mut pile, scope, signer.verifying_key())
                .unwrap();
        drop(pollster::block_on(pile.maintain(collection, &signer)).unwrap());
        pile.close().unwrap();

        let observe = |pile: &mut Pile| -> Result<(usize, TribleSet)> {
            let snapshot = pile.snapshot()?;
            let observed = snapshot.collection(collection)?;
            Ok((observed.cover().len(), observed.view::<TribleSet>()?))
        };
        // Every faculty opens through Storage, as the key it signs with, so
        // the fold believes that key's merge and a read attaches it alone.
        let (width, facts) = Storage::new(files.pile.clone(), Some(files.key.clone()))
            .with_pile(|pile, _| observe(pile))
            .unwrap();
        assert_eq!(width, 1, "a one-shot open reads the signer's merge");
        let shared = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        let (shared_width, shared_facts) = shared.with_pile(|pile, _| observe(pile)).unwrap();
        shared.close().unwrap();
        assert_eq!(
            shared_width, 1,
            "the shared session store is opened as the signer"
        );
        assert_eq!(shared_facts, facts);

        // With no host the fold believes no MERGE: every commit is read on
        // its own, and the facts are the same.
        let mut keyless = open_pile_strict(&files.pile).unwrap();
        let (wide, wide_facts) = observe(&mut keyless).unwrap();
        keyless.close().unwrap();
        assert_eq!(wide, MERGE_FAN_IN);
        assert_eq!(wide_facts, facts);
        assert!(!facts.is_empty());
    }

    /// Names under `metadata::name` in `facts`, sorted, read through `reader`.
    fn stored_names<R: BlobStoreGet>(facts: &FactArchive, reader: &R) -> Result<Vec<String>> {
        use triblespace::prelude::{find, pattern};
        let mut names = find!(
            name: Inline<Handle<UTF8String>>,
            pattern!(facts, [{ _?e @ metadata::name: ?name }])
        )
        .map(|name| {
            reader
                .get::<View<str>, UTF8String>(name)
                .map(|text| text.to_string())
                .map_err(|error| anyhow!("read a name: {error:?}"))
        })
        .collect::<Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    /// One stored read of `source`: its residual and the strict facts' names.
    fn stored_read(
        storage: &Storage,
        source: Collection<SimpleArchive>,
    ) -> Result<(usize, Result<Vec<String>>)> {
        storage.with_store(|store, _, runtime| {
            let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
            let attached = stored_facts(&reader, source)?;
            let strict =
                acquire_attached_facts(&attached).and_then(|facts| stored_names(&facts, &reader));
            Ok((attached.residual().len(), strict))
        })
    }

    /// A commit as a writer makes it with the maintainer paused: no upkeep.
    fn commit_paused(storage: &Storage, source: Collection<SimpleArchive>, name: &str) {
        storage
            .with_store(|store, signer, _| {
                store.commit(source, signer, entity! { _ @ metadata::name: name })?;
                store.flush()?;
                Ok(())
            })
            .unwrap();
    }

    /// The maintainer's pass over `source`, as the daemon runs it.
    fn maintainer_pass(storage: &Storage, source: Collection<SimpleArchive>) {
        storage
            .with_store(|store, signer, runtime| {
                runtime.block_on(maintain_downstream(store, source, signer))?;
                store.flush()?;
                Ok(())
            })
            .unwrap();
    }

    /// Scratch measurement, not a gate: `COMMITS` commits of `FACTS` facts
    /// each, written with the maintainer paused, then the whole-collection
    /// union (the old resume read) against the stored Rank9 read: the
    /// maintainer's catch-up, an unchanged read, an append the maintainer has
    /// not seen, the same after its pass, and both after a restart. Run with
    /// `--ignored --nocapture`.
    #[test]
    #[ignore]
    fn scratch_union_against_stored_index() {
        use std::time::Instant;
        use triblespace::core::trible::Fragment;
        let env = |name: &str, default: usize| {
            std::env::var(name)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(default)
        };
        let (commits, facts_per) = (env("COMMITS", 4000), env("FACTS", 24));
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let bytes = || fs::metadata(&files.pile).unwrap().len();
        let rss = || {
            fs::read_to_string("/proc/self/status")
                .unwrap()
                .lines()
                .find(|l| l.starts_with("VmRSS"))
                .unwrap_or("")
                .split_whitespace()
                .nth(1)
                .unwrap_or("0")
                .to_owned()
        };
        let storage = Storage::shared_local(files.pile.clone(), Some(files.key.clone()));
        let source = storage
            .with_store(|store, signer, _| {
                Ok(store.collection(
                    "scratch-source",
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?)
            })
            .unwrap();
        let started = Instant::now();
        storage
            .with_store(|store, signer, _| {
                for commit in 0..commits {
                    let mut fragment = Fragment::default();
                    for fact in 0..facts_per {
                        fragment += entity! { _ @ metadata::name:
                        format!("commit {commit} fact {fact}: {}", "x".repeat(160)) };
                    }
                    store.commit(source, signer, fragment)?;
                }
                store.flush()?;
                Ok(())
            })
            .unwrap();
        let written = bytes();
        println!(
            "write {commits}x{facts_per} with the maintainer paused: {:?}, pile {written} B",
            started.elapsed()
        );
        let union = |storage: &Storage, label: &str| {
            let started = Instant::now();
            let len = storage
                .with_store(|store, _, runtime| {
                    let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
                    Ok(read_fact_collection(source, &reader)?.0.len())
                })
                .unwrap();
            println!(
                "union {label}: {:?}, {len} tribles, rss {} kB",
                started.elapsed(),
                rss()
            );
        };
        let stored = |storage: &Storage, label: &str| {
            let before = bytes();
            let started = Instant::now();
            let (residual, read) = storage
                .with_store(|store, _, runtime| {
                    let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
                    let attached = stored_facts(&reader, source)?;
                    let selected = started.elapsed();
                    let read = acquire_attached_facts(&attached).map(|facts| {
                        let read = started.elapsed() - selected;
                        let last = format!("commit {} fact 0: {}", commits - 1, "x".repeat(160));
                        let names = stored_names(&facts, &reader).unwrap();
                        (
                            selected,
                            read,
                            names.contains(&last),
                            names.iter().any(|name| name == "appended"),
                        )
                    });
                    Ok((attached.residual().len(), read))
                })
                .unwrap();
            match read {
                Ok((selected, read, last, appended)) => println!(
                    "stored {label}: select {selected:?}, read {read:?}, residual {residual}, \
                     last commit {last}, appended {appended}, wrote {} B, rss {} kB",
                    bytes() - before,
                    rss()
                ),
                Err(error) => println!(
                    "stored {label}: refused after {:?}, residual {residual}: {error:#}, \
                     wrote {} B",
                    started.elapsed(),
                    bytes() - before
                ),
            }
        };
        union(&storage, "warm");
        let started = Instant::now();
        maintainer_pass(&storage, source);
        println!(
            "maintainer catch-up: {:?}, pair {} B",
            started.elapsed(),
            bytes() - written
        );
        stored(&storage, "cold after the maintainer");
        stored(&storage, "unchanged");
        commit_paused(&storage, source, "appended");
        stored(&storage, "after one append, maintainer paused");
        let started = Instant::now();
        maintainer_pass(&storage, source);
        println!("maintainer pass over one append: {:?}", started.elapsed());
        stored(&storage, "after the maintainer's pass");
        storage.close().unwrap();
        let restarted = Storage::shared_local(files.pile.clone(), Some(files.key.clone()));
        let started = Instant::now();
        restarted
            .with_store(|store, _, _| Ok(store.snapshot().map(drop)?))
            .unwrap();
        println!("restart open: {:?}", started.elapsed());
        stored(&restarted, "after restart");
        union(&restarted, "after restart");
        restarted.close().unwrap();
        let _ = fs::remove_dir_all(&files.directory);
    }

    #[test]
    fn a_stored_read_publishes_nothing_names_its_lag_and_recovers_after_upkeep() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let bytes = || fs::metadata(&files.pile).unwrap().len();
        // Every read below runs with the maintainer paused and must leave
        // the pile byte for byte as it found it: no descriptor put, no ATTACH.
        let unwritten = |storage: &Storage, source| {
            let before = bytes();
            let read = stored_read(storage, source);
            storage
                .with_store(|store, _, _| Ok(store.flush()?))
                .unwrap();
            assert_eq!(bytes(), before, "a stored read wrote to the pile");
            read
        };
        let storage = Storage::shared_local(files.pile.clone(), Some(files.key.clone()));
        let source = storage
            .with_store(|store, signer, _| {
                Ok(store.collection(
                    "stored-source",
                    crate::collection_names::private_policy(signer.verifying_key()),
                )?)
            })
            .unwrap();

        // Nothing has attached an index: the read says so and attaches none.
        commit_paused(&storage, source, "first");
        let error = unwritten(&storage, source).unwrap_err();
        assert!(
            error.downcast_ref::<NoStoredFactIndex>().is_some(),
            "{error:#}"
        );

        // Caught up by the maintainer: the whole window, nothing residual.
        maintainer_pass(&storage, source);
        let (residual, names) = unwritten(&storage, source).unwrap();
        assert_eq!((residual, names.unwrap()), (0, vec!["first".to_owned()]));

        // One turn behind: the strict read refuses and names the one
        // foundation; the noted read answers the stored window and says
        // what it omits. Neither catches up.
        commit_paused(&storage, source, "second");
        let (residual, names) = unwritten(&storage, source).unwrap();
        assert_eq!(residual, 1);
        let refused = names.unwrap_err();
        let incomplete = refused
            .downcast_ref::<IncompleteAttachedRead>()
            .unwrap_or_else(|| panic!("{refused:#}"));
        assert_eq!(incomplete.unread.len(), 1);
        let named = hex::encode(incomplete.unread.members().next().unwrap().raw);
        assert!(refused.to_string().contains(&named), "{refused:#}");
        let (noted, notes) = storage
            .with_store(|store, _, runtime| {
                let reader = AcquiringReader::new(store.snapshot()?, runtime.clone());
                let mut notes = Vec::new();
                let facts =
                    acquire_attached_facts_noted(&stored_facts(&reader, source)?, "N", &mut notes)?;
                Ok((stored_names(&facts, &reader)?, notes))
            })
            .unwrap();
        assert_eq!(noted, vec!["first".to_owned()]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains(&named), "{notes:?}");

        // A restart catches nothing up either.
        storage.close().unwrap();
        let restarted = Storage::shared_local(files.pile.clone(), Some(files.key.clone()));
        assert_eq!(unwritten(&restarted, source).unwrap().0, 1);

        // The maintainer's pass, then a restart: the new turn is read.
        maintainer_pass(&restarted, source);
        restarted.close().unwrap();
        let recovered = Storage::shared_local(files.pile.clone(), Some(files.key.clone()));
        let (residual, names) = unwritten(&recovered, source).unwrap();
        assert_eq!(
            (residual, names.unwrap()),
            (0, vec!["first".to_owned(), "second".to_owned()])
        );
        recovered.close().unwrap();
        let _ = fs::remove_dir_all(&files.directory);
    }

    #[test]
    fn carry_scope_opens_as_the_signer_so_the_fact_indexes_attach_their_root_merge() {
        use triblespace::core::collection::{CoverageRead, MERGE_FAN_IN};

        let files = TestFiles::new();
        let signer = initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
        let names = ["a", "b", "c", "d", "e", "f", "g", "h"];
        assert_eq!(names.len(), MERGE_FAN_IN);
        publish_fragments(
            &files.pile,
            Some(&files.key),
            scope,
            names.map(|name| entity! { _ @ metadata::name: name }),
        )
        .unwrap();
        // A signed open folds as the signer it hands back.
        let (mut pile, loaded) = open_pile_signed(&files.pile, Some(&files.key)).unwrap();
        assert_eq!(loaded.verifying_key(), signer.verifying_key());
        let host = pile
            .snapshot()
            .unwrap()
            .index(&BTreeSet::new())
            .unwrap()
            .host();
        assert_eq!(
            host.map(|host| host.raw),
            Some(signer.verifying_key().to_bytes())
        );
        let collection =
            crate::collection_names::open_configured(&mut pile, scope, signer.verifying_key())
                .unwrap();
        drop(pollster::block_on(pile.maintain(collection, &signer)).unwrap());
        pile.close().unwrap();

        // The daemon's stand-in attaches the fact pair to the node the
        // signer's root merge produced. It can only do so opened as the
        // signer: a store that believes no merge and no ATTACH has neither the
        // merged node to attach nor the right to publish an ATTACH.
        carry_scope(&files.pile, Some(&files.key), scope).unwrap();

        let rank9_cover = |pile: &mut Pile| -> (usize, usize) {
            let (_, rank9) = attach_fact_indexes(pile, collection).unwrap();
            let snapshot = pile.snapshot().unwrap();
            let attached = snapshot.attached(rank9).unwrap();
            (attached.cover().len(), attached.residual().len())
        };
        let mut pile = open_pile_strict_as(&files.pile, signer.verifying_key()).unwrap();
        assert_eq!(
            rank9_cover(&mut pile),
            (1, 0),
            "one attachment of the merged node covers the tier"
        );
        pile.close().unwrap();
        // With no host nothing is believed: no merge, no ATTACH, so every
        // commit is residual and read from its bytes.
        let mut keyless = open_pile_strict(&files.pile).unwrap();
        assert_eq!(rank9_cover(&mut keyless), (0, MERGE_FAN_IN));
        keyless.close().unwrap();
    }

    #[test]
    fn a_shared_store_refuses_a_signing_key_replaced_under_it() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();
        let shared = Storage::shared(files.pile.clone(), Some(files.key.clone()));
        shared.with_pile(|_, _| Ok(())).unwrap();

        // Another key file replaces the one the session opened as.
        let other = files.directory.join("other.key");
        initialize_signer(&files.pile, Some(&other)).unwrap();
        fs::copy(&other, &files.key).unwrap();
        let error = shared.with_pile(|_, _| Ok(())).unwrap_err().to_string();
        assert!(
            error.contains("signing key changed while the shared faculty store was open"),
            "{error}"
        );
        let error = shared.with_store(|_, _, _| Ok(())).unwrap_err().to_string();
        assert!(error.contains("restart the process"), "{error}");
        shared.close().unwrap();

        // A fresh owner opens as the key the file now holds.
        Storage::shared(files.pile.clone(), Some(files.key.clone()))
            .with_pile(|_, _| Ok(()))
            .unwrap();
    }

    #[test]
    fn publication_conserves_both_fact_channels_and_attachments_and_replays_idempotently() {
        let files = TestFiles::new();
        initialize_signer(&files.pile, Some(&files.key)).unwrap();

        let mut fragment = entity! { _ @ metadata::name: "content attachment" };
        let content_root = fragment.root().unwrap();
        let description = entity! { _ @ metadata::name: "metadata attachment" };
        let metadata_root = description.root().unwrap();
        fragment.describe_with(description);
        let expected_facts = fragment.facts().clone();
        let expected_metafacts = fragment.metafacts().clone();
        assert!(!expected_facts.is_empty());
        assert!(!expected_metafacts.is_empty());

        let team = load_signer(&files.pile, Some(&files.key))
            .unwrap()
            .verifying_key();
        let target_scope = crate::schemas::wiki::DEFAULT_SCOPE_ID;
        let other_scope = crate::schemas::compass::DEFAULT_SCOPE_ID;
        let first = publish_fragment(
            &files.pile,
            Some(&files.key),
            target_scope,
            fragment.clone(),
        )
        .unwrap();
        let after_first = fs::metadata(&files.pile).unwrap().len();

        let unrelated = entity! { _ @ metadata::tag: &id(9) };
        publish_fragment(&files.pile, Some(&files.key), other_scope, unrelated).unwrap();
        let before_replay = fs::metadata(&files.pile).unwrap().len();
        let repeated =
            publish_fragment(&files.pile, Some(&files.key), target_scope, fragment).unwrap();
        let after_replay = fs::metadata(&files.pile).unwrap().len();

        assert_eq!(repeated, first);
        assert!(before_replay > after_first);
        assert_eq!(after_replay, before_replay);

        let mut pile = open_pile_strict(&files.pile).unwrap();
        let target_collection =
            crate::collection_names::open(&mut pile, target_scope, team).unwrap();
        let target = discover_target(&mut pile, target_scope, team).unwrap();
        assert_eq!(target.commits(), &[first]);
        assert_eq!(target.commits()[0].collection(), target_collection.handle());
        assert!(target.merges().is_empty());
        assert!(target.derives().is_empty());

        let unrelated_target = discover_target(&mut pile, other_scope, team).unwrap();
        assert_eq!(unrelated_target.commits().len(), 1);

        let reader = pile.snapshot().unwrap();
        let data_handle = Handle::<SimpleArchive>::from_hash(first.data());
        let actual_facts: TribleSet = reader.get(data_handle).unwrap();
        let actual_metafacts: TribleSet = reader.get(first.metadata()).unwrap();
        assert_eq!(actual_facts, expected_facts);
        assert_eq!(actual_metafacts, expected_metafacts);

        let content_handle = actual_facts
            .iter()
            .find(|fact| fact.e() == &content_root && fact.a() == &metadata::name.id())
            .map(|fact| *fact.v::<Handle<UTF8String>>())
            .expect("content attachment handle");
        let content: View<str> = reader.get(content_handle).unwrap();
        assert_eq!(&*content, "content attachment");
        let metadata_handle = actual_metafacts
            .iter()
            .find(|fact| fact.e() == &metadata_root && fact.a() == &metadata::name.id())
            .map(|fact| *fact.v::<Handle<UTF8String>>())
            .expect("metadata attachment handle");
        let metadata_text: View<str> = reader.get(metadata_handle).unwrap();
        assert_eq!(&*metadata_text, "metadata attachment");
        pile.close().unwrap();
    }

    #[test]
    fn missing_signer_fails_before_the_pile_is_touched() {
        let files = TestFiles::new();
        let missing = files.directory.join("missing.key");
        let before = fs::metadata(&files.pile).unwrap().len();

        let error = publish_fragment(
            &files.pile,
            Some(&missing),
            id(1),
            entity! { _ @ metadata::tag: &id(2) },
        )
        .unwrap_err();

        assert!(format!("{error:#}").contains("load durable signing key"));
        assert!(!missing.exists());
        assert_eq!(fs::metadata(&files.pile).unwrap().len(), before);
    }

    /// Review finding, 2026-09-28: the lag count took any leaf for a
    /// foundation as done, so a file whose only row had not arrived here was
    /// not counted although the index could not answer for it. A leaf counts
    /// only when its output is here.
    #[cfg(feature = "wemm")]
    #[test]
    fn a_leaf_whose_output_is_not_here_leaves_its_foundation_underived() {
        use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
        use triblespace::core::repo::BlobStorePut;
        use triblespace::core::trible::Trible;
        use triblespace_search::nvfp4::{NvFp4CosineSet, NvFp4EmbeddingAttribute};
        use triblespace_search::schemas::Embedding;

        let key = SigningKey::from_bytes(&[0x78; 32]);
        let policy = CollectionPolicy::new(
            AdmissionPolicy::direct(key.verifying_key()),
            AdmissionPolicy::direct(key.verifying_key()),
        );
        let attribute = Id::new([0xA7; 16]).unwrap();
        let mut store = MemoryRepo::default();
        let source = store.collection("vectors", policy.clone()).unwrap();
        let view = store
            .derive::<NvFp4CosineSet<Embedding>>(
                source,
                NvFp4EmbeddingAttribute::new(attribute, 3).unwrap(),
                policy,
            )
            .unwrap();
        let commit = |store: &mut MemoryRepo, entity: u8, vector: Vec<f32>| {
            let embedding = store.put::<Embedding, _>(vector).unwrap();
            let mut facts = TribleSet::new();
            facts.insert(&Trible::force(
                &Id::new([entity; 16]).unwrap(),
                &attribute,
                &embedding,
            ));
            store
                .commit(source, &key, Fragment::from(facts))
                .unwrap()
                .data()
        };
        commit(&mut store, 1, vec![1.0, 0.0, 0.0]);
        commit(&mut store, 2, vec![0.0, 1.0, 0.0]);
        drop(pollster::block_on(store.ensure(view, &key)).unwrap());
        let count =
            |store: &mut MemoryRepo| underived(&store.snapshot().unwrap(), source, view).unwrap();
        assert_eq!(count(&mut store), 0);

        // A third file whose row record arrived before its row.
        let waiting = commit(&mut store, 3, vec![0.0, 0.0, 1.0]);
        store
            .insert(CollectionRecord::Derive(CollectionDerive::sign(
                &key,
                view.handle(),
                triblespace::core::collection::SourceLocator::of(waiting.raw),
                Inline::new([0x77; 32]),
            )))
            .unwrap();
        assert_eq!(count(&mut store), 1);
        // And a fourth with no row at all.
        commit(&mut store, 4, vec![0.6, 0.8, 0.0]);
        assert_eq!(count(&mut store), 2);
    }
}

/// The records of one snapshot by kind, for tests that count what a write
/// published. Tests may walk records; nothing on a read or maintenance path
/// does.
#[cfg(test)]
pub(crate) struct DiscoveredRecords {
    commits: Vec<triblespace::core::collection::CollectionCommit>,
    merges: Vec<triblespace::core::collection::CollectionMerge>,
    derives: Vec<triblespace::core::collection::CollectionDerive>,
    attaches: Vec<triblespace::core::collection::CollectionAttach>,
}

#[cfg(test)]
impl DiscoveredRecords {
    pub(crate) fn attaches(&self) -> &[triblespace::core::collection::CollectionAttach] {
        &self.attaches
    }

    pub(crate) fn commits(&self) -> &[triblespace::core::collection::CollectionCommit] {
        &self.commits
    }

    pub(crate) fn merges(&self) -> &[triblespace::core::collection::CollectionMerge] {
        &self.merges
    }

    pub(crate) fn derives(&self) -> &[triblespace::core::collection::CollectionDerive] {
        &self.derives
    }
}

#[cfg(test)]
pub(crate) fn discovered_records<S: triblespace::core::collection::CollectionRead>(
    snapshot: &S,
) -> anyhow::Result<DiscoveredRecords> {
    use triblespace::core::collection::CollectionRecord;
    let mut discovered = DiscoveredRecords {
        commits: Vec::new(),
        merges: Vec::new(),
        derives: Vec::new(),
        attaches: Vec::new(),
    };
    for record in snapshot
        .records()
        .map_err(|error| anyhow::anyhow!("{error}"))?
    {
        match record.map_err(|error| anyhow::anyhow!("{error}"))? {
            CollectionRecord::Commit(commit) => discovered.commits.push(commit),
            CollectionRecord::Merge(merge) => discovered.merges.push(merge),
            CollectionRecord::Derive(derive) => discovered.derives.push(derive),
            CollectionRecord::Attach(map) => discovered.attaches.push(map),
        }
    }
    Ok(discovered)
}

/// What the maintenance worker does between a write and a read: carry the
/// source and attach what the carry leaves into every collection attached to
/// it, and derive the signer's leaves into every collection derived from it,
/// as the daemon would. Reads attach what was maintained and never maintain,
/// so a test or a tool that writes and then reads calls this to stand in for
/// the worker.
pub fn carry_facts<S>(pile: &mut S, source: Collection<SimpleArchive>, signer: &SigningKey)
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    drop(pollster::block_on(maintain_downstream(pile, source, signer)).unwrap());
}

/// The realizer for every encoding a faculty binary carries: the core's own
/// attachments and the search crate's BM25 index, through their canonical
/// mappings. A collection whose descriptor names a mapping this binary does
/// not know, such as the Files semantic index without its model or the
/// Archive's own BM25 mapping, is named in the report and left to whoever
/// registered it; nothing is guessed at.
///
/// A derived collection that could derive everything of the signer's except
/// some own foundations the mapping cannot represent counts as realized:
/// those foundations are its lag ([`tolerate_own_lag`]), kept in
/// [`Self::lagging`], and the pass goes on. An attached collection has no
/// such derived-leaf report: what its mapping cannot represent is left to
/// finer nodes. Unattached foundations remain explicit unread support in an
/// ordinary read; raw bytes alone do not fill the gap.
#[derive(Clone, Debug, Default)]
pub struct FacultiesRealizer {
    /// Each derived target that left own foundations without a leaf, with
    /// each foundation and the reason, in the order the targets were visited.
    pub lagging: Vec<(CollectionHandle, Vec<(CollectionData, String)>)>,
}

impl<S> RealizeDerived<S> for FacultiesRealizer
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    async fn realize(
        &mut self,
        store: &mut S,
        derived: &Derived,
        signer: &SigningKey,
        upkeep: Upkeep,
    ) -> Result<Realized, CollectionRealizationError> {
        match CoreRealizer.realize(store, derived, signer, upkeep).await {
            Err(CollectionRealizationError::Unmappable { blocked }) => {
                self.lagging.push((derived.handle, blocked));
                Ok(Realized::Done)
            }
            realized => realized,
        }
    }

    async fn realize_attached(
        &mut self,
        store: &mut S,
        attached: &Attached,
        signer: &SigningKey,
        upkeep: Upkeep,
    ) -> Result<Realized, CollectionRealizationError> {
        if attached.representation == <PortableBM25Blob as MetaDescribe>::id() {
            realize_attached_as::<S, PortableBM25Blob>(store, attached, signer, upkeep).await
        } else {
            CoreRealizer
                .realize_attached(store, attached, signer, upkeep)
                .await
        }
    }
}

/// Attach the Succinct and Rank9 indexes every faculty source is read through.
///
/// An attached descriptor is the source's handle and the mapping, with no
/// policy, so this registers the same pair on every host and whatever key
/// asks. Rank9 names the Succinct collection it reads.
pub fn attach_fact_indexes<S>(
    pile: &mut S,
    source: Collection<SimpleArchive>,
) -> Result<(
    Collection<SuccinctArchiveBlob>,
    Collection<Rank9AcceleratedSuccinctArchiveBlob>,
)>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let succinct = pile
        .attach(source, simple_to_succinct())
        .map_err(|error| anyhow!("attach the Succinct collection: {error}"))?;
    let rank9 = pile
        .attach(source, raw_to_rank9(succinct))
        .map_err(|error| anyhow!("attach the Rank9 collection: {error}"))?;
    Ok((succinct, rank9))
}

/// The stored Rank9 index of `source`, selected as `reader` has it: the read
/// every SimpleArchive source is meant to have. The SimpleArchive is the
/// ground truth the index is built from and is never unioned here.
///
/// A read, and only a read: the index is found in the store's collection
/// listing among what is attached to `source` ([`attached_to`]), never
/// registered, attached, ensured or maintained, so a read-only store serves
/// it and nothing is published. Upkeep is the writer's
/// ([`ensure_downstream`]) and the maintainer's. What the stored cover does
/// not reach yet is the returned observation's residual, by name:
/// [`acquire_attached_facts`] refuses it and
/// [`acquire_attached_facts_noted`] reports it beside its answer. A listed
/// attachment that is not a Rank9 fact index is passed over; of several, the
/// one reaching the most is taken.
///
/// [`attached_to`]: triblespace::core::collection::attached_to
/// Derive the content-addressed handle of `source`'s canonical Rank9 fact
/// attachment (`simple_to_succinct` -> `raw_to_rank9`) purely in memory, with
/// zero writes to the real store and zero `store.collections()` scan.
fn canonical_rank9_handle(source: Collection<SimpleArchive>) -> CollectionHandle {
    let mut scratch = triblespace::core::repo::memoryrepo::MemoryRepo::for_host(
        ed25519_dalek::SigningKey::from_bytes(&[0u8; 32]).verifying_key(),
    );
    let succinct = scratch
        .attach(source, simple_to_succinct())
        .expect("canonical simple_to_succinct descriptor");
    scratch
        .attach(source, raw_to_rank9(succinct))
        .expect("canonical raw_to_rank9 descriptor")
        .handle()
}

/// Select `source`'s canonical Rank9 attachment directly by content handle,
/// without scanning `reader.collections()` (so an [`ObservedStore`] never marks
/// `all_records = true`).
pub fn stored_canonical_facts<R>(
    reader: &R,
    source: Collection<SimpleArchive>,
) -> Result<Option<AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>>>
where
    R: StoreRead + Clone,
{
    let handle = canonical_rank9_handle(source);
    let Ok(rank9) = Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(reader, handle) else {
        return Ok(None);
    };
    let selected = reader
        .attached_acquiring(rank9)
        .context("select the stored Rank9 fact cover")?;
    Ok(Some(selected))
}

pub fn stored_facts<R>(
    reader: &R,
    source: Collection<SimpleArchive>,
) -> Result<AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>>
where
    R: StoreRead + Clone,
{
    if let Some(selected) = stored_canonical_facts(reader, source)? {
        if !selected.cover().is_empty() || selected.residual().is_empty() {
            return Ok(selected);
        }
    }
    let mut best: Option<AttachedSnapshot<R, Rank9AcceleratedSuccinctArchiveBlob>> = None;
    for attached in triblespace::core::collection::attached_to(reader, source.handle())
        .map_err(|error| anyhow!("list the collections attached to the source: {error}"))?
    {
        let Ok(rank9) =
            Collection::<Rank9AcceleratedSuccinctArchiveBlob>::open(reader, attached.handle)
        else {
            continue;
        };
        let selected = reader
            .attached_acquiring(rank9)
            .context("select the stored Rank9 fact cover")?;
        if best
            .as_ref()
            .is_none_or(|best| selected.residual().len() < best.residual().len())
        {
            best = Some(selected);
        }
    }
    best.ok_or_else(|| NoStoredFactIndex { source }.into())
}

/// No Rank9 fact index is stored for a source yet: nothing has attached one
/// and published its first ATTACH. The writer's [`ensure_downstream`] or the
/// maintainer does; a read never does.
#[derive(Debug)]
pub struct NoStoredFactIndex {
    pub source: Collection<SimpleArchive>,
}

impl std::fmt::Display for NoStoredFactIndex {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "no Rank9 fact index is stored for collection {} yet, so none of its \
             foundations can be read through one; its writer or maintainer attaches it",
            hex::encode(self.source.handle().raw)
        )
    }
}

impl std::error::Error for NoStoredFactIndex {}

/// [`stored_facts`] read for an answer: the facts the stored Rank9 index of
/// `source` holds, and the source foundations it does not reach yet. With no
/// index stored at all nothing was read through one, so the facts are empty
/// and every admitted foundation of the source is unread, whether its bytes
/// are here or not; a source without commits
/// is then read completely, as empty. Like [`stored_facts`] this registers,
/// attaches, ensures and maintains nothing.
pub fn stored_facts_read<R>(
    reader: &R,
    source: Collection<SimpleArchive>,
) -> Result<(FactArchive, Support<SimpleArchive>)>
where
    R: StoreRead + Clone,
{
    match stored_facts(reader, source) {
        Ok(attached) => Ok(acquire_attached_facts_read(&attached)?.into_parts()),
        Err(error) if error.downcast_ref::<NoStoredFactIndex>().is_some() => {
            // Every admitted foundation is unread, resident or not: the
            // resident cover alone would leave out a foundation whose bytes
            // are away, and an empty answer would then read as complete.
            let unread = source
                .admitted(reader)
                .context("resolve the source collection's admitted foundations")?;
            Ok((empty_facts()?, unread))
        }
        Err(error) => Err(error),
    }
}

/// [`stored_facts_read`] for a read whose answer a later write builds on:
/// the facts only when the stored index reaches every foundation of
/// `source`, and otherwise [`IncompleteAttachedRead`] naming the rest.
pub fn stored_facts_complete<R>(
    reader: &R,
    source: Collection<SimpleArchive>,
) -> Result<FactArchive>
where
    R: StoreRead + Clone,
{
    let (facts, unread) = stored_facts_read(reader, source)?;
    if unread.is_empty() {
        Ok(facts)
    } else {
        Err(IncompleteAttachedRead { unread }.into())
    }
}

/// Read a collection's stored canonical Rank9 [`FactArchive`] directly (no
/// tuple, zero pile writes, zero `collections()` scan so `ObservedStore` stays
/// scope-local, and zero raw `SimpleArchive` foundation decoding).
///
/// Callers needing positive source coverage (`support()`) or lag (`residual()`)
/// inspect [`stored_canonical_facts`] directly; callers needing freshness
/// explicitly request bounded durable maintenance (`Authored::prepare_fact_indexes`
/// or `ensure_downstream`).
pub fn stored_canonical_facts_view<R>(
    reader: &R,
    source: Collection<SimpleArchive>,
) -> Result<FactArchive>
where
    R: StoreRead + Clone,
{
    match stored_canonical_facts(reader, source)? {
        Some(attached) => attached
            .view::<FactArchive>()
            .context("read the stored canonical Rank9 fact view"),
        None => empty_facts(),
    }
}

/// Strict stored-only canonical Rank9 read: returns [`FactArchive`] only when
/// the stored canonical Rank9 index covers every admitted foundation of
/// `source`, or [`IncompleteAttachedRead`] naming the uncovered foundations
/// immediately.
pub fn stored_canonical_facts_complete<R>(
    reader: &R,
    source: Collection<SimpleArchive>,
) -> Result<FactArchive>
where
    R: StoreRead + Clone,
{
    match stored_canonical_facts(reader, source)? {
        Some(attached) if attached.residual().is_empty() => attached
            .view::<FactArchive>()
            .context("read the stored canonical Rank9 fact view"),
        Some(attached) => Err(IncompleteAttachedRead {
            unread: attached.residual().clone(),
        }
        .into()),
        None => {
            let unread = source
                .admitted(reader)
                .context("resolve the source collection's admitted foundations")?;
            if unread.is_empty() {
                empty_facts()
            } else {
                Err(IncompleteAttachedRead { unread }.into())
            }
        }
    }
}

/// The facts of nothing: one empty shard, as an attached read over an empty
/// cover answers.
pub(crate) fn empty_facts() -> Result<FactArchive> {
    let empty = succinctarchive_union::empty()
        .try_from_blob()
        .map_err(|error| anyhow!("read the empty fact archive: {error:?}"))?;
    Ok(UnionArchive::new(vec![empty]))
}

/// Attach the parent's current frontier into an attached collection once if
/// nothing lists it yet.
///
/// An attached collection joins a store's listing with its first ATTACH, and
/// until then no pass over what is attached to its parent can find it. So
/// whoever registers one attaches the parent's frontier right then; from
/// then on every write's [`ensure_downstream`] finds it. Costs one listing
/// when the collection is already listed, which is every time but the first.
/// The store must be opened as `signer`, whose ATTACHes are the only ones
/// believed.
pub async fn seed_attached<S, T>(
    pile: &mut S,
    target: Collection<T>,
    signer: &SigningKey,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + Send,
    T: CollectionAttachment,
    Handle<T>: InlineEncoding,
{
    if listed(pile, target.handle())? {
        return Ok(());
    }
    match pile.ensure_attached(target, signer).await {
        // A key that is not the store's host attaches nothing; the host's
        // next pass seeds it.
        Ok(_) | Err(CollectionRealizationError::HostMismatch { .. }) => Ok(()),
        Err(error) => Err(anyhow!("seed a newly attached collection: {error}")),
    }
}

/// Whether the store lists `collection` yet: it has a record of its own.
fn listed<S>(pile: &mut S, collection: CollectionHandle) -> Result<bool>
where
    S: Store,
{
    Ok(pile
        .snapshot()
        .context("freeze the store for its collection listing")?
        .collections()
        .map_err(|error| anyhow!("list the store's collections: {error}"))?
        .contains(&collection))
}

/// [`seed_attached`] for the fact indexes, the Succinct attachments first.
async fn seed_fact_indexes<S>(
    pile: &mut S,
    succinct: Collection<SuccinctArchiveBlob>,
    rank9: Collection<Rank9AcceleratedSuccinctArchiveBlob>,
    signer: &SigningKey,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    seed_attached(pile, succinct, signer).await?;
    seed_attached(pile, rank9, signer).await
}

/// What a write does after its commit into `source`: attach the Succinct and
/// Rank9 pair to it, seed them if the store does not list them yet, then
/// attach the source's current frontier into every collection attached to
/// it and derive the signer's own missing leaves into every collection
/// derived from it, so what the signer wrote is readable through each of
/// them. No merge is published; the maintenance daemon carries the source
/// later. The store must be opened as `signer`: only its ATTACHes are believed.
///
/// A commit whose attachment could not be built -- its mapping refused it,
/// or a dependency is not here -- remains committed but pending in attached
/// reads. A writer that is not the store's host likewise attaches nothing;
/// host upkeep must publish a usable ATTACH before attached readers see it.
/// An attached collection whose upkeep fails is named
/// in the report's `failed_attached`, and the others are still attached.
pub async fn ensure_downstream<S>(
    pile: &mut S,
    source: Collection<SimpleArchive>,
    signer: &SigningKey,
) -> Result<UpkeepReport>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let (succinct, rank9) = attach_fact_indexes(pile, source)?;
    seed_fact_indexes(pile, succinct, rank9, signer).await?;
    let mut realizer = FacultiesRealizer::default();
    match core_ensure_downstream(pile, source.handle(), signer, &mut realizer).await {
        Err(CollectionRealizationError::HostMismatch { .. }) => Ok(UpkeepReport::default()),
        result => result
            .map_err(|error| anyhow!("ensure the collections downstream of the source: {error}")),
    }
}

/// Carry `source`, attach its new frontier into every collection attached to
/// it, and derive every foundation left without a usable leaf into every
/// collection derived from it, carrying each one's own leaves, as the
/// maintenance daemon does.
/// The pair is attached and seeded first, like [`ensure_downstream`]. An own
/// foundation a derived view cannot derive is that view's lag and the pass
/// goes on, as in [`FacultiesRealizer`].
pub async fn maintain_downstream<S>(
    pile: &mut S,
    source: Collection<SimpleArchive>,
    signer: &SigningKey,
) -> Result<UpkeepReport>
where
    S: Store + AsyncBlobStoreAcquire + Send,
{
    let (succinct, rank9) = attach_fact_indexes(pile, source)?;
    seed_fact_indexes(pile, succinct, rank9, signer).await?;
    let mut realizer = FacultiesRealizer::default();
    core_maintain_downstream(pile, source.handle(), signer, &mut realizer)
        .await
        .map_err(|error| anyhow!("maintain the collections downstream of the source: {error}"))
}

/// Decide READ of `collection` for the keyed `signer`, from what `snapshot`
/// holds: its descriptor's bindings, the keyed proofs for the exact
/// collection, and the key, definition and signature blobs they name. The
/// signer's own key handle is the subject. Nothing is fetched: evidence that
/// is not here leaves the decision undefined, which is refused like a denial
/// but reported apart from one. An absent definition is not open access.
pub fn decide_keyed_read<R>(
    snapshot: &R,
    collection: Collection<SimpleArchive>,
    signer: &Signer,
) -> Result<()>
where
    R: BlobStoreGet + KeyedProofRead,
{
    decide_keyed_read_for(snapshot, collection, signer.public_key().get_handle())
}

/// [`decide_keyed_read`] for the key handle `subject`.
pub fn decide_keyed_read_for<R>(
    snapshot: &R,
    collection: Collection<SimpleArchive>,
    subject: Principal,
) -> Result<()>
where
    R: BlobStoreGet + KeyedProofRead,
{
    let proofs = snapshot
        .keyed_proofs(CapabilityResource::from(collection.handle()))
        .map_err(|error| anyhow!("read the collection's keyed proofs: {error}"))?;
    match decide_authenticated_peer(snapshot, collection.handle(), subject, ACTION_READ, &proofs) {
        QuorumOutcome::Met => Ok(()),
        QuorumOutcome::Unmet => Err(KeyedReadRefused {
            collection,
            subject,
            missing: Vec::new(),
        }
        .into()),
        QuorumOutcome::Undefined(missing) => Err(KeyedReadRefused {
            collection,
            subject,
            missing,
        }
        .into()),
    }
}

/// A keyed READ that is not met: denied when `missing` is empty, otherwise
/// undecided because this store does not hold the evidence `missing` names.
#[derive(Debug)]
pub struct KeyedReadRefused {
    pub collection: Collection<SimpleArchive>,
    pub subject: Inline<Handle<SigningPublicKey>>,
    pub missing: Vec<AdmissionDependency>,
}

impl std::fmt::Display for KeyedReadRefused {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.missing.is_empty() {
            return write!(
                formatter,
                "typed key {} is not admitted to READ collection {}",
                hex::encode(self.subject.raw),
                hex::encode(self.collection.handle().raw),
            );
        }
        let missing = self
            .missing
            .iter()
            .map(|dependency| match dependency {
                AdmissionDependency::Descriptor(handle) => {
                    format!("descriptor {}", hex::encode(handle.raw))
                }
                AdmissionDependency::Definition(handle) => {
                    format!("capability definition {}", hex::encode(handle.raw))
                }
                AdmissionDependency::Key(handle) => format!("key {}", hex::encode(handle.raw)),
                AdmissionDependency::Signature(handle) => {
                    format!("signature {}", hex::encode(handle.raw))
                }
            })
            .collect::<Vec<_>>()
            .join(", ");
        write!(
            formatter,
            "cannot decide READ of collection {} for typed key {}: this pile does not hold {}",
            hex::encode(self.collection.handle().raw),
            hex::encode(self.subject.raw),
            missing,
        )
    }
}

impl std::error::Error for KeyedReadRefused {}

/// [`seed_attached`] for a store opened as a typed key: attach the parent's
/// current frontier into `target` under `signer`'s keyed ATTACH. There is no
/// listing shortcut: another host's attachment lists `target` but is not
/// believed here, so this host's first upkeep must still run. A refused pass
/// is an error, a [`CollectionRealizationError::KeyedHostMismatch`] included.
/// Attaching what is already attached adds nothing.
pub async fn seed_attached_keyed<S, T>(
    pile: &mut S,
    target: Collection<T>,
    signer: &Signer,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + KeyedAttachStore + Send,
    T: CollectionAttachment,
    Handle<T>: InlineEncoding,
{
    pile.ensure_attached_keyed(target, signer)
        .await
        .map(drop)
        .map_err(|error| anyhow!("seed a keyed attached collection: {error}"))
}

/// [`seed_attached_keyed`] with local keyed MERGE: carries the parent root to
/// its 8-way LSM fixed point under `signer` before signing keyed ATTACHes for
/// the resulting compressed frontier. Used by background maintenance so warm
/// reads stay bounded without carrying on every foreground write.
pub async fn maintain_attached_keyed<S, T>(
    pile: &mut S,
    target: Collection<T>,
    signer: &Signer,
) -> Result<()>
where
    S: Store + AsyncBlobStoreAcquire + KeyedAttachStore + KeyedMergeStore + Send,
    T: CollectionAttachment,
    Handle<T>: InlineEncoding,
{
    pile.maintain_attached_keyed(target, signer)
        .await
        .map(drop)
        .map_err(|error| anyhow!("maintain a keyed attached collection: {error}"))
}

/// What one keyed upkeep pass did for a source.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct KeyedUpkeep {
    /// Collections this pass attached the source's frontier into under the
    /// keyed signer.
    pub maintained: Vec<CollectionHandle>,
    /// Collections attached to or derived from the source that this pass did
    /// not maintain: keyed upkeep covers the fact-index pair, BM25 and the
    /// caller's own seeds, and no derived collection or keyed carry.
    pub not_maintained: Vec<CollectionHandle>,
}

/// [`ensure_downstream`] for a store opened as the typed `signer`, as far as
/// it goes: attach the Succinct and Rank9 pair to `source` and keyed-attach
/// the source's current frontier into each, existing attribute BM25 indexes,
/// and existing LWW/Latest registers, then report every other collection
/// attached to or derived from it as not maintained. `seeded` names collections
/// the caller keyed-attached in this pass. No MERGE is published and nothing is
/// carried.
///
/// The Archive text BM25 mapping (`ARCHIVE_TEXT_BM25_MAPPING_V3`) is always
/// deferred to bounded search and background maintenance, matching legacy
/// [`FacultiesRealizer`] so foreground writes on a unified workspace never
/// synchronously map unbounded Archive history.
pub async fn ensure_downstream_keyed<S>(
    pile: &mut S,
    source: Collection<SimpleArchive>,
    seeded: &[CollectionHandle],
    signer: &Signer,
) -> Result<KeyedUpkeep>
where
    S: Store + AsyncBlobStoreAcquire + KeyedAttachStore + Send,
{
    ensure_keyed_views(pile, source, seeded, signer).await
}

async fn ensure_keyed_views<S>(
    pile: &mut S,
    source: Collection<SimpleArchive>,
    seeded: &[CollectionHandle],
    signer: &Signer,
) -> Result<KeyedUpkeep>
where
    S: Store + AsyncBlobStoreAcquire + KeyedAttachStore + Send,
{
    let (succinct, rank9) = attach_fact_indexes(pile, source)?;
    seed_attached_keyed(pile, succinct, signer).await?;
    seed_attached_keyed(pile, rank9, signer).await?;
    let mut upkeep = KeyedUpkeep {
        maintained: vec![succinct.handle(), rank9.handle()],
        not_maintained: Vec::new(),
    };
    upkeep.maintained.extend(seeded.iter().copied());
    let snapshot = pile
        .snapshot()
        .context("freeze the store after keyed upkeep")?;
    let attached = triblespace::core::collection::attached_to(&snapshot, source.handle())
        .map_err(|error| anyhow!("list the collections attached to the source: {error}"))?;
    let derived = triblespace::core::collection::derived_from(&snapshot, source.handle())
        .map_err(|error| anyhow!("list the collections derived from the source: {error}"))?;
    // Advance already-registered attribute BM25, LWW register, and Latest
    // attachments, matching FacultiesRealizer on the legacy write path so keyed
    // guest and host writes never leave existing registers behind the source
    // frontier while leaving the unbounded Archive BM25 mapping to bounded
    // search and background maintenance.
    for view in &attached {
        if upkeep.maintained.contains(&view.handle) {
            continue;
        }
        if view.representation == <PortableBM25Blob as MetaDescribe>::id() {
            if view.algorithm == Some(crate::archive_bm25::ARCHIVE_TEXT_BM25_MAPPING_V3) {
                continue;
            }
            let target = Collection::<PortableBM25Blob>::open(&snapshot, view.handle)
                .map_err(|error| anyhow!("open the attached BM25 index: {error:?}"))?;
            seed_attached_keyed(pile, target, signer).await?;
            upkeep.maintained.push(view.handle);
        } else if view.representation
            == <triblespace::core::collection::lww_register::LwwRegisterBlob as MetaDescribe>::id()
        {
            let target =
                Collection::<triblespace::core::collection::lww_register::LwwRegisterBlob>::open(
                    &snapshot,
                    view.handle,
                )
                .map_err(|error| anyhow!("open the attached LWW register: {error:?}"))?;
            seed_attached_keyed(pile, target, signer).await?;
            upkeep.maintained.push(view.handle);
        } else if view.representation
            == <triblespace::core::collection::latest::LatestBlob as MetaDescribe>::id()
        {
            let target = Collection::<triblespace::core::collection::latest::LatestBlob>::open(
                &snapshot,
                view.handle,
            )
            .map_err(|error| anyhow!("open the attached Latest register: {error:?}"))?;
            seed_attached_keyed(pile, target, signer).await?;
            upkeep.maintained.push(view.handle);
        }
    }
    for handle in attached
        .iter()
        .map(|attached| attached.handle)
        .chain(derived.iter().map(|derived| derived.handle))
    {
        if !upkeep.maintained.contains(&handle) && !upkeep.not_maintained.contains(&handle) {
            upkeep.not_maintained.push(handle);
        }
    }
    Ok(upkeep)
}
