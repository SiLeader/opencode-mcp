#!/usr/bin/python3
"""Minimal OpenCode V2 server. The task's instruction selects what the worker does."""
import base64
import http.server
import json
import os
from pathlib import Path
import sys
from urllib.parse import parse_qs, urlsplit

STATE = Path(os.environ["FAKE_OPENCODE_STATE"])
PASSWORD = os.environ["OPENCODE_SERVER_PASSWORD"]
assert os.environ["LOCAL_DELEGATION_WORKER"] == "1"
assert sys.argv[1:4] == ["serve", "--hostname", "127.0.0.1"]
OPERATIONS = {
    "/api/location": "get", "/api/model": "get", "/api/session": "post",
    "/api/session/{sessionID}": "get", "/api/session/{sessionID}/prompt": "post",
    "/api/session/{sessionID}/inbox": "get", "/api/session/{sessionID}/message": "get",
    "/api/session/{sessionID}/message/{messageID}": "get",
    "/api/session/{sessionID}/interrupt": "post", "/api/session/{sessionID}/permission": "get",
    "/api/session/{sessionID}/form": "get", "/api/experimental/session/{sessionID}/wait": "post",
}
sessions, prompts, running, loaded = {}, {}, set(), set()


def work(session, text):
    task = json.loads(text.split("<task-data>\n")[1].split("\n</task-data>")[0])
    root = Path(sessions[session]["location"]["directory"])
    with (STATE / "prompts").open("a") as log:
        log.write(json.dumps(task) + "\n")
    (root / "answer.txt").write_text("42\n" if task["revision_feedback"] else "41\n")
    if task["instruction"] == "hang":
        running.add(session)
    if task["instruction"] == "stray":
        (root / "stray.txt").write_text("outside the scope\n")
        (root / "build").mkdir(exist_ok=True)
        (root / "build/output").write_text("ignored\n")


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        pass

    def reply(self, status, body=None):
        data = b"" if body is None else json.dumps(body).encode()
        self.send_response(status)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def handle_api(self):
        expected = "Basic " + base64.b64encode(f"opencode:{PASSWORD}".encode()).decode()
        body = self.rfile.read(int(self.headers.get("Content-Length", 0)))
        if self.headers.get("Authorization") != expected:
            return self.reply(401)
        url = urlsplit(self.path)
        query = {key: value[0] for key, value in parse_qs(url.query).items()}
        match (self.command, *url.path.strip("/").split("/")):
            case ("GET", "openapi.json"):
                self.reply(200, {"paths": {path: {verb: {}} for path, verb in OPERATIONS.items()}})
            case ("GET", "api", "info"):
                self.reply(200, {"version": "2.99.0"})
            case ("GET", "api", "location"):
                self.reply(200, {"directory": query["location[directory]"]})
            case ("GET", "api", "model"):
                # Models load in the background, separately for each location.
                directory = query.get("location[directory]")
                models = [{"providerID": "any", "id": "org/coder", "enabled": True}]
                self.reply(200, {"data": models if directory in loaded else []})
                loaded.add(directory)
            case ("POST", "api", "session"):
                session = json.loads(body)
                sessions[session["id"]] = session
                prompts[session["id"]] = []
                (STATE / "permissions").write_text(json.dumps(session["permissions"]))
                self.reply(200, {"data": session})
            case ("GET", "api", "session", id) if id in sessions:
                count = len(prompts[id])
                state = {"outcome": "succeeded", "time": {"idle": 2 * count}} if count else {}
                self.reply(200, {"data": {**sessions[id], **state}})
            case ("POST", "api", "session", id, "prompt"):
                prompt = json.loads(body)
                prompts[id].append(prompt["id"])
                work(id, prompt["text"])
                self.reply(200, {"data": {"id": prompt["id"]}})
            case ("GET", "api", "session", _, "permission" | "form" | "inbox"):
                self.reply(200, {"data": []})
            case ("POST", "api", "experimental", "session", id, "wait"):
                self.reply(503 if id in running else 204)
            case ("POST", "api", "session", _, "interrupt") if (STATE / "broken-interrupt").exists():
                self.reply(400)
            case ("POST", "api", "session", id, "interrupt") if id in sessions:
                interrupted = id in running
                running.discard(id)
                self.reply(200, {"interrupted": interrupted})
            case ("GET", "api", "session", id, "message", message):
                created = 2 * prompts[id].index(message) + 1
                self.reply(200, {"data": {"id": message, "type": "user", "time": {"created": created}}})
            case ("GET", "api", "session", id, "message"):
                history = []
                for prompt in reversed(prompts[id]):
                    history += [{"id": "msg_answer", "type": "assistant", "agent": sessions[id]["agent"],
                                 "model": sessions[id]["model"],
                                 "content": [{"type": "text", "text": "Done"}]}] * 45
                    history.append({"id": prompt, "type": "user"})
                assert not ("cursor" in query and "order" in query)
                start = int(query.get("cursor", 0))
                end = start + int(query["limit"])
                self.reply(200, {"data": history[start:end],
                                 "cursor": {"next": str(end) if end < len(history) else None}})
            case _:
                self.reply(404)

    do_GET = do_POST = do_DELETE = handle_api


with (STATE / "pids").open("a") as log:
    log.write(f"{os.getpid()}\n")
http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[5])), Handler).serve_forever()
