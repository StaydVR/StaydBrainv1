"""Replay oracle assertions against the compiled CLI without modifying the oracle suite."""

from __future__ import annotations

import fcntl
import functools
import select
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import json
import os
import sqlite3
import stat
import subprocess
import sys
import tempfile
import time
import unittest
import zipfile
from pathlib import Path
from unittest.mock import patch

import test_agent_brain as engine
import test_retrieval as retrieval
from agent_brain import Brain as OracleBrain
from agent_brain.config import Config
from agent_brain.util import sha256, utc_now


BINARY = os.environ.get("STAYDBRAIN_TEST_BINARY")
ERROR_TYPES = {
    "SecurityError": engine.SecurityError,
    "ValidationError": engine.ValidationError,
    "DatabaseError": sqlite3.DatabaseError,
    "OperationalError": sqlite3.OperationalError,
    "IntegrityError": sqlite3.IntegrityError,
    "OSError": OSError,
}


def run(args, **kwargs):
    return subprocess.run([BINARY, *map(str, args)], capture_output=True, text=True,
                          timeout=30, check=False, **kwargs)


def main(args):
    result = run(args)
    sys.stdout.write(result.stdout)
    sys.stderr.write(result.stderr)
    return result.returncode


class NativeBrain:
    def __init__(self, root):
        self.root = Path(root).resolve()
        self.control = self.root / ".agent-brain"
        self.brain_dir = self.root / "brain"
        self.db_path = self.control / "index.sqlite3"

    @classmethod
    def init(cls, root):
        brain = cls(root)
        brain.call("init")
        return brain

    def call(self, *args):
        result = run(["--root", self.root, *args])
        if result.returncode == 2:
            error = json.loads(result.stderr)["error"]
            if error["type"] == "SecurityError":
                raise engine.SecurityError(error["message"].partition(": ")[2].split(", "))
            raise ERROR_TYPES.get(error["type"], RuntimeError)(error["message"])
        if result.returncode and args[0] not in {"doctor", "verify"}:
            raise RuntimeError(f"command failed: {args[0]}")
        return json.loads(result.stdout)

    def remember(self, title, content, *, page_id=None, page_type="note", tags=()):
        if page_id is not None and page_id != OracleBrain.slug(title):
            raise engine.ValidationError("native fixture page_id must match slug(title)")
        return self.call("remember", "--type", page_type,
                         *(arg for tag in tags for arg in ("--tag", tag)), "--", title, content)

    def search(self, query, limit=10):
        return self.call("search", "--limit", limit, "--", query)

    recall = search

    def brief(self, query, limit=5):
        return self.call("brief", "--limit", limit, "--", query)

    def context_pack(self, query, max_bytes=8192):
        return self.call("context-pack", "--max-bytes", max_bytes, "--", query)

    def verify_citation(self, citation):
        return self.call("citation-verify", json.dumps(citation))

    def register_source(self, name, path, tier="cache"):
        return self.call("source-add", name, path, "--tier", tier)

    def sync(self, *, rebuild=False):
        return self.call("rebuild" if rebuild else "sync")

    def rebuild(self):
        return self.sync(rebuild=True)

    def config(self):
        self.call("schedule")
        return Config.load(self.root)

    def canonical_hashes(self):
        # Measure the files independently of both engines.
        return {path.relative_to(self.brain_dir): sha256(path.read_bytes())
                for path in self.brain_dir.rglob("*.md")
                if "reports" not in path.relative_to(self.brain_dir).parts}

    def import_archive(self, path):
        return self.call("import", path)

    def quarantine_list(self):
        return self.call("quarantine-list")

    def doctor(self):
        return self.call("doctor")

    def entity(self, reference):
        return self.call("entity", reference)

    def ingest(self, source, path):
        return self.call("ingest", source, path)

    def delta(self, since):
        return self.call("delta", since)

    def forget(self, reference):
        return self.call("forget", reference)


def run_dream(brain, *, dry_run=False):
    return brain.call("dream", *(["--dry-run"] if dry_run else []))


