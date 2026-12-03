"""Bounded, one-request stdio client for a pinned local StaydBrain executable."""

from __future__ import annotations

import hashlib
import hmac
import json
import os
import selectors
import signal
import stat
import subprocess
import tempfile
import time
from contextlib import contextmanager
from pathlib import Path
from typing import Any, Iterator

from .plugin import PluginConfigError, PluginValidationError

MAX_INPUT = 32_768
MAX_OUTPUT = 1_048_576
MAX_BINARY = 128 * 1024 * 1024
TIMEOUT = 5.0


class SecurityError(ValueError):
    """The engine refused unsafe content."""


class ValidationError(ValueError):
    """The engine refused invalid arguments or vault state."""


class NativeBackendError(RuntimeError):
    """The executable or transport failed without a usable reply."""


class NativeBrain:
    def __init__(self, root: Path, executable: Path, expected_digest: str):
        self.root = root
        self.executable = executable
        self.expected_digest = expected_digest

    @contextmanager
    def _verified_copy(self) -> Iterator[Path]:
        with tempfile.TemporaryDirectory(prefix="staydbrain-native-") as directory:
            verified = Path(directory).resolve() / "staydbrain"
            self._copy_and_verify(verified)
            yield verified

    def _copy_and_verify(self, verified: Path) -> None:
        try:
            path = self.executable
            if not path.is_absolute() or path.resolve(strict=True) != path:
                raise PluginConfigError("Rust executable must be an absolute, resolved path")
            # A shared writable directory can replace the checked executable by name.
            for parent in path.parents:
                info = parent.stat()
                if (info.st_uid not in {0, os.getuid()}
                        or (info.st_mode & 0o022 and not info.st_mode & stat.S_ISVTX)):
                    raise PluginConfigError("Rust executable directory is unsafe")
            with (os.fdopen(os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK), "rb") as handle,
                  verified.open("xb") as target):
                info = os.fstat(handle.fileno())
                if (not stat.S_ISREG(info.st_mode) or info.st_mode & 0o022
                        or info.st_uid not in {0, os.getuid()} or not os.access(path, os.X_OK)
                        or info.st_size > MAX_BINARY):
                    raise PluginConfigError("Rust executable is unsafe")
                digest = hashlib.sha256()
                remaining = MAX_BINARY
                while chunk := handle.read(min(remaining + 1, 128 * 1024)):
                    remaining -= len(chunk)
                    if remaining < 0:
                        raise PluginConfigError("Rust executable is too large")
                    digest.update(chunk)
                    target.write(chunk)
                if not hmac.compare_digest(digest.hexdigest(), self.expected_digest):
                    raise PluginConfigError("Rust executable digest does not match")
            verified.chmod(0o500)
        except (OSError, RuntimeError, ValueError) as exc:
            if isinstance(exc, PluginConfigError):
                raise
            raise PluginConfigError("Rust executable cannot be verified") from exc

    def _call(self, verb: str, args: dict[str, Any], expected_type: type, *, write: bool = False) -> Any:
        wire = (json.dumps({"id": 1, "verb": verb, "args": args}, ensure_ascii=True) + "\n").encode()
        if len(wire) > MAX_INPUT:
            raise PluginValidationError("Native request is too large")
        with self._verified_copy() as executable:
            body = self._spawn(executable, wire, write)
        try:
            response = json.loads(body)
        except (OSError, ValueError, subprocess.SubprocessError) as exc:
            raise NativeBackendError("Native transport failed") from exc
        if (not isinstance(response, dict) or type(response.get("id")) is not int
                or response["id"] != 1 or type(response.get("ok")) is not bool):
            raise NativeBackendError("Invalid native reply")
        if response["ok"]:
            result = response.get("result")
            if not isinstance(result, expected_type):
                raise NativeBackendError("Invalid native result")
            return result
        error = response.get("error")
        error_type = error.get("type") if isinstance(error, dict) else None
        if error_type == "SecurityError":
            raise SecurityError("Native scan rejected input")
        if error_type == "ValidationError":
            raise ValidationError("Native validation failed")
        raise NativeBackendError("Native operation failed")

    def _spawn(self, executable: Path, wire: bytes, write: bool) -> bytes:
        argv = [str(executable), "--root", str(self.root), "serve"]
        if write:
            argv.append("--allow-write")
        deadline = time.monotonic() + TIMEOUT
        try:
            with subprocess.Popen(
                argv, stdin=subprocess.PIPE, stdout=subprocess.PIPE, stderr=subprocess.DEVNULL,
                start_new_session=True, env={"PATH": os.defpath, "TZ": os.environ.get("TZ", "UTC")},
            ) as child:
                try:
                    body = _exchange(child, wire, deadline)
                    if child.wait(timeout=max(0, deadline - time.monotonic())) != 0:
                        raise NativeBackendError("Native process did not exit successfully")
                    return body
                except BaseException:
                    if child.poll() is None:
                        try:
                            os.killpg(child.pid, signal.SIGKILL)
                        except ProcessLookupError:
                            pass
                        child.wait()
                    raise
        except (OSError, subprocess.SubprocessError) as exc:
            raise NativeBackendError("Native transport failed") from exc

    def search(self, query: str, limit: int = 10) -> list:
        return self._call("recall", {"query": query, "limit": limit}, list)

    def brief(self, query: str, limit: int = 5) -> dict:
        return self._call("synthesize", {"query": query, "limit": limit}, dict)

    def entity(self, reference: str) -> dict:
        return self._call("entity", {"id": reference}, dict)

    def status(self) -> dict:
        value = self._call("status", {}, dict)
        if type(value.get("pages")) is not int or not isinstance(value.get("integrity"), str):
            raise NativeBackendError("Invalid native status")
        return value

    def verify_citation(self, citation: dict) -> dict:
        value = self._call("citation-verify", {"citation": citation}, dict)
        valid, stale = value.get("valid"), value.get("stale")
        if type(valid) is not bool or type(stale) is not bool or valid == stale:
            raise NativeBackendError("Invalid native citation verification")
        return value

    def remember(self, title: str, content: str, *, page_type: str, tags: list[str],
                 source: str, status: str) -> dict:
        if (page_type, source, status) != ("note", "direct_user_statement", "pending_review"):
            raise PluginValidationError("Unsupported native capture provenance")
        value = self._call("capture-pending-review", {"title": title, "content": content, "tags": tags}, dict, write=True)
        if (value.get("status") != "pending_review"
                or any(not isinstance(value.get(key), str) for key in ("id", "slug", "path", "sha256"))):
            raise NativeBackendError("Invalid native capture result")
        return value


