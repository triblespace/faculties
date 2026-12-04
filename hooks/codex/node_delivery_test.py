"""Offline cross-process provider tests against the specified pinned host modules."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import fcntl
import hashlib
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import unittest
import uuid

import node_delivery as provider
from orient_deliver_test import Server

MODULE = Path(provider.__file__).resolve()
REPORT = "Prepared news\nα β 日本語\n"
ARGS = None


def write(path, obj):
    path.write_text(json.dumps(obj))
    path.chmod(0o600)


class ProviderTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(dir="/tmp")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.state = self.root / "state"
        self.state.mkdir(mode=0o700)
        self.socket = self.root / "socket"
        self.addr = {k: uuid.uuid4().hex for k in ("delivery", "binding", "workspace", "persona")}
        self.addr.update(conversation=str(uuid.uuid4()), run=None)
        self.profile = dict(host=ARGS.host, direct_binding=str(ARGS.wrapper.resolve()),
                            adapter=str(ARGS.adapter.resolve()), socket=str(self.socket),
                            binding=str(self.root / "legacy.json"), codex_home=str(self.root / "codex"),
                            state_dir=str(self.state), pause_marker=[str(self.root / "host-paused")])
        if ARGS.host == "stars":
            self.profile["mute"] = str(self.root / "mute")
        self.p = {k: self.addr[k] for k in ("workspace", "persona")}
        self.p.update(provider="codex-app-server", pause_files=[str(self.root / "paused")],
                      expected_signer="00" * 32, receipt_root="01" * 32, owner_dir=str(self.root),
                      adapter=str(MODULE))
        self.grant = {k: self.addr[k] for k in ("binding", "workspace", "persona", "run", "conversation")}
        write(self.root / "codex-profile.json", self.profile)
        write(self.root / "delivery-policy.json", self.p)
        self.grant.update(credential_digest=None, policy_sha256=hashlib.sha256(
            (self.root / "delivery-policy.json").read_bytes()).hexdigest())
        write(self.root / "delivery-grant.json", self.grant)
        write(self.root / "legacy.json", {"thread": self.addr["conversation"]})
        self.entry = self.state / ("delivery-" + self.addr["delivery"] + ".json")
        self.guard = self.state / (hashlib.sha256(self.addr["conversation"].encode()).hexdigest() + ".json")

    def invoke(self, action="deliver", addr=None, report=REPORT, crash=None):
        request = dict(self.addr if addr is None else addr)
        if action == "deliver":
            request["report"] = report
        script = MODULE if not crash else Path(__file__).resolve()
        cmd = [sys.executable, "-B", str(script)]
        if crash:
            cmd += ["crash", crash]
        cmd += [action, "--data-dir", str(self.root)]
        done = subprocess.run(cmd, input=json.dumps(request), text=True, capture_output=True, timeout=30)
        if crash:
            self.assertEqual(done.returncode, 42, done.stderr)
            return
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertNotIn(REPORT.splitlines()[1], done.stderr + done.stdout)
        result = json.loads(done.stdout)
        self.assertEqual((result["delivery"], result["binding"]), (request["delivery"], request["binding"]))
        return result

    @contextmanager
    def peer(self, case="active", on_offer=None):
        target = self.addr["conversation"]
        home = self.profile["codex_home"]
        class Peer(Server):
            def result(self, method, request):
                if method in ("thread/read", "turn/start"):
                    assert request["params"]["threadId"] == target
                    if method == "turn/start":
                        assert request["params"]["input"] == [{"type": "text", "text": REPORT}]
                        if on_offer:
                            on_offer()
                    request = {**request, "params": {**request["params"], "threadId": "owner"}}
                answer = super().result(method, request)
                if method == "initialize":
                    answer["codexHome"] = home
                if method == "thread/loaded/list":
                    answer["data"] = [target if item == "owner" else item for item in answer["data"]]
                if method == "thread/read" and answer["thread"]["id"] == "owner":
                    answer["thread"]["id"] = target
                return answer
        self.socket.unlink(missing_ok=True)
        server = Peer(self.socket, case, user_agent="codex/0.171.0")
        try:
            yield server
        finally:
            server.finish()

    def test_receipt_survives_restart_and_later_native_turn(self):
        with self.peer():
            ack = self.invoke()
        self.assertEqual(ack["status"], "accepted")
        self.assertEqual(ack["turn"], "turn-1")
        write(self.guard, {"thread": self.addr["conversation"], "status": "accepted", "turn": "later"})
        self.assertEqual(self.invoke("lookup"), ack)
        self.assertEqual(self.invoke(), ack)
        self.assertEqual(self.invoke(report=REPORT + "different")["status"], "refused")
        self.assertNotIn("Prepared news", self.entry.read_text() + self.guard.read_text())

    def test_crash_after_durable_ack_before_legacy_settle(self):
        with self.peer():
            self.invoke(crash="accepted")
        self.assertEqual(json.loads(self.guard.read_text())["status"], "unknown")
        self.assertEqual(self.invoke("lookup")["turn"], "turn-1")
        self.assertEqual(json.loads(self.guard.read_text())["status"], "accepted")

    def test_crash_in_preflight_and_before_native_write(self):
        self.invoke(crash="preflight")
        self.assertEqual(self.invoke("lookup")["status"], "not_submitted")
        self.assertFalse(self.guard.exists())
        with self.peer() as peer:
            self.invoke(crash="unknown")
        self.assertFalse(any(r.get("method") == "turn/start" for r in peer.requests))
        self.assertEqual(self.invoke("lookup")["status"], "held")
        self.assertEqual(self.invoke()["status"], "held")

    def test_preflight_refusal_distinct_from_unknown(self):
        with self.peer("wrong_thread") as peer:
            self.assertEqual(self.invoke()["status"], "refused")
        self.assertFalse(any(r.get("method") == "turn/start" for r in peer.requests))
        self.assertFalse(self.guard.exists())
        self.assertEqual(self.invoke("lookup")["status"], "refused")
        self.assertEqual(json.loads(self.entry.read_text())["status"], "preflight_refused")

    def test_claimed_only_and_positive_pre_send_proof(self):
        self.assertEqual(self.invoke("lookup")["status"], "held")
        self.assertFalse(self.entry.exists())
        with self.peer("not_loaded") as peer:
            self.assertEqual(self.invoke()["status"], "not_submitted")
        self.assertFalse(any(r.get("method") == "turn/start" for r in peer.requests))
        self.assertEqual(self.invoke("lookup")["status"], "not_submitted")
        with self.peer():
            self.assertEqual(self.invoke()["status"], "accepted")

    def test_ambiguous_dispatch_blocks_legacy_and_later_node_sends(self):
        with self.peer("wrong_id"):
            self.assertEqual(self.invoke()["status"], "held")
        self.assertEqual(self.invoke("lookup")["status"], "held")
        self.assertEqual(self.invoke()["status"], "held")
        addr = {**self.addr, "delivery": uuid.uuid4().hex}
        self.assertEqual(self.invoke(addr=addr)["status"], "refused")
        self.assertEqual(json.loads(self.guard.read_text())["status"], "unknown")

    def test_rejection_does_not_confirm_or_retry(self):
        with self.peer("rejected"):
            self.assertEqual(self.invoke()["status"], "refused")
        self.assertEqual(self.invoke("lookup")["status"], "refused")
        self.assertEqual(self.invoke()["status"], "refused")

    def test_current_grant_route_and_privacy(self):
        for key in ("workspace", "persona", "binding", "run", "conversation"):
            with self.subTest(key=key):
                addr = {**self.addr, key: str(uuid.uuid4()) if key == "conversation" else uuid.uuid4().hex}
                self.assertEqual(self.invoke(addr=addr)["status"], "refused")
        for marker in ("paused", "host-paused"):
            (self.root / marker).symlink_to(self.root / "absent")
            self.assertEqual(self.invoke()["status"], "refused")
            (self.root / marker).unlink()
        write(self.root / "legacy.json", {"thread": str(uuid.uuid4())})
        self.assertEqual(self.invoke()["status"], "refused")
        self.assertFalse(self.entry.exists())
        write(self.root / "legacy.json", {"thread": self.addr["conversation"]})
        self.addr["run"] = uuid.uuid4().hex
        write(self.root / "delivery-grant.json", {**self.grant, "run": self.addr["run"]})
        with self.peer():
            self.assertEqual(self.invoke()["status"], "accepted")
        write(self.root / "delivery-grant.json", {**self.grant, "run": self.addr["run"], "binding": uuid.uuid4().hex})
        self.assertEqual(self.invoke("lookup")["status"], "refused")
        (self.root / "delivery-grant.json").unlink()
        self.assertEqual(self.invoke("lookup")["status"], "refused")

    def test_provider_and_exact_policy_sha256(self):
        for delta in [{"credential_digest": "ab" * 32}, {"workspace": uuid.uuid4().hex},
                      {"persona": uuid.uuid4().hex}, {"policy_sha256": "00" * 32}]:
            write(self.root / "delivery-grant.json", {**self.grant, **delta})
            self.assertEqual(self.invoke()["status"], "refused")
        write(self.root / "delivery-grant.json", self.grant)
        with (self.root / "delivery-policy.json").open("a") as out:
            out.write(" ")
        self.assertEqual(self.invoke()["status"], "refused")
        self.assertFalse(self.entry.exists())

    def test_optional_trusted_habit_root_is_bound_to_exact_policy(self):
        with self.peer():
            ack = self.invoke()
        self.assertEqual(ack["status"], "accepted")
        policy = self.root / "delivery-policy.json"
        grant = self.root / "delivery-grant.json"
        write(policy, {**self.p, "trusted_habit_root": "ab" * 32})
        self.assertEqual(self.invoke("lookup")["status"], "refused")
        write(grant, {**self.grant, "policy_sha256": hashlib.sha256(policy.read_bytes()).hexdigest()})
        self.assertEqual(self.invoke("lookup"), ack)
        for value in (None, 42, False, "", "ab" * 31, "ab" * 33, "AB" * 32, "zz" * 32):
            with self.subTest(value=value):
                write(policy, {**self.p, "trusted_habit_root": value})
                write(grant, {**self.grant, "policy_sha256": hashlib.sha256(policy.read_bytes()).hexdigest()})
                self.assertEqual(self.invoke("lookup")["status"], "refused")
        for changed in ({**self.p, "trusted_habit_roots": []},
                        {k: v for k, v in self.p.items() if k != "receipt_root"}):
            write(policy, changed)
            write(grant, {**self.grant, "policy_sha256": hashlib.sha256(policy.read_bytes()).hexdigest()})
            self.assertEqual(self.invoke("lookup")["status"], "refused")

    def test_corrupt_state_and_unresolved_legacy_block_before_socket(self):
        write(self.entry, None)
        self.assertEqual(self.invoke()["status"], "refused")
        self.assertEqual(self.invoke("lookup")["status"], "refused")
        self.entry.unlink()
        write(self.guard, {"thread": self.addr["conversation"], "status": "unknown"})
        self.assertEqual(self.invoke()["status"], "refused")
        self.assertFalse(self.entry.exists())

    def test_two_callers_and_grant_rotation_during_start(self):
        in_start = threading.Event()
        release = threading.Event()
        def pause():
            in_start.set()
            assert release.wait(5)
        with self.peer(on_offer=pause) as peer, ThreadPoolExecutor(max_workers=2) as pool:
            first = pool.submit(self.invoke)
            try:
                self.assertTrue(in_start.wait(5))
                second = pool.submit(self.invoke)
                for lock in [self.root / "delivery-grant.lock", self.root / "legacy.lock",
                             self.guard.with_suffix(".lock")]:
                    with lock.open("r+") as stream, self.assertRaises(BlockingIOError):
                        fcntl.flock(stream, fcntl.LOCK_EX | fcntl.LOCK_NB)
            finally:
                release.set()
            self.assertEqual(first.result()["turn"], "turn-1")
            self.assertEqual(second.result(), first.result())
        self.assertEqual(sum(r.get("method") == "turn/start" for r in peer.requests), 1)


if __name__ == "__main__":
    if sys.argv[1:2] == ["crash"]:
        point = sys.argv[2]
        del sys.argv[1:3]
        host_profile = provider.host_profile
        def fail_after_ack(directory):
            wrapper, config, adapter = host_profile(directory)
            save = adapter.save_state
            def crash(path, state):
                if point == "accepted" and "thread" in state and state["status"] == point:
                    os._exit(42)
                save(path, state)
                if point in ("preflight", "unknown") and "address" in state and state["status"] == point:
                    os._exit(42)
            adapter.save_state = crash
            return wrapper, config, adapter
        provider.host_profile = fail_after_ack
        sys.exit(provider.main())
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("host", choices=provider.WRAPPERS)
    p.add_argument("wrapper", type=Path)
    p.add_argument("adapter", type=Path)
    ARGS = p.parse_args()
    unittest.main(argv=[sys.argv[0]], verbosity=2)
