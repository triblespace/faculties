//! Explicit local-user import. No public source fingerprint, node envelopes,
//! delivery authority, or implicit conversion of ordinary imports.
use super::*;
use crate::secrets::protected::{self, Protection, Purpose};
use crate::secrets::{BytesHandle, SealedVersion};
use crate::storage::{AcquiringReader, Author, Authored, NodeKey};
use triblespace::core::capability::keyed::Principal;
use triblespace::core::collection::covered::CoveredSnapshot;
use triblespace::core::collection::{KeyedCommit, KeyedCommitStoreExt};
use triblespace::core::repo::{KeyedCommitRead, KeyedProofRead};
use triblespace::core::signing::SigningPublicKey;

/// Frozen reader capabilities required for protected 1Password import
/// observation and receipt verification across legacy and keyed collections.
pub trait ProtectedImportReader: StoreRead + KeyedProofRead {
    fn protected_keyed_commits(&self, collection: CollectionHandle) -> Result<Vec<KeyedCommit>>;
}

impl<S> ProtectedImportReader for AcquiringReader<S>
where
    Self: StoreRead + KeyedProofRead + Clone,
    S: KeyedCommitRead,
{
    fn protected_keyed_commits(&self, collection: CollectionHandle) -> Result<Vec<KeyedCommit>> {
        self.clone()
            .into_frozen()
            .keyed_commits(collection)
            .map_err(|error| anyhow!("protected import: read keyed commits: {error:?}"))
    }
}

impl<S> ProtectedImportReader for CoveredSnapshot<S>
where
    Self: StoreRead + KeyedProofRead,
    S: KeyedCommitRead,
{
    fn protected_keyed_commits(&self, collection: CollectionHandle) -> Result<Vec<KeyedCommit>> {
        KeyedCommitRead::keyed_commits(self, collection)
            .map_err(|error| anyhow!("protected import: read keyed commits: {error:?}"))
    }
}

#[derive(Debug)]
enum OwnKeyGetError<Inner, Conv> {
    Inner(Inner),
    Convert(Conv),
}

impl<Inner: std::fmt::Display, Conv: std::fmt::Display> std::fmt::Display
    for OwnKeyGetError<Inner, Conv>
{
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Inner(error) => error.fmt(f),
            Self::Convert(error) => error.fmt(f),
        }
    }
}

impl<Inner, Conv> std::error::Error for OwnKeyGetError<Inner, Conv>
where
    Inner: std::error::Error + 'static,
    Conv: std::error::Error + 'static,
{
}

struct ReadWithOwnKey<'a, R> {
    inner: &'a R,
    principal: Principal,
    public: &'a Blob<SigningPublicKey>,
}

impl<R: BlobStoreGet> BlobStoreGet for ReadWithOwnKey<'_, R> {
    type GetError<E: std::error::Error + Send + Sync + 'static> = OwnKeyGetError<R::GetError<E>, E>;

    fn get<T, S>(
        &self,
        handle: Inline<inlineencodings::Handle<S>>,
    ) -> std::result::Result<T, Self::GetError<<T as TryFromBlob<S>>::Error>>
    where
        S: BlobEncoding + 'static,
        T: TryFromBlob<S>,
        inlineencodings::Handle<S>: InlineEncoding,
    {
        if std::any::TypeId::of::<S>() == std::any::TypeId::of::<SigningPublicKey>()
            && handle.raw == self.principal.raw
        {
            return T::try_from_blob(Blob::<S>::new(self.public.bytes.clone()))
                .map_err(OwnKeyGetError::Convert);
        }
        self.inner.get(handle).map_err(OwnKeyGetError::Inner)
    }
}

impl<R: KeyedProofRead> KeyedProofRead for ReadWithOwnKey<'_, R> {
    type KeyedProofsError = R::KeyedProofsError;

    fn keyed_proofs(
        &self,
        resource: triblespace::core::capability::CapabilityResource,
    ) -> std::result::Result<
        Vec<triblespace::core::capability::keyed::KeyedCapabilityProof>,
        Self::KeyedProofsError,
    > {
        self.inner.keyed_proofs(resource)
    }

    fn keyed_proof_resources(
        &self,
    ) -> std::result::Result<
        Vec<triblespace::core::capability::CapabilityResource>,
        Self::KeyedProofsError,
    > {
        self.inner.keyed_proof_resources()
    }
}

/// Check exact WRITE admission on `collection` against a frozen reader without
/// mutating the store, covering both legacy Ed25519 (including standalone
/// ambient Secrets routes where `open_secrets_collection` does not enforce
/// WRITE) and keyed ML-DSA-44 writers (resolving a delegated writer's own
/// public key blob in memory so retries and refused imports append zero bytes).
pub(crate) fn preflight_protected_write<R: StoreRead + KeyedProofRead>(
    reader: &R,
    collection: Collection<SimpleArchive>,
    key: &NodeKey,
) -> Result<()> {
    match key {
        NodeKey::Legacy(signer) => {
            if !collection.writer_is_admitted_acquiring(reader, signer.verifying_key())? {
                bail!(
                    "protected import: durable signer is not admitted to WRITE Secrets collection {}",
                    hex::encode(collection.handle().raw)
                );
            }
            Ok(())
        }
        NodeKey::Keyed(node) => {
            let with_key = ReadWithOwnKey {
                inner: reader,
                principal: node.handle(),
                public: node.public_key(),
            };
            crate::storage::decide_keyed_write_for(&with_key, collection, node.handle())
        }
    }
}

/// Ciphertext-only publication prepared outside a live store lease. No retained
/// password or plaintext. An explicit verified retry contains no publication.
pub struct PreparedProtectedImport {
    collection: CollectionHandle,
    author: Author,
    fragment: Option<Fragment>,
    report: ImportReport,
}

/// Publication or final durability could not be confirmed. The opaque receipt
/// lets a caller explicitly verify the same import without blindly recreating it.
#[derive(Debug)]
pub struct ProtectedImportPublicationError {
    pub receipt: Id,
}
impl std::fmt::Display for ProtectedImportPublicationError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("protected import publication outcome unknown; verify the retained receipt")
    }
}
impl std::error::Error for ProtectedImportPublicationError {}

impl PreparedProtectedImport {
    pub fn receipt(&self) -> Id {
        self.report.receipt
    }

    /// Publish once with an unswitched legacy signer. This is not a transaction
    /// across replicas: independent NEW imports may intentionally produce
    /// independent protected copies.
    pub fn publish<S: CollectionStoreExt>(
        self,
        store: &mut S,
        signer: &SigningKey,
        collection: SecretsCollection,
    ) -> Result<ImportReport> {
        if collection.handle() != self.collection
            || Author::Legacy(signer.verifying_key()) != self.author
        {
            bail!("protected import: publication binding changed; nothing published");
        }
        if let Some(fragment) = self.fragment {
            store
                .commit(collection.source(), signer, fragment)
                .map_err(|_| ProtectedImportPublicationError {
                    receipt: self.report.receipt,
                })?;
        }
        Ok(self.report)
    }

