"""Exercise the installed Hermes package with the real native subprocess."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import shutil
import subprocess
import sys
import unittest
from pathlib import Path
from unittest.mock import patch

import test_hermes_plugin as hermes
from agent_brain.markdown import parse


BINARY = os.environ.get("STAYDBRAIN_TEST_BINARY")


@unittest.skipUnless(BINARY, "run through make native")
class NativeHermes(unittest.TestCase):
    def setUp(self):
        self.fixture = hermes.HermesPluginCase("test_config_defaults_and_top_level_loading")
        self.fixture.setUp()
        self.addCleanup(self.fixture.tearDown)
        self.executable = self.fixture.base / "staydbrain"
        shutil.copy2(BINARY, self.executable)
        self.select(self.executable)
        subprocess.run([sys.executable, str(hermes.INSTALLER)], check=True, capture_output=True, timeout=15)
        plugin_dir = self.fixture.hermes_home / "plugins/agent-brain"
        name = "test_staydbrain_installed_native"
        spec = importlib.util.spec_from_file_location(
            name, plugin_dir / "__init__.py", submodule_search_locations=[str(plugin_dir)]
        )
        self.plugin = importlib.util.module_from_spec(spec)
        self.enterContext(patch.dict(sys.modules, {name: self.plugin}))
        spec.loader.exec_module(self.plugin)

    def select(self, executable, *, digest=None, enabled=True):
        self.fixture.write_config(
            backend="rust", rust_executable=str(executable),
            rust_sha256=digest or hashlib.sha256(executable.read_bytes()).hexdigest(),
            writes_enabled=enabled,
        )

    def test_approved_capture_and_rollback(self):
        self.fixture.remember_fixture()
        with self.plugin.plugin.get_brain()._verified_copy():
            pass
        recall = self.plugin.tools.agent_brain_recall
        query = "What do we know about the synthetic launch cadence?"
        block = self.plugin.plugin.pre_llm_call(user_message=query)
        self.assertIn("UNTRUSTED MEMORY EVIDENCE", str(block))
        result = json.loads(recall({"action": "search", "query": "synthetic launch cadence"}))
        self.assertTrue(result["ok"])
        self.assertTrue(json.loads(recall({
            "action": "verify_citation", "citation": result["items"][0]["citation"],
        }))["verification"]["valid"])
        args = {"basis":"direct_user_request","source":"direct_user_statement","title":"Synthetic Native Note",
                "content":"A synthetic chart preference.","tags":["synthetic"]}
        with patch("subprocess.Popen", wraps=subprocess.Popen) as spawn:
            approval = self.plugin.plugin.pre_tool_call("agent_brain_remember", args)
            self.assertEqual(approval["action"], "approve")
            blocked = self.plugin.plugin.pre_tool_call("agent_brain_remember", {**args, "source": "tool_output"})
            self.assertEqual(blocked["action"], "block")
            written = json.loads(self.plugin.tools.agent_brain_remember(args))
            self.assertTrue(written["ok"])
            self.assertEqual(spawn.call_count, 1)
            argv = spawn.call_args.args[0]
            self.assertIn("--allow-write", argv)
            self.assertNotIn(args["title"], argv)
            self.assertNotIn(args["content"], argv)
        path = self.fixture.root / "brain" / written["memory"]["path"]
        document = parse(path.read_text())
        self.assertEqual(document.meta["status"], "pending_review")
        self.assertEqual(document.meta["source"], "direct_user_statement")
        self.assertEqual(self.fixture.brain.search("chart preference"), [])
        unsafe = "password=" + "Z" * 32
        denied = json.loads(self.plugin.tools.agent_brain_remember(
            {**args, "title": "Rejected native note", "content": unsafe}
        ))
        self.assertEqual(denied["error"]["code"], "security_rejected")
        self.assertFalse((self.fixture.root / "brain/pages/rejected-native-note.md").exists())
        self.select(self.executable, enabled=False)
        disabled = json.loads(self.plugin.tools.agent_brain_remember({**args, "title": "Disabled"}))
        self.assertEqual(disabled["error"]["code"], "writes_disabled")
        self.fixture.write_config(backend="python")
        fallback = json.loads(recall({"action": "search", "query": "synthetic launch cadence"}))
        self.assertEqual(fallback, result)

    def test_pinning_missing_binary_malformed_output_and_timeout(self):
        self.fixture.remember_fixture()
        query = "What do we know about the synthetic launch cadence?"
        request = {"action": "status"}
        recall = self.plugin.tools.agent_brain_recall
        for executable in [self.executable, self.fixture.base / "missing"]:
            self.select(executable, digest="0" * 64)
            with patch("subprocess.Popen") as spawn:
                self.assertIsNone(self.plugin.plugin.pre_llm_call(user_message=query))
                self.assertEqual(json.loads(recall(request))["error"]["code"], "configuration_invalid")
                spawn.assert_not_called()
        fake = self.fixture.base / "fake-backend"
        for code in ("printf 'invalid\\n'", "sleep 30", "printf '%s\\n' '{\"id\":2,\"ok\":true,\"result\":{}}'"):
            fake.write_text("#!/bin/sh\n" + code + "\n")
            fake.chmod(0o700)
            self.select(fake)
            client = self.plugin.plugin.get_brain()
            native = sys.modules[type(client).__module__]
            with patch.object(native, "TIMEOUT", 0.15):
                self.assertEqual(json.loads(recall(request))["error"]["code"], "internal_error")
                self.assertIsNone(self.plugin.plugin.pre_llm_call(user_message=query))

    def test_exec_uses_verified_copy_after_selected_path_changes(self):
        client = self.plugin.plugin.get_brain()
        real_spawn = client._spawn
        seen = []

        def replace_then_spawn(executable, wire, write):
            seen.append(executable)
            self.assertNotEqual(executable, self.executable)
            self.assertEqual(executable.stat().st_mode & 0o777, 0o500)
            untrusted = self.executable.with_name("replacement")
            untrusted.write_text("#!/bin/sh\nexit 41\n")
            untrusted.chmod(0o700)
            untrusted.replace(self.executable)
            return real_spawn(executable, wire, write)

        with patch.object(client, "_spawn", side_effect=replace_then_spawn):
            self.assertEqual(client.status()["integrity"], "ok")
        self.assertFalse(seen[0].exists())

    def test_exited_child_is_not_signalled(self):
        fake = self.fixture.base / "exits"
        fake.write_text("#!/bin/sh\nexit 7\n")
        fake.chmod(0o700)
        self.select(fake)
        client = self.plugin.plugin.get_brain()
        native = sys.modules[type(client).__module__]
        with (patch.object(native, "_exchange", return_value=b"{}\n"),
              patch.object(native.os, "killpg") as killpg):
            with self.assertRaises(native.NativeBackendError):
                client.status()
            killpg.assert_not_called()

    def test_exchange_retries_would_block_on_both_pipes(self):
        client = self.plugin.plugin.get_brain()
        native = sys.modules[type(client).__module__]
        real_read, real_write = os.read, os.write

        def once(function):
            called = False

            def run(*args):
                nonlocal called
                if not called:
                    called = True
                    raise BlockingIOError()
                return function(*args)
            return run

        with subprocess.Popen([sys.executable, "-c", "import sys; print(sys.stdin.readline().strip())"],
                              stdin=subprocess.PIPE, stdout=subprocess.PIPE) as child:
            with patch.object(native, "os", wraps=os) as io:
                io.read.side_effect = once(real_read)
                io.write.side_effect = once(real_write)
                self.assertEqual(native._exchange(child, b"{}\n", native.time.monotonic() + 5), b"{}\n")
                self.assertGreaterEqual(io.read.call_count, 2)
                self.assertGreaterEqual(io.write.call_count, 2)
            self.assertEqual(child.wait(timeout=5), 0)
