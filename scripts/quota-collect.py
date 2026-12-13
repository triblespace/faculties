#!/usr/bin/env python3
"""Sample Codex and Gemini provider quota observations into `quota record`.

Designed for the existing periodic host sampling route (sourcing collection
routing env vars `PILE`, `TRIBLESPACE_KEY`, `TRIBLESPACE_COLLECTION_QUOTA`).
Writes strictly through `quota record`. Never prompts a model, never modifies
host provider settings, never prints or stores raw credentials, account IDs, or
email addresses, and never synthesizes missing windows or buckets.

Provider-specific acquisition and filtering:
  - Codex (`--codex-home PATH[=ACCOUNT_FILE]`): queries `codex app-server --stdio`
    (`account/rateLimits/read`, `excludeResetCreditDetails: true`, never
    `supportsLunaReserve`). Converts `windowDurationMins` to seconds, skips
    null/non-positive durations and `resetsAt <= 0`, hashes `accountId` with
    SHA-256 (or reads an explicit opaque digest file), and never synthesizes a
    missing `primary` or `secondary` window.
  - Gemini (`--gemini-home PATH[=ACCOUNT_FILE]`): runs an isolated-HOME zero-turn
    PTY `agy --settings` probe symlinking only `antigravity-oauth-token`.
    Allowlists `gemini-5h` (18000s) and `gemini-weekly` (604800s), converts
    `remaining_fraction` to `used_percent`, skips disabled/unknown buckets and
    Unix-epoch/naive/missing `reset_time`, and hashes normalized `email` with
    SHA-256 (or reads an explicit opaque digest file).
  - Offline replay (`--codex-input`, `--gemini-input`): parses captured JSON
    through the same provider parsers for deterministic tests.
"""

from __future__ import annotations

import argparse
from dataclasses import dataclass
from datetime import datetime, timezone
import fcntl
import hashlib
import json
import math
import os
import pty
import select
import shutil
import socket
import subprocess
import sys
import tempfile
import time
from typing import Any, Sequence

MAX_ACCOUNT_LEN = 128
DEFAULT_REFRESH_SECS = 3600
DEFAULT_PROBE_TIMEOUT_SECS = 20.0
GEMINI_TOKEN_NAME = "antigravity-oauth-token"

# Antigravity status-line payloads carry remaining_fraction and reset_time, but
# no window duration. Map only explicitly supported Gemini buckets so unknown
# or third-party buckets are never silently misclassified or synthesized.
GEMINI_BUCKETS: dict[str, int] = {
    "gemini-5h": 18_000,
    "gemini-weekly": 604_800,
}


@dataclass(frozen=True)
class Observation:
    provider: str
    account: str
    window_secs: int
    used_percent: float
    resets_at: int
    observed_at: int
    host: str
    bucket: str | None = None

    def dedupe_tuple(self) -> list[Any]:
        # Antigravity advances reset_time in lockstep with wall time while a
        # bucket is completely full (used_percent == 0.0). Ignore reset_time
        # drift on full windows inside REFRESH_SECS while preserving reset
        # changes on any partially used window.
        reset_key = self.resets_at if self.used_percent > 0.0 else None
        return [self.bucket, self.window_secs, self.used_percent, reset_key]

    def to_public_dict(self) -> dict[str, Any]:
        return {
            "provider": self.provider,
            "account": self.account,
            "window_secs": self.window_secs,
            "used_percent": self.used_percent,
            "resets_at": self.resets_at,
            "observed_at": self.observed_at,
            "host": self.host,
            "bucket": self.bucket,
        }


def short_host() -> str:
    return socket.gethostname().split(".")[0] or "unknown"


def validate_opaque_account(account: str) -> str:
    value = account.strip()
    if not value:
        raise ValueError("account digest is empty")
    if len(value) > MAX_ACCOUNT_LEN:
        raise ValueError(f"account digest exceeds {MAX_ACCOUNT_LEN} bytes")
    if "@" in value or any(ch.isspace() for ch in value):
        raise ValueError("account must be an opaque digest (no '@' or whitespace)")
    return value


def read_account_file(path: str) -> str:
    with open(path, "r", encoding="utf-8") as handle:
        return validate_opaque_account(handle.read())


def sha256_hex(raw: str) -> str:
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()


