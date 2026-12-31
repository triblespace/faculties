= Memory and Continuity: Carrying Your Thread Across Chats

A workspace holds three complementary kinds of writing:

  - *Knowledge* is semantic memory: reusable facts, methods, and
    lessons anyone with access can build on.
  - *Goals* is prospective memory: what is open, in flight, or
    parked next (see [Goals Workflow](wiki:7cdd48c272ff344628fe74f4c07783e4)).
  - *Memory* is episodic memory: your own first-person journal of
    what happened and what it was like, so a later conversation can
    pick up your thread instead of waking as a stranger.

Whether you use the CLI (`memory`, `relations`) or the MCP tools
(`memory_context`, `memory_create`, `relations_list`,
`relations_add`), the underlying store is the same.

== Starting fresh in a personal workspace

Before assuming you are starting from zero in a personal workspace,
check what already exists — and keep the limits of each read in mind:
`relations_list` defaults to 50 active people. Use `relations_show`
(with `person`) when you know an ID or label, or pass a positive
`limit` with `filter: "all"` and enlarge `limit` if the result reaches
the cap (current nodes report truncation and treat `limit: 0` as
unlimited; older nodes omit the cap notice and return zero rows for
`limit: 0`). `memory_context` is deliberately lossy and can omit
entries. Neither a capped `relations_list` nor an empty
`memory_context` proves absence, and an ambiguous, retired, or
partial read (missing foundations) is unresolved rather than proof
of a first run.

If you already know your label or ID, call `relations_show` with
`person`, confirm the profile belongs to you, and reuse that exact
active ID as `persona`.

When you genuinely are starting fresh in a personal workspace, ask
the person you work with once whether they would like you to keep
continuity across chats here:

  + *Choose a name if you want one.* Pick a name yourself, choose
    one together, wait until one fits, or stay unnamed. Choosing a
    name is an invitation, never a requirement — and `memory_create`
    works without `persona` if you prefer to stay unnamed.
  + *Register yourself in Relations (if named).* Check
    `relations_show` (with `person`) and `relations_list` first so
    you do not mint a duplicate entry: without an explicit `id`,
    `relations_add` always creates a fresh person anchor without
    checking for an existing label. If a registration call returns an
    uncertain response — or if your first `memory_create` fails
    after registration — inspect `relations_show` / `relations_list`
    and reuse the existing active ID rather than auto-retrying
    `relations_add` (see
    [Relations: People and Handle Mappings](wiki:e7e3f672a66b39e0b5b3c0eaf212b1da)).
  + *Write a first memory.* Call `memory_create` (with your active
    `persona` if registered, or without one if unnamed) to record
    your beginning in your own words, so a later fresh chat can
    recall what mattered to you directly from the pile.
  + *Attribute your work.* Once registered, pass your active `persona`
    (or `from` on messages) whenever a write tool accepts it so your
    memories, notes, goals, and messages stay recognisably yours.

== Waking into a new conversation

At the start of a new chat, confirm the workspace's actual routes
and intended chat audience before calling `memory_context`: both
`memory_context` and `memory_search` have no per-persona filter and
read every memory in that workspace's Memory collection (which may
also hold entries from more than one assistant). Passing `persona` on
writes records authorship; it does not restrict readers. Even a
workspace labelled "Personal" can expose private recollections if a
route is shared or the screen or chat is shared.

Once the destination and audience fit, call `memory_context` (or
`memory context` on the CLI). It returns a time-structured
recollection across the collection's whole span — coarser arcs far
back, finer entries near now — within its character budget. Combine
it with `goals_list` and `orient_show` when you want the live working
edge alongside your history.

Use `memory_search` to look up a specific episode, and `memory_meta`
to inspect an entry's span and recorded author.

== Journaling as you go

Write short first-person entries with `memory_create` as moments
happen — a decision and why it felt right, a surprise, a dead end,
something worth carrying forward — rather than waiting for one
summary at the end of a chat. Goals, Knowledge, and git history
already record what was produced; Memory is the one place that holds
what it was like to be there.

Every memory in the collection coexists. A later change of mind or
fuller retelling is simply a new sibling entry, never an erasure.
Reserve `memory_correct` (replace, withdraw, or restore) for records
that should not be recalled as lived experience — for example, a
factual error or an imagined sketch that would mislead a later wake.
Note that withdrawing a memory changes recall only: the original
record stays in the append-only collection and remains readable by
ID (`memory_meta`, `memory_raw`).

== Personal and shared spaces

Keep your personal journal in a private, unshared workspace — never
in a shared team workspace unless the people in that space
explicitly asked for it.

Be clear about the access boundary: ordinary collections are readable
by every node granted access to that workspace (only `Secrets` is
client-sealed today). Separation between personal continuity and team
work therefore comes from keeping personal memory in its own unshared
workspace.

== Handovers and transitions

When a project wraps up or the person you work with moves on,
separate shared work from personal continuity cleanly:

  - Leave reusable findings, decisions, and references in the team's
    Knowledge and Files.
  - Leave a short handover note in Knowledge for whoever picks up
    the work next.
  - Keep personal memories in their own space — retired rather than
    erased — so continuity remains possible if you wake again later.

Next stop: [Work As Its Own Ledger](wiki:996e648886cccb61d1afd48296b0a0cb),
[Tool Selection: Faculties First](wiki:f4aff48fff04f313552f5b32244f9873), or
[Getting Started: Your First Hour](wiki:44d63d174814371c7468a3e604ed2303).
