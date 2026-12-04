#!/usr/bin/env python3
"""Claimed Orient news -> one previously authorized Codex thread, or receipt lookup."""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import stat
import sys
import time
import types

# These deployed wrappers also pin the exact bytes of their transport modules.
WRAPPERS = {
    "mac": "dca231c2f4885d47dd7d8fe9ee978c756d4aa1d305b27cbe79b90d0916789a97",
    "stars": "f198ca033683e0b3500a35cd7eff8d232d51f28762ae0c38482135d49929dd38",
}
MAX_REPORT = 2 * 1024 * 1024
ADDRESS = {"delivery", "binding", "workspace", "persona", "run", "conversation"}


def require(condition):
    if not condition:
        raise ValueError("invalid delivery input or local authority")


def unique(pairs):
    result = {}
    for key, value in pairs:
        require(key not in result)
        result[key] = value
    return result


def private(path, directory=False):
    mode = path.lstat()
    kind = stat.S_ISDIR if directory else stat.S_ISREG
    require(kind(mode.st_mode) and mode.st_uid == os.geteuid() and not mode.st_mode & 0o077)


def private_bytes(path):
    private(path)
    with path.open("rb") as stream:
        raw = stream.read(32769)
    require(len(raw) <= 32768)
    return raw


def parse(raw):
    obj = json.loads(raw, object_pairs_hook=unique)
    require(isinstance(obj, dict))
    return obj


def read(path):
    return parse(private_bytes(path))


def abs_path(value):
    require(isinstance(value, str) and Path(value).is_absolute())
    return Path(value)


def host_profile(directory):
    p = read(directory / "codex-profile.json")
    host = p["host"]
    keys = {"host", "direct_binding", "adapter", "binding", "socket", "codex_home",
            "state_dir", "pause_marker"}
    require(set(p) == (keys | {"mute"} if host == "stars" else keys))
    path = abs_path(p["direct_binding"])
    require(stat.S_ISREG(path.lstat().st_mode))
    raw = path.read_bytes()
    require(hashlib.sha256(raw).hexdigest() == WRAPPERS[host])
    wrapper = types.ModuleType("direct_binding")
    exec(compile(raw, str(path), "exec"), wrapper.__dict__)
    c = wrapper.profile(host)
    for name in ("adapter", "binding", "socket", "codex_home", "state_dir"):
        value = abs_path(p[name])
        c[name] = value if name in ("adapter", "binding") else str(value)
    require(isinstance(p["pause_marker"], list) and p["pause_marker"])
    c["pause_marker"] = [str(abs_path(marker)) for marker in p["pause_marker"]]
    if host == "stars":
        c["mute"] = abs_path(p["mute"])
    return wrapper, c, wrapper.load_adapter(c)


def current(directory, addr, c, wrapper, adapter):
    # The node validates signer, receipt route and live workspace. While
    # holding the issuer's grant lock, verify the policy bytes and launch tuple.
    policy_bytes = private_bytes(directory / "delivery-policy.json")
    policy = parse(policy_bytes)
    grant = read(directory / "delivery-grant.json")
    required = {"provider", "expected_signer", "workspace", "persona",
                "receipt_root", "owner_dir", "pause_files", "adapter"}
    require(set(policy) in (required, required | {"trusted_habit_root"}))
    if "trusted_habit_root" in policy:
        root = policy["trusted_habit_root"]
        require(isinstance(root, str) and re.fullmatch("[0-9a-f]{64}", root))
    require(set(grant) == {"policy_sha256", "binding", "workspace", "persona", "run",
                           "conversation", "credential_digest"})
    require(policy["provider"] == "codex-app-server" and
            abs_path(policy["adapter"]).samefile(Path(__file__)))
    require(grant["credential_digest"] is None and
            grant["policy_sha256"] == hashlib.sha256(policy_bytes).hexdigest())
    require(all(addr[k] == policy[k] for k in ("workspace", "persona")))
    require(all(addr[k] == grant[k] for k in ("binding", "workspace", "persona", "conversation", "run")))
    require(isinstance(policy["pause_files"], list))
    require(all(not os.path.lexists(abs_path(p)) for p in policy["pause_files"]))
    require(wrapper.read_binding(c, adapter)["thread"] == addr["conversation"])
    adapter.not_paused(wrapper.arguments(c, addr["conversation"]))


def receipt(status, **extra):
    return {"status": status, **extra}