def is_real_number(value: Any) -> bool:
    return isinstance(value, (int, float)) and not isinstance(value, bool) and math.isfinite(value)


def is_real_int(value: Any) -> bool:
    return isinstance(value, int) and not isinstance(value, bool)


def parse_iso_utc_unix(value: Any) -> int | None:
    if not isinstance(value, str):
        return None
    text = value.strip()
    if not text:
        return None
    if text.endswith("Z") or text.endswith("z"):
        text = text[:-1] + "+00:00"
    try:
        dt = datetime.fromisoformat(text)
    except ValueError:
        return None
    if dt.tzinfo is None:
        return None
    unix = int(dt.astimezone(timezone.utc).timestamp())
    return unix if unix > 0 else None


def resolve_codex_account(result: dict[str, Any], account_file: str | None) -> str:
    if account_file is not None:
        return read_account_file(account_file)
    raw = result.get("accountId")
    if isinstance(raw, str) and raw.strip():
        return sha256_hex(raw.strip())
    raise ValueError("codex response has no accountId and no account digest file was provided")


def parse_codex_rate_limits(
    payload: dict[str, Any],
    *,
    observed_at: int,
    host: str,
    account_file: str | None = None,
) -> list[Observation]:
    """Parse a Codex `account/rateLimits/read` result (or JSON-RPC envelope)."""
    result = payload.get("result") if isinstance(payload.get("result"), dict) else payload
    if not isinstance(result, dict):
        raise ValueError("codex rate-limit payload must be a JSON object")

    account = resolve_codex_account(result, account_file)
    by_id = result.get("rateLimitsByLimitId")
    snapshots: list[tuple[str | None, dict[str, Any]]] = []
    if isinstance(by_id, dict) and by_id:
        for key in sorted(by_id.keys()):
            snap = by_id[key]
            if not isinstance(snap, dict):
                continue
            bucket = key.strip() if isinstance(key, str) else ""
            if not bucket:
                raw_id = snap.get("limitId")
                bucket = raw_id.strip() if isinstance(raw_id, str) else ""
            snapshots.append((bucket or None, snap))
    else:
        single = result.get("rateLimits")
        if isinstance(single, dict):
            raw_id = single.get("limitId")
            bucket = raw_id.strip() if isinstance(raw_id, str) else ""
            snapshots.append((bucket or None, single))

    observations: list[Observation] = []
    seen: set[tuple[str | None, int, float, int]] = set()
    for bucket, snap in snapshots:
        for slot in ("primary", "secondary"):
            window = snap.get(slot)
            if not isinstance(window, dict):
                continue
            used = window.get("usedPercent")
            duration_mins = window.get("windowDurationMins")
            resets_at = window.get("resetsAt")
            if not is_real_number(used) or float(used) < 0.0:
                continue
            if not is_real_int(duration_mins) or duration_mins <= 0:
                continue
            # Provider-specific guard: skip epoch/non-positive/unknown resets.
            if not is_real_int(resets_at) or resets_at <= 0:
                continue
            window_secs = duration_mins * 60
            used_val = float(used)
            key = (bucket, window_secs, used_val, resets_at)
            if key in seen:
                continue
            seen.add(key)
            observations.append(
                Observation(
                    provider="codex",
                    account=account,
                    window_secs=window_secs,
                    used_percent=used_val,
                    resets_at=resets_at,
                    observed_at=observed_at,
                    host=host,
                    bucket=bucket,
                )
            )
    return observations


def resolve_gemini_account(payload: dict[str, Any], account_file: str | None) -> str:
    if account_file is not None:
        return read_account_file(account_file)
    raw = payload.get("email")
    if isinstance(raw, str) and raw.strip():
        return sha256_hex(raw.strip().lower())
    raise ValueError("gemini status-line payload has no email and no account digest file was provided")


