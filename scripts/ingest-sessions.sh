#!/bin/bash
# Import this machine's new agent sessions into the archive collection.
#
#   ingest-sessions.sh --due                 exit 0 when this host has sessions to import
#   ingest-sessions.sh                       import them, print one receipt line
#   ingest-sessions.sh --since CCYYMMDDhhmm  first run on a host whose older sessions
#                                            are already in the pile
#   ingest-sessions.sh --all                 first run that imports every session here
#
# Each machine imports its own Claude Code transcripts (~/.claude/projects) and
# Codex rollouts (every ~/.codex*/sessions, and $CODEX_HOME/sessions when it is
# set elsewhere; the habit's check may run without the window's CODEX_HOME) with its own
# key, and sync carries the commits to the other piles. Nothing is copied
# between machines: a session present on two of them imports to the same nodes,
# because a node's identity is its content and predecessors, not who imported
# it. The importer only adds what is new in a grown transcript.
#
# It runs as the `ingest-sessions` habit, whose condition is `when @script --due`:
# every window evaluates it on its own machine, so each host is woken for its
# own sessions. --due holds when the last successful run is at least 20 hours
# old (or there is none) and some session file changed since then. Files
# written within the last hour wait for the next run, so a live session is not
# read mid-write; the importer's --finished-after 1h agrees.
#
# The stamp ($XDG_STATE_HOME/faculties/ingest-sessions.stamp) takes the START time
# of a run that finished without error, so a file written during a run is seen
# by the next one. A failed run leaves the stamp alone and exits non-zero.
# Inside a session file, a complete line the importer cannot read is left out
# and the import goes on (JP, 7 Dec 2026: skip a line it can't read and give us
# a warning). The importer reports each such line as "warning: ..." (what it
# held is unknown) or "recovered: ..." (a torn write whose complete retry follows
# it); this script passes those lines through and counts both in its receipt, so
# the warning reaches whoever runs it. Read them before marking the habit done.
# A file the importer cannot import at all still stops the run: the failure
# names the file and the importer's reason, and the stamp does not move.
# Without a stamp the script refuses to run until told where to begin: on a host
# whose sessions were already imported from a copy, re-reading all of them would
# only cost hours, and that is a decision, not a default.
#
# On a GB10 it takes the box lock (mary/scripts/gb10-lock.sh beside this
# checkout, or $GB10_LOCK) and exits 3 when
# the box is busy; the habit then stays due. It needs PILE and the window's
# usual collection environment, as every faculty call does.
set -uo pipefail

STATE=${XDG_STATE_HOME:-$HOME/.local/state}/faculties
STAMP=$STATE/ingest-sessions.stamp
# A host that has run the native `archive ingest-sessions` keeps its progress in
# archive/ingest-sessions.json, and native passes never move the legacy stamp
# (on stars it stayed at 2026-10-22 and the habit fired after every native pass).
# There --due is a plain daily cadence on the checkpoint: the native pass is
# idempotent and imports live sessions' finished prefixes itself, so a changed-file
# test would only add blind spots (a session that never goes quiet; a file that
# stopped between the native cutoff and the checkpoint write).
NATIVE=$STATE/archive/ingest-sessions.json
CLAUDE_ROOT=$HOME/.claude/projects
CODEX_ROOTS=()
for d in "$HOME"/.codex*/sessions ${CODEX_HOME:+"$CODEX_HOME/sessions"}; do
  [ -d "$d" ] || continue
  case " ${CODEX_ROOTS[*]-} " in *" $d "*) ;; *) CODEX_ROOTS+=("$d") ;; esac
done
LOCK=${GB10_LOCK:-$(cd "$(dirname "$0")/../.." 2>/dev/null && pwd)/mary/scripts/gb10-lock.sh}
HOST=$(hostname -s)
CHUNK=300
CHUNK_BYTES=1000000000

# -L: PILE is often a symlink, and the link is not the pile.
size() { if [ "$(uname -s)" = Darwin ]; then stat -L -f %z "$1"; else stat -L -c %s "$1"; fi; }

# Session files changed since the stamp (all of them with --all) and quiet for an hour.
changed() {
  local root=$1 newer=()
  [ -d "$root" ] || return 0
  [ -n "${ALL:-}" ] || newer=(-newer "$STAMP")
  # ${a[@]+"${a[@]}"}: macOS bash 3.2 calls an empty array unbound under set -u.
  find "$root" -type f -name '*.jsonl' ${newer[@]+"${newer[@]}"} ! -mmin -60 -print
}

case "${1:-}" in
  --due)
    if [ -f "$NATIVE" ]; then [ -n "$(find "$NATIVE" -mmin +1200 -print)" ]; exit; fi
    if [ -f "$STAMP" ] && [ -z "$(find "$STAMP" -mmin +1200 -print)" ]; then exit 1; fi
    if [ ! -f "$STAMP" ]; then exit 0; fi
    hit=$(changed "$CLAUDE_ROOT" | head -1)
    for d in ${CODEX_ROOTS[@]+"${CODEX_ROOTS[@]}"}; do [ -n "$hit" ] && break; hit=$(changed "$d" | head -1); done
    [ -n "$hit" ]
    exit ;;
  --since)
    [ -n "${2:-}" ] || { echo "ingest-sessions: --since needs CCYYMMDDhhmm" >&2; exit 2; }
    mkdir -p "$STATE" && touch -t "$2" "$STAMP" || exit 2 ;;
  --all) ALL=1 ;;
  "") ;;
  *) echo "ingest-sessions: unknown argument $1" >&2; exit 2 ;;
