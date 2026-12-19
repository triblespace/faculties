//! Configured native operations over the standalone encrypted Secrets core.
use crate::clock;
use crate::secrets::{self, storage as secret_storage};
#[cfg(test)]
use crate::storage::open_secrets_collection_read;
use crate::storage::{AcquiringReader, FacultySnapshot, NodeKey};
use anyhow::{Context, Result};
use ed25519_dalek::{SigningKey, VerifyingKey};
use faculties_secrets::protected::{self, ProtectedAccess, Protection, Purpose};
use faculties_secrets::resource::{DeliveryLimits, SecretTarget};
use std::path::PathBuf;
use triblespace::core::capability::CapabilityProofId;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;
use zeroize::Zeroizing;

type LeasedItem = secrets::item::OpenedItem<AcquiringReader<FacultySnapshot>>;

#[derive(Clone, Debug)]
pub struct Secrets {
    storage: crate::storage::Storage,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretMetadata {
    pub id: Id,
    pub name: String,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ItemMetadata {
    pub id: Id,
    pub body: secrets::item::ItemBody,
    /// None explicitly means the public label bytes are unavailable/undecodable.
    pub name: Option<String>,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DeliveryReport {
    pub grants: usize,
    pub added_envelopes: usize,
    pub view_maintenance_pending: bool,
}
/// Where a `find` term may occur. Only the public label and the USERNAME and
/// URL fields are searchable; passwords, notes, custom fields, TOTP seeds and
/// attachments are never decrypted by a search.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum FindRole {
    /// The public item label; matching it decrypts nothing.
    Title,
    Username,
    Url,
}
impl FindRole {
    pub const ALL: [Self; 3] = [Self::Title, Self::Username, Self::Url];
    pub fn name(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Username => "username",
            Self::Url => "url",
        }
    }
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|role| role.name() == raw)
    }
    /// The private field role this searches, `None` for the public label.
    fn field_role(self) -> Option<Id> {
        match self {
            Self::Title => None,
            Self::Username => Some(secrets::schema::ROLE_USERNAME),
            Self::Url => Some(secrets::schema::ROLE_URL),
        }
    }
}
/// One matching exact version body. Ids, labels and role names only: the
/// decrypted values that matched never leave the search.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FindMatch {
    pub id: Id,
    pub body: secrets::item::ItemBody,
    /// None explicitly means the public label bytes are unavailable/undecodable.
    pub name: Option<String>,
    pub roles: Vec<FindRole>,
}
/// One ordinary version this key cannot open. Public facts only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnopenableItem {
    pub id: Id,
    pub body: secrets::item::ItemBody,
    /// None explicitly means the public label bytes are unavailable/undecodable.
    pub name: Option<String>,
    pub created_at: secrets::IntervalValue,
    /// Recipient keys holding an envelope for this version id.
    pub recipients: Vec<secrets::RecipientPublicKey>,
    pub own_envelope: bool,
    pub body_resident: bool,
    /// This key opens the body as a general Secrets record (one without the
    /// password-item tag, such as a Care observation): it is not undelivered,
    /// only not an item.
    pub opens_as_record: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FindReport {
    pub matches: Vec<FindMatch>,
    /// Exact version bodies considered.
    pub searched: usize,
    /// User-protected versions: each needs its own local unlock, which a
    /// search never requests, so only their public labels were searched.
    pub protected: usize,
    /// Ordinary versions this key could not open (no envelope delivered to
    /// it, or ciphertext not resident); only their public labels were searched.
    pub unopenable: usize,
    /// Versions this key opens as a general Secrets record that is not a
    /// password item (a Care observation shares the version kind); only their
    /// public labels were searched. Delivered, so not counted as unopenable.
    pub records: usize,
    /// Selected USERNAME/URL children that could not be opened or are not UTF-8.
    pub unreadable_values: usize,
}
impl Secrets {
    pub fn new(pile: PathBuf, key: Option<PathBuf>) -> Self {
        Self::with_storage(crate::storage::Storage::new(pile, key))
    }
    pub fn with_storage(storage: crate::storage::Storage) -> Self {
        Self { storage }
    }
    /// User protection is prepared before opening storage. No node wrap is made.
    pub fn add_protected(
        &self,
        name: &str,
        plaintext: &[u8],
        protection: Protection<'_>,
    ) -> Result<Id> {
        let sealed = protected::prepare_raw(name, plaintext, clock::point_now()?, protection)?;
        self.publish_protected(sealed)
    }

    pub fn add_item_protected(
        &self,
        name: &str,
        input: secrets::item::ItemInput<'_>,
        protection: Protection<'_>,
    ) -> Result<Id> {
        let sealed = protected::prepare_item(name, input, clock::point_now()?, protection)?;
        self.publish_protected(sealed)
    }

    fn write_collection(
        &self,
        writer: &mut crate::storage::Authored<'_>,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<secret_storage::SecretsCollection> {
        let key = writer.key();
        match key {
            NodeKey::Legacy(signer) => self.storage.open_secrets_collection(
                writer.store(),
                signer.verifying_key(),
                runtime,
                true,
            ),
            // A keyed commit checks WRITE on the selected source itself.
            NodeKey::Keyed(_) => {
                self.storage
                    .open_secrets_read_as(writer.store(), &key.id(), runtime)
            }
        }
    }

