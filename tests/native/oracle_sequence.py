"""Run a deterministic Python oracle sequence for the native integration test."""

import itertools
import json
import sys
import uuid
from datetime import UTC, date, datetime
from pathlib import Path

from agent_brain import brain, dream, nightly


INSTANT = datetime(2026, 11, 16, 0, 30, tzinfo=UTC)
STAMP = "2026-11-16T00:30:00Z"


class FixedDateTime(datetime):
    @classmethod
    def now(cls, tz=None):
        return INSTANT.replace(tzinfo=None) if tz is None else INSTANT.astimezone(tz)


def run(root):
    brain.datetime = dream.datetime = nightly.datetime = FixedDateTime
    brain.utc_now = dream.utc_now = lambda: STAMP
    counter = itertools.count()
    brain.Brain._new_id = staticmethod(lambda: str(uuid.uuid5(uuid.NAMESPACE_OID, str(next(counter)))))
    vault = brain.Brain.init(root)
    result = []
    result.append(vault.remember("Café evidence", "An ordinary briefing phrase.\nSecond line."))
    result.append(vault.remember("Checklist", "An ordinary briefing checklist."))
    items = vault.search("ordinary briefing")
    result.extend([items, vault.brief("ordinary briefing"), vault.context_pack("ordinary briefing")])
    citation = items[0]["citation"]
    result.append(vault.verify_citation(citation))
    path = root / citation["path"]
    path.write_bytes(path.read_bytes() + b"Extra line.\n")
    result.extend([vault.verify_citation(citation), vault.sync(), vault.forget("checklist")])
    result.append(vault.delta("2000-01-01T00:00:00Z"))
    result.append(dream.run_dream(vault, dry_run=True))
    for _ in range(2):
        result.append(nightly.run_nightly(vault, (nightly.FakeOpsAdapter(),), day=date(2026, 11, 15)))
    result.extend([vault.rebuild(), vault.doctor()])
    return result


if __name__ == "__main__":
    print(json.dumps(run(Path(sys.argv[1])), sort_keys=True))
