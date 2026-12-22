//! Selected frontend contracts with scratch storage only: no device, model,
//! account, service or live pile is involved.
use crate::out::Out;
use crate::schemas::{config::config, workspace as attrs};
use crate::storage::Storage;
use clap::Parser;
use std::collections::BTreeMap;
use triblespace::core::collection::{Collection, CollectionHandle, CollectionStoreExt};
use triblespace::core::metadata;
use triblespace::core::repo::SnapshotSource;
use triblespace::prelude::*;

struct Fixture {
    directory: tempfile::TempDir,
    storage: Storage,
    revision: Id,
    roots: BTreeMap<Id, CollectionHandle>,
    siblings: BTreeMap<Id, CollectionHandle>,
}

impl Fixture {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        let pile = directory.path().join("node.pile");
        let key = directory.path().join("node.key");
        std::fs::File::create(&pile).unwrap();
        crate::storage::initialize_signer(&pile, Some(&key)).unwrap();
        let storage = Storage::new(pile, Some(key));
        let revision = genid();
        let mut roots = BTreeMap::new();
        let mut siblings = BTreeMap::new();
        storage
            .with_pile(|pile, signer| {
                let policy = crate::collection_names::private_policy(signer.verifying_key());
                let mut routes = Fragment::empty();
                for role in [
                    crate::schemas::body::DEFAULT_SCOPE_ID,
                    crate::schemas::relations::DEFAULT_SCOPE_ID,
                ] {
                    let selected = pile
                        .collection(&format!("selected {role:X}"), policy.clone())?
                        .handle();
                    let sibling = pile
                        .collection(&format!("sibling {role:X}"), policy.clone())?
                        .handle();
                    roots.insert(role, selected);
                    siblings.insert(role, sibling);
                    routes += entity! { config::anchor: role, config::selects: selected };
                }
                let config = pile.collection(crate::config::COLLECTION_NAME, policy)?;
                pile.commit(
                    config,
                    signer,
                    entity! { &revision @
                        metadata::tag: attrs::WORKSPACE, config::anchor: genid().id,
                        attrs::enrolled: true, metadata::name: "Selected data",
                        attrs::workspace_route*: routes,
                    },
                )?;
                Ok(())
            })
            .unwrap();
        Self {
            directory,
            storage,
            revision: revision.id,
            roots,
            siblings,
        }
    }

    fn args(&self, binary: &str, command: &[&str]) -> Vec<String> {
        let mut args = vec![
            binary.to_owned(),
            "--pile".into(),
            self.storage.path().display().to_string(),
            "--key".into(),
            self.storage.key_path().unwrap().display().to_string(),
            "--workspace".into(),
            format!("{:X}", self.revision),
        ];
        args.extend(command.iter().map(|arg| (*arg).to_owned()));
        args
    }

    fn facts(&self, root: CollectionHandle) -> TribleSet {
        self.storage
            .with_pile(|pile, _| {
                let snapshot = pile.snapshot()?;
                let collection = Collection::<blobencodings::SimpleArchive>::open(&snapshot, root)?;
                Ok(snapshot.collection(collection)?.view()?)
            })
            .unwrap()
    }
}

#[test]
fn body_intent_publication_uses_only_the_requested_root() {
    use crate::mcp::Faculty;
    let fixture = Fixture::new();
    let selected = super::WorkspaceArgs {
        workspace: Some(fixture.revision),
    }
    .storage(
        fixture.storage.path().to_owned(),
        fixture.storage.key_path().map(ToOwned::to_owned),
    )
    .unwrap();
    let args = serde_json::to_vec(&serde_json::json!({
        "text": "look toward the light",
    }))
    .unwrap();
    crate::body::mcp::Body::with_storage(selected)
        .call("body_intent_set", args.into(), &mut Out::new(&mut |_| Ok(())))
        .unwrap();
    let role = crate::schemas::body::DEFAULT_SCOPE_ID;
    assert!(!fixture.facts(fixture.roots[&role]).is_empty());
    assert!(fixture.facts(fixture.siblings[&role]).is_empty());
}

#[test]
fn linkedin_local_import_routes_relations_without_an_account_or_network() {
    use crate::mcp::Faculty;
    let fixture = Fixture::new();
    let selected = super::WorkspaceArgs {
        workspace: Some(fixture.revision),
    }
    .storage(
        fixture.storage.path().to_owned(),
        fixture.storage.key_path().map(ToOwned::to_owned),
    )
    .unwrap();
    let adapter = crate::linkedin::mcp::LinkedIn::with_storage(selected);
    let args = serde_json::to_vec(&serde_json::json!({
        "connections": [{
            "first_name": "Ada",
            "last_name": "Example",
            "profile_url": "https://www.linkedin.com/in/synthetic-fixture"
        }]
    }))
    .unwrap();
    adapter
        .call("linkedin_import", args.into(), &mut Out::new(&mut |_| Ok(())))
        .unwrap();
    let role = crate::schemas::relations::DEFAULT_SCOPE_ID;
    assert!(!fixture.facts(fixture.roots[&role]).is_empty());
    assert!(fixture.facts(fixture.siblings[&role]).is_empty());
}