def parse_gemini_statusline(
    payload: dict[str, Any],
    *,
    observed_at: int,
    host: str,
    account_file: str | None = None,
) -> list[Observation]:
    """Parse an Antigravity CLI status-line JSON payload into Gemini observations."""
    if not isinstance(payload, dict):
        raise ValueError("gemini status-line payload must be a JSON object")
    quota = payload.get("quota")
    if not isinstance(quota, dict):
        return []
    account = resolve_gemini_account(payload, account_file)
    observations: list[Observation] = []
    for bucket in sorted(GEMINI_BUCKETS.keys()):
        entry = quota.get(bucket)
        if not isinstance(entry, dict):
            continue
        if entry.get("disabled"):
            continue
        remaining = entry.get("remaining_fraction")
        if not is_real_number(remaining):
            continue
        remaining_f = float(remaining)
        if remaining_f < 0.0 or remaining_f > 1.0:
            continue
        # Provider-specific guard: skip Unix-epoch/naive/missing resets.
        resets_at = parse_iso_utc_unix(entry.get("reset_time"))
        if resets_at is None:
            continue
        used_percent = max(0.0, round((1.0 - remaining_f) * 100.0, 6))
        observations.append(
            Observation(
                provider="gemini",
                account=account,
                window_secs=GEMINI_BUCKETS[bucket],
                used_percent=used_percent,
                resets_at=resets_at,
                observed_at=observed_at,
                host=host,
                bucket=bucket,
            )
        )
    return observations


