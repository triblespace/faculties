# AGENT Instructions

If you're an AI agent working in this repo, this is your reference. The
human-facing project description and install steps are in
[`README.md`](README.md); this file is the part you actually live with.

## What faculties are

Small CLIs that persist their state in a TribleSpace pile. Each binary lives at
`src/bin/<name>.rs` and publishes through one or more fixed, descriptor-policy
collections. A collection is identified by its semantic descriptor; its value
is the monotonic union of COMMIT fragments signed by keys with exact positive
WRITE authority, not a mutable named branch. Shared domain models, schemas,
validation, cutover logic, and GORBIE
widgets live in `src/lib.rs` (and `src/widgets/` under the `widgets`
feature).

## Editing a faculty

* Share schemas and reusable capabilities in the library; query with `find!`
  at the point of use. A thin binary does not justify loading a collection into
  a second catalog of Rust structs. UI projections belong in `src/widgets/`.
  Read both the binary and its library module before changing either boundary.
* Schemas (attribute IDs, shared kinds) live under
  [`src/schemas/`](src/schemas/) and are imported via
  `use faculties::schemas::<faculty>::*;`. New attribute IDs go
  there, never hand-rolled inside a binary.
* When you need a new stable ID — schema, attribute, kind — mint it
  with `trible genid` and paste the exact output. Never guess hex,
  even temporarily. Record the minted value in the commit message.
* Each binary's deps are unioned into the root `Cargo.toml`. Add
  per-faculty deps there; comment them with the faculty that needs
  them so the next agent can grep for "what does X need".

## Running locally

On a Spark, take the shared GB10 reservation before compiling. Agent launchers
should also set `CARGO_BUILD_JOBS=4` and
`RUSTC_WRAPPER=$PWD/scripts/rustc-expendable`: the wrapper
makes each Linux rustc/linker tree an `oom_score_adj=1000` victim instead of
letting SSH's `-1000` protection propagate into memory-heavy linkers. A manual
build must set the same two values explicitly. Do not rely on a filtered test
selector to bound linking; Cargo can still construct every binary test target.

```sh
# from the repo root
cargo build --bin knowledge --release
./target/release/knowledge list --tag bootstrap

# or once-off without building first
cargo run --bin goals --release -- list

# build and atomically install the complete workspace cohort onto $PATH
cargo build --release --workspace --bins --locked
scripts/install-release-cohort target/release
```

The installer stages a content-verified, versioned generation and refuses to
rewrite an existing generation path. That is a write-once installer policy,
not filesystem immutability: generation files remain owner-writable, and the
installer does not `chmod` them read-only.

Atomic activation changes which binaries future launches pick up. Running
processes keep their mapped executables. Identify which processes need the
new code and coordinate any necessary refresh with their owners. Use
`lsof -a -d txt -p <pid>` to verify the executable a process actually uses.

The `migrations` binary lives in the `faculties-migrations` member crate, so
whole-suite builds need `--workspace` (`cargo build --release --workspace
--bins`). Without it the cohort silently ships without the explicit
descriptor transitions (`collection-policy` and `resource-capabilities`).

`PILE` is read from the environment by every faculty (clap's native
env-var support). Set it once per shell — `export PILE=./self.pile`
— and skip the `--pile` flag.

## Portable bootstrap

The `bootstrap` binary imports curated onboarding entries + goals
as locally signed collection COMMITs. Sources are `bootstrap/*.typ`; their
declarative manifest and fixed occurrence times live in `src/bootstrap.rs`;
goal and note ids are derived by their normal constructors. Import only
after explicitly initializing the destination's durable signer
(`trible pile signing-key init <pile>`). Never
copy a pre-signed seed pile: a destination's explicit WRITE authority does not
implicitly authorize its builder key. Run `bootstrap/build.sh` for the
fresh-recipient, exact-replay, and semantic-closure checks.

For each of the 21 seeded Knowledge entries, a later bootstrap generation advances
only the recognizable imported source strand. Recipient edits are never
silently superseded: they remain visible as frontier forks for explicit
reconciliation.

Each seeded goal starts at one ordinary `curious` status event. A pile seeded
before the Goals status DAG holds that generation's `todo` event instead, so
a current import leaves two status heads on such goals; the recipient's next
ordinary move joins them. Replaying one generation is still exact.

## CI / releases

* Run temporary-pile tests without live deployment environment overrides,
  especially `TRIBLESPACE_COLLECTION_*`, `TRIBLESPACE_KEY`, `PILE`, and
  `DRIVE_ENDPOINT`. SSH shells on the Sparks may export these automatically.
  Use a process-local clean test environment; do not change the host profile
  or loosen collection admission to make a fixture pass. On 2026-09-13,
  inherited live descriptors caused 226 unrelated fixture failures.
