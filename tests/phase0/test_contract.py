"""OpenCode 2.5.0 schema checks and opt-in tests against a disposable server."""

import base64
import hashlib
import json
import os
import time
import unittest
import urllib.error
import urllib.parse
import urllib.request
import uuid
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path


VERSION = "2.5.0"
SCHEMA_SHA256 = "1e93db43324081a710f435ff83c34a356eb79d375f201a79179331c3b97ab5b3"
SCHEMA = Path(__file__).resolve().parents[2] / "schemas" / "opencode-v2.json"


class PinnedSchema(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        original = SCHEMA.read_bytes()
        cls.digest = hashlib.sha256(original).hexdigest()
        cls.schema = json.loads(original)

    def test_pin(self):
        self.assertEqual(self.digest, SCHEMA_SHA256)
        self.assertEqual(self.schema["openapi"], "3.1.0")

    def test_operations(self):
        paths = self.schema["paths"]
        session = "/api/session/{sessionID}"
        operations = (
            ("get", "/api/info", "server.info", "200"),
            ("get", "/api/location", "location.get", "200"),
            ("post", "/api/session", "session.create", "200"),
            ("get", session, "session.get", "200"),
            ("post", session + "/prompt", "session.prompt", "200"),
            ("get", session + "/inbox", "session.inbox.list", "200"),
            ("get", session + "/message", "session.message.list", "200"),
            ("post", session + "/interrupt", "session.interrupt", "200"),
            ("post", "/api/experimental/session/{sessionID}/wait", "experimental.session.wait", "204"),
            ("get", "/api/experimental/session/{sessionID}/log", "experimental.session.log", "200"),
            ("get", session + "/permission", "session.permission.list", "200"),
            ("post", session + "/permission/{requestID}/reply", "session.permission.reply", "204"),
            ("get", session + "/form", "session.form.list", "200"),
            ("delete", session + "/form/{formID}", "session.form.cancel", "204"),
            ("delete", session, "session.remove", "204"),
            ("get", "/api/model", "model.list", "200"),
            ("get", "/api/event", "event.subscribe", "200"),
        )
        for method, path, operation_id, status in operations:
            with self.subTest(operation=operation_id):
                operation = paths[path][method]
                self.assertEqual(operation["operationId"], operation_id)
                self.assertIn(status, operation["responses"])
        self.assertNotIn("post", paths[session + "/message"])

    def test_session_and_prompt_shapes(self):
        paths = self.schema["paths"]
        create = paths["/api/session"]["post"]["requestBody"]["content"]["application/json"]["schema"]
        prompt = paths["/api/session/{sessionID}/prompt"]["post"]["requestBody"]["content"]["application/json"]["schema"]
        self.assertLessEqual(
            {"id", "location", "agent", "model", "permissions"}, set(create["properties"])
        )
        self.assertEqual(prompt["required"], ["text"])
        self.assertLessEqual({"id", "text", "resume"}, set(prompt["properties"]))
        self.assertNotIn("model", prompt["properties"])
        self.assertNotIn("agent", prompt["properties"])
        self.assertFalse(prompt["additionalProperties"])
        definitions = self.schema["components"]["schemas"]
        self.assertEqual(definitions["Model.Ref"]["required"], ["id", "providerID"])
        self.assertEqual(definitions["Session.Message.ID"]["pattern"], "^msg_")


class NoRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, req, fp, code, msg, headers, newurl):
        return None


