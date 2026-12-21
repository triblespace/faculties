//! Exercise the actual Secrets MCP adapter boundary, independently of transport READ.

use std::path::Path;

use faculties::mcp::Faculty;
use faculties::out::{Out, Part};
use faculties::secrets::{self, storage::SecretsCollection};
use faculties::storage::{CollectionRoutes, Storage};
use hifitime::Epoch;
use serde_json::{json, Value};
use triblespace::core::collection::{
    AdmissionPolicy, CollectionPolicy, CollectionRead, CollectionStoreExt,
};
use triblespace::core::inline::Inline;
use triblespace::core::repo::pile::Pile;
use triblespace::core::repo::SnapshotSource;
use triblespace::core::signing_key_file;
use triblespace::prelude::*;

fn adapter(path: &Path, key: &Path, collection: Option<[u8; 32]>) -> secrets::mcp::Secrets {
    let mut storage = Storage::new(path.to_path_buf(), Some(key.to_path_buf()));
    if let Some(raw) = collection {
        storage = storage.with_collections(CollectionRoutes::from([(
            secrets::DEFAULT_SCOPE_ID,
            Inline::new(raw),
        )]));
    }
    secrets::mcp::Secrets::with_storage(storage)
}

fn call_parts(
    faculty: &secrets::mcp::Secrets,
    tool: &str,
    args: Value,
) -> anyhow::Result<Vec<Part>> {
    let mut parts = Vec::new();
    faculty.call(
        tool,
        serde_json::to_vec(&args).unwrap().into(),
        &mut Out::new(&mut |part| {
            parts.push(part);
            Ok(())
        }),
    )?;
    Ok(parts)
}

fn call_text(faculty: &secrets::mcp::Secrets, tool: &str, args: Value) -> String {
    call_parts(faculty, tool, args)
        .unwrap()
        .into_iter()
        .map(|part| match part {
            Part::Text { text } => text,
            other => panic!("expected text part, got {other:?}"),
        })
        .collect()
}

fn call_blob(faculty: &secrets::mcp::Secrets, tool: &str, args: Value) -> Vec<u8> {
    let parts = call_parts(faculty, tool, args).unwrap();
    assert_eq!(parts.len(), 1);
    match &parts[0] {
        Part::Blob { bytes, .. } => bytes.as_ref().to_vec(),
        other => panic!("expected blob part, got {other:?}"),
    }
}

#[test]
fn default_local_owner_can_add_and_open() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("owner.pile");
    let key = dir.path().join("owner.key");
    std::fs::File::create(&path).unwrap();
    signing_key_file::init(&key).unwrap();
    let faculty = adapter(&path, &key, None);
    let added = call_text(
        &faculty,
        "secrets_add",
        json!({"name": "token", "value": "local value"}),
    );
    let secret = added.split_whitespace().nth(1).unwrap();
    assert_eq!(
        call_blob(&faculty, "secrets_get", json!({"secret": secret})),
        b"local value"
    );
    assert!(call_text(&faculty, "secrets_list", json!({})).contains("token"));
}

