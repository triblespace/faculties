"""Exercise quota-pace routed through `erlkonig call quota_show`."""

import json
import os
from pathlib import Path
import stat
import subprocess
import tempfile
import time
import unittest


class QuotaPaceTest(unittest.TestCase):
    def _run_case(self, payload, provider="codex", margin="5"):
        script = Path(__file__).resolve().with_name("quota-pace")
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            fake = tmp / "erlkonig"
            cache_home = tmp / "cache"
            data_dir = tmp / "data"
            data_dir.mkdir()
            fake.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "assert sys.argv[1:3] == ['call', 'quota_show'], sys.argv\n"
                "assert '--json' in sys.argv and '--output' in sys.argv, sys.argv\n"
                f"print(json.dumps({payload!r}))\n",
                encoding="utf-8",
            )
            fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
            env = {
                "PATH": "/usr/bin:/bin",
                "HOME": str(tmp),
                "XDG_CACHE_HOME": str(cache_home),
            }
            return subprocess.run(
                [
                    "python3",
                    str(script),
                    "--due",
                    "--provider",
                    provider,
                    "--margin",
                    margin,
                    "--erlkonig-bin",
                    str(fake),
                    "--data-dir",
                    str(data_dir),
                ],
                env=env,
                capture_output=True,
                text=True,
            )

    def test_under_pace_with_leading_foundation_note(self):
        now = int(time.time())
        view = {
            "stale_after_secs": 21600,
            "groups": [
                {
                    "provider": "codex",
                    "window_secs": 604800,
                    "observed_at": now - 60,
                    "resets_at": now + 86400,
                    "stale": False,
                    "used_percent": 10.0,
                    "elapsed_percent": 40.0,
                }
            ],
        }
        payload = {
            "content": [
                {"type": "text", "text": "note: 1 foundation(s) of Quota could not be loaded"},
                {"type": "text", "text": json.dumps(view)},
            ]
        }
        res = self._run_case(payload)
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("under pace", res.stdout)

    def test_full_short_window_does_not_suppress_weekly_nudge(self):
        now = int(time.time())
        view = {
            "stale_after_secs": 21600,
            "groups": [
                {
                    "provider": "gemini",
                    "window_secs": 18000,
                    "observed_at": now - 60,
                    "resets_at": now + 3600,
                    "stale": False,
                    "used_percent": 95.0,
                    "elapsed_percent": 50.0,
                },
                {
                    "provider": "gemini",
                    "window_secs": 604800,
                    "observed_at": now - 60,
                    "resets_at": now + 86400,
                    "stale": False,
                    "used_percent": 10.0,
                    "elapsed_percent": 50.0,
                },
            ],
        }
        payload = {"content": [{"type": "text", "text": json.dumps(view)}]}
        res = self._run_case(payload, provider="gemini")
        self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
        self.assertIn("under pace", res.stdout)

    def test_mcp_error_returns_not_due(self):
        payload = {
            "isError": True,
            "content": [{"type": "text", "text": "Quota collection unavailable"}],
        }
        res = self._run_case(payload)
        self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
        self.assertIn("isError", res.stdout)

    def test_no_cross_workspace_cache_leak(self):
        script = Path(__file__).resolve().with_name("quota-pace")
        now = int(time.time())
        view = {
            "stale_after_secs": 21600,
            "groups": [
                {
                    "provider": "codex",
                    "window_secs": 604800,
                    "observed_at": now - 60,
                    "resets_at": now + 86400,
                    "stale": False,
                    "used_percent": 10.0,
                    "elapsed_percent": 40.0,
                }
            ],
        }
        good_payload = {"content": [{"type": "text", "text": json.dumps(view)}]}
        with tempfile.TemporaryDirectory() as directory:
            tmp = Path(directory)
            fake = tmp / "erlkonig"
            cache_home = tmp / "cache"
            data_dir = tmp / "data"
            data_dir.mkdir()
            fake.write_text(
                "#!/usr/bin/env python3\n"
                "import json, sys\n"
                "ws = sys.argv[sys.argv.index('--workspace') + 1]\n"
                "if ws != 'private':\n"
                "    sys.stderr.write(f'unknown workspace {ws}\\n')\n"
                "    sys.exit(1)\n"
                f"print(json.dumps({good_payload!r}))\n",
                encoding="utf-8",
            )
            fake.chmod(fake.stat().st_mode | stat.S_IXUSR)
            env = {
                "PATH": "/usr/bin:/bin",
                "HOME": str(tmp),
                "XDG_CACHE_HOME": str(cache_home),
            }
            first = subprocess.run(
                [
                    "python3",
                    str(script),
                    "--due",
                    "--provider",
                    "codex",
                    "--workspace",
                    "private",
                    "--erlkonig-bin",
                    str(fake),
                    "--data-dir",
                    str(data_dir),
                ],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(first.returncode, 0, first.stdout + first.stderr)
            second = subprocess.run(
                [
                    "python3",
                    str(script),
                    "--due",
                    "--provider",
                    "codex",
                    "--workspace",
                    "workspace-absent-for-test",
                    "--erlkonig-bin",
                    str(fake),
                    "--data-dir",
                    str(data_dir),
                ],
                env=env,
                capture_output=True,
                text=True,
            )
            self.assertEqual(second.returncode, 1, second.stdout + second.stderr)
            self.assertIn("quota_show exited 1", second.stdout)
            self.assertFalse(cache_home.exists())


if __name__ == "__main__":
    unittest.main()