def probe_codex_home(
    codex_home: str,
    *,
    codex_bin: str = "codex",
    timeout_secs: float = DEFAULT_PROBE_TIMEOUT_SECS,
) -> dict[str, Any]:
    """Query `codex app-server --stdio` for `account/rateLimits/read` with zero model turns."""
    home_path = os.path.expanduser(codex_home)
    if not os.path.isdir(home_path):
        raise FileNotFoundError(f"codex home does not exist: {home_path}")
    auth_path = os.path.join(home_path, "auth.json")
    if not os.path.exists(auth_path):
        raise FileNotFoundError(f"codex home is not authenticated (missing auth.json): {home_path}")

    env = dict(os.environ)
    env["CODEX_HOME"] = home_path
    proc = subprocess.Popen(
        [codex_bin, "app-server", "--stdio"],
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        env=env,
        close_fds=True,
    )
    assert proc.stdin is not None and proc.stdout is not None

    def send(message: dict[str, Any]) -> None:
        proc.stdin.write(json.dumps(message) + "\n")
        proc.stdin.flush()

    deadline = time.monotonic() + timeout_secs
    try:
        send(
            {
                "jsonrpc": "2.0",
                "id": 1,
                "method": "initialize",
                "params": {"clientInfo": {"name": "faculties-quota-collect", "version": "0.1"}},
            }
        )
        sent_read = False
        while True:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise TimeoutError(f"codex app-server timed out after {timeout_secs:.1f}s")
            ready, _, _ = select.select([proc.stdout], [], [], min(0.5, remaining))
            if not ready:
                if proc.poll() is not None:
                    raise RuntimeError(f"codex app-server exited early with code {proc.returncode}")
                continue
            line = proc.stdout.readline()
            if not line:
                raise RuntimeError("codex app-server closed stdout before responding")
            line = line.strip()
            if not line:
                continue
            try:
                message = json.loads(line)
            except json.JSONDecodeError:
                continue
            if not isinstance(message, dict):
                continue
            msg_id = message.get("id")
            if msg_id == 1 and not sent_read:
                if "error" in message:
                    raise RuntimeError("codex app-server initialize returned an error")
                sent_read = True
                send({"jsonrpc": "2.0", "method": "initialized"})
                send(
                    {
                        "jsonrpc": "2.0",
                        "id": 2,
                        "method": "account/rateLimits/read",
                        "params": {"excludeResetCreditDetails": True},
                    }
                )
            elif msg_id == 2:
                if "error" in message:
                    code = (message.get("error") or {}).get("code")
                    raise RuntimeError(f"codex account/rateLimits/read failed (rpc code={code})")
                if not isinstance(message.get("result"), dict):
                    raise RuntimeError("codex account/rateLimits/read returned no result object")
                return message["result"]
    finally:
        try:
            proc.stdin.close()
        except OSError:
            pass
        if proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def probe_gemini_home(
    gemini_home: str,
    *,
    agy_bin: str = "agy",
    timeout_secs: float = DEFAULT_PROBE_TIMEOUT_SECS,
) -> dict[str, Any]:
    """Run an isolated-HOME zero-turn PTY `agy` session to capture status-line quota JSON."""
    home_path = os.path.expanduser(gemini_home)
    token_src = os.path.join(home_path, GEMINI_TOKEN_NAME)
    if not os.path.exists(token_src):
        raise FileNotFoundError(f"gemini home missing {GEMINI_TOKEN_NAME}: {home_path}")

    resolved_agy = shutil.which(agy_bin) or os.path.expanduser(agy_bin)
    if not resolved_agy or not os.access(resolved_agy, os.X_OK):
        raise FileNotFoundError(f"agy binary not executable: {agy_bin}")

    tmp = tempfile.mkdtemp(prefix="quota-collect-agy-")
    master_fd: int | None = None
    proc: subprocess.Popen[bytes] | None = None
    try:
        cli_dir = os.path.join(tmp, ".gemini", "antigravity-cli")
        os.makedirs(cli_dir, mode=0o700, exist_ok=True)
        os.symlink(token_src, os.path.join(cli_dir, GEMINI_TOKEN_NAME))

        out_file = os.path.join(tmp, "statusline.json")
        hook_py = os.path.join(tmp, "capture.py")
        with open(hook_py, "w", encoding="utf-8") as handle:
            handle.write(
                "#!/usr/bin/env python3\n"
                "import os, sys\n"
                "data = sys.stdin.read()\n"
                f"tmp = {out_file!r} + '.tmp.' + str(os.getpid())\n"
                "with open(tmp, 'w', encoding='utf-8') as out:\n"
                "    out.write(data)\n"
                f"os.replace(tmp, {out_file!r})\n"
                "print('')\n"
            )
        os.chmod(hook_py, 0o700)

        settings_file = os.path.join(tmp, "settings.json")
        with open(settings_file, "w", encoding="utf-8") as handle:
            json.dump(
                {
                    "trustedWorkspaces": [tmp],
                    "statusLine": {"type": "command", "command": hook_py},
                },
                handle,
            )

        master_fd, slave_fd = pty.openpty()
        env = dict(os.environ)
        env["HOME"] = tmp
        env["TERM"] = "xterm-256color"
        try:
            proc = subprocess.Popen(
                [resolved_agy, "--settings", settings_file],
                stdin=slave_fd,
                stdout=slave_fd,
                stderr=slave_fd,
                cwd=tmp,
                env=env,
                close_fds=True,
                start_new_session=True,
            )
        finally:
            os.close(slave_fd)

        deadline = time.monotonic() + timeout_secs
        fallback_payload: dict[str, Any] | None = None
        while time.monotonic() < deadline:
            ready, _, _ = select.select([master_fd], [], [], 0.2)
            if ready:
                try:
                    os.read(master_fd, 4096)
                except OSError:
                    pass
            if os.path.exists(out_file):
                try:
                    with open(out_file, "r", encoding="utf-8") as handle:
                        data = json.load(handle)
                    if isinstance(data, dict) and isinstance(data.get("quota"), dict) and data["quota"]:
                        fallback_payload = data
                        if any(bucket in data["quota"] for bucket in GEMINI_BUCKETS):
                            return data
                except (OSError, ValueError):
                    pass
            if proc.poll() is not None:
                if fallback_payload is not None:
                    return fallback_payload
                break
        if fallback_payload is not None:
            return fallback_payload
        raise TimeoutError(f"agy status-line probe timed out after {timeout_secs:.1f}s without quota payload")
    finally:
        if proc is not None and proc.poll() is None:
            proc.terminate()
            try:
                proc.wait(timeout=3)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()
        if master_fd is not None:
            try:
                os.close(master_fd)
            except OSError:
                pass
        shutil.rmtree(tmp, ignore_errors=True)