#[test]
fn legacy_local_get_and_list_need_no_replication_or_delivery_authority() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("delivered.pile");
    let owner_path = dir.path().join("owner.key");
    let recipient_path = dir.path().join("recipient.key");
    std::fs::File::create(&path).unwrap();
    let owner = signing_key_file::init(&owner_path).unwrap();
    let recipient = signing_key_file::init(&recipient_path).unwrap();
    let mut pile = Pile::open(&path).unwrap();
    let collection = SecretsCollection::register(
        &mut pile,
        "secrets",
        CollectionPolicy::new(
            AdmissionPolicy::direct(owner.verifying_key()),
            AdmissionPolicy::direct(owner.verifying_key()),
        )
        .with_capability(
            secrets::key_delivery_definition(),
            AdmissionPolicy::direct(owner.verifying_key()),
        ),
    )
    .unwrap();
    let instant = Epoch::from_unix_seconds(0.0);
    let sealed = secrets::seal_version(
        "already delivered",
        b"still decryptable",
        [recipient.verifying_key()],
        (instant, instant).try_to_inline().unwrap(),
    )
    .unwrap();
    let secret = sealed.secret;
    pile.commit(collection.source(), &owner, sealed.fragment)
        .unwrap();
    assert!(!collection
        .source()
        .reader_is_admitted(&pile.snapshot().unwrap(), recipient.verifying_key(),)
        .unwrap());

    // This store has no host, so no key may attach into it: the
    // recipient's explicit production names the mismatch and publishes
    // nothing.
    let before = pile
        .snapshot()
        .unwrap()
        .records()
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(pollster::block_on(collection.ensure(&mut pile, &recipient)).is_err());

    // Nothing is attached yet. The stored-only view keeps that foundation
    // pending even though its source bytes are resident; it cannot build on
    // behalf of a host this store does not have.
    let observed = pollster::block_on(secrets::storage::ensure_and_snapshot(
        &mut pile, collection, &recipient,
    ))
    .unwrap();
    assert_eq!(observed.support().len(), 0);
    assert!(!observed.contains(secret));
    assert_eq!(observed.lag().succinct, 1);
    drop(observed);
    assert_eq!(
        pile.snapshot()
            .unwrap()
            .records()
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap(),
        before,
        "read-only fallback publishes no derivations",
    );

    // The owner, opening the store as its host, publishes the encodings.
    // A local reader with its own key is the host of the store it opens: it
    // reads without WRITE or current READ/delivery, and at most attaches for
    // itself, publishing ATTACHes no other key believes.
    pile.close().unwrap();
    let mut pile = Pile::open_as(&path, owner.verifying_key()).unwrap();
    drop(
        pollster::block_on(secrets::storage::ensure_and_snapshot(
            &mut pile, collection, &owner,
        ))
        .unwrap(),
    );
    let produced_records = pile
        .snapshot()
        .unwrap()
        .records()
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    pile.close().unwrap();

    let recipient_faculty = adapter(&path, &recipient_path, Some(collection.handle().raw));
    assert_eq!(
        call_blob(
            &recipient_faculty,
            "secrets_get",
            json!({"secret": format!("{secret:x}")}),
        ),
        b"still decryptable"
    );
    assert!(call_text(&recipient_faculty, "secrets_list", json!({})).contains("already delivered"));

    let mut pile = Pile::open(&path).unwrap();
    let after = pile
        .snapshot()
        .unwrap()
        .records()
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap();
    assert!(produced_records.iter().all(|record| after.contains(record)));
    assert!(
        after
            .iter()
            .filter(|record| !produced_records.contains(record))
            .all(|record| matches!(record,
                triblespace::core::collection::CollectionRecord::Attach(map)
                    if map.public_key().raw == recipient.verifying_key().to_bytes()
            )),
        "foreign get/list publish nothing but their own attachments",
    );
    pile.close().unwrap();
}

#[test]
fn grant_and_selected_maintenance_do_not_grant_collection_access() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("selected.pile");
    let owner_path = dir.path().join("owner.key");
    let recipient_path = dir.path().join("recipient.key");
    std::fs::File::create(&path).unwrap();
    let owner = signing_key_file::init(&owner_path).unwrap();
    let recipient = signing_key_file::init(&recipient_path).unwrap();
    let mut pile = Pile::open(&path).unwrap();
    let collection = SecretsCollection::register(
        &mut pile,
        "secrets",
        CollectionPolicy::new(
            AdmissionPolicy::direct(owner.verifying_key()),
            AdmissionPolicy::direct(owner.verifying_key()),
        ),
    )
    .unwrap();
    pile.close().unwrap();

    let owner_faculty = adapter(&path, &owner_path, Some(collection.handle().raw));
    let recipient_faculty = adapter(&path, &recipient_path, Some(collection.handle().raw));
    let add = |value: &str| {
        call_text(
            &owner_faculty,
            "secrets_add",
            json!({"name": "token", "value": value}),
        )
        .split_whitespace()
        .nth(1)
        .unwrap()
        .to_owned()
    };
    let first = add("first");
    let second = add("second");
    let grant = call_text(
        &owner_faculty,
        "secrets_grant",
        json!({
            "secret": first,
            "recipient": hex::encode(recipient.verifying_key().to_bytes()),
            "expires_at": "2099-01-01T00:00:00Z",
        }),
    );
    assert!(grant.starts_with("AUTH blake3:"));
    assert_eq!(
        call_text(
            &owner_faculty,
            "secrets_maintain",
            json!({"secrets": [first]}),
        )
        .trim(),
        "added 1 recipient envelope(s)"
    );
    // Let the owner realize the newly appended envelope before the read-only key attaches.
    call_text(
        &owner_faculty,
        "secrets_maintain",
        json!({"secrets": [first]}),
    );
    assert_eq!(
        call_blob(&recipient_faculty, "secrets_get", json!({"secret": first})),
        b"first"
    );
    assert!(call_parts(&recipient_faculty, "secrets_get", json!({"secret": second})).is_err());

    let mut pile = Pile::open(&path).unwrap();
    let snapshot = pile.snapshot().unwrap();
    assert!(!collection
        .source()
        .reader_is_admitted(&snapshot, recipient.verifying_key())
        .unwrap());
    assert!(!collection
        .source()
        .writer_is_admitted(&snapshot, recipient.verifying_key())
        .unwrap());
    drop(snapshot);
    pile.close().unwrap();
}
