#!/usr/bin/env python3
"""Scoped unit and disposable-pile end-to-end tests for scripts/quota-collect.py."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

SCRIPTS_DIR = Path(__file__).resolve().parent
COLLECT_PATH = SCRIPTS_DIR / "quota-collect.py"

SPEC = importlib.util.spec_from_file_location("quota_collect", COLLECT_PATH)
assert SPEC is not None and SPEC.loader is not None
quota_collect = importlib.util.module_from_spec(SPEC)
sys.modules["quota_collect"] = quota_collect
SPEC.loader.exec_module(quota_collect)


class ParseCodexTests(unittest.TestCase):
    def test_units_multi_bucket_and_never_synthesizes_missing_secondary(self) -> None:
        raw_acct = "acct-uuid-fixture-one"
        payload = {
            "accountId": raw_acct,
            "ordinaryUsageAllowed": True,
            "rateLimits": {
                "limitId": "codex",
                "primary": {
                    "usedPercent": 6,
                    "windowDurationMins": 10080,
                    "resetsAt": 1796543062,
                },
                "secondary": None,
            },
            "rateLimitsByLimitId": {
                "codex": {
                    "limitId": "codex",
                    "primary": {
                        "usedPercent": 6,
                        "windowDurationMins": 10080,
                        "resetsAt": 1796543062,
                    },
                    "secondary": None,
                },
                "codex_fast": {
                    "limitId": "codex_fast",
                    "primary": {
                        "usedPercent": 25,
                        "windowDurationMins": 300,
                        "resetsAt": 1796000000,
                    },
                    "secondary": {
                        "usedPercent": 40,
                        "windowDurationMins": 10080,
                        "resetsAt": 1796500000,
                    },
                },
            },
        }
        obs = quota_collect.parse_codex_rate_limits(
            payload, observed_at=1795970000, host="sky"
        )
        # 1 window from `codex` (secondary=None not synthesized, rateLimits not duplicated)
        # + 2 windows from `codex_fast`.
        self.assertEqual(len(obs), 3)
        expected_digest = hashlib.sha256(raw_acct.encode("utf-8")).hexdigest()
        for item in obs:
            self.assertEqual(item.provider, "codex")
            self.assertEqual(item.account, expected_digest)
            self.assertNotIn(raw_acct, item.account)

        by_key = {(o.bucket, o.window_secs): o for o in obs}
        self.assertIn(("codex", 604_800), by_key)
        self.assertNotIn(("codex", 18_000), by_key)
        self.assertEqual(by_key[("codex", 604_800)].used_percent, 6.0)
        self.assertEqual(by_key[("codex", 604_800)].resets_at, 1796543062)
        self.assertEqual(by_key[("codex_fast", 18_000)].used_percent, 25.0)
        self.assertEqual(by_key[("codex_fast", 604_800)].used_percent, 40.0)

    def test_skips_epoch_unknown_reset_and_invalid_duration_or_usage(self) -> None:
        payload = {
            "accountId": "acct-uuid-bad-windows",
            "rateLimitsByLimitId": {
                "codex": {
                    "primary": {
                        "usedPercent": 12,
                        "windowDurationMins": 10080,
                        "resetsAt": 0,  # Unix epoch sentinel
                    },
                    "secondary": {
                        "usedPercent": 15,
                        "windowDurationMins": None,  # unknown duration
                        "resetsAt": 1796543062,
                    },
                },
                "broken": {
                    "primary": {
                        "usedPercent": -5,
                        "windowDurationMins": 300,
                        "resetsAt": 1796543062,
                    },
                    "secondary": {
                        "usedPercent": True,  # bool is not a number
                        "windowDurationMins": 300,
                        "resetsAt": 1796543062,
                    },
                },
                "negative_reset": {
                    "primary": {
                        "usedPercent": 10,
                        "windowDurationMins": 300,
                        "resetsAt": -100,
                    },
                    "secondary": {
                        "usedPercent": 10,
                        "windowDurationMins": 0,
                        "resetsAt": 1796543062,
                    },
                },
            },
        }
        obs = quota_collect.parse_codex_rate_limits(
            payload, observed_at=1795970000, host="sky"
        )
        self.assertEqual(obs, [])

    def test_falls_back_to_single_rate_limits_when_map_is_null(self) -> None:
        payload = {
            "accountId": "acct-single",
            "rateLimitsByLimitId": None,
            "rateLimits": {
                "limitId": None,
                "primary": None,
                "secondary": {
                    "usedPercent": 104.5,
                    "windowDurationMins": 90,
                    "resetsAt": 1796005400,
                },
            },
        }
        obs = quota_collect.parse_codex_rate_limits(
            payload, observed_at=1796000000, host="stars"
        )
        self.assertEqual(len(obs), 1)
        self.assertIsNone(obs[0].bucket)
        self.assertEqual(obs[0].window_secs, 5400)
        self.assertEqual(obs[0].used_percent, 104.5)

    def test_fails_closed_when_account_missing(self) -> None:
        payload = {
            "accountId": None,
            "rateLimits": {
                "primary": {
                    "usedPercent": 10,
                    "windowDurationMins": 300,
                    "resetsAt": 1796000000,
                }
            },
        }
        with self.assertRaises(ValueError):
            quota_collect.parse_codex_rate_limits(
                payload, observed_at=1795970000, host="sky"
            )

    def test_per_account_separation_and_account_file_validation(self) -> None:
        p1 = {
            "accountId": "account-alpha",
            "rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 5, "windowDurationMins": 10080, "resetsAt": 1796500000},
            },
        }
        p2 = {
            "accountId": "account-beta",
            "rateLimits": {
                "limitId": "codex",
                "primary": {"usedPercent": 50, "windowDurationMins": 10080, "resetsAt": 1796500000},
            },
        }
        o1 = quota_collect.parse_codex_rate_limits(p1, observed_at=1795970000, host="sky")[0]
        o2 = quota_collect.parse_codex_rate_limits(p2, observed_at=1795970000, host="sky")[0]
        self.assertNotEqual(o1.account, o2.account)

        with tempfile.TemporaryDirectory() as tmp:
            bad_file = Path(tmp) / "bad.sha256"
            bad_file.write_text("user@example.invalid\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                quota_collect.parse_codex_rate_limits(
                    p1, observed_at=1795970000, host="sky", account_file=str(bad_file)
                )

            good_file = Path(tmp) / "good.sha256"
            digest = hashlib.sha256(b"fixture-account").hexdigest()
            good_file.write_text(digest + "\n", encoding="utf-8")
            o_override = quota_collect.parse_codex_rate_limits(
                p1, observed_at=1795970000, host="sky", account_file=str(good_file)
            )[0]
            self.assertEqual(o_override.account, digest)


class ParseGeminiTests(unittest.TestCase):
    def test_units_allowlist_epoch_skip_and_knowledge_fixture(self) -> None:
        payload = {
            "product": "antigravity",
            "email": "Fixture@Example.Invalid ",
            "quota": {
                "gemini-5h": {
                    "remaining_fraction": 1.0,
                    "reset_time": "2026-11-28T13:32:42Z",
                    "reset_in_seconds": 18000,
                },
                "gemini-weekly": {
                    "remaining_fraction": 0.9740736,
                    "reset_time": "2026-12-03T11:32:07Z",
                    "reset_in_seconds": 442765,
                },
                "3p-5h": {
                    "remaining_fraction": 1.0,
                    "reset_time": "1970-01-01T00:00:00Z",
                    "reset_in_seconds": 0,
                },
                "3p-weekly": {
                    "remaining_fraction": 0.5,
                    "reset_time": "2026-12-03T11:32:07Z",
                },
            },
        }
        obs = quota_collect.parse_gemini_statusline(
            payload, observed_at=1795854762, host="sky"
        )
        self.assertEqual(len(obs), 2)
        expected_acct = hashlib.sha256(b"fixture@example.invalid").hexdigest()
        by_bucket = {o.bucket: o for o in obs}
        self.assertEqual(set(by_bucket.keys()), {"gemini-5h", "gemini-weekly"})

        five_h = by_bucket["gemini-5h"]
        self.assertEqual(five_h.provider, "gemini")
        self.assertEqual(five_h.account, expected_acct)
        self.assertEqual(five_h.window_secs, 18_000)
        self.assertEqual(five_h.used_percent, 0.0)
        self.assertEqual(five_h.resets_at, 1795872762)

        weekly = by_bucket["gemini-weekly"]
        self.assertEqual(weekly.window_secs, 604_800)
        self.assertEqual(weekly.used_percent, 2.59264)
        self.assertEqual(weekly.resets_at, 1796297527)

    def test_never_synthesizes_missing_bucket_and_skips_epoch_or_disabled(self) -> None:
        payload = {
            "email": "one-bucket@example.invalid",
            "quota": {
                "gemini-5h": {
                    "remaining_fraction": 0.8,
                    "reset_time": "1970-01-01T00:00:00Z",  # epoch sentinel -> skip
                },
                "gemini-weekly": {
                    "remaining_fraction": 0.75,
                    "reset_time": "2026-12-03T11:32:07+00:00",
                },
            },
        }
        obs = quota_collect.parse_gemini_statusline(
            payload, observed_at=1795970000, host="sky"
        )
        self.assertEqual(len(obs), 1)
        self.assertEqual(obs[0].bucket, "gemini-weekly")
        self.assertEqual(obs[0].used_percent, 25.0)

        disabled_payload = {
            "email": "one-bucket@example.invalid",
            "quota": {
                "gemini-5h": {
                    "remaining_fraction": 0.5,
                    "reset_time": "2026-11-29T18:20:19Z",
                    "disabled": True,
                },
                "gemini-weekly": {
                    "remaining_fraction": 0.5,
                    "reset_time": "2026-12-03T11:32:07",  # naive timestamp -> skip
                },
            },
        }
        self.assertEqual(
            quota_collect.parse_gemini_statusline(
                disabled_payload, observed_at=1795970000, host="sky"
            ),
            [],
        )


class DedupeIsolationAndTransportTests(unittest.TestCase):
    def test_full_window_reset_drift_suppressed_until_refresh_or_usage_change(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            log_file = Path(tmp) / "calls.jsonl"
            fake_quota = Path(tmp) / "fake-quota"
            fake_quota.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                f"with open({str(log_file)!r}, 'a', encoding='utf-8') as f:\n"
                "    f.write(json.dumps(sys.argv[1:]) + '\\n')\n",
                encoding="utf-8",
            )
            fake_quota.chmod(0o700)
            state_dir = Path(tmp) / "state"

            t0 = 1795854762
            acct = hashlib.sha256(b"fixture-account").hexdigest()
            obs1 = [
                quota_collect.Observation("gemini", acct, 18_000, 0.0, t0 + 18_000, t0, "sky", "gemini-5h"),
                quota_collect.Observation("gemini", acct, 604_800, 2.59264, 1796297527, t0, "sky", "gemini-weekly"),
            ]
            rec, skip, fail, errs = quota_collect.record_observations(
                obs1, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            self.assertEqual((rec, skip, fail, errs), (2, 0, 0, []))

            # +39s later: full gemini-5h reset drifted +39s, weekly unchanged -> suppressed!
            t1 = t0 + 39
            obs2 = [
                quota_collect.Observation("gemini", acct, 18_000, 0.0, t1 + 18_000, t1, "sky", "gemini-5h"),
                quota_collect.Observation("gemini", acct, 604_800, 2.59264, 1796297527, t1, "sky", "gemini-weekly"),
            ]
            rec, skip, fail, errs = quota_collect.record_observations(
                obs2, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            self.assertEqual((rec, skip, fail, errs), (0, 2, 0, []))

            # Usage changes on 5h -> recorded immediately.
            t2 = t0 + 120
            obs3 = [
                quota_collect.Observation("gemini", acct, 18_000, 5.0, t2 + 17_880, t2, "sky", "gemini-5h"),
                quota_collect.Observation("gemini", acct, 604_800, 2.59264, 1796297527, t2, "sky", "gemini-weekly"),
            ]
            rec, skip, fail, errs = quota_collect.record_observations(
                obs3, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            self.assertEqual((rec, skip, fail, errs), (2, 0, 0, []))

            # Reset changes on partially-used window -> recorded immediately.
            t3 = t0 + 240
            obs4 = [
                quota_collect.Observation("gemini", acct, 18_000, 5.0, t2 + 35_880, t3, "sky", "gemini-5h"),
                quota_collect.Observation("gemini", acct, 604_800, 2.59264, 1796297527, t3, "sky", "gemini-weekly"),
            ]
            rec, skip, fail, errs = quota_collect.record_observations(
                obs4, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            self.assertEqual((rec, skip, fail, errs), (2, 0, 0, []))

            # After refresh_secs -> refreshed even if unchanged.
            t4 = t3 + 3600
            obs5 = [
                quota_collect.Observation("gemini", acct, 18_000, 5.0, t2 + 35_880, t4, "sky", "gemini-5h"),
                quota_collect.Observation("gemini", acct, 604_800, 2.59264, 1796297527, t4, "sky", "gemini-weekly"),
            ]
            rec, skip, fail, errs = quota_collect.record_observations(
                obs5, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            self.assertEqual((rec, skip, fail, errs), (2, 0, 0, []))
            self.assertEqual(len(log_file.read_text(encoding="utf-8").splitlines()), 8)

    def test_failing_bucket_does_not_block_independent_accounts_or_stamp_failed_group(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            log_file = root / "recorded.jsonl"
            fake_quota = root / "fake-quota"
            # Fail only on bucket "fail-bucket"; succeed on every other bucket/account.
            fake_quota.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "args = sys.argv[1:]\n"
                "if '--bucket' in args and args[args.index('--bucket') + 1] == 'fail-bucket':\n"
                "    print('simulated write error', file=sys.stderr)\n"
                "    raise SystemExit(2)\n"
                f"with open({str(log_file)!r}, 'a', encoding='utf-8') as f:\n"
                "    f.write(json.dumps(args) + '\\n')\n",
                encoding="utf-8",
            )
            fake_quota.chmod(0o700)
            state_dir = root / "state"

            acct_a = hashlib.sha256(b"acct-a").hexdigest()
            acct_b = hashlib.sha256(b"acct-b").hexdigest()
            t0 = 1795970000
            obs = [
                quota_collect.Observation("codex", acct_a, 18_000, 10.0, t0 + 3600, t0, "sky", "fail-bucket"),
                quota_collect.Observation("codex", acct_a, 604_800, 20.0, t0 + 86400, t0, "sky", "ok-bucket"),
                quota_collect.Observation("codex", acct_b, 604_800, 30.0, t0 + 86400, t0, "sky", "codex"),
            ]
            rec, skip, fail, errs = quota_collect.record_observations(
                obs, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            # Both ok-bucket (acct_a) and codex (acct_b) succeeded; fail-bucket failed.
            self.assertEqual(rec, 2)
            self.assertEqual(skip, 0)
            self.assertEqual(fail, 1)
            self.assertEqual(len(errs), 1)
            self.assertIn("fail-bucket", errs[0])

            # Second run within refresh_secs: acct_b IS skipped (its stamp was written),
            # while acct_a IS retried (its stamp was withheld because fail-bucket failed).
            rec2, skip2, fail2, errs2 = quota_collect.record_observations(
                obs, quota_bin=str(fake_quota), state_dir=str(state_dir), refresh_secs=3600
            )
            self.assertEqual(rec2, 1)  # acct_a ok-bucket retried
            self.assertEqual(skip2, 1)  # acct_b skipped via stamp
            self.assertEqual(fail2, 1)  # acct_a fail-bucket retried and failed again
            self.assertEqual(len(errs2), 1)

            # Verify CLI exits 1 on partial write failure while reporting exact counts.
            codex_a = root / "a.json"
            codex_b = root / "b.json"
            codex_a.write_text(
                json.dumps(
                    {
                        "accountId": "raw-acct-a",
                        "rateLimitsByLimitId": {
                            "fail-bucket": {
                                "primary": {"usedPercent": 10, "windowDurationMins": 300, "resetsAt": t0 + 3600}
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )
            codex_b.write_text(
                json.dumps(
                    {
                        "accountId": "raw-acct-b",
                        "rateLimitsByLimitId": {
                            "codex": {
                                "primary": {"usedPercent": 30, "windowDurationMins": 10080, "resetsAt": t0 + 86400}
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )
            proc = subprocess.run(
                [
                    sys.executable,
                    str(COLLECT_PATH),
                    "--codex-input",
                    str(codex_a),
                    "--codex-input",
                    str(codex_b),
                    "--quota-bin",
                    str(fake_quota),
                    "--host",
                    "sky",
                    "--observed-at",
                    str(t0),
                ],
                capture_output=True,
                text=True,
            )
            self.assertEqual(proc.returncode, 1)
            self.assertIn("2 observation(s) parsed, 1 recorded, 0 skipped, 1 failed", proc.stdout)
            self.assertNotIn("raw-acct-a", proc.stdout + proc.stderr)
            self.assertNotIn("raw-acct-b", proc.stdout + proc.stderr)

    def test_mocked_codex_and_gemini_probes_keep_accounts_and_homes_isolated(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            codex_a = root / "codex-a"
            codex_b = root / "codex-b"
            codex_a.mkdir()
            codex_b.mkdir()
            (codex_a / "auth.json").write_text("{\"token\":\"DO_NOT_LEAK_A\"}\n", encoding="utf-8")
            (codex_b / "auth.json").write_text("{\"token\":\"DO_NOT_LEAK_B\"}\n", encoding="utf-8")

            gemini_home = root / "gemini-home"
            gemini_home.mkdir()
            (gemini_home / "antigravity-oauth-token").write_text("SECRET_OAUTH_TOKEN\n", encoding="utf-8")

            fake_codex = root / "fake-codex"
            fake_codex.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, sys\n"
                "assert sys.argv[1:] == ['app-server', '--stdio']\n"
                "home = os.environ['CODEX_HOME']\n"
                "for line in sys.stdin:\n"
                "    msg = json.loads(line)\n"
                "    m = msg.get('method')\n"
                "    if m == 'initialize':\n"
                "        print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':{'codexHome':home}}), flush=True)\n"
                "    elif m == 'account/rateLimits/read':\n"
                "        params = msg.get('params') or {}\n"
                "        assert params.get('excludeResetCreditDetails') is True\n"
                "        assert 'supportsLunaReserve' not in params\n"
                "        if home.endswith('codex-a'):\n"
                "            res = {'accountId':'raw-codex-id-A','rateLimitsByLimitId':{'codex':{'limitId':'codex','primary':{'usedPercent':6,'windowDurationMins':10080,'resetsAt':1796543062},'secondary':None}}}\n"
                "        else:\n"
                "            res = {'accountId':'raw-codex-id-B','rateLimitsByLimitId':{'codex':{'limitId':'codex','primary':{'usedPercent':41,'windowDurationMins':300,'resetsAt':1795980000},'secondary':{'usedPercent':52,'windowDurationMins':10080,'resetsAt':1796400000}}}}\n"
                "        print(json.dumps({'jsonrpc':'2.0','id':msg['id'],'result':res}), flush=True)\n",
                encoding="utf-8",
            )
            fake_codex.chmod(0o700)

            fake_agy = root / "fake-agy"
            fake_agy.write_text(
                "#!/usr/bin/env python3\n"
                "import json, os, subprocess, sys\n"
                "assert len(sys.argv) == 3 and sys.argv[1] == '--settings'\n"
                "token = os.path.join(os.environ['HOME'], '.gemini', 'antigravity-cli', 'antigravity-oauth-token')\n"
                "assert os.path.islink(token)\n"
                "with open(sys.argv[2], encoding='utf-8') as f:\n"
                "    settings = json.load(f)\n"
                "cmd = settings['statusLine']['command']\n"
                "payload = {'email':'secret-gemini@example.invalid','quota':{'gemini-5h':{'remaining_fraction':0.888739,'reset_time':'2026-11-29T18:20:19Z'},'gemini-weekly':{'remaining_fraction':0.79191804,'reset_time':'2026-12-03T11:32:07Z'},'3p-5h':{'remaining_fraction':1,'reset_time':'1970-01-01T00:00:00Z'}}}\n"
                "subprocess.run([cmd], input=json.dumps(payload), text=True, check=True)\n",
                encoding="utf-8",
            )
            fake_agy.chmod(0o700)

            proc = subprocess.run(
                [
                    sys.executable,
                    str(COLLECT_PATH),
                    "--codex-home",
                    str(codex_a),
                    "--codex-home",
                    str(codex_b),
                    "--gemini-home",
                    str(gemini_home),
                    "--codex-bin",
                    str(fake_codex),
                    "--agy-bin",
                    str(fake_agy),
                    "--host",
                    "sky",
                    "--observed-at",
                    "1795970000",
                    "--dry-run",
                ],
                capture_output=True,
                text=True,
                check=True,
            )
            combined = proc.stdout + proc.stderr
            for secret in (
                "DO_NOT_LEAK_A",
                "DO_NOT_LEAK_B",
                "SECRET_OAUTH_TOKEN",
                "raw-codex-id-A",
                "raw-codex-id-B",
                "secret-gemini@example.invalid",
            ):
                self.assertNotIn(secret, combined)

            rows = json.loads(proc.stdout)
            self.assertEqual(len(rows), 5)
            codex_accounts = {r["account"] for r in rows if r["provider"] == "codex"}
            self.assertEqual(len(codex_accounts), 2)
            gemini_buckets = {r["bucket"] for r in rows if r["provider"] == "gemini"}
            self.assertEqual(gemini_buckets, {"gemini-5h", "gemini-weekly"})


class DisposablePileEndToEndTests(unittest.TestCase):
    """Runs against a real compiled `quota` binary when QUOTA_BIN is provided."""

    def test_end_to_end_disposable_pile_show_and_history(self) -> None:
        quota_bin = os.environ.get("QUOTA_BIN")
        if not quota_bin:
            self.skipTest("QUOTA_BIN not set")

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            pile = root / "disposable.pile"
            key = root / "disposable.key"
            pile.touch()
            key.write_text("01" * 32, encoding="utf-8")
            os.chmod(key, stat.S_IRUSR | stat.S_IWUSR)

            now = int(time.time())
            claude_acct = hashlib.sha256(b"claude-fixture-acct").hexdigest()
            subprocess.run(
                [
                    quota_bin,
                    "--pile",
                    str(pile),
                    "--key",
                    str(key),
                    "record",
                    "--provider",
                    "claude",
                    "--account",
                    claude_acct,
                    "--window-secs",
                    "604800",
                    "--used",
                    "10",
                    "--resets-at",
                    str(now + 5 * 86400),
                    "--observed-at",
                    str(now - 60),
                    "--host",
                    "sky",
                ],
                check=True,
                capture_output=True,
                text=True,
            )

            codex_a_json = root / "codex-a.json"
            codex_a_json.write_text(
                json.dumps(
                    {
                        "accountId": "codex-acct-A",
                        "rateLimitsByLimitId": {
                            "codex": {
                                "limitId": "codex",
                                "primary": {
                                    "usedPercent": 6,
                                    "windowDurationMins": 10080,
                                    "resetsAt": now + 6 * 86400,
                                },
                                "secondary": None,
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )
            codex_b_json = root / "codex-b.json"
            codex_b_json.write_text(
                json.dumps(
                    {
                        "accountId": "codex-acct-B",
                        "rateLimitsByLimitId": {
                            "codex": {
                                "limitId": "codex",
                                "primary": {
                                    "usedPercent": 42,
                                    "windowDurationMins": 10080,
                                    "resetsAt": now + 3 * 86400,
                                },
                                "secondary": None,
                            }
                        },
                    }
                ),
                encoding="utf-8",
            )
            gemini_json = root / "gemini.json"
            five_h_reset = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now + 9000))
            weekly_reset = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(now + 4 * 86400))
            gemini_json.write_text(
                json.dumps(
                    {
                        "email": "gemini-fixture@example.invalid",
                        "quota": {
                            "gemini-5h": {
                                "remaining_fraction": 0.888739,
                                "reset_time": five_h_reset,
                            },
                            "gemini-weekly": {
                                "remaining_fraction": 0.79191804,
                                "reset_time": weekly_reset,
                            },
                            "3p-5h": {
                                "remaining_fraction": 1.0,
                                "reset_time": "1970-01-01T00:00:00Z",
                            },
                        },
                    }
                ),
                encoding="utf-8",
            )

            env = {k: v for k, v in os.environ.items() if not k.startswith("TRIBLESPACE_")}
            env.pop("PILE", None)
            env.pop("PERSONA", None)

            for args in [
                ["--codex-input", str(codex_a_json), "--gemini-input", str(gemini_json), "--host", "sky"],
                ["--codex-input", str(codex_b_json), "--host", "stars"],
            ]:
                subprocess.run(
                    [
                        sys.executable,
                        str(COLLECT_PATH),
                        *args,
                        "--quota-bin",
                        quota_bin,
                        "--pile",
                        str(pile),
                        "--key",
                        str(key),
                        "--observed-at",
                        str(now - 30),
                    ],
                    env=env,
                    check=True,
                    capture_output=True,
                    text=True,
                )

            hist = subprocess.run(
                [
                    quota_bin,
                    "--pile",
                    str(pile),
                    "--key",
                    str(key),
                    "history",
                    "--since",
                    str(now - 120),
                    "--until",
                    str(now + 60),
                ],
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            hist_data = json.loads(hist.stdout)
            self.assertEqual(hist_data["observations"], 5)
            providers = {row["provider"] for row in hist_data["rows"]}
            self.assertEqual(providers, {"claude", "codex", "gemini"})

            show_json = subprocess.run(
                [quota_bin, "--pile", str(pile), "--key", str(key), "show", "--json"],
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            view = json.loads(show_json.stdout)
            self.assertEqual(view["examined"], 5)
            self.assertEqual(len(view["groups"]), 5)
            for group in view["groups"]:
                self.assertIsNotNone(group["elapsed_percent"])
                self.assertIsNotNone(group["used_percent"])
                self.assertNotIn("codex-acct-", group["account"])
                self.assertNotIn("gemini-fixture@", group["account"])

            show_text = subprocess.run(
                [quota_bin, "--pile", str(pile), "--key", str(key), "show"],
                env=env,
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertIn("claude 7d", show_text.stdout)
            self.assertIn("codex 7d bucket codex", show_text.stdout)
            self.assertIn("gemini 5h bucket gemini-5h", show_text.stdout)
            self.assertIn("gemini 7d bucket gemini-weekly", show_text.stdout)


class ErlkonigOwnerRecordingTests(unittest.TestCase):
    def test_build_record_command_for_erlkonig_owner_matches_mcp_schema(self) -> None:
        obs = quota_collect.Observation(
            provider="gemini",
            account="a" * 64,
            window_secs=18_000,
            used_percent=22.5,
            resets_at=1_796_018_000,
            observed_at=1_796_000_000,
            host="sky",
            bucket="gemini-5h",
        )
        cmd = quota_collect.build_record_command(
            obs,
            quota_bin="/unused/quota",
            erlkonig_bin="/usr/local/bin/erlkonig",
            erlkonig_url="http://127.0.0.1:41773/",
            erlkonig_data_dir="/var/lib/erlkonig",
            erlkonig_workspace="6D29E58B8574725A7463847725AE6969",
        )
        self.assertEqual(
            cmd[:9],
            [
                "/usr/local/bin/erlkonig",
                "call",
                "quota_record",
                "--data-dir",
                "/var/lib/erlkonig",
                "--url",
                "http://127.0.0.1:41773/",
                "--workspace",
                "6D29E58B8574725A7463847725AE6969",
            ],
        )
        self.assertEqual(cmd[9], "--json")
        payload = json.loads(cmd[10])
        self.assertEqual(
            payload,
            {
                "account": "a" * 64,
                "bucket": "gemini-5h",
                "host": "sky",
                "observed_at": 1_796_000_000,
                "provider": "gemini",
                "resets_at": 1_796_018_000,
                "used": 22.5,
                "window_secs": 18_000,
            },
        )

    def test_build_record_command_omits_null_bucket_and_refuses_incomplete_owner_args(self) -> None:
        obs = quota_collect.Observation(
            provider="codex",
            account="b" * 64,
            window_secs=604_800,
            used_percent=40.0,
            resets_at=1_796_604_800,
            observed_at=1_796_000_000,
            host="sky",
            bucket=None,
        )
        cmd = quota_collect.build_record_command(
            obs,
            quota_bin="/unused/quota",
            erlkonig_bin="/usr/local/bin/erlkonig",
            erlkonig_url="http://127.0.0.1:41773/",
            erlkonig_data_dir="/var/lib/erlkonig",
            erlkonig_workspace="6D29E58B8574725A7463847725AE6969",
        )
        payload = json.loads(cmd[10])
        self.assertNotIn("bucket", payload)
        with self.assertRaises(ValueError):
            quota_collect.build_record_command(
                obs,
                quota_bin="/unused/quota",
                erlkonig_url="http://127.0.0.1:41773/",
                erlkonig_data_dir="/var/lib/erlkonig",
            )


if __name__ == "__main__":
    unittest.main()