@unittest.skipUnless(os.environ.get("PHASE0_URL"), "requires a disposable OpenCode 2.5.0 server")
class LiveContract(unittest.TestCase):
    def setUp(self):
        self.url = os.environ["PHASE0_URL"].rstrip("/")
        self.location = os.environ["PHASE0_LOCATION"]
        password = os.environ["PHASE0_PASSWORD"]
        self.auth = "Basic " + base64.b64encode(f"opencode:{password}".encode()).decode()
        self.opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), NoRedirect())

    def request(self, method, path, body=None, *, status=200, auth=True, timeout=30):
        headers = {"Accept": "application/json"}
        if auth:
            headers["Authorization"] = self.auth
        if body is not None:
            headers["Content-Type"] = "application/json"
        request = urllib.request.Request(
            self.url + path,
            method=method,
            headers=headers,
            data=None if body is None else json.dumps(body).encode(),
        )
        try:
            response = self.opener.open(request, timeout=timeout)
        except urllib.error.HTTPError as error:
            response = error
        with response:
            self.assertEqual(response.code, status, f"{method} {path}")
            raw = response.read()
        return json.loads(raw) if raw else None

    def create(self, **kwargs):
        identifier = "ses_" + uuid.uuid4().hex
        payload = {
            "id": identifier,
            "location": {"directory": self.location},
            "title": "Phase 0 contract test",
            **kwargs,
        }
        path = "/api/session/" + identifier
        self.addCleanup(self.request, "DELETE", path, status=204)
        data = self.request("POST", "/api/session", payload)["data"]
        self.assertEqual(data["id"], identifier)
        self.assertEqual(data["location"]["directory"], self.location)
        return path, payload

    def model_spec(self):
        provider = os.environ.get("PHASE0_PROVIDER")
        model_id = os.environ.get("PHASE0_MODEL")
        if not (provider and model_id):
            self.skipTest("requires a local inference provider")
        return {"providerID": provider, "id": model_id}

    def submit(self, path, text):
        prompt = {"id": "msg_" + uuid.uuid4().hex, "text": text}
        accepted = self.request("POST", path + "/prompt", prompt)["data"]
        self.assertEqual(accepted["id"], prompt["id"])
        return prompt["id"]

    def wait_for_idle(self, path, *, timeout=30):
        self.request(
            "POST", path.replace("/api/", "/api/experimental/", 1) + "/wait",
            status=204, timeout=timeout,
        )

    def test_auth_and_running_schema(self):
        self.request("GET", "/api/info", status=401, auth=False)
        self.assertEqual(self.request("GET", "/api/info")["version"], VERSION)
        self.assertEqual(self.request("GET", "/openapi.json"), json.loads(SCHEMA.read_bytes()))

    def test_location_sessions_and_idle(self):
        query = urllib.parse.urlencode({"location[directory]": self.location})
        location = self.request("GET", "/api/location?" + query)
        self.assertEqual(location["directory"], self.location)
        self.assertIn("data", self.request("GET", "/api/model?" + query))
        rules = [{"action": "*", "resource": "*", "effect": "deny"}]
        path, create = self.create(permissions=rules)
        session = self.request("POST", "/api/session", {**create, "title": "changed"})["data"]
        self.assertEqual(session["title"], create["title"])
        self.assertEqual(self.request("GET", path)["data"]["permissions"], rules)
        self.request("POST", path + "/message", {"parts": []}, status=404)
        self.request("POST", path + "/prompt", {"model": {"id": "wrong"}}, status=400)
        prompt = {"id": "msg_" + uuid.uuid4().hex, "text": "fixture", "resume": False}
        queued = self.request("POST", path + "/prompt", prompt)["data"]
        self.assertEqual(queued["id"], prompt["id"])
        self.assertEqual(self.request("POST", path + "/prompt", prompt)["data"], queued)
        self.assertEqual([item["id"] for item in self.request("GET", path + "/inbox")["data"]], [prompt["id"]])
        self.request("POST", path.replace("/api/", "/api/experimental/", 1) + "/wait", status=204)
        messages = self.request("GET", path + "/message")["data"]
        self.assertNotIn(prompt["id"], {item["id"] for item in messages})
        self.assertEqual(self.request("POST", path + "/interrupt"), {"interrupted": False})

    def test_permission_request_can_be_rejected(self):
        path, _ = self.create(permissions=[
            {"action": "read", "resource": "*", "effect": "ask"},
        ])
        permission = path + "/permission"
        request = {"action": "read", "resources": ["fixture"]}
        with ThreadPoolExecutor(max_workers=1) as executor:
            evaluation = executor.submit(self.request, "POST", permission, request, timeout=12)
            for _ in range(40):
                pending = self.request("GET", permission)["data"]
                if pending:
                    break
                time.sleep(0.1)
            self.assertEqual(len(pending), 1)
            self.request(
                "POST", permission + "/" + pending[0]["id"] + "/reply",
                {"decision": "reject"}, status=204,
            )
            evaluation.result()
        self.assertEqual(self.request("GET", permission)["data"], [])

    def test_running_model_interrupt(self):
        model = self.model_spec()
        path, _ = self.create(model=model, agent=os.environ["PHASE0_AGENT"])
        self.submit(path, "Write a long list of numbered sentences about Rust, starting at 1.")
        for _ in range(40):
            if self.request("POST", path + "/interrupt")["interrupted"]:
                break
            time.sleep(0.1)
        else:
            self.fail("No execution was observed in time to interrupt")
        self.wait_for_idle(path)
        self.assertEqual(self.request("GET", path)["data"]["outcome"], "interrupted")
        self.assertEqual(self.request("POST", path + "/interrupt"), {"interrupted": False})

    def test_real_local_model_calls_read(self):
        model = self.model_spec()
        marker = os.environ.get("PHASE0_MARKER")
        self.assertIsNotNone(marker)
        query = urllib.parse.urlencode({"location[directory]": self.location})
        agents = self.request("GET", "/api/agent?" + query)["data"]
        self.assertNotIn("fixture-override", {agent["id"] for agent in agents})
        models = self.request("GET", "/api/model?" + query)["data"]
        self.assertTrue(any(item["enabled"] and all(item[field] == model[field] for field in model)
                            for item in models))
        path, _ = self.create(
            model=model,
            agent=os.environ["PHASE0_AGENT"],
            permissions=[
                {"action": "*", "resource": "*", "effect": "deny"},
                {"action": "read", "resource": "*", "effect": "allow"},
            ],
        )
        prompt_id = self.submit(
            path, f"Call read with filePath exactly {self.location}/marker.txt. "
            "Use this absolute path. After reading the file, reply with the line."
        )
        self.wait_for_idle(path, timeout=150)
        session = self.request("GET", path)["data"]
        self.assertEqual(session["outcome"], "succeeded")
        messages = self.request("GET", path + "/message?order=asc")["data"]
        start = next(index for index, item in enumerate(messages) if item["id"] == prompt_id)
        delivered = self.request("GET", path + "/message/" + prompt_id)["data"]
        self.assertEqual(delivered["type"], "user")
        self.assertGreaterEqual(session["time"]["idle"], delivered["time"]["created"])
        replies = [item for item in messages[start + 1:] if item["type"] == "assistant"]
        self.assertTrue(replies)
        for reply in replies:
            self.assertEqual({field: reply["model"][field] for field in model}, model)
        parts = [part for reply in replies for part in reply["content"]]
        reads = [part["state"] for part in parts if part["type"] == "tool" and part["name"] == "read"]
        self.assertTrue(any(call["status"] == "completed" and marker in json.dumps(call["content"])
                            for call in reads), f"Observed read states: {[(call['status'], call.get('input')) for call in reads]}")


if __name__ == "__main__":
    unittest.main()
