//! Provider credentials: one exact Secrets selector per provider, bound in the
//! `imagine` collection the way Discord binds its bot token.
//!
//! A binding names either a raw Secrets version, or a structured item version
//! (for instance a 1Password "API Credential" item) together with one exact
//! body of it and one exact private field. Names are never used to select:
//! they are neither unique nor version-safe. Binding proves the selected
//! credential opens before anything is written; status is metadata only;
//! the plaintext is opened at the point of use and never stored, logged or
//! put in an error.

use std::collections::BTreeSet;
use std::sync::Arc;

use anyhow::{anyhow, bail, Context, Result};
use triblespace::core::metadata;
use triblespace::core::query::TriblePattern;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;
use zeroize::Zeroizing;

use crate::schemas::imagine::{imagine, DEFAULT_SCOPE_ID, KIND_AUTH, PROVIDER_OPENAI};
use crate::secrets::item::{ItemBody, PrivateText};
use crate::storage::{AcquiringReader, Authored, Commit, FactArchive, Noted, Storage};

/// A remote provider that needs a credential. The local FLUX path needs none.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Provider {
    OpenAi,
}

impl Provider {
    pub const ALL: &'static [Self] = &[Self::OpenAi];
    pub fn id(self) -> Id {
        match self {
            Self::OpenAi => PROVIDER_OPENAI,
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            Self::OpenAi => "openai",
        }
    }
}

impl std::str::FromStr for Provider {
    type Err = anyhow::Error;
    fn from_str(word: &str) -> Result<Self> {
        match word.trim().to_ascii_lowercase().as_str() {
            "openai" => Ok(Self::OpenAi),
            other => bail!("unknown credential provider {other:?}; known: openai"),
        }
    }
}

/// What a caller names when binding: exact ids and handles only.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Selector {
    /// A raw Secrets version whose plaintext is the key.
    Version(Id),
    /// One private text field of one exact body of a structured item version.
    ItemField {
        secret: Id,
        body: ItemBody,
        field: Id,
    },
}

/// A bound credential. An item field also carries the field's exact
/// ciphertext child, resolved when it was bound, so use opens one child.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum Credential {
    Version(Id),
    ItemField {
        secret: Id,
        body: ItemBody,
        field: Id,
        child: PrivateText,
    },
}

impl Credential {
    /// Public references only, never plaintext.
    pub fn describe(&self) -> String {
        match self {
            Self::Version(secret) => format!("secret {secret:x}"),
            Self::ItemField {
                secret,
                body,
                field,
                child,
            } => format!(
                "item {secret:x} body blake3:{} field {field:x} child blake3:{}",
                hex::encode(body.raw),
                hex::encode(child.raw)
            ),
        }
    }
}

/// The current binding revisions for one provider and what they name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AuthStatus {
    pub heads: BTreeSet<Id>,
    pub credentials: BTreeSet<Credential>,
}

impl AuthStatus {
    /// One line for `provider`: the settled credential's public references,
    /// `unbound`, or every concurrent binding when unsettled.
    pub fn describe(&self, provider: Provider) -> String {
        match self.selected(provider) {
            Ok(credential) => credential.describe(),
            Err(_) if self.heads.is_empty() => "unbound".to_owned(),
            Err(_) => format!(
                "unsettled: {} revisions naming {}",
                self.heads.len(),
                self.credentials
                    .iter()
                    .map(Credential::describe)
                    .collect::<Vec<_>>()
                    .join("; ")
            ),
        }
    }

    /// A settled binding, never an arbitrary winner among concurrent ones.
    pub fn selected(&self, provider: Provider) -> Result<Credential> {
        let label = provider.label();
        if self.heads.is_empty() {
            bail!(
                "no {label} credential is bound; bind an exact Secrets version or item field with \
                 `imagine auth set {label}`"
            );
        }
        if self.heads.len() != 1 || self.credentials.len() != 1 {
            bail!(
                "the {label} credential binding is unsettled; inspect `imagine auth status` and \
                 rebind with `imagine auth set {label}`"
            );
        }
        Ok(*self.credentials.first().expect("one credential"))
    }
}