    fn publish_protected(&self, sealed: secrets::SealedVersion) -> Result<Id> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.write_collection(writer, runtime)?;
            writer
                .commit(collection.source(), sealed.fragment)
                .context("publish protected secret")?;
            writer
                .ensure_downstream(collection.source())
                .context("Protected secret committed, but ensuring its views failed")?;
            Ok(sealed.secret)
        })
    }

    /// Keep acquisition inside the lease. Public metadata and user unlocks
    /// need no delivery key. Only an ordinary encrypted body needs one.
    fn with_observed<T>(
        &self,
        read: impl FnOnce(
            secret_storage::SecretsCollection,
            secrets::SecretsSnapshot<AcquiringReader<FacultySnapshot>>,
            &NodeKey,
        ) -> Result<T>,
    ) -> Result<T> {
        self.storage.with_authored(|writer, runtime| {
            let key = writer.key();
            let collection =
                self.storage
                    .open_secrets_read_as(writer.store(), &key.id(), runtime)?;
            let snapshot = Self::observe(writer, collection, runtime)?;
            read(collection, snapshot, key)
        })
    }

    fn observe(
        writer: &mut crate::storage::Authored<'_>,
        collection: secret_storage::SecretsCollection,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<secrets::SecretsSnapshot<AcquiringReader<FacultySnapshot>>> {
        match writer.key() {
            NodeKey::Legacy(signer) => {
                acquiring_snapshot(writer.store(), collection, signer, runtime, false)
            }
            NodeKey::Keyed(_) => writer.observe_secrets(collection, runtime),
        }
    }

    /// An update can report an existing fulfilment without committing, so
    /// check WRITE before inspecting the request, just as on legacy opens.
    fn request_for_update(
        writer: &mut crate::storage::Authored<'_>,
        collection: secret_storage::SecretsCollection,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<secrets::SecretsSnapshot<AcquiringReader<FacultySnapshot>>> {
        if matches!(writer.key(), NodeKey::Keyed(_)) {
            writer.preflight_write(collection.source(), runtime)?;
        }
        Self::observe(writer, collection, runtime)
    }

    fn prepare_protected(
        &self,
        secret: Id,
        body: Option<secrets::BytesHandle>,
        purpose: Purpose,
    ) -> Result<Option<ProtectedAccess>> {
        self.with_observed(|collection, snapshot, _| {
            let Some(facts) = snapshot.facts() else {
                return Ok(None);
            };
            protected::prepare_access(
                snapshot.store_snapshot(),
                facts,
                collection.handle(),
                secret,
                body,
                purpose,
            )
        })
    }
    /// Ensure this switched keyed node's ML-DSA-44 -> encryption-key binding
    /// is published in the configured Secrets collection so peers can wrap
    /// envelopes to this host. Idempotent: returns `Ok(None)` when already
    /// bound (or on a legacy node).
    pub fn bind_encryption_key(
        &self,
    ) -> Result<Option<faculties_secrets::key_binding::BindingPayloadHandle>> {
        self.storage.with_authored(|writer, runtime| {
            let NodeKey::Keyed(node) = writer.key() else {
                return Ok(None);
            };
            let holder = self.storage.envelope_key_for(writer.key())?;
            let collection = self.write_collection(writer, runtime)?;
            writer.preflight_write(collection.source(), runtime)?;
            let snapshot = writer.observe_secrets(collection, runtime)?;
            let Some((payload, fragment)) = faculties_secrets::key_binding::ensure_binding(
                snapshot.store_snapshot(),
                snapshot.facts(),
                node.signer(),
                holder.verifying_key(),
            )?
            else {
                return Ok(None);
            };
            drop(snapshot);
            writer
                .commit(collection.source(), fragment)
                .context("publish ML-DSA-44 encryption-key binding")?;
            writer
                .ensure_downstream(collection.source())
                .context("Encryption-key binding committed, but ensuring views failed")?;
            Ok(Some(payload))
        })
    }

    /// Encrypt resident bytes once into the colony vault, returning the exact
    /// newly authored version. Every host the collection's READ policy admits
    /// (and on a keyed collection, whose signed encryption-key binding resolves
    /// completely) receives an envelope right after the commit, with no grant.
    pub fn add(&self, name: &str, plaintext: &[u8]) -> Result<Id> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.write_collection(writer, runtime)?;
            if matches!(writer.key(), NodeKey::Keyed(_)) {
                writer.preflight_write(collection.source(), runtime)?;
            }
            let secret = add_raw_to_colony_authored(
                &self.storage,
                writer,
                collection,
                runtime,
                name,
                plaintext,
            )?;
            writer.ensure_downstream(collection.source()).with_context(|| {
                format!(
                    "Encrypted secret {secret:x} was committed and delivered, but ensuring its derived views failed"
                )
            })?;
            Ok(secret)
        })
    }
    /// One fresh whole-item key and one immutable structured version, sealed
    /// into the colony vault and delivered to its hosts like [`Self::add`].
    pub fn add_item(&self, public_label: &str, input: secrets::item::ItemInput<'_>) -> Result<Id> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.write_collection(writer, runtime)?;
            if matches!(writer.key(), NodeKey::Keyed(_)) {
                writer.preflight_write(collection.source(), runtime)?;
            }
            let id = add_item_to_colony_authored(
                &self.storage,
                writer,
                collection,
                runtime,
                public_label,
                input,
            )?;
            writer.ensure_downstream(collection.source()).with_context(|| {
                format!(
                    "Encrypted item {id:x} was committed and delivered, but ensuring its derived views failed"
                )
            })?;
            Ok(id)
        })
    }
    /// Import one byte-exact 1PUX export. Validation precedes storage access;
    /// all encrypted versions and receipt relations publish in one commit,
    /// bound to the colony vault like [`Self::add`] and delivered to its hosts.
    pub fn import_1password(
        &self,
        bytes: &[u8],
        limits: super::onepassword::ImportLimits,
    ) -> Result<super::onepassword::ImportReport> {
        let archive = super::onepassword::OnePasswordArchive::parse(bytes, limits)?;
        self.storage.with_authored(|writer, runtime| {
            let holder = self.storage.envelope_key_for(writer.key())?;
            let keyed_signer = keyed_signer_of(writer.key());
            let collection = self.write_collection(writer, runtime)?;
            if keyed_signer.is_some() {
                writer.preflight_write(collection.source(), runtime)?;
            }
            let observed = Self::observe(writer, collection, runtime)?;
            let colony = secret_storage::colony_vault(&observed, collection)?;
            let mut report = archive.import_into_with(
                writer,
                &holder,
                keyed_signer,
                collection,
                &observed,
                clock::point_now()?,
                Some(colony),
                |writer, fragment| {
                    writer.commit(collection.source(), fragment)?;
                    Ok(())
                },
                |writer| Self::observe(writer, collection, runtime),
            )?;
            drop(observed);
            if !report.reused {
                // Deliver the new versions to every host the colony vault
                // admits. A failure leaves them published; maintain completes it.
                let targets = [report.archive, report.receipt]
                    .into_iter()
                    .chain(report.item_versions.iter().copied())
                    .map(SecretTarget::Secret)
                    .collect::<Vec<_>>();
                let after = Self::observe(writer, collection, runtime)?;
                let (envelopes, count) = secret_storage::prepare_recipient_envelopes(
                    &after,
                    collection,
                    &holder,
                    &targets,
                    clock::now()?,
                )
                .context(
                    "1Password import committed into the colony vault, but delivery to its other hosts failed; run `secrets maintain`",
                )?;
                drop(after);
                if count != 0 {
                    writer.commit(collection.source(), envelopes).context(
                        "1Password import committed into the colony vault, but delivery to its other hosts failed; run `secrets maintain`",
                    )?;
                }
            }
            // A failed attachment does not undo publication. Returning the
            // receipt makes committed success explicit; later explicit host
            // upkeep can publish any remaining derived views.
            report.view_maintenance_pending = writer.ensure_downstream(collection.source()).is_err();
            Ok(report)
        })
    }

    /// Reopen on both sides of detached encryption. Check explicit routes
    /// before registering any index descriptors, even on an exact retry.
    fn protected_import_collection(
        &self,
        writer: &mut crate::storage::Authored<'_>,
        runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    ) -> Result<secret_storage::SecretsCollection> {
        use super::onepassword::preflight_protected_write;
        let key = writer.key();
        let explicit = self.storage.collection_handle(secrets::DEFAULT_SCOPE_ID)?;
        if let Some(handle) = explicit {
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            let source = triblespace::core::collection::Collection::open(&reader, handle)?;
            preflight_protected_write(&reader, source, key)?;
        } else if matches!(key, NodeKey::Keyed(_)) {
            anyhow::bail!("keyed protected import requires an explicit keyed Secrets collection");
        }
        let collection = self.write_collection(writer, runtime)?;
        if let Some(handle) = explicit {
            anyhow::ensure!(
                collection.handle() == handle,
                "protected import destination changed"
            );
        } else {
            let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
            preflight_protected_write(&reader, collection.source(), key)?;
        }
        Ok(collection)
    }

    /// Local user-held protection, distinct from the ordinary node-readable
    /// importer. `None` means NEW; `Some(receipt)` verifies an exact retry.
    /// No password or source bytes enter tool arguments or public metadata.
    pub fn import_1password_protected(
        &self,
        bytes: &[u8],
        limits: super::onepassword::ImportLimits,
        protection: Protection<'_>,
        previous_receipt: Option<Id>,
    ) -> Result<super::onepassword::ImportReport> {
        use super::onepassword::{
            ProtectedImportCode, ProtectedImportRejection, ProtectedImportStage,
        };
        let archive = super::onepassword::OnePasswordArchive::parse(bytes, limits)
            .map_err(ProtectedImportRejection::parse)?;
        let (observed, author) = self
            .storage
            .with_authored(|writer, runtime| {
                let collection = self.protected_import_collection(writer, runtime)?;
                // Keep the frozen observation across preparation without holding the lease.
                let reader = AcquiringReader::new(writer.store().snapshot()?, runtime.clone());
                let observed = secret_storage::snapshot_acquiring(reader, collection)?;
                Ok((observed, writer.author()))
            })
            .map_err(|error| {
                ProtectedImportRejection::from_error(
                    ProtectedImportStage::DestinationObservation,
                    ProtectedImportCode::DestinationUnavailable,
                    &error,
                )
            })?;
        let created_at = clock::point_now().map_err(ProtectedImportRejection::preparation)?;
        let prepared = archive
            .prepare_protected(&observed, author, created_at, protection, previous_receipt)
            .map_err(ProtectedImportRejection::preparation)?;
        let receipt = prepared.receipt();
        self.storage
            .with_authored(|writer, runtime| {
                let collection = self.protected_import_collection(writer, runtime)?;
                let mut report = prepared.publish_authored(writer, collection)?;
                if !report.reused {
                    report.view_maintenance_pending =
                        writer.ensure_downstream(collection.source()).is_err();
                }
                Ok(report)
            })
            .map_err(|_| super::onepassword::ProtectedImportPublicationError { receipt }.into())
    }
    /// Issue native, non-delegating delivery grants for an explicit finite
    /// selection, then deliver missing envelopes in one selected maintenance
    /// pass and one store open. This never grants collection READ/WRITE. A
    /// failure can leave additive grants/envelopes published; exact retries are
    /// safe. An empty target list is refused, never interpreted as all secrets.
    pub fn grant_selected(
        &self,
        targets: &[SecretTarget],
        recipients: &[VerifyingKey],
        limits: DeliveryLimits,
    ) -> Result<DeliveryReport> {
        for recipient in recipients {
            if recipient.is_weak()
                || recipient.to_edwards().compress().to_bytes() != recipient.to_bytes()
            {
                anyhow::bail!("selected delivery requires canonical, non-weak recipient keys");
            }
        }
        let raw: Vec<[u8; 32]> = recipients.iter().map(VerifyingKey::to_bytes).collect();
        self.grant_selected_with_mode(targets, &raw, limits, true)
    }

    /// [`Self::grant_selected`] accepting 32-byte recipient keys: Ed25519
    /// public keys on legacy nodes, or ML-DSA-44 public-key handles on keyed
    /// nodes.
    pub fn grant_selected_raw(
        &self,
        targets: &[SecretTarget],
        recipients: &[[u8; 32]],
        limits: DeliveryLimits,
    ) -> Result<DeliveryReport> {
        self.grant_selected_with_mode(targets, recipients, limits, false)
    }

    fn grant_selected_with_mode(
        &self,
        targets: &[SecretTarget],
        recipients: &[[u8; 32]],
        limits: DeliveryLimits,
        legacy_only: bool,
    ) -> Result<DeliveryReport> {
        limits.validate()?;
        if targets.is_empty() {
            anyhow::bail!("selected delivery requires at least one explicit target");
        }
        let targets = targets
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect::<Vec<_>>();
        let recipients = recipients
            .iter()
            .copied()
            .collect::<std::collections::BTreeSet<_>>();
        if recipients.is_empty() {
            return Ok(DeliveryReport::default());
        }
        self.storage.with_authored(|writer, runtime| {
            let keyed = matches!(writer.key(), NodeKey::Keyed(_));
            if legacy_only && keyed {
                anyhow::bail!(
                    "keyed Secrets grants require ML-DSA-44 public-key handles, not Ed25519 keys"
                );
            }
            let collection = self.write_collection(writer, runtime)?;
            if keyed {
                writer.preflight_write(collection.source(), runtime)?;
            }
            let observed = Self::observe(writer, collection, runtime)?;
            let mut proofs = std::collections::BTreeSet::new();
            match writer.key() {
                NodeKey::Legacy(signer) => {
                    for target in &targets {
                        for recipient in &recipients {
                            let vk = VerifyingKey::from_bytes(recipient).map_err(|_| {
                                anyhow::anyhow!("invalid Ed25519 recipient public key")
                            })?;
                            proofs.extend(secrets::resource::grant(
                                writer.store(),
                                signer,
                                &observed,
                                *target,
                                vk,
                                limits,
                                false,
                            )?);
                        }
                    }
                }
                NodeKey::Keyed(node) => {
                    let holder = targets
                        .iter()
                        .any(|t| matches!(t, SecretTarget::Secret(_)))
                        .then(|| self.storage.envelope_key_for(writer.key()))
                        .transpose()?;
                    for target in &targets {
                        for recipient in &recipients {
                            proofs.extend(secrets::resource::grant_keyed(
                                writer.store(),
                                node.signer(),
                                holder.as_ref(),
                                &observed,
                                *target,
                                Inline::new(*recipient),
                                limits,
                                false,
                            )?);
                        }
                    }
                }
            }
            drop(observed);
            let holder = self.storage.envelope_key_for(writer.key())?;
            let after = Self::observe(writer, collection, runtime)?;
            let (envelopes, added_envelopes) = secret_storage::prepare_recipient_envelopes(
                &after,
                collection,
                &holder,
                &targets,
                clock::now()?,
            )?;
            drop(after);
            if added_envelopes != 0 {
                writer
                    .commit(collection.source(), envelopes)
                    .context("publish additive recipient envelopes")?;
            }
            let view_maintenance_pending = writer.ensure_downstream(collection.source()).is_err();
            Ok(DeliveryReport {
                grants: proofs.len(),
                added_envelopes,
                view_maintenance_pending,
            })
        })
    }
    /// Public labels only; never opens any item ciphertext.
    pub fn list_items(&self) -> Result<Vec<ItemMetadata>> {
        self.with_observed(|_, snapshot, _| {
            let Some(facts) = snapshot.facts() else {
                return Ok(Vec::new());
            };
            Ok(secrets::item::rows(facts)
                .into_iter()
                .map(|row| ItemMetadata {
                    id: row.id,
                    body: row.body,
                    name: secrets::read_text(snapshot.store_snapshot(), row.name).ok(),
                })
                .collect())
        })
    }
    /// Every ordinary structured version this key cannot open, with the public
    /// recipients that do hold an envelope for it. Only the item archive is
    /// tried, as `find` does; no field value is opened. Each row says whether
    /// this key has any envelope and whether the ciphertext body is resident,
    /// which separates "never delivered here" from "delivered but unusable".
    /// User-protected versions are not ordinary deliveries and are skipped.
    pub fn unopenable_items(&self) -> Result<Vec<UnopenableItem>> {
        self.with_observed(|_, snapshot, key| {
            use secrets::schema::*;
            let Some(facts) = snapshot.facts() else {
                return Ok(Vec::new());
            };
            let reader = snapshot.store_snapshot();
            let holder = key.id().place().map(|_| self.storage.envelope_key_for(key)).transpose()?;
            let mut seen = std::collections::BTreeSet::new();
            let mut rows = Vec::new();
            for row in secrets::item::rows(facts) {
                let (id, body) = (row.id, row.body);
                if !seen.insert((id, body))
                    || exists!(pattern!(facts, [{ id @ protected_envelope: _?envelope }]))
                    || holder.as_ref().is_some_and(|signer| secrets::item::open_exact(reader.clone(), facts, id, body, signer).is_ok())
                {
                    continue;
                }
                let recipients = secrets::wrap_recipients(facts, id);
                rows.push(UnopenableItem {
                    id,
                    body,
                    name: secrets::read_text(reader, row.name).ok(),
                    created_at: row.created_at,
                    own_envelope: holder.as_ref().is_some_and(|signer| recipients.contains(&signer.verifying_key().to_bytes())),
                    body_resident: reader
                        .get::<Blob<secrets::encrypted::Encrypted<blobencodings::SimpleArchive>>, _>(body)
                        .is_ok(),
                    recipients: recipients.into_iter().collect(),
                    opens_as_record: holder.as_ref().is_some_and(|signer| secrets::record::open(reader.clone(), facts, id, signer)
                        .is_ok_and(|records| records.iter().any(|record| record.body() == body))),
                });
            }
            Ok(rows)
        })
    }
    /// Disclose every decryptable exact body alternative, without choosing one.
    pub fn open_item(&self, secret: Id) -> Result<Vec<secrets::item::ItemBody>> {
        self.with_observed(|_, snapshot, key| {
            if snapshot.facts().is_some_and(|facts| {
                exists!(pattern!(facts, [
                    { secret @ secrets::schema::protected_envelope: _?envelope }
                ]))
            }) {
                // Body alternatives are public metadata. Do not decrypt merely
                // to list a protected version's exact advertised selectors.
                return Ok(snapshot
                    .facts()
                    .map(|facts| {
                        secrets::item::rows(facts)
                            .into_iter()
                            .filter(|row| row.id == secret)
                            .map(|row| row.body)
                            .collect::<std::collections::BTreeSet<_>>()
                            .into_iter()
                            .collect()
                    })
                    .unwrap_or_default());
            }
            Ok(snapshot
                .open_item(secret, &self.storage.envelope_key_for(key)?)?
                .into_iter()
                .map(|item| item.body())
                .collect())
        })
    }
    fn with_item_body<T>(
        &self,
        secret: Id,
        body: secrets::item::ItemBody,
        purpose: Purpose,
        operation: impl FnOnce(&LeasedItem) -> Result<T>,
    ) -> Result<T> {
        let prepared = self.prepare_protected(secret, Some(body.transmute()), purpose.clone())?;
        // The preparation closure has returned and released its store lease.
        // No tool is replayed: only this explicit read continuation proceeds.
        let unlocked = prepared
            .as_ref()
            .map(|request| self.storage.resolve_protected(request))
            .transpose()?;
        self.with_observed(|collection, snapshot, key| {
            let fresh = snapshot
                .facts()
                .map(|facts| {
                    protected::prepare_access(
                        snapshot.store_snapshot(),
                        facts,
                        collection.handle(),
                        secret,
                        Some(body.transmute()),
                        purpose,
                    )
                })
                .transpose()?
                .flatten();
            let item = match (prepared, unlocked, fresh) {
                (Some(prepared), Some(unlocked), Some(fresh)) => {
                    unlocked.validate(&prepared)?;
                    unlocked.open_item(snapshot.store_snapshot().clone(), &fresh)?
                }
                (None, None, None) => {
                    snapshot.open_item_body(secret, body, &self.storage.envelope_key_for(key)?)?
                }
                _ => anyhow::bail!("protected access binding changed; nothing was disclosed"),
            };
            operation(&item)
        })
    }
    /// Export native facts, not an acquiring reader whose owner has closed.
    pub fn open_item_body(&self, secret: Id, body: secrets::item::ItemBody) -> Result<TribleSet> {
        self.with_item_body(secret, body, Purpose::OpenFacts, |item| {
            Ok(item.facts().clone())
        })
    }
    /// Selected cold acquisition and decryption happen while the store lease is
    /// alive. Only independently owned plaintext bytes leave the operation.
    pub fn open_item_child<T: BlobEncoding>(
        &self,
        secret: Id,
        body: secrets::item::ItemBody,
        child: Inline<inlineencodings::Handle<secrets::encrypted::Encrypted<T>>>,
    ) -> Result<Blob<T>> {
        let purpose = if T::id() == blobencodings::UTF8String::id() {
            Purpose::ExportText { child: child.raw }
        } else {
            Purpose::ExportBytes { child: child.raw }
        };
        self.with_item_body(secret, body, purpose, |item| item.open_child(child))
    }
    /// Compute a current TOTP inside the same exact admitted item/store lease.
    /// Only the short-lived code, bounds, parameters and identity leave it.
    pub fn item_totp(
        &self,
        secret: Id,
        body: secrets::item::ItemBody,
        child: secrets::item::PrivateText,
    ) -> Result<secrets::totp::Code> {
        self.with_item_body(secret, body, Purpose::Totp { child: child.raw }, |item| {
            item.totp(child)
        })
    }
    /// Read-only native relation inspection. Values/filenames stay encrypted;
    /// repeated relations and unknown role IDs are emitted without a catalog.
    pub fn inspect_item(
        &self,
        secret: Id,
        body: secrets::item::ItemBody,
        out: &mut crate::out::Out<'_>,
    ) -> Result<()> {
        use secrets::item::PrivateText;
        use secrets::schema::*;
        use triblespace::core::metadata;
        self.with_item_body(secret, body, Purpose::Inspect, |item| {
            for (field, role) in find!((field: Id, role: Id), pattern!(item.facts(), [
                {metadata::tag: KIND_ITEM, item_field: ?field}, {?field @ field_role: ?role}])) {
                let known = [(ROLE_USERNAME, "username"), (ROLE_PASSWORD, "password"), (ROLE_URL, "url"),
                    (ROLE_NOTES, "notes"), (ROLE_CUSTOM, "custom")].into_iter().find(|(id, _)| *id == role);
                let label = known.map(|(_, name)| format!(" {name}")).unwrap_or_default();
                out.line(format!("field {field:x} role {role:x}{label}"))?;
            }
            for (field, text) in find!((field: Id, text: PrivateText), pattern!(item.facts(), [
                {metadata::tag: KIND_ITEM, item_field: ?field}, {?field @ field_text: ?text}])) {
                out.line(format!("field {field:x} text blake3:{}", hex::encode(text.raw)))?;
            }
            for (field, name) in find!((field: Id, name: PrivateText), pattern!(item.facts(), [
                {metadata::tag: KIND_ITEM, item_field: ?field}, {?field @ private_name: ?name}])) {
                out.line(format!("field {field:x} private-name text blake3:{}", hex::encode(name.raw)))?;
            }
            for (attachment, bytes) in find!((attachment: Id,
                bytes: Inline<inlineencodings::Handle<secrets::encrypted::Encrypted<blobencodings::RawBytes>>>),
                pattern!(item.facts(), [{metadata::tag: KIND_ITEM, item_attachment: ?attachment},
                    {?attachment @ attachment_bytes: ?bytes}])) {
                out.line(format!("attachment {attachment:x} bytes blake3:{}", hex::encode(bytes.raw)))?;
            }
            for (attachment, name) in find!((attachment: Id, name: PrivateText), pattern!(item.facts(), [
                {metadata::tag: KIND_ITEM, item_attachment: ?attachment}, {?attachment @ private_name: ?name}])) {
                out.line(format!("attachment {attachment:x} private-name text blake3:{}", hex::encode(name.raw)))?;
            }
            Ok(())
        })
    }
    /// Case-insensitive substring search over every structured version: its
    /// public label and, when selected, its USERNAME and URL fields. A version
    /// matches when every term occurs in at least one selected role; the
    /// roles in which any term occurred are reported. An empty role selection
    /// means all three. Only the item archive and its USERNAME/URL children
    /// are decrypted, in one store lease with the node key; user-protected
    /// versions are never unlocked and are counted instead, as are versions
    /// this key cannot open. Unknown roles, missing fields and non-UTF-8
    /// values are simply not matched.
    pub fn find_items(&self, terms: &[&str], roles: &[FindRole]) -> Result<FindReport> {
        let needles: Vec<Vec<char>> = terms
            .iter()
            .map(|term| term.chars().flat_map(char::to_lowercase).collect())
            .collect();
        anyhow::ensure!(
            !needles.is_empty() && needles.iter().all(|needle| !needle.is_empty()),
            "find needs at least one non-empty term"
        );
        let mut roles = if roles.is_empty() {
            FindRole::ALL.to_vec()
        } else {
            roles.to_vec()
        };
        roles.sort();
        roles.dedup();
        let private = roles.iter().any(|role| role.field_role().is_some());
        self.with_observed(|_, snapshot, key| {
            use secrets::item::PrivateText;
            use secrets::schema::*;
            use triblespace::core::metadata;
            let holder = (private && key.id().place().is_some())
                .then(|| self.storage.envelope_key_for(key))
                .transpose()?;
            let mut report = FindReport::default();
            let Some(facts) = snapshot.facts() else {
                return Ok(report);
            };
            let reader = snapshot.store_snapshot();
            // Scratch for this one search: each exact body once, with every
            // public label its version carries.
            let mut versions = std::collections::BTreeMap::<_, Vec<Option<String>>>::new();
            for row in secrets::item::rows(facts) {
                versions
                    .entry((row.id, row.body))
                    .or_default()
                    .push(secrets::read_text(reader, row.name).ok());
            }
            report.searched = versions.len();
            for ((id, body), names) in versions {
                let mut hit = vec![false; needles.len()];
                let mut matched: Vec<FindRole> = Vec::new();
                let mut note = |role: FindRole, text: &str| {
                    let mut any = false;
                    for (needle, hit) in needles.iter().zip(hit.iter_mut()) {
                        if contains_folded(text, needle) {
                            *hit = true;
                            any = true;
                        }
                    }
                    if any && !matched.contains(&role) {
                        matched.push(role);
                    }
                };
                if roles.contains(&FindRole::Title) {
                    for name in names.iter().flatten() {
                        note(FindRole::Title, name);
                    }
                }
                if private {
                    if exists!(pattern!(facts, [{ id @ protected_envelope: _?envelope }])) {
                        report.protected += 1;
                    } else if let Some(signer) = holder.as_ref() {
                        match secrets::item::open_exact(reader.clone(), facts, id, body, signer) {
                            Err(_)
                                if secrets::record::open(reader.clone(), facts, id, signer)
                                    .is_ok_and(|records| {
                                        records.iter().any(|record| record.body() == body)
                                    }) =>
                            {
                                report.records += 1
                            }
                            Err(_) => report.unopenable += 1,
                            Ok(item) => {
                                for &role in &roles {
                                    let Some(field_role_id) = role.field_role() else {
                                        continue;
                                    };
                                    for text in find!(text: PrivateText, pattern!(item.facts(), [
                                        { metadata::tag: KIND_ITEM, item_field: _?field },
                                        { _?field @ field_role: field_role_id, field_text: ?text },
                                    ])) {
                                        // The clear blob zeroizes its buffer on drop;
                                        // matching folds case without copying it.
                                        match item.open_child(text) {
                                            Ok(clear) => {
                                                match std::str::from_utf8(clear.bytes.as_ref()) {
                                                    Ok(value) => note(role, value),
                                                    Err(_) => report.unreadable_values += 1,
                                                }
                                            }
                                            Err(_) => report.unreadable_values += 1,
                                        }
                                    }
                                }
                            }
                        }
                    } else {
                        report.unopenable += 1;
                    }
                }
                if hit.iter().all(|hit| *hit) {
                    matched.sort();
                    report.matches.push(FindMatch {
                        id,
                        body,
                        name: names.into_iter().flatten().next(),
                        roles: matched,
                    });
                }
            }
            Ok(report)
        })
    }
    /// Explicitly open one exact version. Callers decide how plaintext is used.
    pub fn get(&self, secret: Id) -> Result<Zeroizing<Vec<u8>>> {
        let prepared = self.prepare_protected(secret, None, Purpose::Get)?;
        let unlocked = prepared
            .as_ref()
            .map(|request| self.storage.resolve_protected(request))
            .transpose()?;
        self.with_observed(|collection, snapshot, key| {
            let fresh = snapshot
                .facts()
                .map(|facts| {
                    protected::prepare_access(
                        snapshot.store_snapshot(),
                        facts,
                        collection.handle(),
                        secret,
                        None,
                        Purpose::Get,
                    )
                })
                .transpose()?
                .flatten();
            match (prepared, unlocked, fresh) {
                (Some(prepared), Some(unlocked), Some(fresh)) => {
                    unlocked.validate(&prepared)?;
                    unlocked.open_raw(snapshot.store_snapshot(), &fresh)
                }
                (None, None, None) => snapshot
                    .open(secret, &self.storage.envelope_key_for(key)?)
                    .map(Zeroizing::new),
                _ => anyhow::bail!("protected access binding changed; nothing was disclosed"),
            }
        })
    }
    /// Metadata only. Listing never attempts plaintext decryption.
    pub fn list(&self) -> Result<Vec<SecretMetadata>> {
        self.with_observed(|_, snapshot, _| {
            let Some(facts) = snapshot.facts() else {
                return Ok(Vec::new());
            };
            secrets::secret_rows(facts)
                .into_iter()
                .map(|row| {
                    Ok(SecretMetadata {
                        id: row.id,
                        name: secrets::read_text(snapshot.store_snapshot(), row.name)?,
                    })
                })
                .collect()
        })
    }
    /// Bind every existing ordinary version this key opens, not protected and
    /// not already in a vault, to the colony vault, keeping its version id.
    /// A version whose bound descriptor cannot be read is skipped and
    /// reported. With `commit` false there is no adoption commit and the plan
    /// is returned (reads may still fetch or cache blobs); with `commit` true
    /// the bindings publish in one commit and the vault's hosts receive their
    /// envelopes. Running it again adopts nothing. Plaintext is never printed
    /// or returned, but bodies are decrypted internally to authenticate keys.
    pub fn adopt_colony(&self, commit: bool) -> Result<secret_storage::ColonyAdoption> {
        self.storage.with_authored(|writer, runtime| {
            let holder = self.storage.envelope_key_for(writer.key())?;
            let keyed_signer = keyed_signer_of(writer.key());
            let collection = if commit {
                let c = self.write_collection(writer, runtime)?;
                if keyed_signer.is_some() {
                    writer.preflight_write(c.source(), runtime)?;
                }
                c
            } else {
                let node = writer.key().id();
                self.storage
                    .open_secrets_read_as(writer.store(), &node, runtime)?
            };
            let report = secret_storage::adopt_into_colony_with(
                writer,
                &holder,
                keyed_signer,
                collection,
                |writer| Self::observe(writer, collection, runtime),
                |writer, fragment| {
                    writer.commit(collection.source(), fragment)?;
                    Ok(())
                },
                clock::now()?,
                commit,
            )?;
            if report.committed || report.delivered != 0 {
                writer.ensure_downstream(collection.source()).context(
                    "Colony adoption was committed, but ensuring its derived views failed",
                )?;
            }
            Ok(report)
        })
    }
    /// Explicit key-delivery maintenance; does not grant new capabilities.
    pub fn maintain(&self) -> Result<usize> {
        self.maintain_selected(&[])
    }
    pub fn maintain_selected(&self, selected: &[SecretTarget]) -> Result<usize> {
        self.storage.with_authored(|writer, runtime| {
            let holder = self.storage.envelope_key_for(writer.key())?;
            let legacy = matches!(writer.key(), crate::storage::NodeKey::Legacy(_));
            let collection = self.write_collection(writer, runtime)?;
            let snapshot = if legacy {
                acquiring_snapshot(writer.store(), collection, &holder, runtime, true)?
            } else {
                writer.preflight_write(collection.source(), runtime)?;
                writer.observe_secrets(collection, runtime)?
            };
            let binding_fragment = match writer.key() {
                NodeKey::Keyed(node) => faculties_secrets::key_binding::ensure_binding(
                    snapshot.store_snapshot(),
                    snapshot.facts(),
                    node.signer(),
                    holder.verifying_key(),
                )?
                .map(|(_, frag)| frag),
                NodeKey::Legacy(_) => None,
            };
            let (mut fragment, count) = secret_storage::prepare_recipient_envelopes(
                &snapshot,
                collection,
                &holder,
                selected,
                clock::now()?,
            )?;
            drop(snapshot);
            let publish_binding = binding_fragment.is_some();
            if let Some(binding_frag) = binding_fragment {
                fragment += binding_frag;
            }
            if count != 0 || publish_binding {
                writer
                    .commit(collection.source(), fragment)
                    .context("publish additive recipient envelopes")?;
                writer.ensure_downstream(collection.source()).context(
                    "Recipient envelopes were committed, but ensuring their derived views failed",
                )?;
            }
            Ok(count)
        })
    }
    /// Sign resource-specific delivery authority, without granting collection
    /// READ/WRITE and without delivering or exporting plaintext.
    pub fn grant(
        &self,
        target: SecretTarget,
        recipient: VerifyingKey,
        limits: DeliveryLimits,
        delegate: bool,
    ) -> Result<Vec<CapabilityProofId>> {
        self.grant_with_mode(target, recipient.to_bytes(), limits, delegate, true)
    }

    /// Sign resource-specific delivery authority for an ML-DSA-44 principal on
    /// a keyed node, or an Ed25519 verifying key on a legacy node.
    pub fn grant_raw(
        &self,
        target: SecretTarget,
        recipient: [u8; 32],
        limits: DeliveryLimits,
        delegate: bool,
    ) -> Result<Vec<CapabilityProofId>> {
        self.grant_with_mode(target, recipient, limits, delegate, false)
    }

    fn grant_with_mode(
        &self,
        target: SecretTarget,
        recipient: [u8; 32],
        limits: DeliveryLimits,
        delegate: bool,
        legacy_only: bool,
    ) -> Result<Vec<CapabilityProofId>> {
        self.storage.with_authored(|writer, runtime| {
            let keyed = matches!(writer.key(), NodeKey::Keyed(_));
            if legacy_only && keyed {
                anyhow::bail!(
                    "keyed Secrets grants require an ML-DSA-44 public-key handle, not an Ed25519 key"
                );
            }
            let node = writer.key().id();
            let collection = self
                .storage
                .open_secrets_read_as(writer.store(), &node, runtime)?;
            let snapshot = match target {
                SecretTarget::Resource(_) => secret_storage::snapshot_acquiring(
                    AcquiringReader::new(
                        writer.store().snapshot()?,
                        std::sync::Arc::clone(runtime),
                    ),
                    collection,
                )?,
                SecretTarget::Secret(_) => Self::observe(writer, collection, runtime)?,
            };
            match writer.key() {
                NodeKey::Legacy(signer) => {
                    let vk = VerifyingKey::from_bytes(&recipient)
                        .map_err(|_| anyhow::anyhow!("invalid Ed25519 recipient public key"))?;
                    secrets::resource::grant(
                        writer.store(),
                        signer,
                        &snapshot,
                        target,
                        vk,
                        limits,
                        delegate,
                    )
                }
                NodeKey::Keyed(node) => {
                    let holder = matches!(target, SecretTarget::Secret(_))
                        .then(|| self.storage.envelope_key_for(writer.key()))
                        .transpose()?;
                    secrets::resource::grant_keyed(
                        writer.store(),
                        node.signer(),
                        holder.as_ref(),
                        &snapshot,
                        target,
                        Inline::new(recipient),
                        limits,
                        delegate,
                    )
                }
            }
        })
    }
}

