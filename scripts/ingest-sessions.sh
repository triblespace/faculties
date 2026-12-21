#!/bin/bash
# Import this machine's new agent sessions into the archive collection through
# the local Erlkonig owner (`erlkonig call archive_import`, zero separate pile
# opens).
#
#   ingest-sessions.sh --due                 exit 0 when this host has sessions to import
#   ingest-sessions.sh                       import them, print one receipt line
#   ingest-sessions.sh --since CCYYMMDDhhmm  first run on a host whose older sessions
#                                            are already in the pile
#   ingest-sessions.sh --all                 first run that imports every session here
#
# Each machine imports its own Claude Code transcripts (~/.claude/projects) and
# Codex rollouts (every ~/.codex*/sessions, and $CODEX_HOME/sessions when it is
# set elsewhere; the habit's check may run without the window's CODEX_HOME) via
# its local Erlkonig owner, and sync carries the commits to the other piles.
# Nothing is copied between machines: a session present on two of them imports
# to the same nodes, because a node's identity is its content and predecessors,
# not who imported it. The importer only adds what is new in a grown transcript.
#
# It runs as the `ingest-sessions` habit, whose condition is `when @script --due`:
# every window evaluates it on its own machine, so each host is woken for its
# own sessions. --due holds when the last successful run is at least 20 hours
# old (or there is none) and some session file changed since then. Files
# written within the last hour wait for the next run, so a live session is not
# read mid-write.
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
HOST=$(hostname -s)

default_erlkonig_bin() {
  if [ -n "${ERLKONIG_BIN:-}" ]; then
    printf '%s\n' "$ERLKONIG_BIN"
  elif command -v erlkonig >/dev/null 2>&1; then
    command -v erlkonig
  elif [ "$(uname -s)" = Darwin ] && [ -x /Applications/Erlkonig.app/Contents/MacOS/erlkonig ]; then
    printf '%s\n' /Applications/Erlkonig.app/Contents/MacOS/erlkonig
  else
    printf '%s\n' "$HOME/.local/bin/erlkonig"
  fi
}

default_data_dir() {
  if [ -n "${ERLKONIG_DATA_DIR:-}" ]; then
    printf '%s\n' "$ERLKONIG_DATA_DIR"
  elif [ "$(uname -s)" = Darwin ]; then
    printf '%s\n' "$HOME/Library/Application Support/Erlkonig"
  else
    printf '%s\n' "$HOME/.local/share/erlkonig"
  fi
}

ERLKONIG_CLI=$(default_erlkonig_bin)
DATA_DIR=$(default_data_dir)
OWNER_URL=${ERLKONIG_URL:-http://127.0.0.1:41773/}
WORKSPACE=${ERLKONIG_WORKSPACE:-private}

# -L: follow symlinks when measuring source bytes.
size() { if [ "$(uname -s)" = Darwin ]; then stat -L -f %z "$1"; else stat -L -c %s "$1"; fi; }

# Session files changed since the stamp (all of them with --all) and quiet for an hour.
changed() {
  local root=$1 newer=()
  [ -d "$root" ] || return 0
  [ -n "${ALL:-}" ] || newer=(-newer "$STAMP")
  # ${a[@]+"${a[@]}"}: macOS bash 3.2 calls an empty array unbound under set -u.
  find "$root" -type f -name '*.jsonl' ${newer[@]+"${newer[@]}"} ! -mmin -60 -print
}

MODE=""
SINCE=""
while [ $# -gt 0 ]; do
  case "$1" in
    --due) MODE=due; shift ;;
    --since)
      [ $# -ge 2 ] || { echo "ingest-sessions: --since needs CCYYMMDDhhmm" >&2; exit 2; }
      MODE=since; SINCE=$2; shift 2 ;;
    --all) ALL=1; shift ;;
    --erlkonig-bin)
      [ $# -ge 2 ] || { echo "ingest-sessions: --erlkonig-bin needs a path" >&2; exit 2; }
      ERLKONIG_CLI=$2; shift 2 ;;
    --data-dir)
      [ $# -ge 2 ] || { echo "ingest-sessions: --data-dir needs a path" >&2; exit 2; }
      DATA_DIR=$2; shift 2 ;;
    --url)
      [ $# -ge 2 ] || { echo "ingest-sessions: --url needs a URL" >&2; exit 2; }
      OWNER_URL=$2; shift 2 ;;
    --workspace)
      [ $# -ge 2 ] || { echo "ingest-sessions: --workspace needs a label or id" >&2; exit 2; }
      WORKSPACE=$2; shift 2 ;;
    *) echo "ingest-sessions: unknown argument $1" >&2; exit 2 ;;
  esac
done

case "$MODE" in
  due)
    if [ -f "$NATIVE" ]; then [ -n "$(find "$NATIVE" -mmin +1200 -print)" ]; exit; fi
    if [ -f "$STAMP" ] && [ -z "$(find "$STAMP" -mmin +1200 -print)" ]; then exit 1; fi
    if [ ! -f "$STAMP" ]; then exit 0; fi
    hit=$(changed "$CLAUDE_ROOT" | head -1)
    for d in ${CODEX_ROOTS[@]+"${CODEX_ROOTS[@]}"}; do [ -n "$hit" ] && break; hit=$(changed "$d" | head -1); done
    [ -n "$hit" ]
    exit ;;
  since)
    mkdir -p "$STATE" && touch -t "$SINCE" "$STAMP" || exit 2 ;;
esac