/// The bindings the facts hold for `provider`. Facts this reader does not
/// model are ignored. A head naming an item body, field and child is an item
/// field; a head naming only a version is a raw version.
pub fn status<P: TriblePattern>(facts: &P, provider: Provider) -> AuthStatus {
    let provider_id = provider.id();
    let candidates = find!(revision: Id, pattern!(facts, [{
        ?revision @ metadata::tag: KIND_AUTH, imagine::provider: provider_id,
    }]));
    let heads = latest(facts, metadata::supersedes.id(), candidates);
    let mut credentials = BTreeSet::new();
    for head in &heads {
        let head = *head;
        let items: Vec<Credential> = find!(
            (secret: Id, body: ItemBody, field: Id, child: PrivateText),
            pattern!(facts, [{ head @
                imagine::auth_secret_version: ?secret,
                imagine::auth_item_body: ?body,
                imagine::auth_item_field: ?field,
                imagine::auth_item_child: ?child,
            }])
        )
        .map(|(secret, body, field, child)| Credential::ItemField {
            secret,
            body,
            field,
            child,
        })
        .collect();
        if items.is_empty() {
            credentials.extend(
                find!(secret: Id, pattern!(facts, [{ head @ imagine::auth_secret_version: ?secret }]))
                    .map(Credential::Version),
            );
        } else {
            credentials.extend(items);
        }
    }
    AuthStatus { heads, credentials }
}

/// One binding revision superseding `predecessors`.
pub fn binding_fragment(
    provider: Provider,
    credential: Credential,
    predecessors: impl IntoIterator<Item = Id>,
) -> Fragment {
    match credential {
        Credential::Version(secret) => entity! { _ @
            metadata::tag: KIND_AUTH,
            imagine::provider: provider.id(),
            imagine::auth_secret_version: secret,
            metadata::supersedes*: predecessors,
        },
        Credential::ItemField {
            secret,
            body,
            field,
            child,
        } => entity! { _ @
            metadata::tag: KIND_AUTH,
            imagine::provider: provider.id(),
            imagine::auth_secret_version: secret,
            imagine::auth_item_body: body,
            imagine::auth_item_field: field,
            imagine::auth_item_child: child,
            metadata::supersedes*: predecessors,
        },
    }
}

/// Metadata only: no Secrets version is opened. Read over what is here: a
/// newer binding held in a foundation that could not be loaded would be
/// missed, so the notes name each such foundation beside the status.
pub fn auth_status(storage: &Storage, provider: Provider) -> Result<Noted<AuthStatus>> {
    storage.with_authored(|writer, runtime| {
        let mut notes = Vec::new();
        let facts = observe(storage, writer, runtime, Some(&mut notes))?;
        Ok(Noted {
            value: status(&facts, provider),
            notes,
        })
    })
}

/// The binding a generation authenticates with, read completely: choosing
/// a credential from what is here could leave a superseded key selected.
fn selected_credential(storage: &Storage, provider: Provider) -> Result<Credential> {
    storage.with_authored(|writer, runtime| {
        let facts = observe(storage, writer, runtime, None)?;
        status(&facts, provider).selected(provider)
    })
}

/// Bind `selector` for `provider`: resolve an item field to its exact
/// ciphertext child, prove the credential opens to a usable key, then publish
/// one revision superseding every current head. Binding the settled current
/// credential again publishes nothing.
pub fn auth_set(
    storage: &Storage,
    provider: Provider,
    selector: Selector,
) -> Result<(Id, Credential)> {
    storage.scope(|storage| {
        let credential = resolve(storage, selector)?;
        drop(open(storage, credential)?);
        storage.with_authored(|writer, runtime| {
            let facts = observe(storage, writer, runtime, None)?;
            let current = status(&facts, provider);
            if current.selected(provider).ok() == Some(credential) {
                return Ok((*current.heads.first().expect("settled head"), credential));
            }
            let fragment = binding_fragment(provider, credential, current.heads);
            let revision = fragment.root().expect("binding has one intrinsic root");
            commit(storage, writer, runtime, fragment)?;
            Ok((revision, credential))
        })
    })
}