def _exchange(child: subprocess.Popen, wire: bytes, deadline: float) -> bytes:
    output = bytearray()
    pending = memoryview(wire)
    with selectors.DefaultSelector() as selector:
        os.set_blocking(child.stdin.fileno(), False)
        os.set_blocking(child.stdout.fileno(), False)
        selector.register(child.stdin, selectors.EVENT_WRITE)
        selector.register(child.stdout, selectors.EVENT_READ)
        while selector.get_map():
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise NativeBackendError("Native transport timed out")
            for key, _ in selector.select(remaining):
                if key.fileobj is child.stdin:
                    try:
                        written = os.write(key.fd, pending)
                    except BlockingIOError:
                        continue
                    pending = pending[written:]
                    if not pending:
                        selector.unregister(key.fileobj)
                        child.stdin.close()
                else:
                    try:
                        data = os.read(key.fd, 65_536)
                    except BlockingIOError:
                        continue
                    if not data:
                        selector.unregister(key.fileobj)
                    elif len(output) + len(data) > MAX_OUTPUT:
                        raise NativeBackendError("Native response is too large")
                    else:
                        output.extend(data)
    if not output.endswith(b"\n") or output.count(b"\n") != 1:
        raise NativeBackendError("Native transport expected one response line")
    return bytes(output)
