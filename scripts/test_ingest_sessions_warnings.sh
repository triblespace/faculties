#!/bin/bash
# The legacy wrapper must pass the importer's damaged-line reports through and count them
# (JP, 7 Dec 2026: skip a line it can't read and give us a warning). A fake `archive` on PATH
# prints a run with one recovered and one unreadable line, and a clean run without either.
set -u
SCRIPT=${1:-$(cd "$(dirname "$0")" && pwd)/ingest-sessions.sh}
fail=0
run() {   # run DAMAGED(0|1) -> prints the wrapper's output, returns its status
  local T; T=$(mktemp -d)
  mkdir -p "$T/home/.codex/sessions/2026/12/06" "$T/home/.claude/projects" "$T/bin" "$T/state/faculties"
  printf '{"x":1}\n' > "$T/home/.codex/sessions/2026/12/06/rollout-a.jsonl"
  # POSIX touch -t (BSD touch on the Mac has no relative -d): the stamp first, the session after it, both long past.
  touch -t 202001010000 "$T/state/faculties/ingest-sessions.stamp" || { echo "FAIL: touch -t on the stamp"; exit 2; }
  touch -t 202101010000 "$T/home/.codex/sessions/2026/12/06/rollout-a.jsonl" || { echo "FAIL: touch -t on the session"; exit 2; }
  {
    echo '#!/bin/bash'
    if [ "$1" = 1 ]; then
      echo 'echo "records=1 skipped=0 recovered_retries=1 unreadable_lines=1"'
      echo 'echo "recovered: session/x line 2 (bytes 10..20) is a torn write of ordinal 1; line 3 (bytes 21..40) is its complete retry"'
      echo 'echo "warning: session/x line 5 (bytes 50..60) is not readable (all NUL bytes) and was not imported; what it held is not known."'
    else
      echo 'echo "records=1 skipped=0 recovered_retries=0 unreadable_lines=0"'
    fi
    echo 'echo "Archive collection: 1 piece(s) in 2 COMMIT(s), 100 bytes appended to the pile"'
  } > "$T/bin/archive"
  chmod +x "$T/bin/archive"; : > "$T/pile"
  env -i HOME="$T/home" PATH="$T/bin:/usr/bin:/bin" XDG_STATE_HOME="$T/state" PILE="$T/pile" GB10_LOCK=/nonexistent bash "$SCRIPT" 2>&1
  local rc=$?; rm -rf "$T"; return $rc
}
check() { echo "$OUT" | grep -qE "$1" || { echo "FAIL ($2): $3"; fail=1; }; }

OUT=$(run 1); rc=$?
[ $rc -eq 0 ] || { echo "FAIL (damaged): status $rc"; fail=1; }
check '^recovered: session/x line 2 ' damaged "the recovered line is not shown"
check '^warning: session/x line 5 ' damaged "the warning line is not shown"
check ', 1 recovered, 1 unreadable line\(s\)$' damaged "the receipt lacks the counts"
check '1 piece\(s\) in 2 COMMIT\(s\)' damaged "the publication count is lost"
check 'tell JP what was left out' damaged "no note asks to tell JP"

OUT=$(run 0); rc=$?
[ $rc -eq 0 ] || { echo "FAIL (clean): status $rc"; fail=1; }
check ', 0 recovered, 0 unreadable line\(s\)$' clean "the clean receipt lacks zero counts"
echo "$OUT" | grep -qE '^(warning|recovered): |tell JP' && { echo "FAIL (clean): a damage line or note appeared"; fail=1; }

[ $fail -eq 0 ] && echo "ok: ingest-sessions wrapper passes damaged-line reports through"
exit $fail