/// Open the bound key for `provider`.
pub(crate) fn open_key(storage: &Storage, provider: Provider) -> Result<Zeroizing<String>> {
    let credential = selected_credential(storage, provider)?;
    open(storage, credential)
}

fn resolve(storage: &Storage, selector: Selector) -> Result<Credential> {
    match selector {
        Selector::Version(secret) => Ok(Credential::Version(secret)),
        Selector::ItemField {
            secret,
            body,
            field,
        } => {
            use crate::secrets::schema::{field_text, item_field, KIND_ITEM};
            let facts = crate::secrets::Secrets::with_storage(storage.clone())
                .open_item_body(secret, body)
                .with_context(|| format!("open Secrets item {secret:X}"))?;
            let children: BTreeSet<PrivateText> = find!(
                child: PrivateText,
                pattern!(&facts, [
                    { metadata::tag: KIND_ITEM, item_field: field },
                    { field @ field_text: ?child }
                ])
            )
            .collect();
            match children.len() {
                1 => Ok(Credential::ItemField {
                    secret,
                    body,
                    field,
                    child: *children.first().expect("one child"),
                }),
                0 => bail!("item {secret:X} has no text field {field:X} in that body"),
                count => bail!("item {secret:X} field {field:X} has {count} text values; it does not select one"),
            }
        }
    }
}

fn open(storage: &Storage, credential: Credential) -> Result<Zeroizing<String>> {
    let secrets = crate::secrets::Secrets::with_storage(storage.clone());
    let bytes: Zeroizing<Vec<u8>> = match credential {
        Credential::Version(secret) => secrets
            .get(secret)
            .with_context(|| format!("open the bound Secrets version {secret:X}"))?,
        Credential::ItemField {
            secret,
            body,
            child,
            ..
        } => Zeroizing::new(
            secrets
                .open_item_child(secret, body, child)
                .with_context(|| format!("open the bound field of Secrets item {secret:X}"))?
                .bytes
                .to_vec(),
        ),
    };
    let key = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("the bound credential is not UTF-8"))?
        .trim();
    if key.is_empty() || !key.bytes().all(|byte| byte.is_ascii_graphic()) {
        bail!("the bound credential is empty or contains spaces or control characters");
    }
    Ok(Zeroizing::new(key.to_owned()))
}

/// Read the Imagine Rank9 view without read-side upkeep. With `notes`, the
/// read answers over what is here and names the foundations it could not load
/// there; without, it refuses an incomplete read.
fn observe(
    storage: &Storage,
    writer: &mut Authored<'_>,
    runtime: &Arc<tokio::runtime::Runtime>,
    notes: Option<&mut Vec<String>>,
) -> Result<FactArchive> {
    let node = writer.key().id();
    let pile = writer.store();
    let source = storage.open_collection_read_as(pile, DEFAULT_SCOPE_ID, &node, runtime)?;
    let (_, rank9) = crate::storage::attach_fact_indexes(pile, source)?;
    let snapshot = AcquiringReader::new(
        pile.snapshot()
            .context("freeze maintained Imagine snapshot")?,
        Arc::clone(runtime),
    );
    match notes {
        Some(notes) => crate::storage::acquire_facts_noted(&snapshot, rank9, "Imagine", notes),
        None => crate::storage::acquire_facts(&snapshot, rank9),
    }
    .context("read Imagine Rank9 collection")
}

