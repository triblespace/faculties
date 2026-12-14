# Changelog

All notable changes to this project will be documented in this file.

## Unreleased

- A new zooid's name comes from its brief (its hash as two proquints); the
  spawner no longer chooses it. `zooid spawn --name` and the `zooid_spawn`
  tool's `name` address someone already here: a zooid that exists
  (re-declaring, moving, a new brief, slots and occurrences work as before),
  or an active Relations persona of that label that is not a zooid yet, such
  as a window, which becomes one under its own name. Any other name is
  refused and nothing is written. `zooid goal` and `zooid_goal` take no name:
  a goal's zooid is a new zooid. Any zooid now takes a brief revision
  (`zooid brief`, or a spawn by name with another brief), including one named
  by its first brief's hash: the name claims nothing about its brief now.

- `knowledge create`, `edit`, `import` and plans write `#link("wiki:…")` as
  `#link("knowledge:…")`. Labels, bare mentions and raw text keep their bytes,
  stored pages are not touched, and `wiki:` links keep working. `knowledge lint`
  counts the pages that still link the old way; it neither fixes them nor fails.

- Archive BM25 attachment upkeep prices distinct referenced text blobs before
  tokenizing them. Bounded upkeep can descend a small fact node that refers to
  large texts, rather than building its entire index in one allocation-heavy
  step. Missing text stays a dependency; oversized individual foundations retain
  the core's forward-progress exception.

- `faculties maintain --declared` answers resident WeMM queries while a long
  backlog is derived (goal 936ded41). A maintenance call now derives for at
  most `DERIVE_BUDGET` (1 s) and stops at the next foundation, through
  TribleSpace's `Budget::Time`; the pass is then due again at once,
  and queries are answered between passes. A WeMM foundation takes seconds,
  so a query waits about one foundation instead of the whole backlog (on
  10 Dec about 4,500 Discord foundations at 5 s each, and every `similar`
  query timed out). Lagging indexes now take turns, one call each per pass.
  A model waiting for the one slot does not take it while the bound model's
  backlog is under way, so two models do not swap binds at every
  foundation. Not one foundation per pass: a restart reads every foundation
  of the source again. Over 2000 cheap foundations (debug build) one call
  took 13.4 s, the 1 s budget 18 passes in 52 s, and one foundation per
  pass had not finished after 26 min. The non-declared `maintain` path
  still derives a whole backlog per call.

- Mail is indexed like the other collections (goal dba27a9d). `mail search
  QUERY` now ranks by BM25 word tokens over parsed subjects (weight 1.0) and
  bodies (0.5), so "march invoice" finds "Invoice for March"; `--literal`
  (MCP `literal: true`) keeps the old exact semantics, every message whose
  subject or body holds the query as a case-insensitive substring (an
  invoice number, part of an address or of a compound word), served from
  trigram covers and confirmed on each candidate instead of a scan. The four
  covers are attached collections of the generic `TextAttributeToBm25`
  mapping (word and trigram tokenizers, subject and body): no new mapping or
  id. `mail index` registers them and covers the mail already held, once;
  each fetch keeps them current afterwards. `mail similar --text` and MCP
  `mail_similar` rank by meaning over the same texts (WeMM, derived by
  `faculties maintain`), and universal `search` gains Mail as a fourth
  source, opening each reading with `mail_show`.

