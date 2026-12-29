//! A ceiling on the node's ordinary workspace authority. No bearer material.
//! Use collection identities, since workspace labels and revision ids are local.
use super::declaration::Declaration;
use crate::storage::Storage;
use anyhow::{bail, ensure, Result};
use std::collections::BTreeSet;
use triblespace::core::collection::CollectionHandle;
use triblespace::core::repo::{BlobStoreGet, SnapshotSource};

pub use crate::schemas::spawn::Rights;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Access {
    pub writable: bool,
    pub delegate: bool,
}

impl Rights {
    pub(super) fn resolve(
        storage: &Storage,
        actions: Option<&[String]>,
        additional: std::collections::BTreeMap<String, Vec<String>>,
    ) -> Result<Option<Self>> {
        let Some(actions) = actions else {
            ensure!(
                additional.is_empty(),
                "additional rights require explicit primary rights"
            );
            return Ok(None);
        };
        let mut rights = Self::requested(storage, actions)?;
        if !additional.is_empty() {
            ensure!(
                storage.run_scope().is_none(),
                "a run cannot delegate another connection's workspace"
            );
            ensure!(
                rights
                    .access(storage.collection_routes().unwrap())
                    .is_some(),
                "additional rights require primary read"
            );
            storage.with_authored(|writer, _| {
                let config = writer.key().id().config_handle()?;
                let snapshot = writer.store().snapshot()?;
                let facts = crate::workspace::config_at(&snapshot, config)?;
                for (id, actions) in additional {
                    let revision = triblespace::core::id::Id::from_hex(&id)
                        .ok_or_else(|| anyhow::anyhow!("invalid workspace id"))?;
                    let other = match crate::workspace::project_destination(&facts, revision)? {
                        Some(root) => Self::requested_roots([root], &actions)?,
                        None => {
                            let ws =
                                crate::workspace::resolve_revision(&facts, revision, |label| {
                                    let text: triblespace::prelude::View<str> =
                                        BlobStoreGet::get(&snapshot, label)?;
                                    Ok(text.to_string())
                                })?
                                .ok_or_else(|| anyhow::anyhow!("workspace is absent"))?;
                            Self::requested_roots(ws.routes.values().copied(), &actions)?
                        }
                    };
                    ensure!(
                        rights.read.is_disjoint(&other.read),
                        "overlapping workspaces cannot have separate rights"
                    );
                    rights.read.extend(other.read);
                    rights.write.extend(other.write);
                    rights.delegate.extend(other.delegate);
                }
                Ok(())
            })?;
        }
        Ok(Some(rights))
    }

    pub fn requested(storage: &Storage, actions: &[String]) -> Result<Self> {
        let routes = storage
            .collection_routes()
            .ok_or_else(|| anyhow::anyhow!("rights require an explicit workspace"))?;
        Self::requested_roots(routes.values().copied(), actions)
    }

    fn requested_roots(
        roots: impl IntoIterator<Item = CollectionHandle> + Clone,
        actions: &[String],
    ) -> Result<Self> {
        let mut rights = Self::default();
        for action in actions {
            match action.as_str() {
                "read" => &mut rights.read,
                "write" => &mut rights.write,
                "delegate" => &mut rights.delegate,
                _ => bail!("unknown workspace right {action:?}"),
            }
            .extend(roots.clone());
        }
        rights.validate()?;
        Ok(rights)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.write.is_subset(&self.read) && self.delegate.is_subset(&self.write),
            "workspace write requires read, and delegating a declaration requires write"
        );
        Ok(())
    }

    pub fn access(&self, routes: &crate::storage::CollectionRoutes) -> Option<Access> {
        if routes.is_empty() || !routes.values().all(|h| self.read.contains(h)) {
            return None;
        }
        Some(Access {
            writable: routes.values().all(|h| self.write.contains(h)),
            delegate: routes.values().all(|h| self.delegate.contains(h)),
        })
    }

    fn subset_of(&self, other: &Self) -> bool {
        self.read.is_subset(&other.read)
            && self.write.is_subset(&other.write)
            && self.delegate.is_subset(&other.delegate)
    }

    pub(crate) fn inherit(request: Option<Self>, heads: &[Declaration]) -> Result<Option<Self>> {
        let mut rights = request;
        if rights.is_none() && heads.len() > 1 && heads.iter().any(|h| h.rights.is_some()) {
            bail!("resolve concurrent workspace rights explicitly");
        }
        for previous in heads.iter().filter_map(|h| h.rights.as_ref()) {
            match &rights {
                Some(r) => ensure!(
                    r.subset_of(previous),
                    "redeclaration would expand workspace rights"
                ),
                None => rights = Some(previous.clone()),
            }
        }
        Ok(rights)
    }

    pub fn check_node(&self, storage: &Storage) -> Result<()> {
        self.validate()?;
        if let Some((_, _, writable)) = storage.run_scope() {
            ensure!(
                writable && self.subset_of(&Self::primary(storage)?),
                "caller cannot delegate requested workspace rights"
            );
        }
        storage.with_authored(|writer, _| {
            let node = writer.key().id();
            let snapshot = writer.store().snapshot()?;
            for &root in &self.read {
                crate::collection_names::open_workspace_read_as(&snapshot, &node, root)?;
                if self.write.contains(&root) {
                    crate::collection_names::open_workspace_write_as(&snapshot, &node, root)?;
                }
            }
            Ok(())
        })
    }
}

