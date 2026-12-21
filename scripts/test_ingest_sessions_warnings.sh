#!/bin/bash
# Verify ingest-sessions.sh routes through `erlkonig call archive_import`,
# passes damaged-line reports through, counts them, and stops loudly without
# moving the stamp when archive_import returns isError=true.
set -u
SCRIPT=${1:-$(cd "$(dirname "$0")" && pwd)/ingest-sessions.sh}
fail=0

run() {   # run MODE(damaged|clean|error) -> prints wrapper output + STAMP_MOVED=0|1
  local mode=$1
  local T; T=$(mktemp -d)
  mkdir -p "$T/home/.codex/sessions/2026/12/06" "$T/home/.claude/projects" "$T/bin" "$T/state/faculties" "$T/data"
  printf '{"x":1}\n' > "$T/home/.codex/sessions/2026/12/06/rollout-a.jsonl"
  # POSIX touch -t (BSD touch on the Mac has no relative -d): the stamp first, the session after it, both long past.
  touch -t 202001010000 "$T/state/faculties/ingest-sessions.stamp" || { echo "FAIL: touch -t on the stamp"; exit 2; }
  touch -t 202101010000 "$T/home/.codex/sessions/2026/12/06/rollout-a.jsonl" || { echo "FAIL: touch -t on the session"; exit 2; }
  local stamp_before
  stamp_before=$(python3 -c 'import os,sys; print(int(os.stat(sys.argv[1]).st_mtime))' "$T/state/faculties/ingest-sessions.stamp")
  cat > "$T/bin/erlkonig" <<EOF
#!/usr/bin/env python3
import json, sys
assert sys.argv[1:3] == ["call", "archive_import"], f"unexpected argv: {sys.argv}"
payload = json.load(sys.stdin)
assert payload["source"] == "codex", payload
assert payload["path"].endswith("rollout-a.jsonl"), payload
mode = "$mode"
if mode == "error":
    print(json.dumps({
        "isError": True,
        "content": [{"type": "text", "text": "corrupt archive source"}]
    }))
elif mode == "damaged":
    print(json.dumps({
        "content": [
            {"type": "text", "text": "records=1 skipped=0 recovered_retries=1 unreadable_lines=1"},
            {"type": "text", "text": "recovered: session/x line 2 (bytes 10..20) is a torn write of ordinal 1; line 3 (bytes 21..40) is its complete retry"},
            {"type": "text", "text": "warning: session/x line 5 (bytes 50..60) is not readable (all NUL bytes) and was not imported; what it held is not known."},
            {"type": "text", "text": "Archive collection: 1 piece(s) in 2 COMMIT(s)"}
        ]
    }))
else:
    print(json.dumps({
        "content": [
            {"type": "text", "text": "records=1 skipped=0 recovered_retries=0 unreadable_lines=0"},
            {"type": "text", "text": "Archive collection: 1 piece(s) in 2 COMMIT(s)"}
        ]
    }))
EOF
  chmod +x "$T/bin/erlkonig"
  env -i HOME="$T/home" PATH="$T/bin:/usr/bin:/bin" XDG_STATE_HOME="$T/state" \
    ERLKONIG_DATA_DIR="$T/data" bash "$SCRIPT" 2>&1
  local rc=$?
  local stamp_after
  stamp_after=$(python3 -c 'import os,sys; print(int(os.stat(sys.argv[1]).st_mtime))' "$T/state/faculties/ingest-sessions.stamp")
  if [ "$stamp_after" -ne "$stamp_before" ]; then
    echo "STAMP_MOVED=1"
  else
    echo "STAMP_MOVED=0"
  fi
  rm -rf "$T"
  return $rc
}

check() { echo "$OUT" | grep -qE "$1" || { echo "FAIL ($2): $3"; fail=1; }; }

OUT=$(run damaged); rc=$?
[ $rc -eq 0 ] || { echo "FAIL (damaged): status $rc ($OUT)"; fail=1; }
check '^recovered: session/x line 2 ' damaged "the recovered line is not shown"
check '^warning: session/x line 5 ' damaged "the warning line is not shown"
check ', 1 recovered, 1 unreadable line\(s\)$' damaged "the receipt lacks the counts"
check '1 piece\(s\) in 2 COMMIT\(s\)' damaged "the publication count is lost"
check 'tell JP what was left out' damaged "no note asks to tell JP"
check '^STAMP_MOVED=1$' damaged "stamp should move on success"

OUT=$(run clean); rc=$?
[ $rc -eq 0 ] || { echo "FAIL (clean): status $rc ($OUT)"; fail=1; }
check ', 0 recovered, 0 unreadable line\(s\)$' clean "the clean receipt lacks zero counts"
check '^STAMP_MOVED=1$' clean "stamp should move on clean success"
echo "$OUT" | grep -qE '^(warning|recovered): |tell JP' && { echo "FAIL (clean): a damage line or note appeared"; fail=1; }

OUT=$(run error); rc=$?
[ $rc -ne 0 ] || { echo "FAIL (error): expected non-zero exit"; fail=1; }
check 'corrupt archive source' error "error text not surfaced"
check '^STAMP_MOVED=0$' error "stamp moved on failure"

[ $fail -eq 0 ] && echo "ok: ingest-sessions routes through erlkonig call archive_import"
exit $fail
