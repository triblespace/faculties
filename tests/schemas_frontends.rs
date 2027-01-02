//! The typed Schemas reader remains available without the guest MCP tools.

use std::fs::File;
use std::path::PathBuf;

use faculties::schema_catalog::{SchemasEntry, Store};
use faculties::schemas::atlas::DEFAULT_SCOPE_ID;
use faculties::storage::{initialize_signer, publish_fragment};
use triblespace::core::metadata;
use triblespace::prelude::blobencodings::UTF8String;
use triblespace::prelude::*;

fn fixture() -> (tempfile::TempDir, PathBuf, PathBuf, SchemasEntry) {
    let directory = tempfile::tempdir().unwrap();
    let pile = directory.path().join("atlas.pile");
    let key = directory.path().join("atlas.key");
    File::create(&pile).unwrap();
    initialize_signer(&pile, Some(&key)).unwrap();
    let id = fucid();
    let tag = fucid();
    let member = fucid();
    let mut fragment = Fragment::empty();
    let names = ["Beta", "Alpha"].map(|name| fragment.put::<UTF8String, _>(name.to_owned()));
    let descriptions = ["Second description", "First description"]
        .map(|description| fragment.put::<UTF8String, _>(description.to_owned()));
    let modules = ["crate::beta", "crate::alpha"]
        .map(|module| fragment.put::<UTF8String, _>(module.to_owned()));
    fragment += entity! { &id @
        metadata::name*: names,
        metadata::description*: descriptions,
        metadata::source_module*: modules,
        metadata::tag: &tag,
    };
    fragment += entity! { &member @ metadata::tag: &id };
    publish_fragment(&pile, Some(&key), DEFAULT_SCOPE_ID, fragment).unwrap();
    let expected = SchemasEntry {
        id: id.id,
        names: vec!["Alpha".into(), "Beta".into()],
        descriptions: vec!["First description".into(), "Second description".into()],
        source_modules: vec!["crate::alpha".into(), "crate::beta".into()],
        tags: vec![tag.id],
        members: vec![member.id],
    };
    (directory, pile, key, expected)
}

#[test]
fn direct_store_reads_owned_variants_and_refreshes_between_operations() {
    let (_directory, pile, key, expected) = fixture();
    let store = Store::open(&pile, Some(&key)).unwrap();
    let before = store.list().unwrap().value;
    assert_eq!(before, [expected.clone()]);
    assert_eq!(
        store.show(&format!("  {:X}  ", expected.id)).unwrap().value,
        expected
    );
    assert!(store
        .show("")
        .unwrap_err()
        .to_string()
        .contains("prefix is empty"));
    assert!(store
        .show("not-an-id")
        .unwrap_err()
        .to_string()
        .contains("no id matches"));

    let mut addition = Fragment::empty();
    let name = addition.put::<UTF8String, _>("Gamma".to_owned());
    addition += entity! { ExclusiveId::force_ref(&expected.id) @ metadata::name: name };
    publish_fragment(&pile, Some(&key), DEFAULT_SCOPE_ID, addition).unwrap();
    let mut after = expected.clone();
    after.names.push("Gamma".into());
    assert_eq!(
        store.show(&format!("{:x}", expected.id)).unwrap().value,
        after
    );
    assert_eq!(
        before,
        [expected],
        "the earlier returned observation did not change"
    );
    store.close().unwrap();
}
