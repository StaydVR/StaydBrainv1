"""Compare the pinned wheel and native CLI on disposable, private copies.

Run locally with paths to the four inputs. Output contains counts and fixed
mismatch categories only. This script is intentionally excluded from CI.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import tomllib
import zipfile
from pathlib import Path


PROJECT = Path(__file__).resolve().parents[1]
MAINTENANCE_ORACLE = PROJECT / "tests/native/maintenance_oracle.py"
FIXED_INSTANT = "2026-12-04T00:30:00Z"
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


def environment(python_path=""):
    return {"PATH": os.defpath, "PYTHONHASHSEED": "0", "PYTHONPATH": str(python_path),
            "PYTHONDONTWRITEBYTECODE": "1"}


def observed_pair(commands, environments, workspace, counts, mismatch, category, *,
                  stdin=None, normalize_status=False):
    results = [subprocess.run(
        command, cwd=workspace, env=env, input=stdin, capture_output=True, timeout=60, check=False,
    ) for command, env in zip(commands, environments)]
    counts["comparisons"] += 1
    for channel in ("returncode", "stdout", "stderr"):
        left, right = (getattr(result, channel) for result in results)
        if channel == "stdout" and normalize_status and not any(result.returncode for result in results):
            def normalize(data):
                value = json.loads(data)
                value["root"] = "<vault>"
                return json.dumps(value, indent=2, sort_keys=True).encode() + b"\n"
            left, right = normalize(left), normalize(right)
        if left != right:
            mismatch[category + " " + channel] = mismatch.get(category + " " + channel, 0) + 1
    return results


def select_queries(root, vocabulary):
    words = sorted({word for word, _ in vocabulary if word.isalpha() and len(word) >= 6},
                   key=lambda word: hashlib.sha256(word.encode()).digest())
    ordinary = words[:11]
    with sqlite3.connect((root / ".agent-brain/index.sqlite3").as_uri() + "?mode=ro", uri=True) as db:
        bodies = db.execute("SELECT body FROM chunks ORDER BY id LIMIT 40").fetchall()
    phrases = []
    for (body,) in bodies:
        match = re.search(r"\b([^\W\d_]{4,})[ ]+([^\W\d_]{4,})\b", body)
        if match:
            phrases.append(match[0])
        if len(phrases) == 6:
            break
    fallback = [word + " zzsyntheticabsentword" for word in ordinary[:4]]
    typos = [word + word[-1] for word in ordinary[:6]]
    return [(label, query) for label, group in [
        ("single", ordinary), ("multi_word", phrases), ("any_terms", fallback), ("typo", typos)
    ] for query in group]


def maintenance(driver, wheel, workspace, source, policy, operation, counts, mismatch):
    oracle = wheel if policy == "tag-gated" else PROJECT / "src"
    with tempfile.TemporaryDirectory(prefix="maintenance-", dir=workspace) as directory:
        roots = [Path(directory) / name for name in ("python", "rust")]
        for root in roots:
            safe_copy(source, root, DISPOSABLE)
            # The source backups are disposable. A fresh nightly still needs
            # the empty directory init provides in a real vault.
            (root / ".agent-brain/backups").mkdir()
        category = operation + " " + policy
        commands = [[sys.executable, MAINTENANCE_ORACLE], [driver]]

        def run(verb, label):
            return observed_pair(
                [[*tool, root, FIXED_INSTANT, verb, policy] for tool, root in zip(commands, roots)],
                [environment(oracle), environment()], workspace, counts, mismatch, label,
            )

        if operation == "nightly" and any(result.returncode for result in run("rebuild", category + " rebuild")):
            counts["maintenance_errors"] += 1
            return
        results = run(operation, category)
        counts["maintenance_calls"] += 1
        counts["maintenance_errors"] += int(any(result.returncode for result in results))
        if corpus(roots[0]) != corpus(roots[1]):
            mismatch[category + " canonical bytes"] = 1
        if operation == "nightly":
            for relative in (".agent-brain/audit.jsonl", ".agent-brain/state/audit-head.json"):
                left, right = (root / relative for root in roots)
                if left.exists() != right.exists() or (left.exists() and left.read_bytes() != right.read_bytes()):
                    mismatch[category + " audit bytes"] = mismatch.get(category + " audit bytes", 0) + 1
            left, right = map(index_snapshot, roots)
            for key in left:
                if left[key] != right[key]:
                    mismatch[category + " SQLite " + key] = 1


def contrast(binary, driver, wheel, workspace, source):
    roots = [workspace / name for name in ("python", "rust")]
    for root in roots:
        safe_copy(source, root, DISPOSABLE)
    before = [corpus(root) for root in roots]
    counts = {"canonical_files": len(before[0]), "queries": 0, "comparisons": 0,
              "multi_word_queries": 0, "any_terms_fallbacks": 0, "typo_recoveries": 0,
              "entities": 0, "maintenance_calls": 0, "maintenance_errors": 0}
    mismatch = {}
    commands = [[sys.executable, "-m", "staydbrain"], [str(binary)]]
    environments = [environment(wheel), environment()]

    def pair(*args, stdin=None, category=None):
        return observed_pair(
            [[*command, "--root", str(root), *args] for command, root in zip(commands, roots)],
            environments, workspace, counts, mismatch, category or args[0], stdin=stdin,
            normalize_status=args[0] == "status",
        )

    rebuilt = pair("rebuild")
    if [corpus(root) for root in roots] != before:
        mismatch["canonical mutation"] = 1
    if not any(result.returncode for result in rebuilt):
        left, right = map(index_snapshot, roots)
        for key in left:
            if left[key] != right[key]:
                mismatch["SQLite " + key] = 1
        if left["integrity"] != [("ok",)] or right["integrity"] != [("ok",)]:
            mismatch["SQLite integrity"] = 1
        pair("doctor")
        pair("status")
        pair("delta", "2000-01-01T00:00:00Z")
        for label, query in select_queries(roots[0], left["vocabulary"]):
            counts["queries"] += 1
            counts["multi_word_queries"] += int(label in {"multi_word", "any_terms"})
            requests = [dict(id=i, verb=verb, args={"query": query})
                        for i, verb in enumerate(("recall", "synthesize", "context-pack"))]
            stdin = "".join(json.dumps(request) + "\n" for request in requests).encode()
            oracle, native = pair("serve", stdin=stdin, category=label)
            if oracle.returncode == 0 and native.returncode == 0:
                reply = json.loads(native.stdout.splitlines()[0])
                items = reply.get("result", [])
                if label == "any_terms":
                    counts["any_terms_fallbacks"] += int(any(item["stages"] == ["any_terms"] for item in items))
                if label == "typo":
                    counts["typo_recoveries"] += int(any(item["query_analysis"]["corrected_terms"] for item in items))
        entities = [row[0] for row in left["pages"] if row[-1] == 0][:8]
        if entities:
            stdin = "".join(json.dumps(dict(id=i, verb="entity", args={"id": entry})) + "\n"
                            for i, entry in enumerate(entities)).encode()
            pair("serve", stdin=stdin, category="entity")
            counts["entities"] = len(entities)
        maintenance(driver, wheel, workspace, source, "standalone", "dream", counts, mismatch)
        for policy in ("standalone", "tag-gated"):
            maintenance(driver, wheel, workspace, source, policy, "nightly", counts, mismatch)
    else:
        mismatch["rebuild failed"] = 1
        counts["rebuild_exit"] = [result.returncode for result in rebuilt]
    for root in roots:
        shutil.rmtree(root)
    return counts | {"mismatch_counts": mismatch}

def run(binary, wheel_input, memory_input, curated_input):
    driver = binary.parent / "examples/oracle_driver"
    if not driver.is_file():
        raise UnsafeFixture("missing native maintenance differential driver")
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
        first = contrast(binary, driver, wheel, root, memory)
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
        second = contrast(binary, driver, wheel, root, memory)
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
    return int(any(value.get("mismatch_counts") for value in report.values()))


if __name__ == "__main__":
    raise SystemExit(main(sys.argv[1:]))
