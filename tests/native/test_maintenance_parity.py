"""Cross-language fixtures for public time and maintenance APIs."""

import gc
import hashlib
import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
import zipfile
from pathlib import Path

from agent_brain import Brain
from agent_brain.markdown import render


BINARY = os.environ.get("STAYDBRAIN_TEST_BINARY")
PROJECT = Path(__file__).resolve().parents[2]
WHEEL_SHA256 = "e1515fde17c4c16983d1f0e28cd27facdc18c9751cf03fd9f0da2c30be6d1b5a"


@unittest.skipUnless(BINARY, "run through make native")
class MaintenanceParity(unittest.TestCase):
    def setUp(self):
        self.driver = Path(BINARY).parent / "examples/oracle_driver"
        self.oracle = Path(__file__).with_name("maintenance_oracle.py")
        self.workspace = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.source = self.workspace / "source"
        Brain.init(self.source)

    def run_pair(self, now, op, policy, python_path):
        # Closing fixture connections checkpoints any WAL before copying.
        gc.collect()
        roots = [self.workspace / name for name in ("oracle", "native")]
        for root in roots:
            if root.exists():
                shutil.rmtree(root)
            shutil.copytree(self.source, root,
                            ignore=shutil.ignore_patterns("index.sqlite3-wal", "index.sqlite3-shm"))
        commands = [[sys.executable, self.oracle], [self.driver]]
        results = [
            subprocess.run([*command, root, now, op, policy], cwd=self.workspace,
                           env={**os.environ, "PYTHONPATH": str(python_path)},
                           capture_output=True, timeout=30, check=False)
            for command, root in zip(commands, roots)
        ]
        self.assertEqual((results[0].returncode, results[0].stdout, results[0].stderr),
                         (results[1].returncode, results[1].stdout, results[1].stderr))
        return results[1], roots

    def test_dst_gap_fold_and_new_york_midnight_with_python(self):
        config = self.source / ".agent-brain/config.toml"
        for time, now, day, scheduled in [
            ("02:30", "2026-03-08T06:59:59Z", "2026-03-08", "2026-03-08T07:30:00+00:00"),
            ("01:30", "2026-11-01T04:00:00Z", "2026-11-01", "2026-11-01T05:30:00+00:00"),
            ("01:30", "2026-11-01T05:30:00Z", "2026-11-01", "2026-11-02T06:30:00+00:00"),
            ("00:00", "2026-12-04T04:59:59Z", "2026-12-03", "2026-12-04T05:00:00+00:00"),
            ("00:00", "2026-12-04T05:00:00Z", "2026-12-04", "2026-12-05T05:00:00+00:00"),
        ]:
            with self.subTest(now=now):
                config.write_text(f'nightly_time = "{time}"\nnightly_timezone = "America/New_York"\n')
                result, _ = self.run_pair(now, "schedule", "standalone", PROJECT / "src")
                self.assertEqual(result.returncode, 0)
                self.assertEqual(json.loads(result.stdout), {"local_day": day, "next_run": scheduled})

    def test_nightly_uses_new_york_calendar_day_on_both_sides_of_midnight(self):
        for now, day in [
            ("2026-12-04T04:59:59Z", "2026-12-03"),
            ("2026-12-04T05:00:00Z", "2026-12-04"),
        ]:
            with self.subTest(now=now):
                result, roots = self.run_pair(now, "nightly", "standalone", PROJECT / "src")
                self.assertEqual(result.returncode, 0)
                self.assertEqual(json.loads(result.stdout)["day"], day)
                for root in roots:
                    self.assertTrue((root / f"brain/Journal/{day}.md").exists())

    def prepare_unsluggable(self):
        vault = Brain(self.source)
        vault.remember("First note", "Duplicate sample.", tags=["maintenance-safe"])
        vault.remember("Second note", "Duplicate sample.", tags=["maintenance-safe"])
        vault.remember("Unresolved", "See [[missing-topic]].", tags=["maintenance-safe"])
        path = self.source / "brain/pages/zz-title.md"
        path.write_text(render(
            {"id":"416aaaec-8fa4-4fb4-8ec2-86ee9243ceec", "slug":"zz-title", "title":"見出し",
             "type":"note", "created":"2026-12-01T00:00:00Z", "updated":"2026-12-01T00:00:00Z",
             "tags":["maintenance-safe"]}, "Synthetic target.\n"
        ))
        vault.sync()

    def assert_unsluggable(self, policy, python_path):
        self.prepare_unsluggable()
        snapshot = lambda root: {p.relative_to(root): p.read_bytes() for p in (root / "brain").rglob("*.md")}
        original = snapshot(self.source)
        result, roots = self.run_pair("2026-12-04T00:30:00Z", "repair", policy, python_path)
        self.assertEqual(result.returncode, 2)
        self.assertEqual(json.loads(result.stderr)["error"]["type"], "ValidationError")
        for root in roots:
            self.assertEqual(snapshot(root), original)

    def test_unsluggable_title_aborts_standalone_repairs(self):
        self.assert_unsluggable("standalone", PROJECT / "src")

    @unittest.skipUnless(os.environ.get("STAYDBRAIN_TEST_WHEEL"), "optional pinned Havey wheel")
    def test_unsluggable_title_aborts_tag_gated_repairs(self):
        wheel = Path(os.environ["STAYDBRAIN_TEST_WHEEL"])
        self.assertEqual(hashlib.sha256(wheel.read_bytes()).hexdigest(), WHEEL_SHA256)
        extracted = self.workspace / "wheel"
        with zipfile.ZipFile(wheel) as archive:
            archive.extractall(extracted)
        self.assert_unsluggable("tag-gated", extracted)