/// Whether `haystack` contains `needle` (already lowercased), comparing
/// lowercased characters without building a lowercased copy of `haystack`,
/// so a decrypted value is never duplicated into an unzeroized buffer.
fn contains_folded(haystack: &str, needle: &[char]) -> bool {
    haystack.char_indices().any(|(start, _)| {
        let mut folded = haystack[start..].chars().flat_map(char::to_lowercase);
        needle.iter().all(|want| folded.next() == Some(*want))
    })
}

/// One native rendering of a search, shared by the CLI and MCP. Ids, exact
/// body handles, public labels and role names only, then one count line.
pub(crate) fn write_find(report: &FindReport, out: &mut crate::out::Out<'_>) -> Result<()> {
    for found in &report.matches {
        let roles = found
            .roles
            .iter()
            .map(|role| role.name())
            .collect::<Vec<_>>()
            .join(",");
        let label = match &found.name {
            Some(name) => format!("public-name {name}"),
            None => "public-name-unavailable".to_owned(),
        };
        out.line(format!(
            "{:x} body blake3:{} matched {roles} {label}",
            found.id,
            hex::encode(found.body.raw)
        ))?;
    }
    out.line(format!(
        "{} match(es) in {} version(s); {} protected and {} not openable by this key, \
         {} general record(s) that are not items (public label searched only); \
         {} unreadable value(s)",
        report.matches.len(),
        report.searched,
        report.protected,
        report.unopenable,
        report.records,
        report.unreadable_values
    ))
}