def serve(brain, source, sink, *, allow_write=False):
    result = run(["--root", brain.root, "serve", *(["--allow-write"] if allow_write else [])],
                 input=source.read())
    if result.returncode or result.stderr:
        raise AssertionError("Native stdio failed")
    sink.write(result.stdout)


def dispatch(brain, request):
    return brain.call(request["verb"])


@unittest.skipUnless(BINARY, "run through make native")
class NativeOracleReplay(unittest.TestCase):
    """Fixture generation and readback stay independent of the native process."""


def register_replays(module, case, excluded):
    def replay(method):
        @functools.wraps(method)
        def test(self):
            fixture = case(method.__name__)
            for name, replacement in {
                "Brain": NativeBrain, "main": main, "run_dream": run_dream,
                "serve": serve, "dispatch": dispatch,
            }.items():
                if hasattr(module, name):
                    self.enterContext(patch.object(module, name, replacement))
            fixture.setUp()
            self.addCleanup(fixture.tearDown)
            method(fixture)
        return test

    for name in unittest.defaultTestLoader.getTestCaseNames(case):
        if name not in excluded:
            setattr(NativeOracleReplay, name, replay(getattr(case, name)))


ENGINE_NATIVE = {
    "test_strict_frontmatter_uuid_slug_and_links",
    "test_atomic_write_fsyncs_file_and_parent_directory",
    "test_pii_binary_and_size_boundaries",
    "test_audit_hash_chain_detects_entry_tamper_and_tail_truncation",
    "test_archive_rejects_traversal_symlinks_duplicates_count_and_size_without_partial_write",
    "test_dream_is_review_first_deterministic_locked_crash_safe_and_auditable",
    "test_obsidian_cli_e2e_with_fresh_home_and_no_obsidian_runtime",
    "test_init_uuid_slug_schema_and_sqlite_hardening",
}
RETRIEVAL_NATIVE = {
    "test_bm25_signal_is_higher_for_stronger_negative_scores",
    "test_chunk_schema_ranges_and_normal_connect_migration",
    "test_candidate_coverage_is_not_truncated_at_one_thousand_chunks",
}

register_replays(engine, engine.BrainCase, ENGINE_NATIVE)
register_replays(retrieval, retrieval.RetrievalCase, RETRIEVAL_NATIVE)


