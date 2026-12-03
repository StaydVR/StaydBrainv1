"""Compare the native CLI with the synthetic Python oracle."""

from __future__ import annotations

import json
import shutil
import sqlite3
import subprocess
import sys
import tempfile
from pathlib import Path

from retrieval_benchmark import FIXTURES, QUERIES, _write_fixtures


def invoke(binary, root, *args, stdin=None):
    return subprocess.run([str(binary), "--root", str(root), *args], input=stdin,
                          capture_output=True, timeout=30, check=False)


def metrics(ranks):
    return {
        "recall_at_1": round(sum(rank == 1 for rank in ranks) / len(ranks), 6),
        "recall_at_3": round(sum(rank is not None and rank <= 3 for rank in ranks) / len(ranks), 6),
        "mrr": round(sum(1 / rank for rank in ranks if rank) / len(ranks), 6),
    }


def differential(binary):
    mismatches = set()
    with tempfile.TemporaryDirectory(prefix="staydbrain-differential-") as tmp:
        python_root = Path(tmp).resolve() / "python"
        rust_root = Path(tmp).resolve() / "rust"
        oracle = _write_fixtures(python_root)
        shutil.copytree(python_root, rust_root, ignore=shutil.ignore_patterns("index.sqlite3*"))
        result = invoke(binary, rust_root, "rebuild")
        if result.returncode != 0 or result.stderr or json.loads(result.stdout)["indexed"] != len(FIXTURES):
            raise AssertionError("synthetic native rebuild failed")
        ranks = {"python": [], "rust": []}
        for query, expected in QUERIES:
            for verb, oracle_output in [
                (("search", query, "--limit", "3"), oracle.search(query, 3)),
                (("brief", query, "--limit", "3"), oracle.brief(query, 3)),
                (("context-pack", query), oracle.context_pack(query)),
            ]:
                result = invoke(binary, rust_root, *verb)
                if result.returncode != 0 or result.stderr:
                    mismatches.add(verb[0] + ": exit/stderr")
                    continue
                native = json.loads(result.stdout)
                if native != oracle_output:
                    mismatches.add(verb[0] + ": parsed results")
                    fields = (zip(native, oracle_output) if isinstance(native, list) else [(native, oracle_output)])
                    for left, right in fields:
                        mismatches.update(f"{verb[0]}: {k}" for k in left.keys() | right.keys() if left.get(k) != right.get(k))
                if result.stdout != (json.dumps(oracle_output, indent=2, sort_keys=True) + "\n").encode():
                    mismatches.add(verb[0] + ": wire bytes")
                if verb[0] == "search":
                    for name, rows in [("python", oracle_output), ("rust", native)]:
                        ranks[name].append(next((i for i, row in enumerate(rows, 1) if row["slug"] == expected), None))
        with sqlite3.connect(rust_root / ".agent-brain/index.sqlite3") as conn:
            if conn.execute("PRAGMA integrity_check").fetchone()[0] != "ok":
                mismatches.add("index integrity")
        report = {
            "fixtures": len(FIXTURES), "queries": len(QUERIES), "comparisons": 3 * len(QUERIES),
            "ranks": ranks, "metrics": {engine: metrics(values) for engine, values in ranks.items() if values},
            "mismatch_categories": sorted(mismatches),
        }
    return report


if __name__ == "__main__":
    result = differential(Path(sys.argv[1]).resolve(strict=True))
    print(json.dumps(result, indent=2, sort_keys=True))
    thresholds = {"recall_at_1": 0.80, "recall_at_3": 0.95, "mrr": 0.85}
    passed = (not result["mismatch_categories"]
              and result["ranks"]["python"] == result["ranks"]["rust"]
              and all(result["metrics"]["rust"][metric] >= floor for metric, floor in thresholds.items()))
    raise SystemExit(0 if passed else 1)
