from __future__ import annotations

import json
import fcntl
import os
import stat
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Iterator

from .errors import SecurityError, ValidationError
from .util import append_durable, atomic_write, exclusive_file_lock, fsync_directory, json_bytes, reject_symlink_chain, sha256


GENESIS = "0" * 64


def _payload(entry: dict[str, Any]) -> bytes:
    return json.dumps(entry, sort_keys=True, separators=(",", ":"), ensure_ascii=True).encode()


def paths(control: Path) -> tuple[Path, Path]:
    return control / "audit.jsonl", control / "state" / "audit-head.json"


class AuditLockError(ValidationError):
    """The chain cannot be inspected while its advisory lock is unavailable."""


def _writer_lock(control: Path):
    path = control / "audit.lock"
    reject_symlink_chain(path, control)
    return exclusive_file_lock(path)


def initialize(control: Path) -> None:
    with _writer_lock(control):
        fsync_directory(control)


@contextmanager
def _shared_lock(control: Path) -> Iterator[bool]:
    path = control / "audit.lock"
    try:
        reject_symlink_chain(path, control)
        fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    except FileNotFoundError:
        yield False
        return
    except (OSError, SecurityError) as exc:
        raise AuditLockError("audit lock cannot be acquired") from exc
    try:
        try:
            if not stat.S_ISREG(os.fstat(fd).st_mode):
                raise OSError("audit lock is not a regular file")
            fcntl.flock(fd, fcntl.LOCK_SH)
        except OSError as exc:
            raise AuditLockError("audit lock cannot be acquired") from exc
        yield True
    finally:
        os.close(fd)


def verify(control: Path) -> dict[str, Any]:
    with _shared_lock(control) as held:
        if held:
            return _verify_locked(control)
    # A legacy vault can gain its first writer during this inspection.
    try:
        snapshot = _verify_locked(control)
    except (OSError, SecurityError, ValidationError):
        with _shared_lock(control) as held:
            if held:
                return _verify_locked(control)
        raise
    with _shared_lock(control) as held:
        return _verify_locked(control) if held else snapshot


def _verify_locked(control: Path) -> dict[str, Any]:
    log_path, head_path = paths(control)
    for path in (log_path, head_path):
        reject_symlink_chain(path, control)
    previous = GENESIS
    entries: list[dict[str, Any]] = []
    if log_path.exists():
        try:
            lines = log_path.read_bytes().splitlines()
        except OSError as exc:
            raise ValidationError("audit log is unreadable") from exc
        for expected, line in enumerate(lines, 1):
            try:
                entry = json.loads(line)
            except (UnicodeDecodeError, json.JSONDecodeError) as exc:
                raise ValidationError("audit log is malformed") from exc
            required = {"seq", "at", "action", "object_hash", "detail", "prev_hash", "event_hash"}
            if not isinstance(entry, dict) or set(entry) != required or entry["seq"] != expected:
                raise ValidationError("audit log sequence is invalid")
            claimed = entry.pop("event_hash")
            computed = sha256(_payload(entry))
            entry["event_hash"] = claimed
            if entry["prev_hash"] != previous or claimed != computed:
                raise ValidationError("audit log hash chain is invalid")
            previous = claimed
            entries.append(entry)
    if not head_path.exists():
        if entries:
            raise ValidationError("audit head is missing")
        return {"ok": True, "entries": [], "head": GENESIS}
    try:
        head = json.loads(head_path.read_text(encoding="ascii"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise ValidationError("audit head is malformed") from exc
    if head != {"seq": len(entries), "event_hash": previous}:
        raise ValidationError("audit truncation or head tampering detected")
    return {"ok": True, "entries": entries, "head": previous}


def append(control: Path, *, at: str, action: str, object_hash: str, detail: dict[str, Any]) -> dict[str, Any]:
    with _writer_lock(control):
        state = _verify_locked(control)
        entry: dict[str, Any] = {
            "seq": len(state["entries"]) + 1, "at": at, "action": action,
            "object_hash": object_hash, "detail": detail, "prev_hash": state["head"],
        }
        entry["event_hash"] = sha256(_payload(entry))
        log_path, head_path = paths(control)
        append_durable(log_path, _payload(entry) + b"\n")
        atomic_write(head_path, json_bytes({"seq": entry["seq"], "event_hash": entry["event_hash"]}))
        return entry