def build_record_command(
    obs: Observation,
    *,
    quota_bin: str,
    pile: str | None = None,
    key: str | None = None,
    erlkonig_bin: str | None = None,
    erlkonig_url: str | None = None,
    erlkonig_data_dir: str | None = None,
    erlkonig_workspace: str | None = None,
) -> list[str]:
    if erlkonig_url:
        if not erlkonig_data_dir or not erlkonig_workspace:
            raise ValueError(
                "--erlkonig-url requires both --erlkonig-data-dir and --erlkonig-workspace"
            )
        payload: dict[str, Any] = {
            "provider": obs.provider,
            "account": obs.account,
            "window_secs": obs.window_secs,
            "used": obs.used_percent,
            "resets_at": obs.resets_at,
            "observed_at": obs.observed_at,
            "host": obs.host,
        }
        if obs.bucket is not None:
            payload["bucket"] = obs.bucket
        return [
            erlkonig_bin or default_erlkonig_bin(),
            "call",
            "quota_record",
            "--data-dir",
            erlkonig_data_dir,
            "--url",
            erlkonig_url,
            "--workspace",
            erlkonig_workspace,
            "--json",
            json.dumps(payload, separators=(",", ":"), sort_keys=True),
        ]
    cmd = [quota_bin]
    if pile:
        cmd.extend(["--pile", pile])
    if key:
        cmd.extend(["--key", key])
    cmd.extend(
        [
            "record",
            "--provider",
            obs.provider,
            "--account",
            obs.account,
            "--window-secs",
            str(obs.window_secs),
            "--used",
            repr(obs.used_percent),
            "--resets-at",
            str(obs.resets_at),
            "--observed-at",
            str(obs.observed_at),
            "--host",
            obs.host,
        ]
    )
    if obs.bucket is not None:
        cmd.extend(["--bucket", obs.bucket])
    return cmd


def _state_paths(state_dir: str, provider: str, account: str, host: str) -> tuple[str, str]:
    safe_acct = sha256_hex(account)[:24]
    stamp = os.path.join(state_dir, f"{provider}-recorded-{host}-{safe_acct}.json")
    return stamp, stamp + ".lock"


def dedupe_key(observations: Sequence[Observation]) -> list[list[Any]]:
    return sorted((obs.dedupe_tuple() for obs in observations), key=lambda item: (item[0] or "", item[1]))


def should_skip_by_state(
    state_dir: str | None,
    provider: str,
    account: str,
    host: str,
    key: list[list[Any]],
    now: int,
    refresh_secs: int,
) -> bool:
    if not state_dir:
        return False
    stamp, _ = _state_paths(state_dir, provider, account, host)
    try:
        with open(stamp, "r", encoding="utf-8") as handle:
            last = json.load(handle)
    except (OSError, ValueError):
        return False
    return last.get("key") == key and (now - int(last.get("at", 0))) < refresh_secs


def write_state(
    state_dir: str | None,
    provider: str,
    account: str,
    host: str,
    key: list[list[Any]],
    now: int,
) -> None:
    if not state_dir:
        return
    os.makedirs(state_dir, exist_ok=True)
    stamp, _ = _state_paths(state_dir, provider, account, host)
    tmp = f"{stamp}.tmp.{os.getpid()}"
    with open(tmp, "w", encoding="utf-8") as handle:
        json.dump({"key": key, "at": now}, handle)
    os.replace(tmp, stamp)


