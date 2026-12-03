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
        self.plugin.plugin.get_brain()._verify()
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