if [ ! -f "$STAMP" ] && [ -z "${ALL:-}" ]; then
  echo "ingest-sessions: no stamp on $HOST. Pass --since CCYYMMDDhhmm (sessions before it are already in the pile) or --all." >&2
  exit 2
fi
[ -x "$ERLKONIG_CLI" ] || { echo "ingest-sessions: erlkonig executable not found at $ERLKONIG_CLI" >&2; exit 2; }
command -v python3 >/dev/null 2>&1 || { echo "ingest-sessions: python3 is required" >&2; exit 2; }

mkdir -p "$STATE"
START=$STATE/ingest-sessions.start
touch "$START"
t0=$(date +%s)
files=0 bytes=0 pieces=0 commits=0 recovered=0 unreadable=0
OUT=$(mktemp) ERR=$(mktemp) PARSED=$(mktemp)
trap 'rm -f "$OUT" "$ERR" "$PARSED"' EXIT

import_file() {
  local src=$1 root=$2 file=$3
  local payload
  payload=$(python3 -I -c '
import json, os, sys
src, root, path = sys.argv[1], sys.argv[2], sys.argv[3]
abs_path = os.path.abspath(path)
try:
    rel = os.path.relpath(abs_path, os.path.abspath(root))
except ValueError:
    rel = os.path.basename(abs_path)
if rel.startswith(".."):
    rel = os.path.basename(abs_path)
print(json.dumps({"source": src, "source_name": rel, "path": abs_path}))
' "$src" "$root" "$file") || return 2

  printf '%s\n' "$payload" | "$ERLKONIG_CLI" call archive_import \
    --data-dir "$DATA_DIR" \
    --url "$OWNER_URL" \
    --workspace "$WORKSPACE" \
    --json - \
    --output json > "$OUT" 2> "$ERR"
  local rc=$?

  if [ $rc -ne 0 ]; then
    {
      echo "ingest-sessions: FAILED. The $src importer (status $rc) could not import this session file:"
      echo "  $file"
      echo "The importer's reason:"
      if [ -s "$ERR" ]; then tail -10 "$ERR"; elif [ -s "$OUT" ]; then tail -10 "$OUT"; else echo "(no output)"; fi
      echo "ingest-sessions: a session file of ours that fails to import may be damaged. Investigate it,"
      echo "and tell JP, before marking this habit done. The stamp was not moved; nothing after this file was imported."
    } >&2
    exit $rc
  fi

  python3 -I -c '
import json, re, sys
raw = open(sys.argv[1], encoding="utf-8").read()
try:
    env = json.loads(raw)
except Exception as exc:
    sys.stderr.write(f"unparseable MCP JSON: {exc}\n{raw[:400]}\n")
    sys.exit(3)
texts = [
    item.get("text", "")
    for item in (env.get("content") or [])
    if isinstance(item, dict) and item.get("type") == "text"
]
body = "\n".join(texts)
if env.get("isError"):
    sys.stderr.write((body.strip() or "MCP tool returned isError=true") + "\n")
    sys.exit(1)
pieces = commits = rec = unr = 0
for line in body.splitlines():
    m = re.match(r"^Archive collection:\s+(\d+)\s+piece\(s\)\s+in\s+(\d+)\s+COMMIT\(s\)", line)
    if m:
        pieces += int(m.group(1))
        commits += int(m.group(2))
    elif line.startswith("recovered: "):
        print(line)
        rec += 1
    elif line.startswith("warning: "):
        print(line)
        unr += 1
with open(sys.argv[2], "w", encoding="utf-8") as handle:
    handle.write(f"{pieces} {commits} {rec} {unr}\n")
' "$OUT" "$PARSED" 2> "$ERR"
  local prc=$?
  if [ $prc -ne 0 ]; then
    {
      echo "ingest-sessions: FAILED. The $src importer (status $prc) could not import this session file:"
      echo "  $file"
      echo "The importer's reason:"
      cat "$ERR"
      echo "ingest-sessions: a session file of ours that fails to import may be damaged. Investigate it,"
      echo "and tell JP, before marking this habit done. The stamp was not moved; nothing after this file was imported."
    } >&2
    exit $prc
  fi

  local p c r u
  read -r p c r u < "$PARSED"
  pieces=$(( pieces + p ))
  commits=$(( commits + c ))
  recovered=$(( recovered + r ))
  unreadable=$(( unreadable + u ))
}

PAIRS=("claude-code:$CLAUDE_ROOT")
for d in ${CODEX_ROOTS[@]+"${CODEX_ROOTS[@]}"}; do PAIRS+=("codex:$d"); done
for pair in "${PAIRS[@]}"; do
  src=${pair%%:*} root=${pair#*:}
  while IFS= read -r f; do
    [ -n "$f" ] || continue
    sz=$(size "$f")
    import_file "$src" "$root" "$f"
    files=$(( files + 1 ))
    bytes=$(( bytes + sz ))
  done < <(changed "$root" | sort)
done

mv "$START" "$STAMP"
echo "ingest-sessions $HOST: $files file(s), $bytes source bytes, $pieces piece(s) in $commits COMMIT(s) published, $(( $(date +%s) - t0 )) s, $recovered recovered, $unreadable unreadable line(s)"
if [ $(( recovered + unreadable )) -gt 0 ]; then
  echo "ingest-sessions: $unreadable line(s) could not be read and $recovered torn line(s) were recovered from their retries (listed above). An unreadable line of ours is lost history: tell JP what was left out."
fi