def dispatch(directory, action, request, deadline):
    require(isinstance(request, dict) and request.keys() ==
            (ADDRESS if action == "lookup" else ADDRESS | {"report"}))
    addr = {k: request[k] for k in ADDRESS}
    for key in ("delivery", "binding", "workspace", "persona", "run"):
        if key == "run" and addr[key] is None:
            continue
        require(isinstance(addr[key], str) and re.fullmatch("[0-9a-f]{32}", addr[key]))
    report = request.get("report")
    digest = None
    if action == "deliver":
        require(isinstance(report, str) and 0 < len(report.encode()) <= MAX_REPORT)
        digest = hashlib.sha256(report.encode()).hexdigest()
    private(directory, directory=True)
    wrapper, c, adapter = host_profile(directory)
    thread = wrapper.thread_id(addr["conversation"])
    state = Path(c["state_dir"])
    private(state, directory=True)
    thread_key = hashlib.sha256(thread.encode()).hexdigest()
    legacy = state / (thread_key + ".json")
    entry = state / ("delivery-" + addr["delivery"] + ".json")
    # Same grant, route and native thread exclusion as their respective writers.
    # The ID lock also serializes collisions across distinct native threads.
    with (wrapper.lock(directory / "delivery-grant.lock", deadline, shared=True),
          wrapper.lock(c["binding"].with_suffix(".lock"), deadline, shared=True),
          wrapper.lock(entry.with_suffix(".lock"), deadline),
          wrapper.lock(legacy.with_suffix(".lock"), deadline)):
        def authorized():
            current(directory, addr, c, wrapper, adapter)
        authorized()
        previous = read(entry) if os.path.lexists(entry) else None
        if previous is not None:
            require(previous["address"] == addr and
                    (digest is None or digest == previous["sha256"]))
            require(re.fullmatch("[0-9a-f]{64}", previous["sha256"]) and
                    re.fullmatch("[0-9a-f]{32}", previous["attempt"]))
            if previous["status"] == "accepted":
                require(isinstance(previous["turn"], str) and previous["turn"])
            if previous["status"] in ("accepted", "rejected"):
                # If we crashed between retaining the ACK and settling the
                # legacy guard, finish only that same exact pending attempt.
                guard = read(legacy) if os.path.lexists(legacy) else None
                if (guard and guard.get("status") == "unknown" and
                        guard.get("attempt") == previous["attempt"] and
                        guard.get("delivery") == addr["delivery"] and
                        guard.get("thread") == thread and guard.get("sha256") == previous["sha256"]):
                    guard["status"] = previous["status"]
                    if previous["status"] == "accepted":
                        guard["turn"] = previous["turn"]
                    adapter.save_state(legacy, guard)
                if previous["status"] == "accepted":
                    return receipt("accepted", turn=previous["turn"])
                return receipt("refused")
            if previous["status"] == "preflight_refused":
                return receipt("refused")
            if previous["status"] not in ("preflight", "not_submitted"):
                return receipt("held")
        if action == "lookup":
            return receipt("not_submitted" if previous else "held")

        # Existing unknown legacy writes must also block new node deliveries.
        wrapper.settled(c, adapter, thread)
        if c.get("mute") and c["mute"].is_file() and wrapper.muted(report):
            return receipt("refused")
        args = wrapper.arguments(c, thread)
        record = {"address": addr, "sha256": digest, "attempt": os.urandom(16).hex()}
        # A crash while connecting/probing has durable proof that this attempt
        # had not reached turn/start. Ordinary preflight refusals are terminal.
        adapter.save_state(entry, dict(record, status="preflight"))
        with ExitStack() as stack:
            try:
                transport = adapter.WebSocket(args.socket, deadline)
                stack.callback(transport.close)
                rpc = adapter.Rpc(transport)
                adapter.check_owner(rpc, args)
                authorized()
            except adapter.KnownNotSubmitted:
                authorized()
                adapter.save_state(entry, dict(record, status="not_submitted"))
                return receipt("not_submitted")
            except Exception:
                adapter.save_state(entry, dict(record, status="preflight_refused"))
                return receipt("refused")
            guard = {"thread": thread, "delivery": addr["delivery"], "sha256": digest,
                     "attempt": record["attempt"], "time": time.time(), "status": "unknown"}
            # Both durable writes precede turn/start. Until the matching ACK is
            # durable, a crash at any following instruction can only hold.
            adapter.save_state(entry, dict(record, status="unknown"))
            adapter.save_state(legacy, guard)
            authorized()
            try:
                result = rpc.call("turn/start", {"threadId": thread,
                                  "input": [{"type": "text", "text": report}]})
            except adapter.Rejected as error:
                if error.code not in (-32600, -32601, -32602):
                    return receipt("held")
                adapter.save_state(entry, dict(record, status="rejected"))
                adapter.save_state(legacy, dict(guard, status="rejected"))
                return receipt("refused")
            except (adapter.Failure, OSError, TypeError, ValueError):
                return receipt("held")
            turn = result.get("turn")
            if (not isinstance(turn, dict) or not isinstance(turn.get("id"), str) or
                    not turn["id"] or turn.get("status") != "inProgress" or turn.get("error") is not None):
                return receipt("held")
            accepted = receipt("accepted", turn=turn["id"])
            adapter.save_state(entry, {**record, **accepted})
            adapter.save_state(legacy, {**guard, **accepted})
            return accepted


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("deliver", "lookup"))
    parser.add_argument("--data-dir", type=Path, required=True)
    args = parser.parse_args()
    response = {}
    try:
        # UTF-8 bytes may be escaped by a JSON encoder as six ASCII bytes each.
        limit = 6 * MAX_REPORT + 8192
        data = sys.stdin.buffer.read(limit + 1)
        require(len(data) <= limit and args.data_dir.is_absolute())
        request = json.loads(data.decode("utf8"), object_pairs_hook=unique)
        for key in ("delivery", "binding"):
            require(isinstance(request[key], str) and re.fullmatch("[0-9a-f]{32}", request[key]))
            response[key] = request[key]
        response.update(dispatch(args.data_dir, args.action, request, time.monotonic() + 24))
    except Exception:
        # Diagnostics from parsers, file paths and server exceptions may carry
        # report or credential data. No exception can authorize replay.
        if len(response) != 2:
            return 1
        response = {**response, **receipt("refused")}
    print(json.dumps(response, ensure_ascii=True))
    return 0


if __name__ == "__main__":
    sys.exit(main())