/// Builtins with no declared effects are never presumed safe for restricted
/// sessions. In particular a read-like name may import mail or fetch a path.
pub fn allows_tool(writable: bool, delegate: bool, name: &str) -> bool {
    if writable && delegate {
        return true;
    }
    match name {
        "goals_list" | "goals_show" | "goals_priorities" | "goals_priority_pair"
        | "knowledge_list" | "knowledge_show"
        | "knowledge_search" | "memory_list" | "memory_meta" | "memory_raw" | "memory_search"
        | "memory_density" | "memory_check" | "message_list" | "message_inbox" | "message_show"
        | "zooid_show" | "zooid_list" | "relations_list" | "relations_show" | "code_show"
        | "code_find" | "code_uses" | "code_structure" | "code_arch" | "events_show" => true,
        "goals_add" | "goals_note" | "goals_move" | "memory_create" | "knowledge_create"
        | "message_ack" | "message_send" => writable,
        _ => false,
    }
}

impl Rights {
    /// Resolve omission *before* a move. An old declaration can use only
    /// the primary workspace and only if its actual publisher could do so.
    pub fn primary(storage: &Storage) -> Result<Self> {
        Self::requested(storage, &["read".into(), "write".into(), "delegate".into()])
    }

    /// Find a single signed publication of this placement. In particular,
    /// never pool a writer's declaration with someone else's additional
    /// may_write facts, or trust an archive::author annotation.
    pub fn for_placement(storage: &Storage, placement: &super::Placement) -> Result<Self> {
        use crate::schemas::spawn::DEFAULT_SCOPE_ID;
        use triblespace::core::collection::{
            CollectionRead, CollectionRecord, CollectionRecordSelector,
        };
        use triblespace::core::repo::{BlobStoreGet, KeyedCommitRead};
        use triblespace::prelude::*;
        let rights = match &placement.launch.rights {
            Some(r) => r.clone(),
            None => {
                let routes = storage
                    .collection_routes()
                    .ok_or_else(|| anyhow::anyhow!("no wake workspace"))?;
                let spawn = routes
                    .get(&DEFAULT_SCOPE_ID)
                    .ok_or_else(|| anyhow::anyhow!("no Spawn route"))?;
                ensure!(
                    routes.values().filter(|h| *h == spawn).count() == 1,
                    "legacy declaration on a shared root requires explicit rights before placement"
                );
                Self::primary(storage)?
            }
        };
        rights.validate()?;
        ensure!(
            storage
                .collection_routes()
                .and_then(|routes| rights.access(routes))
                .is_some(),
            "run has no READ for the complete wake workspace"
        );
        // The usual declaration has its own member. Try that handle first,
        // without opening every payload of a consolidated workspace. Scheduling
        // can also co-publish a declaration with other facts, so a miss is
        // never negative evidence. In either case check the actual publication.
        let preferred: CollectionHandle = super::operations::observe_scope(
            storage,
            DEFAULT_SCOPE_ID,
            "Spawn",
            |facts, reader, _| {
                let view = super::declaration::declared_view(facts, reader, placement.zooid);
                let [head] = view.heads.as_slice() else {
                    bail!("placement is no longer unique")
                };
                ensure!(
                    head.id == placement.declaration && head.launch()? == placement.launch,
                    "placement changed before authorization"
                );
                let (fragment, _) = super::declaration::declaration_fragment(
                    &super::declaration::DeclarationFacts {
                        zooid: placement.zooid,
                        place: head.single_place()?,
                        model_spec: placement.model_spec,
                        follows: head.follows.clone(),
                        launch: placement.launch.clone(),
                        cover: head.cover()?,
                        author: head.author.first().copied(),
                        declared_at: head.declared_at.first().copied(),
                        host_label: head.host_label.first().cloned(),
                        model_label: head.model_label.first().cloned(),
                        reason: head.reason.first().cloned(),
                        despawn: false,
                        report: None,
                    },
                );
                let blob: Blob<blobencodings::SimpleArchive> = fragment.facts().to_blob();
                Ok(blob.get_handle())
            },
        )?;
        let mut effective = rights.clone();
        storage.with_authored(|writer, runtime| {
            use crate::collection_names::{open_workspace_read_as, open_workspace_write_as};
            use crate::storage::NodeId;
            let node = writer.key().id();
            let source = storage.open_collection_read_as(
                writer.store(), DEFAULT_SCOPE_ID, &node, runtime,
            )?;
            let snapshot = writer.store().snapshot()?;
            let root = source.handle();
            let matches = |handle: CollectionHandle| {
                let Ok(facts) = BlobStoreGet::get::<TribleSet, _>(&snapshot, handle) else {
                    return false;
                };
                let id = placement.declaration;
                let kind = crate::schemas::spawn::KIND_DECLARATION;
                if !exists!(pattern!(&facts, [{ id @ triblespace::core::metadata::tag: kind }])) {
                    return false;
                }
                let head = super::declaration::declaration_view(&facts, &snapshot, id);
                head.zooid == [placement.zooid]
                    && head.single_place().ok() == node.place().map(|k| super::Place::Host(k.to_inline()))
                    && head.launch().as_ref().ok() == Some(&placement.launch)
                    && head.model_spec.iter().copied().eq(placement.model_spec)
            };
            let admitted = |signer: NodeId| {
                open_workspace_write_as(&snapshot, &signer, root).is_ok()
                    && rights.read.iter().all(|&h| {
                        open_workspace_read_as(&snapshot, &signer, h).is_ok()
                            && (!rights.write.contains(&h)
                                || open_workspace_write_as(&snapshot, &signer, h).is_ok())
                    })
            };
            let claims = snapshot.keyed_commits(root)?;
            let keyed = claims.iter().filter(|c| c.data().raw == preferred.raw)
                .chain(claims.iter().filter(|c| c.data().raw != preferred.raw))
                .any(|c| {
                    matches(c.data().transmute()) && c.verify(&snapshot).is_ok()
                        && BlobStoreGet::get(&snapshot, c.public_key()).is_ok_and(|public| {
                            admitted(NodeId::Keyed { public, place: None })
                        })
                });
            if !keyed {
                let selectors = BTreeSet::from([CollectionRecordSelector::Collection(root)]);
                let legacy = snapshot.select_records(&selectors)?.into_iter().any(|record| {
                    let CollectionRecord::Commit(c) = record else { return false };
                    matches(c.data().transmute()) && c.verify_strict().is_ok()
                        && ed25519_dalek::VerifyingKey::from_bytes(&c.public_key().raw)
                            .is_ok_and(|key| admitted(NodeId::Legacy(key)))
                });
                ensure!(legacy, "no single admitted node publication supports this declaration and its workspace rights");
            }
            effective.read.retain(|&h| open_workspace_read_as(&snapshot, &node, h).is_ok());
            effective.write.retain(|&h| {
                effective.read.contains(&h) && open_workspace_write_as(&snapshot, &node, h).is_ok()
            });
            effective.delegate.retain(|h| effective.write.contains(h));
            Ok(())
        })?;
        ensure!(
            storage
                .collection_routes()
                .and_then(|r| effective.access(r))
                .is_some(),
            "executing node cannot read wake workspace"
        );
        Ok(effective)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use triblespace::prelude::*;

    #[test]
    fn one_missing_root_is_not_a_complete_workspace() {
        let routes = [
            (*genid(), Inline::new([1; 32])),
            (*genid(), Inline::new([2; 32])),
        ]
        .into();
        let mut rights = Rights::default();
        rights.read.insert(Inline::new([1; 32]));
        assert_eq!(rights.access(&routes), None);
        rights.read.insert(Inline::new([2; 32]));
        rights.write.insert(Inline::new([1; 32]));
        assert_eq!(
            rights.access(&routes),
            Some(Access {
                writable: false,
                delegate: false
            })
        );
        rights.delegate.insert(Inline::new([2; 32]));
        assert!(rights.validate().is_err());
    }
}