    /// Publish once through the active node writer (legacy Ed25519 or keyed
    /// ML-DSA-44). Refuses without publishing if either the destination
    /// collection or the active author changed after preparation.
    pub fn publish_authored<S>(
        self,
        writer: &mut Authored<'_, S>,
        collection: SecretsCollection,
    ) -> Result<ImportReport>
    where
        S: Store + KeyedCommitStoreExt,
        S::Snapshot: KeyedProofRead,
    {
        if collection.handle() != self.collection || writer.author() != self.author {
            bail!("protected import: publication binding changed; nothing published");
        }
        if let Some(fragment) = self.fragment {
            writer.commit(collection.source(), fragment).map_err(|_| {
                ProtectedImportPublicationError {
                    receipt: self.report.receipt,
                }
            })?;
        }
        Ok(self.report)
    }
}

impl OnePasswordArchive<'_> {
    /// `None` explicitly creates a NEW protected copy. `Some(receipt)` performs
    /// an authenticated, exact-source retry and never falls back to creation.
    /// No content-equality hint is public: callers retain the returned opaque
    /// receipt ID when they want idempotent retry. All KDF/encryption/decryption
    /// work uses this detached snapshot, outside the live store lease.
    pub fn prepare_protected<R: ProtectedImportReader>(
        &self,
        observed: &SecretsSnapshot<R>,
        author: Author,
        created_at: super::super::IntervalValue,
        protection: Protection<'_>,
        previous_receipt: Option<Id>,
    ) -> Result<PreparedProtectedImport> {
        let collection = observed.collection();
        if let Some(receipt) = previous_receipt {
            let report = self
                .verify_protected_receipt(observed, author, receipt, protection.password)
                .map_err(|error| {
                    ProtectedImportRejection::from_error(
                        ProtectedImportStage::ReceiptVerification,
                        ProtectedImportCode::ReceiptRejected,
                        &error,
                    )
                })?;
            return Ok(PreparedProtectedImport {
                collection,
                author,
                fragment: None,
                report,
            });
        }
        let protect = || Protection {
            password: protection.password,
            device: protection
                .device
                .as_ref()
                .map(|device| protected::DeviceProtection {
                    key_id: device.key_id,
                    seal: device.seal,
                }),
        };
        let anchor = protected::prepare_raw(
            "Protected original export",
            self.original,
            created_at,
            protect(),
        )
        .map_err(|error| {
            ProtectedImportRejection::from_error(
                ProtectedImportStage::Encryption,
                ProtectedImportCode::EncryptionFailed,
                &error,
            )
        })?;
        let archive = anchor.secret;
        let (archive_body, archive_resource, archive_envelope) = raw_binding(&anchor)?;
        let mut fragment = anchor.fragment;
        let mut entries = Fragment::empty();
        let mut item_bodies = Vec::new();
        let mut counts = self.counts;
        for (ordinal, (account_path, account, vault_path, vault, item_path, source)) in
            self.items().enumerate()
        {
            let mut projection = self.project(
                &account_path,
                account,
                &vault_path,
                vault,
                &item_path,
                source,
            );
            // Ordinary imports use the title as their public label. Here it is
            // always a private field, including byte-exact whitespace/NUL cases
            // already represented by project().
            if let Some(title) = source.pointer("/overview/title").and_then(Value::as_str) {
                if title == public_title(source) {
                    projection.fields.push(FieldInput {
                        role: ROLE_CUSTOM,
                        label: Some("1Password original title"),
                        value: FieldValue::Text(title),
                    });
                    counts.fields += 1;
                }
            }
            let sealed = protected::prepare_item(
                "Protected imported item",
                ItemInput {
                    fields: &projection.fields,
                    attachments: &projection.attachments,
                },
                created_at,
                protect(),
            )
            .map_err(|error| {
                ProtectedImportRejection::from_error(
                    ProtectedImportStage::Encryption,
                    ProtectedImportCode::EncryptionFailed,
                    &error,
                )
            })?;
            let (body, resource, envelope) =
                find!((body: ItemBody, resource: CollectionHandle, envelope: BytesHandle),
                pattern!(sealed.fragment.facts(), [{ sealed.secret @ structured_body: ?body,
                    resource_handle: ?resource, protected_envelope: ?envelope }]))
                .next()
                .ok_or_else(|| anyhow!("protected import: prepared item binding unavailable"))?;
            entries += entity! { item_ordinal: ordinal as u64, import_item: sealed.secret,
            imported_body: body, resource_handle: resource, protected_envelope: envelope };
            item_bodies.push((sealed.secret, body));
            fragment += sealed.fragment;
        }
        // The raw source digest and all item associations remain encrypted.
        let private = entity! { metadata::tag: KIND_PROTECTED_1PASSWORD_IMPORT,
        source_fingerprint: self.fingerprint(), source_archive: archive,
        secret_body: archive_body, resource_handle: archive_resource,
        protected_envelope: archive_envelope, import_entry*: entries };
        let plaintext: Blob<SimpleArchive> = private.into_facts().to_blob();
        let receipt = protected::prepare_raw(
            "Protected import receipt",
            plaintext.bytes.as_ref(),
            created_at,
            protect(),
        )
        .map_err(|error| {
            ProtectedImportRejection::from_error(
                ProtectedImportStage::Encryption,
                ProtectedImportCode::EncryptionFailed,
                &error,
            )
        })?;
        let receipt_id = receipt.secret;
        fragment += receipt.fragment;
        fragment += entity! { ExclusiveId::force_ref(&receipt_id) @ metadata::tag: KIND_PROTECTED_1PASSWORD_IMPORT };
        Ok(PreparedProtectedImport {
            collection,
            author,
            fragment: Some(fragment),
            report: ImportReport {
                archive,
                receipt: receipt_id,
                item_versions: item_bodies.iter().map(|(id, _)| *id).collect(),
                item_bodies,
                delivery_resources: Vec::new(),
                counts,
                reused: false,
                view_maintenance_pending: false,
            },
        })
    }

    fn verify_protected_receipt<R: ProtectedImportReader>(
        &self,
        observed: &SecretsSnapshot<R>,
        author: Author,
        receipt: Id,
        password: &[u8],
    ) -> Result<ImportReport> {
        let reader = observed.store_snapshot();
        let source = Collection::<SimpleArchive>::open(reader, observed.collection())?;
        let keyed_commits = match author {
            Author::Legacy(verifying_key) => {
                if !source.writer_is_admitted_acquiring(reader, verifying_key)? {
                    bail!("protected import: importer is not admitted");
                }
                Vec::new()
            }
            Author::Keyed(principal) => {
                crate::storage::decide_keyed_write_for(reader, source, principal)
                    .map_err(|_| anyhow!("protected import: importer is not admitted"))?;
                reader.protected_keyed_commits(observed.collection())?
            }
        };
        // Query the source's actual admitted foundations (including missing
        // ones), not merely the materialized view's resident subset. Selected
        // missing evidence must not silently turn into a new import.
        for member in source.admitted(reader)?.members() {
            let signed = match author {
                Author::Legacy(verifying_key) => {
                    let selectors = BTreeSet::from([CollectionRecordSelector::CommitMember(
                        observed.collection(),
                        member.transmute(),
                    )]);
                    reader
                        .select_records(&selectors)?
                        .into_iter()
                        .any(|record| {
                            matches!(record, CollectionRecord::Commit(commit)
                            if commit.public_key().raw == verifying_key.to_bytes()
                                && commit.verify_strict().is_ok())
                        })
                }
                Author::Keyed(principal) => keyed_commits.iter().any(|commit| {
                    commit.data() == member.transmute()
                        && commit.public_key() == principal
                        && commit.verify(reader).is_ok()
                }),
            };
            if !signed {
                continue;
            }
            let Ok(publication) = reader.get::<TribleSet, _>(member) else {
                continue;
            };
            // Locator, raw body, envelope and resource must be coupled by ONE
            // genuine author publication. Union annotations are not authority.
            for (body, resource, envelope) in find!((body: BytesHandle, resource: CollectionHandle, envelope: BytesHandle),
                pattern!(&publication, [{ receipt @ metadata::tag: KIND_PROTECTED_1PASSWORD_IMPORT,
                    metadata::tag: KIND_SECRET, secret_body: ?body,
                    resource_handle: ?resource, protected_envelope: ?envelope }]))
            {
                let attempt = || -> Result<ImportReport> {
                    let access = exact_access(
                        reader,
                        &publication,
                        observed.collection(),
                        receipt,
                        body,
                        resource,
                        envelope,
                        Purpose::Get,
                    )?;
                    let bytes = access
                        .unlock_password(password)?
                        .open_raw(reader, &access)?;
                    // One aligned zeroizing copy; `bytes` is zeroized on drop.
                    let private: TribleSet =
                        Blob::<SimpleArchive>::new(crate::secrets::encrypted::clear_bytes(&bytes))
                            .try_from_blob()?;
                    for (root, archive, archive_body, archive_resource, archive_envelope) in find!((
                        root: Id, archive: Id, archive_body: BytesHandle, archive_resource: CollectionHandle, archive_envelope: BytesHandle),
                        pattern!(&private, [{ ?root @ metadata::tag: KIND_PROTECTED_1PASSWORD_IMPORT,
                            source_fingerprint: self.fingerprint(), source_archive: ?archive,
                            secret_body: ?archive_body, resource_handle: ?archive_resource,
                            protected_envelope: ?archive_envelope }]))
                    {
                        let candidate = || -> Result<ImportReport> {
                            let access = exact_access(
                                reader,
                                &publication,
                                observed.collection(),
                                archive,
                                archive_body,
                                archive_resource,
                                archive_envelope,
                                Purpose::Get,
                            )?;
                            let original = access
                                .unlock_password(password)?
                                .open_raw(reader, &access)?;
                            if original.as_slice() != self.original {
                                bail!("protected import: source mismatch");
                            }
                            let mut item_bodies = Vec::new();
                            for ordinal in 0..self.counts.items {
                                let mut selected = None;
                                for (id, body, resource, envelope) in find!((id: Id, body: ItemBody, resource: CollectionHandle, envelope: BytesHandle),
                                pattern!(&private, [
                                    { root @ import_entry: _?entry },
                                    { _?entry @ item_ordinal: ordinal as u64, import_item: ?id,
                                        imported_body: ?body, resource_handle: ?resource, protected_envelope: ?envelope }
                                ])) {
                                    let verify = || -> Result<()> {
                                        let access = exact_access(
                                            reader,
                                            &publication,
                                            observed.collection(),
                                            id,
                                            body.transmute(),
                                            resource,
                                            envelope,
                                            Purpose::Inspect,
                                        )?;
                                        let opened = access
                                            .unlock_password(password)?
                                            .open_item(reader.clone(), &access)?;
                                        // Authenticate every projected child, not only the root;
                                        // absent attachment/name/value bytes make retry incomplete.
                                        for child in find!(child: item::PrivateText,
                                            pattern!(opened.facts(), [{ field_text: ?child }]))
                                            .chain(find!(child: item::PrivateText,
                                                pattern!(opened.facts(), [{ private_name: ?child }]))) {
                                            opened.open_child(child)?;
                                        }
                                        for child in find!(child: Inline<inlineencodings::Handle<super::super::encrypted::Encrypted<blobencodings::RawBytes>>>,
                                            pattern!(opened.facts(), [{ attachment_bytes: ?child }]))
                                        {
                                            opened.open_child(child)?;
                                        }
                                        Ok(())
                                    };
                                    if verify().is_ok() {
                                        selected = Some((id, body));
                                        break;
                                    }
                                }
                                item_bodies.push(
                                    selected.ok_or_else(|| {
                                        anyhow!("protected import: incomplete item")
                                    })?,
                                );
                            }
                            let mut counts = self.counts;
                            counts.fields += self
                                .items()
                                .filter(|(_, _, _, _, _, source)| {
                                    source
                                        .pointer("/overview/title")
                                        .and_then(Value::as_str)
                                        .is_some_and(|title| title == public_title(source))
                                })
                                .count();
                            Ok(ImportReport {
                                archive,
                                receipt,
                                item_versions: item_bodies.iter().map(|(id, _)| *id).collect(),
                                item_bodies,
                                delivery_resources: Vec::new(),
                                counts,
                                reused: true,
                                view_maintenance_pending: false,
                            })
                        };
                        if let Ok(report) = candidate() {
                            return Ok(report);
                        }
                    }
                    bail!("protected import: incomplete receipt")
                };
                if let Ok(report) = attempt() {
                    return Ok(report);
                }
            }
        }
        bail!("protected import: selected receipt unavailable or unauthenticated")
    }
}

