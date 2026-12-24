//! Reusable exact workspace resolution extracted from the app configuration.
//!
//! The caller supplies one frozen view of its node's private `config`
//! collection. These queries neither select a workspace for the caller nor
//! open a pile, load a key, read environment variables, or acquire payloads.
//! Labels are read through the caller so its observation can track successful
//! and failed blob reads. The result describes one requested binding, not a
//! catalog of the store. Frontends keep bootstrap and selection policy.

use std::collections::BTreeMap;

use anyhow::{bail, Context, Result};
use ed25519_dalek::VerifyingKey;
use triblespace::core::collection::{Collection, CollectionHandle, CollectionSnapshotExt};
use triblespace::core::metadata;
use triblespace::core::query::register::{maximal, ObservationOrder};
use triblespace::core::repo::StoreRead;
use triblespace::prelude::*;

use crate::schemas::{config::config, workspace as attrs};

/// One edit request / native-fact projection, not a catalog of the store.
/// `id` is the only request-facing ID. `anchor` exists for explicit edits.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Workspace {
    pub id: Id,
    pub anchor: Id,
    pub label: String,
    pub routes: BTreeMap<Id, CollectionHandle>,
}

impl Workspace {
    /// Prepare a new binding value without publishing or selecting it.
    pub fn new(label: impl Into<String>) -> Self {
        let anchor = genid().id;
        Self {
            id: anchor,
            anchor,
            label: label.into(),
            routes: BTreeMap::new(),
        }
    }
}

/// Resident-only configuration from the supplied node observation. An absent
/// descriptor means no configured workspaces, never permission to create it.
pub fn config_in<S: StoreRead>(snapshot: &S, signer: VerifyingKey) -> Result<TribleSet> {
    config_at(snapshot, crate::config::handle(signer))
}

/// [`config_in`] for the configuration collection at `handle`: the legacy one
/// a key names, or a switched node's keyed successor
/// ([`crate::storage::NodeId::config_handle`]).
pub fn config_at<S: StoreRead>(snapshot: &S, handle: CollectionHandle) -> Result<TribleSet> {
    if !snapshot.contains_blob(handle)? {
        return Ok(TribleSet::new());
    }
    let collection = Collection::<blobencodings::SimpleArchive>::open(snapshot, handle)
        .context("open existing workspace Config")?;
    snapshot
        .collection(collection)
        .context("observe resident workspace Config")?
        .view()
        .context("read resident workspace Config")
}

/// Resolve from exactly the supplied observation without acquisition, a
/// second snapshot, or reopening the caller's store.
pub fn resolve_in<S: StoreRead>(
    snapshot: &S,
    signer: VerifyingKey,
    revision: Id,
) -> Result<Option<Workspace>> {
    resolve_in_config(snapshot, crate::config::handle(signer), revision)
}

/// [`resolve_in`] in the configuration collection at `config`.
pub fn resolve_in_config<S: StoreRead>(
    snapshot: &S,
    config: CollectionHandle,
    revision: Id,
) -> Result<Option<Workspace>> {
    let facts = config_at(snapshot, config)?;
    resolve_revision(&facts, revision, |label| {
        let text: View<str> = snapshot.get(label)?;
        Ok(text.to_string())
    })
}

/// Exact current revision IDs, never a global or per-session selection.
/// Resolving each ID remains fallible: unavailable/conflicting bindings must
/// not silently disappear from discovery in favor of another workspace.
pub fn revision_ids(facts: &TribleSet) -> Vec<Id> {
    let order = ObservationOrder::new(facts, metadata::supersedes.id());
    let mut ids: Vec<Id> = find!(state: Id, and!(
        pattern!(facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
            attrs::enrolled: true }]),
        maximal(state, &order),
    ))
    .collect();
    ids.sort_unstable();
    ids.dedup();
    ids
}

/// The one project collection named by this exact current revision.
/// No display blob, role catalogue or ambient configuration is consulted.
/// A stale revision or a legacy role map selects no project. The caller
/// must still check access and tool authority in the same observation.
pub fn project_destination(facts: &TribleSet, revision: Id) -> Result<Option<CollectionHandle>> {
    if revision_identity(facts, revision)?.is_none() {
        return Ok(None);
    }
    selected_destination(facts, revision)
}

fn selected_destination(facts: &TribleSet, revision: Id) -> Result<Option<CollectionHandle>> {
    if marked_route(facts, revision).is_none() {
        return Ok(None);
    }
    let mut destination = None;
    for route in find!(route: Id, pattern!(facts, [{ revision @ attrs::workspace_route: ?route }]))
    {
        if exists!(pattern!(facts, [{ route @ config::anchor: _?role }]))
            || !exists!(pattern!(facts, [{ route @ metadata::tag: attrs::PROJECT_DESTINATION }]))
        {
            bail!("workspace {revision:X} mixes a project destination with other routes");
        }
        let mut selected =
            find!(root: CollectionHandle, pattern!(facts, [{ route @ config::selects: ?root }]));
        let (Some(root), None) = (selected.next(), selected.next()) else {
            bail!("workspace {revision:X} has no unambiguous project destination");
        };
        if destination.replace(root).is_some_and(|old| old != root) {
            bail!("workspace {revision:X} selects conflicting project destinations");
        }
    }
    Ok(destination)
}