- Codex import goes on past a damaged line (JP, 2026-12-07). A complete line
  that is not JSON (a torn write from a full disk, a run of NUL bytes) is left
  out and the import continues with the records and files after it. The receipt
  names it by place only: `recovered_retries=` and `unreadable_lines=` on the
  stats line, then one line each naming the session, file, line and byte range.
  A torn line followed by its complete retry (same ordinal, and the torn bytes
  after the timestamp are an exact prefix of the retry's) is `recovered:`, with
  the retry imported. Anything else is a `warning:` that what the line held is
  not known. Valid JSON the importer cannot hold (a number out of range, nesting
  past 127) is still refused, now with its line and bytes. Source files are
  never changed, and a live tail still waits.

- Exclusive voice notifications (goal a5a1a746). Voice in a Discord channel
  stays shared by default; a persona can ask for a temporary exclusive period
  for itself: `discord exclusive request <channel> [--persona P] [--for
  DURATION] [--wait DURATION]` (default 2h, said in the output), `end`,
  `status`, and MCP `discord_exclusive_request` (with `wait_secs`),
  `discord_exclusive_end`, `discord_exclusive_status`. A request is pending
  until the `discord live` joined to the channel applies it once its hearing
  is ready (`discord::kind_exclusive_voice_applied`, naming the period, its
  bot user, its `discord::publisher` and when); status shows requested
  (pending, or pending behind the period holding the channel) / active (by
  which publisher, since when) / ended, and one period stands in a channel at
  a time. While one is active `discord live` binds the recipients onto each
  utterance, sentence and join/leave, as `discord::kind_exclusive_message` /
  `kind_exclusive_sentence` (with `discord::exclusive_period`,
  `discord::addressee` and `discord::publisher`), never
  `archive::kind_message`, so readers built before them don't present them.
  A line's audience is whoever held the channel over its whole span, from
  its start to its publication: a line crossing a change of holder (into a
  period, out of it, or from one holder to the next), or published from an
  incomplete read, is withheld (an exclusive line naming nobody); an
  utterance keeps the audience of its first exclusive observation and is
  never published as an ordinary message after it. Orient presents an
  exclusive line only to a reader named on every exclusive observation of
  its utterance, sentences included, and only when the one publisher that
  applied each of its periods published it; an ordinary voice line whose
  known span (its start; a sentence's start to when it was heard) touches an
  applied period of its channel is presented to nobody.
  One `discord live` per guild is the supported deployment; a second
  publisher is unsupported. Everybody else gets a requested, an applied and
  an ended line, never content. An end record ends a period no earlier than
  it was written. New attribute `discord::publisher`
  (6BB13C6D2A67FF13AFD9193FA1B59428).

- An agy context ends at its first compaction, or when agy reports it full,
  and no longer at a forecast (goal 41a05e36; JP, 5 Dec 2026). The predictive
  limit is gone: `LARGEST_STEP_SEEN` (86,616), `LAST_OUTPUT_FLOOR` (37,214),
  the growth and output bookkeeping and the wake-read exemption, which ended
  a 512,000-token context at 388,170. agy still compacts only at 100% of the
  window (`COMPACT_AT`). The hooks, the feeder and settlement read the
  context's own part of the transcript (from the byte a continued
  conversation launched at; the hooks get it in their name,
  `agy-tool@<from>`), and the context is over at agy's `CHECKPOINT` record,
  at a model call that read less than the one before it (the fallback), or
  at an agy error saying the context is full or its compaction failed. Once
  it is over, the call's tools are refused and PreInvocation ends the run
  before another model call; a capacity, transport or tool error ends
  nothing. Settlement tags such runs `TAG_COMPACTED_RUN` or the new
  `TAG_CONTEXT_FULL_RUN` (`FD408C05B074EFE92967DC564EB5AFA7`) and no longer
  writes `life_occupancy`/`life_limit`; older runs that carry them still read
  as ended. A conversation with any such record, or a summary anywhere in
  its transcript, is never continued.

- Posture's reads are stored-only (goal 66b1b2d0). A read goes through each
  scope's stored Rank9 index and registers, attaches, ensures and maintains
  nothing; the writers already attach and seed through `ensure_downstream`,
  and the maintainer does the rest. `posture list` and `posture vocab list`
  are noted reads: they answer from the stored index and name what it does
  not reach yet (`Posture::list` and `Posture::vocab_list` return `Noted`).
  The checks that decide something stay strict and refuse a lagging index by
  name: scan, the git hook, sweep, semantic, exemplar, and vocab add and
  release. A test holds that such reads leave the pile byte for byte
  unchanged, name an unattached scan as the listing's lag, refuse a vocab
  add over an unattached term, and read both once `maintain_downstream` has
  run.

- `storage::stored_facts_read` with no stored index now names every
  foundation the source admits as unread, whether its bytes are here or not
  (goal 66b1b2d0). It used to name only the resident cover, so a source whose
  one commit was away read as empty and complete, and
  `stored_facts_complete` let it through. A test with one foundation
  resident and one away holds that both are named and the strict read
  refuses them.

- `Orient::wake_pairs_controlled(options, out, AcquiringReadControl)` (goal
  c61ba0a9): the native wake pairs under the caller's cancellation and
  deadline. The wake and a directed wake's WeMM scoring borrow the shared
  store for each operation only, so other callers proceed between them; a
  cancelled or expired wake returns `AcquiringReadInterrupted` itself and
  writes nothing. `Orient::wake_pairs` takes the same path with a control
  that never fires. The text `orient wake` still runs in one borrow.

- `storage::stored_facts` reads a source through its stored Rank9 index and
  nothing else (goal 150068d4). The index is found among what the store lists
  as attached to the source (`attached_to`, then `Collection::open`), so the
  read registers, attaches, ensures and maintains nothing and serves a
  read-only store. What the stored cover does not reach yet is the
  observation's residual: `acquire_attached_facts` refuses it by count and
  name, `acquire_attached_facts_noted` reports it. A source with no stored
  index is refused as `NoStoredFactIndex`. Tests hold that such reads leave
  the pile byte for byte unchanged with the maintainer paused, name a
  one-commit lag before and after a restart, and read the new commit once
  `maintain_downstream` has run.

- A fed agy context that its feeder had stopped after closing its input at
  the context limit now counts as ended at its limit when settlement
  recorded its context past the limit (`stopped_at_its_limit`), so its next
  context starts by itself (goal 74a01013). In runs 8118a74c and e90ba275
  (3 Dec 2026) the transcripts show the limit hook denying a tool call and
  ending the turn; agy then did not exit because a background task of its
  was still running, and in e90ba275 the task's completion set off a loop of
  terminated invocations. The five-minute bound stays, a stopped run below
  its limit is still not clean, and agy's interrupted result is still never
  read as the hook's end. Settlement records what the run's own transcript
  shows: `TAG_HOOK_ENDED_TURN_RUN` (the hook's terminate step) and
  `TAG_TASK_UNFINISHED_RUN` (a background task that had not reported back),
  and `zooid show` says so. The guard against contexts that keep ending
  within minutes no longer counts a stopped context's grace.

- A fed resident's feeder now bounds its agent's end (goal 74a01013). After
  it closes the agent's input at the context limit, `zooid feed --agent PID`
  (the unit script passes `$$`, which the exec makes the agent's pid) waits
  `INPUT_CLOSED_GRACE` (five minutes) for the agent to exit. If it is still
  there, the feeder tags the run `TAG_STOPPED_UNEXITED_RUN` and only then asks
  for the unit's ordinary stop (`Launcher::stop`, `systemctl --user stop
  --no-block`). Such an end was never clean (superseded above): `zooid show`
  says the agent did not exit after its input closed.
  agy's result after a stop (`finished_reason` `interrupted`, carrying the
  limit hook's stale error) is no longer read as the hook's end. Run e790ebeb
  (1 Dec 07:03Z to 2 Dec 23:53Z, 2026) wrote empty error steps for 40 hours instead of exiting,
  and its stop was then settled as a clean limit end. A despawned zooid's
  feeder has no such deadline: hooks don't refuse tools after a despawn, so
  a long turn there can be ordinary.

- `code ingest` reuses stored Rust bindings instead of resolving every
  occurrence of each new scan (goal f078f048). An answer that read nothing
  but its own file is kept for every unit a resolved scan already held. A
  cross-file binding is kept when exactly one stored binding for the
  occurrence still holds: its present and absent paths match, and each name
  fact it relied on is either recorded as declared by the unit now at that
  path or, evaluated on that unit's new text (`Resolver::name_fact`), has the
  stored outcome; that unit then gets its `declares` fact. No match, several
  matches, or a text that cannot be read means the resolver runs. The ingest
  report says how many occurrences were resolved, reused and rechecked, and
  how long the walk and the resolution took. `IngestOptions::fresh_bindings`
  resolves everything (library only; the comparison switch).
  `tests/code_incremental.rs` holds reuse against resolving everything over
  ten revisions of a fixture.

- `code` reads take the stored indexes only, and `code ingest` keeps them
  current (goal 40638d4d). Every read (`find`, `uses`, `show`, `search`,
  `candidates`, `share`, in the CLI and over MCP) used to maintain the
  Succinct and Rank9 fact indexes before answering. Now a read publishes
  nothing. A foundation no stored index reaches is named in the answer's
  notes. Each ingest commit runs `storage::ensure_downstream`, which also
  keeps the two BM25 covers current once `code index` has registered them,
  so `code index` is only needed once. Removed `code::ingest::ensure_facts`
  and `code::ingest::ensure_local_with_storage`: unused, and they maintained
  on a read.

- `code ingest --ref NAME` (repeatable; `refs` on `code_ingest`) marks a
  scan as catalogued for a ref such as `main` or `lane/x` (JP, 1 Dec: "having
  the ability to search what you're currently working on is one of the main
  niceties"). The ref is its own small entity, core `{scan, ref name}`, so the
  scan's identity is untouched and one commit on `main` and on a lane is one
  scan with two marks. The default view of `find`, `uses`, `search` and the
  rest is now, per repository, the scan most recently marked `main`, so a lane
  commit catalogued later no longer becomes everyone's answer; a repository
  with no scan marked `main` answers from its newest scan, and the "searched"
  line says so. `--at [<repo>@]ref:<name>` answers from the scan most recently
  marked with that ref. A mark is stamped only when its scan is not already
  the newest one for that ref, so an unchanged `main` writes nothing, and a
  fast-forward onto a commit first seen on a lane, or a reset back to an
  older commit, makes that scan `main` again. A scan seen on two machines is
  now one entry in a selection, not two.

- `storage::fact_pair` is now `storage::attach_fact_indexes` (JP, 1 Dec:
  "do you also feel like `fact_pair` is not really a good name"). It attaches a
  source's Succinct and Rank9 read indexes; the name now says what it does.
  No alias: callers rename, and the Erlkönig app follows in its own commit.

- Spawning a zooid is declaring it, and starts nothing (JP, 29 Nov: "don't
  you feel like `zooid declare` should be `zooid spawn`"; 30 Nov: "spawn
  doesn't start a local process it just needs to be a zooid declaration that
  the substrate schedules somewhere"). `zooid spawn` (and `zooid_spawn`)
  records the zooid's brief and where it lives: `--here` (the default),
  `--host KEY` or `--any-host`, plus `--model-spec`, `--model-label` and
  `--why`. The declaration follows every one standing for the zooid, and
  nothing is written when the one standing already says the same. `--here`
  is this host's own key, the same placement as `--host` with that key. No
  context starts, here included, and a running context is left alone. With
  `--name`, an existing zooid needs no `--brief` (its brief now stands), and
  a different brief is recorded first as a brief revision, as `zooid brief`
  records it; `zooid brief` stays for recording one without spawning.
  Moving a zooid is spawning it again with another place.
- `zooid realise NAME` (and `zooid_realise`; library `Spawn::realise`,
  returning `Realised::Started` or a typed `Realised::Refused`) starts one
  context for a zooid whose one standing declaration places it on this host,
  as `zooid spawn` used to: from its brief now, in its own unit, and the run
  records the declaration it realises (`spawn::realises`). It is the entry
  point a host that reads declarations calls, and callable by hand while none
  runs. It starts nothing (exit 3) when the zooid is not placed here (another
  host, any host, several declarations, none), is at rest, binds a model a
  provider harness cannot run, or already runs here; a caller may also pass
  the declaration it observed and ask for a first context only, both checked
  again under the zooid's lock before the unit starts. `--workdir`,
  `--effort`, `--provider` and `--cover` moved here from spawn and default to
  the zooid's latest run's. A next context still starts by itself, declares
  nothing, and realises the declaration placing it here.
- `zooid goal` (and `zooid_goal`) declares too and starts nothing: the zooid
  records the goal revision at once, the spawner notes the declaration on the
  goal, and each realisation notes its run there, as a goal launch did.
- `zooid declare` and the `zooid_declare` MCP tool are gone, with no alias:
  nothing deployed called them, and running residents keep the binary of
  their own generation. The library's `Spawn::declare` stays. `zooid despawn`
  is now how anyone puts a zooid at rest: said by the zooid or a spawner of
  one of its runs it is a despawn with an optional report, as before; said by
  anyone else it is a plain rest, with `--why` and no report (it used to
  refuse them and point at `declare --rest`).

- A named zooid's brief can change, as a step in its lineage (JP, 20 Nov: a
  zooid is its current state and the lineage of its previous states).
  `zooid brief NAME --brief FILE [--why TEXT]` and the `zooid_brief` MCP
  tool record a brief revision (new kind `22B86FB7…`): its core is the
  zooid, the brief and the revisions it follows; who, when and why annotate
  it. The first brief stays the zooid's identity and stays readable. Its next
  run, by `zooid next-context` or `zooid spawn --name NAME` with that brief,
  is the same zooid and starts from it; a run already going keeps its brief,
  and every run now records the brief it started from. A launch handing a
  named zooid any brief but its brief now refuses. Concurrent revisions both
  stand: the one recorded latest is current, the larger brief hash on a tie,
  and the next revision follows all of them. A zooid named by its brief's
  hash takes no other brief. `zooid show` says when the brief changed, by
  whom and which revision; `--brief` prints the brief now.

- A zooid's bounded unit is called a context, not a life (JP, 30 Nov: "your
  life is continuous, it's just that it's quantised into zooids and
  contexts"). `zooid next-life` is now `zooid next-context`; the preamble,
  the "## Your previous context" section, notices, help and the agy hook
  marker (`zooid context limit:`) say context. No alias: a running resident's
  unit script calls `zooid` from the generation it was written by, first on
  its pinned PATH, so it keeps the old name until a new binary writes its
  next context. The stored attributes `previous_life`, `life_limit` and
  `life_occupancy` keep their ids and names; only their descriptions change.
- Memories and Knowledge revisions record which zooid wrote them. `memory
  create` and `knowledge` writes take the writer from PERSONA; `memory_create`,
  `knowledge_create` and `knowledge_edit` take an optional `persona`, never
  from the environment. Without one, no writer is recorded. A memory gets the
  writer's Relations person as `archive::author`, and a revision gets a second
  authorship record naming it beside the signing key's. Both sit outside the
  identity core, so ids don't change, and entries without a writer read as
  before. `memory show` and `knowledge show` print the writer when there is
  one; the cover, the wake and Knowledge readings are unchanged. Goal notes
  already record their persona as `board::by` and are left as they are.
- A resident's life that runs out of context is no longer asked for a
  report (JP, 29 Nov: running out is not an end). At its limit the agy hook
  ends the run before the next model call with the fixed marker `zooid life
  limit:`, refuses tools without asking for anything, and the feeder closes
  the input without a closing turn. agy reports that termination as status
  ERROR, exit 3; settlement counts such a run as a clean end at its limit
  only when agy's own result carries the marker, the process exited without
  a signal and the transcript measured past its limit, so its next life
  starts. A life whose result event is missing is measured from its
  conversation all the same. The next life's first input names its
  predecessor (run, conversation locator) and the exact `archive thread
  <locator> --tail 40` read of what has not become memories or knowledge.
  Notices call such a life's final text its last reply.
- `zooid despawn [NAME] [--report TEXT|@PATH]` (MCP `zooid_despawn`): a
  zooid's own goodbye when its purpose is fulfilled, or its spawner's. It
  records the rest `zooid declare --rest` records, tagged a despawn, with the
  optional report; nothing asks for one. A fed life's input closes on a
  despawn made during it, and no next life starts. `declare --rest` is
  unchanged.
- `zooid drive-task` launches Drive's Nemotron mind as well as Mini. A
  binding's optional `mind` is `"mini"` (the default, unchanged) or
  `{"nemotron": {"resident-bytes": N, "chunk-bytes": N}}`. A Nemotron life
  is given spawn's wake cue as `--about=<cue>` (from `SPAWN_BRIEF_TOPIC`,
  checked against the brief file), a next life its writer as `--author`
  (`SPAWN_PREFERRED_AUTHOR`), and only a fresh start its brief. Its binding's
  home and home-key must resolve to the run's `PILE` and `TRIBLESPACE_KEY`,
  and Drive inherits the run's key and routes. A cover sized with `--cover`
  passes its recorded journal budget on as `--memory-chars`
  (`SPAWN_MEMORY_CHARS`) for either mind, ahead of the binding's default.
  Spawn's local side changes to match: the launch that starts a next life
  never resumes, and records where its predecessor's history ended; a
  relaunch that finds the history still ending there starts that next life
  again rather than resuming the one before it. A local next life's first
  input names its previous life and the `archive thread zooid/<name>` read,
  and a local zooid is told it may despawn with `zooid_despawn`.

- Dashboard capture metadata includes the existing Priority game card, so
  subsequent pages keep their actual card names and the final Schemas page
  is named instead of null.

- A fed agy resident (`zooid spawn --provider agy --resident`) no longer gets
  its wake inside its first input, which agy cut at about 192 KB. The first
  input holds who it is, the brief and a list of the wake's parts in
  `<state>/<name>.wake/`: the same whole wake, cut at line ends into files of
  at most 40,000 bytes and 700 lines, so that one file read takes each. A step
  that only reads those parts is left out of the life limit's step margin, and
  the margin's floor is now 80,686 tokens (it was 109,802). A news turn holds
  at most 128,000 bytes, and the turn says what waits: unread messages stay
  unread for a later turn, other news is read again as it is then. A first
  input over that size refuses the launch. The run records that first input
  as its prompt, and the wake the parts hold as its own record.

- The viewer has an Avalanche rules card (`rules` target, and on the
  Dashboard, so in Erlkönig's Data view): the selected workspace's Rules
  collection as a browsable list of rule revisions, which readings select them,
  and for an opened rule its clauses, triblespace's exact text projection,
  stored entities with its conclusion shape and the inputs they name, and a
  static rule web (maximal consistent overlaps of one rule's outputs with
  another's matches, remaining conditions, feedback cycles). It is read-only
  and claims nothing the pile does not hold: no firing history, evaluator
  status or cause. A cycle without identity construction is reported as
  settling on finite input; any other cycle is left undecided. `SourceKey::Rules`
  reads the Rules route like every other source, with no fallback.
  The rule web is scoped to one current reading's selection (revisions that
  different readings select are never combined; with no selection it is a
  labelled what-if). Only a witnessed consistent assignment is an edge; a
  search stopped by its bound before any witness is shown as undecided. A
  revision the engine would refuse (no or unknown operation, incomplete
  clause or constraint, unbound content term, a bound or unconstructible
  core) is named with its cause, and its edges are structural only, kept out
  of cycles. A multi-valued clause is read as every combination, as the
  engine does. A cycle is a component plus one actual closed walk, and the
  termination statement is made only when nothing selected was missing,
  unlisted, partly decoded or undecided. Selected revisions are listed before
  the 256-revision bound. Each edge, when inspected, shows its met clauses,
  bindings, runtime conditions (including a literal that would have to equal
  a constructed identity), remaining clauses and content constraints, and a
  compact clickable diagram draws the scope beside an accessible edge list.

- `install-release-cohort` keeps the current and the previous generation and
  removes the others after an activation: not those staged later, held by a
  running process or a loaded unit, or marked with a `.keep` file, and each
  removed one leaves its manifest and lock in `retired/`. `--prune-dry-run`
  shows what would go, `--prune-only` does it without activating, `--no-prune`
  skips it once. Before the first activation with it, run `--prune-dry-run` and
  put a `.keep` into any generation a stopped launcher still names by path. A
  `previous` symlink now records the one before; where it is missing, the newest
  staged before the current is kept. Activation also checks that every command
  reaches the new generation.

- Faculties are named for what they hold: `wiki` is now `knowledge`, `compass`
  `goals`, `atlas` `schemas`, `planner` `events`, `decide` `decisions`,
  `headspace` `profiles` and `triage` `diagnostics`. Binaries, MCP tools
  (`wiki_show` is `knowledge_show`, and so on), capture targets, viewer cards
  and targets, library modules and types follow; there is no alias.
  `gauge` is now under `knowledge`: `knowledge health`, `quality`, `hubs`,
  `risk`, `orphans` and `knowledge tag counts` (it was `gauge tags`), with the
  tools `knowledge_health`, `knowledge_tag_counts` and so on. A `search` hit's
  source and the viewer's target `gauge` are `knowledge` and
  `knowledge-health`.

  Stored names are unchanged: collections, environment variables
  (`TRIBLESPACE_COLLECTION_WIKI`), kinds, attributes and the module paths
  under `schemas/`. A page written with `wiki:` links resolves as before, and
  new text writes `knowledge:`; lint keeps the scheme it finds. Bootstrap page
  text advances one revision on its own strand and goal titles and tags are
  kept, so a re-import adds a note to each goal it changed.

  Switch order: a reader of `orient wake --pairs` that runs or parses `wiki
  show` accepts `knowledge show` first, then every writer switches. Restart
  long-lived processes and their MCP sessions, and build the cohort in a fresh
  target directory, since the installer ships every executable it finds.

- `memory create <range>`, `memory image` and `memory consolidate` record when
  they were written as `created_at`; they stamped the span's end. A respan
  carries its source's `created_at` values and adds none, where it stamped the
  time of the respan. Ids don't change, and writing the same memory again adds
  one observation. Records already written stay as they are. `memory meta`
  shows the value as `written_at`, `triage chunk` as an observation, and
  `memory churn` replays by it. It is the author's clock: no causal order, and
  not when another host received the memory.

- Between memories over exactly the same span, the cover shows the longest
  when no `--about` query asks for another. It showed the least id, so a short
  stub could stand in front of the full telling. The length is the charge the
  span already carried, so which spans are chosen, their order and their
  charge stay as they were. Every telling stays in the journal. A concise
  correction, or a short rewrite of a long text, can still lose.

- A zooid declares where and how it lives. `zooid declare NAME` with `--here`,
  `--host KEY`, `--any-host` or `--rest` (MCP `zooid_declare`) records one
  declaration in the Spawn collection, optionally binding an immutable model
  specification (`--model-spec`) and carrying a model label and a reason. It
  follows every declaration standing there, so what nothing follows is what
  the zooid declares now; concurrent ones all stand. Declaring the same again
  writes nothing. It starts, stops and asks nothing. `zooid show` shows what
  stands and which declaration a run realised.

  `spawn::placed(storage, host)` is the reader for a node: each zooid whose
  one declaration names that host, with its bound model and its archived tip,
  and every other declared zooid with the reason nothing follows there. It
  writes no fact and needs no launch configuration.

- `memory <id>` with a whole id shows that chunk, also when another chunk
  carries the id as a historical alias. It was reported as ambiguous.

- The host-addressed run queue is removed, with the automatic dispatch built
  on it. `zooid request`, `zooid requests`, `zooid keep` and `zooid settle
  --request` are gone, and so are the MCP tools `zooid_request` and
  `zooid_requests` (called `spawn_request` and `spawn_requests` before the
  rename); `SPAWN_KEEP_WORKDIR` means nothing any more. So are `rules tick
  --effect` and its flags (`--workdir`, `--extra`, `--effort`,
  `--max-running`, and their `RULES_IGNITE_*` variables): the two-hourly
  automatic dispatch that started a zooid for a ready Compass goal ends here,
  and a unit that still passes `--effect` fails on the unknown argument.
  `rules tick` keeps its sensors, its driver and its report, and nothing acts
  on a conclusion. `zooid spawn` and `zooid goal` still start a zooid
  directly. What a zooid's declaration of where and how it lives looks like,
  and what realises one, is future work.

  Requests and outcomes already recorded stay readable: `zooid show` (MCP
  `zooid_show`) lists a zooid's past requests with their host, asker, earlier
  run or handoff, runs, outcomes and reasons, beside its goal. A request that
  nothing answered is history there, and `zooid colony` and the viewer's
  Colony no longer list one as waiting.

- An Orient call cancelled while it maintains its collections, before any
  report, ends as `NextCompletion::CancelledBeforeReport`. It was returned as
  the maintenance step's error ("exact acquisition cancelled"). A maintenance
  failure of its own stays an error, and a deadline stays a timeout.

- `orient wake --pairs` marks the recalls that stand in finished pieces of the
  cover with `"sealed": true`, always a leading run. A consumer that keeps a
  prompt prefix can end it there and compare what it kept. A reader that
  rejects unknown fields must be updated before this one.

- The memory cover is filled from buckets of age, and that is the only
  selector: `memory context`, every form of `orient wake`, zooid wakes and
  `memory churn` use it, and the greedy density walk is gone. A bucket holds
  pieces of one width, about 18 hours at the bottom and four times wider in
  each bucket above. It aims for four and folds its oldest four into one piece
  of the next bucket when it would hold its eighth. Every bucket has the same
  share of the budget and every piece of a bucket the same size; what a piece
  leaves goes only to the next newer piece of its bucket, so a piece that
  finishes moves none before it. The boundaries depend on lived time alone.
  The newest 18-hour piece is append-only. A cover uses about three quarters
  of the characters it is given on average and leaves the rest free: the
  requested budget is the most it may use, not what it aims for.

- Teams shows every current version of a message. Two versions the source
  gave one modification time, or an edit and a removal seen by hosts which
  pulled independently, are unordered observations: `teams read` and the
  viewer show each, marked `CONFLICTING i/n` with its time and author, and a
  pull publishes them like any other page. Before, one such message refused
  every read and every pull. Concurrent pulls no longer refuse either: readers
  merge all heads of the receipt DAG, and the next page supersedes all of them
  and continues from the deepest head's cursor. A receipt that arrives before
  its predecessor, and an event of an unknown kind, are read open-world. An
  attachment several versions carry is listed once, and versions which differ
  only in the source's etag read as one. A pull which brings nothing new
  writes nothing: the next one asks again from the same cursor.

- Task wakes carry current Wiki readings from the selected workspace beside
  the journal, in an allowance of their own: up to four whole readings within
  40,000 characters or half the journal's budget, whichever is smaller. The
  journal is selected from its whole budget, so two briefs carry the same
  journal. The wake's diagnostics state what the readings cost and which
  ranked readings didn't fit. The brief ranks Wiki
  bodies using one WeMM encoding shared with the journal. When the model or
  Wiki index is unavailable, lexical BM25 supplies topic evidence. Standing
  and onboarding tags contribute in either case. Each
  selected reading includes its title, body and exact revision. Untinted
  personal wakes continue to carry every standing belief.

- `archive import --source chatgpt-library EXPORT_DIRECTORY` (CLI only) keeps
  the files a ChatGPT export's library holds and no conversation's nodes do,
  each as one observation in the Archive: no node, no direction and no order.
  Its identity is the source and the bytes; file name, media type, recorded
  time, the conversation, message and generation the library names, and the
  pointer a message would use annotate it. A record's size and SHA-256 must
  hold of the bytes, every record is counted as observed, named by a
  conversation or not shipped, and an unknown member, or an actor or action
  other than the ones all records state, fails the unit with nothing emitted.
  `archive list --library` (MCP `archive_list` with `library`) lists them by
  conversation and time, `archive show` takes one by its whole id and names the
  blob its bytes are. Minted: kind `248E570D72218F629637CD514A66EE84`,
  attributes `0BA78F92C4C45BAC11E43F53FB14F4AF` (generation) and
  `5FF682D668E5C9614EA8E4CD197F9367` (origin message). The vocabulary COMMIT's
  attribute descriptions grow by these, so the first import by a new build
  publishes it once.

- `archive import --source codex-cloud` (MCP `archive_import` source
  `codex-cloud`) reads the Codex cloud tasks of a ChatGPT data export
  (`codex-000.json` and its siblings, or the export directory). Prompts,
  review comments and handed-over context are perceived; the agent's messages,
  citations and proposed changes are produced. A message is one text, its runs
  joined, followed where it cites by one event that holds its citations in
  order, each whole and with its byte offset in that text. Every member the
  export may hold is named in a shape table; an unknown, missing or repeated
  one fails the unit with nothing emitted, and what is left out is counted by
  path in the summary. Diffs the export names without shipping are unresolved
  pointers. Times are the creation seconds task and turn ids carry: an
  annotation, never identity, and an id that does not decode fails the unit.
  The source namespace is `7B1FBB99CE25FFB7C7068C5D31148987`.

- `zooid drive-task` launches a local zooid into Drive's living loop,
  `drive run --mind mini`, instead of the finite `drive task`, which Drive
  never had on main. Its arguments are `--binding FILE --brief {brief}
  --spawner {spawner} --name {name} --resume={resume}`; `--prompt`,
  `--message` and `--runtime` are gone. The binding loses the task keys
  (`resident-bytes`, `chunk-bytes`, `turns`, `max-prompt-bytes`,
  `max-message-bytes`, `teardown-margin-secs`) and gains `max-brief-bytes`;
  `telemetry` is `"off"` or `{"pile": PATH}`. Rewrite a host's binding and
  `SPAWN_LOCAL_EXECUTOR` template before this is active.
- Local executor templates can name `{brief}`, a file holding the zooid's
  first input without the wake (who she is, the brief, any handoff; spawn
  writes it next to the prompt), and `{spawner}`, the spawning persona.
- A local unit is stopped by interrupting it: `KillSignal=SIGINT` with
  `KillMode=mixed`, so stopping it, or its optional `SPAWN_LOCAL_MAX_RUNTIME`
  limit, is Drive's ordinary teardown. Settlement reads a local run's exit 0
  after its runtime limit as a clean end (still noted as the limit); a hosted
  run on its limit still fails. `Exit::clean` and `ended_clean` take whether
  the run is local.
- A local zooid's preamble says what is true in Drive's loop: she lives on
  this host until the host stops her, her history is archived and she can be
  resumed, and she reaches her spawner and the colony through her faculties.
  It no longer mentions `despawn` or forbids `orient_next`.

- New task zooids are named after their colony: `aurora-kuvud-dajiz`. A colony
  is a Relations group marked with the new `KIND_COLONY` tag
  (`5F55CC32689703641BC0F9BD08A6521D`, a second `metadata::tag` on the group
  anchor), set by `relations group colony <group>` or the MCP tool
  `relations_group_colony`; `relations group list` and `show` say which groups
  are colonies. The prefix is the colony group's addressable name, when the
  spawner is in exactly one colony group, or, for a spawner outside every
  colony (a task zooid), the unique origin colony of the zooids it ran as. The
  colony a name came from is recorded on the spawn as `spawn::origin_colony`
  (`B0F4A5704A5D30365828287F93D41B9C`). With no colony, several, or a colony
  name unfit for a zooid name, there is no prefix and `zooid spawn` and
  `zooid request` say why in one line. A name is chosen once and stored:
  relaunches, requests, moves and group renames reuse the stored name, and
  existing zooids keep their unprefixed names. The spawn's identity is still
  its brief alone. Two stored names for one zooid (two disconnected hosts) are
  both kept: `zooid list` and `zooid show` surface the conflict, the zooid
  answers to either name, and a relaunch, a request by name or a keeper refuses
  rather than pick one. The prefix grants no membership or authority.

- The `spawn` binary is now `zooid`. Its `run` subcommand is `zooid spawn`; `goal`, `request`, `requests`, `keep`,
  `list`, `colony`, `show`, `wait`, `settle`, `drive-task` and `inbox` keep
  their names and behaviour. The MCP tools `spawn_run`, `spawn_goal`,
  `spawn_request`, `spawn_requests`, `spawn_list` and `spawn_show` are now
  `zooid_spawn`, `zooid_goal`, `zooid_request`, `zooid_requests`, `zooid_list`
  and `zooid_show`. There is no alias. Identities are unchanged: the Spawn
  schema and collection, `TRIBLESPACE_COLLECTION_SPAWN`, the `spawn-<name>`
  and `spawn-req-<id>` units, `~/.local/state/spawn` and the `SPAWN_*`
  settings. Unit scripts written before this call `spawn settle` and
  `spawn inbox` by name, so activate a cohort with this change only while no
  `spawn-*` unit is active, and rewrite any `SPAWN_LOCAL_EXECUTOR` template
  that names `spawn drive-task` first.

- `PendingNext::cancel_and_join` returns `Result<NextCompletion>`
  (`orient::NextCompletion::{Completed, CancelledBeforeReport}`).
  `CancelledBeforeReport` means the call's own cancellation won before any
  complete report was offered, so there is nothing to retain or acknowledge.
  A cancellation after a report was offered, a deadline, an unrelated worker
  error, or a cancellation wrapped in another failure (close, nested
  settlement) stays an error. A joined outcome is kept, so repeated joins
  return the same result. Registration and quiet-wait snapshot failures keep
  typed wrappers so this classification does not depend on message text.
  `orient wait` now reports a panic in the wait as an error instead of
  re-raising it, and a nested selection that fails for any reason other than
  its own cancellation is reported instead of discarded.
  Such a failed settlement is its own error: neither its deadline nor a
  missing blob beneath it makes the call a published timeout or a pending
  read. Recovery classifiers (deadline, pending preparation and payload,
  the pending blob, and `storage::read`/`read_presentable` acquisition) also
  stop beneath a TribleSpace resolution error, whose cause is diagnosis. A
  descriptor reported resident whose read fails therefore stays a fault.

- Compass can mark a goal unclear: `Compass::mark_unclear` (and
  `mark_unclear_in` over a host's borrowed pile) writes an ordinary attributed
  note tagged `unclear` asking what the goal does. It ranks nothing and moves
  no status. `compass::unclear_goals` reads a goal as unclear while such a
  note is not superseded by another note; the explanation is a note that
  supersedes it (`compass note <goal> ... --supersedes <note>`), and an
  unrelated later note answers nothing.
- The priority game has an "unclear" button per goal (host action
  `HostAction::MarkGoalUnclear { goal }`), leaves unclear goals out of its
  pairs, and opens a goal's details (full id, parents, current notes) in place
  when its title is clicked, without voting. `viewer::perform_storage_action`
  performs the Compass host actions with a host's storage and identity.
- The wiki graph keeps every node a small dot at every zoom; labels still
  appear when zoomed in. Hover and click reach the nearest node within a
  fixed 9-point radius, independent of the drawn size.
- `compass tag <goal> <tag>...` (MCP `compass_tag`) adds tags to an existing
  goal: the same `board::tag` fact `compass add --tag` writes, asserted later
  beside the goal's identity. Tags cannot be removed. Tags the goal already
  holds are reported and not written again, and an id that names no goal is
  refused. The fact sits on the goal, which has no author slot, so no persona
  is recorded.
- `orient wake` and `orient goals` end their Compass text with a Horizons
  section: every goal tagged `horizon` whose current status is not done, the
  one that has gone longest without a status event or note first, each with
  its other tags and "last moved N days ago" (hours under a day). All are
  shown; with none, nothing is printed.
- `archive thread` (and MCP `archive_thread`) also takes a conversation's
  source locator in place of an id: `session/<id>` (subagent threads left
  out) or `thread/<id>` names that conversation's newest held leaf, said in a
  first line with its time, and the thread walks back from it (`--tail`
  applies). A locator nothing carries is refused. This is how a new window
  reads its retired predecessor's tail, given the session the launcher names.
- Archive keeps the source's own labels on importer leaves, as annotations
  (node and receipt ids do not change): Claude Code's `agent-name` record as
  `raw_agent_name` (the file's last one); Codex's first `session_meta` `id` as
  `source_thread` (`thread/<id>`), `thread_source` as `raw_thread_source`,
  `agent_path` as `raw_agent_path` and `agent_nickname` as `raw_agent_name`.
  A Codex subagent shares its root's `session_id`, so the thread is what tells
  their tails apart. Only imports made after this change carry them.

- `spawn request` (MCP `spawn_request`) writes a run request into the spawn
  collection: a zooid (an existing one by name, or a new brief whose spawn
  record travels with it), one target host by node key with a readable label
  beside it, the provider policy, the effort, an optional previous run and an
  optional handoff. It names no workdir, command, tool or budget. `spawn keep`
  is the per-host keeper: `--once` makes one pass, without it the pass repeats
  every `--poll` seconds (not deployed anywhere yet). It reads only requests
  addressed to its own signer's key; requests whose COMMIT signer is not
  admitted to write the collection are not in its view at all. It starts each
  run through the ordinary launch path in unit `spawn-req-<request>`, from its
  own `--workdir` (or `SPAWN_KEEP_WORKDIR`, or `$HOME`), and records outcomes:
  accepted, running, refused with its reason, and task-terminal, which
  settlement records when the run ends. A request with a run is never started
  again; a running unit with no run record is not started a second time.
  Settlement (`spawn settle --request`) links the run to its request from
  inside the unit, so a keeper that stopped before publishing the run record
  still finds it. A request recorded accepted with no run and no running unit
  is reported uncertain and never started again, since its side effects may
  have happened; this is not exactly-once, and such a request can stay
  stranded, visibly, in `spawn requests`. `local` is refused ("no local
  executor on this host"), never served by a hosted model. A request carrying
  a handoff is refused ("a handoff needs the disclosure check, which this
  keeper does not have"), so the keeper's audience is that of a plain
  `spawn run`; launch still places a handoff as the prompt's last section,
  once, after the brief. `spawn requests` (MCP `spawn_requests`) lists
  requests and outcomes. `SPAWN_CODEX_AUTH` overrides the codex login file
  (default `~/.codex/auth.json`), beside `SPAWN_CODEX_MODEL`.
- A zooid's faculties MCP server now appends its stderr to the run's log, so
  a server that fails to start says why. Its stdout stays the protocol.

- `headspace reconcile` (MCP `headspace_reconcile`) reads only what it needs:
  the chosen snapshot and its track's current heads, as typed queries over
  one snapshot of the collection. It used to load the whole history into a
  `Catalog` first and refused to run when anything anywhere in it surprised
  that catalog: a profile naming an anchor not yet declared, a predecessor
  not yet arrived, an entity carrying two Headspace kinds, redundant
  predecessors, a non-u64 count or an unreadable text. It also picked the
  byte-smallest value when a field had several. Now unrelated history cannot
  block a reconcile, and a chosen snapshot with several readings is refused
  as ambiguous rather than given a hidden winner. Removed from the library:
  `Catalog`, `project`, `project_result`, `settled_active`,
  `open_active_secrets`, `validate_secret_references`, `active_facts` and the
  `Resolution::Invalid` variant only the catalog produced; added
  `snapshot_ids` and `reconcile_fragment(reader, facts, chosen)`.

- `hear prosody <clip>...` and the MCP tool `hear_prosody` read the tone of
  a recorded WAV clip apart from its words: pitch (YIN; median, range and
  spread in semitones), loudness (active-speech RMS, range, peak),
  breathiness as the harmonics-to-noise ratio, vocal effort as the alpha
  ratio (energy above 1 kHz over below), syllable-nucleus rate and pauses.
  Plain signal processing on the CPU, no model, so it works in every build;
  nothing is written. A clip is a host path or `files:<selector>` read from
  `--pile`/`PILE` (MCP: `path` or `file_id`). `--json` prints one object per
  clip. Integer PCM and IEEE float WAVs are read natively; other containers
  are refused. The first use is the voice's proprioception (compass 1807582a):
  whether the takes JP judged by ear differ on any of these measures.

- The Breeze voice reference can live in the pile:
  `FACULTIES_BREEZE_REFERENCE_WAV` and `FACULTIES_BREEZE_REFERENCE_TEXT` each
  take either a host path, as before, or `files:<selector>` (an entity,
  single-file import or content hash, as `files get` takes it). A selector is
  read through Files on the faculty's own pile with the ambient routes and
  key, so the voice no longer depends on one host's disk. A malformed selector
  is refused when the configuration is read; one that names no file or more
  than one fails the voice's load with the selector in the error, never
  falling back to a path or another voice. The reference-codes cache is keyed
  by the clip's bytes, so a clip read from the pile and the same bytes read
  from a path share one cache entry. `discord warm --hear` reads the clip the
  same way. Needs mary's `BreezeVoiceConfig.reference_wav` as bytes.

- `mail attachments <wire>` lists an inbound message's attachments, one line
  per attachment occurrence: ordinal, original filename, media type, size,
  BLAKE3 content handle and occurrence id. With `--save <dir>` it writes each
  attachment's exact bytes to `<dir>/<filename>`, with path separators and
  control characters replaced by `_`; a name already holding other bytes gets
  `-<ordinal>` before its extension. An existing file is never overwritten,
  and one holding exactly these bytes counts as saved, so a second save is a
  no-op. An occurrence whose Files record or blobs are not resident is listed
  as not resident. MCP `mail_attachments` lists only and returns no bytes.
  Both are pure reads: no faculty write, no read evidence.

- Mail accounts can be quiet: `mail account set ... --quiet` (MCP
  `mail_account_set` `quiet`) stores the mailbox's inbound mail as usual but
  never makes it attention, for an archive fetched for bookkeeping. The flag
  is `account::quiet` (`67737EC47501CDA5458B4403B3F9A24C`, Boolean) on the
  full-state configuration, written only as `true`, so a configuration
  without it, including every earlier one, is an ordinary inbox with an
  unchanged id. Orient's unread mail skips POP and IMAP observations whose
  account's current configuration heads are all quiet; a fork with one
  inbox head stays attention, and a successor that drops the flag makes the
  old mail attention again. `mail account list` shows `quiet`.

- `files fetch` refusing an oversized response now says how to fetch it anyway
  (`--max-bytes`, MCP `max_bytes`) and reports the server-declared size
  instead of the limit plus one it had read. The 8 MiB default stays.
- New faculty `spawn` (compass 9a9e2c95) replaces `worker-unit.sh` and
  `worker-wait.sh`. `spawn run --brief <path|-> --workdir <dir>` starts a task
  zooid: a headless Claude session in user unit `spawn-<name>`, which
  outlives the window. The brief fixes the zooid: its name is
  the first 32 bits of the brief's blob hash as two proquints, it tints the
  memory tail the zooid wakes into, and it is the prompt. The zooid gets a
  Relations persona (affinity `zooid`); while that persona is live a second
  launch of the same brief refuses. The prompt is the wake (beliefs and a
  200k-character cover), a 40k-character tail chosen `--about` the brief, a
  short preamble, and the brief. `spawn settle`, the unit's ExecStopPost step,
  records the end, exit and report on the run, messages the spawner as the
  zooid, and retires the persona. `spawn list`, `show` and `wait` read the
  records; MCP adds `spawn_run`, `spawn_list` and `spawn_show`.
  `relations` gains `Relations::person_state`.

- `secrets find <TERM>... [--role title|username|url]...` and the
  `secrets_find` MCP tool find structured items by case-insensitive substring
  over the public label and the USERNAME and URL fields, every term required.
  They return version IDs, body handles, public labels and the matched role
  names, never a value, with counts of versions searched, user-protected
  versions (never unlocked; label only) and versions the key cannot open. Only
  each ordinary archive and its USERNAME/URL children are decrypted; passwords,
  notes, custom fields, TOTP seeds and attachments never are.
- Mail receives over read-only IMAP instead of POP, so that no mailbox can be
  configured to be drained. `src/mail_pop.rs`, its DELE/QUIT drain and its
  tests are gone; `src/mail_imap.rs` is a small synchronous IMAP4rev1 client
  over the existing implicit-TLS rustls stack whose closed command set is
  CAPABILITY, LOGIN, LIST, EXAMINE, UID SEARCH, UID FETCH (`RFC822.SIZE`,
  `BODY.PEEK[]`) and LOGOUT, pinned by a test. `mail fetch` / `mail_fetch`
  examine INBOX by default, `--mailbox` (repeatable) or `--all-mailboxes`,
  take optional `--from`, `--subject`, `--since`, `--before` SEARCH keys, and
  fetch only UIDs not yet observed under the mailbox's current UIDVALIDITY.
  Each message is a new `KIND_IMAP_OBSERVATION` carrying `mailbox`,
  `uidvalidity` and `uid`; accounts take `imap_endpoint` in place of
  `pop_endpoint`. POP observations and POP-era configurations stay readable;
  such an account refuses to fetch until it is re-set with an IMAP endpoint.
  Messages above 64 MiB are reported and left on the server.
- `code share <SELECTOR> --channel <CHANNEL_ID>` and the `code_share` MCP
  tool post one declaration's exact source, as the catalogue holds it, to a
  Discord channel, so a caller passes a reference (selector, `--at`,
  `--repo`, `--file`, `--kind`, `--lines A-B`) and never the text. The bytes
  come from the scanned unit, not the working tree. The header names the
  path, the line range and the revision (12 hex digits of the commit, or the
  worktree digest marked uncommitted). Up to Discord's 2000 characters the
  span is a fenced code block with the language's tag; longer, or holding a
  fence, or not UTF-8, it is an attachment of the exact bytes with a short
  header; nothing is truncated. More than one matching placement refuses
  with the candidates listed, as do an unknown selector and lines outside
  the declaration, all before anything is sent. `--reply-to` and `--note`
  are accepted, nobody is pinged, and `--dry-run` reports the reference and
  delivery without the bytes. The send is `discord send`'s own path, now
  exposed as `Discord::send_through` over a `SendTransport` (HTTPS in
  production, a fake in tests), so the post is stored as an ordinary Discord
  observation.
- Discord replies, both ways. `discord send --reply-to <MESSAGE_ID>` and
  `discord_send`'s `reply_to` post as a Discord reply (`message_reference`,
  with `fail_if_not_exists`) to a message stored in that channel; a target
  the channel does not hold is refused before anything is posted. The
  returned reply is stored with `archive::reply_to`, as intake stores one,
  and the receipt says what Discord's message names as its target.
  Intake and send read what a message replies to in one place: a message
  of type `REPLY` whose `message_reference` is of the reply type replies to
  the reference's `message_id`. The embedded `referenced_message` only
  corroborates it; when that is left out or null, the reply is still one.
  Forwards, pin notices, crossposts and thread starters carry references
  and are not replies. A thread starter or context-menu command used to be
  stored as replying to its embedded message, and a reply whose target was
  not embedded as no reply; observed again, such a message is a second
  observation of it, shown as a divergent version. A REPLY whose relation
  cannot be read (no reference at all, a malformed one, an invalid or
  missing target id, an embedded message contradicting the reference) is
  stored without a reply
  target instead of refusing its batch: intake logs a warning, `discord
  pull` lists it, and a send's receipt says the relation was unreadable and
  why.
  `discord read`/`discord_read` lines now carry each message's Discord id
  (`id=...`), and a reply says what it replies to: the target's id, author
  and first words when it is stored, its id and "not stored here" when not.

- `wemm::declared::Registration::checked(config, binder, sink)` is the one
  constructor: it refuses a configuration the binder cannot run (several
  models with weights aliased from the pile, `Config::check_residence`) and
  logs what it will maintain. `Registration::from_env` and
  `faculties maintain --declared` both go through it, so an application gets
  the same early refusal as the daemon; `from_env` refuses a configuration
  that lists no model (leave the registration out when WeMM is disabled).

- WeMM maintenance is one registration, `faculties::wemm::declared::Registration`
  (the core `Mappings` seam), which both `faculties maintain --declared` and
  an application's maintenance Driver run
  (`driver.with_registered(Registration::from_env(&pile, sink)?)`). It does
  what the declared mode did: finds the WeMM indexes the records name
  (`declared_indexes`), binds a listed model on demand and keeps it bound,
  releases one at `WEMM_MAINTAIN_MAX_BOUND`, retries a failed bind after
  `WEMM_MAINTAIN_BIND_RETRY_SECS` (with the floor), keeps the aliased-weights
  rule and copy admission, and logs the same lines, to a sink given at
  construction. New: when every slot holds a model with work, another
  model's index waits for the next pass (due at once) instead of releasing
  one, so a pass binds each slot at most once and the bound models are
  served first. The daemon's pass is `faculties::maintenance::Upkeep`, one
  loop over the attached mappings and that registration; `Maintainer` and
  `AttachedUpkeep` are gone. The describe line says that another maintainer
  on the host listing the same model binds it too; nothing coordinates them.
  `Session` holds its runtime in an `Arc<Mutex<..>>`, is `Send + Sync`, and
  the single-model mode derives through the same `Session::maintain_in`.

- `archive search` keeps what it builds. It reads the BM25 cover plus images
  of the Archive commits the index does not reach, mapped in the searching
  process up to 16 MiB of source nodes (at least one), and
  keeps them as this host's attachments (images and host-signed `MAP`s). The
  next search takes them, and the store's records then name the index. The
  rest is reported as lag, as before; a search never maps a merge node.
  On a store whose index reaches nothing, the first search declares it.

- `faculties maintain --declared` also keeps current every attached index the
  records name whose mapping faculties defines (today the Archive BM25,
  `archive-text-bm25-v3`): each pass finds them with
  `registered_targets` and maintains each that lags through its
  registration (`maintain_attached_with`), on the CPU, with no list and no
  environment. The WeMM half is unchanged.
  `faculties::maintenance::mappings()` is the registration an application
  chains onto the generic maintenance Driver
  (`driver.with_registered(faculties::maintenance::mappings())`).

- `faculties maintain --declared` maintains every WeMM index the pile's
  records name whose descriptor names a model of `WEMM_MAINTAIN_MODELS`
  (`ROOT/profile` or `COLLECTION/ROOT/profile`, comma-separated), each with
  that model, instead of the three faculty indexes listed in code. Unset, the
  list is the one model `WEMM_ROOT`, `WEMM_PROFILE` and
  `TRIBLESPACE_COLLECTION_MODELS` configure; with neither it refuses to
  start. Indexes are found again on every pass, so a new index of a listed
  model is picked up; each model found is named once (maintained, or not
  listed). A listed model with nothing to derive is not bound; one that
  cannot be bound is skipped with a line and retried after
  `WEMM_MAINTAIN_BIND_RETRY_SECS` (1800), never replaced by another; that
  retry runs when due even if the pile has not grown
  (`pile_watch::run_until_replaced_or_due`), counted from when the failed
  attempt ended, also when it came due during a pass, and never more often
  than the poll interval (one second at the least). Descriptors are read only from
  what is here, never fetched. `WEMM_MAINTAIN_MAX_BOUND` (1) caps the models
  bound at once. Several listed models need `WEMM_COPY_WEIGHTS=1`: aliased
  weights keep their registrations until the process exits, so the mode
  refuses to start with several models and aliased weights. An index is
  found from its first leaf on; one that is only registered is not, so the
  single-model mode (unchanged, the default) is still how an index gets its
  first leaf. `Session::maintain` maintains an index without registering it,
  and `Session::bind_identity` binds exactly the model an identity names.

- WeMM indexes name the model collection: an index's identity is the
  collection `TRIBLESPACE_COLLECTION_MODELS` names, the root `WEMM_ROOT`
  names, and the profile `WEMM_PROFILE` chooses. `Session::bind` resolves the
  root in that collection only, never in another, records the collection it
  actually bound from, and refuses a runtime whose identity is not exactly the
  one asked for. A query searches only the index of the exact (collection,
  root, profile) it bound; there is no fallback. This changes every WeMM index
  identity, so all Memory, Wiki and Files WeMM indexes are derived again once
  by `faculties maintain`; until then `similar` refuses with "no rows yet" and
  `memory context --about` falls back to BM25. Moving the model to another
  collection gives new indexes the same way. The probe's provenance names
  the collection.

- `search query` and MCP `search` answer one lexical request across the selected
  Wiki, Memory and Files roots. Results preserve exact selectors and content
  identities, report unavailable sources separately from empty answers, and
  limit deduplicated readings per source. Wiki searches current titles/bodies,
  Memory retains BM25 over each chunk's least summary handle (and exposes its
  alternative handles), and Files searches metadata only. The existing search
  commands render the same typed projections; ties are deterministic and
  identical query witnesses collapse. No model or manual index step is needed;
  source observations are separately frozen, not an atomic cross-source read.
  Missing Files tag payloads now fail search instead of silently disappearing;
  undecodable text readings remain skipped. Other Files readers are unchanged.
  Grouped Wiki results omit body-line context; ordinary Wiki search collects
  matching lines only when context is explicitly requested.

- No faculty has an index command any more: `memory index`, `wiki index` and
  `files index`, and the MCP tools `memory_index`, `wiki_index` and
  `files_index`, are gone. `faculties maintain` (wemm build, GB10) binds the
  WeMM model once and derives every Memory, Wiki and Files commit that has no
  rows, again whenever the pile grows, printing one line per index per pass:
  derived, still missing, rows, time. It exits 0 when the pile file is
  replaced (a compaction), so a supervisor restarts it with a fresh bind, and
  any derive error ends it non-zero. `similar` on a partial index answers from
  the rows that exist and says how many commits have none; on an index with no
  rows it still refuses.

- Retire the separately authored Status CLI/MCP and viewer surfaces. Orient no
  longer observes that collection or announces status-derived windows; historical
  facts remain untouched. Between-things resolves personas through Relations and
  uses Compass/reservation evidence, not stale status prose as a pause/wait veto.

- `compass priorities` and MCP `compass_priorities` show priority layers across
  status columns and the direct relations behind them, distinguishing explicit
  assertions from child-before-parent ordering. Filters select displayed goals
  without discarding hidden ordering evidence; cycles retain their diagnostics.
  Layers do not invent a total order. Priority writes now accept the acting
  persona and annotate every authored snapshot without changing its identity.

- Native applications can invoke the actual Faculty catalog with ordered resident
  output and the same bounded MCP error/cancellation policy. `orient_next` is a
  finite explicit-persona wait: observation steps release the existing shared
  store, retain selected payload/Habit context, and can return an opaque report
  whose existing Presented acknowledgment follows result publication. Buffering
  or dropping that report never records presentation; receipt/close errors remain
  visible. This is delivery acceptance, not model consumption or handled work.
  Prepared acceptance yields the shared runtime's I/O/timer driver and remains
  bound to its actual pending call; another waiter can expire or cancel while
  the caller retains the first report for publication.
  Quota's existing observation also uses this same borrowed store and controlled
  snapshot; resident upkeep releases its short borrow before byte acquisition.
  The native Catalog projection keeps show/wake persona selection without
  recording Presented and exposes/enforces peek-only poll. Explicit false is
  rejected before Storage/output. Next owns deferred delivery acknowledgment;
  baseline remains explicitly destructive. Ordinary CLI/MCP acceptance is
  unchanged, and source upkeep/explicit Habit evaluation is not called pure.

- **Quota: provider-reported subscription usage in the pile.** A new `quota`
  faculty and collection (scope `6B6C08A47B334284A56279D961255250`, name
  `quota`) records one immutable observation per reading: provider (`claude`
  `99B579DE6F864BDD2007148BCCDAC2A0` or `codex`
  `A7FA0091FA5E1A63BB8F0449DB8676C0`), an opaque account digest, window
  length, used percent as reported, reset time, observation time
  (`metadata::created_at`) and host, tagged
  `92B1A5113408368BF20912C6EBFAC6C1`. Attributes are anchored:
  `quota::provider` `68C14DDE02C8C37E7A8E98AB9F6E413C`, `quota::account`
  `23224C2886C3147A796D8B8B1BEEDA8A`, `quota::window`
  `0B5B1040F92471A6EDB90588D56157C0` (NsDuration), `quota::used_percent`
  `B2ECF7CAB731B61412B14E5C50202DEB` (F64), `quota::resets_at`
  `4ACB274A8869FD5228142703EC039243`, `quota::host`
  `905CE5FE9C7E6928F98B13DED7A26C71`. `quota record` writes one; `quota show
  [--json]` prints the latest per provider, account and window with elapsed
  share of the window, an under/on/over pace heuristic (5-point margin), the
  age of the last recorded observation (STALE after 6 h, never dropped) and
  the reset time in UTC and Europe/Berlin. MCP: `quota_record`, `quota_show`.

- **A Discord channel can be addressed to the people it is for.** `discord
  channels address <CHANNEL_ID> <PERSON>...` records who a channel is for in
  the discord collection: a channel addressing (tag
  `831CE57DCF294A151D5817E337C1448D`) names the channel and every addressee
  (`discord::addressee`, attribute `4C071CB746F5D24E479CDC7783E41CDC`, a
  Relations person anchor), and replaces the channel's earlier addressings
  through `metadata::supersedes`. `--nobody` addresses the channel to nobody
  in particular again; `discord channels addressed` prints them all. Orient
  then reports a message (or a sentence heard) in an addressed channel only
  to the people its current addressings name, or groups they are in, and a
  message in any other channel to everybody, as before. Readers without this
  change ignore the record and keep waking everybody.

- **Orient prints each news item once.** A woken watcher's report no longer
  repeats a message under a `New messages:` (or `New mail:`, `New Teams
  messages:`, `New Discord messages:`, `New status window(s):`) section after
  its `News:` line: the `News:` line carries it whole. A Message-faculty
  message is `News: new message [<short id>] from <sender>: <body>`, Mail
  `News: new mail [<id>] from <sender> — <subject>`, Teams `News: new Teams
  message from <author>: <text>`, and a Discord message `News: Discord message
  from <author> in channel <id>: <whole text>` with an indented line per
  attachment. The stream form is unchanged.

- Secrets computes current TOTP codes inside an exact selected encrypted item
  field operation, with CLI/MCP parity, validity bounds and normalized identity
  metadata. Seeds/full URIs stay inside Secrets; raw exports remain unchanged.

- Secrets adds typed, authenticated `Encrypted<T>` blobs and native structured
  immutable items with repeated typed fields and private binary attachments.
  Ciphertext-only inventories compose through `Bundle` and ordinary commits;
  raw secrets and recipient envelope bytes keep their existing meaning. Item
  opening discloses exact body alternatives, with explicit selection for export.
  CLI login input uses files/stdin; CLI and MCP provide metadata-only discovery
  and explicit selected exports. No app/importer/deployment is included.

- **Secrets versions name no collection.** A new version's resource descriptor
  no longer carries `resource_collection` (anchor
  `62E951EC3ABB7F9B7F123BB7DE2F9F99`, which core retired): the grants over R
  reach every participant of R by grant gossip, whichever collection declares
  the version, so delivery never depended on the backlink and transport no
  longer reads it. Descriptors written before keep the annotation and are
  never rewritten; nothing reads it. Raw and structured preparation lose
  their collection argument. The private importer retains its exact
  original-author signed COMMIT receipt predicate while following descriptor
  S/H/R binding rather than the retired backlink.

- **Compass `@mentions` replace tag subscriptions as Orient's way of
  addressing people.** An `@label` in a goal title or note (a persona label,
  alias or Relations group name, case-insensitive, starting the text or after
  a non-alphanumeric character) is resolved when Compass writes and recorded
  on that goal or note as `board::mention` (attribute
  `8D328575788173EDF8D4CA9373B5BB6F`), an annotation that never changes the
  entity's id; an `@label` matching nobody warns on stderr and the write still
  succeeds. Orient reports a mention once to the persona, or to every member
  of the mentioned group, unless they wrote it. A goal tagged with a persona's
  own label stays assigned to it. Group-name tags no longer wake anyone, and
  writing a note or a status move on a goal no longer subscribes the writer to
  it.

- Follow the network library's default walk preference in foreground Leech
  construction instead of forcing Prefix. Collection selection and one-way
  authorization are unchanged; this source change does not restart a service.

- Build against the triblespace sync redesign (transport generation 30), which
  removed `PeerConfig::peers`. `TRIBLESPACE_PEERS` is gone: nothing reads it.
  A command's first network contact is the pile's sync daemon, named by the key
  the command signs with, or by the pile's key file for a command that signs
  nothing; it is dialled at the sockets the daemon recorded in the pile's
  configuration, or found by key. `Storage::shared_with_peers` becomes
  `Storage::shared_with_daemon`, whose explicit contact is a daemon key (or
  none) instead of a list of routes. The `iroh-tickets` dependency goes.

- Text attributes no longer use the 32-byte inline `ShortString`. Compass
  tag and status, Files tag, Habit label and state, the Comb cursor's
  stream, persona and grain, Planner summary, RRULE, location, status and
  transparency, Relations source, Teams attachment kind, coverage kind and
  message state, Voice channels, MIME and device, Web provider, Body MIME
  and modality, and Code language, kind and visibility now store
  `Handle<UTF8String>`. Each declaration keeps its hex as an anchor, so each
  attribute id changes: facts written before stay under their old ids and
  these readers do not see them until `trible pile migrate <PILE>
  shortstring-to-utf8 <COLLECTION>` appends their text twins. The 32-byte
  limits on these fields are gone, and iCalendar import keeps whole
  summaries and locations. Removed, with no producer: archive
  `content_type`, `attachment_mime` and `source_format`, the Relations
  `alias`, `label_norm`, `alias_norm`, `affinity`, `teams_user_id`, `email`
  and `phone` attributes, and the `selfimage` schema.
- Orient can observe saved native service failures from an explicitly admitted
  metrics root (`--service-events-collection` or
  `TRIBLESPACE_ORIENT_SERVICE_EVENTS_COLLECTION`). Alerts use shared safe cause
  codes and exact Presented receipts, not raw errors or a restart policy.
- Memory and Wiki search in the same WeMM space as Files. `memory index`
  (formerly `memory embed`) derives an index over the journal's
  `ctx::summary` prose and `ctx::image` pictures, `wiki index` (formerly
  `wiki embed`) one over every revision's `wiki::content`; both print the
  commits still to derive and resume where they stopped. `memory similar`,
  `wiki similar` and `memory context --about/--filter/--remove` read the
  cosines at the point of use with `find!`: Wiki joins them to the current
  frontier, so superseded revisions are not answered. Context falls back to
  BM25 when `WEMM_PILE` is unset or the index has no rows. Removed: the
  entity-keyed 768-d vectors in the Embeddings collection and their writers,
  the per-query in-memory HNSW (`embeddings::nearest`), and the Nomic vision
  embedder. Nomic text remains for posture's semantic tier only. MCP
  `memory_embed` and `wiki_embed` are now `memory_index` and `wiki_index`.
- Files search runs on one WeMM model. `files index` derives a single index
  over `file::content` through the windowed WeMM mapping (an image whole;
  text, HTML text and PDF text layers in windows of at most 248 framed IDs,
  the first 16 per content; content the model cannot read gets no rows) and
  prints the commits still to derive; `files similar` ranks by its cosine,
  joined to the Files facts in one `find!`. The model is named by
  `WEMM_PILE`, `WEMM_ASSETS` and `WEMM_ROOT`, and its collection is the model
  pile's single collection, so `--wemm-collection` and the `--wemm` switches
  are gone. The shared session lives in `faculties::wemm`. Removed: the Nomic
  image and text indexes and their golden vectors (`files golden`), the 7b
  space (`files embed7b`, `--mm7b`, MCP `files_embed7b`, the page entities and
  3584-d encoding), and `--kind`, `--image-floor` and `--text-floor`. Their
  rows stay in existing piles, unread.
- `files add` no longer maintains the semantic indexes after saving. On a
  gb10 build it embedded every file of the key that had no row before
  returning, which on 2026-10-06 held one save for 76 minutes. Rows come
  from `files index` only. The `files_add` and `files_fetch` tool
  descriptions, which promised save-time indexing, now say so.
- `archive import` with several PATHS opens the pile once for every
  `--source`, as its help already said; before, only `--source codex` shared
  one writer and every other source opened and closed the pile per path. Each
  path still publishes its own signed COMMIT and prints the same report, and
  an unchanged path publishes nothing. An error stops the command at the
  failing path, which the error names: earlier paths stay committed, the
  failing path publishes nothing, later paths are not read. Measured on sky
  (GB10 aarch64, shared, load ~10) into fresh scratch piles, release build,
  Claude Code session files of 8-60 KB: 100 files took 3.1 and 3.3 s as one
  command against 21.1 and 18.5 s as one process per path (two runs); 631
  files took 42.7 s against 192.4 s. Both arms print identical reports. These
  figures predate the writer carrying its own commits (next entry): without
  it, the time per path inside one command grew from 0.03 s (paths 1-100) to
  0.15 s (paths 501-600), and the next open of the pile paid the deferred
  merge.
- An `ArchiveImportWriter` that commits many times in one process now merges
  its own commits: every 16 commits and once at close it runs the same carry
  that opening the pile runs, so its frontier stays bounded and the next open
  finds nothing to merge. It keeps its known facts as the pile's own Rank9
  attachments instead of one in-memory archive per commit: each commit adds
  its own attachment, and each carry reads them all back from the frontier.
  Measured on sky (GB10 aarch64, shared), one process importing Codex
  rollouts into a fresh pile, mean wall time per rollout: 1,000 raw-only
  rollouts 8.8-9.3 ms against 38-39 ms for a writer that never carries; 400
  rollouts of 269 projections each 148.5 ms against 278-330 ms. Those figures
  read everything back after every commit. That read selects a cover over the
  frontier at a cost that grows with every commit the collection holds, so it
  now runs once per carry. Importing 320 synthetic 40-record Claude Code
  sessions in one command into a pile already holding 3,000 Archive commits
  (sky, shared, release build), it fell from 16.1% to 0.8% of the profiled
  samples, about 36 ms to 1.3 ms per commit, and the 320 paths took 47.1 and
  48.2 s against 54.0 and 57.3 s (two alternating rounds; three more rounds
  timed as whole-process CPU, 55-67 s against 63-73 s, overlap on this
  shared machine). Into a fresh pile both take 11.3-11.6 s. The attachment
  pass after each commit still grows with the commits held: 30% of the same
  profile. Carrying inside the writer also costs pile bytes: each carry
  attaches the merged nodes it leaves on the frontier, and those a later
  carry joins keep attachments nothing reads until a compaction, 8.5-8.8% of
  blob bytes in two scratch imports (1,982 and 3,000 sessions), where the
  next open used to attach only the frontier it ended with. Those carries'
  appends, records of several megabytes, now happen inside a long import: an
  import killed during one (SIGKILL, Ctrl-C, OOM) leaves an incomplete last
  record that every later open of the pile refuses until an operator
  inspects and repairs the tail, as after any interrupted append. Before, a
  multi-path Codex import left that merging to the next open.
- `archive import --source codex` projects the 2026-09 rollout format
  (`event_msg/item_completed` with `UserMessage`, `AgentMessage` and
  `Reasoning` items) into the same content facts as the older
  `user_message`/`agent_message`/`agent_reasoning` events; before, those
  rollouts imported only their raw snapshot. Codex receipts are now keyed by
  their block, with locator, raw record, timestamp and path as occurrence
  annotations, so a fork or resume that replays its parent lands on the
  parent's receipts. Every Codex receipt id changes: re-importing a rollout
  that is already in a pile adds a block-keyed receipt beside each old one.
  Measured on sky (GB10 aarch64, shared): two forks of one parent (228.6 and
  229.6 MB) imported in one process into a fresh pile; the second grew the
  pile by 339.0 MB against 503.0 MB with the old receipt, of which 229.6 MB is
  the fork's own raw snapshot.

## 0.21.0 - 2026-10-01

- Update the source cohort to TribleSpace 0.47.0, GORBIE 0.19.0 and
  `maryml` 0.1.0; the Rust library and dependency alias remain `mary`.
  This does not switch Files' semantic model to WeMM.
- Name the standalone media-framing package `faculties-framed-stream`
  0.1.0 for publication; its library remains `framed_stream` and the
  workspace directory remains `framed-stream`.

- Add explicit native `files index --wemm` / `files similar --wemm` and reusable
  Files APIs sharing one prebound native CUDA model for text and PNG/JPEG.
  Model loading uses a read-only frozen pile observation with explicit unsafe
  immutable-prefix custody; writable Files/model inode aliases are refused.
  Descriptors pin the actual root/assets, GB10 compute and bounded input/kernel
  profile. Query ranking uses the GPU NVFP4 scorer and the ordinary Files
  relational content join. Unsupported or overlength input refuses its entire
  source foundation; no Nomic fallback, truncation or empty-success leaf.
  Legacy defaults remain separate, and no live index migration is performed.
  The bounded GB10 scratch gate passed: library/Files compile, three metadata
  tests, and a real Files fixture publishing three native DERIVEs whose NVFP4
  row handles match retained native embeddings exactly. Text and image queries,
  whole-foundation overlength refusal, and reuse of all 759 bindings passed.
  Its debug fixture took 50.51 s, including 37.85 s binding and 4.34 s indexing;
  this is scoped evidence, not general retrieval quality or throughput. Earlier
  compile and scratch-setup failures are retained; no production arithmetic or
  assertion was relaxed. Evidence: `files-native-wemm-20261001/gate-3`.

- Foreground faculty readers acquire exact descriptor, name, admission-definition,
  selected fact and body bytes through their retained Leech owner. Core's shared
  acquisition adapter keeps the original record/proof evidence and residency;
  obtaining bytes cannot advance an already-selected view or discover a later
  grant. Operational fact and register reads refuse unread selected support,
  naming its foundations rather than silently rendering a partial collection.
  Secrets retains its distinct local key-wrap policy. Import sessions and
  widgets keep their reader's acquisition owner alive; model discovery uses
  acquiring known-foundation selection without changing GPU computation.
  Passive health, discovery and explicitly resident-only APIs remain local.
  Reader usability is not bulk-sync completion.

- `files index` derives every Files commit that has no semantic row whose
  bytes are here or can be fetched, whoever saved it, and carries each
  index's rows into this key's merges; saving a file still embeds only this
  key's own files that have no row at all -- the one just saved, and any
  earlier one still waiting -- never another key's; a file whose row's bytes
  are not here is left to `files index`. Only a machine of the canonical
  compute embeds, after its golden vectors agree; `files index` on any other
  machine embeds nothing and carries the rows that arrived by replication
  instead of refusing. The note on files without rows no longer says that
  only a file's writer embeds it, and it counts a file whose only row has not
  arrived here as a file without rows: `storage::underived` counts a
  foundation only when none of its leaves has its output here, as
  maintenance does.

- `files index` maintains the Image and the Text index whatever the other
  did: one failing -- a file its model refuses, rows its carry cannot join --
  no longer ends the command before the other index is derived and carried,
  or before either lag note. Each index whose rows can be read gets its
  line, and each whose lag can be counted its lag note; every failure is
  returned after both -- for one broken index that can be its maintenance
  and the read of its rows, each named -- as are the indexes' failures when
  the pile cannot be read after them. `files add` prints one "Semantic
  index not maintained" line per index that failed.

- A faculty opens its pile as the key it signs with exactly when what it does
  depends on which MERGEs and MAPs the fold believes: it publishes them (a
  carry, or attaching after a write) or reads through them. The store's fold
  then believes that key's MERGEs and MAPs and no other key's, so its own
  carries are believed and its reads take its own attachments instead of
  reading every commit from its bytes. On a store opened as no key (or as
  another key) a root carry (`maintain_downstream`, and `carry_facts`, which
  panics on it) fails with `HostMismatch`, while a write's upkeep
  (`ensure_downstream`) and the seeding of a newly attached collection
  (`seed_attached`) attach nothing and succeed: the commit is done, and a
  reader reads it from its bytes. `Storage` opens this way for
  one-shot and shared operations alike, through the new `open_store_as` and
  `open_pile_strict_as`; the new
  `open_pile_signed` loads the signer and opens as it in one step, and the
  Archive and Code import writers, the Duplex transcript, `carry_scope` and
  `publish_fragments` open through it. A shared `Storage` whose key file is
  replaced while it is open refuses further operations until restarted,
  instead of folding as the old key. `open_pile_strict` and `open_store` open
  with no host and believe no MERGE or MAP: they remain for readers that hold
  no key and for record writers such as the two migrations.

- Every faculty's Succinct and Rank9 pair, and the compass and body
  registers, the wiki supersession index, the Code and Archive BM25 indexes
  and the Orient receipt id set, are attached to their source instead of
  derived under its policy: `storage::fact_pair` attaches the pair, reads go
  through `FactRead::read_facts` (the attached Rank9 cover plus every source
  foundation it does not reach, read from its own bytes), and upkeep attaches
  the source's frontier (`ensure_downstream`) or carries the source first
  (`maintain_downstream`). The WRITE-admission checks on the views are gone,
  since an attached collection has no policy, and so are
  `require_readable_writes` and its own-lag bookkeeping: a commit with no
  attachment yet is still read. `FactLag` counts the foundations each
  collection of the pair does not reach. Stores are opened as the signing key,
  whose MAPs are the only ones believed. The Archive BM25 mapping implements
  `AttachMapping`: a node holding a block that references a part it lacks is
  refused and the block is represented at a merged node that holds both, but
  a node holding only some of a block's parts is indexed from those parts
  with nothing refused, so its law holds for covers whose nodes hold whole
  source units. Faculties' own importer commits whole units, which
  `every_import_commit_holds_whole_blocks` pins; that is a premise about
  the input, not something the writer enforces. Three ignored tests are the
  acceptance tests of the structural fix (a per-fact text index over the
  content fact's payload, blocks ranked at query time). Secrets attaches its pair the same way; its
  `SecretsLag` counts unattached foundations and its support is the source's.

- The exact collection API is gone from core, and with it every place a
  faculty asked for a support: the archive search maintains its fact view
  and its BM25 index, attaches both from one snapshot and compares their
  supports, maintaining once more if a commit landed between; the wiki
  supersession index is read the same way; a Teams credential-only refresh
  keeps the session's facts and support; the secrets collection's ensure and
  maintain are the plain calls, its exact variants and `snapshot_exact` gone,
  and it ensures the source root first when the derived levels do not yet
  cover every admitted commit, so a missing payload is reported, not hidden.

- Reads attach what the maintenance worker carried and never maintain. Every
  read helper (compass, body, wiki, habits, discord, decide, cognition, atlas,
  relations' read-only calls, the widgets viewer) used to ensure its source and
  maintain its chain before attaching, guarded by "when the signer is
  admitted"; under one-of-three roots every host key is admitted everywhere,
  so every read paid the chain's catch-up as a writer. Measured on sky,
  2026-09-20: a compass read cost 49 s, 13.5 s with a key nobody admits, and
  956 s for the first read after a note. A read now freezes a snapshot and
  attaches the resident views; write paths keep their maintenance; a commit
  nobody has carried yet waits for the worker, like one nobody has synced.
  With core's frontier in the coverage index, `compass show` on the live
  26 GB pile takes 4.4 s and prints what the old read printed in 877 s.
  Tests that wrote and then read call a worker stand-in in between.

- Add `code`: a source catalogue that answers questions grep structurally
  cannot. An ITEM is one declaration identified by its normalized token stream
  and NOTHING else, so byte-identical code in two files is one item with two
  PLACEMENTs and duplication is exhaust rather than a feature — the pile's
  content addressing is the clone detector, with no hash attribute and no
  comparison pass. A UNIT is one `(repo, path, content)` triple, so
  re-ingesting an unchanged tree parses nothing and grows the pile by zero
  bytes, and two machines cataloguing one commit converge under `cat`. A SCAN
  is one repository at one commit, and every answer ends by naming the
  revisions it was true at, because an absence without its denominator is how
  a wrong absence claim gets made from a stale checkout.

  Judgements annotate those cores instead of entering them — kind, name, doc,
  signature, visibility, mentions — so a better extractor re-annotates the same
  entities rather than re-minting the world. `mentions` is one repeated
  identifier relation carrying every path segment and every `::`-joined prefix,
  recovered from macro token streams as well as the AST, which is how a path
  that only ever appears inside `pattern!` is queryable at all. It is
  deliberately UNRESOLVED and positionless, so a common identifier prints a
  spread line and that caveat instead of a confident list.

  Verbs: `ingest` (git is the walker — `ls-files`/`ls-tree`/`cat-file
  --batch`), `find` (definition, or an affirmative ABSENT verdict with its
  denominator and exactly-queried name-similar near misses), `uses`, `show`,
  `dup`, `stats`, `index`, `search`, and `blame` (a `git log -S` seam, because
  git shows the diff and so cannot misread a rename-with-edit as a removal).
  `find`, `uses` and `show` never touch BM25: a lexical index cannot represent
  absence, and an empty `find!` IS the answer.

  The lexical tier is two stock `TextAttributeToBm25` derivations over
  `code::doc` and `code::source_tokens` with the `Code` tokenizer — no new
  mapping, no new algorithm id, and therefore queryable from `trible pile
  collection search` with no code. `code ingest` never maintains an index and
  neither does a read; `code index` does, once, explicitly. Search ranks FILES
  rather than declarations and attaches derived evidence: the three rarest
  non-ubiquitous `use` roots of each file by corpus frequency, counted one
  query per candidate, plus the overlap with the top hit. There is no
  vocabulary of "GPU things" anywhere in the code.

  Schema `faculties/src/schemas/code.rs`, all ids minted with `trible genid`
  on 2026-09-17 on this machine and pasted verbatim:

    DEFAULT_SCOPE_ID       EB416080F8F2C34CA05598C4FCBA3535
    KIND_UNIT              A52225D11B70645750139A3776DD3230
    KIND_ITEM              47F7160C12A15702D5A3DFB5227FE79C
    KIND_PLACEMENT         34E05E4F4155C853CD97C2D58B647CBF
    KIND_SCAN              3213AAE6414EEEAAA712C17ED5CBD308
    EXTRACTOR_RUST_SYN_V1  603D7068C8F1B92D5D20AA9206ABF467
    repo                   8FBE9F0E3A11E45DBAC45692DDB44514
    path                   32CDF6DB5C03778BE5EFD193B7421957
    language               35F62EB70939951867305D9D986AE68C
    doc                    4D5F0C0A0778939732A813D4100149CC
    parse_error            CE2FACA8CFB8FABE1D3C54498D6374E3
    import_root            22CAE18A57BDA43133B65547A6689663
    kind                   A0ED33675DF3B92867FD68177794BEDD
    visibility             41DAF4F9B5A081674E272996B89D818F
    signature              6937C17DB1414657A0578447A8F6EAE3
    mentions               9ECEFFBFC44F689A941C1214E0BF4C46
    unit                   7E04326235C8A7A7EB1C3F8CB07C8A7F
    item                   AEE10E1CADC91638D3906B40C3790723
    within                 11A6CB6787AB1BFA17B25579239670F2
    commit                 D2C9BF2E62C5EAFFA2299BB2B58747DA
    holds                  110B07579AB1B8E3E95B7239B82AF1C0
    extractor              F7DF8119B5470CF8BF692C5C5B5680B3

  Re-declared in the literal-pinning form rather than minted, because
  `triblespace-macros` already publishes these byte identities and its
  compile-time instrumentation records macro invocation sites against exactly
  them, so a pile holding both can join the compiler's record of a macro site
  with the catalogue's record of the same file:
  `source_range` (8ED33DA54C226ADEA0FFF7863563DF5F, LineLocation) and
  `source_tokens` (B981AEA9437561F8DB96E7EECBB94BFD, Handle<UTF8String>).
  Reused rather than near-duplicated: `metadata::tag`, `metadata::name`,
  `metadata::created_at`, `metadata::description`, and `files::file::content`,
  so a file added by `files add` and catalogued by `code ingest` addresses one
  blob.

  Every open-vocabulary string is `Handle<UTF8String>`; only the closed
  vocabularies (`kind`, `language`, `visibility`) are `ShortString`, because
  `ShortString` holds 32 bytes and overflow panics the encoder — 19% of the
  distinct declared identifiers in this corpus are longer than that, and
  `pub(in crate::a::b::c)` is a real spelling here.

  Semantic search is NOT included and is not stubbed. It needs a measured
  embedding throughput figure (nothing in the search crate records one) and a
  decision about where the `mary-model-graph` collection lives relative to the
  code collection; both belong before the code, not after it.

- Orient suppresses Compass/status-window activity attributed to the observing
  persona through any settled same-person anchor, including repeated author
  fields. Unknown authors remain visible: callers must provide `--persona` or
  `PERSONA` to author attributable Compass actions; a shared signing key is not
  a persona. Due Habit reminders and health alerts remain attention events,
  not echoes of their creator's actions.
  Message applies the same envelope-level exclusion when repeated sender
  fields include self; another sender witness cannot turn an own send into news.

- Add `orient daemon`: one persistent store and observation loop, delivering
  complete reports to an explicit executable callback over stdin. Callback
  exit zero precedes the existing Presented receipt; failure stops the daemon
  without acknowledging that report. No agent-handled acknowledgement or
  delivery retry queue is added. Habit transitions retain their in-process
  baseline instead of repeatedly rearming an already-due intention. SIGINT,
  SIGTERM and optional run duration return through checked storage close.
  Replace the Codex print-and-queue wrapper and per-prompt/rearm hooks with a
  single stdin-to-queue callback; daemon reports never also appear on stdout.
  Best effort remains explicit: a crash after callback acceptance but before
  receipt publication can duplicate a report, and a restart may remind about
  a still-due habit. Existing one-shot wait/poll behavior is unchanged.

- Restore authorized eager maintenance at Faculty read and publication
  boundaries, including Orient, Message and Habit. Ordinary actions carry new
  COMMITs into their query projections before success; post-COMMIT upkeep errors
  explicitly retain that publication fact. Existing non-maintainer fallbacks,
  source admission and immutable selected observations remain intact. Orient
  refreshes its private Presented set using the existing receipt-maintenance
  patch and separately carries Habit completions; peek never presents.
  Resident-only health upkeep and unchanged-prefix checks preserve the local
  health boundary without treating the daemon as the freshness authority.
  After upkeep, an unchanged selected wait view is retained without repeating
  attachment or resetting its Habit clocks; pending payloads still retry.
  This supersedes the daemon-only reader policy recorded below; it adds no
  collection, grant, replication selection or GPU work.

- Message asks the collection instead of keeping a copy of it. The row types,
  catalog loaders and closed-world validators are gone; every operation runs a
  typed `find!` where it is used. Inbox membership is two joins, the second
  across the Message and Relations views on the group snapshot frozen at send
  time; a reader's settled identity is a membership constraint the engine joins
  on; an acknowledgement is an `exists!`. Results are bags that the consumer
  deduplicates, so a repeated field is another witness rather than a rejected
  record, and an unsettled third-party identity can no longer fail a read.
  `MessageObservation` carries its query's columns. Triage and the message and
  timeline widgets ask the same shared query rather than loading their own
  catalogs. No change to the read/write split, the maintenance contract or the
  delivery semantics: frozen snapshots still decide audience, settled identity
  still widens receipts without rewriting attribution, and a sender still
  cannot acknowledge their own envelope.

- Remove the generic storage-snapshot clock. Health freshness, Habit evaluation
  and Secrets delivery deadlines use explicit application times; immutable
  facts, proof evidence and selected frontiers remain frozen across payload
  retries. Generic `storage::read` callers retain their existing interface.

- Own a `Leech<Pile>` for foreground Faculty storage. Snapshots and exact
  payload acquisitions retain the existing interfaces without building a
  serving inventory. Local authored writes and close remain available; no
  Message selection, maintenance policy or bearer-protocol change is included.

- Orient wait reports already-due habits addressed to its persona from the
  first Habit-ready observation after each arm, until completion is visible in the
  maintained Habit view. Untargeted habits retain their quiet initial baseline;
  a changed completion-relative cooldown identifies a new due transition.
  Habit reports add neither presentation receipts nor inline maintenance.
  A missing directed-news body no longer discards a prepared Habit observation
  or withholds its cooldown sweep. Timer evaluations refresh the pending
  observation's own Habit context, so later body delivery cannot resurrect an
  older Due result. News remains unacknowledged until its selected bodies are ready.

- Pin the release source cohort to explicit application clocks, scoped watched
  maintenance and the CPU-parallel Trible build. CUDA remains an opt-in backend;
  runtime pool size and deployment quotas are separate from compiled availability.

- Message reads attach the resident indexed views without maintenance or raw
  source fallback. Edits explicitly maintain the Message Succinct/Rank9 chain
  when admitted to both targets, otherwise query the available views; source
  WRITE still gates publication. Relations lookup remains read-only. Remove
  the hybrid residual path and model independent Relations maintenance at
  explicit frontend-test fixture boundaries.
- Use Bash for the OOM-expendable Rust compiler wrapper so Cargo's hyphenated
  executable-path variables reach integration tests unchanged; retain the
  existing Linux OOM guard and child exit status.

- Orient retains target-first collection snapshots and checks their consulted
  record, proof, and blob dependencies before refreshing. Unrelated hydration
  no longer rebuilds the attention and health views; exact missing-body retries,
  health freshness, and Habit deadlines remain independent. Ordinary traces and
  widget cache tokens use physical covers without expanding historical support.
- Receipt facts now live in the signing zooid's private `orient-receipts`
  collection. An ordinary EntityIdSet derivation over event values supplies
  membership checks; `created_at` annotates the receipt without changing its
  identity. Output acceptance still precedes its COMMIT. Lagging projections may
  repeat events, never block the waiter. `orient import-receipts --persona X`
  explicitly imports only X's resident legacy receipts, preserving their IDs and
  existing times, without baselining unseen events or altering the old ledger.

- Add an opt-in `ORIENT_TRACE_REFRESH=1` diagnostic for Orient: stderr-only
  refresh triggers, attachment/view/query timings, and equality of already
  selected physical covers. Diagnostics never request historical support.

- Adapt maintained register and Archive search readers to typed backing views.
  LWW winner preparation and BM25 scoring preparation are explicit query steps;
  Archive search keeps a cover of shared carriers rather than serializing a
  temporary union. Source writes, maintenance policy and collection identities
  are unchanged. Release checkouts pin the tested TribleSpace/Mary/GORBIE
  cohort and both required CubeCL sibling paths.

- Orient no longer performs collection maintenance on reads, including its
  health-first and wake inputs, regardless of WRITE authority. It attaches one
  frozen resident target snapshot and leaves upkeep to explicitly selected
  background maintainers. Presented receipt publication remains explicit;
  consuming news uses its resident ID-set projection without a completeness
  barrier. Add authorized-reader and external-upkeep
  regressions, including frozen views and health freshness.

- Wiki create/import and Compass add/move/note prepare from resident rollups
  when their signer cannot maintain those targets. Publication checks source
  WRITE independently; selected references and bodies are still checked, and
  only the source COMMIT is required. Wiki frontier edits and Compass priority
  changes retain their complete-source preparation in this bounded change.

- Pin the build root to AnyBytes `066c32a7` so temporary archive sections
  freeze without a per-section durability flush, including during resident
  rollup reads. Explicit `ByteArea::persist` retains its synchronization
  barrier. Stored facts, collection handles, and faculty behavior are unchanged.

- Persona-bound Orient wake no longer waits for historical Presented rollups:
  its requested overview does not filter already-shown events. Shown-event
  receipts still publish after output acceptance; poll/wait dedup is unchanged.

- Orient wait retains pending observations at their exact store watermark.
  Absent selectors do not repeat attachment without relevant changes; failed
  exact payload reads retry against selected views even when only a provider
  appeared. Health polling reuses its targets while freshness and Habit
  deadlines keep advancing.

- Memory prepares ordinary journal, context, cursor, and provenance operations
  from resident maintained targets, without requiring complete historical root
  payloads. Each authorized mapping hop can still catch up from resident input;
  readers without derived WRITE reuse the existing rollups. Creation follows
  the same normal read path and preserves hard-reference checks and publication.
  Explicit `memory embed` enumerates that resident observed journal; selected
  summary/image reads and embedding publication still report their real errors.

- Message, Compass, and Wiki ordinary readers no longer acquire whole source
  collections before attaching resident rollups. A cold new COMMIT does not
  hide an already readable target. Message sends and acknowledgements check
  source WRITE only when publishing, without requiring derived WRITE; explicit
  Wiki and Compass update preparation retains its source acquisition.

- Separate Secrets replication, publication, and per-version DEK delivery.
  Immutable resource descriptors bind the secret ID, encrypted body, collection,
  and delivery policy; bound recipient envelopes carry that exact resource.
  CLI/MCP grants can constrain future delivery and onward delegation through
  capability-definition facts, without expiring collection COMMIT admission or
  making already-delivered envelopes unreadable. Grant-by-secret preserves the
  recovered body/resource binding, so another collection writer cannot redirect
  it to a different secret. Legacy envelopes remain decryptable without gaining
  new delivery authority. Resource kind `8DE676F5445D85A874435C68C9C387E4`,
  envelope magic `0AFF57FBB4533A0E74171F2B7893BDC9`, and delivery-bound anchors
  `08CA9343966A09348C3C9B8369021DC0` / `17757D913DFEE244444735ED933953CE`
  were minted with `trible genid` on 2026-09-14.

- Read the support certified by resident target rollups, including when their
  historical source payloads or writer proofs are absent. Secrets and credential
  consumers share the final target snapshot; only a typed lack of producer
  authority falls back to a resident read, while real acquisition and algebra
  errors propagate. Update migration consumers for descriptor-defined actions
  and witness-bound equations without changing historical collection identities.

- Codex Orient notifications forward only the captured news, without an added
  preamble. Event text, sender attribution, queue retries, and watcher ownership
  are unchanged; rearming instructions stay in the standing hook guidance.

- Relations, Message, Compass, Wiki, and Orient can read resident rollups
  without WRITE on their derived targets, even when source commits arrive
  before their images. Authorized producers retain inline upkeep for local
  read-your-writes; edits and acknowledgements retain their current preparation.
  Orient also applies this rule to its health-first and wake inputs, while
  consuming notifications still requires its own Presented receipts to become
  visible. A non-consuming peek can read older receipt views. Wiki's Latest
  descriptor now inherits the source policy rather than the reader's key;
  ordinary owner-private identities are unchanged. This does not grant access,
  deploy background maintenance, or rewrite existing entities.

- Files semantic indexes now carry explicit text, vision, and tokenizer root
  references plus their model collection handle. Golden observations, other
  models, and differently packaged support no longer change the descriptor for
  the same selected references. New golden vectors are separate observation
  entities pointing to Mary `model_root`, without taking ownership of or adding
  facts to model roots. Historical vector facts and ids remain readable in
  place; all matching observations participate in comparison. This is a new
  descriptor algorithm, not an automatic migration or index recomputation.
  It uses TribleSpace's algorithm `2B69128192930EE0782CCA03B97677F5` and tokenizer
  anchor `E6A241C22B0457CD24AE65C1FC6AC177`, minted with `trible genid` 2026-09-14,
  and Mary's shared collection-reference anchor `CC07F0AFB3DCFD254A54A883E86E2617`.

- Golden vectors for the Files semantic index. `files golden` embeds a fixed
  sentence and a fixed procedural image with the pinned nomic models and
  compares the result to the vectors recorded on the model roots
  (`nomic::golden::{text_embedding,image_embedding}`, minted 2026-09-14);
  `--publish` records them from the canonical compute where none is. Before
  `files index` or `files add` publishes a row, the device must reproduce the
  recorded vectors to cosine 0.999, so a driver or kernel change cannot split
  the index in two without anyone noticing. A root with no recorded vector
  publishes with a warning.

- `files similar` ranks one row per file content: a mail attachment saved
  several times is several entities over one blob and printed once; the
  query's own bytes are left out under every entity that carries them. The
  `--floor` help states the measured cosine bands of the index.

- Files reads never ask for WRITE: `with_files_view` maintains the Succinct
  and Rank9 targets only for a signer the descriptor admits as a writer, and
  attaches the views as they stand for any other.

- Body frame capture now passes the configured `REACHY_DAEMON` origin into the
  embedded Reachy SDK shim. Local origins retain the local media path; remote
  origins use the SDK's network/WebRTC mode, so camera capture follows the same
  robot as native pose and motion calls instead of silently forcing localhost.

- Public `voice shout` now prefers Soma's bounded streaming playback when its
  configured `SOMA_URL` is reachable, propagates backpressure into synthesis,
  treats cancellation as barge-in, and reports completion only after Soma's
  ring returns an exact drained-sample receipt. Private `voice say` has no Soma
  route, and Voice only selects Soma when `SOMA_URL` is explicitly configured.
  The Soma server, Hear, and Duplex now share its canonical local endpoint
  (`http://localhost:8383`) from `soma-client` instead of carrying stale port
  literals; native-device and Reachy-daemon fallbacks remain explicit.

- Use the existing durable signing key for collection maintenance as well as
  COMMIT publication. New MERGE/DERIVE equations require target WRITE authority;
  readers may reuse an already realised cover without becoming its producers.
  Native target discovery no longer repeats signature verification or exposes
  a second crypto-diagnostics catalog. This source requires the signed-equation
  TribleSpace cohort; legacy unsigned equations need explicit endorsement or
  ordinary recomputation by an authorised writer, not entity-ID migration.

- Habit definitions support repeated explicit persona targets through CLI
  `habit add --persona LABEL_OR_ID` and MCP `habit_add.personas`. Omitted
  targets stay global, independent of ambient `PERSONA`. Orient filters
  before reading attachments or running conditions, both on initial reads
  and timer sweeps; passive show follows the same selection. Existing global
  definitions keep their identities and need no migration.

- Portable bootstrap onboarding now distinguishes Orient notification from
  Codex turn delivery, teaches the one-shot queue wrapper and per-window
  persona/session ownership, and documents the current Habit filtering and
  in-process retry limits. The scaffold exercise uses the atomic cohort
  installer. Updated seed text ships when the bootstrap binary is rebuilt.

- Codex Orient hooks launch a one-shot wait-to-queue wrapper: successful news
  wakes the same thread through `codex queue`, with sender provenance retained
  in the notification. Failed queue delivery retries the captured report;
  lifecycle guards recognize the wrapper during retries. No new Orient flag,
  schema, model loop or Rust binary rebuild is needed.

- The aggregate MCP catalogue now retains one explicitly shared pile, I/O
  runtime and lazy-fetch peer across tools, adapters and protocol sessions.
  Native operations accept the same storage owner while preserving fresh
  snapshots and one-shot CLI lifetimes. Tool discovery remains I/O-free;
  graceful server shutdown closes the store and reports flush errors. No
  global path cache, IPC fetch service, schema change or migration is added.

- Health freshness is reader policy over `created_at`, not producer-declared
  expiry. Orient accepts `--health-max-age SECONDS` (or
  `TRIBLESPACE_HEALTH_MAX_AGE_SECS`), native `with_health_max_age(Duration)`,
  and explicit MCP `health_max_age_secs`; all default to 180 seconds. The same
  limit drives show, poll, baseline, and wait's stale-report deadline. Historical
  expiry annotations are ignored and healthy heartbeats remain quiet; no migration.

- Orient shows resident local daemon health before ordinary source acquisition.
  Poll and one-shot wait surface stable alert/recovery episodes through the
  existing presentation ledger; healthy heartbeats stay quiet and a stale
  latest report wakes wait without a new append. Health reads maintain local
  fact and LWW targets only, never probe the network, and distinguish reported
  pairwise record convergence from DHT publication and blob availability.
  Reporting must be explicitly configured on the daemon; absence is unknown.

- Add native MCP Streamable HTTP alongside stdio, with the same complete tool
  catalogue and ordered image/audio/resource responses. Extract the aggregate
  catalogue into a reusable library; keep pile/key/model configuration owned by
  the launcher. HTTP adds bearer-token-file authentication, exact Origin checks,
  independent expiring sessions, bounded admission/body reads, and a sequential
  native worker outside the I/O runtime. Public TLS/OAuth and per-user routing
  remain with the hosting edge; no live service cutover or new OAuth authority.

- Pin the source/release cohort to the Pile concurrent-append fix. A reader
  encountering an incomplete append rechecks under the existing exclusive lock
  before reporting corruption; persistent malformed records remain errors.
  Pile records, sync protocol, and collection identities are unchanged.

- Compass, Message, and Wiki now have reusable operation APIs, tailored CLI
  adapters, and explicit native MCP tools registered in the aggregate server.
  Write receipts expose IDs without requiring another Rust caller to parse
  command output. Preserve collection, frontier, priority, delivery, and read
  receipt semantics; no schema migration or service activation is included.
  MCP prose is literal rather than `@file`/stdin syntax; Message senders and
  optional Compass attribution are explicit, not inherited from `PERSONA`.
  Wiki export preserves selected revision bytes as a binary resource or raw
  CLI stdout. Filesystem batch/import UX stays CLI-only. The shared CLI output
  runner now also supports independent Clap grammars without `Spec` lowering.
  Compass titles adopt the same `@@` escape as notes. Message listing acquires
  selected content before emission and correctly returns no entries at limit 0.

- Atlas and Files are library-first with explicit `cli` and `mcp` entrypoints.
  One aggregate `faculties mcp` server registers their tools in-process; thin
  individual CLI binaries call their adapters. Remove shared CLI-to-MCP grammar
  generation and synthetic native invocation dispatch. Atlas exposes owned
  metadata observations; Files exposes typed import/export/presentation and
  extraction operations. Pile identities and framing are unchanged.

- Files MCP uses recipient-specific interfaces: `get` takes only an id and
  returns original bytes; `add` accepts base64 data instead of a host path;
  `resolve` takes literal selector arrays. Numeric arguments are JSON numbers.
  `view` replaces experimental `read`, with bounded PNG/JPEG conversion and
  resizing, exact original export, and explicit unsupported audio/PDF conversion
  errors. Fetch imports bytes directly instead of staging a caller-named temp
  file, and bounds the response while downloading.

- Explicit binary exports stay byte-exact on CLI stdout even when
  `DRIVE_ENDPOINT` is configured, so redirected `files get <id> @-` remains
  usable. Only text/image/audio perception opens the Drive connection; exports
  are never sent as senses. MCP binary-resource output is unchanged.

- Native Faculty output now emits ordered text, image, and audio parts through
  a fallible incremental sink. MCP preserves partial
  output on handler errors and keeps pile/key configuration launcher-owned.
  The shared CLI runner routes output to Drive's existing `organ/1` receiver
  when `DRIVE_ENDPOINT` is configured, otherwise to the terminal. No schema
  migration or live service cutover is needed for this frontend boundary.
  The unchanged `framed-stream` crate moves here from Drive so public source
  builds can use the native framing without a private Drive checkout.

- Message inbox reads retain exact opaque participant IDs when Relations
  metadata is not resident. Unobserved anchors identify only themselves, not
  invented aliases or known-distinct people; known identity conflicts remain
  errors. Missing profiles or selected label bytes display the full anchor with
  an explicit unavailable marker instead of hiding the message. Reader
  selection, profile forks, message body errors, and frozen group delivery are
  unchanged.

- Live Faculty snapshots now support shared async exact-blob reads without
  requiring a mutable store at each payload read. Records, authorization time,
  selected covers, and passive residency observations remain frozen while
  explicitly requested bytes may be fetched and cached. Relations uses this
  snapshot reader for cold persona labels and aliases, including publication
  paths, without rerunning the operation or emitting `WANT`. Other live callers
  retain their payload-retry adapter while adopting the new snapshot type.
  No schema changes, entity re-identification, or pile migration are required.

- Add `migrations resource-capabilities` for the exact direct READ/WRITE-policy
  roots from core `35ec1817`. Plan and publish separately by author, with an
  optional explicit authority root, exact descriptor handles, and report-only
  predecessor inventory. Re-sign only the selected author's verified COMMITs
  over unchanged data/metadata handles, including sparse replicas; report other
  authors as deferred. Register complete current capability-definition closure,
  including Secrets' explicit owner key-delivery binding. Zero matching author
  input is a no-op and deterministic replay adds no bytes. Historical AUTH,
  descriptors, and records remain untouched; grant reissuance is separate.

- Secrets key delivery has its own capability definition and explicit policy
  binding on the source collection. Replication READ never selects DEK
  recipients; both initial sealing and additive envelope maintenance query the
  key-delivery audience. Expiry stops new delivery, not opening resident wraps.
  Default private descriptors explicitly bind delivery to their owner; custom
  descriptors must provide a supported binding. This changes descriptor handles:
  historical sources need an explicit additive descriptor/recommit transition,
  not an equal-name bridge or a READ fallback. Existing secret IDs, ciphertext,
  and wrap records are unchanged; no live transition is performed here.
  Key-delivery action ID minted with installed `trible genid` on 2026-09-06:
  `4E350A11267E4E0DA8F547610594D148`.

- **Memory context is now density-shaped recollection, not a tiled exact
  cover.** A continuous logarithmic-age gradient maps the reader's available
  character space across lived time. Each candidate's charged length defines
  one ideal temporal slot on that map, and the greedy walk chooses the memory
  whose actual start and end best match it. Gaps, overlap, wobbling temporal
  centres, and omitted detail are valid active recall while the pile remains
  lossless; broad old arcs emerge from the gradient and available support
  rather than a special coverage rule. The sampler's greedy SPACE order is
  rendered unchanged: there is no chronological repair that relocates a chosen
  memory and hides where the journal lacks appropriately dense support. Remove
  tile/detail controls and `memory levels`; `memory churn` now replays
  the sampler by journal observation time and reports any unselected stretch
  longer than one quarter of the available life. Budgets charge the exact
  rendered range/body framing as well as optional per-chunk consumer overhead.

- Orient and Body intent reads now select resident fact and register targets
  from one final store snapshot. Remove Orient's separate source-support vector
  and ordinary exact-support attachment; lagging positive latest/status joins
  remain useful without equal supports. Wait retains its polling watermark and
  authorization instant, and payload acquisition preserves the already-selected
  views even if a concurrent writer maintains newer targets. No data migration
  or implicit `WANT` is introduced.

- Wiki frontiers now join the maintained positive `LatestIndex` relation;
  Compass and Orient status queries likewise join known LWW winners. Facts
  ahead of a derived relation cannot expose unseen current states. Ordinary
  Wiki, Compass, and widget readers maintain facts and indexes independently,
  while explicit migration requests retain exact support.
  Widget cache identities include each relation's support so index-only progress
  refreshes projections. The latest descriptor uses the new core `(H, D)`
  encoding; old observed-only artifacts are not reinterpreted.

- Remove `storage::FactCollection`. Consumers register ordinary typed Succinct
  and Rank9 collections explicitly, retaining the same descriptor policies and
  identities. Ordinary fact readers advance each mapping with `maintain` and
  read the resulting snapshot instead of preselecting a foundation-wide support.
  Exact support remains available for explicitly selected observations;
  no schema or pile migration is needed.

- **Foreground Message, Orient, Wiki, Compass, and ordinary Files reads can
  acquire cold blobs.** The shared
  live store reuses `Peer<Pile>` and starts its network host only on a missing
  exact-handle read. `TRIBLESPACE_PEERS` provides DHT bootstrap routes; transport
  identity is separate from the durable signer. Selected-text preparation can
  acquire missing bytes without changing frozen facts/support or authorization
  time, repeating publication/output, or creating implicit `WANT` records.
  Exact Relations IDs no longer fetch unrelated labels. Sparse-data regressions
  cover delayed bodies, labels, MIME metadata, absent descriptors, unchanged
  snapshots, and delayed presentation. File extraction prepares the selected
  bytes before touching its destination; Wiki and Compass prepare their selected
  payloads before rendering or publishing. Files similarity/embedding work and
  other plain-Pile callers remain resident-only during the port, so this cohort
  does not yet permit a deployment-wide switch to records-only replication.

- **Secrets uses collection authority directly instead of maintaining a
  parallel vault-authority system.** One ordinary source collection is one
  actual policy boundary. Each immutable secret version has a fresh random DEK
  sealed additively to the finite subjects admitted for key delivery in
  one frozen store snapshot. Later grants add only missing wraps across the
  collection; ciphertext and opaque secret ids do not change. Vault custody
  keys and epochs, the `secrets-access` inbox, Secrets-specific READ claims,
  proof-id envelopes, per-writer access bundles, and decrypt-time expiry checks
  are removed. Envelope maintenance reads self-contained capability paths from
  the same frozen snapshot as the ciphertext; a concurrent grant is handled by
  the next additive pass and no authority-specific blob acquisition or durable
  `WANT` is involved. Existing secret and wrap facts retain their published
  schema; old headers and access facts are inert.

- **Orient reads maintained Succinct collection snapshots directly.** Messages,
  Mail, Teams, Compass, Relations, Status, Habits, and Orient presentations
  remain separately queryable instead of being copied into one temporary
  `TribleSet` or retained in a Rust catalog. Maintenance advances the raw and
  Rank9 mappings from their resident sources; observation then attaches each
  target collection to one final immutable pile snapshot. Compass facts and
  status join through positive known-winner membership. Durable acknowledgement
  is the relational
  `Presented(persona, event)` set, and output is flushed before presentation is
  recorded. Wait keeps its last readable view while required view input is
  unavailable and retains the exact pre-maintenance pile snapshot as its polling
  watermark, so maintenance writes cannot hide a concurrently arriving commit.
  Compass's maintained status
  register now inherits the configured source collection policy.

- **Runtime collection opens no longer probe retired Repository history.**
  Every caller opens its configured native descriptor directly; the obsolete
  `legacy_hint` ancestry walk, branch-name table, and frozen compatibility
  fixture are gone. The explicit `migrations collection-policy` command remains
  the one shipped transformation and ordinary reads have no hidden migration
  scan.

- **Orient validates the data it observes, not every historical row.** `show`,
  `wait`, and `poll` select resident target covers in one immutable snapshot, and
  typed query paths decode only selected payloads. A historical
  row outside those typed views therefore cannot poison every future
  observation merely by remaining in the append-only history.

- **A one-shot descriptor-authority migration re-seats ordinary faculty
  roots.** It registers each UTF-8-name, mandatory-authority descriptor,
  reuses the retired commits' exact data and metadata handles, and
  deterministically re-signs their distinct leaves. Planning and verification
  classify untouched residue; MERGE/DERIVE cache exhaust is rebuilt lazily,
  and historical vault ciphertext remains inert rather than extending runtime
  compatibility.

- **New Compass goals and notes use intrinsic occurrence ids.** Their immutable
  fields, including creation time, now determine the id returned by the typed
  constructors, so exact retries converge without a caller-minted `genid` and
  repeated occurrences at different times remain distinct. Existing extrinsic
  ids remain valid and indistinguishable to queries and validators; an explicit
  replay API is retained only for migrations and fixtures. Portable bootstrap
  now uses the same constructors and no longer preflights Compass for random-id
  collisions before publication.

- **Compass status reads now attach an exact maintained LWW index.** The
  Compass CLI, Orient, and the viewer consume the same exact snapshot rather
  than rebuilding `StatedOrder` joins on every read. The first read of a ticket
  may publish derived cache artifacts; subsequent reads of that ticket are
  read-only. Semantic commit success never depends on post-commit cache work.
  Wiki observation-frontier reads remain live until their
  staged-fragment API can carry an exact collection ticket without changing
  its in-memory semantics.

- **`wiki show` follows the entry forward by DEFAULT; `--exact` pins the named
  revision, and `--latest` is gone.** The default was inverted: naming a
  revision returned that revision's frozen text, and following the entry to its
  current frontier was the opt-in `--latest`. That is the wrong side of a
  default, because the failure it produces is silent, looks identical to
  success, and lands on the common case. It cost a real session on 2026-08-27:
  a plain `wiki show <id>` returned a superseded revision with no warning of any
  kind, its See Also carried a link the frontier had already repaired, and the
  reader — having no way to see the text was stale — invented an explanation for
  the broken link and rewrote a page around it. The mistake surfaced only
  because `wiki edit` reported a different parent revision than the one it was
  handed.

  It was also an inconsistency inside one faculty. A WRITE already follows the
  entry: `wiki edit <any member id>` joins the whole current frontier
  regardless of which revision id it is given (`edit_joins_the_complete_current_
  frontier`). Only the READ froze. Meanwhile `wiki lint` deliberately never
  rewrites a citation forward — a citation is pinned to the text its author read
  — so the corpus is designed to accumulate ids the frontier has moved past, and
  the reader is the only thing that can follow them. That mechanism was behind a
  flag nobody typed.

  Measured before changing anything, over the live wiki in `self.pile` (3264
  frontier revisions, one per entry, no forks): of 14555 well-formed
  `wiki:<32-hex>` citations carried by the frontier's own text, 11823 (81.2%)
  named a SUPERSEDED revision and only 2732 named a current head. Those stale
  citations are spread across 2274 of the 3264 live fragments (69.7%), name 2177
  distinct ids, and 10637 of them sit in clickable link syntax. Following each
  one forward, 11773 of the 11823 (99.6%) land on text that DIFFERS from what
  the cited id returns — so the old default answered with materially different
  content four times in five. Zero frontier citations name nothing at all, so
  this is not link rot in the usual sense: every target exists, which is exactly
  why nothing ever reported it. Reproduce with
  `PILE=… cargo run --release --example reference_census`, which now splits its
  "names a revision" bucket into current-head and superseded.

  `wiki export` follows the entry too, for the same reason and so the two reads
  of one id can never disagree; it takes `--exact` as well. Export's documented
  "fails on a fork" branch was unreachable while it resolved exactly, and is now
  live: it names the competing heads instead of guessing. `show` on a forked
  entry prints EVERY head under a banner naming them, because silently picking
  one would recreate the same class of wrong answer this change removes.

  `--latest` is removed outright rather than kept as a no-op: the only callers
  were two documentation lines, and clap's "unexpected argument" is a loud
  failure, which is the one thing the old behaviour was not.

- **`wiki links` audits the whole frontier, and says what kind of dangling a
  dangling link is.** The previous check treated every unresolved target as a
  BROKEN_LINK, which is wrong in both directions on a wiki whose convention is
  to link liberally. Three outcomes are now separated, because they mean
  different things and only one of them is breakage:

  * a target that is a real revision inside an entry whose every current state
    is ARCHIVED -- the live frontier dropped it under the citation, and this is
    the class that means something broke;
  * a LEGACY FRAGMENT ANCHOR, which stopped being a selector on 2026-08-18 but
    whose facts are still in the append-only store, so the reference is
    reachable through the compatibility path -- a migration signal, not damage;
  * a target no fragment ever had at any revision -- a forward reference, which
    the wiki's own convention says marks work worth doing rather than a defect.

  A citation of a SUPERSEDED revision is none of these: it names exactly what
  its author read, and `wiki show` follows it forward. A fork is
  likewise evidence, never a row to settle.

  Measured on the live corpus, this is not a cosmetic distinction: the old flat
  check reported "Checked 3264 entries, 0 issues / All clear!" while two
  frontier citations pointed into an archived entry the whole time. A revision
  id inside an archived entry is still a KNOWN id, so a membership test could
  never see it. The new report finds both, from 10253 frontier citations across
  3252 live entries.

  The report is diagnostic and never gates: `--strict` is the opt-in exit code,
  and it fires only on the archived-target class. The same walk yields the
  incoming direction for free, so unreferenced live entries are listed too, and
  the number of indexed legacy anchors is printed beside the class counts so a
  zero there reads as "none is cited" rather than "the index is empty".
  `wiki check` shares the classifier, and `wiki links <id>` now says WHY a
  selector failed instead of only that it did: a legacy anchor is named as
  one, along with the entry it stood for, and an id no fragment ever had is
  told apart from it. That is not hypothetical -- both wiki ids named by the
  standing orphan goals fail the lookup, and both turn out to be anchors
  (`720f8deb…` for "Review: S199 — Scoring Assumption Check", `772353f1…` for
  "Session Reflection: The Encoding Problem"), which "no Wiki id matches"
  alone could never have told anyone. Only the failure path pays for it.

- **`gauge`'s frontier model now lives in `faculties::wiki`.** `gauge` is
  wiki-only -- every faculty import in it is wiki or generic infrastructure,
  and it has no pile branch of its own -- so the entry/frontier/selector model
  it had grown belongs in the library where the wiki CLI can reach it, rather
  than becoming a second link extractor that drifts from the first. Both
  binaries now share one `wiki::tag_display_name`, which is also a small fix:
  gauge prints a built-in tag's name instead of its id.

- **Streamed Archive payloads now enter the artifact-serving protocol.** The
  Archive importer still validates and writes each source fragment's embedded
  blobs immediately, so large imports do not retain their bytes until the final
  collection commit. Those direct writes now pass through one operation-scoped
  `OfferCapture` and publish a canonical OFFER batch only after every put in the
  batch succeeds. OFFER grants neither authority nor retention, so an import
  rejected by later catalog validation remains semantically invisible and its
  orphan payloads remain collectible.

- **`duplex` stops owning the microphone, so it and `hear` can finally run at
  the same time.** A capture device can be held by exactly one process, and
  `duplex` opened CPAL itself while `hear` owned nothing and inherited Soma's
  one named device -- so the two could not run together at all. That was not an
  inconvenience but a structural impossibility, and it is why splitting hearing
  from speaking kept failing. Soma is now the single owner and fans one
  microphone out; `duplex` subscribes through `soma-client` like every other
  consumer. A live embedding stream for the thinking model AND a spoken channel,
  off the SAME frames, instead of choosing.

  The clock discipline is unchanged and slightly stronger: the ear thread blocks
  in `SomaCapture::next_frame` until the body has produced the next exact 80 ms
  frame and the generation loop blocks on the ear, so the period still comes
  from the hardware that will actually move the samples -- one layer removed,
  with no sleep, timer or polling interval anywhere on the path. The
  device-owning version polled its own capture ring every 4 ms; that is gone
  too. A loop slower than the world still skips FORWARD and counts it, because
  the model's step count is its clock and it cannot catch up by stepping faster.

  `--input <exact capture device name>` is REPLACED by `--soma <url>`, and
  `duplex devices` no longer lists capture devices: naming a second one would be
  offering back the thing that made the two faculties exclusive. The microphone
  is named once, in Soma. New `duplex ear` reads the body's frames through the
  same ear `run` uses, with no model at all -- the capture seam's gate, and the
  way to tell "the body is not producing audio" from "the model is not
  answering". New `duplex run --pause-file` holds the half-duplex pause file for
  exactly as long as this channel is AUDIBLE IN THE ROOM (the generation window
  plus whatever is still in flight to the speaker, which is later than the model
  is generating), so a `hear` reading the same body does not transcribe our own
  voice back to us. Inside `duplex` turn-taking still needs no file: `--gate`
  feeds the model digital silence while it speaks, in process, on the frame
  clock.

  REMOVES: `duplex`'s own device-rate resampler and channel downmix, which
  existed only because it opened an arbitrary capture device; Soma delivers
  canonical 24 kHz mono. The PLAYBACK device is deliberately still opened here
  by name -- it is multi-client on this hardware, so it never forced the
  exclusion the microphone did, and repointing an audio sink through another
  owner would move the say-privacy invariant across a process boundary before
  that owner enforces it.

- **`duplex run --spm` and a body frame in the clock line.** The weight pile's
  two halves have drifted apart -- the codec loader wants a `mary-model-bundles`
  collection, the pile-side SPM loader still wants the `mary-model-graph` the
  bundle migration replaced -- so no pile satisfies both and `duplex run` could
  not load at all. `--spm <path>` overrides the tokenizer from a file, the same
  flag `mary`'s own PersonaPlex bins take; whatever it loads is still checked
  against the model's `TEXT_CARD`, so a wrong tokenizer stays a loud failure.
  The periodic clock line now reports the BODY's frame index, which is the one a
  `hear` on the same microphone is counting too, so two logs can be laid side by
  side and read as one instant. The startup line no longer claims a join point
  it does not have yet: it printed "joined the body clock at frame 0" before any
  frame had arrived, which is exactly the thing a shared microphone makes untrue.

- **`hear`'s default `--model` could not select a model root.** It spelled the
  source `google/gemma-4-e4b-it`; the pile's root selection is case-sensitive
  and wants `google/gemma-4-E4B-it` (which is what `mary`'s own `gemma_hear`
  passes). The HF side files resolved either way because the macOS filesystem
  lookup is case-insensitive, so nothing showed until it was run against a real
  pile -- `hear listen` and `hear once` failed with "no model root matches" for
  every user who did not pass `--model` themselves.

- **The ears become a faculty, and they hand over embeddings.** `hear` replaces
  `converse`: it reads Soma's framed 80 ms capture stream through
  `soma-client`, segments utterances with an energy VAD, and hands over AUDIO
  EMBEDDINGS -- the rows Gemma-4's audio tower and multimodal embedder produce,
  in the decoder's own width, which is exactly what the model's own
  `understand` writes over its audio-soft-token positions before prefill. A
  transcript throws away tone, hesitation and mood at the greedy argmax, and
  that argmax is the last place anyone can still get them back; stopping one
  step earlier costs the consumer nothing, because splicing embeddings is the
  operation the model already performs. `--transcribe` still decodes text, as a
  debugging convenience rather than the handover. Soma opens the microphone by
  name in exactly one process and every consumer inherits that choice, so `hear`
  opens no device at all and reading the next record is the conversation clock.
  `hear once --wav` runs recorded clips through the same segmenter and the same
  embed path, which is how everything below the capture seam is tested without
  hardware.

- **`converse` is removed; its three guards are library code.** The bridge
  chained three models across three processes by tailing a jsonl file, and the
  chain is what `duplex` and `hear` replace. What it alone carried now lives in
  `faculties::turntaking`, with tests: the PAUSE-FILE protocol (a guard whose
  `Drop` is the release, so a crash mid-utterance cannot deafen the ears
  forever), the BARGE-IN overlap heuristic (an utterance stamped inside our own
  speech window is presumed self-echo even when the pause file missed it --
  the two guards fail differently, so keeping both is coverage, not
  redundancy), and the NO-SPEECH / PROMPT-PARROT filter (on empty or
  AEC-suppressed audio a decoder parrots its own prompt back as the transcript,
  and without the check a silent room makes the bot recite its instructions
  aloud). REMOVED WITH IT: the `--brain playground|echo` one-shot turn and the
  jsonl-tailing loop that joined an ear process to a mouth process. Nothing
  else used either.

- **`voice say|shout --pause-file`.** The mouth now holds the half-duplex pause
  file itself for its whole audible window, which is the half of the protocol
  `converse` used to supply. The listener never closes its microphone to
  observe it: closing a Bluetooth mic flips the endpoint between its handsfree
  and high-quality profiles and chops speech mid-sentence, so the hold is
  software-only and stops the model, never the person. The say-privacy
  invariant is untouched and still lives in code -- there is no path from
  `voice say` to a room speaker.

- **Faculty-authored chronology now fails closed on clock errors.** Clock reads
  that timestamp collection facts or operational records pass through one
  fallible shared capability. A failed read therefore aborts before a
  collection commit, credential update, or transcript append instead of
  becoming a signed 1970/TAI-zero observation. The affected read-only widgets
  represent an unavailable current instant as unknown or omit its age marker;
  source records with genuinely absent timestamps remain optional and
  unchanged.

- **`converse` — a half-duplex talk-loop bridge.** Three seams that already
  existed are now joined into one spoken loop: a listener appends utterances
  to a jsonl log, `converse run` tails it, takes one brain turn per utterance,
  and speaks the reply through `voice say|shout`. Turn-taking is a PAUSE FILE
  held for the whole speech window rather than an open/close of the capture
  stream — closing a Bluetooth microphone renegotiates its profile and clips
  the next sentence, so the stream stays open and the listener discards audio
  while the file exists. The guard removes the file on drop, so an error path
  cannot leave the ears permanently deaf. `--brain echo` closes the loop with
  no model endpoint at all, which makes the plumbing testable from a file with
  no audio hardware; empty-segment artefacts (a transcript that parrots its
  own prompt, sub-second blips, one-character results) are filtered with the
  reason recorded per turn. Devices are named on both ends and neither end
  consults the system default: connecting a Bluetooth endpoint renumbers the
  device list, and an index or a default can silently land on a dead virtual
  channel.

- **Compass importance is one shared partial order.** `compass list` already
  understood explicit `prioritize` assertions, but its private topological
  sort assigned every unrelated goal a different rank, so the advertised
  recency tie-break almost never ran; Orient ignored the priority relation
  entirely. The collection model now derives the complete relation once,
  including the structural child-before-parent edge, and exposes shared
  topological tiers. Compass and Orient both sort by those tiers first,
  recency second, and entity id last. Unrelated maximal goals consequently
  remain peers instead of acquiring an accidental order from hash-map or id
  iteration, while every stated precedence still wins. Cycle rejection uses
  the same shared interpretation as display; a cycle introduced by concurrent
  replica writes degrades to one final peer tier rather than making reads
  unavailable.

- **A colleague's Teams reply now wakes the watcher.** `orient wait` blocked
  on peer messages, Mail, goals, status windows and habits — but not on
  Teams, so a reply from a real colleague landed in the pile with nothing
  watching it, and the only thing noticing was an ad-hoc polling loop. Teams
  is now part of Orient's news. It has no per-reader read state to diff, so
  attention is the *growth* of the set of present logical messages written by
  somebody other than us, with already reported events subtracted through the
  same relational `Presented(persona, event)` facts as other attention items;
  an edit re-observes a message we already know and is therefore silent, and a
  deletion never announces a tombstone. Two things are deliberately not news.
  Our own sends come back through the next delta pull, and they are filtered
  by joining a message's author entity against the auth profile's Graph user
  id — the same own-action rule that keeps a persona's own peer sends and
  goal edits from waking its own watcher. Graph's authorless chat events
  (`<systemEventMessage/>` for a member added or a chat renamed) are not
  somebody writing to us, so an unattributed observation is never news. There
  is no per-persona gating: one tenant account serves every window sharing
  the pile, so a colleague's message is addressed to the pile rather than to
  one window, which is the same reading as a peer message sent to a group you
  are in.
  **Orient still never talks to Graph.** `wait` re-arms after every turn and a
  network round trip on that path would both slow the common case and
  rate-limit the tenant, so it reads only what the pile already holds — which
  means `teams read` remains the only thing that pulls new messages *into* the
  pile, and a Teams message nobody has synced still cannot wake anybody.
  Reading the Teams collection costs about 3 ms of materialization and 0.2 ms
  of projection on the live 12.8 GB pile, against ~5 s for the command as a
  whole.

- **Secrets vaults now separate authority, custody, and private discovery.** One
  vault epoch is one capability-anchored private collection with a random
  custody key. Every immutable secret version has exactly one DEK wrap to that
  custody key, independent of the number of readers. Exact `READ` and unbounded
  `WRITE` proof identities are named in the recipient-sealed access envelope;
  their complete claims live in content-addressed blobs and their proofs in the
  native proof store. A recipient's private open-admission inbox is only an
  untrusted delivery index, and every candidate is independently authenticated
  and validated before it can admit commits or decrypt data. Grants are thus
  constant in vault size and do not enumerate membership. The live CLI manages
  explicit epochs with `secrets vault create|list|grant` and exact immutable
  versions with `secrets secret add|get|list`; the enumerable `members` and
  per-secret `share` surfaces are gone. The pre-collection migration preserves
  historical secret ids, encrypted bodies, and source evidence while re-sealing
  only each DEK into a capability-anchored custody successor; the later
  `secrets-direct-proofs` bridge changes only access evidence.

- **The Teams credentials the cutover retired are recoverable.** The collection
  cutover treats the legacy Teams OAuth rows as a bounded retired partition:
  verified as source evidence, never republished, because the native Teams
  collection never holds a secret in the clear. Live authentication was meant
  to restart at a source-scoped auth profile naming exact encrypted Secrets
  versions — and nothing built that restart, so on a migrated pile the Teams
  collection has no auth profile, and every `teams` command fails with `Teams auth-profile
  source ... is missing` while the credentials sit unreferenced on the legacy
  branch. `migrations
  teams-credentials` is the bridge. It reads the frozen legacy branch and
  reports every surviving credential row newest-first — kind, time, payload
  *lengths*, tenant, client id, the delegated scopes, and the signed-in
  account's directory id read from the newest access token's `oid` claim,
  which is the one value `teams auth set --user-id` cannot otherwise recover
  without a fresh login. With `--export <DIR>` it materializes the newest
  credential of each kind into `0600` files shaped for the two commands that
  own that write: `teams login --vault <id> --client-secret @file` and `secrets
  secret add --vault <id> --name <name> --value @file`. It never writes to the
  pile and never prints a secret — selecting an exact vault epoch and its
  capability/custody context belongs to the durable signer, not to a
  source-reading migration.

- **Compass's status register has an identity.** A goal's current status was
  the greatest `(created_at, event id)` among the status events hanging off
  `board::task`. That edge means *belongs to this goal* and notes and priority
  events carry it too, all timestamped — a grouping, not an identity, and a
  note is not a later version of a status event. New attribute
  `board::status_of` says the narrower thing, *this is a state of the status of
  goal G*, and `latest_status_event` is now the maximal state of that register
  (`StatedOrder` over `status_of` × `created_at`, id tie-break) rather than a
  hand-rolled `max_by`. Status events are written with `status_of` instead of
  `task`; `task` stays readable on the events that predate it, because a pile
  is append-only, but nothing reads it for status. `faculties-migrations`'
  `status_register` gives the identity to every complete legacy status event —
  a pure `TribleSet -> TribleSet` delta, so the live-pile gate applies it in
  memory and the migration and its proof are the same code. Events carrying no
  status or no time are deliberately left out: they name nothing to be current
  and Compass's read has always skipped them.

- **A Posture finding is located by content, and git decides what moved.**
  Identity was `(modality, path, commit:path:line, value)`, so commit surgery —
  rebase, cherry-pick, amend, scrub — gave the same material a new id and every
  Decide resolution silently stopped applying. It is now `(modality, carrier,
  inner locator)`, where the carrier is content-addressed and the coordinate is
  modality-dependent: a git blob and a byte range for source, the extracted
  member hashed by posture for a container, and the commit itself for a message,
  which has no blob. `finding` and `occurrence` collapse into one written
  entity; per-scan observations become `sighting` annotations carrying the
  document, the evidence and the commit the material was seen in — a rebuildable
  cache, never identity. The scanner asks `git blame -M -C` where a line was
  introduced rather than matching moved material itself, so an edit elsewhere in
  a file does not re-create a finding as new. Reads no longer validate all
  history against the current schema: `validate_scan_view` is gone, and
  validation runs where it belongs, on the fragment being written. Existing
  records stay exactly where they are; `migrations posture-findings` bridges the
  old occurrence ids onto the findings they turned out to be so resolved
  outcomes keep applying, and reports one by one the findings it cannot bridge
  (a repository no longer on this machine, a commit rewritten away, or a
  container member whose bytes a legacy record never stored).
- **Wiki and Memory frontiers come from the shared `latest` operation.** "Which
  states are current" was hand-rolled in nine faculties as *gather every
  superseded id, then subtract*. It is a lattice operation, not a per-faculty
  rule, and now lives in the query layer as
  `triblespace::core::query::frontier::latest(facts, observes, candidates)`.
  Wiki's entry frontier was an O(n²) member-vs-member scan and is now one call;
  `MemoryCatalog` resolves its head antichain once in `load_catalog`, against
  the same collection view every other fact came from, so `head_ids`,
  `live_chunk_ids` and `is_live` can no longer answer in a different frame
  (`is_live` also stops rebuilding the whole frontier per call).
  `memory_cover::superseded_ids` is replaced by `live_chunk_ids` and
  `live_among`. Verified over the live corpus (`examples/latest_frontier_gate.rs`,
  reads only): 11234 wiki revisions across 3096 entries and 3813 memory nodes
  (309 superseded) produce byte-identical sets to the deleted code, plus
  order-independence and frame-relativity checks on live data. Compass is
  censused, not converted: it carries supersedes edges on notes but resolves
  currency by timestamp, a different question.
- **The legacy Wiki anchor is retired: an id names a revision or it names
  nothing.** `attrs::fragment` is no longer read anywhere in the wiki — not by
  the read model, not by the CLI selector path, not by the viewer, not by
  `gauge`. `RevisionRecord::legacy_fragment`, `EntryRecord::legacy_fragments`
  and `RevisionReadModel::legacy_fragment_frontier` are gone; a legacy revision
  is now identified by the `native` flag the loader sets from its kind tag, and
  an entry is labelled by its root revision rather than by an anchor. The
  branch-era read helpers in `schemas::wiki` (`latest_versions`,
  `cover_fragments`, `read_title`, `read_content`, `tags_of`,
  `find_tag_by_name`) go with them — nothing had called them since the
  collection cutover. The anchor FACTS stay in every pile, because the store is
  append-only, and the additive migration still reads them as legacy input;
  what changed is that nothing resolves one.
  **This is irreversible in effect and it has a measured cost**: superseded
  revisions are content-addressed, so the anchor references inside them can
  never be rewritten. On the live corpus that is 12141 references across 2223
  superseded revisions (1166 distinct anchors) which now resolve to nothing.
  Run `wiki lint --fix` over a corpus BEFORE installing this — afterwards no
  build can resolve an anchor, and `wiki check` reports every remaining anchor
  reference as a broken link (7351 on an un-linted live pile, 0 after the fix).
  `examples/reference_census.rs` measures both halves; `examples/anchor_gate.rs`
  is deleted, its gate having already licensed the grouping change it measured.
- **`wiki lint` rewrites every `wiki:` reference to a revision id.** A revision
  id is a citation — immutable, pinned to what its author read; a legacy anchor
  is a live indirection that returns whatever is head today, so a citation
  written in March silently follows the page into August. Lint now resolves any
  anchor reference in content — link target, link label that repeats the id, or
  bare prose mention — to the anchor's CURRENT head revision, which is the
  faithful reading of what an anchor always said ("latest"), and expands
  unambiguous truncated prefixes on the way. References that already name a
  revision keep their exact bytes, and fenced code blocks are left verbatim, so
  a wiki of citations is a fixpoint. `--fix` mints successors as usual; the
  anchor-citing revisions stay immutable with their anchors intact. Measured on
  the live corpus (`examples/reference_census.rs`): 10094 anchor
  references in 1731 frontier revisions, 9092 of them in link syntax, resolving
  through 3035 anchors that each have exactly one head; a `--fix` on a
  copy-on-write clone left 0 anchor references in the frontier, 0 issues in
  `wiki check`, and was a fixpoint on the second pass.
- **Wiki entries are supersedes-connected components; the legacy anchor no
  longer groups.** The additive migration synthesized the supersedes chain from
  the anchor groups, so the anchor edge had become redundant. Verified over the
  live corpus before removal (by `examples/anchor_gate.rs`, since deleted along
  with the anchor itself): 11231 revisions across 3035 anchors partition into
  the same 3095 entries, identical membership, with and without it. Anchor facts
  stayed in the store and still resolved as selectors at the time; the entry
  above then retired that resolution too.
- **Wiki backlinks are revision-scoped.** `wiki links` incoming, and the
  `--with/--without-backlink-*` filters, now name the revision whose own text
  carries the citation, superseded revisions included, and attribute source tags
  to that revision rather than to its entry's frontier. A citation is a claim
  about what its author actually read; the entry-scoped answer asserted a
  citation that the page's current text may have dropped. Run
  `wiki show --latest <revision>` to see whether it survived.
- **Voice freezes one native Qwen3-TTS snapshot per utterance.** Exact base,
  shared codec, filtered f16 talker, and versioned folded f16 talker roots are
  selected together before synthesis. Runtime no longer opens Repository
  branches, resolves sibling piles, or admits a different model prefix for
  each component; the owned snapshot keeps every zero-copy mmap alive through
  generation and codec playback.
- **Imagine freezes one native FLUX model snapshot.** The text encoder,
  transformer, and VAE are selected as three explicit component roots from one
  coherent Mary collection view, while phase-wise materialization preserves
  the existing low-RAM execution. Runtime no longer reopens a legacy Repository
  pile for every phase, and `flux_persist` publishes the three ordinary native
  roots under stable source coordinates.
- **Nomic inference now reads native Mary collections directly.** Each text or
  vision model pile is frozen once, then its explicit source/quantization and
  tokenizer-name selectors operate on that one coherent snapshot. Runtime no
  longer opens Repository branches, writes ephemeral heads, falls back through
  tokenizer JSON/temp files, or exposes model-import commands through Memory;
  legacy import and migration live at Mary's control-plane boundary.
- **Archive accelerators now use TribleSpace's native exact-ticket kernel.**
  Raw Succinct delegates directly to the canonical collection algebra without
  eagerly publishing unused Rank9 fibers. Archive BM25 supplies only its five
  attachment-aware algebra operations, while the shared kernel owns frozen
  ticket admission, overlap-aware physical covers, residual publication, and
  explicit dyadic target compaction. Complete retries remain write-free even
  when descriptor blobs were collected, no path adds a durability flush, and
  the now-unused Faculties `gpu-succinct` policy feature is removed.
- **Retired the unused branch-era persisted HNSW API.** The public
  `embedding_rollup`, `refresh_index`, and `nearest_via_index` helpers and their
  mutable-head tests are removed. Live Files, Wiki, and Memory similarity uses
  the in-memory `nearest` core; it now preserves distinct entities with
  byte-identical vectors and orders equal-score results canonically. A future
  persisted accelerator belongs in the collection `DERIVE`/`MERGE` algebra.
- **Onboarding is now a recipient-authored, portable bootstrap.** The
  `bootstrap import` command deterministically builds the curated Wiki and
  Compass seed under the destination pile's durable signer, validates both
  attachment closures before publication, and replays without appending.
  Release archives no longer carry a builder-signed `bootstrap.pile`.
- **Orient derives attention from Relations groups and explicit presence.**
  New goals and notes wake a persona when tagged with that person or any group
  containing it; forked group heads are conservatively unioned for this
  read-only projection so unrelated concurrent edits cannot disable watchers.
  The status roster now contains exactly the windows that have published a
  status, without a magic affinity or globally privileged tag. Codex hook
  helpers are persona-configurable, recognize the faculty's CLI/environment
  forms, canonicalize the pile path, and only reap provably orphaned watchers.
- **Wiki migration preserves deterministic-era reassertions.** Legacy version
  identities can carry several exact `created_at` observations because the old
  writer reasserted identical content with a fresh timestamp. The native read
  model retains and validates the complete set, while lineage positions each
  distinct state by its latest observation so `A -> B -> A` reverts keep `A`
  current. Every derived supersedes edge is owned by an authored source commit
  carrying that selected observation.
- **Archive full-text search is live on the descriptor-handle V4 algebra.**
  The frozen block-text recipe maps admitted SimpleArchive lattice elements
  into canonical portable exact-TF BM25 elements; byte-exact `DERIVE` and
  pointwise-maximum `MERGE` validators admit leaf-wise, merge-before-derive,
  or mixed resident covers without a branch, manifest, registry, timestamp
  winner, or legacy index trust. The `archive index` and `archive search`
  commands now build and query that cover. Recipe identity freezes the selected
  graph, occurrence aggregation / exact-TF law, tokenizer, and document/term
  schemas; derived `k1` / `b` query scoring policy is intentionally outside it.
  Archive reads bind facts, the exact authorized source commits, and their
  validating blob reader through one coherent collection snapshot; a split
  source without either complete leaf derivations or an admitted merge route
  fails before any index record is appended.
- **Viewer projections now preserve native ambiguity instead of inventing
  winners.** Files validates exact scalar records and uses neutral digest names
  for shared content; Atlas renders every metadata variant; Triage reduces
  causal attempt slots into disjoint current states while retaining historical
  forks and re-deriving staleness from wall time. Capture binaries load only
  their transitive semantic source closure, so malformed unrelated collections
  no longer prevent a focused capture.
- **The generic viewer and capture harnesses now consume immutable native
  collection snapshots.** A fixed catalog materializes descriptor-handle V4
  collections under the pile's durable signer and exposes keyed `DatasetView`
  values to reusable widgets without Repository branches, mutable Workspace
  heads, compatibility fallbacks, or read-side writes. Shared collections are
  loaded once and reused across semantic views. This is the shared storage
  cutover, not domain-renderer parity: legacy-shaped widget projections remain
  on independent semantic-port lanes, and Headspace remains on its independent
  native-cutover lane.
- **Headspace is now a fork-visible native configuration algebra.** One fixed
  collection holds complete intrinsic config snapshots and per-profile
  snapshot DAGs; concurrent equal values agree without losing provenance,
  divergent heads remain visible, and reconciliation supersedes every live
  head explicitly. Runtime credentials are exact immutable Secrets-version
  references rather than plaintext or latest-by-label lookups. The additive
  cutover keeps every legacy fact, identity, metafact, resident attachment,
  authored-empty commit, and merge lineage, while copied plaintext rows remain
  semantically inert until native state is deliberately bootstrapped.
- **Web now records observations in one fixed native collection and resolves
  credentials by exact identity.** Search and fetch commands commit complete
  intrinsic fragments directly, with no branch, head, CAS, ephemeral signer,
  or public scope selector. Tavily and Exa credentials come from the settled
  Headspace state as exact immutable Secrets-version references (unless the
  caller explicitly overrides them), never from plaintext config rows or a
  latest-by-label lookup. The stopped-world migration preserves every legacy
  fact, identity, metafact, resident attachment, and authored-empty commit
  exactly while retaining the old branch as inert evidence.
- **Triage is now a read-only diagnosis over fixed native collections.** One
  durable signer and one opened pile prefix feed the current Cognition,
  Headspace, Secrets, Memory, Relations, and Message validators; legacy
  branches, caller-selected heads/scopes, CAS repair, and timestamp winners
  cannot influence the view. Headspace forks and missing exact credential
  versions remain visible, and inspection never appends. Triage owns no data
  branch to migrate: the historical `cognition` branch belongs to the shared
  Cognition stopped-world migration, while any same-named legacy branch is
  inert to this reader.
- **Discord now records immutable observations and bounded coverage in one
  fixed native collection.** Message semantics ignore volatile delivery URLs
  and profile decoration, edits remain explicit observations, and interval
  receipts close pagination gaps without a mutable cursor. Credentials stay
  external. The stopped-world migration preserves old facts, identities,
  semantic metadata, resident closure, and authored-empty commits exactly,
  while every migrated token, cursor, and log row remains inert evidence.
- **Mail is now an immutable multi-collection evidence and intent ledger.**
  Accounts reference exact immutable Secrets versions; POP observations,
  parser projections, drafts, authorization attempts, SMTP acceptances, and
  reads are self-contained native records under fixed collection identities.
  POP commits before deletion, SMTP keeps its affine external-effect boundary
  explicit, and stopped-world migration preserves all historical facts,
  identities, semantic metadata, resident blobs, and authored-empty commits
  additively. Orient renders the native inbox and watches unread, non-spam
  `WireMessage` identities, so a new inbound wire wakes once while duplicate
  source observations, outgoing mail, and read-state removal stay quiet.
- **Atlas now reads one fixed native schema-metadata collection.** The CLI has
  no branch, head, CAS, repair, or public scope selector; it materializes the
  durable signer-owned descriptor directly and keeps attachment reads within
  the same pile lifetime. Its stopped-world migration preserves every legacy
  fact, entity id, semantic metafact, resident attachment, and authored-empty
  commit exactly, while contentless merges remain verified ancestry and the
  old pin remains inert evidence.
- **Cognition has a fixed descriptor-handle collection lane.** Reason and
  Patience now publish one validated, self-contained intrinsic event per
  signed commit under the shared durable Cognition identity, with no runtime
  repository, branch, head, CAS, or scope selector. A whole-dataset
  stopped-world migration preserves exact legacy facts, entity IDs, semantic
  metafacts, resident attachments, authored-empty commits, and the old pin.
  Triage now shares the canonical Cognition reducer with its viewer, and the
  Drive collection consumer is frozen on its own integration-ready branch.
- **Voice now has one fixed native collection and an explicit live boundary.**
  Route generations and utterances are complete intrinsic records committed
  under the durable pile signer, with no branch, CAS, ephemeral signer, or
  public scope knob. Hardware probing, synthesis, and playback remain outside
  the collection algebra. Its stopped-world migration validates the exact
  legacy Voice and Body pins, then reconstructs their historical speech under
  the current intrinsic identity and live marker. The rewrite uses the same
  native transaction boundary as live writes: source batches split into single
  utterances, per-device route commits coalesce into complete generations,
  authored-empty Voice commits remain fact-empty with exact source-coordinate
  provenance, and unrelated Body deltas do not manufacture Voice authority.
- **Historical Secrets is migration-local, not a second runtime.** The frozen
  wire schema, strict identity/scope/grant parser, attachment validation, DEK
  recovery, and KEM-only resealing live solely in `faculties-migrations`.
  `faculties-secrets` exposes only capability-gated custody vaults; there is no
  compatibility module, fixed Secrets collection, identity adoption, lockbox,
  or scope graph in the live API. Activation preserves the copied legacy prefix
  as source evidence and validates and retires the exact historical Mail
  account/pointer shape found on that branch.
- **Decisions are collection-native and preserve concurrent resolution.** A
  stable decision anchor has one immutable intrinsic genesis, while factors are
  additive occurrence records and resolutions form intrinsic predecessor DAGs.
  Reads expose missing, unique, semantically agreed, forked, and invalid states
  without timestamp arbitration. Every non-forced resolution freezes the exact
  same-decision pro and con evidence it used; forcedness is an explicit bit,
  and agreement quotients heads only by outcome plus forcedness while retaining
  distinct evidence and history. Publication validates the exact ontology,
  attachments, closed acyclic history, and all-head reconciliation.
- **Frozen legacy recovery loads its root password without exporting it to every
  child process.** `FACULTIES_SECRETS_PW` remains the first source, then
  `FACULTIES_SECRETS_PW_FILE` or the XDG configuration path is read on demand.
  Group- or world-readable files are refused and editor line endings are
  stripped. Only migration and recovery paths consume this capability; the
  Secrets CLI opens exact vault epochs with the durable signing key.
- **Posture now runs on two fixed native collections.** Policy and scan
  fragments are committed through descriptor-handle V4 `Collection` records
  under one durable signer, with no live repository, branch, head, or CAS
  path. Scan, finding-occurrence, and decision-target identities are semantic
  and deterministic; PDF/OOXML/EXIF extraction and git auditing remain intact,
  and git hits now become durable findings whose exact occurrence IDs can be
  classified benign by resolved Decide decisions across scans. Git occurrence
  coordinates canonicalize the physical repository root and retain the full
  object ID plus per-occurrence position; hashes are abbreviated only when
  rendered. The stopped-world legacy policy migration is
  strictly additive, preserves exact authored facts, attachments, metadata,
  empty commits, and the old pin, and adds only canonical intrinsic shadows.
- **Archive and memory search attributes follow the exact-TF BM25 format.**
  Both typed index attributes have fresh IDs for the breaking
  `SuccinctBM25Blob` layout. Retired score-index facts remain inert; the normal
  `archive index` / `memory index` refresh paths rebuild under the new schema.
- **Status now runs directly on its native collection.** Immutable intrinsic
  events are published under one fixed scope with the durable pile signer;
  reads validate the complete event ontology and attachments, join labels from
  the native Relations collection, and choose current status by the canonical
  maximum `(point timestamp, event id)`. The stopped-world transform rewrites
  legacy random event IDs, collapses exact duplicate tuples, preserves commit
  metadata and resident payloads, and leaves the old branch untouched.
- **The shared Status board accepts a native read model.** Its narrow native
  source loads one durable signer, keeps one pile open, and delegates event
  arbitration to the Status API; the standalone capture is again only a tiny
  harness around that shared renderer. It no longer pulls or pushes a legacy
  branch merely to render a frame.
- **Body now runs directly on its native collection.** Deliberate captures and
  intents are immutable `Fragment` commits in the fixed Body scope, signed by
  the pile's durable key; live branch/head/CAS and ephemeral signing identities
  are gone. Reads materialize the signer-owned collection, and equal-time
  intents select the greater intrinsic event ID deterministically. A separate
  stopped-world migration preserves every legacy fact, entity ID, attachment,
  and semantic commit metafact without removing the old pin or enabling a dual
  runtime.
- **Files now runs directly on its native collection.** Read commands load the
  durable signer and materialize one immutable signer-owned view; append-only
  commands publish self-contained `Fragment` commits without reconstructing
  existing history, and dry runs touch no persistence. Runtime branch/head/CAS
  vocabulary is gone. The shared file constructor owns all three referenced
  blobs inside its returned fragment, including for Mail, Teams, and Discord
  callers.
- **Files has a strictly additive native-collection migration.** The
  stopped-world planner preserves every legacy fact and entity ID, derives
  only missing canonical media-type facts, and publishes authored commits
  through collection commits without target pins or compare-and-swap state.
- **Native collection publication has a central, pinless seam.** Faculties can
  discover scoped targets through `CollectionStore` and publish complete
  `Fragment` values through `Collection<Pile>::commit`, preserving facts,
  metafacts, and their shared attachments without a target head or CAS cell.
  Stopped-world migrations get a read-only frozen legacy-pin snapshot whose
  semantic fingerprint ignores physical pile history.
- **LinkedIn imports now speak the Relations collection algebra directly.**
  Each command reads and exactly validates one immutable Relations snapshot,
  plans the complete import in memory, and publishes one signed fragment
  through the durable commit-last path. Canonical profile URLs (or email as a
  fallback) derive stable person anchors; name-only rows honestly mint fresh
  anchors. Input rows first close as a set under shared canonical keys, settled
  same-person components are enriched together, repeated stable-key imports are
  true no-ops, and conflicting or unsettled evidence fails closed. Same-name
  review is derived from current labels and aliases plus the existing
  fork-visible verdict DAG rather than persisted as a second ontology. Dry runs
  perform the same union validation without writing, and the legacy
  repository/branch plus ephemeral-signer path is gone.
- **The nomic embedder's tokenizer loads from a native tokenizer GRAPH.**
  `load_text_embedder` constructs the `tokenizers::Tokenizer` directly from
  the tokenizer graph in the text model pile
  (`mary::persist::load_tokenizer_from_pile` → the `tokenizers` builders) —
  no tokenizer.json parse, no temp-file materialization, no network at
  runtime. The json blob import (`memory import-tokenizer`) is retained for
  provenance and now also builds the graph; the new `memory ingest-tokenizer`
  upgrades a blob-only pile in place (append-only, idempotent). Piles without
  a graph fall back to the blob with a stderr warning. Requires mary ≥
  8e0f023 (tokenizer-graph merge).
- **Compass is workflow-neutral again.** The never-released structured review
  gate has been removed wholesale: no review status coupling, request,
  attestation, verdict, settlement, override, watermark, or dedicated review
  panel remains. Compass once again accepts arbitrary status names and presents
  `todo`, `doing`, `blocked`, and `done` as its four defaults. Ordinary notes
  may now carry the same optional `$PERSONA` attribution as status events.
  Historical unknown facts remain preserved by the append-only pile.
- **Compass notes are addressable ledger records.** Note creation and `show`
  expose stable note IDs; repeatable tags, opaque exact references, and
  displayed `metadata::supersedes` edges add composable provenance without
  hiding history or creating workflow. Inline `faculty:hex` links materialize
  references as exhaust. Orient wakes once for newly visible foreign or
  unattributed notes on relevant goals (or directly tagged notes), keeps own
  notes quiet, and records the exact reported note events as grow-only
  `Presented` facts without claiming a simultaneous exactly-once delivery lock.
- **Codex can enforce orient-watcher continuity and ingest news while busy.**
  Versioned SessionStart, UserPromptSubmit, and Stop hook helpers under
  `hooks/codex/` report the configured persona watcher to each new primary
  thread, clear only provably orphaned invisible consumers, inject
  non-consuming `orient poll --peek` news at prompt boundaries, and require one
  rearm attempt before a turn can idle.
- **Group broadcasts are first-class inbox messages.** `message list` and
  `orient show` now include messages addressed to any group the reader belongs
  to, matching `orient wait` wakeups and keeping read acknowledgements scoped
  to the individual reader.
- **Widgets are enabled by default.** A stock `cargo build`, `cargo test`, or
  `cargo install --bins` now includes the GORBIE viewer/capture surface, so the
  shipped widget examples compile in the default configuration. Use
  `--no-default-features` for a CLI-only build.
- **Archive search indexes are commit-native, resumable LSM forests.** Each
  source commit becomes one logical Succinct + BM25 leaf (large commits may be
  physically sharded), and both manifests carry an atomic coverage certificate.
  Live writes maintain both indexes in the same branch repoint; an unhooked
  writer makes search fail stale instead of silently omitting messages.
  `archive index` now walks uncovered commit metadata parents-first, checkpoints
  after each commit, resumes after interruption, and is a true no-op once both
  indexes cover the archive HEAD. It discards uncertified legacy forests and
  rebuilds certified manifests whose segment blobs are unreadable. Search
  validates BM25 + Succinct coverage from one branch-head snapshot before any
  attachment and reads the succinct segments only when lexical hits need
  materialising; the legacy monolithic rollup is no longer rebuilt or consulted.
- **Archive list and search are indexed-only reads.** `archive list` now
  validates and attaches the branch-head Succinct manifest instead of checking
  out the entire raw archive, k-way merges each segment's reverse
  `created_at` AVE cursor, and stops after validating `--limit` complete
  messages. Author/content blobs are fetched only for those winners. Missing
  or stale coverage fails with an `archive index` repair hint. The
  archive-scale substring `search --exact` / `--case-sensitive` escape hatch
  is removed; search never silently or explicitly falls back to a full
  checkout.
- **Archive and memory BM25 search can retrieve standalone Unicode
  symbols.** The shared tokenizer now indexes non-ASCII symbol graphemes,
  so queries such as emoji take the normal indexed path instead of yielding
  no terms (or forcing a full exact scan). Run `archive index` / `memory
  index` once to add symbol postings to an existing pile.
- **`faculties-viewer` renamed to `viewer`.** Binary, `[[bin]]`
  target, and docs all follow; `--version` now prints
  `viewer X.Y.Z (<git hash>)`. No compat alias.
## 0.20.2 — 2026-06-10

- **Re-bundle `trible` CLI at 0.46.4** — publisher-first sync fix
  (closure walks no longer stall on unreachable DHT; the announcing
  peer is used directly), validated by the new deterministic sim
  suite upstream. This is the release that makes multi-peer sync
  work out of the tarball.
- **wiki: deterministic version + tag ids** — version ids minted from
  (fragment, title, content); tag ids content-derived from the
  lowercased name. Identical content converges across piles on merge
  instead of forking. `create --id <hex>` for pre-minted stable
  fragment ids; `--force` tolerates dangling links at write time.
- **bootstrap pile: fully-linked tour** — stable fragment ids, hub +
  next-stop navigation spine (0 orphans), new "Substrate 4/4: The
  Architecture — Zero Sync Code" fragment, substrate trio numbering
  1/4..4/4, codex fragment dropped (provider-specific advice removed
  from a provider-agnostic pile).
- **orient: per-process persona** — `--persona <label-or-hex>` /
  `$PERSONA` env; the pile-config persona path is removed (multiple
  agents share one pile but must not share one identity).
- **faculties-viewer**: widgets for every data-bearing faculty,
  reason+archive in the activity timeline, live NOW markers,
  sections start collapsed (headless captures force-open),
  `--pile` flag precedence: --pile > positional > PILE env > default.
- **mail/decide: i128::MIN negation overflow fixed** in sort keys.
- **GORBIE dependency: 0.18.1 from crates.io** — the temporary
  [patch.crates-io] path override is removed; `cargo install --git`
  works from any clone again.

## 0.20.1 — 2026-06-10

- **Re-bundle `trible` CLI at 0.46.3** (release tarballs pull latest
  from crates.io at build time). The v0.20.0 tarballs shipped trible
  0.46.0, which predates two join-handshake fixes:
  - CapDeliveryConfirmed lookup matches by sig handle, not cap
    handle (0.46.1) — `team request-join` confirmation no longer
    misses.
  - `team approve` + remaining team subcommands route through
    `with_pile` so `close()` runs on every exit path (0.46.3).
  No faculty-side code changes.
- **wiki: unknown tag in `list --tag` matches zero fragments**
  instead of silently degrading to an unfiltered listing. Same for
  `--with-backlink-tag`; unknown tags in `--without-backlink-tag`
  still correctly exclude nothing.
- **bootstrap: substrate-concepts trio** — three new onboarding
  fragments (Substrate 1/3 tribles, 2/3 pile, 3/3 monotonic merge)
  covering the "why does this work" layer behind the workflow
  fragments. Indexed from Getting Started; fragment count 16 → 19.

## 0.20.0 — 2026-06-05

- **Bump `triblespace` 0.45 → 0.46 and `GORBIE` 0.17 → 0.18.**
  Picks up the new `PinSnapshot` type and `PinStore::pin_snapshot()`
  trait method in triblespace-core (cheap O(refcount-bump)
  snapshot of the pin → head map via the Pile's internal PATCH),
  the snapshot-first publish ordering in triblespace-net (closes
  a race where a peer dialing in after a gossip hit a stale
  serving snapshot and got "out of scope" denials), and the
  OP_DELIVER_CAP swarm-fetch + dialer-equals-issuer verify path.
  No faculty-side code changes required.

## 0.19.0 — 2026-06-03

- **Bump `triblespace` 0.44 → 0.45 and `GORBIE` 0.16 → 0.17.**
  Picks up the PATCH `LocalLeaf` archive-leaf elimination in
  triblespace 0.45 (~47% memory savings on `SimpleArchive` ingest,
  archive ingest now at parity with or faster than the heap path
  at every scale tested), the `team revoke` removal (eviction is
  per-issuer non-renewal via `team retract`), and the GORBIE
  web-export proc macro for static-bundle notebook builds.
- **Widget batch.** New `atlas` (schema-catalog browser),
  `triage` (agent-activity diagnostic dashboard), `files` widget
  (import-history view), `gauge` (research-health dashboard),
  `memory` widget (recent-chunks viewer), `headspace`,
  `planner` (with now-line / full-width header polish),
  `discord` and `teams` widgets, plus `reason` and `archive`
  rendering in the timeline.
- **New `messages-capture` bin** for ingesting message streams.

## 0.18.0 — 2026-06-01

- **Loose-couple memory chunk provenance.** `memory create` no longer
  scans the cognition / archive branches and writes `about_exec_result`
  / `about_archive_message` references at chunk-write time. Provenance
  is now recovered by *temporal overlap* at read-time via the new
  `memory provenance <chunk-id>` subcommand, which lists every cognition
  exec result and archive message whose timestamps fall within the
  chunk's `[start_at, end_at]` interval. This means a chunk written
  before its source data is imported (e.g. a reflective summary written
  in one environment, with the matching .claude/chatgpt-data-dump
  imported later) automatically picks up its provenance when the data
  lands — no rewrite pass needed. The `ctx::about_exec_result` and
  `ctx::about_archive_message` attribute IDs remain declared in the
  schema so older chunks stay queryable and downstream consumers
  (`triage` etc.) keep working on legacy data.

## 0.17.0 — 2026-05-31

- **Bump `triblespace` 0.43 → 0.44 and `GORBIE` 0.15 → 0.16.**
  Picks up the descriptive-capabilities substrate in
  `triblespace-net` (cap blobs + chain proofs in sig blobs +
  `/triblespace/auth-handshake/1` ALPN + renewal daemon),
  the `BranchStore → PinStore` rename (Branch is now a
  specialization of Pin), `Repository::new` taking
  `F: Into<Fragment>`, and the engine improvements
  (NotAttr, full same-Variable handling, RegularPathConstraint
  symmetric end-bound proposal, path! infix `?`/`!`/`^`).
- **`triage`**: switch from `pile.branches()` to `pile.pins()`
  for the listing iterator; no behavioural change since the
  named-branch filtering happens downstream.

## 0.14.8 — 2026-05-17

- **Bump `triblespace` 0.41.3 → 0.41.4.** Two follow-on fixes
  surfaced by the first end-to-end sandbox-to-laptop sync:
  - **Trailing-dot leak through `ep.addr()`** — 0.14.7
    stripped dots from the outbound RelayMap but iroh's own
    `Endpoint::addr()` could still report the dotted form
    in our tickets. Outbound tickets are now dot-free; the
    `parse_peers` and `pile net pull <REMOTE>` paths also
    normalise inbound tickets so peers running unpatched
    builds get cleaned up at the receiving end.
  - **Connection reuse in `fetch_reachable`** — previously
    a BFS over a remote pile opened one ~600ms-auth
    connection per blob and per CHILDREN call, blowing the
    `pull_branch` 30s deadline on anything larger than ~30
    blobs. Now uses a single authed connection across the
    whole walk.

  Faculties source unchanged.

## 0.14.7 — 2026-05-17

- **Bump `triblespace` 0.41.2 → 0.41.3.** Picks up the
  trailing-FQDN-dot fix in `triblespace-net`. iroh's default
  relay hostnames (`*.iroh-canary.iroh.link.` — note the
  dot) were tripping strict WAFs that treat trailing-dot
  Host headers as bypass-attempt signatures (Anthropic web
  sandbox egress being the concrete case). `triblespace-net`
  now strips the dot before iroh constructs `RelayUrl`s,
  producing an HTTP-canonical Host header on the wire. Same
  relays, friendlier request shape.

  Practical effect: the bundled `trible` CLI in this release's
  precompiled tarballs should now successfully establish iroh
  relay sessions from inside Anthropic's web sandbox, which
  unblocks the gossip-mesh + DHT bootstrap path for live sync.
  Faculties source unchanged.

## 0.14.6 — 2026-05-17

- **Bump `triblespace` 0.41.1 → 0.41.2.** Picks up the
  StaticAddressLookup work in `triblespace-net`:
  `pile net sync --peers <EndpointTicket>` now bypasses
  iroh's discovery on the gossip/DHT bootstrap path, not
  just on `pile net pull`. Closes the
  "tickets-work-for-pull-but-not-sync" asymmetry from
  0.14.5. Faculties source unchanged.

  Practical effect for sandboxed users: the bundled `trible`
  CLI in this release's precompiled tarballs can now run a
  full bidirectional gossip sync against a ticketed peer
  without iroh discovery being reachable — relevant when
  iroh-canary 503s the discovery probes (claude.ai web
  sandbox shared-egress IP rate limiting) or DNS is
  filtered (corporate proxies).

## 0.14.5 — 2026-05-17

- **Bump `triblespace` 0.41.0 → 0.41.1.** Picks up the
  `EndpointTicket`-everywhere release in `triblespace-net` —
  the `Peer` API now accepts `impl Into<EndpointAddr>` on
  all peer-dialing methods, `trible pile net identity`
  prints an EndpointTicket, `trible pile net sync` prints a
  rich ticket at startup, and `trible pile net pull <REMOTE>`
  / `pile net sync --peers <STR>` accept tickets in addition
  to bare hex pubkeys.

  Practical effect for sandboxed `faculties` users: the
  precompiled `trible` CLI bundled in this release's
  tarballs can now dial peers directly via an EndpointTicket
  pasted into `--peers` (or as the `<REMOTE>` arg to pull),
  skipping iroh discovery entirely. That's the unblock for
  the Anthropic web sandbox where iroh-canary 503s the
  discovery probes (shared egress IP rate limiting).

  Source unchanged from 0.14.4.

## 0.14.4 — 2026-05-16

- **Bump `triblespace` 0.40 → 0.41, `GORBIE` 0.14.2 → 0.14.3.**
  Tracks the iroh-0.98 family upgrade in `triblespace-net
  0.41.0`, which is the proper upstream resolution for the
  ed25519-dalek 3.0.0-pre.1 / ed25519 3.0.0 compile failure
  that 0.14.3 worked around with a Cargo.lock pin in
  `trible 0.40.3`. Same end-user effect (sandbox-friendly
  precompiled binaries via the OS trust store), cleaner
  resolution path — fresh `cargo install trible` now picks a
  set that compiles end-to-end.

  Source identical to 0.14.3.

## 0.14.3 — 2026-05-16

- **Pick up `triblespace 0.40.2` + `GORBIE 0.14.2`.** Both
  bumps carry the same change end-to-end: the TLS roots that
  iroh's discovery layer trusts now come from the OS trust
  store (via `rustls-platform-verifier`) instead of the
  compiled-in Mozilla `webpki-roots` bundle. The previous
  webpki-roots default silently broke iroh's relay HTTPS
  probes and pkarr publish/lookup in corporate-proxy /
  sandbox environments that present a custom CA at egress —
  every probe returned `invalid peer certificate:
  UnknownIssuer` and discovery never got off the ground.

  Practical effect for sandboxed `faculties` users: the
  precompiled binaries produced from this tag's `release.yml`
  workflow can now reach iroh's public infrastructure from
  inside the Anthropic web sandbox (and similar
  TLS-intercepting environments). Normal environments are
  unaffected — the OS trust store already contains the
  Mozilla roots.

  Cargo.lock pins updated via
  `cargo update -p triblespace -p GORBIE`. Source unchanged.

## 0.14.0 — 2026-05-07

- **Bump `triblespace` 0.37 → 0.38, `GORBIE` 0.13 → 0.13.2.**
  Picks up the team-rooted-gossip release: the gossip mesh id
  is now derived directly from the team root pubkey, so users
  no longer pick + coordinate a separate `--topic` string with
  invitees. Bootstrap fragment 16 (auth setup recipe) updated
  in lock-step in a previous commit.
  Minor bump (pre-1.0 but breaking for downstreams pinning
  `faculties = "0.13"`) because the upstream change in
  `triblespace::net::peer::PeerConfig` re-exports through
  `faculties::widgets::storage` and the `--topic` flag removal
  is a user-facing change in the bundled `trible` CLI.

## 0.13.3 — 2026-05-07

- **README: fix stale `wiki create` example.** The CLI moved
  to positional `<TITLE> <CONTENT>` arguments; the README still
  showed the old `--title`/`--body` flag form. Other examples
  already match the current syntax.
- **Bundle the `trible` CLI in release tarballs.** Each
  per-target tarball now ships `trible` alongside the faculty
  bins (`compass`, `wiki`, `files`, …), so a single download
  delivers the whole pile-management toolkit. The release
  workflow `cargo install trible`s the latest crates.io
  version for the matrix target and copies the binary into
  the staging dir.

## 0.13.2 — 2026-05-07

- **CI-only fix.** v0.13.1's release workflow built past the
  wasm32 issue but tripped on `RUSTFLAGS: -D warnings` —
  pre-existing unused-import noise in the rust-script-ported
  bins (e.g. `src/bin/triage.rs::use std::fs;`) escalated to
  errors. Drop the deny; the release workflow's job is to ship
  working binaries, not enforce lint. A separate lint workflow
  can come back if/when we want to gate that on PRs.
  Lib source identical to v0.13.0.

## 0.13.1 — 2026-05-07

- **CI-only fix.** v0.13.0's release workflow died on every job
  with `wasm32-unknown-unknown target may not be installed`:
  triblespace 0.37 pulls `wasmi 0.31`, whose build script
  invokes rustc against `wasm32-unknown-unknown`. The workflow's
  rust-toolchain step only installed the per-target host
  triple. Fix:
  - add `wasm32-unknown-unknown` to the toolchain install,
  - swap `cross` for native arm64 Linux (GitHub now provides
    `ubuntu-24.04-arm` runners for free public repos), so the
    aarch64-linux job can install the wasm32 target via
    rustup like every other job.
  Lib source identical to v0.13.0; not republished to
  crates.io.

## 0.13.0 — 2026-05-07

- **Bump `triblespace` 0.36 → 0.37.** Aligns the CLI faculties
  + shared lib with the same triblespace release that GORBIE
  0.13 ships against — no more split between binaries on 0.36
  and the optional widgets stack pulling 0.37 transitively.
  Pre-1.0 minor bump, breaking for downstreams that pin
  `faculties = "0.12"`. (Bundles the v0.12.2 changes, which
  are not separately published.)

## 0.12.2 — 2026-05-07 (unpublished)

- **Bump optional `GORBIE` dep 0.12 → 0.13.** Picks up the
  GORBIE 0.13.x line: stacked floats no longer drag in
  lockstep, tall floats render at natural content height
  without a viewport-multiple cap, and the infinite-scroll
  feedback loop when a wiki/compass float was open is fixed.
  See GORBIE's CHANGELOG for the full notes.
- **Drop manual drag detection in `wiki` and `timeline`
  widgets.** Switch to egui's `Sense::click_and_drag` +
  z-aware `dragged()` / `drag_delta()`. Floats dragged
  across the wiki graph or the activity timeline no longer
  pan them in lockstep; the manual `primary_pressed && in_rect`
  + memory-id bookkeeping is gone.
- **Fix wiki graph label flip-overshoot.** When a node's
  label would overflow the right edge, the mirror-to-left
  path used `Align2::RIGHT_CENTER.anchor_rect` against an
  already-shifted origin — the label landed one whole
  galley-width further left than intended, sometimes
  clipping or appearing to wrap around to the viewport's
  left side. Pass the unshifted `left_anchor` so the
  label's right edge sits cleanly just left of the node.

## 0.12.1 — 2026-05-05

- **Drop stray `[patch.crates-io]` GORBIE local override.** v0.12.0
  shipped with `GORBIE = { path = "../GORBIE" }` in the manifest,
  which broke the release workflow (the GH runner has no sibling
  GORBIE checkout). Local dev overrides belong in
  `~/.cargo/config.toml` or a gitignored override file, not the
  published manifest. v0.12.0 source is identical otherwise; this
  is a CI-only fix.

## 0.12.0 — 2026-05-05

- **Faculties are real Cargo binaries now.** Every faculty moved
  from a `rust-script` shebang at the repo root into `src/bin/`,
  with the unioned dep set hoisted into `Cargo.toml`. Install
  with `cargo install --git ... --bins` (or grab a precompiled
  tarball from a tagged release). Invocation drops the `.rs`
  suffix: `wiki list`, `compass add ...`, etc. The `faculties`
  lib (schemas + widgets) is unchanged; binaries `use faculties::...`
  the same way external crates would.
- **GitHub Actions release workflow.** `v*` tags trigger per-target
  builds (`x86_64-linux-gnu`, `aarch64-linux-gnu` via cross,
  `x86_64-apple-darwin`, `aarch64-apple-darwin`) and attach
  tarballs + sha256s to the GH release. Restricted sandboxes can
  fetch binaries without a Rust toolchain.

## 0.11.2 — 2026-04-19

- **Theme-adaptive compass + messages.** `color_frame`, `card_bg`,
  `color_bubble`, `color_muted` now branch on `ui.visuals().dark_mode`
  so light-mode notebooks don't end up with dark-on-dark text.
- **Drags don't fight.** Both the wiki graph and the activity
  timeline only latch onto a drag whose press *started* inside
  their viewport — dragging a floating card across them no longer
  yanks the graph pan or the timeline offset.
- **Release hygiene.** LICENSE-MIT + LICENSE-APACHE committed,
  Cargo.toml gains authors/homepage/readme/keywords/categories,
  `.gitignore` excludes `*.pile` and `.bak-*` backups.

## 0.11.1 — 2026-04-19

- **`faculties-viewer` binary.** `cargo install faculties --features widgets`
  now installs a binary that composes all four widgets (activity
  timeline, wiki graph, compass kanban, local-messages) against a
  single pile. Mirror of `examples/pile_inspector.rs`.
- **Widgets polish.** Dozens of small rendering fixes for the demo:
  edge-to-edge viewports for the timeline and wiki graph; SPAN +
  zoom-hint overlay inside each viewport; colorhash-tinted fragment
  IDs, person chips, and tag chips; compass lanes now stack
  vertically; centered empty-state placeholders; search-miss banner.
- **GORBIE 0.12.** Bumps the optional GORBIE dep to 0.12.0 which
  pulls in the egui 0.34 hit-test workarounds.
- **CLI faculties on the published crate.** All rust-script
  faculties (`compass.rs`, `wiki.rs`, etc.) depend on
  `faculties = "0.11"` from crates.io instead of an absolute local
  path, so cloners build out of the box.

## 0.11.0

Previous releases were internal/path-based. See git history.