@unittest.skipUnless(BINARY, "run through make native")
class NativeInterop(unittest.TestCase):
    def setUp(self):
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.native = NativeBrain.init(self.root / "native")
        self.oracle = engine.Brain.init(self.root / "python")

    def test_bidirectional_audit_and_archive(self):
        self.oracle.remember("Café", "An ordinary synthetic sentence.")
        same = NativeBrain(self.oracle.root)
        same.remember("Native page", "Second synthetic sentence.")
        self.assertEqual(len(engine.verify_audit(same.control)["entries"]), 2)
        self.assertTrue(self.oracle.doctor()["ok"])
        with sqlite3.connect(same.db_path) as conn:
            conn.execute("DROP TABLE chunks_fts")
            conn.execute("DROP TABLE chunks")
            conn.execute("DROP TABLE vocabulary")
            conn.execute("CREATE TABLE chunks(id TEXT PRIMARY KEY)")
        self.assertEqual(same.search("Second synthetic")[0]["slug"], "native-page")
        with sqlite3.connect(same.db_path) as conn:
            self.assertEqual(conn.execute("PRAGMA user_version").fetchone()[0], 2)
        archive = self.root / "python.zip"
        self.oracle.export_archive(archive)
        self.assertEqual(self.native.import_archive(archive)["imported"], 3)
        self.assertEqual(self.native.canonical_hashes(), same.canonical_hashes())
        rust_zip = self.root / "rust.zip"
        self.native.call("export", rust_zip)
        with zipfile.ZipFile(archive) as left, zipfile.ZipFile(rust_zip) as right:
            self.assertEqual(left.namelist(), right.namelist())
            for name in left.namelist():
                self.assertEqual(left.read(name), right.read(name))
                self.assertEqual(left.getinfo(name).compress_type, right.getinfo(name).compress_type)
                self.assertEqual(left.getinfo(name).external_attr & 0o77700000,
                                 right.getinfo(name).external_attr & 0o77700000)
        reopened = engine.Brain.init(self.root / "imported")
        self.assertEqual(reopened.import_archive(rust_zip)["imported"], 3)
        self.assertTrue(reopened.doctor()["ok"])

    def test_batch_rejects_duplicates_paths_and_rolls_back(self):
        data = (self.oracle.brain_dir / "pages") / self.oracle.remember("Portable", "Safe.")["path"].split("/")[-1]
        for name, reason in [("../escape.md", "path_traversal"),
                             ("brain/pages/portable.md", "archive_duplicate_path")]:
            archive = self.root / f"{reason}.zip"
            with zipfile.ZipFile(archive, "w") as package:
                package.writestr("brain/pages/portable.md", data.read_bytes())
                if reason == "archive_duplicate_path":
                    with self.assertWarns(UserWarning):
                        package.writestr(name, data.read_bytes())
                else:
                    package.writestr(name, data.read_bytes())
            with self.assertRaisesRegex(engine.SecurityError, reason):
                self.native.import_archive(archive)
            self.assertFalse((self.native.brain_dir / "pages/portable.md").exists())
        archive = self.root / "rollback.zip"
        malformed_links = data.read_bytes() + b"\n[[missing]] [[missing]]\n"
        with zipfile.ZipFile(archive, "w") as package:
            package.writestr("brain/pages/portable.md", malformed_links)
        with self.assertRaises(sqlite3.IntegrityError):
            self.native.import_archive(archive)
        self.assertFalse((self.native.brain_dir / "pages/portable.md").exists())
        self.assertTrue(self.native.doctor()["ok"])
        package_path = self.root / "extra-fixtures.zip"
        duplicate_identity = data.read_bytes().replace(b"slug: portable", b"slug: another")
        with zipfile.ZipFile(package_path, "w") as package:
            package.writestr("brain/pages/portable.md", data.read_bytes())
            package.writestr("brain/pages/another.md", duplicate_identity)
        with self.assertRaisesRegex(engine.ValidationError, "duplicate document"):
            self.native.import_archive(package_path)
        for host in (0, 3):
            with zipfile.ZipFile(package_path, "w") as package:
                info = zipfile.ZipInfo("brain/pages/symlink.md")
                info.create_system = host
                info.external_attr = (stat.S_IFLNK | 0o700) << 16
                package.writestr(info, "portable.md")
            with self.assertRaisesRegex(engine.SecurityError, "archive_unsafe_file_type"):
                self.oracle.import_archive(package_path)
            with self.assertRaisesRegex(engine.SecurityError, "archive_unsafe_file_type"):
                self.native.import_archive(package_path)
        configuration = self.native.control / "config.toml"
        configuration.write_text(
            "version = 1\nmax_ingest_bytes = 128\nmax_archive_files = 2\nmax_archive_bytes = 256\n")
        with zipfile.ZipFile(package_path, "w") as package:
            for i in range(3):
                package.writestr(f"ignored-{i}.txt", "x")
        with self.assertRaisesRegex(engine.SecurityError, "archive_file_count_exceeded"):
            self.native.import_archive(package_path)
        with zipfile.ZipFile(package_path, "w") as package:
            package.writestr("brain/pages/large.md", "x" * 129)
        with self.assertRaisesRegex(engine.SecurityError, "archive_size_exceeded"):
            self.native.import_archive(package_path)
        self.assertEqual(list((self.native.brain_dir / "pages").iterdir()), [])

    def test_dream_lock_failure_and_recovery(self):
        stamp = utc_now()
        self.native.call("capture", "Portable", "Safe.")
        run_dream(self.native)
        report = self.native.brain_dir / f"reports/dream-{stamp[:10]}.md"
        before = report.read_bytes()
        with engine.DreamLock(self.native.control / "dream.lock"):
            with self.assertRaisesRegex(RuntimeError, "already running"):
                run_dream(self.native)
        with sqlite3.connect(self.native.db_path) as conn:
            conn.execute("INSERT INTO runs(kind,started,status,dry_run) VALUES('dream',?,'running',0)", (stamp,))
        # An existing directory in place of the report triggers a write-stage
        # failure after run bookkeeping has started.
        backup = self.root / "untouched"
        report.rename(backup)
        report.mkdir()
        with self.assertRaises(engine.ValidationError):
            run_dream(self.native)
        self.assertEqual(backup.read_bytes(), before)
        self.assertFalse((self.native.control / "dream.lock").exists())
        report.rmdir()
        with sqlite3.connect(self.native.db_path) as conn:
            self.assertEqual(conn.execute("SELECT count(*) FROM runs WHERE status='failed'").fetchone()[0], 1)
        run_dream(self.native)
        with sqlite3.connect(self.native.db_path) as conn:
            self.assertEqual(conn.execute("SELECT count(*) FROM runs WHERE status='interrupted'").fetchone()[0], 1)
        path = self.native.control / f"backups/index-{stamp[:10]}.sqlite3"
        with sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True) as conn:
            self.assertEqual(conn.execute("PRAGMA integrity_check").fetchone()[0], "ok")

    def test_cli_aliases_and_read_only_transcript(self):
        self.native.call("capture", "--tag", "b", "--tag", "a", "Synthetic Noise", "Synthetic low noise.")
        for a, b in [(("recall", "noise"), ("search", "noise")),
                     (("synthesize", "noise"), ("brief", "noise")),
                     (("vault-status",), ("obsidian",)), (("verify",), ("doctor",))]:
            self.assertEqual(self.native.call(*a), self.native.call(*b))
        alias = str(Path(BINARY).with_name("agent-brain"))
        result = subprocess.run([alias, "--root", self.native.root, "status"], capture_output=True,
                                check=True, timeout=10)
        self.assertEqual(json.loads(result.stdout), self.native.call("status"))
        request = [
            '{"id":4,"verb":"status"}', "not-json", '{"id":5,"verb":"dream"}',
            '{"id":6,"verb":"capture-pending-review","args":{"title":"Blocked","content":"Safe."}}',
            '[]', '{"id":7,"verb":"recall","args":{"query":"noise"}}',
        ]
        baseline = self.native.canonical_hashes()
        transcript = run(["--root", self.native.root, "serve"], input="\n".join(request) + "\n")
        self.assertEqual((transcript.returncode, transcript.stderr), (0, ""))
        responses = [json.loads(line) for line in transcript.stdout.splitlines()]
        self.assertEqual([r["id"] for r in responses], [4, None, 5, 6, None, 7])
        self.assertEqual([r["ok"] for r in responses], [True, False, False, False, False, True])
        self.assertEqual(self.native.canonical_hashes(), baseline)
        self.assertEqual(self.native.call("nightly", "--fake")["dream"]["integrity"], "ok")
        self.assertIn("next_run", self.native.call("schedule"))

    def test_obsidian_fresh_home(self):
        home = self.root / "empty-home"
        home.mkdir()
        vault = self.root / "new-vault"
        env = {**os.environ, "HOME": str(home)}
        for op in ("init", "init", "obsidian"):
            result = run(["--root", vault, op], env=env)
            self.assertEqual((result.returncode, result.stderr), (0, ""))
        value = json.loads(result.stdout)
        self.assertEqual(value["vault_path"], str(vault))
        self.assertTrue(value["portable_settings_exists"])
        self.assertTrue(value["portable_settings_safe"])
        self.assertTrue(value["home_exists"])
        self.assertEqual(value["canonical_memory_root"], str(vault / "brain"))
        self.assertEqual(value["derived_runtime_root"], str(vault / ".agent-brain"))
        gitignore = (vault / ".gitignore").read_text()
        self.assertTrue(all(rule in gitignore.splitlines() for rule in engine.GITIGNORE_RULES))

    def test_concurrent_captures_and_rebuild_readers(self):
        with ThreadPoolExecutor(max_workers=4) as workers:
            captures = list(workers.map(
                lambda i: self.native.remember(f"Concurrent {i}", "Synthetic parallel evidence."), range(4)
            ))
            rebuild = workers.submit(self.native.rebuild)
            reads = list(workers.map(lambda _: self.native.search("parallel"), range(4)))
            self.assertEqual(rebuild.result()["indexed"], 5)
        ids = {item["id"] for item in captures}
        self.assertTrue(all({item["id"] for item in result} == ids for result in reads))
        self.assertEqual(len(engine.verify_audit(self.native.control)["entries"]), 4)
        self.assertTrue(self.native.doctor()["ok"])

    def test_stdio_oracle_wire_bytes(self):
        data = (
            '{"id":"request","verb":"status"}\n'
            '{"id":7,"verb":"remember","args":{"title":"Read-only","content":"No write."}}\n'
            '{"id":8,"verb":"unsupported"}\n'
            '[]\nnot-json\n'
            '{"id":3,"verb":"recall","args":{"query":"unknown synthetic term"}}\n'
        )
        self.native.remember("Synthetic Example", "Some reversible evidence.")
        python = subprocess.run(
            [sys.executable, "-m", "staydbrain", "--root", str(self.native.root), "serve"],
            input=data, capture_output=True, text=True, timeout=10, check=True,
        )
        native = run(["--root", self.native.root, "serve"], input=data)
        self.assertEqual((native.returncode, native.stderr, native.stdout), (0, "", python.stdout))

    @unittest.skipUnless(sys.platform.startswith("linux"), "requires a filesystem accepting non-UTF-8 names")
    def test_cli_non_utf8_rebuild_keeps_sibling_sidecars(self):
        raw = Path(os.fsdecode(os.fsencode(self.root) + b"/vault-\xff"))
        sibling = self.root / "vault-�"
        # Exit the fixture writer before exercising a generation swap.
        for operation in [("init",), ("remember", "Non-UTF8 Vault Note", "Synthetic vault fixture.")]:
            subprocess.run([sys.executable, "-m", "staydbrain", "--root", raw, *operation],
                           check=True, capture_output=True, timeout=15)
        sibling_brain = NativeBrain.init(sibling)
        for suffix in ("-wal", "-shm", "-journal", ".new-shm"):
            Path(str(sibling_brain.db_path) + suffix).write_bytes(b"sibling sentinel")
        self.assertEqual(NativeBrain(raw).rebuild()["indexed"], 2)
        for suffix in ("-wal", "-shm", "-journal", ".new-shm"):
            self.assertEqual(Path(str(sibling_brain.db_path) + suffix).read_bytes(), b"sibling sentinel")

    def test_archive_order_uses_posix_relative_strings(self):
        self.native.remember("A B", "First synthetic page.")
        nested = self.native.remember("C", "Second synthetic page.")
        pages = self.native.brain_dir / "pages"
        (pages / "a").mkdir()
        (self.native.brain_dir / nested["path"]).rename(pages / "a/c.md")
        archives = [self.root / "python-order.zip", self.root / "rust-order.zip"]
        OracleBrain(self.native.root).export_archive(archives[0])
        self.native.call("export", archives[1])
        with zipfile.ZipFile(archives[0]) as left, zipfile.ZipFile(archives[1]) as right:
            self.assertEqual(left.namelist(), right.namelist())
            self.assertLess(right.namelist().index("brain/pages/a-b.md"),
                            right.namelist().index("brain/pages/a/c.md"))

    def test_native_fixture_rejects_mismatched_page_id(self):
        with self.assertRaisesRegex(engine.ValidationError, "page_id"):
            self.native.remember("Fixture title", "Synthetic text.", page_id="other-fixture")

    def test_shared_reduced_precision_front_matter(self):
        path = Path(__file__).resolve().parents[1] / "fixtures/reduced-iso-time.md"
        data = path.read_bytes()
        parsed = engine.parse(data.decode())
        target = self.native.brain_dir / "pages/reduced-iso-time.md"
        target.write_bytes(data)
        self.native.sync()
        self.assertEqual(self.native.entity("reduced-iso-time")["updated"], parsed.meta["updated"])

    def test_native_dream_lock_is_visible_to_python(self):
        lock = self.native.control / "dream.lock"
        fd = os.open(self.native.control, os.O_RDONLY)
        try:
            fcntl.flock(fd, fcntl.LOCK_EX)
            with subprocess.Popen([BINARY, "--root", str(self.native.root), "dream", "--dry-run"],
                                  stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
                try:
                    deadline = time.monotonic() + 5
                    while time.monotonic() < deadline:
                        if lock.exists() and lock.stat().st_size:
                            break
                        time.sleep(0.01)
                    self.assertEqual(int(lock.read_text()), process.pid)
                    with self.assertRaisesRegex(Exception, "already running"):
                        with engine.DreamLock(lock):
                            self.fail("Python acquired Rust's PID lock")
                finally:
                    fcntl.flock(fd, fcntl.LOCK_UN)
                    _, stderr = process.communicate(timeout=10)
                self.assertEqual((process.returncode, stderr), (0, ""))
        finally:
            os.close(fd)
        self.assertFalse(lock.exists())

    def test_doctor_waits_for_audit_flock_before_validating_head(self):
        from agent_brain.audit import append

        self.native.remember("Audit sample", "Synthetic audit evidence.")
        control = self.native.control
        head = control / "state/audit-head.json"
        old_head = head.read_bytes()
        append(control, at=utc_now(), action="fixture", object_hash="digest", detail={})
        committed_head = head.read_bytes()
        for command in ([BINARY], [sys.executable, "-m", "staydbrain"]):
            with (control / "audit.lock").open("rb") as advisory:
                fcntl.flock(advisory, fcntl.LOCK_EX)
                head.write_bytes(old_head)
                with subprocess.Popen([*command, "--root", str(self.native.root), "doctor"],
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as process:
                    try:
                        with self.assertRaises(subprocess.TimeoutExpired):
                            process.wait(timeout=0.15)
                        head.write_bytes(committed_head)
                    finally:
                        fcntl.flock(advisory, fcntl.LOCK_UN)
                        stdout, stderr = process.communicate(timeout=10)
                    self.assertEqual((process.returncode, stderr), (0, ""))
                    self.assertEqual(json.loads(stdout)["checks"]["audit_chain"], 2)

    def python_process(self, code):
        return subprocess.Popen(
            [sys.executable, "-c", code, self.native.root], stdin=subprocess.PIPE,
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True,
        )

    def ready(self, child, expected):
        self.assertTrue(select.select([child.stdout], [], [], 8)[0], expected)
        self.assertEqual(child.stdout.readline().strip(), expected)

    def signal(self, child):
        child.stdin.write("continue\n")
        child.stdin.flush()

    def test_python_and_native_rebuild_serialize_replacement_publication(self):
        self.native.remember("Rebuild fixture", "Local content.")
        python_code = """
import json
import sys
from agent_brain import Brain

brain = Brain(sys.argv[1])
populate = brain._populate

def pause(conn, parsed, rebuild):
    assert rebuild
    print("replacement open", flush=True)
    assert sys.stdin.readline()
    return populate(conn, parsed, rebuild)

brain._populate = pause
print(json.dumps(brain.rebuild()))
"""
        replacement = self.native.control / "index.sqlite3.new"
        with self.python_process(python_code) as python:
            try:
                self.ready(python, "replacement open")
                inode = replacement.stat().st_ino
                with subprocess.Popen([BINARY, "--root", str(self.native.root), "rebuild"],
                                      stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as rust:
                    try:
                        with self.assertRaises(subprocess.TimeoutExpired):
                            rust.wait(timeout=0.2)
                        self.assertEqual(replacement.stat().st_ino, inode)
                        self.signal(python)
                        py_out, py_err = python.communicate(timeout=10)
                        self.assertEqual((python.returncode, py_err, json.loads(py_out)), (0, "", {"indexed": 2, "deleted": 0}))
                    finally:
                        if python.poll() is None:
                            python.kill()
                        rust_out, rust_err = rust.communicate(timeout=12)
                    self.assertEqual((rust.returncode, rust_err, json.loads(rust_out)), (0, "", {"indexed": 2, "deleted": 0}))
            finally:
                if python.poll() is None:
                    python.kill()
        self.assertFalse(replacement.exists())
        self.assertTrue(self.native.doctor()["ok"])

    def test_dream_lock_serializes_mixed_stale_takeover_and_release(self):
        lock = self.native.control / "dream.lock"
        lock.write_text("2147483647")
        python_code = """
import sys
from pathlib import Path
from unittest.mock import patch
from agent_brain import dream

path = Path(sys.argv[1]) / ".agent-brain/dream.lock"
def pause(pid, signum):
    assert pid == 2147483647 and signum == 0
    print("stale check", flush=True)
    assert sys.stdin.readline()
    raise ProcessLookupError

with patch.object(dream.os, "kill", pause):
    with dream.DreamLock(path):
        print("python owns lock", flush=True)
        assert sys.stdin.readline()
"""
        command = [BINARY, "--root", str(self.native.root), "dream", "--dry-run"]
        with self.python_process(python_code) as python:
            try:
                self.ready(python, "stale check")
                with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as contender:
                    try:
                        with self.assertRaises(subprocess.TimeoutExpired):
                            contender.wait(timeout=0.2)
                        self.signal(python)
                        self.ready(python, "python owns lock")
                        _, errors = contender.communicate(timeout=10)
                    finally:
                        if contender.poll() is None:
                            contender.kill()
                    self.assertEqual(contender.returncode, 2)
                    self.assertIn("already running", errors)
                self.assertEqual(int(lock.read_text()), python.pid)

                # Simulate replacement of the pathname while Python still holds its old FD.
                lock.rename(lock.with_suffix(".old"))
                fd = os.open(self.native.control, os.O_RDONLY)
                try:
                    fcntl.flock(fd, fcntl.LOCK_EX)
                    with subprocess.Popen(command, stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True) as rust:
                        try:
                            deadline = time.monotonic() + 5
                            while time.monotonic() < deadline:
                                if lock.exists() and lock.stat().st_size:
                                    break
                                time.sleep(0.01)
                            self.assertEqual(int(lock.read_text()), rust.pid)
                            self.signal(python)
                            _, errors = python.communicate(timeout=10)
                            self.assertEqual((python.returncode, errors), (0, ""))
                            self.assertEqual(int(lock.read_text()), rust.pid)
                        finally:
                            fcntl.flock(fd, fcntl.LOCK_UN)
                            _, errors = rust.communicate(timeout=10)
                        self.assertEqual((rust.returncode, errors), (0, ""))
                finally:
                    os.close(fd)
            finally:
                if python.poll() is None:
                    python.kill()
        self.assertFalse(lock.exists())

    def test_audit_verification_is_read_only_and_distinguishes_lock_failure(self):
        control = self.native.control
        lock = control / "audit.lock"
        self.assertTrue(lock.is_file())
        with closing(sqlite3.connect(self.native.db_path)) as db:
            db.execute("PRAGMA journal_mode=DELETE").fetchone()
        self.native.db_path.chmod(0o400)
        lock.unlink()
        for doctor in (self.native.doctor, lambda: OracleBrain(self.native.root).doctor()):
            with self.subTest(doctor=doctor):
                self.assertEqual(doctor()["checks"]["audit_chain"], 0)
                self.assertFalse(lock.exists())
                self.assertEqual(self.native.db_path.stat().st_mode & 0o777, 0o400)
        lock.touch(mode=0o400)
        control.chmod(0o500)
        try:
            for doctor in (self.native.doctor, lambda: OracleBrain(self.native.root).doctor()):
                report = doctor()
                self.assertTrue(report["ok"], report)
                self.assertEqual(report["checks"]["audit_chain"], 0)
        finally:
            control.chmod(0o700)
        lock.unlink()
        lock.mkdir()
        for doctor in (self.native.doctor, lambda: OracleBrain(self.native.root).doctor()):
            report = doctor()
            self.assertIn("audit_lock_unavailable", report["issues"])
            self.assertNotIn("audit_chain_invalid", report["issues"])
            self.assertEqual(report["checks"]["audit_chain"], "unavailable")
        lock.rmdir()
        (control / "state/audit-head.json").write_text("{}")
        for doctor in (self.native.doctor, lambda: OracleBrain(self.native.root).doctor()):
            self.assertIn("audit_chain_invalid", doctor()["issues"])

    def test_python_publish_crash_boundary_cannot_replay_populated_old_wal(self):
        self.native.remember("Rename Boundary", "Canonical evidence for the rebuilt index.")
        path = self.native.db_path
        make_wal = """
import os, sqlite3, sys
from pathlib import Path

path = Path(sys.argv[1]) / ".agent-brain/index.sqlite3"
conn = sqlite3.connect(path)
conn.execute("PRAGMA journal_mode=WAL")
conn.execute("PRAGMA wal_autocheckpoint=0")
conn.execute("CREATE TABLE IF NOT EXISTS retired_schema (label TEXT)")
conn.execute("INSERT INTO retired_schema VALUES ('synthetic old WAL row')")
conn.commit()
os._exit(0)
"""
        interrupt = """
import os, sys
from unittest.mock import patch
from agent_brain import Brain

brain = Brain(sys.argv[1])
rename = os.replace
def boundary(source, target):
    if target == brain.db_path:
        if sys.argv[2] == "after":
            rename(source, target)
        os._exit(79)
    return rename(source, target)

with patch("agent_brain.brain.os.replace", side_effect=boundary):
    brain.rebuild()
"""
        sidecars = [path.with_name(path.name + suffix) for suffix in ("-wal", "-shm", "-journal")]
        for point in ("before", "after"):
            with self.subTest(point=point):
                subprocess.run([sys.executable, "-c", make_wal, self.native.root],
                               check=True, capture_output=True, timeout=10)
                self.assertGreater(sidecars[0].stat().st_size, 32)
                child = subprocess.run([sys.executable, "-c", interrupt, self.native.root, point],
                                       capture_output=True, timeout=10)
                self.assertEqual((child.returncode, child.stderr), (79, b""))
                self.assertFalse(any(sidecar.exists() for sidecar in sidecars))
                with closing(sqlite3.connect(path)) as conn:
                    old_schema = conn.execute(
                        "SELECT name FROM sqlite_master WHERE name = 'retired_schema'"
                    ).fetchone()
                    self.assertEqual(bool(old_schema), point == "before")
                    if old_schema:
                        self.assertGreater(conn.execute("SELECT count(*) FROM retired_schema").fetchone()[0], 0)
                    self.assertIsNotNone(conn.execute(
                        "SELECT id FROM pages WHERE slug = 'rename-boundary'"
                    ).fetchone())
        self.assertTrue(self.native.doctor()["ok"])

    def test_python_audit_rechecks_successful_and_torn_first_use_reads(self):
        from agent_brain import audit
        from agent_brain.util import atomic_write, exclusive_file_lock

        reference = self.native.control
        entry = audit.append(reference, at=utc_now(), action="fixture", object_hash="digest", detail={})
        log_bytes = (reference / "audit.jsonl").read_bytes()
        head_bytes = (reference / "state/audit-head.json").read_bytes()
        actual = audit._verify_locked

        for torn in (False, True):
            with self.subTest(torn=torn):
                control = self.root / f"legacy-{torn}"
                (control / "state").mkdir(parents=True)
                lock = control / "audit.lock"
                head = control / "state/audit-head.json"
                log = control / "audit.jsonl"
                attempts = 0

                def inspect(root):
                    nonlocal attempts
                    attempts += 1
                    if attempts != 1:
                        return actual(root)
                    self.assertFalse(lock.exists())
                    if not torn:
                        snapshot = actual(root)
                    with exclusive_file_lock(lock):
                        atomic_write(log, log_bytes)
                        if torn:
                            try:
                                actual(root)
                            except engine.ValidationError:
                                atomic_write(head, head_bytes)
                                raise
                            self.fail("initial snapshot should be torn")
                        atomic_write(head, head_bytes)
                    return snapshot

                with patch.object(audit, "_verify_locked", side_effect=inspect):
                    self.assertEqual(audit.verify(control)["entries"], [entry])
                self.assertEqual(attempts, 2)
