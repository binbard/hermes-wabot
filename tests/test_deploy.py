import fcntl
import io
import json
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts import deploy


class DeploymentTests(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        self.enterContext(patch.object(deploy, "ROOT", root))
        (root / "queue").mkdir()
        self.state = dict(active="old", trial=None, phase="ready")
        deploy.save("state.json", self.state)
        deploy.save("host.json", dict(mise="mise", repo="/repo"))

    def test_health_requires_the_ready_worker_of_the_selected_release(self):
        deploy.save("boot.json", {"release": "new", "pid": 100})
        healthy = dict(alive=True, whatsapp=True, release="new", listener_pid=100)
        cases = [
            (healthy, True),
            (dict(healthy, whatsapp=False), False),
            (dict(healthy, listener_pid=90), False),
            (dict(healthy, release="old"), False),
            ([], False),
        ]
        for body, expected in cases:
            with (
                self.subTest(body=body),
                patch(
                    "urllib.request.urlopen",
                    return_value=io.BytesIO(json.dumps(body).encode()),
                ),
            ):
                self.assertEqual(
                    deploy.check_ready({"ready": "http://localhost/ready"}, "new"),
                    expected,
                )

    def test_cutover_waits_for_call_and_verifies_the_target(self):
        trying = threading.Event()
        original = deploy.exclusive

        def gate(name):
            trying.set()
            return original(name)

        with (deploy.ROOT / "calls.lock").open("a") as call:
            fcntl.flock(call, fcntl.LOCK_SH)
            with (
                patch.object(deploy, "exclusive", gate),
                patch.object(deploy, "restart") as restart,
                patch.object(deploy, "wait_ready", return_value=True) as ready,
            ):
                thread = threading.Thread(
                    target=deploy.switch, args=({}, self.state, "new"), daemon=True
                )
                thread.start()
                self.assertTrue(trying.wait(3))
                restart.assert_not_called()
                self.assertIsNone(deploy.read("state.json")["trial"])
                fcntl.flock(call, fcntl.LOCK_UN)
                thread.join(3)
                self.assertFalse(thread.is_alive())
                restart.assert_called_once()
                ready.assert_called_once_with({}, "new")
        state = deploy.read("state.json")
        self.assertEqual(
            (state["active"], state["previous"], state["phase"]),
            ("new", "old", "ready"),
        )

    def test_failed_health_restores_and_verifies_previous_release(self):
        starts = []

        def restart():
            state = deploy.read("state.json")
            starts.append(state["trial"] or state["active"])

        with (
            patch.object(deploy, "restart", restart),
            patch.object(deploy, "wait_ready", side_effect=[False, True]),
        ):
            deploy.switch({}, self.state, "bad")
        state = deploy.read("state.json")
        self.assertEqual(starts, ["bad", "old"])
        self.assertEqual(
            (state["active"], state["trial"], state["phase"]),
            ("old", None, "rolled back"),
        )

    def test_restarted_worker_finishes_rollback(self):
        deploy.save("queue/request.json", {"id": "id", "sha": "bad"})
        deploy.save(
            "state.json",
            dict(self.state, ticket="id", phase="rolling back", error="startup failed"),
        )
        with (
            patch.object(deploy, "restart") as restart,
            patch.object(deploy, "wait_ready", return_value=False) as ready,
        ):
            deploy.work()
        restart.assert_called_once()
        ready.assert_called_once_with(deploy.read("host.json"), "old")
        self.assertEqual(deploy.read("state.json")["phase"], "rollback needs attention")
        self.assertFalse((deploy.ROOT / "queue/request.json").exists())

    def test_build_failure_preserves_active_and_leaves_queue_available(self):
        deploy.save("queue/request.json", {"id": "id", "sha": "bad"})
        with (
            patch.object(
                deploy, "prepare", side_effect=subprocess.CalledProcessError(1, "mise")
            ),
            patch.object(deploy, "restart") as restart,
        ):
            deploy.work()
        restart.assert_not_called()
        state = deploy.read("state.json")
        self.assertEqual(
            (state["active"], state["trial"], state["phase"]),
            ("old", None, "build failed"),
        )
        self.assertFalse((deploy.ROOT / "queue/request.json").exists())

    def test_same_target_deduplicates_and_competing_request_preserves_ticket(self):
        with patch.object(deploy, "revision", side_effect=lambda repo, ref: ref):
            deploy.enqueue("first")
            initial = deploy.read("queue/request.json")
            deploy.enqueue("first")
            with self.assertRaisesRegex(ValueError, "another release"):
                deploy.enqueue("other")
        self.assertEqual(deploy.read("queue/request.json"), initial)