fn commit(
    storage: &Storage,
    writer: &mut Authored<'_>,
    runtime: &Arc<tokio::runtime::Runtime>,
    fragment: Fragment,
) -> Result<Commit> {
    let node = writer.key().id();
    let collection =
        storage.open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?;
    let commit = writer
        .commit_command(collection, fragment, "Imagine", "imagine auth", runtime)
        .context("commit Imagine credential binding")?;
    {
        let key = writer.key();
        let mut local = writer.store().store();
        let mut local_writer = Authored::new(&mut *local, key);
        local_writer
            .ensure_downstream(collection)
            .context("Imagine binding was committed, but ensuring its derived views failed")?;
    }
    Ok(commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_follows_supersession_and_reads_both_shapes() {
        let secret = Id::new([7; 16]).unwrap();
        let item = Id::new([8; 16]).unwrap();
        let field = Id::new([9; 16]).unwrap();
        let body: ItemBody = Inline::new([1; 32]);
        let child: PrivateText = Inline::new([2; 32]);
        let first = binding_fragment(Provider::OpenAi, Credential::Version(secret), []);
        let first_id = first.root().unwrap();
        let mut facts = TribleSet::new();
        facts += first;
        assert_eq!(
            status(&facts, Provider::OpenAi)
                .selected(Provider::OpenAi)
                .unwrap(),
            Credential::Version(secret)
        );
        let rotated = Credential::ItemField {
            secret: item,
            body,
            field,
            child,
        };
        let second = binding_fragment(Provider::OpenAi, rotated, [first_id]);
        facts += second;
        let current = status(&facts, Provider::OpenAi);
        assert_eq!(current.heads.len(), 1);
        assert_eq!(current.selected(Provider::OpenAi).unwrap(), rotated);
        // A concurrent revision is a fork, never an arbitrary winner.
        facts += binding_fragment(Provider::OpenAi, Credential::Version(secret), [first_id]);
        assert!(status(&facts, Provider::OpenAi)
            .selected(Provider::OpenAi)
            .unwrap_err()
            .to_string()
            .contains("unsettled"));
    }

    #[test]
    fn nothing_bound_says_how_to_bind() {
        let error = status(&TribleSet::new(), Provider::OpenAi)
            .selected(Provider::OpenAi)
            .unwrap_err();
        assert!(error.to_string().contains("imagine auth set openai"));
    }

    #[test]
    fn typed_imagine_auth_binding_reads_and_writes_without_legacy_key() -> Result<()> {
        use crate::storage::{Author, KeyedWriteRefused, NodeKey};
        use triblespace::core::blob::Blob;
        use triblespace::core::collection::{empty_metadata_handle, KeyedCommit};
        use triblespace::core::repo::{BlobStorePut, KeyedCommitRead, KeyedCommitStore};
        use triblespace::core::signing::{SigningPublicKey, SigningSignature, SCHEME_ML_DSA_44};
        use triblespace::core::signing_key_file;
        use triblespace::prelude::blobencodings::RawBytes;

        let dir = tempfile::tempdir()?;
        let path = dir.path().join("imagine.pile");
        std::fs::File::create(&path)?;
        let key = dir.path().join("self.key");
        let other = dir.path().join("other.key");
        signing_key_file::init_typed(&key, SCHEME_ML_DSA_44)?;
        signing_key_file::init_typed(&other, SCHEME_ML_DSA_44)?;

        let bootstrap = Storage::shared_local(path.clone(), Some(key.clone()));
        let root = bootstrap.with_authored(|writer, runtime| {
            let node = writer.key().id();
            Ok(bootstrap
                .open_collection_write_as(writer.store(), DEFAULT_SCOPE_ID, &node, runtime)?
                .handle())
        })?;
        let storage = bootstrap.with_collections([(DEFAULT_SCOPE_ID, root)].into());

        let initial = auth_status(&storage, Provider::OpenAi)?;
        assert!(initial.notes.is_empty(), "{:?}", initial.notes);
        assert!(initial.value.heads.is_empty());
        assert!(selected_credential(&storage, Provider::OpenAi).is_err());

        let cred1 = Credential::Version(Id::new([11; 16]).unwrap());
        let first = binding_fragment(Provider::OpenAi, cred1, []);
        let rev1 = first.root().expect("binding root");
        storage.with_authored(|writer, runtime| commit(&storage, writer, runtime, first))?;

        let cred2 = Credential::ItemField {
            secret: Id::new([12; 16]).unwrap(),
            body: Inline::new([21; 32]),
            field: Id::new([13; 16]).unwrap(),
            child: Inline::new([22; 32]),
        };
        let second = binding_fragment(Provider::OpenAi, cred2, [rev1]);
        storage.with_authored(|writer, runtime| commit(&storage, writer, runtime, second))?;
        storage.close()?;

        // Unauthorized ML-DSA-44 key is refused on write and read.
        let denied = Storage::new(path.clone(), Some(other))
            .with_collections([(DEFAULT_SCOPE_ID, root)].into());
        let err = denied
            .with_authored(|writer, runtime| {
                commit(
                    &denied,
                    writer,
                    runtime,
                    binding_fragment(Provider::OpenAi, cred1, []),
                )
            })
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<KeyedWriteRefused>()
                .context("expected WRITE refusal")?
                .collection,
            root
        );
        assert!(auth_status(&denied, Provider::OpenAi).is_err());
        assert!(selected_credential(&denied, Provider::OpenAi).is_err());

        // Cold reopen with only the ML-DSA-44 key sees the superseded binding and both keyed commits.
        let reopened = Storage::shared_local(path, Some(key))
            .with_collections([(DEFAULT_SCOPE_ID, root)].into());
        let observed = auth_status(&reopened, Provider::OpenAi)?;
        assert!(observed.notes.is_empty(), "{:?}", observed.notes);
        assert_eq!(observed.value.selected(Provider::OpenAi)?, cred2);
        assert_eq!(selected_credential(&reopened, Provider::OpenAi)?, cred2);
        reopened.with_authored(|writer, _| {
            let commits = writer.store().snapshot()?.keyed_commits(root)?;
            assert_eq!(commits.len(), 2);
            assert!(commits
                .iter()
                .all(|commit| Author::Keyed(commit.public_key()) == writer.author()));
            Ok(())
        })?;

        // Add an absent foundation and a malformed foundation under the active ML-DSA-44 key.
        let (absent_hex, malformed_hex) = reopened.with_authored(|writer, _| {
            let NodeKey::Keyed(node) = writer.key() else {
                bail!("expected keyed node");
            };
            let signer = node.signer();
            let absent_data = Inline::new([0x6b; 32]);
            let malformed_handle = writer
                .store()
                .put::<RawBytes, _>(Blob::<RawBytes>::new(anybytes::Bytes::from_source(
                    b"not a valid simple archive".to_vec(),
                )))
                .map_err(|e| anyhow!("put malformed blob: {e:?}"))?;
            let malformed_data = Inline::new(malformed_handle.raw);
            for data in [absent_data, malformed_data] {
                let (record, pub_blob, sig_blob) =
                    KeyedCommit::sign(signer, root, data, empty_metadata_handle())?;
                writer
                    .store()
                    .put::<SigningPublicKey, _>(pub_blob)
                    .map_err(|e| anyhow!("put pubkey: {e:?}"))?;
                writer
                    .store()
                    .put::<SigningSignature, _>(sig_blob)
                    .map_err(|e| anyhow!("put sig: {e:?}"))?;
                writer
                    .store()
                    .insert_keyed_commit(&record)
                    .map_err(|e| anyhow!("insert keyed commit: {e:?}"))?;
            }
            Ok((
                hex::encode(absent_data.raw),
                hex::encode(malformed_data.raw),
            ))
        })?;

        // Tolerant auth_status survives both unreadable foundations and names each in notes.
        let tolerant = auth_status(&reopened, Provider::OpenAi)?;
        assert_eq!(tolerant.value.selected(Provider::OpenAi)?, cred2);
        assert!(
            tolerant.notes.iter().any(|note| note.contains(&absent_hex)),
            "{:?}",
            tolerant.notes
        );
        assert!(
            tolerant
                .notes
                .iter()
                .any(|note| note.contains(&malformed_hex)),
            "{:?}",
            tolerant.notes
        );

        // Strict selected_credential refuses when any foundation cannot be read completely.
        let strict_err = selected_credential(&reopened, Provider::OpenAi).unwrap_err();
        assert!(
            strict_err
                .chain()
                .any(|cause| cause.is::<crate::storage::IncompleteAttachedRead>()),
            "{strict_err:#}"
        );
        reopened.close()
    }
}
