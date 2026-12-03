"""Compare the pinned wheel and native CLI on disposable, private copies.

Run locally with paths to the four inputs. Output contains counts and fixed
mismatch categories only. This script is intentionally excluded from CI.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import tomllib
import zipfile
from pathlib import Path


WHEEL_SHA256 = "e1515fde17c4c16983d1f0e28cd27facdc18c9751cf03fd9f0da2c30be6d1b5a"
TABLES = {
    "pages": "id,slug,path,title,type,created,updated,body,content_hash,storage_tier,deleted",
    "links": "*", "facts": "*", "chunks": "*", "pages_fts": "*", "chunks_fts": "*",
    "vocabulary": "*", "audit": "*", "source_checkpoints": "*",
}
DISPOSABLE = shutil.ignore_patterns("index.sqlite3*", ".git", "__pycache__", "backups")


def safe_copy(source, target, ignore):
    shutil.copytree(source, target, symlinks=True, ignore=ignore)
    if any(path.is_symlink() for path in target.rglob("*")):
        raise UnsafeFixture("copy contains symlinks")


class UnsafeFixture(Exception):
    pass


def corpus(root):
    return {path.relative_to(root): hashlib.sha256(path.read_bytes()).digest()
            for path in (root / "brain").rglob("*.md") if path.is_file()}


def configuration(root):
    path = root / ".agent-brain/config.toml"
    if not path.is_file():
        raise UnsafeFixture("copy is missing engine config")
    config = tomllib.loads(path.read_text())
    state = root / ".agent-brain/state/sources.json"
    if config.get("allowlisted_roots") or (state.exists() and json.loads(state.read_bytes())):
        raise UnsafeFixture("copy has external source configuration")
    return config


def index_snapshot(root):
    uri = (root / ".agent-brain/index.sqlite3").as_uri() + "?mode=ro"
    with sqlite3.connect(uri, uri=True) as db:
        snapshot = {key: sorted(db.execute(f"SELECT {columns} FROM {key}"), key=repr)
                    for key, columns in TABLES.items()}
        snapshot.update(
            user_version=list(db.execute("PRAGMA user_version")),
            integrity=list(db.execute("PRAGMA integrity_check")),
            schema=list(db.execute("SELECT name,type,sql FROM sqlite_master ORDER BY name")),
        )
    return snapshot


def contrast(binary, wheel, workspace, source):
    roots = [workspace / name for name in ("python", "rust")]
    for root in roots:
        safe_copy(source, root, DISPOSABLE)
    before = [corpus(root) for root in roots]
    output = {"canonical_files": len(before[0]), "queries": 0, "comparisons": 0}
    mismatch = set()

    def pair(*args):
        commands = [[sys.executable, "-m", "staydbrain"], [str(binary)]]
        results = []
        for index, (command, root) in enumerate(zip(commands, roots)):
            env = {"PATH": os.defpath, "PYTHONHASHSEED": "0", "PYTHONPATH": str(wheel) if index == 0 else "",
                   "PYTHONDONTWRITEBYTECODE": "1"}
            results.append(subprocess.run(
                [*command, "--root", str(root), *args], cwd=workspace, env=env,
                capture_output=True, timeout=60, check=False,
            ))
        for channel in ("returncode", "stdout", "stderr"):
            if getattr(results[0], channel) != getattr(results[1], channel):
                mismatch.add(f"{args[0]} {channel}")
        output["comparisons"] += 1
        return [item.returncode for item in results]

    rebuilt = pair("rebuild")
    if [corpus(root) for root in roots] != before:
        mismatch.add("canonical mutation")
    if rebuilt == [0, 0]:
        left, right = map(index_snapshot, roots)
        for key in left:
            if left[key] != right[key]:
                mismatch.add(f"SQLite {key}")
        if left["integrity"] != [("ok",)] or right["integrity"] != [("ok",)]:
            mismatch.add("SQLite integrity")
        pair("doctor")
        pair("delta", "2000-01-01T00:00:00Z")
        terms = sorted({word for word, _ in left["vocabulary"] if word.isalpha()},
                       key=lambda word: hashlib.sha256(word.encode()).digest())[:11]
        output["queries"] = len(terms)
        for term in terms:
            pair("search", term, "--limit", "5")
            pair("brief", term, "--limit", "5")
            pair("context-pack", term)
    else:
        mismatch.add("rebuild failed")
        output["rebuild_exit"] = rebuilt
    for root in roots:
        shutil.rmtree(root)
    return output | {"mismatch_categories": sorted(mismatch)}


def run(binary, wheel_input, memory_input, curated_input):
    # Explicitly avoid a caller-supplied TMPDIR inside a checkout.
    with tempfile.TemporaryDirectory(prefix="staydbrain-private-", dir="/tmp") as directory:
        root = Path(directory).resolve()
        memory = root / "memory"
        curated = root / "curated"
        wheel = root / "wheel"
        if hashlib.sha256(wheel_input.read_bytes()).hexdigest() != WHEEL_SHA256:
            raise UnsafeFixture("wheel digest mismatch")
        with zipfile.ZipFile(wheel_input) as archive:
            archive.extractall(wheel)
        safe_copy(memory_input, memory, DISPOSABLE)
        safe_copy(curated_input, curated, shutil.ignore_patterns(
            "memory", ".git", "engine", "__pycache__", "backups", "target",
        ))
        config = configuration(memory)
        mirror = memory / "brain/sources/curated"
        if mirror.exists():
            shutil.rmtree(mirror)
        first = contrast(binary, wheel, root, memory)
        # Execute only the existing in-memory mirror producer on the private copy.
        os.environ["HAVEN_BRAIN_DIR"] = str(curated)
        sys.dont_write_bytecode = True
        sys.path[:0] = [str(wheel), str(curated / "tools")]
        import brain
        import staydbrain_adapters
        from agent_brain.security import scan

        limit = config.get("max_ingest_bytes", 1_048_576)
        pages = brain.load_pages(include_feeds=False)
        files, withheld = staydbrain_adapters.build_mirror(
            pages, staydbrain_adapters.Scrubber(), lambda data: scan(data, limit),
        )
        mirror.mkdir(parents=True)
        for name, data in files.items():
            if Path(name).name != name:
                raise UnsafeFixture("unsafe mirror name")
            (mirror / name).write_bytes(data)
        second = contrast(binary, wheel, root, memory)
        return {
            "memory_without_mirror": first,
            "memory_with_regenerated_mirror": second,
            "curated_mirror_input": {"markdown_files": len(list(curated.rglob("*.md"))),
                                     "mirror_files": len(files), "mirror_withheld": len(withheld)},
        }


def main(args):
    if len(args) != 4:
        print("usage: private_rust_differential.py NATIVE WHEEL MEMORY_DIRECTORY CURATED_DIRECTORY")
        return 2
    try:
        # A copied Python adapter should never send its diagnostics to the caller.
        from contextlib import redirect_stderr, redirect_stdout
        with open(os.devnull, "w") as muted, redirect_stdout(muted), redirect_stderr(muted):
            report = run(*(Path(path).resolve(strict=True) for path in args))
    except UnsafeFixture as error:
        print(json.dumps({"mismatch_categories": [str(error)]}))
        return 1
    except Exception as error:
        print(json.dumps({"mismatch_categories": ["fixture or tool failure"], "error_type": type(error).__name__}))
        return 1
    print(json.dumps(report, indent=2, sort_keys=True))
    return int(any(value.get("mismatch_categories") for value in report.values()))


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
