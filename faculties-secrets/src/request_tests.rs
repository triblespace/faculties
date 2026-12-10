//! Secret requests on a synthetic in-memory colony: declare, list pending,
//! save requested and added fields as one item, retry, dismiss and decline,
//! refuse another destination, and keep every value out of plaintext bytes.

use super::*;
use crate::protected::{self, Protection, Purpose};
use crate::storage::{
    declare_request, decline_request, ensure_and_snapshot, fulfil_request_in_colony,
    fulfil_request_protected, Fulfilment, SecretsCollection,
};
use crate::SecretsSnapshot;
use triblespace::core::blob::encodings::UnknownBlob;
use triblespace::core::collection::{AdmissionPolicy, CollectionPolicy};
use triblespace::core::repo::memoryrepo::{MemoryRepo, MemoryRepoSnapshot};
use triblespace::core::repo::{BlobStoreList, SnapshotSource};

const TOKEN: &str = "SYNTHETIC-PRIVATE-request-token-value";
const ACCOUNT: &str = "SYNTHETIC-PRIVATE-request-account-value";
const EXTRA: &str = "SYNTHETIC-PRIVATE-request-added-value";
const REQUESTER: Id = id_hex!("11111111111111111111111111111111");
const RECIPIENT: Id = id_hex!("22222222222222222222222222222222");
const SOMEONE: Id = id_hex!("33333333333333333333333333333333");

use triblespace::macros::id_hex;

fn at(second: i64) -> IntervalValue {
    let epoch = Epoch::from_unix_seconds(second as f64);
    (epoch, epoch).try_to_inline().unwrap()
}

fn now() -> Epoch {
    Epoch::from_unix_seconds(100.0)
}

struct Colony {
    store: MemoryRepo,
    collection: SecretsCollection,
    a: SigningKey,
}

fn colony() -> Colony {
    let a = SigningKey::from_bytes(&[121; 32]);
    let b = SigningKey::from_bytes(&[122; 32]);
    let mut store = MemoryRepo::for_host(a.verifying_key());
    let collection = SecretsCollection::register(
        &mut store,
        "request fixture",
        CollectionPolicy::new(
            AdmissionPolicy::quorum([a.verifying_key(), b.verifying_key()], 1, None).unwrap(),
            AdmissionPolicy::direct(a.verifying_key()),
        ),
    )
    .unwrap();
    Colony {
        store,
        collection,
        a,
    }
}

fn observe(
    collection: SecretsCollection,
    host: &SigningKey,
) -> impl FnMut(&mut MemoryRepo) -> Result<SecretsSnapshot<MemoryRepoSnapshot>> {
    let host = host.clone();
    move |store| pollster::block_on(ensure_and_snapshot(store, collection, &host))
}

fn view(colony: &mut Colony) -> SecretsSnapshot<MemoryRepoSnapshot> {
    let collection = colony.collection;
    observe(collection, &colony.a)(&mut colony.store).unwrap()
}

const FIELDS: [RequestedField<'static>; 3] = [
    RequestedField {
        name: "Account",
        kind: FieldKind::Username,
        required: false,
    },
    RequestedField {
        name: "API token",
        kind: FieldKind::CustomSecret,
        required: true,
    },
    RequestedField {
        name: "Console URL",
        kind: FieldKind::Url,
        required: false,
    },
];

fn declare_in(colony: &mut Colony, second: i64) -> Id {
    declare_for(colony, second, None)
}

fn declare_for(colony: &mut Colony, second: i64, workspace: Option<Id>) -> Id {
    let collection = colony.collection;
    declare_request(
        &mut colony.store,
        &colony.a,
        collection,
        RequestInput {
            label: "Synthetic cloud token",
            reason: "The relay needs it to manage its server.",
            requester: REQUESTER,
            recipient: RECIPIENT,
            workspace,
            fields: &FIELDS,
            created_at: at(second),
        },
    )
    .unwrap()
}

fn field_ids(colony: &mut Colony, request: Id) -> Vec<FieldRow> {
    let view = view(colony);
    fields(view.facts().unwrap(), request)
}