/// One native representation shared by the explicit CLI/MCP disclosure paths.
/// One request as text: public metadata, then one line per field.
pub(crate) fn write_request_form(form: &RequestForm, out: &mut crate::out::Out<'_>) -> Result<()> {
    let state = if form.declined {
        "declined".to_owned()
    } else if form.fulfilled_by.is_empty() {
        "open".to_owned()
    } else {
        let items: Vec<_> = form
            .fulfilled_by
            .iter()
            .map(|id| format!("{id:x}"))
            .collect();
        format!("saved as {}", items.join(","))
    };
    out.line(format!(
        "request {:x}  {}  {state}  requester {:x} recipient {:x}",
        form.id, form.label, form.requester, form.recipient
    ))?;
    out.line(format!("  reason: {}", form.reason))?;
    for field in &form.fields {
        let kind = field.kind.map_or("unknown", |kind| kind.name());
        let required = if field.required {
            "required"
        } else {
            "optional"
        };
        out.line(format!(
            "  {}. {}  {kind}  {required}  field {:x}",
            field.ordinal, field.name, field.id
        ))?;
    }
    Ok(())
}

pub(crate) fn totp_json(code: &secrets::totp::Code) -> Result<String> {
    Ok(serde_json::to_string(&serde_json::json!({
        "code": code.code.as_str(),
        "generated_at_unix": code.generated_at_unix,
        "valid_from_unix": code.valid_from_unix,
        "valid_until_unix": code.valid_until_unix,
        "period": code.period,
        "digits": code.digits,
        "algorithm": code.algorithm.as_str(),
        "issuer": code.issuer,
        "account": code.account,
    }))?)
}

/// One request as a form shows it: public metadata with its text resolved,
/// the fields in order, and what has become of it. Never a value.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestForm {
    pub id: Id,
    pub label: String,
    pub reason: String,
    pub requester: Id,
    pub recipient: Id,
    pub created_at: secrets::IntervalValue,
    pub destination: triblespace::core::collection::CollectionHandle,
    pub workspace: Option<Id>,
    pub fields: Vec<RequestFormField>,
    /// Item versions saved for it; empty while it is open.
    pub fulfilled_by: Vec<Id>,
    pub declined: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RequestFormField {
    /// What a saved value is keyed by.
    pub id: Id,
    pub name: String,
    /// `None` for a role this build does not know: it cannot be filled in.
    pub kind: Option<secrets::request::FieldKind>,
    pub role: Id,
    pub ordinal: u64,
    pub required: bool,
    pub concealed: bool,
}

fn request_form<
    R: triblespace::core::repo::BlobStoreGet,
    P: triblespace::core::query::TriblePattern,