* A landing gate runs every test target, not only `--lib`:
  `cargo test --locked -p faculties --no-default-features --tests --no-fail-fast`.
  The integration tests under `tests/` (one `*_frontends.rs` per faculty)
  are where the CLI and MCP frontends are checked, and `--lib` never builds
  them. On 2026-11-12 three had gone unseen on main for days: a test that
  no longer compiled after a signature change (which also stops every
  target after it unless `--no-fail-fast` is given), a stale assertion
  about the Discord `read`/`pull` split, and a stale MCP tool count. A
  libtest name filter of `::` selects only module-path tests, so it runs
  zero integration tests. Read the per-target result lines, not only the
  exit status.
  `--tests` does not build `examples/` either, so the gate also runs
  `cargo check --locked -p faculties --features widgets --all-targets`.
  On 2026-11-14 five examples had not compiled for about ten days (an
  API change in GORBIE's `nb.state`, and two that still read a removed
  catalog), and nothing noticed.
* `.github/workflows/release.yml` fires on `v*` tags. It builds
  every CLI faculty for x86_64-linux-gnu, native aarch64-linux-gnu,
  and aarch64-apple-darwin, then
  attaches a tarball + sha256 per target to the GH release.
* Faculties, TribleSpace, Mary, and the CubeCL fork are a pinned sibling source
  cohort. The release workflow checks out the exact revisions named there;
  local source installs must use the same layout documented in `README.md`.
* The `widgets` feature is enabled by default, so `viewer` and the
  capture binaries are included in normal builds and release
  tarballs. Use `--no-default-features` for a CLI-only build.
* Bumping the version: edit `version` in `Cargo.toml`, move the
  unreleased CHANGELOG entries under a new `## X.Y.Z — YYYY-MM-DD`
  heading, `cargo check` to refresh the lockfile, commit, then
  tag `vX.Y.Z` — the workflow does the rest.

## Conventions

* **Library first; explicit frontends.** A faculty's reusable operations come
  first, with separate `cli` and `mcp` submodules and a thin
  `src/bin/<name>.rs`. The aggregate `faculties` binary registers all ported MCP
  adapters in one server. Share domain logic and native output, not a mandatory
  CLI/MCP grammar. Another Rust caller must be able to use operations without
  constructing argv, a synthetic invocation, or a transport. Paths/pipes belong
  to CLI UX; MCP adapters own tool schemas, typed arguments, and file/media
  delivery. All ordinary faculties and Viewer are MCP-registered. The
  aggregate `mcp::catalog` is shared by stdio and authenticated HTTP; public
  OAuth and per-user worker selection belong to the hosting edge. A tailored
  Clap frontend can use `cli::with_output` without the optional `Spec` helper. Never expose a CLI
  subprocess wrapper as a faculty MCP port. MCP prose is literal: `@file` and
  `@-` interpretation belongs only to a CLI, as does ambient `PERSONA` fallback.
* **Faithful CLI to pile.** Each publication into one collection commits one
  self-contained `Fragment`; a compound operation may publish to several fixed
  collections. Construct all dependent fragments before the first
  `Collection::commit`, and make an interrupted operation safely replayable.
  Validate bytes and signatures at their trust boundary. Domain queries select
  the rows they understand: extra facts, unknown encodings, and opaque entity
  ids must not turn an open-world union into an invalid database. Do not load
  and validate the entire current union before ordinary reads or writes.
  Never introduce a mutable head, branch selector, or CAS loop.
* **No shadow datamodels.** If state belongs in the pile, query the
  pile on demand via `pattern!` / `find!`. Don't pre-materialise
  into structs/maps.
* **Read resident targets.** Maintain explicit mapping hops, take one final
  store snapshot, and query its target collection views. A positive join with
  a maintained latest/status relation does not require equal support. Reserve
  the exact-support APIs for an explicitly requested support; do not carry a
  source-support vector through ordinary readers. Once views are selected,
  fetching their missing payloads must not silently replace those views.
* **`PILE` env var, not flags.** Faculties default to `PILE` from
  the environment; `--pile` is the override, not the primary path.
* **Atomic COMMITs.** Each individual collection publication produces one
  independent signed COMMIT. Facts are the collection element, metafacts are
  its canonical metadata, and referenced attachments travel with the
  Fragment. Exact retries must be idempotent.

## Push / PR

Direct commit to `main` is the convention here (and across the
triblespace-org repos). PRs are reserved for cross-org coordination
that doesn't apply within this project. Reviews, when requested, are
asynchronous diagnostics against an exact artifact: reviewers record what
they observed, where, and with what evidence. They do not prescribe a fix,
own Goals status, or block the author from continuing. A finding may become
a normal follow-up goal after it is checked against the current artifact;
later development may already have removed its cause. Any release or
publication policy belongs at that boundary, not inside Goals. Tag releases
with `vX.Y.Z`; the GH workflow handles the rest.

## License

Dual MIT / Apache-2.0. Don't change without asking.