def record_observations(
    observations: Sequence[Observation],
    *,
    quota_bin: str,
    pile: str | None = None,
    key: str | None = None,
    erlkonig_bin: str | None = None,
    erlkonig_url: str | None = None,
    erlkonig_data_dir: str | None = None,
    erlkonig_workspace: str | None = None,
    state_dir: str | None = None,
    refresh_secs: int = DEFAULT_REFRESH_SECS,
    dry_run: bool = False,
) -> tuple[int, int, int, list[str]]:
    """Record observations per `(provider, account, host)` group via `quota record`.

    Failures are isolated per observation and per account group: a failing write
    withholds that account group's dedupe stamp so the next sample retries it,
    while allowing all other observations and independent accounts to proceed
    and keeping `(recorded, skipped, failed, errors)` exact.
    """
    if not observations:
        return (0, 0, 0, [])

    by_group: dict[tuple[str, str, str], list[Observation]] = {}
    for obs in observations:
        by_group.setdefault((obs.provider, obs.account, obs.host), []).append(obs)

    recorded = 0
    skipped = 0
    failed = 0
    errors: list[str] = []

    for (provider, account, host), group in sorted(by_group.items()):
        dkey = dedupe_key(group)
        now = max(obs.observed_at for obs in group)
        lock_handle = None
        try:
            if state_dir:
                os.makedirs(state_dir, exist_ok=True)
                _, lock_path = _state_paths(state_dir, provider, account, host)
                lock_handle = open(lock_path, "a", encoding="utf-8")
                fcntl.flock(lock_handle, fcntl.LOCK_EX)

            if should_skip_by_state(state_dir, provider, account, host, dkey, now, refresh_secs):
                skipped += len(group)
                continue

            group_failed = 0
            for obs in group:
                if dry_run:
                    recorded += 1
                    continue
                cmd = build_record_command(
                    obs,
                    quota_bin=quota_bin,
                    pile=pile,
                    key=key,
                    erlkonig_bin=erlkonig_bin,
                    erlkonig_url=erlkonig_url,
                    erlkonig_data_dir=erlkonig_data_dir,
                    erlkonig_workspace=erlkonig_workspace,
                )
                try:
                    proc = subprocess.run(
                        cmd,
                        stdin=subprocess.DEVNULL,
                        capture_output=True,
                        text=True,
                    )
                except OSError as exc:
                    group_failed += 1
                    failed += 1
                    bucket_desc = obs.bucket or "no-bucket"
                    errors.append(
                        f"{provider} acct {account[:12]}... {bucket_desc} ({obs.window_secs}s): "
                        f"failed to launch quota record: {exc}"
                    )
                    continue
                if proc.returncode != 0:
                    group_failed += 1
                    failed += 1
                    bucket_desc = obs.bucket or "no-bucket"
                    stderr = (proc.stderr or proc.stdout or "").strip()
                    errors.append(
                        f"{provider} acct {account[:12]}... {bucket_desc} ({obs.window_secs}s): "
                        f"quota record exited {proc.returncode}: {stderr}"
                    )
                    continue
                recorded += 1

            # Update dedupe stamp only after every observation in this account
            # group recorded cleanly, so partial failures are always retried.
            if not dry_run and group_failed == 0:
                write_state(state_dir, provider, account, host, dkey, now)
        except OSError as exc:
            failed += len(group)
            errors.append(f"{provider} acct {account[:12]}...: state/lock error: {exc}")
        finally:
            if lock_handle is not None:
                lock_handle.close()

    return (recorded, skipped, failed, errors)


def parse_target_spec(spec: str) -> tuple[str, str | None]:
    """Parse `PATH` or `PATH=ACCOUNT_FILE`."""
    if "=" in spec:
        target, acct = spec.split("=", 1)
        return (target, acct or None)
    return (spec, None)


def default_quota_bin() -> str:
    return shutil.which("quota") or os.path.expanduser("~/.local/bin/quota")


def default_erlkonig_bin() -> str:
    return shutil.which("erlkonig") or os.path.expanduser("~/.local/bin/erlkonig")