>(
    reader: &R,
    facts: &P,
    row: secrets::request::RequestRow,
) -> Result<RequestForm> {
    use secrets::request;
    let workspace = find!(workspace: Id, pattern!(facts, [
        { row.id @ secrets::schema::request_workspace: ?workspace }
    ]))
    .next();
    let fields = request::fields(facts, row.id)
        .into_iter()
        .map(|field| {
            Ok(RequestFormField {
                id: field.id,
                name: secrets::read_text(reader, field.name)?,
                kind: field.kind(),
                role: field.role,
                ordinal: field.ordinal,
                required: field.required,
                concealed: field.concealed,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(RequestForm {
        id: row.id,
        label: secrets::read_text(reader, row.label)?,
        reason: secrets::read_text(reader, row.reason)?,
        requester: row.requester,
        recipient: row.recipient,
        created_at: row.created_at,
        destination: row.destination,
        workspace,
        fields,
        fulfilled_by: request::fulfilments(facts, row.id),
        declined: request::declined(facts, row.id),
    })
}

impl Secrets {
    /// A Relations person: a 32-hex id as itself, otherwise a label resolved
    /// through Relations in this storage's selection.
    pub fn resolve_person(&self, selector: &str) -> Result<Id> {
        if let Some(id) = Id::from_hex(selector.trim()) {
            return Ok(id);
        }
        crate::orient::Orient::with_storage(self.storage.clone()).resolve_persona(selector)
    }

    /// Publish one request into this selection's Secrets collection. It
    /// carries names, roles and the reason; never a value.
    pub fn request_declare(
        &self,
        label: &str,
        reason: &str,
        requester: Id,
        recipient: Id,
        fields: &[secrets::request::RequestedField<'_>],
    ) -> Result<Id> {
        let workspace = self
            .storage
            .selected_workspace()
            .map(|workspace| workspace.id);
        self.storage.with_authored(|writer, runtime| {
            let collection = self.write_collection(writer, runtime)?;
            let (id, fragment) = secrets::request::declare(
                collection.handle(),
                secrets::request::RequestInput {
                    label,
                    reason,
                    requester,
                    recipient,
                    workspace,
                    fields,
                    created_at: clock::point_now()?,
                },
            )?;
            writer
                .commit(collection.source(), fragment)
                .context("publish secret request")?;
            writer
                .ensure_downstream(collection.source())
                .with_context(|| {
                    format!("Request {id:x} was committed, but ensuring its views failed")
                })?;
            Ok(id)
        })
    }

    fn with_request_view<T>(
        &self,
        operation: impl FnOnce(
            &AcquiringReader<FacultySnapshot>,
            &secrets::SecretsFacts,
            triblespace::core::collection::CollectionHandle,
        ) -> Result<T>,
        empty: impl FnOnce() -> Result<T>,
    ) -> Result<T> {
        self.with_observed(|collection, snapshot, _| match snapshot.facts() {
            Some(facts) => operation(snapshot.store_snapshot(), facts, collection.handle()),
            None => empty(),
        })
    }

    /// Open requests for this recipient whose destination is this selection's
    /// Secrets collection: neither fulfilled nor declined.
    pub fn requests_pending(&self, recipient: Id) -> Result<Vec<RequestForm>> {
        self.with_request_view(
            |reader, facts, collection| {
                secrets::request::pending(facts, collection, recipient)
                    .into_iter()
                    .map(|row| request_form(reader, facts, row))
                    .collect()
            },
            || Ok(Vec::new()),
        )
    }

    /// One request's form and status, read from this selection's collection.
    /// Refuses a request whose destination is another collection.
    pub fn request_form(&self, request: Id) -> Result<RequestForm> {
        self.with_request_view(
            |reader, facts, collection| {
                let rows: Vec<_> = secrets::request::requests(facts, None)
                    .into_iter()
                    .filter(|row| row.id == request)
                    .collect();
                let Some(row) = rows.first().copied() else {
                    anyhow::bail!("request {request:x} is not in this collection's view");
                };
                if rows.iter().any(|row| row.destination != collection) {
                    anyhow::bail!(
                        "request {request:x} names another destination than this collection"
                    );
                }
                request_form(reader, facts, row)
            },
            || anyhow::bail!("request {request:x} is not in this collection's view"),
        )
    }

    /// Save one request as one structured item in the colony vault, with the
    /// fact that it fulfils the request in the same commit. Idempotent: when
    /// it is already fulfilled, nothing is written and the item ids return.
    pub fn request_fulfil(
        &self,
        request: Id,
        expected_fields: &[Id],
        values: &[secrets::request::ProvidedValue<'_>],
        added: &[secrets::request::AddedField<'_>],
        by: Option<Id>,
    ) -> Result<secret_storage::Fulfilment> {
        let workspace = self
            .storage
            .selected_workspace()
            .map(|workspace| workspace.id);
        self.storage.with_authored(|writer, runtime| {
            let holder = self.storage.envelope_key_for(writer.key())?;
            let keyed_signer = keyed_signer_of(writer.key());
            let collection = self.write_collection(writer, runtime)?;
            if keyed_signer.is_some() {
                writer.preflight_write(collection.source(), runtime)?;
            }
            let fulfilment = secret_storage::fulfil_request_in_colony_with(
                writer,
                &holder,
                keyed_signer,
                collection,
                |writer| Self::observe(writer, collection, runtime),
                |writer, fragment| {
                    writer.commit(collection.source(), fragment)?;
                    Ok(())
                },
                request,
                workspace,
                expected_fields,
                values,
                added,
                by,
                clock::point_now()?,
                clock::now()?,
            )?;
            if !fulfilment.reused {
                writer.ensure_downstream(collection.source()).with_context(|| {
                    format!(
                        "Request {request:x} was fulfilled by item {:x}, but ensuring its views failed",
                        fulfilment.items[0]
                    )
                })?;
            }
            Ok(fulfilment)
        })
    }

    /// Save one request as a user-protected structured item (no node wrap),
    /// with the fact that it fulfils the request in the same commit.
    pub fn request_fulfil_protected(
        &self,
        request: Id,
        expected_fields: &[Id],
        values: &[secrets::request::ProvidedValue<'_>],
        added: &[secrets::request::AddedField<'_>],
        by: Option<Id>,
        protection: Protection<'_>,
    ) -> Result<secret_storage::Fulfilment> {
        let workspace = self
            .storage
            .selected_workspace()
            .map(|workspace| workspace.id);
        self.storage.with_authored(|writer, runtime| {
            let collection = self.write_collection(writer, runtime)?;
            secret_storage::fulfil_protected_with(
                Self::request_for_update(writer, collection, runtime)?,
                collection,
                request,
                workspace,
                expected_fields,
                values,
                added,
                by,
                clock::point_now()?,
                protection,
                |sealed| {
                    let item = sealed.secret;
                    writer.commit(collection.source(), sealed.fragment)
                        .context("publish protected secret request fulfilment")?;
                    writer.ensure_downstream(collection.source()).with_context(|| {
                        format!("Protected request {request:x} was fulfilled by item {item:x}, but ensuring its views failed")
                    })
                },
            )
        })
    }

    /// Durably decline one open request. Dismissing a form writes nothing.
    pub fn request_decline(&self, request: Id, by: Option<Id>) -> Result<()> {
        self.storage.with_authored(|writer, runtime| {
            let collection = self.write_collection(writer, runtime)?;
            let fragment = secret_storage::checked_decline(
                &Self::request_for_update(writer, collection, runtime)?,
                collection,
                request,
                by,
            )?;
            writer
                .commit(collection.source(), fragment)
                .context("publish request decline")?;
            writer
                .ensure_downstream(collection.source())
                .with_context(|| {
                    format!("Decline of {request:x} was committed, but ensuring its views failed")
                })
        })
    }
}

fn keyed_signer_of(key: &NodeKey) -> Option<&triblespace::core::signing::Signer> {
    match key {
        NodeKey::Legacy(_) => None,
        NodeKey::Keyed(node) => Some(node.signer()),
    }
}

/// Seal one raw version into the colony vault and deliver it to the vault's
/// hosts via `Authored` (legacy Ed25519 or keyed ML-DSA-44, zero Ed25519
/// signing on switched nodes).
pub(crate) fn add_raw_to_colony_authored(
    storage: &crate::storage::Storage,
    writer: &mut crate::storage::Authored<'_>,
    collection: secret_storage::SecretsCollection,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    name: &str,
    plaintext: &[u8],
) -> Result<Id> {
    let holder = storage.envelope_key_for(writer.key())?;
    let keyed_signer = keyed_signer_of(writer.key());
    Ok(secret_storage::add_secret_to_colony_with(
        writer,
        &holder,
        keyed_signer,
        collection,
        |writer| Secrets::observe(writer, collection, runtime),
        |writer, fragment| {
            writer.commit(collection.source(), fragment)?;
            Ok(())
        },
        name,
        plaintext,
        clock::point_now()?,
        clock::now()?,
    )?
    .secret)
}

/// Seal one structured item into the colony vault and deliver it to the vault's
/// hosts via `Authored` (legacy Ed25519 or keyed ML-DSA-44, zero Ed25519
/// signing on switched nodes).
pub(crate) fn add_item_to_colony_authored(
    storage: &crate::storage::Storage,
    writer: &mut crate::storage::Authored<'_>,
    collection: secret_storage::SecretsCollection,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    public_label: &str,
    input: secrets::item::ItemInput<'_>,
) -> Result<Id> {
    let holder = storage.envelope_key_for(writer.key())?;
    let keyed_signer = keyed_signer_of(writer.key());
    Ok(secret_storage::add_item_to_colony_with(
        writer,
        &holder,
        keyed_signer,
        collection,
        |writer| Secrets::observe(writer, collection, runtime),
        |writer, fragment| {
            writer.commit(collection.source(), fragment)?;
            Ok(())
        },
        public_label,
        input,
        clock::point_now()?,
        clock::now()?,
    )?
    .secret)
}

/// Preserve the ordinary local-wrap possession contract. The selected
/// encrypted facts and delivery proofs stay fixed while exact ciphertext,
/// envelope and definition bytes are acquired; no plaintext crosses the wire.
pub(crate) fn acquiring_snapshot(
    store: &mut crate::storage::FacultyStore,
    collection: secret_storage::SecretsCollection,
    signer: &SigningKey,
    runtime: &std::sync::Arc<tokio::runtime::Runtime>,
    maintain: bool,
) -> Result<secrets::SecretsSnapshot<AcquiringReader<FacultySnapshot>>> {
    let result = if maintain {
        runtime.block_on(collection.maintain(store, signer))
    } else {
        runtime.block_on(collection.ensure(store, signer))
    };
    let snapshot =
        match result {
            Ok(snapshot) => snapshot,
            Err(error)
                if !maintain
                    && matches!(
            error.downcast_ref::<triblespace::core::collection::CollectionRealizationError>(),
            Some(triblespace::core::collection::CollectionRealizationError::HostMismatch { .. })
        ) =>
            {
                store.snapshot()?
            }
            Err(error) => return Err(error),
        };
    secret_storage::snapshot_acquiring(
        AcquiringReader::new(snapshot, std::sync::Arc::clone(runtime)),
        collection,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::core::metadata;

    #[test]
    fn protected_versions_round_trip_with_only_the_active_signing_key() -> Result<()> {
        use crate::storage::{Author, Storage};
        use secrets::item::{FieldInput, FieldValue, ItemInput};
        use std::sync::Arc;
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scratch.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::new(path, Some(key));
        let scope = secrets::DEFAULT_SCOPE_ID;
        let root = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            Ok(storage
                .open_collection_write_as(writer.store(), scope, &node, runtime)?
                .handle())
        })?;
        let storage = storage.with_collections([(scope, root)].into());
        let locked = Secrets::with_storage(storage.clone());
        let protect = || Protection {
            password: b"synthetic passphrase",
            device: None,
        };
        let raw = locked.add_protected("raw", b"mint", protect())?;
        let item = locked.add_item_protected(
            "login",
            ItemInput {
                fields: &[FieldInput {
                    role: secrets::schema::ROLE_PASSWORD,
                    label: None,
                    value: FieldValue::Text("synthetic value"),
                }],
                attachments: &[],
            },
            protect(),
        )?;
        assert_eq!(
            locked.list()?,
            [SecretMetadata {
                id: raw,
                name: "raw".into()
            }]
        );
        let items = locked.list_items()?;
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].id, item);
        let report = locked.find_items(&["login"], &[])?;
        assert_eq!(report.protected, 1);
        assert_eq!(report.matches[0].id, item);
        assert!(locked.unopenable_items()?.is_empty());
        let body = items[0].body;
        assert_eq!(locked.open_item(item)?, [body]);
        assert!(locked
            .get(raw)
            .unwrap_err()
            .to_string()
            .contains("local Erlkonig unlock"));
        assert!(locked.open_item_body(item, body).is_err());
        let unlocked =
            Secrets::with_storage(storage.clone().with_protected_access(Arc::new(|request| {
                request.unlock_password(b"synthetic passphrase")
            })));
        assert_eq!(&*unlocked.get(raw)?, b"mint");
        let facts = unlocked.open_item_body(item, body)?;
        let child = find!(child: secrets::item::PrivateText, pattern!(&facts, [{ secrets::schema::field_text: ?child }]))
            .next().context("missing password field")?;
        let clear = unlocked.open_item_child::<blobencodings::UTF8String>(item, body, child)?;
        assert_eq!(clear.bytes.as_ref(), b"synthetic value");
        storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = storage.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            for id in [raw, item] {
                assert!(secrets::wrap_recipients(observed.facts().unwrap(), id).is_empty());
            }
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|c| Author::Keyed(c.public_key()) == writer.author()));
            Ok(())
        })
    }

    #[test]
    fn switched_maintenance_delivers_only_selected_existing_bindings_as_active_author() -> Result<()>
    {
        use crate::storage::{Author, Storage};
        use triblespace::core::{
            collection::AdmissionPolicy, repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44,
            signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scratch.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        let retired = dir.path().join(signing_key_file::switch::RETIRED_NAME);
        let holder = crate::storage::initialize_signer(&path, Some(&retired))?;
        let peer = SigningKey::from_bytes(&[23; 32]);
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::new(path, Some(key));
        let scope = secrets::DEFAULT_SCOPE_ID;
        // The collection's writer and the carried vault's recipients differ.
        let (root, first, second) = storage.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let source = storage.open_collection_write_as(writer.store(), scope, &node, runtime)?;
            let policy =
                AdmissionPolicy::quorum([holder.verifying_key(), peer.verifying_key()], 1, None)?;
            let vault = secrets::resource::colony_vault(&policy);
            let seal = |name| {
                secrets::resource::seal_version(
                    &holder,
                    name,
                    b"sage",
                    clock::point_now()?,
                    secrets::record::Delivery::Vault(vault.resource),
                )
            };
            let a = seal("first")?;
            let b = seal("second")?;
            let mut fragment = vault.fragment;
            fragment += a.fragment;
            fragment += b.fragment;
            writer.commit(source, fragment)?;
            Ok((source.handle(), a.secret, b.secret))
        })?;
        let selected = storage.with_collections([(scope, root)].into());
        let faculty = Secrets::with_storage(selected.clone());
        let target = [SecretTarget::Secret(first)];
        assert_eq!(faculty.maintain_selected(&target)?, 1);
        assert_eq!(faculty.maintain_selected(&target)?, 0);
        selected.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = selected.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            assert_eq!(observed.open(first, &peer)?, b"sage");
            assert!(observed.open(second, &peer).is_err());
            assert_eq!(observed.open(second, &holder)?, b"sage");
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|c| Author::Keyed(c.public_key()) == writer.author()));
            Ok(())
        })
    }

    #[test]
    fn switched_colony_add_item_request_grant_and_maintain_sign_zero_ed25519() -> Result<()> {
        use crate::storage::{Author, Storage};
        use secrets::item::{FieldInput, FieldValue, ItemInput};
        use secrets::request::{FieldKind, ProvidedValue, RequestedField};
        use triblespace::core::collection::successor::quorum_binding;
        use triblespace::core::collection::{
            descriptor, CollectionRead, CollectionRecord, CollectionRecordSelector,
            CollectionStoreExt, ACTION_READ, ACTION_WRITE,
        };
        use triblespace::core::repo::{
            BlobStorePut, CapabilityProofRead, KeyedCommitRead, SnapshotSource,
        };
        use triblespace::core::signing::{Signer, SigningPublicKey, SCHEME_ML_DSA_44};
        use triblespace::core::signing_key_file;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scratch.pile");
        std::fs::File::create(&path)?;

        // Host A (switched: ML-DSA-44 self.key + retained Ed25519 encryption key).
        let dir_a = dir.path().join("a");
        std::fs::create_dir_all(&dir_a)?;
        let key_a = dir_a.join("self.key");
        let ret_a = dir_a.join(signing_key_file::switch::RETIRED_NAME);
        let _enc_a = crate::storage::initialize_signer(&path, Some(&ret_a))?;
        signing_key_file::init_typed(&key_a, SCHEME_ML_DSA_44)?;

        // Host B (switched: ML-DSA-44 self.key + retained Ed25519 encryption key).
        let dir_b = dir.path().join("b");
        std::fs::create_dir_all(&dir_b)?;
        let key_b = dir_b.join("self.key");
        let ret_b = dir_b.join(signing_key_file::switch::RETIRED_NAME);
        let _enc_b = crate::storage::initialize_signer(&path, Some(&ret_b))?;
        signing_key_file::init_typed(&key_b, SCHEME_ML_DSA_44)?;

        // Delegated READ-only guest G (ML-DSA-44 signer + separate encryption key).
        let guest_signer = Signer::ml_dsa_44_from_seed(&[88; 32]).unwrap();
        let guest_enc = SigningKey::from_bytes(&[89; 32]);
        let guest_h = guest_signer.public_key().get_handle();

        let storage_a_base = Storage::new(path.clone(), Some(key_a));
        let storage_b_base = Storage::new(path.clone(), Some(key_b));
        let pub_b = match storage_b_base.node_key()? {
            NodeKey::Keyed(n) => n.public_key().clone(),
            _ => unreachable!(),
        };

        // Register a 1-of-2 ML-DSA-44 Secrets collection for {Host A, Host B}.
        let root = storage_a_base.with_authored(|writer, _| {
            let pub_a = match writer.key() {
                NodeKey::Keyed(n) => n.public_key().clone(),
                _ => unreachable!(),
            };
            writer
                .store()
                .put::<SigningPublicKey, _>(guest_signer.public_key())?;
            let read = quorum_binding(
                entity! { triblespace::core::capability::capability_action: ACTION_READ },
                [pub_a.clone(), pub_b.clone()],
                1,
            )?;
            let write = quorum_binding(
                entity! { triblespace::core::capability::capability_action: ACTION_WRITE },
                [pub_a, pub_b],
                1,
            )?;
            let desc = descriptor::named_with_policies::<blobencodings::SimpleArchive>(
                "secrets",
                read + write,
            );
            let source = writer
                .store()
                .register_collection::<blobencodings::SimpleArchive>(desc)?;
            Ok(source.handle())
        })?;

        let scope = secrets::DEFAULT_SCOPE_ID;
        let storage_a = storage_a_base.with_collections([(scope, root)].into());
        let storage_b = storage_b_base.with_collections([(scope, root)].into());
        let sec_a = Secrets::with_storage(storage_a.clone());
        let sec_b = Secrets::with_storage(storage_b.clone());

        // Host B binds its encryption key explicitly (idempotent on second call).
        assert!(sec_b.bind_encryption_key()?.is_some());
        assert!(sec_b.bind_encryption_key()?.is_none());

        // Host A adds a raw secret, a login item, and fulfils a declared request.
        let raw_id = sec_a.add("pq-raw", b"colony-secret-value")?;
        let kept_id = sec_a.add("pq-kept", b"colony-only-value")?;
        let item_id = sec_a.add_item(
            "pq-login",
            ItemInput {
                fields: &[
                    FieldInput {
                        role: secrets::schema::ROLE_USERNAME,
                        label: None,
                        value: FieldValue::Text("user@colony"),
                    },
                    FieldInput {
                        role: secrets::schema::ROLE_PASSWORD,
                        label: None,
                        value: FieldValue::Text("pass-pq-123"),
                    },
                ],
                attachments: &[],
            },
        )?;
        let req_person = fucid().forget();
        let req_id = sec_a.request_declare(
            "pq-req",
            "verify keyed fulfilment",
            req_person,
            req_person,
            &[RequestedField {
                name: "Token",
                kind: FieldKind::CustomSecret,
                required: true,
            }],
        )?;
        let form = sec_a.request_form(req_id)?;
        let field_id = form.fields[0].id;
        let ful = sec_a.request_fulfil(
            req_id,
            &[field_id],
            &[ProvidedValue {
                field: field_id,
                value: "req-secret-tok",
            }],
            &[],
            Some(req_person),
        )?;
        assert!(!ful.reused);
        assert_eq!(ful.delivered, 1, "delivered to Host B");

        // Host B opens everything without any manual grant.
        assert_eq!(&*sec_b.get(raw_id)?, b"colony-secret-value");
        assert_eq!(&*sec_b.get(kept_id)?, b"colony-only-value");
        assert_eq!(sec_b.open_item(item_id)?.len(), 1);
        assert_eq!(sec_b.open_item(ful.items[0])?.len(), 1);

        // Legacy Ed25519 grant API refuses on a keyed node.
        assert!(sec_a
            .grant(
                SecretTarget::Secret(raw_id),
                guest_enc.verifying_key(),
                DeliveryLimits::default(),
                false,
            )
            .is_err());

        // Offline-signed binding for READ-only guest committed by Host A, then keyed grant + maintain.
        let (_, guest_bind) = faculties_secrets::key_binding::sign_binding(
            &guest_signer,
            guest_enc.verifying_key(),
            &[],
        )?;
        storage_a.with_authored(|writer, _| {
            let source =
                triblespace::core::collection::Collection::open(&writer.store().snapshot()?, root)?;
            writer.commit(source, guest_bind)?;
            writer.ensure_downstream(source)?;
            Ok(())
        })?;
        let proofs = sec_a.grant_raw(
            SecretTarget::Secret(raw_id),
            guest_h.raw,
            DeliveryLimits::default(),
            false,
        )?;
        assert_eq!(proofs.len(), 1);
        assert_eq!(sec_a.maintain_selected(&[SecretTarget::Secret(raw_id)])?, 1);

        // Verify guest opens ONLY `raw_id`, zero legacy commits, zero legacy proofs!
        storage_a.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = storage_a.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            assert_eq!(observed.open(raw_id, &guest_enc)?, b"colony-secret-value");
            assert!(observed.open(kept_id, &guest_enc).is_err());

            let snap = writer.store().snapshot()?;
            assert_eq!(snap.proofs()?.count(), 0, "zero legacy Ed25519 proofs");
            let sel = [CollectionRecordSelector::Collection(root)]
                .into_iter()
                .collect();
            assert!(
                !snap
                    .select_records(&sel)?
                    .into_iter()
                    .any(|r| matches!(r, CollectionRecord::Commit(_))),
                "zero legacy Ed25519 commits"
            );
            let commits = snap.keyed_commits(root)?;
            assert!(!commits.is_empty());
            let author_a = writer.author();
            let author_b = storage_b.node_key()?.author();
            for c in commits {
                c.verify(&snap)?;
                let a = Author::Keyed(c.public_key());
                assert!(a == author_a || a == author_b);
            }
            Ok(())
        })
    }

    // Rehearse a mint with an explicit delivery binding beside keyed READ and
    // WRITE. Only the new seal uses it. The carried version keeps its own vault.
    // No production path infers this binding from the collection's signing keys.
    #[test]
    fn switched_delivery_keeps_each_versions_audience_after_a_vault_change() -> Result<()> {
        use crate::storage::{Author, Storage};
        use secrets::record::Delivery;
        use secrets::resource::{colony_vault, find_colony_vault, seal_version};
        use triblespace::core::{
            blob::encodings::simplearchive::SimpleArchive,
            capability::{capability_action, policy::resource_policies},
            collection::{
                descriptor, successor::quorum_binding, CollectionStoreExt, ACTION_READ,
                ACTION_WRITE,
            },
            repo::BlobStoreGet,
        };
        use triblespace::core::{
            collection::AdmissionPolicy, repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44,
            signing_key_file,
        };

        fn audience_for_seal(facts: &TribleSet, holder: VerifyingKey) -> Result<AdmissionPolicy> {
            let root = descriptor::entity(facts)?;
            let mut candidates =
                resource_policies(facts, root, Some(secrets::key_delivery_capability()));
            let (_, policy) = candidates.next().context("missing delivery policy")?;
            anyhow::ensure!(
                candidates.all(|(_, other)| other == policy),
                "conflicting delivery policies"
            );
            // A root contributes only its own vote. This fixture has no grants.
            anyhow::ensure!(
                policy.invoke_threshold() == Some(1),
                "need a direct delivery quorum"
            );
            anyhow::ensure!(policy.has_root(holder), "sealer outside the delivery roots");
            Ok(policy)
        }

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("scratch.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        let retired = dir.path().join(signing_key_file::switch::RETIRED_NAME);
        let holder = crate::storage::initialize_signer(&path, Some(&retired))?;
        let former = SigningKey::from_bytes(&[24; 32]);
        let current = SigningKey::from_bytes(&[25; 32]);
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let storage = Storage::new(path, Some(key));
        let scope = secrets::DEFAULT_SCOPE_ID;
        let audience = |peer: &SigningKey| {
            AdmissionPolicy::quorum([holder.verifying_key(), peer.verifying_key()], 1, None)
        };
        let old = audience(&former)?;
        let new = audience(&current)?;
        let (root, first) = storage.with_authored(|writer, _| {
            let crate::storage::NodeId::Keyed { public, .. } = writer.key().id() else {
                unreachable!()
            };
            let bind = |policy: &AdmissionPolicy| {
                let mut binding = policy.binding(secrets::key_delivery_capability());
                binding.put::<SimpleArchive, _>(secrets::key_delivery_definition().facts().clone());
                binding
            };
            let mint = |extra: Fragment| -> Result<Fragment> {
                let read = quorum_binding(
                    entity! { capability_action: ACTION_READ },
                    [public.clone()],
                    1,
                )?;
                let write = quorum_binding(
                    entity! { capability_action: ACTION_WRITE },
                    [public.clone()],
                    1,
                )?;
                Ok(descriptor::named_with_policies::<SimpleArchive>(
                    crate::collection_names::require_name(scope),
                    read + write + extra,
                ))
            };
            let sealer = holder.verifying_key();
            let denied = |extra, who| -> Result<String> {
                Ok(audience_for_seal(mint(extra)?.facts(), who)
                    .unwrap_err()
                    .to_string())
            };
            assert_eq!(
                denied(Fragment::empty(), sealer)?,
                "missing delivery policy"
            );
            assert_eq!(
                denied(bind(&old) + bind(&new), sealer)?,
                "conflicting delivery policies"
            );
            assert_eq!(
                denied(bind(&new), former.verifying_key())?,
                "sealer outside the delivery roots"
            );
            let joint = AdmissionPolicy::quorum([sealer, current.verifying_key()], 2, None)?;
            assert_eq!(
                denied(bind(&joint), sealer)?,
                "need a direct delivery quorum"
            );
            let descriptor = mint(bind(&new))?;
            let source = writer
                .store()
                .register_collection::<SimpleArchive>(descriptor)
                .map_err(|error| anyhow::anyhow!("register scratch successor: {error:?}"))?;
            let vault = colony_vault(&old);
            let sealed = seal_version(
                &holder,
                "before",
                b"basil",
                clock::point_now()?,
                Delivery::OwnAndVault(vault.resource),
            )?;
            writer.commit(source, vault.fragment + sealed.fragment)?;
            Ok((source.handle(), sealed.secret))
        })?;
        let selected = storage.with_collections([(scope, root)].into());
        let faculty = Secrets::with_storage(selected.clone());
        assert_eq!(faculty.maintain()?, 1);
        // Historical non-root Ed25519 grant over the old vault (pre-cutover
        // proof carried into the pile). A newly minted collection does not
        // scope this grant, and `faculty.grant` refuses minting new Ed25519
        // proofs on a switched node (DESIGN.md §4.2).
        let guest = SigningKey::from_bytes(&[26; 32]);
        let old_resource = colony_vault(&old).resource;
        assert!(faculty
            .grant(
                SecretTarget::Resource(old_resource),
                guest.verifying_key(),
                DeliveryLimits::default(),
                false,
            )
            .is_err());
        selected.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = selected.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            secrets::resource::grant(
                writer.store(),
                &holder,
                &observed,
                SecretTarget::Resource(old_resource),
                guest.verifying_key(),
                DeliveryLimits::default(),
                false,
            )?;
            Ok(())
        })?;
        let (second, reused) = selected.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = selected.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            let facts = observed.facts().unwrap();
            let reader = observed.store_snapshot();
            assert!(find_colony_vault(reader, facts, &old).is_some());
            assert!(find_colony_vault(reader, facts, &new).is_none());
            let descriptor: TribleSet = reader
                .get(root)
                .map_err(|error| anyhow::anyhow!("read successor: {error:?}"))?;
            let policy = audience_for_seal(&descriptor, holder.verifying_key())?;
            assert_eq!(policy, new);
            let vault = colony_vault(&policy);
            let sealed = seal_version(
                &holder,
                "after",
                b"thyme",
                clock::point_now()?,
                Delivery::OwnAndVault(vault.resource),
            )?;
            // Contrast the successor policy with an independently reconstructed
            // copy of the old one in the same commit, with the same signer.
            let repeated = colony_vault(&audience(&former)?);
            assert_eq!(repeated.resource, old_resource);
            let reuse = seal_version(
                &holder,
                "same roots",
                b"lemon",
                clock::point_now()?,
                Delivery::OwnAndVault(repeated.resource),
            )?;
            writer.commit(
                collection.source(),
                vault.fragment + sealed.fragment + reuse.fragment,
            )?;
            Ok((sealed.secret, reuse.secret))
        })?;
        // Visit all bindings, including the direct grant on each version.
        // Guest on first, current on second, former and guest on reuse.
        assert_eq!(faculty.maintain()?, 4);
        assert_eq!(faculty.maintain()?, 0);
        selected.with_authored(|writer, runtime| {
            let node = writer.key().id();
            let collection = selected.open_secrets_read_as(writer.store(), &node, runtime)?;
            let observed = writer.observe_secrets(collection, runtime)?;
            let facts = observed.facts().unwrap();
            for (id, allowed, excluded, value) in [
                (reused, &former, &current, b"lemon"),
                (first, &former, &current, b"basil"),
                (second, &current, &former, b"thyme"),
            ] {
                assert_eq!(observed.open(id, allowed)?, value);
                assert!(observed.open(id, excluded).is_err());
                let mut expected = std::collections::BTreeSet::from([
                    holder.verifying_key().to_bytes(),
                    allowed.verifying_key().to_bytes(),
                ]);
                if id == second {
                    assert!(observed.open(id, &guest).is_err());
                } else {
                    assert_eq!(observed.open(id, &guest)?, value);
                    expected.insert(guest.verifying_key().to_bytes());
                }
                assert_eq!(secrets::wrap_recipients(facts, id), expected);
            }
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 4);
            assert!(commits
                .iter()
                .all(|c| Author::Keyed(c.public_key()) == writer.author()));
            Ok(())
        })
    }

    #[test]
    fn protected_facade_releases_lease_and_never_retains_unlock_or_delivers_node_wrap() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("protected.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let storage = crate::storage::Storage::shared_local(path, None);
        let plain = Secrets::with_storage(storage.clone());
        let id = plain
            .add_protected(
                "synthetic protected",
                b"synthetic private",
                Protection {
                    password: b"synthetic passphrase",
                    device: None,
                },
            )
            .unwrap();
        assert!(plain
            .get(id)
            .unwrap_err()
            .to_string()
            .contains("local Erlkonig unlock"));
        assert_eq!(plain.maintain().unwrap(), 0);
        let recipient = SigningKey::from_bytes(&[9; 32]).verifying_key();
        assert!(plain
            .grant(
                SecretTarget::Secret(id),
                recipient,
                DeliveryLimits::default(),
                false
            )
            .is_err());
        let calls = Arc::new(AtomicUsize::new(0));
        let counted = calls.clone();
        let reentrant_metadata = plain.clone();
        let prompted = Secrets::with_storage(storage.clone().with_protected_access(Arc::new(
            move |request| {
                // Would deadlock if the request still owned the shared store lease.
                assert_eq!(reentrant_metadata.list().unwrap().len(), 1);
                assert_eq!(request.secret(), id);
                assert_eq!(request.purpose(), &Purpose::Get);
                counted.fetch_add(1, Ordering::SeqCst);
                request.unlock_password(b"synthetic passphrase")
            },
        )));
        assert_eq!(prompted.list().unwrap().len(), 1);
        assert_eq!(calls.load(Ordering::SeqCst), 0);
        assert_eq!(&*prompted.get(id).unwrap(), b"synthetic private");
        assert_eq!(&*prompted.get(id).unwrap(), b"synthetic private");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let ordinary = plain.add("synthetic ordinary", b"ordinary").unwrap();
        assert_eq!(&*prompted.get(ordinary).unwrap(), b"ordinary");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        let denied = Secrets::with_storage(
            storage
                .clone()
                .with_protected_access(Arc::new(|_| anyhow::bail!("local request cancelled"))),
        );
        assert!(denied
            .get(id)
            .unwrap_err()
            .to_string()
            .contains("cancelled"));
        assert!(plain.get(id).is_err());
        storage.close().unwrap();
    }

    #[test]
    fn protected_facade_structured_metadata_does_not_unlock_but_inspection_and_export_do() {
        use secrets::item::{FieldInput, FieldValue, ItemInput, PrivateText};
        use secrets::schema::{field_text, ROLE_PASSWORD};
        use std::sync::{Arc, Mutex};
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("protected-item.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let purposes = Arc::new(Mutex::new(Vec::new()));
        let recorded = purposes.clone();
        let storage = crate::storage::Storage::shared_local(path, None).with_protected_access(
            Arc::new(move |request| {
                recorded.lock().unwrap().push(request.purpose().clone());
                request.unlock_password(b"synthetic passphrase")
            }),
        );
        let operations = Secrets::with_storage(storage.clone());
        let id = operations
            .add_item_protected(
                "synthetic protected login",
                ItemInput {
                    fields: &[FieldInput {
                        role: ROLE_PASSWORD,
                        label: None,
                        value: FieldValue::Text("synthetic item value"),
                    }],
                    attachments: &[],
                },
                Protection {
                    password: b"synthetic passphrase",
                    device: None,
                },
            )
            .unwrap();
        assert_eq!(operations.list_items().unwrap().len(), 1);
        let body = operations.open_item(id).unwrap()[0];
        assert!(purposes.lock().unwrap().is_empty());
        let facts = operations.open_item_body(id, body).unwrap();
        let child = find!(child: PrivateText, pattern!(&facts, [{ field_text: ?child }]))
            .next()
            .unwrap();
        let bytes = operations
            .open_item_child::<blobencodings::UTF8String>(id, body, child)
            .unwrap();
        assert_eq!(bytes.bytes.as_ref(), b"synthetic item value");
        assert_eq!(
            *purposes.lock().unwrap(),
            vec![Purpose::OpenFacts, Purpose::ExportText { child: child.raw }]
        );
        storage.close().unwrap();
    }

    #[test]
    fn configured_native_import_replays_and_delivery_never_defaults_to_all() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("synthetic-import.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Secrets::new(path, None);
        let bytes = super::super::onepassword::tests::fixture();
        let limits = super::super::onepassword::ImportLimits::default();
        let imported = operations.import_1password(&bytes, limits).unwrap();
        assert!(!imported.reused);
        // Archive, receipt and items are born in the colony vault.
        assert!(operations.adopt_colony(false).unwrap().adopted.is_empty());
        assert_eq!(operations.list_items().unwrap().len(), 2);
        assert_eq!(operations.list().unwrap().len(), 2);
        let retry = operations.import_1password(&bytes, limits).unwrap();
        assert!(retry.reused);
        assert_eq!(retry.item_bodies, imported.item_bodies);
        assert_eq!(retry.delivery_resources, imported.delivery_resources);
        assert!(operations
            .grant_selected(&[], &[], DeliveryLimits::default())
            .is_err());
        let targets = imported
            .delivery_resources
            .iter()
            .copied()
            .map(SecretTarget::Resource)
            .collect::<Vec<_>>();
        assert_eq!(
            operations
                .grant_selected(&targets, &[], DeliveryLimits::default())
                .unwrap(),
            DeliveryReport::default()
        );
    }

    #[test]
    fn protected_import_facade_releases_lease_and_retry_keeps_pile_byte_exact() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("synthetic-protected-import.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let storage = crate::storage::Storage::shared_local(path.clone(), None);
        let operations = Secrets::with_storage(storage.clone());
        let bytes = super::super::onepassword::tests::fixture();
        let limits = super::super::onepassword::ImportLimits::default();
        let calls = std::cell::Cell::new(0);
        let seal = |_: &[u8]| {
            // Re-entering the shared owner would deadlock if preparation held
            // its store lease while performing platform/password operations.
            operations.list()?;
            calls.set(calls.get() + 1);
            Ok(vec![1, 2, 3])
        };
        let started = std::time::Instant::now();
        let first = operations
            .import_1password_protected(
                &bytes,
                limits,
                Protection {
                    password: b"synthetic-password",
                    device: Some(protected::DeviceProtection {
                        key_id: b"synthetic-device",
                        seal: &seal,
                    }),
                },
                None,
            )
            .unwrap();
        let new_elapsed = started.elapsed();
        assert_eq!(calls.get(), 4);
        assert!(!first.reused);
        let before = std::fs::read(&path).unwrap();
        let started = std::time::Instant::now();
        let retry = operations
            .import_1password_protected(
                &bytes,
                limits,
                Protection {
                    password: b"synthetic-password",
                    device: None,
                },
                Some(first.receipt),
            )
            .unwrap();
        eprintln!(
            "synthetic debug protected import: items={}, new={:?}, explicit_retry={:?}",
            first.counts.items,
            new_elapsed,
            started.elapsed()
        );
        assert!(retry.reused);
        assert_eq!(retry.receipt, first.receipt);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        let error = operations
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
        let rejection = error
            .downcast_ref::<super::super::onepassword::ProtectedImportRejection>()
            .unwrap();
        assert_eq!(
            rejection.stage,
            super::super::onepassword::ProtectedImportStage::ReceiptVerification
        );
        assert_eq!(
            rejection.code,
            super::super::onepassword::ProtectedImportCode::ReceiptRejected
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
        storage.close().unwrap();
    }

    #[test]
    fn protected_import_rejections_classify_parse_without_opening_destination() {
        use super::super::onepassword::{
            ImportLimits, ProtectedImportCode as Code, ProtectedImportRejection,
            ProtectedImportStage,
        };
        let bytes = super::super::onepassword::tests::fixture();
        let defaults = ImportLimits::default();
        // These deliberately nonexistent paths must never be opened: parse
        // rejection precedes all destination/signing-key work.
        let operations = Secrets::new(
            PathBuf::from("SYNTHETIC-PRIVATE-unused-destination"),
            Some(PathBuf::from("SYNTHETIC-PRIVATE-unused-key")),
        );
        let cases = [
            (
                bytes.as_slice(),
                ImportLimits {
                    archive_bytes: 0,
                    ..defaults
                },
                Code::ArchiveByteLimit,
            ),
            (
                bytes.as_slice(),
                ImportLimits {
                    entries: 0,
                    ..defaults
                },
                Code::ArchiveEntryLimit,
            ),
            (
                bytes.as_slice(),
                ImportLimits {
                    member_bytes: 0,
                    ..defaults
                },
                Code::MemberByteLimit,
            ),
            (
                bytes.as_slice(),
                ImportLimits {
                    expanded_bytes: 0,
                    ..defaults
                },
                Code::ExpandedByteLimit,
            ),
            (
                bytes.as_slice(),
                ImportLimits {
                    items: 0,
                    ..defaults
                },
                Code::ItemCountLimit,
            ),
            (
                bytes.as_slice(),
                ImportLimits {
                    projected_bytes: 0,
                    ..defaults
                },
                Code::ProjectedByteLimit,
            ),
            (
                b"SYNTHETIC-PRIVATE-malformed".as_slice(),
                defaults,
                Code::ZipDirectory,
            ),
        ];
        for (input, limits, code) in cases {
            let error = operations
                .import_1password_protected(
                    input,
                    limits,
                    Protection {
                        password: b"SYNTHETIC-PRIVATE-password",
                        device: None,
                    },
                    None,
                )
                .unwrap_err();
            let rejection = error.downcast_ref::<ProtectedImportRejection>().unwrap();
            assert_eq!(rejection.stage, ProtectedImportStage::Parse);
            assert_eq!(rejection.code, code);
            assert_eq!(rejection.os_error_code, None);
            assert!(!format!("{error:#}").contains("SYNTHETIC-PRIVATE"));
        }
    }

    #[test]
    fn configured_items_keep_raw_consumers_separate_and_open_typed_selected_values() {
        use secrets::item::{FieldInput, FieldValue, ItemInput, PrivateText};
        use secrets::schema::{field_role, field_text, item_field, KIND_ITEM, ROLE_PASSWORD};
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("items.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Secrets::new(path.clone(), None);
        let id = operations
            .add_item(
                "explicit public label",
                ItemInput {
                    fields: &[FieldInput {
                        role: ROLE_PASSWORD,
                        label: None,
                        value: FieldValue::Text("synthetic configured private value"),
                    }],
                    attachments: &[],
                },
            )
            .unwrap();
        let listed = operations.list_items().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, id);
        assert_eq!(listed[0].name.as_deref(), Some("explicit public label"));
        assert!(operations.list().unwrap().is_empty());
        assert!(
            operations.get(id).is_err(),
            "raw consumers do not reinterpret structured bodies"
        );
        let alternatives = operations.open_item(id).unwrap();
        assert_eq!(alternatives.len(), 1);
        assert_eq!(listed[0].body, alternatives[0]);
        let facts = operations.open_item_body(id, alternatives[0]).unwrap();
        let selected = find!(value: PrivateText, pattern!(&facts, [
            { metadata::tag: KIND_ITEM, item_field: _?field },
            { _?field @ field_role: ROLE_PASSWORD, field_text: ?value },
        ]))
        .next()
        .unwrap();
        assert_eq!(
            operations
                .open_item_child(id, alternatives[0], selected)
                .unwrap()
                .bytes
                .as_ref(),
            b"synthetic configured private value"
        );
        assert_eq!(
            operations
                .maintain_selected(&[SecretTarget::Secret(id)])
                .unwrap(),
            0
        );
        // A second native metadata row has a valid typed label handle but no
        // resident label bytes. Listing must disclose that row without losing
        // the usable unrelated item, or pretending a label was supplied.
        let missing_id = genid().id;
        let missing_name: Blob<blobencodings::UTF8String> =
            "missing public label fixture".to_owned().to_blob();
        let mut pile = crate::storage::open_pile_strict(&path).unwrap();
        let collection = open_secrets_collection_read(&mut pile, signer.verifying_key()).unwrap();
        let instant = hifitime::Epoch::from_unix_seconds(0.0);
        let created: secrets::IntervalValue = (instant, instant).try_to_inline().unwrap();
        pile.commit(
            collection.source(),
            &signer,
            entity! { ExclusiveId::force_ref(&missing_id) @
                metadata::tag: secrets::schema::KIND_ITEM_VERSION,
                metadata::name: missing_name.get_handle(), metadata::created_at: created,
                secrets::schema::structured_body: alternatives[0],
            },
        )
        .unwrap();
        pile.close().unwrap();
        let listed = operations.list_items().unwrap();
        assert!(listed
            .iter()
            .any(|row| row.id == id && row.name.as_deref() == Some("explicit public label")));
        assert!(listed
            .iter()
            .any(|row| row.id == missing_id && row.name.is_none()));
    }

    #[test]
    fn find_matches_labels_usernames_and_urls_but_never_other_roles_or_values() {
        use secrets::item::{FieldInput, FieldValue, ItemInput};
        use secrets::schema::{ROLE_CUSTOM, ROLE_NOTES, ROLE_PASSWORD, ROLE_URL, ROLE_USERNAME};
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("find.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let unlocks = Arc::new(AtomicUsize::new(0));
        let counted = unlocks.clone();
        let storage = crate::storage::Storage::shared_local(path, None).with_protected_access(
            Arc::new(move |request| {
                counted.fetch_add(1, Ordering::SeqCst);
                request.unlock_password(b"synthetic passphrase")
            }),
        );
        let operations = Secrets::with_storage(storage.clone());
        fn text(role: Id, value: &str) -> FieldInput<'_> {
            FieldInput {
                role,
                label: None,
                value: FieldValue::Text(value),
            }
        }
        let mail = operations
            .add_item(
                "Synthetic Mail Login",
                ItemInput {
                    fields: &[
                        text(ROLE_USERNAME, "SYNTHETIC-USER@Example-Find.test"),
                        text(ROLE_URL, "https://SYNTHETIC-mail.other.test"),
                        text(ROLE_PASSWORD, "SYNTHETIC-PASSWORD-zebra"),
                    ],
                    attachments: &[],
                },
            )
            .unwrap();
        let bank = operations
            .add_item(
                "Synthetic Bank",
                ItemInput {
                    fields: &[
                        text(ROLE_URL, "https://SYNTHETIC-bank.example-find.test/login"),
                        FieldInput {
                            role: ROLE_USERNAME,
                            label: None,
                            value: FieldValue::Integer(7),
                        },
                    ],
                    attachments: &[],
                },
            )
            .unwrap();
        // Every term sits only in roles find must never decrypt.
        let hidden = operations
            .add_item(
                "Synthetic Hidden",
                ItemInput {
                    fields: &[
                        text(ROLE_PASSWORD, "example-find zebra"),
                        text(ROLE_NOTES, "example-find zebra"),
                        FieldInput {
                            role: ROLE_CUSTOM,
                            label: Some("example-find"),
                            value: FieldValue::Text("example-find zebra"),
                        },
                        text(genid().id, "example-find zebra"),
                    ],
                    attachments: &[secrets::item::AttachmentInput {
                        filename: "example-find",
                        bytes: b"example-find zebra",
                    }],
                },
            )
            .unwrap();
        let protected = operations
            .add_item_protected(
                "Synthetic Protected",
                ItemInput {
                    fields: &[text(ROLE_USERNAME, "SYNTHETIC-USER@example-find.test")],
                    attachments: &[],
                },
                Protection {
                    password: b"synthetic passphrase",
                    device: None,
                },
            )
            .unwrap();
        let found = |terms: &[&str], roles: &[FindRole]| {
            let report = operations.find_items(terms, roles).unwrap();
            assert_eq!(report.searched, 4);
            report
        };
        let ids = |report: &FindReport| {
            let mut ids = report.matches.iter().map(|m| m.id).collect::<Vec<_>>();
            ids.sort();
            ids
        };
        let sorted = |mut ids: Vec<Id>| {
            ids.sort();
            ids
        };

        // Username (case-insensitive) and URL; the hidden item never matches,
        // and the protected one is counted, never unlocked.
        let report = found(&["EXAMPLE-find"], &[]);
        assert_eq!(ids(&report), sorted(vec![mail, bank]));
        assert_eq!(report.protected, 1);
        assert_eq!(report.unopenable, 0);
        assert_eq!(report.unreadable_values, 0);
        let roles_of = |report: &FindReport, id: Id| {
            report
                .matches
                .iter()
                .find(|m| m.id == id)
                .unwrap()
                .roles
                .clone()
        };
        assert_eq!(roles_of(&report, mail), vec![FindRole::Username]);
        assert_eq!(roles_of(&report, bank), vec![FindRole::Url]);
        let mail_row = report.matches.iter().find(|m| m.id == mail).unwrap();
        assert_eq!(mail_row.name.as_deref(), Some("Synthetic Mail Login"));
        assert_eq!(mail_row.body, operations.open_item(mail).unwrap()[0]);

        // A password containing the term is never searched.
        assert!(found(&["zebra"], &[]).matches.is_empty());

        // Title only: nothing is opened, so nothing is counted as skipped,
        // and a protected version is found by its public label.
        let report = found(&["synthetic"], &[FindRole::Title]);
        assert_eq!(ids(&report), sorted(vec![mail, bank, hidden, protected]));
        assert!(report.matches.iter().all(|m| m.roles == [FindRole::Title]));
        assert_eq!((report.protected, report.unopenable), (0, 0));
        assert_eq!(ids(&found(&["MAIL login"], &[FindRole::Title])), vec![mail]);

        // Role restriction.
        assert_eq!(ids(&found(&["example-find"], &[FindRole::Url])), vec![bank]);
        assert_eq!(
            ids(&found(&["example-find"], &[FindRole::Username])),
            vec![mail]
        );

        // Every term must occur, each in some selected role.
        let report = found(&["bank", "example-find"], &[]);
        assert_eq!(ids(&report), vec![bank]);
        assert_eq!(
            roles_of(&report, bank),
            vec![FindRole::Title, FindRole::Url]
        );
        assert!(found(&["bank", "example-find"], &[FindRole::Url])
            .matches
            .iter()
            .all(|m| m.id == bank));
        assert!(found(&["bank", "example-find"], &[FindRole::Title])
            .matches
            .is_empty());
        assert!(operations.find_items(&[], &[]).is_err());
        assert!(operations.find_items(&[""], &[]).is_err());
        assert_eq!(unlocks.load(Ordering::SeqCst), 0);

        // The rendering carries ids, labels and role names, never a value.
        let mut text = String::new();
        write_find(
            &found(&["example-find"], &[]),
            &mut crate::out::Out::new(&mut |part| {
                let crate::out::Part::Text { text: part } = part else {
                    panic!("search renders text only");
                };
                text.push_str(&part);
                Ok(())
            }),
        )
        .unwrap();
        assert!(text.contains(&format!("{mail:x} body blake3:")));
        assert!(text.contains("matched username public-name Synthetic Mail Login"));
        assert!(text.contains("matched url public-name Synthetic Bank"));
        assert!(text.contains("2 match(es) in 4 version(s); 1 protected and 0 not openable"));
        for value in [
            "SYNTHETIC-USER",
            "SYNTHETIC-mail",
            "SYNTHETIC-bank",
            "PASSWORD",
            "zebra",
            "https://",
        ] {
            assert!(!text.contains(value), "{value} leaked into {text}");
        }
        storage.close().unwrap();
    }

    #[test]
    fn find_reports_its_synthetic_cost_per_opened_version() {
        use secrets::item::{FieldInput, FieldValue, ItemInput};
        use secrets::schema::{ROLE_PASSWORD, ROLE_URL, ROLE_USERNAME};
        const VERSIONS: usize = 32;
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("find-cost.pile");
        std::fs::File::create(&path).unwrap();
        crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Secrets::new(path, None);
        for index in 0..VERSIONS {
            let username = format!("synthetic-user-{index}@cost.example");
            let url = format!("https://synthetic-{index}.cost.example");
            operations
                .add_item(
                    &format!("synthetic cost {index}"),
                    ItemInput {
                        fields: &[
                            FieldInput {
                                role: ROLE_USERNAME,
                                label: None,
                                value: FieldValue::Text(&username),
                            },
                            FieldInput {
                                role: ROLE_URL,
                                label: None,
                                value: FieldValue::Text(&url),
                            },
                            FieldInput {
                                role: ROLE_PASSWORD,
                                label: None,
                                value: FieldValue::Text("synthetic"),
                            },
                        ],
                        attachments: &[],
                    },
                )
                .unwrap();
        }
        let started = std::time::Instant::now();
        let titles = operations
            .find_items(&["synthetic"], &[FindRole::Title])
            .unwrap();
        let titles_elapsed = started.elapsed();
        let started = std::time::Instant::now();
        let private = operations
            .find_items(&["user-7@"], &[FindRole::Username, FindRole::Url])
            .unwrap();
        let private_elapsed = started.elapsed();
        assert_eq!(titles.matches.len(), VERSIONS);
        assert_eq!(private.matches.len(), 1);
        assert_eq!(private.searched, VERSIONS);
        // Framing: one whole find call over VERSIONS local ordinary versions,
        // this test profile, local temporary pile; the private search opens
        // each archive plus its USERNAME and URL children, the title search
        // opens nothing. Both include the store open and collection ensure.
        eprintln!(
            "synthetic find cost: {VERSIONS} versions; titles only {titles_elapsed:?} total; \
             username+url {private_elapsed:?} total, {:?} per version",
            private_elapsed / VERSIONS as u32
        );
    }

    #[test]
    fn find_counts_a_version_this_key_cannot_open() {
        use secrets::item::{FieldInput, FieldValue, ItemInput};
        use secrets::schema::ROLE_USERNAME;
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("find-unopenable.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Secrets::new(path.clone(), None);
        let id = operations
            .add_item(
                "synthetic openable",
                ItemInput {
                    fields: &[FieldInput {
                        role: ROLE_USERNAME,
                        label: None,
                        value: FieldValue::Text("synthetic-user"),
                    }],
                    attachments: &[],
                },
            )
            .unwrap();
        let body = operations.open_item(id).unwrap()[0];
        // A second version advertising that body under another id has no
        // envelope for this key: its label is searched, its fields are not.
        let other = genid().id;
        let mut pile = crate::storage::open_pile_strict(&path).unwrap();
        let collection = open_secrets_collection_read(&mut pile, signer.verifying_key()).unwrap();
        let instant = hifitime::Epoch::from_unix_seconds(0.0);
        let created: secrets::IntervalValue = (instant, instant).try_to_inline().unwrap();
        let mut fragment = Fragment::empty();
        let label = fragment.put::<blobencodings::UTF8String, _>("synthetic unopenable".to_owned());
        fragment += entity! { ExclusiveId::force_ref(&other) @
            metadata::tag: secrets::schema::KIND_ITEM_VERSION,
            metadata::name: label, metadata::created_at: created,
            secrets::schema::structured_body: body,
        };
        pile.commit(collection.source(), &signer, fragment).unwrap();
        pile.close().unwrap();
        let report = operations.find_items(&["synthetic"], &[]).unwrap();
        assert_eq!(report.searched, 2);
        assert_eq!(report.unopenable, 1);
        let mut found = report
            .matches
            .iter()
            .map(|m| (m.id, m.roles.clone()))
            .collect::<Vec<_>>();
        found.sort();
        let mut expected = vec![
            (id, vec![FindRole::Title, FindRole::Username]),
            (other, vec![FindRole::Title]),
        ];
        expected.sort();
        assert_eq!(found, expected);
    }

    #[test]
    fn find_counts_a_general_record_apart_from_unopenable_versions() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("find-record.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Secrets::new(path.clone(), None);
        // A record without the item tag, delivered to this key: the shape of
        // a Care observation. It opens, it is just not a password item.
        let instant = hifitime::Epoch::from_unix_seconds(0.0);
        let created: secrets::IntervalValue = (instant, instant).try_to_inline().unwrap();
        let sealed = secrets::record::seal(
            &signer,
            "synthetic record",
            created,
            secrets::record::Delivery::Own,
            |_| Ok(TribleSet::new()),
        )
        .unwrap();
        let mut pile = crate::storage::open_pile_strict(&path).unwrap();
        let collection = open_secrets_collection_read(&mut pile, signer.verifying_key()).unwrap();
        pile.commit(collection.source(), &signer, sealed.fragment)
            .unwrap();
        pile.close().unwrap();
        let report = operations.find_items(&["synthetic"], &[]).unwrap();
        assert_eq!(report.searched, 1);
        assert_eq!((report.records, report.unopenable), (1, 0));
        assert_eq!(report.matches.len(), 1);
        assert_eq!(report.matches[0].roles, vec![FindRole::Title]);
        let rows = operations.unopenable_items().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].opens_as_record && rows[0].own_envelope && rows[0].body_resident);
    }

    #[test]
    fn colony_adoption_dry_runs_then_binds_old_versions_once() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("adopt.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let operations = Secrets::new(path.clone(), None);
        // One version sealed the old way, under its own direct(signer) R.
        let mut pile = crate::storage::open_pile_strict(&path).unwrap();
        let collection = open_secrets_collection_read(&mut pile, signer.verifying_key()).unwrap();
        let instant = hifitime::Epoch::from_unix_seconds(1.0);
        let old = secret_storage::add_secret(
            &mut pile,
            &signer,
            collection,
            "synthetic old",
            b"synthetic old value",
            (instant, instant).try_to_inline().unwrap(),
        )
        .unwrap();
        pile.close().unwrap();
        // New ordinary adds are already in the colony vault; protected ones never are.
        let fresh = operations
            .add("synthetic fresh", b"synthetic fresh value")
            .unwrap();
        let protected = operations
            .add_protected(
                "synthetic protected",
                b"synthetic protected value",
                Protection {
                    password: b"synthetic passphrase",
                    device: None,
                },
            )
            .unwrap();

        let plan = operations.adopt_colony(false).unwrap();
        assert!(!plan.committed);
        assert!(!plan.vault_created, "the fresh add created it");
        assert_eq!(plan.adopted.len(), 1);
        assert_eq!(plan.adopted[0].secret, old);
        assert_eq!(plan.adopted[0].name.as_deref(), Some("synthetic old"));
        assert!(!plan
            .adopted
            .iter()
            .any(|a| a.secret == fresh || a.secret == protected));
        assert_eq!(
            operations.adopt_colony(false).unwrap().adopted.len(),
            1,
            "dry run wrote nothing"
        );

        let done = operations.adopt_colony(true).unwrap();
        assert!(done.committed);
        assert_eq!(done.vault, plan.vault);
        assert_eq!(done.adopted.len(), 1);
        let again = operations.adopt_colony(true).unwrap();
        assert!(!again.committed);
        assert!(again.adopted.is_empty());
        assert_eq!(again.delivered, 0);
        assert_eq!(&*operations.get(old).unwrap(), b"synthetic old value");
        assert_eq!(&*operations.get(fresh).unwrap(), b"synthetic fresh value");
    }

    #[test]
    fn an_added_secret_is_queryable_and_openable_through_an_ordinary_read() {
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("secrets.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let id = Secrets::new(path.clone(), None)
            .add("eager fixture", b"generated disposable secret")
            .unwrap();

        let mut pile = crate::storage::open_pile_strict_as(&path, signer.verifying_key()).unwrap();
        let collection = open_secrets_collection_read(&mut pile, signer.verifying_key()).unwrap();
        // The normal add already published its host's stored views. This
        // fresh observation performs no upkeep that could hide a missing one.
        let snapshot = secret_storage::snapshot(pile.snapshot().unwrap(), collection).unwrap();
        assert!(snapshot.lag().is_current());
        assert!(secrets::secret_rows(snapshot.facts().unwrap())
            .iter()
            .any(|row| row.id == id));
        assert_eq!(
            snapshot.open(id, &signer).unwrap(),
            b"generated disposable secret"
        );
        drop(snapshot);
        pile.close().unwrap();
    }

    #[test]
    fn requests_reopen_decline_and_save_protected_with_only_the_active_key() -> Result<()> {
        use crate::storage::{Author, KeyedWriteRefused, Storage};
        use secrets::request::{FieldKind, ProvidedValue, RequestedField};
        use triblespace::core::{
            repo::KeyedCommitRead, signing::SCHEME_ML_DSA_44, signing_key_file,
        };
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("requests.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        let base = Storage::new(path.clone(), Some(key.clone()));
        let scope = secrets::DEFAULT_SCOPE_ID;
        let root = base.with_authored(|writer, _| {
            let NodeKey::Keyed(node) = writer.key() else {
                unreachable!()
            };
            Ok(Storage::register_keyed_private(writer.store(), scope, node.public_key())?.handle())
        })?;
        let selected =
            |key| Storage::new(path.clone(), Some(key)).with_collections([(scope, root)].into());
        let requester = genid().id;
        let recipient = genid().id;
        let ask = |faculty: &Secrets, label| {
            faculty.request_declare(
                label,
                "Synthetic fixture",
                requester,
                recipient,
                &[RequestedField {
                    name: "Token",
                    kind: FieldKind::CustomSecret,
                    required: true,
                }],
            )
        };
        let faculty = Secrets::with_storage(selected(key.clone()));
        let declined = ask(&faculty, "decline")?;
        let saved = ask(&faculty, "save")?;
        assert_eq!(faculty.requests_pending(recipient)?.len(), 2);
        let field = faculty.request_form(saved)?.fields[0].id;
        let save = |faculty: &Secrets| {
            faculty.request_fulfil_protected(
                saved,
                &[field],
                &[ProvidedValue {
                    field,
                    value: "synthetic",
                }],
                &[],
                Some(recipient),
                Protection {
                    password: b"synthetic passphrase",
                    device: None,
                },
            )
        };
        faculty.request_decline(declined, Some(recipient))?;
        let first = save(&faculty)?;
        assert!(!first.reused);
        assert_eq!(first.delivered, 0);
        drop(faculty);

        let storage = selected(key);
        let reopened = Secrets::with_storage(storage.clone());
        assert!(reopened.requests_pending(recipient)?.is_empty());
        assert!(reopened.request_form(declined)?.declined);
        assert_eq!(reopened.request_form(saved)?.fulfilled_by, first.items);
        let again = save(&reopened)?;
        assert!(again.reused);
        assert_eq!(again.items, first.items);
        assert!(reopened
            .request_decline(saved, None)
            .unwrap_err()
            .to_string()
            .contains("already fulfilled"));

        let other = dir.path().join("other.key");
        signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;
        let stranger = Secrets::with_storage(selected(other));
        for error in [
            ask(&stranger, "unauthorized").unwrap_err(),
            stranger.request_decline(declined, None).unwrap_err(),
            stranger.request_decline(saved, None).unwrap_err(),
            save(&stranger).unwrap_err(),
        ] {
            assert!(error.is::<KeyedWriteRefused>(), "{error:#}");
        }
        storage.with_authored(|writer, _| {
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 4);
            assert!(commits
                .iter()
                .all(|c| Author::Keyed(c.public_key()) == writer.author()));
            Ok(())
        })
    }

    #[test]
    fn a_request_is_declared_listed_saved_once_and_shown_through_the_faculty() {
        use secrets::request::{AddedField, FieldKind, ProvidedValue, RequestedField};
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("requests.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let secrets = Secrets::new(path.clone(), None);
        let requester = Id::from_hex("11111111111111111111111111111111").unwrap();
        let recipient = Id::from_hex("22222222222222222222222222222222").unwrap();
        let request = secrets
            .request_declare(
                "Synthetic token",
                "A synthetic fixture asks.",
                requester,
                recipient,
                &[
                    RequestedField {
                        name: "API token",
                        kind: FieldKind::CustomSecret,
                        required: true,
                    },
                    RequestedField {
                        name: "Account",
                        kind: FieldKind::Username,
                        required: false,
                    },
                ],
            )
            .unwrap();
        let pending = secrets.requests_pending(recipient).unwrap();
        assert_eq!(pending.len(), 1);
        let form = &pending[0];
        assert_eq!(form.id, request);
        assert_eq!(form.label, "Synthetic token");
        assert_eq!(
            form.fields
                .iter()
                .map(|field| (field.name.as_str(), field.kind, field.required))
                .collect::<Vec<_>>(),
            vec![
                ("API token", Some(FieldKind::CustomSecret), true),
                ("Account", Some(FieldKind::Username), false),
            ]
        );
        assert!(secrets.requests_pending(requester).unwrap().is_empty());

        let shown_fields: Vec<Id> = form.fields.iter().map(|field| field.id).collect();
        let values = [ProvidedValue {
            field: form.fields[0].id,
            value: "SYNTHETIC-PRIVATE-faculty-token",
        }];
        let stale = secrets
            .request_fulfil(request, &shown_fields[..1], &values, &[], Some(recipient))
            .unwrap_err();
        assert!(format!("{stale:#}").contains("no longer has the fields"));
        let added = [AddedField {
            name: "Region",
            kind: FieldKind::CustomText,
            value: "SYNTHETIC-PRIVATE-region",
        }];
        let saved = secrets
            .request_fulfil(request, &shown_fields, &values, &added, Some(recipient))
            .unwrap();
        assert!(!saved.reused);
        let again = secrets
            .request_fulfil(request, &shown_fields, &values, &added, Some(recipient))
            .unwrap();
        assert!(again.reused);
        assert_eq!(again.items, saved.items);
        assert!(secrets.requests_pending(recipient).unwrap().is_empty());
        let shown = secrets.request_form(request).unwrap();
        assert_eq!(shown.fulfilled_by, saved.items);
        assert!(!shown.declined);
        assert!(secrets.request_decline(request, None).is_err());
        let items: Vec<_> = secrets
            .list_items()
            .unwrap()
            .into_iter()
            .map(|item| (item.id, item.name))
            .collect();
        assert_eq!(
            items,
            vec![(saved.items[0], Some("Synthetic token".to_owned()))]
        );
        let bodies = secrets.open_item(saved.items[0]).unwrap();
        assert_eq!(bodies.len(), 1);
        drop(signer);
    }

    #[test]
    fn a_protected_request_fulfilment_requires_unlock_and_recovers_all_fields() {
        use secrets::request::{AddedField, FieldKind, ProvidedValue, RequestedField};
        let directory = tempfile::TempDir::new().unwrap();
        let path = directory.path().join("requests-protected.pile");
        std::fs::File::create(&path).unwrap();
        let signer = crate::storage::initialize_signer(&path, None).unwrap();
        let plain_secrets = Secrets::new(path.clone(), None);
        let requester = Id::from_hex("11111111111111111111111111111111").unwrap();
        let recipient = Id::from_hex("22222222222222222222222222222222").unwrap();
        let request = plain_secrets
            .request_declare(
                "Synthetic protected token",
                "A synthetic fixture asks for a protected item.",
                requester,
                recipient,
                &[RequestedField {
                    name: "API token",
                    kind: FieldKind::CustomSecret,
                    required: true,
                }],
            )
            .unwrap();
        let form = plain_secrets.request_form(request).unwrap();
        let shown: Vec<Id> = form.fields.iter().map(|field| field.id).collect();
        let values = [ProvidedValue {
            field: form.fields[0].id,
            value: "SYNTHETIC-PRIVATE-protected-faculty-token",
        }];
        let added = [AddedField {
            name: "Region",
            kind: FieldKind::CustomText,
            value: "SYNTHETIC-PRIVATE-protected-region",
        }];
        let saved = plain_secrets
            .request_fulfil_protected(
                request,
                &shown,
                &values,
                &added,
                Some(recipient),
                Protection {
                    password: b"SYNTHETIC-PRIVATE-faculty-pass",
                    device: None,
                },
            )
            .unwrap();
        assert!(!saved.reused);
        assert_eq!(saved.delivered, 0);
        assert_eq!(saved.items.len(), 1);
        let item = saved.items[0];
        assert!(plain_secrets
            .requests_pending(recipient)
            .unwrap()
            .is_empty());
        assert_eq!(
            plain_secrets.request_form(request).unwrap().fulfilled_by,
            vec![item]
        );

        // Listing selectors succeeds without unlocking; opening body fails without unlocker.
        let bodies = plain_secrets.open_item(item).unwrap();
        assert_eq!(bodies.len(), 1);
        assert!(plain_secrets.open_item_body(item, bodies[0]).is_err());

        // With the passphrase unlocker, both requested and added fields decrypt cleanly.
        let storage = crate::storage::Storage::shared_local(path.clone(), None)
            .with_protected_access(std::sync::Arc::new(|access| {
                access.unlock_password(b"SYNTHETIC-PRIVATE-faculty-pass")
            }));
        let unlocked_secrets = Secrets::with_storage(storage);
        let facts = unlocked_secrets.open_item_body(item, bodies[0]).unwrap();
        let mut pairs: Vec<(String, String)> = find!(
            (name: secrets::item::PrivateText, value: secrets::item::PrivateText),
            pattern!(&facts, [{
                secrets::schema::private_name: ?name,
                secrets::schema::field_text: ?value
            }])
        )
        .map(|(name, value)| {
            let n = String::from_utf8(
                unlocked_secrets
                    .open_item_child(item, bodies[0], name)
                    .unwrap()
                    .bytes
                    .to_vec(),
            )
            .unwrap();
            let v = String::from_utf8(
                unlocked_secrets
                    .open_item_child(item, bodies[0], value)
                    .unwrap()
                    .bytes
                    .to_vec(),
            )
            .unwrap();
            (n, v)
        })
        .collect();
        pairs.sort();
        assert_eq!(
            pairs,
            vec![
                (
                    "API token".to_owned(),
                    "SYNTHETIC-PRIVATE-protected-faculty-token".to_owned()
                ),
                (
                    "Region".to_owned(),
                    "SYNTHETIC-PRIVATE-protected-region".to_owned()
                ),
            ]
        );

        // Retry reuses without creating a second item.
        let again = plain_secrets
            .request_fulfil_protected(
                request,
                &shown,
                &values,
                &[],
                Some(recipient),
                Protection {
                    password: b"other",
                    device: None,
                },
            )
            .unwrap();
        assert!(again.reused);
        assert_eq!(again.items, vec![item]);
        drop(signer);
    }
}