esac

if [ ! -f "$STAMP" ] && [ -z "${ALL:-}" ]; then
  echo "ingest-sessions: no stamp on $HOST. Pass --since CCYYMMDDhhmm (sessions before it are already in the pile) or --all." >&2
  exit 2
fi
[ -n "${PILE:-}" ] || { echo "ingest-sessions: PILE is not set" >&2; exit 2; }
command -v archive >/dev/null || { echo "ingest-sessions: the archive faculty is not on PATH" >&2; exit 2; }

if [ -x "$LOCK" ]; then
  "$LOCK" take "$HOST" "ingest-sessions-$HOST" >/dev/null || { echo "ingest-sessions: $HOST is busy (box lock held); try later" >&2; exit 3; }
  trap '"$LOCK" release "$HOST" "ingest-sessions-$HOST" >/dev/null' EXIT
fi

mkdir -p "$STATE"
START=$STATE/ingest-sessions.start
touch "$START"
t0=$(date +%s)
pile0=$(size "$PILE")
files=0 bytes=0 pieces=0 commits=0 recovered=0 unreadable=0
OUT=$(mktemp) ERR=$(mktemp)
trap 'rm -f "$OUT" "$ERR"; [ -x "$LOCK" ] && "$LOCK" release "$HOST" "ingest-sessions-$HOST" >/dev/null' EXIT

# One importer process per chunk of at most CHUNK paths and CHUNK_BYTES bytes.
run_chunk() {
  local src=$1; shift
  [ $# -gt 0 ] || return 0
  archive --pile "$PILE" import --source "$src" --finished-after 1h "$@" > "$OUT" 2> "$ERR"
  local rc=$?
  # One line per path: "Archive collection: P piece(s) in C COMMIT(s), B bytes
  # appended to the pile". A COMMIT the pile already held costs nothing, so
  # the pile's growth below is what the run actually added.
  local p c
  read -r p c < <(awk '/^Archive collection: /{p+=$3; c+=$6} END{print p+0, c+0}' "$OUT")
  pieces=$(( pieces + p )) commits=$(( commits + c ))
  # Damaged lines the importer left out or recovered: shown as they are, and counted.
  grep -E '^(warning|recovered): ' "$OUT"
  recovered=$(( recovered + $(grep -cE '^recovered: ' "$OUT") ))
  unreadable=$(( unreadable + $(grep -cE '^warning: ' "$OUT") ))
  if [ $rc -ne 0 ]; then
    # The importer stops at the file it failed on: the last one it announced,
    # or the only one it was given.
    local at
    at=$(grep -E '^\[[0-9]+/[0-9]+\] ' "$ERR" | tail -1 | sed -E 's/^\[[0-9]+\/[0-9]+\] //')
    [ -n "$at" ] || at=$1
    {
      echo "ingest-sessions: FAILED. The $src importer (status $rc) could not import this session file:"
      echo "  $at"
      echo "The importer's reason:"
      if grep -q '^Error: ' "$ERR"; then sed -n '/^Error: /,$p' "$ERR"; else tail -5 "$ERR"; fi
      echo "ingest-sessions: a session file of ours that fails to import may be damaged. Investigate it,"
      echo "and tell JP, before marking this habit done. The stamp was not moved; nothing after this file was imported."
    } >&2
    exit $rc
  fi
}

PAIRS=("claude-code:$CLAUDE_ROOT")
for d in ${CODEX_ROOTS[@]+"${CODEX_ROOTS[@]}"}; do PAIRS+=("codex:$d"); done
for pair in "${PAIRS[@]}"; do
  src=${pair%%:*} root=${pair#*:}
  chunk=() acc=0
  while IFS= read -r f; do
    sz=$(size "$f")
    if [ ${#chunk[@]} -gt 0 ] && { [ ${#chunk[@]} -ge $CHUNK ] || [ $(( acc + sz )) -gt $CHUNK_BYTES ]; }; then
      run_chunk "$src" ${chunk[@]+"${chunk[@]}"}; chunk=() acc=0
    fi
    chunk+=("$f"); acc=$(( acc + sz )); files=$(( files + 1 )); bytes=$(( bytes + sz ))
  done < <(changed "$root" | sort)
  run_chunk "$src" ${chunk[@]+"${chunk[@]}"}
done

mv "$START" "$STAMP"
echo "ingest-sessions $HOST: $files file(s), $bytes source bytes, $pieces piece(s) in $commits COMMIT(s) published, pile +$(( $(size "$PILE") - pile0 )) bytes, $(( $(date +%s) - t0 )) s, $recovered recovered, $unreadable unreadable line(s)"
if [ $(( recovered + unreadable )) -gt 0 ]; then
  echo "ingest-sessions: $unreadable line(s) could not be read and $recovered torn line(s) were recovered from their retries (listed above). An unreadable line of ours is lost history: tell JP what was left out."
fi
