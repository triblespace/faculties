# Workspace rights on a declaration

Use `zooid_spawn` or `zooid_goal` in the workspace that will supply the wake.
For example, a node caller can request a writable primary workspace and
read-only access to a second workspace. Replace the placeholder with the
exact revision ID from `list_workspaces`.

```json
{
  "rights": ["read", "write"],
  "additional_rights": {"<second workspace revision ID>": ["read"]}
}
```

The node resolves revisions to collection handles at declaration time. The
declaration core includes the read, write and delegation sets. Write requires
read. Delegation requires write because making a declaration is a write.
A run may delegate only from its own connection. Only the node caller can
name additional workspaces. A mounted workspace must have every route
covered for an action. Labels alone never confer access.

Omitting rights preserves an existing ceiling. A new workspace declaration
defaults to read, write and delegate in the primary workspace alone. An
explicit empty list gives no access and prevents a wake. Moving, resting
and resuming preserve the ceiling. Resolve concurrent scoped heads with an
explicit subset. Older declarations on a separate Spawn root can use the
primary workspace only when a single signed publication justifies it.
On a consolidated root they require explicit redeclaration. A trusted node
caller can replace a single standing ceiling by explicitly requesting the
new rights at the same place. A move or a run caller cannot widen them.

The declaration requests access. Authority remains with existing collection
policies and proofs. A node checks the publisher of one actual declaration
member against every requested collection. It intersects that ceiling with
the executing node's own admission. A host that lacks read access to any
part of the wake cannot start it. Only configured extra connections can be
mounted. Tool calls use their connection's scope, and the node signs the
run and authenticated persona in metadata. A guest with arbitrary fact
write access needs delegation, even if a particular call only reads.

These are application permissions. They do not isolate provider processes,
shells, network access or the host filesystem. Deploy only on trusted hosts.
Older placement readers ignore the new facts. Upgrade every eligible host
before relying on scoped declarations. Adoption signs carried content as
the adopting node. Review and explicitly reissue placements when migrating
collections. A newly signed copy cannot establish the previous signer's
authority. No extra key or AUTH record is created per run.

The standalone Local command does not have a scoped dispatcher or
authenticated tool attribution. It may start only with verified full
primary rights and no extra requested roots. Use hosted MCP or embedded
Drive for narrower rights. The node's own lifecycle writes remain separate.
