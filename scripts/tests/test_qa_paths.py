import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest


SCRIPTS = ("run-task-17-gates.py", "task-17-qa-driver.py")
SOURCE = Path(__file__).resolve().parents[1]


class QaPathTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(prefix="qa paths ")
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.repo = self.root / "checkout renamed"
        for member, name in (
            ("crates/gateway", "mahoquot-gateway"),
            ("crates/monitor-ui", "mahoquot-monitor-ui"),
        ):
            (self.repo / member).mkdir(parents=True)
            (self.repo / member / "Cargo.toml").write_text(f'[package]\nname = "{name}"\n')
        (self.repo / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["crates/gateway", "crates/monitor-ui"]\n')
        (self.repo / "scripts").mkdir()
        for script in SCRIPTS:
            shutil.copy2(SOURCE / script, self.repo / "scripts" / script)
        self.bin = self.root / "bin"
        self.bin.mkdir()
        self.log = self.root / "subprocess.log"
        for name in ("cargo", "bun", "bash", "date", "curl"):
            stub = self.bin / name
            stub.write_text('#!/bin/sh\nprintf "%s\\n" "$0" >> "$QA_LOG"\nexit 97\n')
            stub.chmod(0o755)
        self.env = {**os.environ, "PATH": str(self.bin), "QA_LOG": str(self.log),
                    "HOME": str(self.root / "home")}

    def cli(self, script, *args):
        result = subprocess.run(
            [sys.executable, str(self.repo / "scripts" / script), "--dry-run", *args],
            cwd=self.root, env=self.env, text=True, capture_output=True, timeout=10,
        )
        self.assertFalse(self.log.exists(), result.stdout + result.stderr)
        self.assertFalse(list(self.root.rglob(".omo")))
        return result

    def assert_plan(self, script):
        result = self.cli(script)
        self.assertEqual(result.returncode, 0, result.stderr)
        plan = json.loads(result.stdout)
        self.assertEqual(plan["root"], str(self.repo))
        filename = "task-17-gates.txt" if script == SCRIPTS[0] else "task-17-live-surface.http"
        self.assertEqual(plan["evidence"], [str(self.repo / ".omo/evidence/model-registry" / filename)])
        if script == SCRIPTS[0]:
            self.assertEqual(len(plan["gates"]), 7)
            self.assertEqual([g["cwd"] for g in plan["gates"]],
                             [str(self.repo)] * 3 + [str(self.repo / "crates/monitor-ui/frontend")] * 4)
            self.assertEqual(plan["gates"][0]["cmd"], ["cargo", "test", "--workspace"])
        else:
            for key, suffix in {
                "gateway_bin": "target/debug/mahoquot-gateway",
                "base_catalog": "crates/registry/catalog/models-v1.json",
                "test_key": "tests/fixtures/test-ed25519.key",
                "test_pub": "tests/fixtures/test-ed25519.pub",
            }.items():
                self.assertEqual(plan[key], str(self.repo / suffix))

    def test_relocated_scripts_dry_run_single_root(self):
        for script in SCRIPTS:
            with self.subTest(script=script):
                self.assert_plan(script)

    def test_desktop_root_flag_is_gone(self):
        for script in SCRIPTS:
            with self.subTest(script=script):
                result = self.cli(script, "--desktop-root", str(self.repo))
                self.assertEqual(result.returncode, 2, result.stderr)

    def test_invalid_desktop_member_rejected_before_execution_or_writes(self):
        manifest = self.repo / "crates/monitor-ui/Cargo.toml"
        for content in ('[package]\nname = "wrong"\n', 'not valid TOML = [', ''):
            manifest.write_text(content)
            for script in SCRIPTS:
                with self.subTest(script=script, content=content):
                    result = self.cli(script)
                    self.assertEqual(result.returncode, 2, result.stderr)
                    self.assertIn("invalid workspace", result.stderr)

    def test_missing_workspace_membership_rejected(self):
        (self.repo / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/gateway"]\n')
        for script in SCRIPTS:
            with self.subTest(script=script):
                result = self.cli(script)
                self.assertEqual(result.returncode, 2, result.stderr)
                self.assertIn("expected mahoquot-monitor-ui", result.stderr)


if __name__ == "__main__":
    unittest.main()
