import json
from pathlib import Path
import sys
import threading
import unittest
from urllib.parse import urlsplit
from unittest.mock import Mock

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "deployment"))
import docker_sandbox as sandbox


TASK = "3ed2b1e4-428b-4b18-8441-98f509f61bfe"
SESSION = "ses_" + TASK.replace("-", "")
WORKTREE = Path("/managed/worktrees") / TASK


class GatewayBoundary(unittest.TestCase):
    def check(self, url, method="GET", body=None):
        sandbox.check_task_route(urlsplit(url), method, body, TASK, WORKTREE, "coder")

    def test_rejects_other_session_and_worktree(self):
        self.check(f"/api/session/{SESSION}/message")
        self.check(f"/api/location?location%5Bdirectory%5D={WORKTREE}")
        for url in (
            "/api/session/ses_other/message",
            "/api/location?location%5Bdirectory%5D=/outside",
            f"/api/location?location%5Bdirectory%5D={WORKTREE}&location%5Bdirectory%5D=/outside",
        ):
            with self.subTest(url=url), self.assertRaises(sandbox.SandboxError):
                self.check(url)

    def test_session_creation_only_for_fixed_local_model_and_agent(self):
        body = {"id": SESSION, "location": {"directory": str(WORKTREE)}, "agent": "delegated-worker",
                "model": {"providerID": "delegation-local", "id": "coder"}}
        self.check("/api/session", "POST", json.dumps(body).encode())
        for override in ({"agent": "build"}, {"model": {"providerID": "cloud", "id": "coder"}},
                         {"parentID": "ses_other"}, {"id": "ses_other"}):
            with self.subTest(override=override), self.assertRaises(sandbox.SandboxError):
                self.check("/api/session", "POST", json.dumps({**body, **override}).encode())


class ContainerBoundary(unittest.TestCase):
    def setUp(self):
        self.supervisor = sandbox.Supervisor.__new__(sandbox.Supervisor)
        self.supervisor.lock = threading.RLock()
        self.supervisor.task_locks = [threading.Lock() for _ in range(64)]
        self.supervisor.assignments = {}
        self.supervisor.closed = False
        self.supervisor.prefix = "fixture"
        self.supervisor.owner = "1000:1000"
        self.supervisor.docker = Mock()
        self.supervisor.docker.inspect.return_value = {
            "Id": "container", "Config": {"User": "1000:1000"}, "State": {"Running": True},
            "HostConfig": {
                "ReadonlyRootfs": True, "NetworkMode": "none", "Privileged": False,
                "CapDrop": ["ALL"], "SecurityOpt": ["no-new-privileges"],
            },
            "Mounts": [{"Type": "bind", "Destination": "/source", "Source": str(WORKTREE), "RW": False}],
        }

    def test_requires_exact_mounts_and_network(self):
        expected = {"/source": (str(WORKTREE), True)}
        self.supervisor.validate_container("verifier", "none", expected)
        inspection = self.supervisor.docker.inspect.return_value
        inspection["Mounts"][0]["RW"] = True
        with self.assertRaises(sandbox.SandboxError):
            self.supervisor.validate_container("verifier", "none", expected)
        inspection["Mounts"][0]["RW"] = False
        inspection["HostConfig"]["NetworkMode"] = "bridge"
        with self.assertRaises(sandbox.SandboxError):
            self.supervisor.validate_container("verifier", "none", expected)

    def test_quiesce_must_explicitly_authorize_independent_verification(self):
        supervisor = self.supervisor
        slot = sandbox.Assignment(WORKTREE, Path("/common"), "edit", (), ("worker", "inner-secret"))
        supervisor.assignments[TASK] = slot
        other = "febef981-e936-4185-bf4a-7c7851275325"
        second = sandbox.Assignment(WORKTREE.parent / other, Path("/common"), "edit", (),
                                    ("worker-two", "inner-secret-two"))
        supervisor.assignments[other] = second
        supervisor.verification_commands = {("cargo", ("test",))}
        supervisor.docker.names.return_value = []
        self.assertTrue(supervisor.quiesce({"task_id": TASK, "allow_verification": True})["quiescent"])
        self.assertTrue(slot.can_verify)
        self.assertIsNone(slot.endpoint)
        self.assertTrue(supervisor.quiesce({"task_id": TASK})["quiescent"])
        self.assertNotIn(TASK, supervisor.assignments)
        self.assertEqual(second.endpoint[0], "worker-two")
        supervisor.docker.remove.assert_any_call([supervisor.model_name(TASK)])
        self.assertNotIn([supervisor.model_name(other)],
                         [args[0][0] for args in supervisor.docker.remove.call_args_list])
        with self.assertRaises(sandbox.SandboxError):
            supervisor.verify({"task_id": TASK, "program": "cargo", "args": ["test"], "timeout_secs": 2})


    def test_routes_two_live_assignments_by_session_directory_and_creation(self):
        supervisor = self.supervisor
        supervisor.model_id = "coder"
        supervisor.call = Mock(return_value=(200, b"{}"))
        for identifier in (TASK, "febef981-e936-4185-bf4a-7c7851275325"):
            worktree = WORKTREE.parent / identifier
            endpoint = (identifier, "secret")
            supervisor.assignments[identifier] = sandbox.Assignment(worktree, Path("/common"), "edit", (), endpoint)
        for identifier, slot in supervisor.assignments.items():
            session = "ses_" + identifier.replace("-", "")
            body = {"id": session, "location": {"directory": str(slot.worktree)}, "agent": "delegated-worker",
                    "model": {"providerID": "delegation-local", "id": "coder"}}
            for method, route, payload in (
                ("GET", f"/api/session/{session}/message", None),
                ("POST", f"/api/experimental/session/{session}/wait", None),
                ("GET", f"/api/location?location%5Bdirectory%5D={slot.worktree}", None),
                ("POST", "/api/session", json.dumps(body).encode()),
            ):
                supervisor.route(method, route, payload)
                supervisor.call.assert_called_with(slot.endpoint, method, route, payload)
        with self.assertRaises(sandbox.SandboxError):
            supervisor.route("GET", "/api/session/ses_unknown/message", None)


if __name__ == "__main__":
    unittest.main()