fn save(
    colony: &mut Colony,
    request: Id,
    values: &[ProvidedValue<'_>],
    added: &[AddedField<'_>],
) -> Result<Fulfilment> {
    let shown: Vec<Id> = field_ids(colony, request).iter().map(|f| f.id).collect();
    save_as_shown(colony, request, &shown, values, added)
}

fn save_as_shown(
    colony: &mut Colony,
    request: Id,
    shown: &[Id],
    values: &[ProvidedValue<'_>],
    added: &[AddedField<'_>],
) -> Result<Fulfilment> {
    save_in(colony, None, request, shown, values, added)
}

fn save_in(
    colony: &mut Colony,
    workspace: Option<Id>,
    request: Id,
    shown: &[Id],
    values: &[ProvidedValue<'_>],
    added: &[AddedField<'_>],
) -> Result<Fulfilment> {
    let collection = colony.collection;
    fulfil_request_in_colony(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        workspace,
        shown,
        values,
        added,
        Some(RECIPIENT),
        at(5),
        now(),
    )
}

fn decline(colony: &mut Colony, request: Id) -> Result<()> {
    let collection = colony.collection;
    decline_request(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        Some(RECIPIENT),
    )
}

fn pending_ids(colony: &mut Colony, recipient: Id) -> Vec<Id> {
    let view = view(colony);
    let collection = colony.collection.handle();
    pending(view.facts().unwrap(), collection, recipient)
        .into_iter()
        .map(|row| row.id)
        .collect()
}

fn item_count(colony: &mut Colony) -> usize {
    let view = view(colony);
    let mut ids: Vec<Id> = crate::item::rows(view.facts().unwrap())
        .into_iter()
        .map(|row| row.id)
        .collect();
    ids.sort();
    ids.dedup();
    ids.len()
}

fn full_values(rows: &[FieldRow]) -> [ProvidedValue<'static>; 2] {
    [
        ProvidedValue {
            field: rows[0].id,
            value: ACCOUNT,
        },
        ProvidedValue {
            field: rows[1].id,
            value: TOKEN,
        },
    ]
}

#[test]
fn a_declared_request_is_pending_for_its_recipient_with_its_fields_in_order() {
    let mut colony = colony();
    let request = declare_in(&mut colony, 1);
    assert_eq!(pending_ids(&mut colony, RECIPIENT), vec![request]);
    assert!(pending_ids(&mut colony, SOMEONE).is_empty());

    let view = view(&mut colony);
    let facts = view.facts().unwrap();
    let reader = view.store_snapshot();
    let row = requests(facts, Some(RECIPIENT)).remove(0);
    assert_eq!(
        read_text(reader, row.label).unwrap(),
        "Synthetic cloud token"
    );
    assert_eq!(row.requester, REQUESTER);
    assert_eq!(row.destination, colony.collection.handle());
    let rows = fields(facts, request);
    let shown: Vec<_> = rows
        .iter()
        .map(|row| {
            (
                read_text(reader, row.name).unwrap(),
                row.kind(),
                row.required,
            )
        })
        .collect();
    assert_eq!(
        shown,
        vec![
            ("Account".to_owned(), Some(FieldKind::Username), false),
            ("API token".to_owned(), Some(FieldKind::CustomSecret), true),
            ("Console URL".to_owned(), Some(FieldKind::Url), false),
        ]
    );
    assert_eq!(
        rows.iter().map(|row| row.ordinal).collect::<Vec<_>>(),
        vec![0, 1, 2]
    );
}

#[test]
fn saving_creates_one_item_with_requested_and_added_fields_and_a_retry_reuses_it() {
    let mut colony = colony();
    let request = declare_in(&mut colony, 1);
    let rows = field_ids(&mut colony, request);
    let values = full_values(&rows);
    let added = [AddedField {
        name: "Project id",
        kind: FieldKind::CustomText,
        value: EXTRA,
    }];
    let first = save(&mut colony, request, &values, &added).unwrap();
    assert!(!first.reused);
    assert_eq!(first.items.len(), 1);
    let item = first.items[0];
    assert!(pending_ids(&mut colony, RECIPIENT).is_empty());
    assert_eq!(item_count(&mut colony), 1);

    let view = view(&mut colony);
    let facts = view.facts().unwrap();
    assert_eq!(fulfilments(facts, request), vec![item]);
    let label = crate::item::rows(facts)
        .into_iter()
        .find(|row| row.id == item)
        .unwrap()
        .name;
    assert_eq!(
        read_text(view.store_snapshot(), label).unwrap(),
        "Synthetic cloud token"
    );
    let opened = crate::item::open(view.store_snapshot().clone(), facts, item, &colony.a)
        .unwrap()
        .remove(0);
    let mut seen: Vec<(u64, Id, bool, String, String)> = find!(
        (ordinal: u64, role: Id, concealed: bool, name: crate::item::PrivateText,
            value: crate::item::PrivateText),
        pattern!(opened.facts(), [{ field_role: ?role, field_ordinal: ?ordinal,
            field_concealed: ?concealed, private_name: ?name, field_text: ?value }]))
    .map(|(ordinal, role, concealed, name, value)| {
        let name = String::from_utf8(opened.open_child(name).unwrap().bytes.to_vec()).unwrap();
        let value = String::from_utf8(opened.open_child(value).unwrap().bytes.to_vec()).unwrap();
        (ordinal, role, concealed, name, value)
    })
    .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (0, ROLE_USERNAME, false, "Account".into(), ACCOUNT.into()),
            (1, ROLE_CUSTOM, true, "API token".into(), TOKEN.into()),
            (2, ROLE_CUSTOM, false, "Project id".into(), EXTRA.into()),
        ]
    );
    drop(view);

    // A retry, even with other values, writes nothing and returns the item.
    let other = [ProvidedValue {
        field: rows[1].id,
        value: "SYNTHETIC-PRIVATE-other",
    }];
    let again = save(&mut colony, request, &other, &[]).unwrap();
    assert_eq!(
        again,
        Fulfilment {
            items: vec![item],
            reused: true,
            delivered: 0,
        }
    );
    assert_eq!(item_count(&mut colony), 1);
}

#[test]
fn missing_required_unknown_or_repeated_values_write_nothing() {
    let mut colony = colony();
    let request = declare_in(&mut colony, 1);
    let rows = field_ids(&mut colony, request);
    let only_optional = [ProvidedValue {
        field: rows[0].id,
        value: ACCOUNT,
    }];
    let error = save(&mut colony, request, &only_optional, &[]).unwrap_err();
    assert!(format!("{error:#}").contains("required field \"API token\""));
    let empty_required = [ProvidedValue {
        field: rows[1].id,
        value: "",
    }];
    assert!(save(&mut colony, request, &empty_required, &[]).is_err());
    let unknown = [
        ProvidedValue {
            field: rows[1].id,
            value: TOKEN,
        },
        ProvidedValue {
            field: SOMEONE,
            value: EXTRA,
        },
    ];
    assert!(save(&mut colony, request, &unknown, &[]).is_err());
    let repeated = [
        ProvidedValue {
            field: rows[1].id,
            value: TOKEN,
        },
        ProvidedValue {
            field: rows[1].id,
            value: EXTRA,
        },
    ];
    assert!(save(&mut colony, request, &repeated, &[]).is_err());
    let not_custom = [AddedField {
        name: "Another password",
        kind: FieldKind::Password,
        value: EXTRA,
    }];
    let values = full_values(&rows);
    assert!(save(&mut colony, request, &values, &not_custom).is_err());
    for error in [
        save(&mut colony, request, &unknown, &[]).unwrap_err(),
        save(&mut colony, request, &repeated, &[]).unwrap_err(),
    ] {
        let text = format!("{error:#}");
        assert!(!text.contains(TOKEN) && !text.contains(EXTRA), "{text}");
    }
    assert_eq!(item_count(&mut colony), 0);
    assert_eq!(pending_ids(&mut colony, RECIPIENT), vec![request]);
}

#[test]
fn a_dismissed_request_stays_pending_and_a_decline_is_durable() {
    let mut colony = colony();
    let dismissed = declare_in(&mut colony, 1);
    let declined_request = declare_in(&mut colony, 2);
    assert_ne!(dismissed, declined_request);
    // Dismissing is the app closing its form: nothing is written.
    decline(&mut colony, declined_request).unwrap();
    decline(&mut colony, declined_request).unwrap();
    assert_eq!(pending_ids(&mut colony, RECIPIENT), vec![dismissed]);
    {
        let view = view(&mut colony);
        assert!(declined(view.facts().unwrap(), declined_request));
        assert!(!declined(view.facts().unwrap(), dismissed));
    }
    let rows = field_ids(&mut colony, declined_request);
    let values = full_values(&rows);
    let error = save(&mut colony, declined_request, &values, &[]).unwrap_err();
    assert!(format!("{error:#}").contains("declined"));
    assert_eq!(item_count(&mut colony), 0);

    let rows = field_ids(&mut colony, dismissed);
    let values = full_values(&rows);
    save(&mut colony, dismissed, &values, &[]).unwrap();
    let error = decline(&mut colony, dismissed).unwrap_err();
    assert!(format!("{error:#}").contains("already fulfilled"));
}

#[test]
fn a_request_for_another_destination_is_neither_pending_here_nor_saved_here() {
    let mut colony = colony();
    let elsewhere = CollectionHandle::new([9; 32]);
    let (request, fragment) = declare(
        elsewhere,
        RequestInput {
            label: "Synthetic misplaced",
            reason: "Copied into the wrong collection.",
            requester: REQUESTER,
            recipient: RECIPIENT,
            workspace: None,
            fields: &FIELDS,
            created_at: at(3),
        },
    )
    .unwrap();
    let collection = colony.collection;
    colony
        .store
        .commit(collection.source(), &colony.a, fragment)
        .unwrap();
    assert!(pending_ids(&mut colony, RECIPIENT).is_empty());
    let rows = field_ids(&mut colony, request);
    let values = full_values(&rows);
    let error = save(&mut colony, request, &values, &[]).unwrap_err();
    assert!(format!("{error:#}").contains("another destination"));
    assert!(decline(&mut colony, request).is_err());
    assert_eq!(item_count(&mut colony), 0);
}

#[test]
fn no_entered_value_appears_in_plaintext_anywhere_in_the_store() {
    let mut colony = colony();
    let request = declare_in(&mut colony, 1);
    let rows = field_ids(&mut colony, request);
    let values = full_values(&rows);
    let added = [AddedField {
        name: "Project id",
        kind: FieldKind::CustomSecret,
        value: EXTRA,
    }];
    let saved = save(&mut colony, request, &values, &added).unwrap();
    let snapshot = colony.store.snapshot().unwrap();
    let mut scanned = 0usize;
    for info in snapshot.blobs() {
        let info = info.unwrap();
        let bytes: anybytes::Bytes = snapshot
            .get::<anybytes::Bytes, UnknownBlob>(info.handle)
            .unwrap();
        for value in [TOKEN, ACCOUNT, EXTRA] {
            assert!(
                !bytes
                    .windows(value.len())
                    .any(|window| window == value.as_bytes()),
                "a stored blob holds an entered value in plaintext"
            );
        }
        scanned += 1;
    }
    assert!(scanned > 0);
    // Public names are visible: the check above would have seen a value.
    let names_seen = snapshot.blobs().any(|info| {
        let bytes: anybytes::Bytes = snapshot
            .get::<anybytes::Bytes, UnknownBlob>(info.unwrap().handle)
            .unwrap();
        bytes.windows(9).any(|window| window == b"API token")
    });
    assert!(names_seen, "the scan reads the bytes it claims to scan");
    assert_eq!(saved.items.len(), 1);
}

#[test]
fn a_save_against_a_stale_form_writes_nothing() {
    let mut colony = colony();
    let request = declare_in(&mut colony, 1);
    let rows = field_ids(&mut colony, request);
    let shown: Vec<Id> = rows.iter().map(|row| row.id).collect();
    let values = full_values(&rows);
    let reordered = [shown[1], shown[0], shown[2]];
    for stale in [&shown[..2], &reordered[..], &[]] {
        let error = save_as_shown(&mut colony, request, stale, &values, &[]).unwrap_err();
        assert!(format!("{error:#}").contains("no longer has the fields"));
    }
    // Facts added to a field after the form was shown: its id stays, but it
    // now reads as two rows, and the save refuses rather than pick one.
    let renamed = entity! { ExclusiveId::force_ref(&shown[1]) @
        metadata::name: "Other token".to_owned(),
    };
    let collection = colony.collection;
    colony
        .store
        .commit(collection.source(), &colony.a, renamed)
        .unwrap();
    let error = save_as_shown(&mut colony, request, &shown, &values, &[]).unwrap_err();
    assert!(format!("{error:#}").contains("no longer has the fields"));
    assert_eq!(item_count(&mut colony), 0);
    assert_eq!(pending_ids(&mut colony, RECIPIENT), vec![request]);
}

#[test]
fn a_request_for_another_workspace_is_refused_and_one_naming_none_is_not() {
    const HERE: Id = id_hex!("44444444444444444444444444444444");
    const THERE: Id = id_hex!("55555555555555555555555555555555");
    let mut colony = colony();
    let bound = declare_for(&mut colony, 1, Some(HERE));
    let rows = field_ids(&mut colony, bound);
    let shown: Vec<Id> = rows.iter().map(|row| row.id).collect();
    let values = full_values(&rows);
    for selected in [None, Some(THERE)] {
        let error = save_in(&mut colony, selected, bound, &shown, &values, &[]).unwrap_err();
        assert!(format!("{error:#}").contains("another workspace"));
    }
    assert_eq!(item_count(&mut colony), 0);
    save_in(&mut colony, Some(HERE), bound, &shown, &values, &[]).unwrap();
    // A request declared without a workspace saves under any selection.
    let unbound = declare_for(&mut colony, 2, None);
    let rows = field_ids(&mut colony, unbound);
    let shown: Vec<Id> = rows.iter().map(|row| row.id).collect();
    let values = full_values(&rows);
    save_in(&mut colony, Some(THERE), unbound, &shown, &values, &[]).unwrap();
    assert_eq!(item_count(&mut colony), 2);
}

#[test]
fn saving_protected_creates_one_user_protected_item_preserves_layout_and_reuses_on_retry() {
    const PASSPHRASE: &str = "SYNTHETIC-PRIVATE-request-passphrase";
    let mut colony = colony();
    let request = declare_in(&mut colony, 1);
    let rows = field_ids(&mut colony, request);
    let shown: Vec<Id> = rows.iter().map(|f| f.id).collect();
    let values = full_values(&rows);
    let added = [AddedField {
        name: "Project id",
        kind: FieldKind::CustomText,
        value: EXTRA,
    }];
    let collection = colony.collection;
    let first = fulfil_request_protected(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        None,
        &shown,
        &values,
        &added,
        Some(RECIPIENT),
        at(5),
        Protection {
            password: PASSPHRASE.as_bytes(),
            device: None,
        },
    )
    .unwrap();
    assert!(!first.reused);
    assert_eq!(first.delivered, 0);
    assert_eq!(first.items.len(), 1);
    let item = first.items[0];
    assert!(pending_ids(&mut colony, RECIPIENT).is_empty());
    assert_eq!(item_count(&mut colony), 1);

    // No colony node key can open the item; only the passphrase unlocks it.
    let view = view(&mut colony);
    let facts = view.facts().unwrap();
    assert_eq!(fulfilments(facts, request), vec![item]);
    assert!(
        crate::item::open(view.store_snapshot().clone(), facts, item, &colony.a).is_err(),
        "protected request fulfilment must not create a node-key envelope"
    );
    let access = protected::prepare_access(
        view.store_snapshot(),
        facts,
        collection.handle(),
        item,
        None,
        Purpose::OpenFacts,
    )
    .unwrap()
    .expect("protected envelope present");
    assert!(access.unlock_password(b"wrong passphrase").is_err());
    let unlocked = access.unlock_password(PASSPHRASE.as_bytes()).unwrap();
    let opened = unlocked
        .open_item(view.store_snapshot().clone(), &access)
        .unwrap();
    let mut seen: Vec<(u64, Id, bool, String, String)> = find!(
        (ordinal: u64, role: Id, concealed: bool, name: crate::item::PrivateText,
            value: crate::item::PrivateText),
        pattern!(opened.facts(), [{ field_role: ?role, field_ordinal: ?ordinal,
            field_concealed: ?concealed, private_name: ?name, field_text: ?value }]))
    .map(|(ordinal, role, concealed, name, value)| {
        let name = String::from_utf8(opened.open_child(name).unwrap().bytes.to_vec()).unwrap();
        let value = String::from_utf8(opened.open_child(value).unwrap().bytes.to_vec()).unwrap();
        (ordinal, role, concealed, name, value)
    })
    .collect();
    seen.sort();
    assert_eq!(
        seen,
        vec![
            (0, ROLE_USERNAME, false, "Account".into(), ACCOUNT.into()),
            (1, ROLE_CUSTOM, true, "API token".into(), TOKEN.into()),
            (2, ROLE_CUSTOM, false, "Project id".into(), EXTRA.into()),
        ]
    );
    drop(view);

    // Neither entered values nor the passphrase appear in plaintext in any blob.
    let snapshot = colony.store.snapshot().unwrap();
    for info in snapshot.blobs() {
        let bytes: anybytes::Bytes = snapshot
            .get::<anybytes::Bytes, UnknownBlob>(info.unwrap().handle)
            .unwrap();
        for secret in [TOKEN, ACCOUNT, EXTRA, PASSPHRASE] {
            assert!(
                !bytes
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes()),
                "protected request fulfilment leaked plaintext into a stored blob"
            );
        }
    }

    // Retry reuses the existing item without writing a second one.
    let again = fulfil_request_protected(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        None,
        &shown,
        &values,
        &[],
        Some(RECIPIENT),
        at(6),
        Protection {
            password: b"other passphrase",
            device: None,
        },
    )
    .unwrap();
    assert_eq!(
        again,
        Fulfilment {
            items: vec![item],
            reused: true,
            delivered: 0,
        }
    );
    assert_eq!(item_count(&mut colony), 1);
}

#[test]
fn protected_save_enforces_workspace_stale_fields_declined_and_password_bounds_without_writing() {
    const HERE: Id = id_hex!("44444444444444444444444444444444");
    const THERE: Id = id_hex!("55555555555555555555555555555555");
    let mut colony = colony();
    let request = declare_for(&mut colony, 1, Some(HERE));
    let rows = field_ids(&mut colony, request);
    let shown: Vec<Id> = rows.iter().map(|f| f.id).collect();
    let values = full_values(&rows);
    let collection = colony.collection;
    let valid_protection = Protection {
        password: b"SYNTHETIC-PRIVATE-pass",
        device: None,
    };

    // Wrong workspace refused.
    assert!(fulfil_request_protected(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        Some(THERE),
        &shown,
        &values,
        &[],
        Some(RECIPIENT),
        at(5),
        valid_protection,
    )
    .is_err());

    // Stale field list refused.
    assert!(fulfil_request_protected(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        Some(HERE),
        &shown[..1],
        &values,
        &[],
        Some(RECIPIENT),
        at(5),
        Protection {
            password: b"SYNTHETIC-PRIVATE-pass",
            device: None,
        },
    )
    .is_err());

    // Empty password refused without writing anything.
    assert!(fulfil_request_protected(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        Some(HERE),
        &shown,
        &values,
        &[],
        Some(RECIPIENT),
        at(5),
        Protection {
            password: b"",
            device: None,
        },
    )
    .is_err());
    assert_eq!(item_count(&mut colony), 0);
    assert_eq!(pending_ids(&mut colony, RECIPIENT), vec![request]);

    // Declined request refused.
    decline(&mut colony, request).unwrap();
    assert!(fulfil_request_protected(
        &mut colony.store,
        &colony.a,
        collection,
        observe(collection, &colony.a),
        request,
        Some(HERE),
        &shown,
        &values,
        &[],
        Some(RECIPIENT),
        at(6),
        Protection {
            password: b"SYNTHETIC-PRIVATE-pass",
            device: None,
        },
    )
    .is_err());
    assert_eq!(item_count(&mut colony), 0);
}

#[test]
fn concurrent_saves_on_two_hosts_keep_both_fulfilling_items_visible() {
    use triblespace::core::blob::Blob;
    use triblespace::core::collection::{CollectionRead, CollectionStore};
    use triblespace::core::repo::BlobStorePut;

    const PASSPHRASE: &str = "SYNTHETIC-PRIVATE-host-b-passphrase";
    let host_a = SigningKey::from_bytes(&[131; 32]);
    let host_b = SigningKey::from_bytes(&[132; 32]);
    let quorum =
        AdmissionPolicy::quorum([host_a.verifying_key(), host_b.verifying_key()], 1, None).unwrap();
    let policy = CollectionPolicy::new(quorum.clone(), quorum);

    let mut store_a = MemoryRepo::for_host(host_a.verifying_key());
    let collection = SecretsCollection::register(&mut store_a, "two-host fixture", policy).unwrap();
    let request = declare_request(
        &mut store_a,
        &host_a,
        collection,
        RequestInput {
            label: "Synthetic shared request",
            reason: "Two hosts answer before syncing.",
            requester: REQUESTER,
            recipient: RECIPIENT,
            workspace: None,
            fields: &FIELDS,
            created_at: at(1),
        },
    )
    .unwrap();

    // Sync the declared request from Host A to Host B before either host saves.
    let copy_all = |from: &mut MemoryRepo, to: &mut MemoryRepo| {
        let snap = from.snapshot().unwrap();
        for info in snap.blobs() {
            let handle = info.unwrap().handle;
            let blob = snap.get::<Blob<UnknownBlob>, UnknownBlob>(handle).unwrap();
            to.put::<UnknownBlob, _>(blob).unwrap();
        }
        for record in snap.records().unwrap() {
            to.insert(record.unwrap()).unwrap();
        }
    };
    let mut store_b = MemoryRepo::for_host(host_b.verifying_key());
    copy_all(&mut store_a, &mut store_b);

    let rows = {
        let snap = observe(collection, &host_a)(&mut store_a).unwrap();
        fields(snap.facts().unwrap(), request)
    };
    let shown: Vec<Id> = rows.iter().map(|f| f.id).collect();
    let values_a = full_values(&rows);
    let values_b = [ProvidedValue {
        field: rows[1].id,
        value: "SYNTHETIC-PRIVATE-host-b-token",
    }];

    // Host A saves in colony; Host B independently saves user-protected.
    let saved_a = fulfil_request_in_colony(
        &mut store_a,
        &host_a,
        collection,
        observe(collection, &host_a),
        request,
        None,
        &shown,
        &values_a,
        &[],
        Some(RECIPIENT),
        at(5),
        now(),
    )
    .unwrap();
    let saved_b = fulfil_request_protected(
        &mut store_b,
        &host_b,
        collection,
        observe(collection, &host_b),
        request,
        None,
        &shown,
        &values_b,
        &[],
        Some(RECIPIENT),
        at(6),
        Protection {
            password: PASSPHRASE.as_bytes(),
            device: None,
        },
    )
    .unwrap();
    assert_eq!(saved_a.items.len(), 1);
    assert_eq!(saved_b.items.len(), 1);
    let item_a = saved_a.items[0];
    let item_b = saved_b.items[0];
    assert_ne!(item_a, item_b);

    // Bidirectional sync: both hosts now see both fulfilling items.
    copy_all(&mut store_b, &mut store_a);
    copy_all(&mut store_a, &mut store_b);
    let mut expected = vec![item_a, item_b];
    expected.sort();

    let view_a = observe(collection, &host_a)(&mut store_a).unwrap();
    let facts_a = view_a.facts().unwrap();
    assert_eq!(fulfilments(facts_a, request), expected);
    assert!(pending(facts_a, collection.handle(), RECIPIENT).is_empty());

    // Host A can open its colony item directly, and Host B's item only via passphrase.
    assert!(crate::item::open(view_a.store_snapshot().clone(), facts_a, item_a, &host_a).is_ok());
    assert!(crate::item::open(view_a.store_snapshot().clone(), facts_a, item_b, &host_a).is_err());
    let access_b = protected::prepare_access(
        view_a.store_snapshot(),
        facts_a,
        collection.handle(),
        item_b,
        None,
        Purpose::OpenFacts,
    )
    .unwrap()
    .expect("host B protected envelope synced");
    let unlocked_b = access_b.unlock_password(PASSPHRASE.as_bytes()).unwrap();
    let opened_b = unlocked_b
        .open_item(view_a.store_snapshot().clone(), &access_b)
        .unwrap();
    let recovered_b: Vec<String> = find!(
        value: crate::item::PrivateText,
        pattern!(opened_b.facts(), [{ field_text: ?value }])
    )
    .map(|v| String::from_utf8(opened_b.open_child(v).unwrap().bytes.to_vec()).unwrap())
    .collect();
    assert_eq!(
        recovered_b,
        vec!["SYNTHETIC-PRIVATE-host-b-token".to_owned()]
    );
    drop(view_a);

    // Retrying on the merged store writes nothing and reports both items.
    let retry = fulfil_request_protected(
        &mut store_a,
        &host_a,
        collection,
        observe(collection, &host_a),
        request,
        None,
        &shown,
        &values_a,
        &[],
        Some(RECIPIENT),
        at(7),
        Protection {
            password: b"unused",
            device: None,
        },
    )
    .unwrap();
    assert_eq!(
        retry,
        Fulfilment {
            items: expected,
            reused: true,
            delivered: 0,
        }
    );
}