fn marked_route(facts: &TribleSet, revision: Id) -> Option<Id> {
    find!(route: Id, pattern!(facts, [
        { revision @ attrs::workspace_route: ?route },
        { ?route @ metadata::tag: attrs::PROJECT_DESTINATION },
    ]))
    .next()
}

/// Resolve one exact current revision in the supplied configuration view.
/// Unknown, withdrawn, or superseded IDs resolve to `None`, never to their
/// replacements. Concurrent revisions and conflicting role bindings are
/// errors. An absent role stays absent; no roots or defaults are invented.
///
/// `read_text` must read from the same frozen observation as `facts`. The
/// caller owns dependency tracking, including a label whose bytes are absent.
pub fn resolve_revision(
    facts: &TribleSet,
    revision: Id,
    mut read_text: impl FnMut(
        Inline<inlineencodings::Handle<blobencodings::UTF8String>>,
    ) -> Result<String>,
) -> Result<Option<Workspace>> {
    let Some((anchor, label)) = revision_identity(facts, revision)? else {
        return Ok(None);
    };
    if marked_route(facts, revision).is_some() {
        bail!("workspace {revision:X} selects a project destination, not a role map");
    }
    let mut routes = BTreeMap::new();
    for (role, root) in route_pairs(facts, revision) {
        if routes.insert(role, root).is_some_and(|old| old != root) {
            bail!("workspace {revision:X} has conflicting exact roots for role {role:X}");
        }
    }
    Ok(Some(Workspace {
        id: revision,
        anchor,
        label: read_text(label)?,
        routes,
    }))
}

fn route_pairs(
    facts: &TribleSet,
    revision: Id,
) -> impl Iterator<Item = (Id, CollectionHandle)> + '_ {
    find!((role: Id, root: CollectionHandle),
        pattern!(facts, [
            { revision @ attrs::workspace_route: _?route },
            { _?route @ config::anchor: ?role, config::selects: ?root },
        ])
    )
}

type LabelHandle = Inline<inlineencodings::Handle<blobencodings::UTF8String>>;

fn revision_identity(facts: &TribleSet, revision: Id) -> Result<Option<(Id, LabelHandle)>> {
    let order = ObservationOrder::new(facts, metadata::supersedes.id());
    let current = find!(state: Id, and!(
        pattern!(facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
            attrs::enrolled: true }]),
        state.is(revision.to_inline()), maximal(state, &order),
    ))
    .next()
    .is_some();
    if !current {
        return Ok(None);
    }
    // Ignoring old path bindings would silently retarget out-of-store data.
    if exists!(pattern!(facts, [{ revision @ attrs::managed_pile: _?old }])) {
        bail!("legacy workspace {revision:X} requires explicit single-store migration");
    }
    let mut candidates = find!((anchor: Id, label: LabelHandle),
        pattern!(facts, [{ revision @ config::anchor: ?anchor, metadata::name: ?label }])
    );
    let (Some((anchor, label)), None) = (candidates.next(), candidates.next()) else {
        bail!("workspace {revision:X} has no unambiguous understood binding");
    };
    let mut heads = find!(state: Id, and!(
        pattern!(facts, [{ ?state @ metadata::tag: attrs::WORKSPACE,
            config::anchor: anchor }]), maximal(state, &order),
    ));
    if heads.any(|head| head != revision)
        || exists!(pattern!(facts, [{ revision @ attrs::enrolled: false }]))
    {
        bail!("workspace {revision:X} has concurrent revisions; explicitly reconcile before use");
    }
    Ok(Some((anchor, label)))
}

impl Workspace {
    /// Compare a previously resolved pin with this snapshot without reading
    /// the display text or constructing another workspace. Check both directions:
    /// several route facts may witness the same pair, and a pin may name a
    /// binding absent from this snapshot.
    pub fn matches_revision(&self, facts: &TribleSet) -> Result<bool> {
        let revision = self.id;
        let Some((anchor, label)) = revision_identity(facts, revision)? else {
            return Ok(false);
        };
        if self.anchor != anchor || crate::schemas::compass::text_handle(&self.label) != label {
            return Ok(false);
        }
        // A direct revision names one collection. The caller projects its own
        // tool scopes onto it. Every projected route must still name that
        // exact root. A mixed or conflicting revision invalidates the pin.
        match selected_destination(facts, revision) {
            Ok(Some(root)) => {
                return Ok(!self.routes.is_empty() && self.routes.values().all(|r| *r == root));
            }
            Err(_) => return Ok(false),
            Ok(None) => {}
        }
        Ok(
            route_pairs(facts, revision).all(|(role, root)| self.routes.get(&role) == Some(&root))
                && self.routes.iter().all(|(&role, &root)| {
                    exists!(pattern!(facts, [
                        { revision @ attrs::workspace_route: _?route },
                        { _?route @ config::anchor: role, config::selects: root },
                    ]))
                }),
        )
    }
}

#[cfg(test)]
mod tests;
