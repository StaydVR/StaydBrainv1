"""Drive the standalone or wheel maintenance API with a fixed UTC instant."""

import json
import sqlite3
import sys
from datetime import UTC, datetime
from pathlib import Path
from zoneinfo import ZoneInfo

from agent_brain import brain, dream, nightly
from agent_brain.errors import AgentBrainError


def main(root, now, operation, _policy):
    instant = datetime.fromisoformat(now.replace("Z", "+00:00"))

    class Fixed(datetime):
        @classmethod
        def now(cls, tz=None):
            return instant.replace(tzinfo=None) if tz is None else instant.astimezone(tz)

    stamp = instant.astimezone(UTC).isoformat(timespec="seconds").replace("+00:00", "Z")
    brain.datetime = dream.datetime = nightly.datetime = Fixed
    brain.utc_now = dream.utc_now = lambda: stamp
    vault = brain.Brain(Path(root))
    try:
        if operation == "rebuild":
            value = vault.rebuild()
        elif operation == "dream":
            value = dream.run_dream(vault, dry_run=True)
        elif operation == "nightly":
            value = nightly.run_nightly(vault, ())
        elif operation == "repair":
            value = nightly.repair_easy(vault, (), instant.date())
        elif operation == "schedule":
            config = vault.config()
            value = {
                "local_day": instant.astimezone(ZoneInfo(config.nightly_timezone)).date().isoformat(),
                "next_run": nightly.next_run(config, instant).isoformat(),
            }
        else:
            raise ValueError("unsupported fixture operation")
        print(json.dumps(value, sort_keys=True, indent=2))
        return 0
    except (AgentBrainError, OSError, ValueError, TypeError, sqlite3.Error) as error:
        print(json.dumps({"ok": False, "error": {"type": type(error).__name__, "message": str(error)}},
                         sort_keys=True), file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main(*sys.argv[1:]))