def load_json_input(path: str) -> dict[str, Any]:
    if path == "-":
        data = json.load(sys.stdin)
    else:
        with open(path, "r", encoding="utf-8") as handle:
            data = json.load(handle)
    if not isinstance(data, dict):
        raise ValueError("input JSON must be an object")
    return data


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Sample Codex and Gemini provider quota observations via `quota record`."
    )
    parser.add_argument(
        "--codex-home",
        action="append",
        default=[],
        help="Authenticated Codex home (repeatable; optional PATH=ACCOUNT_FILE)",
    )
    parser.add_argument(
        "--gemini-home",
        action="append",
        default=[],
        help="Authenticated Antigravity CLI dir containing antigravity-oauth-token (repeatable; optional PATH=ACCOUNT_FILE)",
    )
    parser.add_argument(
        "--codex-input",
        action="append",
        default=[],
        help="Read captured Codex rate-limit JSON from FILE (repeatable; optional FILE=ACCOUNT_FILE)",
    )
    parser.add_argument(
        "--gemini-input",
        action="append",
        default=[],
        help="Read captured Gemini status-line JSON from FILE (repeatable; optional FILE=ACCOUNT_FILE)",
    )
    parser.add_argument("--quota-bin", default=default_quota_bin(), help="Path to `quota` binary")
    parser.add_argument("--pile", default=None, help="Explicit --pile path (default: $PILE)")
    parser.add_argument("--key", default=None, help="Explicit --key path (default: $TRIBLESPACE_KEY)")
    parser.add_argument(
        "--erlkonig-bin",
        default=default_erlkonig_bin(),
        help="Path to `erlkonig` binary when recording via a running owner",
    )
    parser.add_argument(
        "--erlkonig-url",
        default=None,
        help="Record through a running Erlkonig owner MCP URL (zero separate pile open)",
    )
    parser.add_argument(
        "--erlkonig-data-dir",
        default=None,
        help="Owner --data-dir holding mcp.token when --erlkonig-url is set",
    )
    parser.add_argument(
        "--erlkonig-workspace",
        default=None,
        help="Explicit workspace selector when --erlkonig-url is set",
    )
    parser.add_argument("--host", default=short_host(), help="Observing short host name")
    parser.add_argument("--observed-at", type=int, default=None, help="Explicit unix timestamp")
    parser.add_argument(
        "--state-dir",
        default=None,
        help="Optional state directory for dedupe + hourly refresh stamps",
    )
    parser.add_argument(
        "--refresh-secs",
        type=int,
        default=DEFAULT_REFRESH_SECS,
        help="Hourly refresh interval when --state-dir is enabled",
    )
    parser.add_argument("--codex-bin", default="codex", help="Path to `codex` binary")
    parser.add_argument("--agy-bin", default="agy", help="Path to `agy` binary")
    parser.add_argument("--timeout", type=float, default=DEFAULT_PROBE_TIMEOUT_SECS)
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print redacted parsed observations as JSON without writing to the pile",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    if not (args.codex_home or args.gemini_home or args.codex_input or args.gemini_input):
        parser.error("provide at least one --codex-home, --gemini-home, --codex-input, or --gemini-input")
    if args.erlkonig_url and not (args.erlkonig_data_dir and args.erlkonig_workspace):
        parser.error("--erlkonig-url requires --erlkonig-data-dir and --erlkonig-workspace")

    now = args.observed_at if args.observed_at is not None else int(time.time())
    observations: list[Observation] = []
    errors: list[str] = []

    for spec in args.codex_home:
        home, acct = parse_target_spec(spec)
        try:
            result = probe_codex_home(home, codex_bin=args.codex_bin, timeout_secs=args.timeout)
            observations.extend(
                parse_codex_rate_limits(result, observed_at=now, host=args.host, account_file=acct)
            )
        except Exception as exc:
            errors.append(f"codex ({home}): {exc}")

    for spec in args.codex_input:
        path, acct = parse_target_spec(spec)
        try:
            payload = load_json_input(path)
            observations.extend(
                parse_codex_rate_limits(payload, observed_at=now, host=args.host, account_file=acct)
            )
        except Exception as exc:
            errors.append(f"codex ({path}): {exc}")

    for spec in args.gemini_home:
        home, acct = parse_target_spec(spec)
        try:
            payload = probe_gemini_home(home, agy_bin=args.agy_bin, timeout_secs=args.timeout)
            observations.extend(
                parse_gemini_statusline(payload, observed_at=now, host=args.host, account_file=acct)
            )
        except Exception as exc:
            errors.append(f"gemini ({home}): {exc}")

    for spec in args.gemini_input:
        path, acct = parse_target_spec(spec)
        try:
            payload = load_json_input(path)
            observations.extend(
                parse_gemini_statusline(payload, observed_at=now, host=args.host, account_file=acct)
            )
        except Exception as exc:
            errors.append(f"gemini ({path}): {exc}")

    recorded, skipped, failed, write_errors = record_observations(
        observations,
        quota_bin=args.quota_bin,
        pile=args.pile,
        key=args.key,
        erlkonig_bin=args.erlkonig_bin,
        erlkonig_url=args.erlkonig_url,
        erlkonig_data_dir=args.erlkonig_data_dir,
        erlkonig_workspace=args.erlkonig_workspace,
        state_dir=args.state_dir,
        refresh_secs=args.refresh_secs,
        dry_run=args.dry_run,
    )
    errors.extend(write_errors)

    if args.dry_run:
        print(json.dumps([obs.to_public_dict() for obs in observations], indent=2))
    else:
        print(
            f"quota-collect: {len(observations)} observation(s) parsed, "
            f"{recorded} recorded, {skipped} skipped, {failed} failed"
        )
    for err in errors:
        print(f"quota-collect error: {err}", file=sys.stderr)
    return 1 if errors else 0


if __name__ == "__main__":
    raise SystemExit(main())
