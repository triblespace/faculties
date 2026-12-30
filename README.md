# Faculties

An office suite for AI agents.

Faculties are shared Rust capabilities with CLI and MCP frontends that give
an agent a stable workspace: a kanban board, a personal knowledge base, a file organizer,
situation awareness, direct messaging, and more. They persist their state in a [TribleSpace](https://github.com/triblespace/triblespace-rs)
pile — typically `./self.pile` — so the agent owns its own history
across sessions.

![viewer composing activity, knowledge, goals, and messages widgets](preview.png)

## Getting started

### Precompiled binaries (sandboxes, restricted envs)

Each tagged release attaches per-target tarballs containing every
faculty CLI (and the GUI viewer where it cross-compiles cleanly):

```sh
# pick the asset matching your platform — see github.com/erlkonig-ai/faculties/releases
curl -L https://github.com/erlkonig-ai/faculties/releases/latest/download/faculties-<TAG>-aarch64-apple-darwin.tar.gz \
  | tar -xz
export PATH="$PWD/faculties-<TAG>-aarch64-apple-darwin:$PATH"
```

### From source (dev environments)

Install a Rust toolchain (if you don't have one):

```sh
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
```

Faculties is developed with TribleSpace, Mary, Soma, GORBIE, and two pinned CubeCL
checkouts as one source cohort. These revisions include the target-first collection
API, resident audio decoding, and PNG capture. Clone the siblings, then install every faculty CLI
(and the GUI viewer) onto `$PATH`:

```sh
mkdir faculties-source && cd faculties-source
git clone https://github.com/erlkonig-ai/faculties
git clone https://github.com/triblespace/triblespace-rs
git clone https://github.com/erlkonig-ai/mary
git clone https://github.com/erlkonig-ai/soma
git clone https://github.com/erlkonig-ai/GORBIE
git clone https://github.com/erlkonig-ai/cubecl cubecl-fork
git clone --no-checkout https://github.com/erlkonig-ai/cubecl cubecl-graph
# Keep historical tracked compiler output out of the graph source checkout.
git -C cubecl-graph sparse-checkout set --no-cone '/*' '!**/target/' '!**/target-*/'
git -C triblespace-rs checkout d4164a9ddab775e0749259fac4fff2e93ee29052
git -C mary checkout c08c7fa1ca76f83180125de326b2c7dd70e0a18b
git -C GORBIE checkout 09a82ff3a729093ea6941bd677f589b0e123c0cb
git -C soma checkout 6cdb487c93b10bb183d62f9d547dc1627782c228
git -C cubecl-fork checkout 0c0972c1eb1da5e2d17cc6cc61b3f5e698e73793
git -C cubecl-graph checkout 1fc64da1fba7f9609d19a569000bdd6a6eaea2cd
cd faculties
RUSTFLAGS='-Ctarget-cpu=native' cargo build --release --workspace --bins --locked
scripts/install-release-cohort target/release
cargo install --path ../triblespace-rs/trible --locked
```

That recipe targets the local CPU; use target-appropriate flags for portable
or cross-compiled artifacts. Note that Cargo picks exactly ONE rustflags
source: a `RUSTFLAGS` environment variable REPLACES whatever
`.cargo/config.toml` sets rather than merging with it, so a flag added to the
environment for an unrelated reason silently drops the config's flags.

The cohort installer publishes one content-verified, versioned generation
through `~/.local/bin`. Each generation path is write-once by the installer,
not protected by filesystem immutability or permission changes. Put that
directory before `~/.cargo/bin` on `PATH`. Do not also
run `cargo install --path . --bins`: that creates a second unmanaged Faculties
suite in `~/.cargo/bin`, where an older parser can shadow the active cohort and
misread newer pile records. The installer refuses activation when an earlier
`PATH` entry already provides one of its command names.

### Use it

Create an empty pile and add a few things:

```sh
trible pile create ./self.pile
trible pile signing-key init ./self.pile
export PILE=./self.pile

goals add "ship the demo" --status committed
knowledge create "Hello" "First *typst* fragment."
viewer               # picks up PILE from the environment
```

### Import a Gollum wiki

Give Knowledge a local Git working tree, bare repository, or self-contained Git bundle.
Use the workspace revision from `faculties workspace list` to select the destination.

```sh
wiki --workspace "$workspace_revision" import gollum "/path/to/studio wiki.bundle"
```

The command requires Git and Python 3. It imports committed articles and their
history into Knowledge. Each converted revision links to its exact original file.
Files holds those originals, attachments and redirect metadata. The input Git
bundle stays local. Each Knowledge revision retains the source commit, path, author
and date. Repeated imports reuse the existing history. For articles imported
by an earlier version, Knowledge adds the source citation to their provenance and
displays it alongside the original revision text. Existing revision IDs and
exact text exports stay stable. New commits extend those histories. A source occurrence
that matches multiple histories is reported before anything is published.

The adapter ships inside the Knowledge binary. `knowledge import <file.typ>` and
`knowledge import --plan plan.json` remain available for other sources.

### Use an existing Erlkonig workspace from the CLI

The ordinary faculty CLIs can read the same pile-backed workspace
configuration as the Mac and Linux apps. The node's existing pile and signing
key are bootstrap inputs, separate from choosing a workspace:

```sh
export PILE=/path/to/existing/self.pile
export TRIBLESPACE_KEY=/path/to/existing/self.key
faculties workspace list
knowledge --workspace '<exact-revision-from-the-list>' list

# Optional shell convenience; an explicit --workspace takes precedence.
export FACULTIES_WORKSPACE='<exact-revision-from-the-list>'
goals list
```

Discovery prints current exact revision IDs, labels, role routes, and reasons
for unavailable revisions. Labels and prefixes are not selectors, and even a
single configured workspace is not selected implicitly. Discovery itself
ignores `FACULTIES_WORKSPACE`, so it can recover an obsolete selection. It
never creates a workspace, identity, collection, or background service.

Selected commands use the resolver extracted from the app workspace configuration. Their collection routes come
only from that workspace: `TRIBLESPACE_COLLECTION_*` cannot override or fill in
a missing role, including auxiliary roles such as Secrets. Missing roles fail
as unconfigured. Config discovery is resident-only; ordinary payload reads
retain the CLI's existing acquisition behavior. Workspace routing is not a
filesystem, network, command-execution, or model sandbox.

Each invocation pins the exact binding and node signer. A changed, withdrawn,
superseded, or conflicted selection is not followed to a replacement. Retained
observers check at observation boundaries and stop when that binding is no
longer available; an already-admitted operation can finish on its frozen
routes. A script launching several commands has several invocation boundaries,
not an automatic transaction or one frozen binding for the entire script.

Home requires `--workspace REVISION` or `FACULTIES_WORKSPACE` for stored
settings and light operations, including `bridge`, `bridge set`, address
overrides and `--no-store`. It refuses a missing selector before opening the
pile, looking up a secret or contacting the bridge. Select an existing personal
Home workspace with the intended Home and Secrets routes; selecting a workspace
does not copy bindings or credentials or grant access. Home help, `discover`
and `bridge probe ADDRESS` remain independent of stored workspace settings
(the existing `--pile`/`PILE` argument grammar is unchanged). Native Home callers
already supplied with Storage, including alarms and app tools, are unchanged.

For other faculties, without either selector, existing CLI collection routing remains unchanged.
To run a legacy launcher deliberately, unset `FACULTIES_WORKSPACE` as well as
resetting collection variables: clearing only `TRIBLESPACE_*` does not clear
the selector. Installing a new cohort does not migrate separately pinned
daemons, launchers, MCP servers, or session-ingest jobs.

Standalone notebook/capture, Duplex, and aggregate `faculties mcp`/`faculties maintain`, and `world` launchers
currently reject workspace selection rather than silently use legacy roots.
Unset the selector explicitly to use their legacy launch configuration. CLI
selection is not a new MCP tool argument; the apps' own workspace-selected
integration is unchanged. Ambient-model operations remain unavailable where
the existing workspace API has no explicit model binding.

Selected Orient also ignores the ambient node-telemetry override
`TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION`. Its explicit
`--service-events-collection` flag is unsupported with workspace selection:
service events do not currently have a workspace role. This prevents an old
launcher environment from adding another collection to the selected report.

### Library-first faculties, explicit frontends

Ordinary faculties have callable Rust operations, separate CLI and MCP
adapters, and thin individual binaries. Viewer and the 11 capture binaries share
one notebook-composition/capture API. The single `faculties` binary registers
all adapters together, including `viewer_capture` and `search`. See the
[complete inventory](#the-faculties) below.

Shared operations own domain logic, resident inputs, observations and write
receipts; a Rust caller does not construct argv, an MCP request, or parse stdout
to use them. Each frontend owns its UX. Schemas and Files use the optional CLI
declaration helper; the other ordinary CLIs retain tailored parsers and use
`cli::with_output` where appropriate. MCP schemas are independent of those
parsers. Cargo shares compilation within a build configuration, while binaries
still link separately.

```sh
schemas --pile ./self.pile list
files --pile ./self.pile view <file-id> --accept image/png --max-dimension 1024
search --pile ./self.pile --workspace <exact-revision> query "notification owner"
faculties mcp --pile ./self.pile
```

#### MCP server and launcher configuration

`faculties mcp` implements MCP 2025-06-18 over stdio by default, or native
Streamable HTTP with `--http-listen`. Both transports use the same adapters,
tools, argument decoding, and native image/audio/resource output. The
library's `mcp::catalog::{Config, Catalog}` constructs the aggregate independently
of either transport, without opening storage, keys, devices, or models.
This server is trusted software, not a filesystem, network, or model-runtime
sandbox. HTTP provides an authenticated internal hop; public TLS/OAuth and
per-user provisioning remain the hosting edge's responsibility.

The launcher owns `--pile`/`PILE` and optional `--key`/`TRIBLESPACE_KEY`;
tools cannot substitute those paths. Additional launcher configuration is:

| Capability | Launcher configuration |
| --- | --- |
| Discord bot access | Pile-backed `discord auth set <exact-secrets-version>`; no launcher token |
| LinkedIn DMA pulls | Optional `--linkedin-token` / `LINKEDIN_TOKEN` |
| Files, Memory and Knowledge semantic index and search | With the `wemm` feature on a GB10: `WEMM_ROOT`, the complete WeMM model root (weights, tokenizer, configuration and chat template) in the working pile's `models` collection, which `TRIBLESPACE_COLLECTION_MODELS` names. Other machines carry the replicated index rows but cannot query them |
| Existing Duplex session | Optional `--duplex-session` / `DUPLEX_SESSION` directory |
| Finite Hear inference | `--hear-model-pile`, `--hear-config-json`, and `--hear-tokenizer-json` together; corresponding `HEAR_MODEL_PILE`, `HEAR_CONFIG_JSON`, `HEAR_TOKENIZER_JSON` variables, plus optional `--hear-model` / `HEAR_MODEL` |

Discord's native operations open the exact encrypted Secrets version named by
the selected Discord collection's authentication revision, using the configured
signing identity and Secrets collection. The app workspace must explicitly bind
both Discord and Secrets roles. Replicating ciphertext alone does not provide a
recipient envelope or authorize collection writes. No new grants are made by
Discord. `discord auth status` and MCP `discord_auth_status` show references
only; `discord auth set <version>` and `discord_auth_set` bind an existing,
openable version and explicitly reconcile the auth revisions observed there.
Concurrent revisions remain unsettled until reconciled. A newly added secret,
even with the same name, never rotates the bot implicitly: bind its exact id.

An administrator provisions credential bytes through Secrets, for example
`secrets add --name discord-bot --value @/secure/input`, never through chat or a
Discord tool argument. The returned version id is safe to use in `auth set`.
The standalone `discord` CLI retains explicit `--token` / `DISCORD_TOKEN`
overrides (including `@path` / `@-`) for existing live callers; without an
override it uses the same native Secrets path. The aggregate MCP launcher no
longer accepts `--discord-token` or reads `DISCORD_TOKEN`: migrate that setup by
provisioning Secrets and binding its version before upgrading the launcher.

Semantic search runs on **one** native WeMM model (the `wemm` feature, NVIDIA
GB10 compute 12.1 only) for text, images and documents in one 4096-D space:
`files similar`, `memory similar` and `knowledge similar`, plus `memory context
--about/--filter/--remove`, which fall back to exact BM25 when no model is
configured. Each faculty declares one derived collection of NVFP4 rows keyed by
content handle over its source collection: an image whole, and text (HTML
reduced to its text, a PDF's text layer) in windows of at most 248 framed token
IDs, the first 16 per content; content the model cannot read gets no rows. No
faculty has an index command. Only a process with the model bound can compute
the rows, so the CPU maintenance daemon leaves them alone and `faculties
maintain`, a long-lived process on the GB10, binds the model once and derives
every commit that has none, again whenever the pile grows; it exits 0 when a
compaction replaces the pile file, for its supervisor to restart it on the new
one. Saving never embeds. `similar` answers from the rows that exist and says
when the index is partial; with no rows at all it refuses. Scores are
reconstructed NVFP4 cosines, not calibrated relevance; `similar` ranks top-k
unless given an explicit floor.

Supply `WEMM_ROOT`; the model is read from the working pile's `models`
collection (`TRIBLESPACE_COLLECTION_MODELS`), tokenizer, configuration and chat
template included, and the index descriptors name it by that root alone. A
bind costs 30 to 110 s, paid by every command. Binding aliases the pile's
mapped pages into CUDA, so the pile must not be truncated or rewritten in place
until the process ends: appends are fine, a compaction into a new file renamed
over the path leaves the bound mapping intact, and `trible pile amputate` must
not run while a WeMM process is bound. The inode/size checks are diagnostics,
not proof.

Prefer the token environment variables to visible argv; help hides their
values. Discovery needs neither tokens nor model assets. Resident Discord and
LinkedIn operations work without their network tokens. Teams and Mail use
configured pile-backed auth/account state and exact encrypted Secrets-version
references, not raw credential or host-file arguments on their MCP adapters.
Voice/Imagine model sources are also launcher configuration, described below.

On Unix both executable transports detach ordinary stdin to EOF and ordinary
stdout to diagnostic stderr before starting handlers or threads. Stdio alone
reserves private close-on-exec protocol descriptors first.
Standard-stream aliases cannot consume/corrupt JSON-RPC, and child processes do
not inherit its private descriptors. There is no generic CLI subprocess wrapper.
Explicit native tools can still make network requests, send messages, decrypt
secrets, or evaluate stored Habit predicates; their descriptions name those
effects.

Adapters emit ordered text, perceptual images/audio, and explicit binary
resources through `Out`. MCP packages them in one bounded response, retaining
accepted partial output and marking handler failures. Defaults are 1 MiB per
request and 8 MiB per response, including encoded content. Native calls are
sequential; HTTP can receive concurrent requests through bounded admission, but
does not run faculty handlers concurrently or forcibly cancel native calls.
A failure does not undo a completed publication or external send, and the server
does not automatically retry it.
Ordinary handler unwinds also become tool errors, retaining already accepted
output. This is not backend-state repair or recovery from aborts, GPU failures,
or out-of-memory termination.

The aggregate catalogue owns one lazily opened store for its configured pile.
All pile-backed adapters share its indexes, I/O runtime and lazy-fetch leech;
tool calls and HTTP protocol sessions do not reopen the pile or restart that
leech. Each operation still takes fresh snapshots, including newly appended
records from other processes. Collection views are never cached in this owner.
Discovery remains I/O-free, and resident reads do not start the network host.

Native applications can opt into the same lifetime with
`storage::Storage::shared(pile, key)` and the faculties' `with_storage`
constructors. Independent owners never share implicitly by pathname. Existing
`new(pile, key)` constructors retain operation-scoped CLI storage. Compound
operations can use `Storage::scope` to retain a store while releasing its
borrow across external work. The aggregate executable explicitly closes storage
after transport shutdown; embedders should call `Catalog::finish(result)` or
`close()` to report persistence errors. Shared appends are visible immediately
but are not implicitly flushed at the end of each tool call.

#### Streamable HTTP and existing hosting infrastructure

Provision an independent random bearer token (32..=1024 bearer-token characters)
in a launcher-readable, access-restricted file, then select HTTP explicitly:

```sh
faculties mcp --pile /srv/faculties/self.pile --key /srv/faculties/self.key \
  --http-listen 127.0.0.1:8378 \
  --http-token-file /srv/faculties/http.token \
  --http-origin https://mcp.example.com
```

`FACULTIES_MCP_TOKEN_FILE` can supply the token-file path. The token itself is
not a CLI argument or tool input. It is read once at startup; rotating it means
restarting that worker. A final LF/CRLF is allowed. HTTP-only flags require
HTTP mode; they cannot silently start a stdio server instead.

The endpoint is `/`, not `/mcp`. POST accepts one JSON-RPC message and returns
JSON, or empty 202 for an accepted notification. Initialize returns an opaque
`Mcp-Session-Id`; subsequent requests use that header and the negotiated
`MCP-Protocol-Version`. DELETE closes the session. GET returns 405 because
there is no standalone SSE stream. POST clients must accept both
`application/json` and `text/event-stream`, as required by
[Streamable HTTP](https://modelcontextprotocol.io/specification/2025-06-18/basic/transports).
The transport validates every present Origin against the exact repeatable
allowlist; absent Origin is supported for server-to-server clients. No wildcard
origins or browser CORS access are installed.

Defaults are 64 accepted TCP connections per endpoint, 64 sessions,
30-minute session idle expiry, 16 admitted requests
(body reads + queued/running calls + retained response bodies), and a 30-second
body-read timeout. Work is executed outside the HTTP I/O runtime, preserving
blocking native APIs and
adapters that are not Send/Sync. Connection admission is reserved before accept
and held until the stream drops, including idle/pre-header and keepalive time.
At capacity, new connections wait in the kernel backlog (or fail there), not as
accepted process descriptors. Idle clients can occupy every connection slot;
this is not an idle timeout or a whole-process FD limit. Request-admission
saturation is rejected before dispatch; a
disconnect after admission does not cancel or retry a call. Shutdown drains
admitted work, so an uninterruptible native call or slow response consumer can
delay shutdown. These are transport bounds, not limits on model allocations,
external calls, or all
HTTP/socket buffering.

For an existing Playground deployment, reuse Caddy/TLS and the current OAuth
authority. The authenticated edge should select a worker with the colleague's
existing fixed pile/key/filesystem context and replace the public credential
with that worker's internal bearer token. Never choose the worker from an
untrusted tenant header, forward public OAuth tokens as internal credentials,
or switch process-wide collection/key variables between users. Loopback alone
is not sufficient when child jails share the parent's network stack. Preserve
the current OAuth resource identity and keep shared-pile access explicitly
separate from the personal pile. The HTTP implementation does not itself deploy
this routing, provision coworkers, add public download URLs, or change an
existing public service; that integration is a distinct hosting step.

#### Playing the priority game through MCP

Call `goals_priority_pair` with `{}` to get two open goals and their IDs.
The viewer is read-only. The hosted and guest tools share a picker.
It skips pairs already ordered by a priority path or parent links, and
goals awaiting clarification or review.
Use `goals_show` for context. To choose, call `goals_prioritize` with
`higher`, `over` and your `persona`. To pass, include both full IDs in the
next request, for example `{"skip":[["<first id>","<second id>"]]}`.
Skips apply only to that request. An optional integer `seed` repeats the
selection for the same board and skips. Only a vote changes priority.

To ask for clarification, use `goals_note` with `tags: ["unclear"]`.
Use `tags: ["recheck"]` when a goal may no longer apply. The picker leaves
that goal out until an answer supersedes each outstanding request. Pass
the request's note ID in the answer's `supersedes` array. Neither tag
changes the goal's status or priority.

#### Goal lanes and blockers

A goal's status is its lane, a stance toward the goal:

- `curious`: worth wondering about; not yet promised.
- `committed`: we mean to carry it through. It stays committed while work
  pauses, so it is not a claim that someone is working on it now. A
  committed goal does not go back to `curious`; it moves on to one of the
  three below.
- `achieved`, `maintenance` (kept up over time) and `abandoned`.

The board hides `achieved` and `abandoned` unless `all` is set or a status
is asked for. Goals recorded with the words used before the lanes read in
their lane, and keep that word in their history: `todo` as `curious`,
`doing` as `committed`, `done` as `achieved`, `cancelled` as `abandoned`.
Nothing is rewritten. A goal left in the old `blocked` status keeps its own
column until someone moves it. Writers refuse the old words and name the
lane instead. Other words are still allowed and get their own columns.

A blocker is a note, not a status. Add a `goals_note` with
`tags: ["blocked"]` on the goal whose step waits. The goal keeps its lane
and shows `[blocked]` until a later note supersedes every blocker note on
it. The status filter `blocked` lists goals with a standing blocker and
goals in the old status.

The idle rule asks about committed goals whose subtree has been quiet for
its interval, once per last event. A goal with a standing blocker waits.
Clearing its last blocker is a new event, so after another quiet interval
it is asked about once more.

#### Status history is a DAG

Each status move names the status events it saw for that goal
(`metadata::supersedes`, part of the event's identity). The current status
is every head: an event no later status event of the same goal supersedes.
Two writers who saw the same head make two heads, and readers show both, as
`concurrent statuses` with each head's lane (`committed | curious`). Nothing
picks a winner by time. A move from a fork supersedes every head it saw.
Filters, the priority pool and the idle rule count a forked goal if any head
qualifies, so a fork is noticed rather than hidden. The lane rule is checked
against every head the writer saw: one committed head refuses `curious`.

#### Upgrading a pile written before the DAG

Status events written before the DAG name no predecessor, so to an upgraded
reader every old status event of a goal is a head. An old `doing` followed by
`done` then reads as a fork with a committed head, and the idle rule can ask
about it. Link the old history once, before anything acts on the board:

1. Stop writers that still run the old Goals code (old moves add new
   unlinked heads).
2. Start the upgraded owner without placement, so no rule starts a zooid.
3. Call `config_link_legacy_goal_status` with the current `observation` from
   `config_inspect` and the exact `workspace` revision. It previews by
   default and writes nothing; it refuses if the stored Goals index does not
   cover the collection yet.
4. Read `unorderable`. Those goals are left untouched and keep their heads.
   An ordinary move resolves the current heads, since it supersedes every
   head it saw, but it does not repair the ambiguous old facts: the goal is
   still listed as unorderable on every later run. Inspect those goals with
   their owner separately.
5. Apply once (`apply: true`), then preview again and confirm `links: 0` and
   the same `unorderable` list as before.
6. Let sync carry the links to the other hosts, check a board there, and
   only then enable placement.

Per goal the migration orders the old events the way the old last-write-wins
register did (raw `created_at` bytes, then event id), links each to the one
before it, and checks that the only remaining legacy head is the old winner.
It never links events written by the DAG, so a later fork stays a fork.

#### Literal values and transport-specific UX

MCP prose and names are literal: `@-`, `@path`, and `@@text` do not read
host input. CLI free-text arguments that support the shared resolver expand
`@path` and `@-`, with `@@text` escaping a leading at-sign. Numeric MCP
options use JSON numbers. Typed decoders reject duplicate/unknown fields;
nested record fields require JSON objects, not positional arrays.

Attribution is explicit in MCP: for example, Message requires `from`, Mail
read tracking requires `persona`, and Goals writes accept optional
`persona`. No adapter silently takes `PERSONA`, `TURN_ID`, or `WORKER_ID`
from the host to attribute an action. These fields are cooperative attribution,
not authentication: publication still uses the configured signer and collection
authority.

| Operation | CLI | MCP |
| --- | --- | --- |
| Perceive | `files view ID --accept image/png` | `files_view {"id":"ID","accept":["image/png"]}` |
| Export original | `files get ID path` or `files get ID @-` | `files_get {"id":"ID"}` |
| Import bytes | `files add path` | `files_add {"name":"notes.txt","mime":"text/plain","data":"base64…"}` |
| Resolve a batch | `files resolve @path` or `files resolve @-` | `files_resolve {"selectors":["ID","files:HASH"]}` |
| Render a notebook | `schemas-capture --headless --out-dir captures` | `viewer_capture {"target":"schemas"}` |

MCP resident reads do not imply a fresh external sync. `teams_read` and
`discord_read` inspect the archive; their `*_pull` tools explicitly contact
the service, unlike the CLI read commands' sync-first UX. `linkedin_import`
takes resident connection rows, while `linkedin_pull` fetches a finite DMA
export before importing. `mail_fetch` explicitly observes configured IMAP
accounts read-only (EXAMINE, UID SEARCH, `BODY.PEEK[]`; nothing on the server
is flagged, moved or deleted); `mail_send` requires its existing Decisions
authorization and records uncertain delivery.

Some useful capabilities deliberately remain host interfaces:

| Host-only UX | Native/MCP alternative |
| --- | --- |
| Orient waits and Memory's local cover-chunk cache | Finite Orient observations and resident Memory context/replay tools |
| Teams interactive OAuth; Mail password input | Safe auth metadata and exact Secrets-version configuration |
| Files directory extraction; Knowledge batch directories; local import paths | Resident records/bytes, document imports, and explicit resource exports |
| Posture Git/hook/sweep commands | Resident document scanning and recorded findings/policy tools |
| Reason/Patience command execution wrappers | Explicit reasoning/action records and timeout-extension requests |
| Body robot/daemon/camera actions | Already acquired captures, intent state, raw exports and bounded views |
| Hear listening; Duplex devices/ear/run loops | One resident audio clip, or finite interaction with a launcher-selected existing Duplex session |
| Voice device probing/private-public playback | Resident speech audio plus stored routing metadata; synthesis is not evidence anyone heard it |
| Discord's live gateway session (`discord live`: message intake, and with `discord-voice` a voice connection that plays the say requests `discord say` publishes into the discord collection) | The resident chat archive intake writes, and explicit pulls/sends |
| GUI startup and filesystem/web notebook exports | Finite resident PNG capture from the shared composition |

Events's local `today`/`week` convenience commands become explicit time
windows in MCP. Host-only does not mean the functionality is trapped in a binary:
configured device/runtime libraries remain separate from the finite MCP UX.

#### Model and rendering capabilities

The default build enables `local-embed`, `widgets`, `audio`, and `hear`.
`--no-default-features` keeps the ordinary CLIs and complete MCP discovery,
but does not provide those optional runtimes. Feature-dependent tools remain
discoverable and report missing capabilities/configuration when invoked;
discovery itself does not load weights, open devices, or start a GPU.

| Feature | Capability and required local runtime |
| --- | --- |
| `local-embed` | Semantic embedding/search with installed compatible model assets |
| `widgets` | Viewer/capture binaries and native notebook PNG rendering with a local graphics runtime |
| `audio` | Host device enumeration/playback plumbing, not speech-model weights |
| `hear` | Resident audio inference using the explicitly configured model pile, configuration and tokenizer |
| `voice` (opt-in) | Qwen3-TTS synthesis using a native model pile and voice-reference assets |
| `discord-voice` (opt-in) | `discord live` joining a voice channel and playing the say requests `discord say` publishes into the discord collection: songbird's voice driver plus the `voice` feature's synthesis |
| `imagine` (opt-in) | FLUX image generation using native weights and cached model configuration/tokenizer assets |
| `duplex` (opt-in) | Continuous host speech runtime; finite session read/say/status operations do not load that model |

The continuous Duplex dependency currently selects Apple's Accelerate BLAS
backend, so this feature does not compile on Linux; its finite session tools
remain available there. The separate `web-export` feature invokes GORBIE's
legacy build-time WebAssembly exporter. That generated build is currently
blocked at `getrandom`'s WebAssembly backend selection; it is not a validated
export path. Neither restriction affects the native notebook/MCP capture path.

`FACULTIES_MODEL_DIR` selects the common model/reference directory, otherwise
`$HOME/.cache/faculties/models`. Voice accepts `QWEN3TTS_PILE`; Imagine
accepts `FLUX_PILE` and reads its installed Hugging Face configuration cache.
Direct Rust callers can supply explicit model-source structs. A feature flag
does not install models or guarantee that the chosen backend/hardware can run
them.

#### Per-request Breeze delivery

With a configured Breeze resident (`FACULTIES_VOICE_BACKEND=breeze` and the
`voice-breeze` build feature), direction and guidance strength belong to each
speech request, independently of the reference voice:

```sh
voice synthesize 'Thanks, I can explain that.' --direction 'Warm, natural conversation.' --cfg-scale 2 --out reply.wav
discord say --voice-channel 200000000000000201 'The quarterly report is ready.' --direction 'Clear, professional delivery.' --cfg-scale 2
discord say --voice-channel 200000000000000201 'Back to the reference delivery.' --clear-direction
```

`discord say` publishes a say request into the discord collection (the words
as an Archive text fact, the voice channel, `--guild`, the requesting
`PERSONA`, the delivery options and when it was asked). `DISCORD_VOICE_CHANNEL`
and `DISCORD_GUILD` stand in for the flags. The `discord live` joined to that
channel plays requests oldest first and records an outcome on each: started,
then played (the playback track completed, which is no evidence that anyone
heard it) or failed with the reason. A settled request is never played again.
On startup, a request asked for more than two minutes earlier, or one a previous
process began and never settled (a crash between playing and recording), is
failed with that reason instead of played. There is no spool directory; an old
`say/`, `said/` or `failed/` in the state directory is neither read nor removed.

For an MCP caller, `discord_say` publishes the same request through the
workspace's Discord collection. A hosted caller uses the node's open store.
Pass the requesting persona explicitly. For example, the arguments for one
line with the speaker's default delivery are

```json
{"channel_id":"200000000000000201","persona":"kit","text":"The report is ready."}
```

The optional `guild` records a guild ID. An optional `options` object accepts
`direction`, `clear_direction` and `cfg_scale` as above. The returned request
ID confirms queueing only. The speaker must be connected to the specified
voice channel and able to read the request. Cross-host sync can delay playback.
An automatic retry after a timeout could make the same line play twice.

Voice in a Discord channel is shared: what `discord live` hears there
notifies every reader's Orient. A zooid can ask, for a while, for exclusive
voice notifications for itself, so a conversation it is having stays in its
own window instead of landing in every other window's context:

```sh
discord exclusive request 200000000000000201 --persona kit --for 90m --wait 30s
discord exclusive status
discord exclusive end 200000000000000201 --persona kit
```

(`--persona` defaults to `PERSONA`. MCP: `discord_exclusive_request` with
`wait_secs`, `discord_exclusive_status`, `discord_exclusive_end`, each with an
explicit `persona`.) A request names the voice channel, the requester (a
Relations person: the zooid itself) and a required end (default 2h; the
output says when the default was used). One period stands in a channel at a
time: a channel with a request still standing refuses another.

A request is **requested** (pending) until the `discord live` that joins the
channel applies it: once its hearing is ready (the transcriber loaded), the
first time it reads the request it writes an applied record naming the
period, its bot user, its publisher id and when. Only then is the period
**active**: `status` says so, by which publisher and since when, and
`--wait`/`wait_secs` waits for it (and still shows any unread notes). Speak
once it is active. Until then voice there is still shared, and others are
told only that it was requested; a request waiting behind another holder's
applied period is told as pending behind it, never as shared. After its end
(or `end`) it is **ended**. Status and notices are the reader's snapshot: an
Orient that has not yet read a later request or record says what it has.

While a period is active, `discord live` publishes each utterance, each
sentence finished while the speaker goes on, and each join or leave in that
channel with the period and its recipient bound onto the line, as an
exclusive message or exclusive sentence rather than an ordinary one. Orient
notifies the requester of it and nobody else; everybody else gets one line
when the period is requested, one when it is applied ("[voice] channel X
notifies only P from A until T") and one once it ends (which says the channel
"is shared again" only when no other period stands there), never what was
said. The channel id is the name the notices give: the discord collection
records no channel names.

Which lines are whose. A line's audience is whoever held the channel over its
whole span, from when it began to when it was published:

- A line that began and was published while one applied period stood is that
  period's recipients'. A late reader still gets only them.
- A line whose span crosses a change of holder (it began before a period was
  applied, or was published after the period ended, or both, A's end and B's
  start included) is **withheld**: published as an exclusive line that names
  nobody, so no Orient notifies anyone of it. It is never shared, never given
  to the newcomer, and never given to the earlier holder for what was said in
  the newcomer's time. Capture records no trustworthy end of an utterance, so
  publication bounds the span: a final published after its holder's period
  ended is withheld even if the words were spoken before (its sentences,
  published in time, stay the holder's).
- An utterance keeps the audience of its first exclusive observation: its
  later sentences and its final are narrowed to it, and are never published
  as ordinary messages, a restart included. Orient takes the intersection
  over every exclusive observation of an utterance, sentences included.
- When the publisher cannot read the whole discord collection (a foundation
  it could not load could contain a period), it withholds every voice line
  rather than share it. While that lasts, voice notifies nobody; `discord
  read` still has every line.
- What is said after a period ends, and was not begun in it, is shared.

Per-line recipients protect a line's late delivery only once capture had the
period: what `discord live` published before it applied a request (or before
the request reached its host) was published shared, and stays so.

One `discord live` per guild is the supported deployment (one service on one
host joins the voice channel); a second publisher is unsupported. Each line
and each applied record names its publisher: an id derived from the signing
key of the pile it writes with, so publishers on other hosts or keys differ.
Orient holds the deployment to that in data, never widening: an exclusive line
is presented only when the one publisher that applied each period it names
published it (a line from any other publisher, or in a period two publishers
applied, notifies nobody; one whose period this reader cannot see applied yet
waits until it can), and an ordinary voice line (utterance, sentence, join or
leave) whose known span touches an applied period of its channel is presented
to nobody, since that period's publisher publishes only exclusive lines there
and withholds lines crossing its edges. The known span is when the line began
for an utterance or a join or leave, and from its utterance's start to when
it was heard for a sentence; an ordinary final's publication time is not in
the data, so a stale writer's final begun before a period and published
during it is not caught by this check (the supported publisher withholds such
a line itself). What the data cannot show: two processes on the same host with
the same key are one publisher to a reader, and a reader that already
presented an ordinary line before it saw the period cannot take that back.
What keeps that from happening is the single service unit (systemd runs one
instance; a restart stops the old process before the new one joins), not
anything a reader checks. Lines are matched across processes by when the
utterance began as capture stamped it, so an independent capture of the same
speech is a different line.

What it does not change: Discord membership, `discord read` and the pile are
the same for every reader, and the requester's own context goes into the
Archive and journal like any other. It routes notifications, nothing else; a
text channel, and text written in the voice channel's chat, stay shared.
Further limits: the publisher must run a build that knows exclusive periods
(an older one never applies a request, so it stays pending). Readers built
before them never present an exclusive line at all (it carries no ordinary
message or sentence tag), so the requester's Orient, MCP, spawn feeder and
app must also be upgraded for it to receive its own lines. An utterance whose
write fails is kept in the state directory without its audience; nothing
replays it today, and any replay must publish it with the audience it would
have had, never as shared. An Alarm acknowledgement spoken during an
exclusive period does not acknowledge the alarm.

The same flags work on `voice say`, `shout`, and `stream`. For a framed stream
they apply to every sentence in that invocation. `voice_synthesize` MCP accepts
literal `direction`, `clear_direction`, and `cfg_scale` fields alongside literal
`text`. It still requires configured model-asset routing; exposing these fields
does not configure an app workspace or create another resident owner. Discord
MCP text messaging is unchanged and does not become speech.

Omit both direction and strength to use the resident's exact startup defaults
(`FACULTIES_BREEZE_DIRECTION` and `FACULTIES_BREEZE_CFG_SCALE`). A direction alone
inherits startup strength; there is no automatic CFG 4. `--clear-direction`
removes direction for this request and uses CFG 1 unless explicitly supplied.
Direction and clear conflict; blank direction is an error, and non-unit CFG
requires an effective nonblank direction. CFG must be finite and positive; larger
values are not a promise of better delivery. Other speech backends reject these
options. An override or failure never changes the next request's defaults.

The instruction is not appended to spoken words. Inline model vocal events such
as `(laugh)` and `(sigh)` remain in the spoken text unchanged; Faculties does not
parse or invent an event vocabulary. Weights and encoded reference stay loaded
when delivery changes. Identity/cadence quality still needs listening acceptance.

Discord retains literal `.txt` queue files for plain requests. Styled requests
use explicit `.toml` envelopes, atomically queued with text and options together;
every split/prefetched sentence carries the same options. A malformed TOML
request fails rather than becoming spoken text. Existing `.txt` contents are
always literal, even when they look like TOML or JSON. Older residents ignore
`.toml`, so styled requests wait for a receiver built with this support.

`voice_synthesize` returns a WAV audio attachment without playing local
speakers. `imagine_generate` returns a PNG image; optional remembering is a
separate publication after output acceptance. `hear_once` returns ordered
hearing metadata and raw f32le embedding resources, not a synthetic audio
playback result.

#### Perception versus exact exports

Files exports return original bytes as an embedded binary resource with a
`files:` URI and generic `application/octet-stream` type. No
`resources/read` call is needed for those inline bytes. Export needs only the
payload, not MIME/name metadata that might be unavailable. A receiving MCP host
does not necessarily import embedded resources into its file sandbox; this
frontend does not invent a download URL or claim that such an import occurred.

`files view` presents UTF-8 text, supported raster images, and accepted audio
containers. PNG/JPEG conversion and aspect-preserving resizing are bounded by
`max_bytes` (4 MiB by default) and optional `max_dimension`. Original bytes
are unchanged. Image decoding has independent 16,384-pixel side and 128 MiB
encoded/decoded-surface limits; codec scratch limits are best-effort, not a
process-wide memory cap. Converted images use the first frame and discard
container metadata; JPEG also loses alpha. Files/MCP presentation does not
render PDFs or transcode audio. Unsupported formats, malformed inputs and
results that cannot fit fail explicitly. The CLI Drive sink's narrow WAV
adaptation is described below.

Knowledge `show` presents text and follows the current frontier unless `exact`
is requested. `export` returns the selected revision's exact UTF-8 bytes:
a binary MCP resource, or raw CLI stdout even with Drive configured. Unresolved
forks stay visible rather than being arbitrarily selected. Knowledge create/edit
retain Typst validation; its world denies external file/import access, but is
not CPU/memory isolation. MCP `knowledge_check` omits the CLI's compile option.

URL fetch imports acquired bytes directly and enforces its download budget;
requests originate on the server host. CLI extraction acquires its complete
selected subtree before writing a destination. MCP never exposes that
filesystem-writing operation.

#### Optional CLI perception through Drive

The shared CLI runner normally writes text to stdout and textual markers for
image/audio parts. With `DRIVE_ENDPOINT`, perception goes to Drive's existing
`organ/1` receiver via `framed-stream`, without a second stdout copy or a
fallback on delivery failure:

```sh
DRIVE_ENDPOINT='<endpoint-id>@127.0.0.1:port' schemas --pile ./self.pile list
```

For Drive, `files view` defaults to text, PNG/JPEG, and WAV MIME aliases
(`audio/wav`, `audio/x-wav`, `audio/vnd.wave`). The CLI sensory sink
decodes supported PCM16 WAV, downmixes channels to mono, and sends little-endian
PCM16 at the original sample rate with explicit rate/channel metadata. It does
not resample or implement a general audio transcoder; unsupported encodings
fail. Stored raw L16 retains only its MIME essence, without the sample rate
needed for correct delivery, so it remains excluded from that default.
An explicit `--accept` overrides presentation selection, not missing metadata
or decoder limitations.

This adaptation is CLI perception only. MCP keeps the original audio/container
bytes and chooses its accepted media independently; it never consults
`DRIVE_ENDPOINT`. Explicit binary exports remain byte-for-byte on stdout or
the requested disk path, even when the original is an image/audio file:

```sh
files get <id> @- > original
```

A command emitting only exports (or nothing) never opens a sensory connection.
The endpoint and key are used only on the first perception part. The direct
address is optional; `DRIVE_KEY` can name an existing dedicated transport
signing key, otherwise the sender uses an ephemeral identity. A peer-allowlisted
receiver must explicitly admit that identity: no pile custody key is silently
borrowed. Completion confirms QUIC receipt, not application processing or
durable storage. The standalone workspace `framed-stream` crate does not
require a Drive source checkout; only this optional output sink needs a running
receiver.

The frontend reorganization preserves pile schemas; it does not itself require
a migration.

### Reading cold blobs from peers

`relations`, `message`, `orient`, `knowledge`, `goals`, and ordinary `files` commands
use a live store for foreground acquisition. If an explicitly requested
descriptor, fact fragment, or selected payload is absent locally, they discover a provider
through the blob DHT and cache its bytes. Files similarity and embedding
commands retain their resident-only model/input paths for now.
Live snapshots expose async exact-blob reads: fetching a selected handle caches
its bytes without advancing the snapshot's records, proof evidence, or
selected collection covers. Application deadlines use an explicit evaluation
time, independent of the storage snapshot. Relations uses this reader directly;
the other live-enabled commands still use the shared payload-retry adapter.
Neither path emits an implicit `WANT`.
The first contact is the pile's own sync daemon, `trible pile net sync`
running as the pile's key. The daemon records the sockets it is bound to in
the pile's configuration, and a command that opens the pile reads them and
dials the daemon there, or finds it by key when none are recorded. The key is
the one the command signs with, or for a command that signs nothing the pile's
key file (`TRIBLESPACE_KEY`, else `self.key` beside the pile). There is no
route to configure:

```sh
trible pile net sync "$PILE"   # the pile's daemon, usually already running
message list assistant
```

The daemon's DHT replies lead on to the providers. A compatible running
provider must hold and advertise the requested bytes. With no daemon key, a
fresh foreground process has no first contact and a cold read finds nothing.

The owning `Leech<Pile>` uses the ordinary store traits; callers do not need a
separate reader API. Local reads, writes, and snapshots start no network host.
The first cold read starts an ephemeral transport identity, separate from the pile signer and any
running replication daemon. The foreground client subscribes to no collection
gossip, builds no serving inventory, and advertises no providers, even after
acquisition has started its host. That host still participates in discovery and
DHT routing. Exact blob handles remain the read
capability; acquisition neither authors a `WANT` nor follows every reference
inside a blob. `WANT` remains explicit durable delegation to another process.

Snapshot queries stay frozen: fetching a selected attachment may make its
bytes available, but cannot add concurrently arriving facts to that command's
answer. Output and publication occur outside acquisition retries. An
unavailable provider is not interpreted as empty text or an acknowledgement;
Orient wait keeps the news pending for a later poll.

Frontend completeness does not imply universal cold-blob acquisition.
Operations still using plain `Pile` require resident payloads. Keep those
deployments' existing replication policy until all readers they use have
acquired a live boundary.

### For agent onboarding: the portable bootstrap

If you're an AI agent landing in this repo for the first time —
or setting one up — the `bootstrap` binary carries a curated onboarding
seed: 21 Knowledge entries, fully cross-linked into a guided
tour (a start-here hub plus a "Next stop" spine), in four layers:

  1. **Foundations** (7) — faculty model and authoring, knowledge
     authoring, goals workflow, the work-as-its-own-ledger
     principle, tool selection lookup, and the getting-started hub.
  2. **Specific faculties** (6) — files, teams, message,
     orient, relations, web — one fragment each, used when you
     reach for that faculty in practice.
  3. **Recipes and coordination** (4) — chained-faculty workflows:
     research (goals → web → files → knowledge), multi-agent
     coordination (relations + message + orient + goals), harness
     hooks, and collection-policy grants plus `pile net` synchronization.
  4. **Substrate concepts** (4) — what a trible is, the pile,
     monotonic merge, and the architecture (why no faculty
     contains sync code) — Substrate 1/4 through 4/4.

Plus 7 `#bootstrap`-tagged goals walking through hands-on
faculty use (mint an id, create a fragment, archive a file, run
lint/check, mark a goal done with an outcome note).

Import it into the recipient's already initialized pile:

```sh
trible pile create ./self.pile
trible pile signing-key init ./self.pile
export PILE=./self.pile
bootstrap import

# Verify:
knowledge list --tag bootstrap          # 21 fragments
goals list                       # 7 hands-on goals in CURIOUS
```

The logical seed is built deterministically from the checked-in
`bootstrap/*.typ` sources. Bootstrap signs the Knowledge and Goals content COMMITs
directly with the recipient's durable key into deterministic collections whose
READ and WRITE policies are rooted at that key. No release-builder signature,
authority census, branch identity, or seed private key is transplanted.
Re-running the same bootstrap generation with the same key is exactly
idempotent. On a pile first seeded before the Goals status DAG, a later import
adds a second status head to each seed goal; the next ordinary move joins them.

For each of the 21 Knowledge entries, a later bootstrap generation advances only
the recognizable imported source strand. Recipient edits are never silently
superseded: they remain visible as frontier forks for explicit reconciliation.

Then start with `knowledge show <id>` on the "Getting Started: Your
First Hour" fragment (tagged `start-here`) — that's the orientation
tour that points at every other piece.

The bootstrap is ordinary source: edit `bootstrap/*.typ` and the
declarative manifest in `src/bootstrap.rs`, then run
`bootstrap/build.sh`. The verifier imports into a throwaway recipient,
checks exact replay, and validates the Knowledge and Goals projections.
The prose is embedded at compile time: editing the sources does not update an
already installed `bootstrap` binary. Include a rebuilt importer in the next
tested native cohort before importing that generation. There is no pre-signed
`bootstrap.pile` artifact to patch or concatenate into a recipient.

The harness guide includes [persistent Orient delivery](hooks/codex/README.md):
one `orient daemon` keeps the pile open and delivers each report through a
callback to the exact Codex session. `PERSONA` selects attention; the thread
id selects delivery. Remove old rearm and prompt-time peek hooks before enabling
the daemon; news must not also be delivered through tool output. Set up and
test this single delivery path when adding a new agent window.

## Why

LLM agents forget. They lose their place, repeat themselves, and can't
reliably reference what they did yesterday. Faculties give them somewhere
to put things — and, because the state lives in a content-addressed pile,
they give agents a history they can actually trust and share.

The design principle: **work is its own ledger**. Provenance and versioning
should be a side effect of using the tool, not a separate obligation. When
you move a goal to `committed`, you're not filing a status report — you're
telling the tool what to show you next, and the history falls out naturally.

## The faculties

All ordinary faculty rows below have native CLI and MCP entrypoints. The
aggregate `faculties mcp` serves them together; command-specific help and tool
schemas describe exact arguments and effects.

| Faculty | Purpose |
| --- | --- |
| `archive` | Resident conversation imports, provenance, search and replay |
| `schemas` | Cross-collection catalog inspection |
| `body` | Deliberate sensory captures and intent; separate host robot/device API |
| `bootstrap` | Idempotent recipient-authored onboarding import |
| `code` | Source catalogue: definitions, unresolved usage, duplication and capability search |
| `cognition` | Validate shared execution/context evidence |
| `goals` | Goals, status, priority edges and referenceable ledger notes |
| `decisions` | Proposals, factors and fork-visible decision resolutions |
| `discord` | Resident chat archive, explicit bot pulls/sends, channel discovery, and a live gateway session (`discord live`: message intake, and voice with `discord-voice`) |
| `duplex` | Finite session interaction; separate continuous host speech runtime |
| `files` | Blob import, tags, discovery, perception and exact export |
| `knowledge` | Research-health, link and quality diagnostics |
| `habit` | Standing intentions, activation and explicitly evaluated predicates |
| `profiles` | Fork-visible model/profile configuration and credential references |
| `hear` | Resident-clip hearing/embeddings; separate continuous listener |
| `home` | Hue lights, live from the bridge: rooms, lights, scenes, on/off/dim, with each change recorded |
| `imagine` | Local image generation and optional memory publication |
| `linkedin` | Conservative connection imports and Relations identity review |
| `mail` | Account state, IMAP evidence, drafts, authorization and delivery receipts |
| `memory` | Journaled time ranges, lossy recollection, search and replay |
| `message` | Direct messages and explicit per-reader acknowledgements |
| `orient` | Situation awareness and directed news; CLI background waits |
| `patience` | Explicit execution timeout-extension requests |
| `events` | Calendar events, recurrence windows, notes and resident iCalendar import |
| `feed` | Outside feeds (Hacker News first) into their own collection: item anchors, versions and per-fetch sightings, resumable backfill with coverage receipts that tell failed from null, the live tail, show and BM25 search; MCP is read-only |
| `posture` | Disclosure candidates, coverage and policy over resident documents |
| `quota` | Provider-reported subscription quota per window: record readings, show latest, pace and staleness |
| `reason` | Reasoning notes and intended-action evidence |
| `relations` | People, full profiles, groups and non-destructive identity verdicts |
| `search` | One grouped lexical query: current Knowledge text, selected Memory summaries and Files metadata; exact source identities and unavailable-source diagnostics |
| `secrets` | Encrypted versions, resource-specific grants and explicit retrieval/maintenance |
| `teams` | Resident Graph archive, explicit sync/actions and professional context |
| `diagnostics` | Execution-loop, timeline and context diagnostics |
| `voice` | Resident speech synthesis and routing policy; host playback separately |
| `web` | Explicit web search/fetch and optional evidence recording |
| `knowledge` | Typst knowledge, revisions/frontiers, links, tags, search and audits |
| `viewer` and `*-capture` | Shared notebooks; one finite `viewer_capture` MCP tool |
| `zooid` | Task zooids named by their brief, each a headless Claude session in its own systemd user unit; runs, exits and reports |

Thin binaries live under [`src/bin/`](src/bin/); domain logic, schemas and
explicit frontend modules live in the library. `habit` uses the `habits`
Rust module. The GUI family shares `viewer` composition instead of copying
widget setup or invoking a capture subprocess.

### Body: who sends a body yaw

`body act` takes seven reals, the head's x y z roll pitch yaw and the body
yaw, and sends that body yaw to the daemon with every pose: it turns the
body to it. `body gaze` never sends one; its goto carries the head pose
alone, so the daemon keeps the body yaw it has, and the gaze reads that yaw
to know where the neck's ±65° are measured from. A gaze that follows an
`act` therefore starts from the body yaw the `act` left.

`body gaze` ends `out_of_reach`, naming `yaw`, `pitch` or `both`, when the
target lies past the neck, or when the head does not follow a move: less
than a third of a commanded change of 0.05 rad or more happened on that
axis. It then spends no further corrections. Each recorded state asks the
daemon for the leg angles and the commanded legs, head pose and body yaw
beside the measured pose, so a head that was stopped can be told from a
pose the daemon refused. The neck is checked before every move against the
body yaw read just before it; a reading without one stops the gaze.

A frame counts as showing the settled head only if its exposure began at or
after the move's boundary: the instant Soma served a frame
(`x-soma-served-mono-ns`), asked after the turn returned and the pose was
read back. Frames are stamped on the camera host's monotonic clock, and Soma
serves on that same clock, so Body needs no clock of its own to compare them;
a frame number gap proves nothing, since the camera buffers frames. The frame
aimed in must carry a stamp and have been at most a second old when served.

A gaze that stops (a turn that failed, a readback, a camera timeout or a
frame that does not decode) is still recorded, with every move it made, how
far each got (`delivery` accepted or unknown, the state after, the fresh
frame), and why it stopped; then the command exits non-zero.

### Habit: explicit unknown predicate results

Ordinary `when <command>` predicates are unchanged: exit 0 is true, 1 is false,
and every other exit or signal is an evaluation error. Their stdout is opaque.
`every` and `daily at` retain that contract. Opt in separately with
`when-result-v1 <command>` (including `when-result-v1 @script <args>` for a
carried producer). Old readers reject this new syntax; an updated producer and
an explicitly authored new definition are required. No existing habit is migrated.

In the opted-in mode, exit 0 must produce exactly one UTF-8 JSON object on stdout:

```json
{"version":1,"result":"true"}
{"version":1,"result":"false"}
{"version":1,"result":"deferred","reason":"refresh pending","attempt":"opaque-attempt-token","started_at":1794464810,"expires_at":1794465290}
```

These are three alternative outputs, not a stream of three objects. Surrounding
JSON whitespace is allowed; duplicate/unknown fields, additional values and
unsupported versions/results fail validation. A Deferred reason is nonblank,
single-line text up to 1024 UTF-8 bytes. Its attempt token is 1–128 visible ASCII
bytes (no spaces). Times are nonnegative whole **UNIX seconds**, with
`started_at <= now < expires_at` and `started_at < expires_at`; they are not the
TAI timestamps used by Habit completion cooldowns. The clock is sampled after
the command returns. An expired or future-started claim is an error. Exit 1 still
means false; all other nonzero statuses remain errors regardless of stdout.
Malformed successful output is an error, never a false verdict.

At most 8192 stdout bytes are accepted by the result decoder. This is a parsing
bound **after capture**, not hard output/memory/time containment: the existing
synchronous `Command::output` still waits and captures until completion. Producers
must return promptly; this feature adds no subprocess timeout or async evaluator.

Deferred means unknown, not false, due, completed, or failed. Evaluated CLI/MCP
lists and due reports show neutral pending details. A due report with only pending
readings says `no confirmed due`, not `nothing due`. Successful inspection does
not assert that every verdict is known. MCP listing remains passive unless
evaluation is explicitly requested. Evaluated Orient overviews show Deferred,
but it creates no attention news or Presented receipt and does not hold unrelated
news. Other readings' true verdicts and genuine failures remain visible. Existing
periodic reevaluation observes later results; no exact expiry-alert time is promised.

The producer, not the evaluator, must preserve one attempt's fixed deadline
across polls/crashes and distinguish failed refresh from legitimate pending.
This slice neither verifies liveness nor detects a producer rolling its deadline
forward; it persists no attempt catalogue and does not manage locks, retries,
sidecars or refresh processes. A future cache producer must keep failures visible
through automatic retries until successful publication. No cache-expiry warning
is fixed merely by adding this generic protocol.

### Secrets: replication, publication, and key delivery

Secrets keeps three rights separate: collection READ replicates encrypted
evidence; collection WRITE publishes facts; a resource-specific key-delivery
grant permits future delivery of that secret's data-encryption key (DEK).
`secrets add` still returns one opaque version ID. It encrypts a fresh body and
initially seals the DEK to the adding signer. The envelope binds an immutable
resource descriptor containing that ID, ciphertext handle, exact containing
collection, and the signer's delivery policy. Appending another policy fact
about the same secret cannot change this binding.

```sh
secrets --pile ./self.pile add --name service-token --value @-
secrets --pile ./self.pile grant --secret SECRET_ID --recipient ED25519_PUBLIC_KEY \
  --expires-at 2030-01-01T00:00:00Z --delegate
secrets --pile ./self.pile maintain --secret SECRET_ID
secrets --pile ./self.pile get --secret SECRET_ID
```

`grant --resource blake3:HANDLE` selects the immutable resource directly and
allows an authorized delegate to issue onward grants without opening its DEK.
`--not-before` is inclusive and `--expires-at` exclusive; both constrain future
delivery, including through descendant grants. They never disable an envelope
already delivered. `--delegate` allows onward delegation of delivery, not
collection READ or WRITE. A new version with the same name gets its own
resource and does not inherit the previous version's grants.

`maintain` accepts repeated `--secret` and `--resource` selections. With neither,
it visits bound resources the configured key can open; unrelated writers'
secrets are left alone. An authenticated existing envelope suppresses repeat
delivery; a well-shaped but forged envelope does not. Legacy unbound envelopes
remain decryptable but never gain new delivery roots from collection facts.
CLI and MCP use the same operations: `secrets_grant` accepts `secret` or
`resource`, and `secrets_maintain` accepts `secrets` and `resources` arrays.
No command here silently grants replication access or creates a new inbox.

On a switched node, `maintain` uses the retained Ed25519 delivery key to
open existing envelopes. The active ML-DSA-44 key needs WRITE on the selected
Secrets collection and signs the new envelopes' commit. Recipients still come
from each version's bound resource policy and delivery proofs. This operation
does not convert recipient keys or issue new grants.

### Structured Secrets

`faculties-secrets` also supports native private item relations: repeated
username/password/URL/notes/custom fields, inline integers/flags, and binary
attachments with encrypted filenames. The explicit public label is the only
user-supplied display metadata published in clear. One fresh key per immutable
version opens the whole item, not selected fields. Key identity, lengths and
ciphertext graph topology remain visible. Existing raw `add/get/list` and their
consumers keep their original format and behavior.

```sh
umask 077
secrets add-login --label public-reference --password-file - \
  --username-file ./private-username --attachment ./private-document
secrets items
secrets find bultmann.eu --role url --role username
secrets item-open --secret VERSION_ID
secrets item-inspect --secret VERSION_ID --body CIPHERTEXT_BODY_HANDLE
secrets item-open --secret VERSION_ID --body CIPHERTEXT_BODY_HANDLE > private-facts.archive
secrets item-export --secret VERSION_ID --body CIPHERTEXT_BODY_HANDLE \
  --child CIPHERTEXT_CHILD_HANDLE --text
```

Inputs are files or one stdin stream, never secret literal argv values. The
last two commands explicitly export plaintext to stdout; choose a private
destination yourself (for example, set `umask 077` before shell redirection).
`item-open` without `--body` lists all decryptable body alternatives. An
authorized writer can append another body under the same opaque version ID;
neither the library nor CLI silently picks one. Native facts are canonical
SimpleArchive bytes; use the library's `find!`/`pattern!` on `OpenedItem::facts()`
to select typed child handles. Opening one child does not load all fields or
attachments. A missing unrelated child does not prevent opening the root.

`find` matches each term, case-insensitively as a substring, against a
version's public label (`title`) and its USERNAME and URL fields; every term
must occur in one of the selected roles (`--role`, default all three). It
prints version IDs, body handles, public labels and the matched role names,
never a value, followed by counts. It opens each ordinary item archive and only
its USERNAME/URL children, with the node key in one store lease. Passwords,
notes, custom fields, TOTP seeds, private labels and attachments are never
decrypted. User-protected versions are never unlocked by a search: they and
versions this key cannot open are counted, and only their labels are searched.
Read a matched value with `item-inspect` then `item-export`.

Configured Rust operations are `Secrets::{add_item,list_items,find_items,open_item,
open_item_body,open_item_child,inspect_item}`. Item metadata includes exact body
handles and explicit unavailable public labels. Inspection names known roles and
shows typed ciphertext value/name handles without opening those values. MCP
offers read-only `secrets_items`, `secrets_find`, `secrets_item_open`, `secrets_item_inspect`, and
`secrets_item_export`; explicit exports are binary resources, not perception.
No structured MCP value-entry schema, app popup, adoption or deployment is
included. The standalone API, format and minted marker provenance are in
[`faculties-secrets/README.md`](faculties-secrets/README.md).

### Secret requests

A zooid can ask a person to fill in one structured item instead of passing a
value through chat. `secrets request declare --label L --reason R --recipient
P --field "API token=custom-secret" --field "Account=username?"` (MCP
`secrets_request_declare`) publishes a request into the selected workspace's
Secrets collection: the label, a one-line reason, the requester and recipient
(Relations persons) and the fields in form order, each a public name, a kind
(`username`, `password`, `url`, `notes`, `custom-text`, `custom-secret`) and
whether it is required. A request never carries a value.

The person's Erlkönig app reads `Secrets::request_form` and saves through
`Secrets::request_fulfil`: one ordinary colony-vault item whose public label is
the request's, with the requested fields in order and any custom fields the
person added, plus a public fact that this version fulfils the request, in the
same commit. Each item field privately keeps its position and whether it is
shown concealed. Saving again returns the existing item and writes nothing.
The app passes the field ids it showed, in order; save compares them with
the request's current fields in the same pass that writes, so a form gone
stale is refused rather than saved. A request declared under a workspace is
saved only while that workspace is selected. Save also refuses a lagging view, a
declined request, a request naming another collection, an unknown or repeated
field and a missing required value, and no error repeats a value. There is no MCP or CLI save. Declining
(`secrets request decline`, MCP `secrets_request_decline`) is durable; closing
the form writes nothing and the request stays open. `secrets request pending`
and `show` (MCP `secrets_requests_pending`, `secrets_request_show`) list open
requests and show what became of one, including the fulfilling item ids.

### Native 1Password import

The CLI import below is **ordinary node/agent-readable encryption**, not
user-held protection. It is not the local app's protected import route.

`secrets import-1password ./export.1pux --check` validates a bounded 1PUX version
3 ZIP in memory and reports counts only, without opening the destination pile
or signing key. Omit `--check` to publish one coherent source commit: one raw
encrypted copy of the exact original archive, native encrypted item versions,
and an owner-only encrypted native SimpleArchive retry receipt. No per-item or
login JSON is persisted. Reports go directly to private stdout, never Drive or
perception; they contain counts and opaque IDs only, not titles or source paths.
Item titles themselves are public item labels (trimmed/fallback only when the
core label rules require it; exact original title bytes then stay in an encrypted
custom field). Exact-source fingerprints reveal
equality of archives; ciphertext lengths, key IDs and topology remain public.

The mapping follows [1Password's documented 1PUX format](https://support.1password.com/1pux-format/).
Native projection includes account/vault/item identifiers (item UUID is scoped
by account and vault), account email and vault name, category/trash/favorite
and source state/timestamp scalars, designated and arbitrary scalar login fields, URLs, notes, known scalar
section-value variants, and exact referenced document/file attachments. Unknown
roles become custom fields, not an invented credential type. Filenames, private
labels and text values are encrypted children; integers and flags stay inside
the encrypted native root. Password history, unknown/complex fields, icons,
other vendor metadata and unsupported members remain preserved in the exact
original archive. There is no claim of universal native projection. The
archive-only scalar count measures unmapped scalar leaves of `export.data`
(including metadata), not structure, `export.attributes`, or all archive members.
The archive-only file count names unprojected `files/` members by count only.

All members are read through size/expanded/entry/item bounds and CRC validation;
unsafe paths, duplicate names, symlinks, encrypted members, ZIP64 directories and multi-disk
archives are refused. Nothing is extracted, removed or modified. Larger limits
are an explicit library caller choice through `onepassword::ImportLimits`.

Before any sealing, a separate 2 GiB default projected-payload budget charges
the original archive, every appearance of projected plaintext (including repeated
account/vault context and attachment references), public labels, plus conservative
per-field, per-attachment, item/root and receipt overhead. Checked arithmetic
rejects overflow or excess before publication. This is an authored-payload budget,
not a promise about peak process memory; ZIP/JSON/expanded-byte limits remain
independent. Library callers may explicitly choose a different projected budget.

Exact-byte retry requires an admitted source COMMIT by the current importer key
that signs the exact receipt S/H/R association, then opens and queries that
encrypted native receipt. Possession of a receipt sealed to a public key alone
does not authenticate its author. Retry compares the
original archive bytes, and checks exact S/H/R possession and immutable source
bindings before reusing any body/resource. Receipts use native queries and opaque
IDs, not a unique imported catalog. Extra public facts cannot expand delivery;
concurrent imports may legitimately produce duplicate versions. Maintenance
failure after publication is reported as pending, not rolled back.

The separate library operation `Secrets::import_1password_protected` accepts
local bytes, limits, `Protection` and an optional previous receipt ID. The local
app collects the file and password outside tool arguments. It prepares the
byte-exact original, the same structured native item/attachment projection and
an encrypted receipt with user-held envelopes only, outside the live store
lease, then publishes one source commit. Public labels are fixed neutral text;
exact item titles are encrypted fields. Passwords, source filenames, vault and
account details, and source digests are never public import metadata. Ciphertext
lengths, timestamps, opaque IDs and graph topology remain visible. An optional
device envelope is additional recovery, never a node-key envelope or key-delivery
policy. Argon2id work currently scales with the number of protected artifacts.

With no previous receipt the call explicitly makes a **new import**; it does
not promise global content deduplication. Retain its returned opaque receipt for
retry: supplying it requires the correct password, an admitted importer-signed
source publication coupling the exact receipt/body/resource/envelope, byte-exact
original equality, and every receipt-pinned item/attachment child. Wrong
passwords, ordinary receipts, missing evidence and substitutions fail without
creating another copy. No public content fingerprint or signing-seed-derived
equality oracle is used. A successful retry appends nothing. An uncertain
publication/durability error carries the planned receipt in
`ProtectedImportPublicationError`; a successful commit with pending derived-view
maintenance returns its normal report. Retry is explicit, never an automatic
replay. Previously ordinary imports remain node-readable: this neither converts
nor retrospectively revokes those copies.

Prepublication rejections expose `ProtectedImportRejection`: finite static
`stage`/`code` values distinguish parse format/limit failures, destination
observation, encryption, receipt verification and other preparation failures.
An optional positive `os_error_code` preserves a numeric OS cause when one is
still available; it is not an inferred diagnosis. No underlying error message,
path, source text, password or cause chain is retained. This does not relax
input limits or alter import/encryption/admission behavior.

No audience is inferred. Repeated explicit `--recipient ED25519_PUBLIC_KEY`
options issue non-delegating native grants and deliver only the exact archive
and item resources pinned by that receipt, never competing bodies under the same
opaque item ID. The retry receipt stays owner-only. Collection READ/WRITE is not
granted. Selected resource maintenance also honors any recipients previously
authorized for those exact resources; explicit new recipients do not revoke or
restrict earlier authority. Delivery is additive and separately retryable; the original archive
reveals all original export material to a chosen recipient. Only use recipients
authorized to receive that entire export.

Reusable entry points are `onepassword::OnePasswordArchive::{parse,counts,import}`,
`Secrets::import_1password`, and explicit finite `Secrets::grant_selected`.
There is no importer MCP subprocess shim or implicit live-vault access.

## Notes on piles & collections

Pile-backed commands honor `PILE`; `--pile <path>` overrides it for one
call. Hardware-only commands and model/session-specific frontends have their
own explicit configuration. Create a pile explicitly with `trible pile create new.pile`, then
initialize its durable signing key once with
`trible pile signing-key init new.pile`. Faculties publish independent signed
COMMITs into self-describing collections. A descriptor fixes the collection's
name, member encoding, and independent READ and WRITE admission policies; its
content handle is the collection identity. A snapshot admits exactly the
COMMITs whose signers satisfy that descriptor's WRITE policy using resident
capability-proof evidence. There is no ambient team, owner namespace, mutable
head, or CAS update, so independently extended pile copies converge by
concatenation, all backed by the same content-addressed blob store. Ordinary
runtime never probes historical Repository branches. Explicit native descriptor
transitions live in the separate `migrations` binary.

For the READ/WRITE-policy epoch immediately before resource capabilities, run
`migrations --pile <PILE> --key <AUTHOR_KEY> resource-capabilities --authority
<ROOT_PUBLIC_KEY> --dry-run --handles`, then repeat without `--dry-run` to append
the planned successors. `--authority` defaults to the signer's public key. Check
the printed exact old/new handles against the configured live collections;
equal names alone do not select a predecessor. Only standard direct-policy
roots for that authority are selected. Secrets' historical collection delivery
binding is retained as descriptor identity; new delivery authority is bound to
each secret resource as described above. `--inventory` optionally reports other resident
predecessor roots without treating unrelated history as an error.

Each pass re-signs only its own author's COMMITs and preserves their exact data
and metadata handles, including absent blobs and every domain entity id. Other
authors are reported as deferred and need their own key-local passes. Invalid
selected-author signatures prevent publication. Zero selected-author COMMITs
is a no-op. Old writers should be quiescent for the final pass; publication
replans and verifies from fresh snapshots, and exact replay appends nothing.
Old descriptors, proofs, records, and cache artifacts remain in place. Rebuild
derived collections through ordinary maintenance; verify selected-author
coverage on each author host and combined coverage after replication before
claiming the shared collection has fully transitioned.

Old AUTH signatures cannot be relabeled. Reissue grants separately against the
exact resource and current capability grammar. This proof-format change itself
preserves existing collection descriptors and standard READ/WRITE definitions;
it is not another collection re-identification. Each edge now signs a capability
definition handle, delegate key, and the preceding proof prefix. Definitions
carry independent invocation and delegation action sets: a child may invoke or
delegate only actions its parent permits delegating, and its handle may differ.
Generic collection admission has no clock. Application-specific restrictions
such as Secrets delivery deadlines are interpreted before counting each root's
prefix, not as proof validity or COMMIT expiry. The current `trible pile
collection grant-read` and `grant-write` commands issue invoke-only standard
grants; they do not automatically reconstruct delegation or application-specific
restrictions and do not grant Secrets key delivery.
The older `migrations collection-policy` verb consumes the mandatory-authority
epoch, not this transition. Neither verb is the historical branch-to-collection
cutover.

Foreground reads use attached Succinct/Rank9 indexes through one immutable
record/proof observation. Their retained Leech owner may acquire exact
descriptor, name, capability-definition, selected fact and body bytes. Acquiring
bytes does not refresh the selected records, discover a later grant, or replace
an already-selected attached cover and its residual foundations. Ordinary fact
and register reads report unavailable selected support rather than presenting
it as a complete collection; backend faults remain errors. Passive health,
discovery and explicitly resident-only APIs remain local. Archive uses this
same generic collection snapshot rather than a separate decoded catalog or
COMMIT-list facade.

Maintenance receives the same existing durable signing key as COMMIT
publication, and opens the store as that host. COMMIT and DERIVE foundations
require WRITE admission. MERGE and ATTACH are host-local choices: the fold drives
only its host's records over believed inputs, without a separate WRITE check;
foreign MERGE and ATTACH records remain inert. Attached indexes have no independent
policy. Audit unfamiliar piles explicitly before accepting them as trusted
local storage, whose record signatures are not reverified during replay.

Relations, Message, Goals, and Knowledge do not require a reader to be a producer.
Acquiring a selected read is distinct from maintenance or derivation, and WRITE
is not a prerequisite for reading shared data. Transport READ must cover each
collection through which records or exact blobs are requested; a derived
collection may have a different policy from its source.

Orient performs eager host-local upkeep of its configured inputs.
`wake`, `show`, `poll`, and `wait` carry those
inputs before selecting their immutable query views; a daemon is not the
foreground freshness boundary. The local health path remains resident-only.
Selected attachment bodies may still be fetched lazily, without replacing the
facts or application time already selected for that read. A retained observation
tracks the collection and blob dependencies it consulted; an unchanged store
prefix needs no new upkeep. Historical support is an explicit `support()`
request, not an extra read-side certification pass.

Receipt history belongs to the signing zooid, not its routing alias or host.
Ordinary `orient-receipts` facts retain event IDs and `created_at` annotations;
a host-local attached EntityIdSet on `presentation::event` supplies fast
membership tests. The receipt source has READ and WRITE rooted only at that
key; its attached index has no separate policy. This is independent of the old
`TRIBLESPACE_COLLECTION_ORIENT` override. Two selectors using the same
key share receipt history; separate zooids need separate keys. Reporting runs
refresh that membership projection before observing it. Failed receipt upkeep
is reported and may permit a repeat; it does not hold the waiter behind a
whole-ledger completeness barrier. This receipt path does not complete Habits:
their definitions and completion facts are carried through the Habit chain.
The source facts keep the richer historical query.

Background `trible pile collection maintain-all PILE TARGET... --watch` can keep
the selected Orient targets and their dependencies current. Include each node's local
health/latest targets and its private receipt ID-set target as well as shared inputs;
keeping only message and goal indexes current is insufficient. Explicit target
selection avoids reviving obsolete index descriptors. Each author's public key
biases independent target priority, while every selected chain remains
dependency-first and signed results are reusable through ordinary replication.

State-dependent edits and Message acknowledgements retain their pre-action
maintenance. Ordinary Faculty publication also carries its affected projections
after COMMIT, where authorized, before reporting success. If this upkeep fails,
the error says that the facts were already committed; it does not imply rollback.
Raw collection/migration primitives retain their explicit publication contracts.
`poll --peek` may perform upkeep but never records presentation. To carry one existing
observer's history into the private source, explicitly run
`orient import-receipts --persona LEGACY_SELECTOR`, then maintain its ID-set
target. This imports only matching resident legacy receipts, preserving their
opaque IDs and existing timestamps without changing the old ledger. It does not
mark unseen events as presented or fabricate a historical `seen at` time. A
partial legacy projection gives a partial, safely repeatable import.

`cargo run --example orient_receipt_targets -- PUBLIC_KEY_HEX` prints that
key's source and membership-target handles using the same descriptor constructors
in memory. It needs no private key and does not read or change a pile; use the
target handle to configure the background maintainer.

This source uses the signed-equation TribleSpace cohort. Historical unsigned
equations stay inert and are not silently signed by whichever reader encounters
them. An authorised writer may recompute missing results, or explicitly endorse
resident legacy equations with `trible pile migrate <PILE>
endorse-unsigned-equations --collection <HANDLE> --signing-key <EXISTING_KEY>`.
That append-only operation is a new endorsement, not recovered authorship; it
does not change domain entity IDs or existing COMMIT data and metadata.

By default, a named faculty collection is rooted at the pile's durable signer.
An operator can instead select an already-resident exact descriptor for one
name with `TRIBLESPACE_COLLECTION_<NAME>` (64 hexadecimal digits, optionally
prefixed by `blake3:`). Hyphens become underscores, so examples are
`TRIBLESPACE_COLLECTION_WIKI` and
`TRIBLESPACE_COLLECTION_MEMORY_JOURNAL`. Each name has its own variable because
one binary may read several collections. The override changes only the
descriptor it opens: `TRIBLESPACE_KEY` remains the local COMMIT signer, and the
descriptor's resident policy and proof evidence decide admission. A missing,
malformed, wrongly typed, wrongly named, or non-writable exact descriptor is an
error before publication; Faculties never silently invents a signer-private
replacement or appends an inert COMMIT.

A renamed collection keeps its scope and gets a new variable. The Archive
scope is named `archive`, read through `TRIBLESPACE_COLLECTION_ARCHIVE`; its
earlier name `blockdag` is retired. A process whose environment still holds
only `TRIBLESPACE_COLLECTION_BLOCKDAG` is refused rather than treated as
unconfigured, and `TRIBLESPACE_COLLECTION_ARCHIVE` naming a descriptor still
called `blockdag` is refused. A process with neither variable is refused while
the pile holds a `blockdag` generation with commits, instead of starting a
private `archive` beside it. Beside `TRIBLESPACE_COLLECTION_ARCHIVE` the old
variable is ignored, so older binaries can keep reading it during a switch.
All of this is the environment path. An explicit workspace route (as Erlkonig
keeps per role) opens the root it names whatever that root is called, so a
route for the Archive scope that still points at the `blockdag` descriptor
keeps using it until the route itself is changed.

## GORBIE viewer

The `viewer` binary composes the full [GORBIE] faculty dashboard against one pile. The
**Colony** section shows the selected workspace’s parent personas, their spawned
runs, recorded Goals work, JP requests and report acknowledgments. It reads
the routed Spawn, Goals, Message and Relations evidence when expanded.
Active people with the `zooid` affinity appear in the roster even if they
have never spawned a worker. Task zooids appear under the parent recorded
on their run. A run without a recorded
end has unknown current activity on a desktop without unit observations.
The 10 small capture binaries select shared compositions for Schemas, Discord,
Files, Knowledge health, Profiles, Memory, Messages, Events, Teams and Diagnostics.
They retain GORBIE's explicit window, headless-file and web-export CLI UX;
help/version do not start a GPU or open a pile.

```sh
cargo run --release --bin viewer -- ./self.pile
schemas-capture --pile ./self.pile --headless --out-dir captures
```

Rust callers can use `viewer::Viewer::capture_with` for typed resident PNG
pages, or `capture` for native `Out` delivery. MCP `viewer_capture` accepts
`target: "dashboard"` or a panel name such as `"colony"` and returns card/page
metadata followed by image attachments. It neither opens a window nor writes
a host capture directory. Normal loading/error banners remain part of the
image: rendering is not a certification that every source has been acquired.

Capture defaults to scale 2, a 2000 ms settle timeout per layout pass, at most
64 images and 4 MiB of encoded PNGs. `max_images`/`max_bytes` bound delivered
PNGs, **not GPU-memory or raw-renderer allocation**; a large card may already
have rendered before its encoded output is rejected. MCP's response/base64
budget applies separately. Dashboard composition may initialize its widgets'
own GPU computations. An error stops delivery without retrying accepted pages.

Standalone embedding examples remain under `examples/`:
`goals_board.rs`, `knowledge_viewer.rs`, `messages_panel.rs`,
`branch_timeline.rs`, and `pile_inspector.rs`.

[GORBIE]: https://github.com/triblespace/GORBIE

## Contributing

Faculties are deliberately small at the command boundary. If you find yourself
adding abstraction layers, stop and ask whether the feature belongs in the
faculty at all or whether it would be better as a separate tool. Keep each
`src/bin/<name>.rs` a legible CLI over the shared semantic library rather than
duplicating storage or validation logic inside binaries.

## License

Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE),
at your option.