fn raw_binding(sealed: &SealedVersion) -> Result<(BytesHandle, CollectionHandle, BytesHandle)> {
    find!((body: BytesHandle, resource: CollectionHandle, envelope: BytesHandle),
        pattern!(sealed.fragment.facts(), [{ sealed.secret @ secret_body: ?body,
            resource_handle: ?resource, protected_envelope: ?envelope }]))
    .next()
    .ok_or_else(|| anyhow!("protected import: prepared raw binding unavailable"))
}

/// Exact signed binding, never an ambiguous union-wide envelope selection.
fn exact_access<R: BlobStoreGet>(
    reader: &R,
    publication: &TribleSet,
    collection: CollectionHandle,
    secret: Id,
    body: BytesHandle,
    resource: CollectionHandle,
    envelope: BytesHandle,
    purpose: Purpose,
) -> Result<protected::ProtectedAccess> {
    let structured = purpose != Purpose::Get;
    if !exists!(
        pattern!(publication, [{ secret @ resource_handle: resource, protected_envelope: envelope }])
    ) {
        bail!("protected import: missing signed binding");
    }
    let binding = if structured {
        let item_body: ItemBody = body.transmute();
        if !exists!(
            pattern!(publication, [{ secret @ metadata::tag: KIND_ITEM_VERSION, structured_body: item_body }])
        ) {
            bail!("protected import: missing signed item body");
        }
        entity! { ExclusiveId::force_ref(&secret) @ metadata::tag: KIND_ITEM_VERSION,
        structured_body: item_body, resource_handle: resource, protected_envelope: envelope }
    } else {
        if !exists!(
            pattern!(publication, [{ secret @ metadata::tag: KIND_SECRET, secret_body: body }])
        ) {
            bail!("protected import: missing signed raw body");
        }
        entity! { ExclusiveId::force_ref(&secret) @ metadata::tag: KIND_SECRET,
        secret_body: body, resource_handle: resource, protected_envelope: envelope }
    };
    if !super::super::wrap_recipients(publication, secret).is_empty() {
        bail!("protected import: ordinary recipient envelope is not protected");
    }
    let descriptor: TribleSet = reader.get(resource)?;
    if exists!(
        pattern!(&descriptor, [{ triblespace::core::capability::policy::resource_policy: _?policy }])
    ) || !exists!(pattern!(&descriptor, [{ wrap_secret: secret, secret_body: body }]))
    {
        bail!("protected import: wrong resource protection");
    }
    let access = protected::prepare_access(
        reader,
        binding.facts(),
        collection,
        secret,
        Some(body),
        purpose,
    )?
    .ok_or_else(|| anyhow!("protected import: missing protected envelope"))?;
    if access.resource() != resource {
        bail!("protected import: substituted resource");
    }
    Ok(access)
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
    use triblespace::core::repo::{
        memoryrepo::MemoryRepo, BlobStoreList, BlobStorePut, SnapshotSource,
    };

    const PASSWORD: &[u8] = b"synthetic-local-user-password";
    fn protection() -> Protection<'static> {
        Protection {
            password: PASSWORD,
            device: None,
        }
    }
    fn at() -> super::super::super::IntervalValue {
        let time = hifitime::Epoch::from_unix_seconds(1.0);
        (time, time).try_to_inline().unwrap()
    }
    fn setup() -> (MemoryRepo, SigningKey, SecretsCollection) {
        let signer = SigningKey::from_bytes(&[73; 32]);
        let mut store = MemoryRepo::for_host(signer.verifying_key());
        let collection = SecretsCollection::register(
            &mut store,
            "protected synthetic fixture",
            CollectionPolicy::new(AdmissionPolicy::Open, AdmissionPolicy::Open),
        )
        .unwrap();
        (store, signer, collection)
    }

    #[test]
    fn uncertain_publication_retains_receipt_and_does_not_replay_commit() {
        use triblespace::core::collection::CollectionStore;
        struct LostCommitAck {
            inner: MemoryRepo,
            attempts: usize,
        }
        impl BlobStorePut for LostCommitAck {
            type PutError = <MemoryRepo as BlobStorePut>::PutError;
            fn put<S, T>(
                &mut self,
                item: T,
            ) -> std::result::Result<Inline<inlineencodings::Handle<S>>, Self::PutError>
            where
                S: BlobEncoding + 'static,
                T: IntoBlob<S>,
                inlineencodings::Handle<S>: InlineEncoding,
            {
                self.inner.put(item)
            }
        }
        impl CollectionStore for LostCommitAck {
            type InsertError = std::io::Error;
            fn insert(
                &mut self,
                record: CollectionRecord,
            ) -> std::result::Result<(), Self::InsertError> {
                self.attempts += 1;
                self.inner.insert(record).unwrap();
                Err(std::io::Error::other(
                    "synthetic lost commit acknowledgement",
                ))
            }
        }
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let prepared = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                None,
            )
            .unwrap();
        let expected = prepared.receipt();
        let mut store = LostCommitAck {
            inner: store,
            attempts: 0,
        };
        let error = prepared
            .publish(&mut store, &signer, collection)
            .unwrap_err();
        let retained = error
            .downcast_ref::<ProtectedImportPublicationError>()
            .unwrap()
            .receipt;
        assert_eq!(retained, expected);
        assert_eq!(store.attempts, 1);
        drop(pollster::block_on(collection.ensure(&mut store.inner, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.inner.snapshot().unwrap(), collection)
                .unwrap();
        let retry = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(retained),
            )
            .unwrap()
            .publish(&mut store, &signer, collection)
            .unwrap();
        assert!(retry.reused);
        assert_eq!(store.attempts, 1);
    }

    #[test]
    fn protected_import_preserves_source_graph_privacy_and_exact_retry() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let before =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let prepared = archive
            .prepare_protected(
                &before,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                None,
            )
            .unwrap();
        assert_eq!(
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection)
                .unwrap()
                .support()
                .len(),
            0
        );
        let first = prepared.publish(&mut store, &signer, collection).unwrap();
        assert!(!first.reused);
        assert!(first.delivery_resources.is_empty());
        // Publication is deliberately separate from host upkeep. Repeated
        // passive observations cannot construct a view of the new source.
        let records = store.snapshot().unwrap().records().unwrap().count();
        for _ in 0..2 {
            let pending =
                super::super::super::storage::snapshot(store.snapshot().unwrap(), collection)
                    .unwrap();
            assert_eq!(pending.support().len(), 0);
            assert_eq!(pending.lag().rank9, 1);
            assert_eq!(
                store.snapshot().unwrap().records().unwrap().count(),
                records
            );
        }
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let after =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert_eq!(after.support().len(), 1);
        let facts = after.facts().unwrap();
        assert!(!exists!(
            pattern!(facts, [{ source_fingerprint: _?fingerprint }])
        ));
        for id in [first.archive, first.receipt]
            .into_iter()
            .chain(first.item_versions.iter().copied())
        {
            assert!(super::super::super::wrap_recipients(facts, id).is_empty());
            assert!(after.open(id, &signer).is_err());
        }
        for (id, body) in &first.item_bodies {
            assert!(
                item::open_exact(after.store_snapshot().clone(), facts, *id, *body, &signer)
                    .is_err()
            );
            let access = protected::prepare_access(
                after.store_snapshot(),
                facts,
                collection.handle(),
                *id,
                Some(body.transmute()),
                Purpose::Inspect,
            )
            .unwrap()
            .unwrap();
            let opened = access
                .unlock_password(PASSWORD)
                .unwrap()
                .open_item(after.store_snapshot().clone(), &access)
                .unwrap();
            let titles: Vec<_> =
                find!(text: item::PrivateText, pattern!(opened.facts(), [{ field_text: ?text }]))
                    .map(|text| opened.open_child(text).unwrap().bytes.to_vec())
                    .collect();
            assert!(titles
                .iter()
                .any(|text| text == b"Public synthetic title" || text == b"Second public title"));
        }
        for info in after.store_snapshot().blobs() {
            let blob: Blob<blobencodings::UnknownBlob> =
                after.store_snapshot().get(info.unwrap().handle).unwrap();
            for private in [
                b"SYNTHETIC-PRIVATE-".as_slice(),
                b"Public synthetic title",
                b"Second public title",
                b"synthetic@example.invalid",
            ] {
                assert!(!blob
                    .bytes
                    .windows(private.len())
                    .any(|part| part == private));
            }
        }
        let blob_count = after.store_snapshot().blobs().count();
        let retry = archive
            .prepare_protected(
                &after,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(first.receipt),
            )
            .unwrap()
            .publish(&mut store, &signer, collection)
            .unwrap();
        assert!(retry.reused);
        assert_eq!(retry.item_bodies, first.item_bodies);
        assert_eq!(retry.counts, first.counts);
        assert_eq!(retry.archive, first.archive);
        assert_eq!(retry.receipt, first.receipt);
        let final_snapshot =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert_eq!(final_snapshot.support(), after.support());
        assert_eq!(final_snapshot.store_snapshot().blobs().count(), blob_count);
        assert!(archive
            .prepare_protected(
                &after,
                Author::Legacy(signer.verifying_key()),
                at(),
                Protection {
                    password: b"wrong",
                    device: None
                },
                Some(first.receipt)
            )
            .is_err());
    }

    #[test]
    fn protected_retry_rejects_ordinary_foreign_missing_and_changed_source() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let before =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let ordinary = archive
            .import(&mut store, &signer, collection, &before, at())
            .unwrap();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(ordinary.receipt)
            )
            .is_err());
        let protected = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                None,
            )
            .unwrap()
            .publish(&mut store, &signer, collection)
            .unwrap();
        assert_ne!(protected.archive, ordinary.archive);
        assert_ne!(protected.receipt, ordinary.receipt);
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert_eq!(observed.open(ordinary.archive, &signer).unwrap(), bytes);
        let foreign = SigningKey::from_bytes(&[74; 32]);
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(foreign.verifying_key()),
                at(),
                protection(),
                Some(protected.receipt)
            )
            .is_err());
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(genid().id),
            )
            .is_err());
        let changed = super::super::tests::zip(&[
            ("export.attributes", br#"{"version":3}"#),
            ("export.data", br#"{"accounts":[]}"#),
        ]);
        let changed = OnePasswordArchive::parse(&changed, ImportLimits::default()).unwrap();
        assert!(changed
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(protected.receipt)
            )
            .is_err());
        assert_eq!(
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection)
                .unwrap()
                .support(),
            observed.support()
        );
    }

    #[test]
    fn protected_preparation_failure_never_publishes_or_echoes_device_error() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let calls = std::cell::Cell::new(0);
        let device = |_: &[u8]| {
            calls.set(calls.get() + 1);
            if calls.get() > 1 {
                bail!("SYNTHETIC-PRIVATE-device-error");
            }
            Ok(vec![1, 2, 3])
        };
        let result = archive.prepare_protected(
            &observed,
            Author::Legacy(signer.verifying_key()),
            at(),
            Protection {
                password: PASSWORD,
                device: Some(protected::DeviceProtection {
                    key_id: b"synthetic-device",
                    seal: &device,
                }),
            },
            None,
        );
        assert!(result.is_err());
        let error = result.err().unwrap();
        assert!(!error.to_string().contains("SYNTHETIC-PRIVATE"));
        let rejection = error.downcast_ref::<ProtectedImportRejection>().unwrap();
        assert_eq!(rejection.stage, ProtectedImportStage::Encryption);
        assert_eq!(rejection.code, ProtectedImportCode::EncryptionFailed);
        assert_eq!(rejection.os_error_code, None);
        assert_eq!(
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection)
                .unwrap()
                .support()
                .len(),
            0
        );
        assert!(
            OnePasswordArchive::parse(b"SYNTHETIC-PRIVATE-invalid", ImportLimits::default())
                .is_err()
        );
    }

    #[test]
    fn protected_encryption_failure_keeps_only_static_stage_and_io_errno() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let device = |_: &[u8]| -> Result<Vec<u8>> {
            Err(anyhow::Error::new(std::io::Error::from_raw_os_error(24))
                .context("SYNTHETIC-PRIVATE-device/path-and-value"))
        };
        let error = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                Protection {
                    password: PASSWORD,
                    device: Some(protected::DeviceProtection {
                        key_id: b"synthetic-device",
                        seal: &device,
                    }),
                },
                None,
            )
            .err()
            .unwrap();
        let rejection = error.downcast_ref::<ProtectedImportRejection>().unwrap();
        assert_eq!(rejection.stage, ProtectedImportStage::Encryption);
        assert_eq!(rejection.code, ProtectedImportCode::EncryptionFailed);
        assert_eq!(rejection.os_error_code, Some(24));
        assert!(!format!("{error:#}").contains("SYNTHETIC-PRIVATE"));
        assert_eq!(
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection)
                .unwrap()
                .support()
                .len(),
            0
        );
    }

    #[test]
    fn protected_receipt_requires_one_signed_publication_and_complete_blobs() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let prepared = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                None,
            )
            .unwrap();
        let receipt = prepared.receipt();
        // Publish the exact facts, but omit all encrypted dependencies. Missing
        // receipt/original/item evidence cannot silently create a second copy.
        store
            .commit(
                collection.source(),
                &signer,
                prepared.fragment.unwrap().into_facts().into(),
            )
            .unwrap();
        // The fact indexes are available; encrypted dependencies remain absent.
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(receipt),
            )
            .is_err());
        assert_eq!(observed.support().len(), 1);
    }

    #[test]
    fn protected_retry_cannot_assemble_authority_from_split_publications() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let prepared = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                None,
            )
            .unwrap();
        let receipt = prepared.receipt();
        let mut fragment = prepared.fragment.unwrap();
        let marker = entity! { ExclusiveId::force_ref(&receipt) @ metadata::tag: KIND_PROTECTED_1PASSWORD_IMPORT };
        let complete = fragment.clone();
        *fragment.facts_mut() = fragment.facts().difference(marker.facts());
        store
            .commit(collection.source(), &signer, fragment)
            .unwrap();
        store.commit(collection.source(), &signer, marker).unwrap();
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(receipt),
            )
            .is_err());
        // All bytes already existed; a genuine complete owner publication is
        // precisely the missing provenance, not an alternate decryption route.
        store
            .commit(collection.source(), &signer, complete)
            .unwrap();
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(receipt),
            )
            .is_ok());
    }

    #[test]
    fn protected_retry_requires_attachment_bytes_and_ignores_unrelated_envelope_annotations() {
        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default()).unwrap();
        let (mut store, signer, collection) = setup();
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let prepared = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                None,
            )
            .unwrap();
        let receipt = prepared.receipt();
        let (id, body) = prepared.report.item_bodies[0];
        let fragment = prepared.fragment.unwrap();
        let mut blobs = fragment.blobs().clone();
        let reader = blobs.snapshot().unwrap();
        let access = protected::prepare_access(
            &reader,
            fragment.facts(),
            collection.handle(),
            id,
            Some(body.transmute()),
            Purpose::Inspect,
        )
        .unwrap()
        .unwrap();
        let opened = access
            .unlock_password(PASSWORD)
            .unwrap()
            .open_item(reader.clone(), &access)
            .unwrap();
        let missing = find!(child: Inline<inlineencodings::Handle<super::super::super::encrypted::Encrypted<blobencodings::RawBytes>>>,
            pattern!(opened.facts(), [{ attachment_bytes: ?child }])).next().unwrap();
        for info in reader.blobs() {
            let handle = info.unwrap().handle;
            if handle.raw != missing.raw {
                store
                    .put::<blobencodings::UnknownBlob, _>(
                        reader
                            .get::<Blob<blobencodings::UnknownBlob>, _>(handle)
                            .unwrap(),
                    )
                    .unwrap();
            }
        }
        store
            .commit(collection.source(), &signer, fragment.into_facts().into())
            .unwrap();
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        assert!(archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(receipt),
            )
            .is_err());
        assert_eq!(observed.support().len(), 1);
        // Recover the exact missing dependency, not a replacement import.
        store
            .put::<blobencodings::UnknownBlob, _>(
                reader
                    .get::<Blob<blobencodings::UnknownBlob>, _>(
                        missing.transmute::<inlineencodings::Handle<blobencodings::UnknownBlob>>(),
                    )
                    .unwrap(),
            )
            .unwrap();
        let annotation = entity! { ExclusiveId::force_ref(&receipt) @
        protected_envelope: BytesHandle::new([101; 32]), secret_body: BytesHandle::new([102; 32]) };
        let foreign = SigningKey::from_bytes(&[74; 32]);
        store
            .commit(collection.source(), &foreign, annotation)
            .unwrap();
        drop(pollster::block_on(collection.ensure(&mut store, &signer)).unwrap());
        let observed =
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection).unwrap();
        let retry = archive
            .prepare_protected(
                &observed,
                Author::Legacy(signer.verifying_key()),
                at(),
                protection(),
                Some(receipt),
            )
            .unwrap()
            .publish(&mut store, &signer, collection)
            .unwrap();
        assert!(retry.reused);
        assert_eq!(retry.receipt, receipt);
        assert_eq!(
            super::super::super::storage::snapshot(store.snapshot().unwrap(), collection)
                .unwrap()
                .support(),
            observed.support()
        );
    }

    #[test]
    fn standalone_protected_import_checks_the_override_before_sealing() -> Result<()> {
        use crate::{secrets::Secrets, storage::Storage};
        const CHILD: &str = "FACULTIES_TEST_1PUX_STANDALONE";
        if let Some(dir) = std::env::var_os(CHILD) {
            let dir = std::path::PathBuf::from(dir);
            let path = dir.join("scratch.pile");
            let import = |key: &str| {
                Secrets::with_storage(Storage::new(path.clone(), Some(dir.join(key))))
                    .import_1password_protected(
                        &super::super::tests::fixture(),
                        ImportLimits::default(),
                        protection(),
                        None,
                    )
            };
            let before = std::fs::read(&path)?;
            let denied = import("other.key").unwrap_err();
            assert_eq!(
                denied
                    .downcast_ref::<ProtectedImportRejection>()
                    .unwrap()
                    .stage,
                ProtectedImportStage::DestinationObservation
            );
            assert_eq!(std::fs::read(&path)?, before);
            assert!(!import("owner.key")?.reused);
            return Ok(());
        }

        // Only the child sees the standalone route. The workspace path already
        // checks WRITE itself and would mask a missing preflight here.
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scratch.pile");
        std::fs::File::create(&path)?;
        let owner = dir.path().join("owner.key");
        let signer = crate::storage::initialize_signer(&path, Some(&owner))?;
        crate::storage::initialize_signer(&path, Some(&dir.path().join("other.key")))?;
        let (mut pile, _) = crate::storage::open_pile_signed(&path, Some(&owner))?;
        let root = crate::storage::open_secrets_collection(&mut pile, signer.verifying_key())?;
        pile.close()?;
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", std::thread::current().name().unwrap()])
            .env(CHILD, dir.path())
            .env(
                "TRIBLESPACE_COLLECTION_SECRETS",
                hex::encode(root.handle().raw),
            )
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success() && stdout.contains("1 passed"),
            "{stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }

    #[test]
    fn typed_protected_import_round_trips_retries_and_refuses_unauthorized_writer() -> Result<()> {
        use crate::secrets::Secrets;
        use crate::storage::{Author, Storage};
        use anyhow::Context;
        use std::sync::Arc;
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("protected-import.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        let other = dir.path().join("other.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;

        let bootstrap = Storage::shared_local(path.clone(), Some(key.clone()));
        let scope = crate::secrets::DEFAULT_SCOPE_ID;
        let root = bootstrap.with_authored(|writer, runtime| {
            let node = writer.key().id();
            Ok(bootstrap
                .open_collection_write_as(writer.store(), scope, &node, runtime)?
                .handle())
        })?;
        let storage = bootstrap.with_collections([(scope, root)].into());
        let operations = Secrets::with_storage(storage.clone());
        let bytes = super::super::tests::fixture();
        let limits = ImportLimits::default();

        // Unauthorized ML-DSA-44 key fails at DestinationObservation before any
        // KDF/device-seal work and appends zero bytes to the pile.
        let before_denied = std::fs::read(&path)?;
        let denied_calls = std::cell::Cell::new(0);
        let denied_seal = |_: &[u8]| {
            denied_calls.set(denied_calls.get() + 1);
            Ok(vec![9, 9, 9])
        };
        let denied_ops = Secrets::with_storage(
            Storage::new(path.clone(), Some(other.clone()))
                .with_collections([(scope, root)].into()),
        );
        let denied_err = denied_ops
            .import_1password_protected(
                &bytes,
                limits,
                Protection {
                    password: PASSWORD,
                    device: Some(protected::DeviceProtection {
                        key_id: b"synthetic-device",
                        seal: &denied_seal,
                    }),
                },
                None,
            )
            .unwrap_err();
        let denied_rej = denied_err
            .downcast_ref::<ProtectedImportRejection>()
            .expect("denied import must produce ProtectedImportRejection");
        assert_eq!(
            denied_rej.stage,
            ProtectedImportStage::DestinationObservation
        );
        assert_eq!(denied_rej.code, ProtectedImportCode::DestinationUnavailable);
        assert_eq!(
            denied_calls.get(),
            0,
            "denied writer must never run device seal"
        );
        assert_eq!(std::fs::read(&path)?, before_denied);

        // Authorized typed-only ML-DSA-44 writer imports with device seal re-entering
        // the shared owner (proving the store lease is released during preparation).
        let calls = std::cell::Cell::new(0);
        let seal = |_: &[u8]| {
            operations.list()?;
            calls.set(calls.get() + 1);
            Ok(vec![1, 2, 3])
        };
        let first = operations.import_1password_protected(
            &bytes,
            limits,
            Protection {
                password: PASSWORD,
                device: Some(protected::DeviceProtection {
                    key_id: b"synthetic-device",
                    seal: &seal,
                }),
            },
            None,
        )?;
        assert_eq!(calls.get(), 4);
        assert!(!first.reused);
        assert!(!first.view_maintenance_pending);
        assert!(first.delivery_resources.is_empty());

        // Exact retry succeeds with reused == true and appends zero bytes to the pile.
        let before_retry = std::fs::read(&path)?;
        let retry = operations.import_1password_protected(
            &bytes,
            limits,
            protection(),
            Some(first.receipt),
        )?;
        assert!(retry.reused);
        assert_eq!(retry.receipt, first.receipt);
        assert_eq!(retry.archive, first.archive);
        assert_eq!(retry.item_bodies, first.item_bodies);
        assert_eq!(retry.counts, first.counts);
        assert_eq!(std::fs::read(&path)?, before_retry);

        // Wrong-password retry is rejected at ReceiptVerification with zero bytes appended.
        let wrong_err = operations
            .import_1password_protected(
                &bytes,
                limits,
                Protection {
                    password: b"wrong-password",
                    device: None,
                },
                Some(first.receipt),
            )
            .unwrap_err();
        let wrong_rej = wrong_err
            .downcast_ref::<ProtectedImportRejection>()
            .expect("wrong password retry must produce ProtectedImportRejection");
        assert_eq!(wrong_rej.stage, ProtectedImportStage::ReceiptVerification);
        assert_eq!(wrong_rej.code, ProtectedImportCode::ReceiptRejected);
        assert_eq!(std::fs::read(&path)?, before_retry);

        // Verify password-only unlock (zero delivery key), no node wraps, and
        // active ML-DSA-44 commit attribution (zero legacy commits).
        let unlocked = Secrets::with_storage(
            storage
                .clone()
                .with_protected_access(Arc::new(|request| request.unlock_password(PASSWORD))),
        );
        assert_eq!(&*unlocked.get(first.archive)?, bytes.as_slice());

        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = storage.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            let facts = observed.facts().context("maintained Secrets facts")?;
            for id in [first.archive, first.receipt]
                .into_iter()
                .chain(first.item_versions.iter().copied())
            {
                assert!(super::super::super::wrap_recipients(facts, id).is_empty());
            }
            let snapshot = writer.store().snapshot()?;
            let keyed = snapshot.keyed_commits(root)?;
            assert_eq!(keyed.len(), 1);
            assert_eq!(Author::Keyed(keyed[0].public_key()), writer.author());
            let legacy_commits = snapshot
                .records()?
                .filter(|record| matches!(record, Ok(CollectionRecord::Commit(c)) if c.collection() == root))
                .count();
            assert_eq!(legacy_commits, 0);
            Ok(())
        })?;
        storage.close()?;

        // Switched node (with retained self.ed25519.key beside self.key) and
        // standalone legacy WRITE check on explicit routes:
        let legacy_key = dir.path().join("legacy.key");
        let legacy_signer = crate::storage::initialize_signer(&path, Some(&legacy_key))?;
        let legacy_root = {
            let (mut pile, _) = crate::storage::open_pile_signed(&path, Some(&legacy_key))?;
            let col =
                crate::storage::open_secrets_collection(&mut pile, legacy_signer.verifying_key())?;
            pile.close()?;
            col.handle()
        };
        let other_legacy_key = dir.path().join("other-legacy.key");
        crate::storage::initialize_signer(&path, Some(&other_legacy_key))?;
        let before_legacy_denied = std::fs::read(&path)?;
        let legacy_denied_calls = std::cell::Cell::new(0);
        let legacy_denied_seal = |_: &[u8]| {
            legacy_denied_calls.set(legacy_denied_calls.get() + 1);
            Ok(vec![5, 5, 5])
        };
        let legacy_denied_ops = Secrets::with_storage(
            Storage::new(path.clone(), Some(other_legacy_key))
                .with_collections([(scope, legacy_root)].into()),
        );
        let legacy_denied_err = legacy_denied_ops
            .import_1password_protected(
                &bytes,
                limits,
                Protection {
                    password: PASSWORD,
                    device: Some(protected::DeviceProtection {
                        key_id: b"synthetic-device",
                        seal: &legacy_denied_seal,
                    }),
                },
                None,
            )
            .unwrap_err();
        let legacy_denied_rej = legacy_denied_err
            .downcast_ref::<ProtectedImportRejection>()
            .expect("denied legacy import must produce ProtectedImportRejection");
        assert_eq!(
            legacy_denied_rej.stage,
            ProtectedImportStage::DestinationObservation
        );
        assert_eq!(
            legacy_denied_rej.code,
            ProtectedImportCode::DestinationUnavailable
        );
        assert_eq!(legacy_denied_calls.get(), 0);
        assert_eq!(std::fs::read(&path)?, before_legacy_denied);

        // Retain `legacy_key` as `self.ed25519.key` beside `self.key`: switched
        // node refuses legacy `legacy_root` and verifies its own keyed receipt on `root`.
        std::fs::rename(
            &legacy_key,
            key.with_file_name(signing_key_file::switch::RETIRED_NAME),
        )?;
        let switched_legacy_ops = Secrets::with_storage(
            Storage::new(path.clone(), Some(key.clone()))
                .with_collections([(scope, legacy_root)].into()),
        );
        let switched_legacy_err = switched_legacy_ops
            .import_1password_protected(&bytes, limits, protection(), None)
            .unwrap_err();
        let switched_legacy_rej = switched_legacy_err
            .downcast_ref::<ProtectedImportRejection>()
            .expect("switched node targeting legacy Secrets must reject");
        assert_eq!(
            switched_legacy_rej.stage,
            ProtectedImportStage::DestinationObservation
        );
        assert_eq!(
            switched_legacy_rej.code,
            ProtectedImportCode::DestinationUnavailable
        );

        let switched_storage =
            Storage::shared_local(path.clone(), Some(key)).with_collections([(scope, root)].into());
        let switched_ops = Secrets::with_storage(switched_storage.clone());
        let switched_retry = switched_ops.import_1password_protected(
            &bytes,
            limits,
            protection(),
            Some(first.receipt),
        )?;
        assert!(switched_retry.reused);
        assert_eq!(switched_retry.receipt, first.receipt);
        switched_storage.close()
    }

    #[test]
    fn typed_protected_import_enforces_binding_pre_maintenance_retry_and_tamper_checks(
    ) -> Result<()> {
        use crate::storage::KeyedNode;
        use triblespace::core::blob::Bytes;
        use triblespace::core::capability::capability_action;
        use triblespace::core::collection::descriptor::named_with_policies;
        use triblespace::core::collection::successor::quorum_binding;
        use triblespace::core::collection::{
            empty_metadata_handle, KeyedCommit, ACTION_READ, ACTION_WRITE,
        };
        use triblespace::core::repo::KeyedCommitStore;
        use triblespace::core::signing::{Signer, SigningSignature};

        let signer_a = Signer::ml_dsa_44_from_seed(&[1u8; 32])?;
        let signer_b = Signer::ml_dsa_44_from_seed(&[2u8; 32])?;
        let node_a = NodeKey::Keyed(KeyedNode::new(signer_a, None)?);
        let node_b = NodeKey::Keyed(KeyedNode::new(signer_b, None)?);
        let pub_a = match &node_a {
            NodeKey::Keyed(node) => node.public_key().clone(),
            _ => unreachable!(),
        };
        let pub_b = match &node_b {
            NodeKey::Keyed(node) => node.public_key().clone(),
            _ => unreachable!(),
        };

        let mut store = MemoryRepo::default();
        let make_collection = |store: &mut MemoryRepo, label: &str| -> Result<SecretsCollection> {
            let read_def = entity! { capability_action: ACTION_READ };
            let write_def = entity! { capability_action: ACTION_WRITE };
            let read = quorum_binding(read_def, [pub_a.clone(), pub_b.clone()], 1)?;
            let write = quorum_binding(write_def, [pub_a.clone(), pub_b.clone()], 1)?;
            let descriptor = named_with_policies::<SimpleArchive>(label, read + write);
            let source = store
                .register_collection::<SimpleArchive>(descriptor)
                .map_err(|error| anyhow!("register keyed collection: {error:?}"))?;
            SecretsCollection::from_source(store, source)
        };
        let collection = make_collection(&mut store, "typed protected fixture 1")?;
        let other_collection = make_collection(&mut store, "typed protected fixture 2")?;

        let bytes = super::super::tests::fixture();
        let archive = OnePasswordArchive::parse(&bytes, ImportLimits::default())?;

        // 1. Binding enforcement: changing either author or collection after
        // preparation refuses before committing anything.
        let initial = super::super::super::storage::snapshot(store.snapshot()?, collection)?;
        let prepared_wrong_author =
            archive.prepare_protected(&initial, node_a.author(), at(), protection(), None)?;
        {
            let mut writer_b = Authored::new(&mut store, &node_b);
            let err = prepared_wrong_author
                .publish_authored(&mut writer_b, collection)
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("publication binding changed"),
                "{err:#}"
            );
        }
        let prepared_wrong_collection =
            archive.prepare_protected(&initial, node_a.author(), at(), protection(), None)?;
        {
            let mut writer_a = Authored::new(&mut store, &node_a);
            let err = prepared_wrong_collection
                .publish_authored(&mut writer_a, other_collection)
                .unwrap_err();
            assert!(
                format!("{err:#}").contains("publication binding changed"),
                "{err:#}"
            );
        }
        assert!(store
            .snapshot()?
            .keyed_commits(collection.handle())?
            .is_empty());
        assert!(store
            .snapshot()?
            .keyed_commits(other_collection.handle())?
            .is_empty());

        // 2. Publish with node_a WITHOUT running downstream view maintenance:
        // observed.facts() is None, yet exact retry STILL succeeds with zero
        // new commits or blobs, and foreign admitted author node_b is refused.
        let prepared =
            archive.prepare_protected(&initial, node_a.author(), at(), protection(), None)?;
        let first = {
            let mut writer_a = Authored::new(&mut store, &node_a);
            prepared.publish_authored(&mut writer_a, collection)?
        };
        assert!(!first.reused);
        assert!(first.delivery_resources.is_empty());

        let pre_maint = super::super::super::storage::snapshot(store.snapshot()?, collection)?;
        assert_eq!(pre_maint.support().len(), 0, "no view maintenance yet");
        assert_eq!(pre_maint.lag().rank9, 1, "one unmaintained foundation");
        let commits_before = pre_maint
            .store_snapshot()
            .keyed_commits(collection.handle())?
            .len();
        assert_eq!(commits_before, 1);

        // Foreign admitted ML-DSA-44 author cannot verify node_a's receipt.
        assert!(archive
            .prepare_protected(
                &pre_maint,
                node_b.author(),
                at(),
                protection(),
                Some(first.receipt),
            )
            .is_err());

        // Unrelated annotations on receipt committed by admitted node_b do not
        // poison node_a's verified retry.
        {
            let annotation = entity! { ExclusiveId::force_ref(&first.receipt) @
            protected_envelope: BytesHandle::new([101; 32]), secret_body: BytesHandle::new([102; 32]) };
            let mut writer_b = Authored::new(&mut store, &node_b);
            writer_b.commit(collection.source(), annotation)?;
        }
        let after_noise = super::super::super::storage::snapshot(store.snapshot()?, collection)?;
        let retry_blobs = after_noise.store_snapshot().blobs().count();
        let retry_commits = after_noise
            .store_snapshot()
            .keyed_commits(collection.handle())?
            .len();
        let retry = {
            let prepared_retry = archive.prepare_protected(
                &after_noise,
                node_a.author(),
                at(),
                protection(),
                Some(first.receipt),
            )?;
            let mut writer_a = Authored::new(&mut store, &node_a);
            prepared_retry.publish_authored(&mut writer_a, collection)?
        };
        assert!(retry.reused);
        assert_eq!(retry.receipt, first.receipt);
        assert_eq!(retry.archive, first.archive);
        assert_eq!(retry.item_bodies, first.item_bodies);
        assert_eq!(store.snapshot()?.blobs().count(), retry_blobs);
        assert_eq!(
            store.snapshot()?.keyed_commits(collection.handle())?.len(),
            retry_commits
        );

        // 3. Split KeyedCommit publications by node_a cannot satisfy retry.
        let other_obs =
            super::super::super::storage::snapshot(store.snapshot()?, other_collection)?;
        let split_prepared =
            archive.prepare_protected(&other_obs, node_a.author(), at(), protection(), None)?;
        let split_receipt = split_prepared.receipt();
        let mut split_fragment = split_prepared.fragment.unwrap();
        let marker = entity! { ExclusiveId::force_ref(&split_receipt) @ metadata::tag: KIND_PROTECTED_1PASSWORD_IMPORT };
        *split_fragment.facts_mut() = split_fragment.facts().difference(marker.facts());
        {
            let mut writer_a = Authored::new(&mut store, &node_a);
            writer_a.commit(other_collection.source(), split_fragment)?;
            writer_a.commit(other_collection.source(), marker)?;
        }
        let after_split =
            super::super::super::storage::snapshot(store.snapshot()?, other_collection)?;
        assert!(archive
            .prepare_protected(
                &after_split,
                node_a.author(),
                at(),
                protection(),
                Some(split_receipt),
            )
            .is_err());

        // 4. A KeyedCommit carrying a forged/invalid signature blob is rejected.
        let bad_col = make_collection(&mut store, "typed protected fixture bad sig")?;
        let bad_obs = super::super::super::storage::snapshot(store.snapshot()?, bad_col)?;
        let bad_prepared =
            archive.prepare_protected(&bad_obs, node_a.author(), at(), protection(), None)?;
        let bad_receipt = bad_prepared.receipt();
        let bad_fragment = bad_prepared.fragment.unwrap();
        let (_, facts, _, mut blobs) = bad_fragment.into_parts();
        let blob_snap = blobs.snapshot()?;
        for info in blob_snap.blobs() {
            let handle = info?.handle;
            let raw: Blob<blobencodings::UnknownBlob> = blob_snap.get(handle)?;
            store.put::<blobencodings::UnknownBlob, _>(raw)?;
        }
        let data_handle = store.put::<SimpleArchive, _>(facts)?;
        let raw_signer_a = match &node_a {
            NodeKey::Keyed(node) => node.signer(),
            _ => unreachable!(),
        };
        let (valid_record, pub_blob, _) = KeyedCommit::sign(
            raw_signer_a,
            bad_col.handle(),
            data_handle.transmute(),
            empty_metadata_handle(),
        )?;
        store.put::<SigningPublicKey, _>(pub_blob)?;
        let fake_sig = store.put::<SigningSignature, _>(Blob::<SigningSignature>::new(
            Bytes::from_source(vec![0u8; 2420]),
        ))?;
        let mut forged_bytes = valid_record.to_bytes();
        forged_bytes[160..192].copy_from_slice(&fake_sig.raw);
        let forged = KeyedCommit::from_bytes_trusted(&forged_bytes)?;
        store.insert_keyed_commit(&forged)?;
        let after_forged = super::super::super::storage::snapshot(store.snapshot()?, bad_col)?;
        assert!(archive
            .prepare_protected(
                &after_forged,
                node_a.author(),
                at(),
                protection(),
                Some(bad_receipt),
            )
            .is_err());

        Ok(())
    }
}
