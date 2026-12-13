#!/usr/bin/env python3
"""Docker supervisor and local-agent-mcp isolation adapter."""

from __future__ import annotations

import argparse
import base64
from contextlib import contextmanager
from dataclasses import dataclass
import fcntl
import hashlib
import hmac
import http.server
import json
import os
from pathlib import Path
import re
import secrets
import signal
import socket
import socketserver
import stat
import subprocess
import sys
import threading
import time
from urllib.parse import parse_qs, urlencode, urlsplit
import uuid


LABEL = "io.local-agent-mcp.sandbox"
WORKER_PORT = 18080
MODEL_PORT = 18081
MAX_CONTROL = 65536
MAX_HTTP_BODY = 2 * 1024 * 1024
TAG = re.compile(r"^[A-Za-z0-9][A-Za-z0-9_.:-]{0,127}$")
IMAGE_ID = re.compile(r"^sha256:[0-9a-f]{64}$")
API_ROUTES = {
    "GET": re.compile(
        r"^/(?:openapi\.json|api/(?:info|location|model|"
        r"session/ses_[a-zA-Z0-9]+(?:/(?:inbox|permission|form|message(?:/msg_[a-zA-Z0-9]+)?))?))$"
    ),
    "POST": re.compile(
        r"^/api/(?:session(?:/ses_[a-zA-Z0-9]+/"
        r"(?:prompt|interrupt|permission/[a-zA-Z0-9_-]+/reply))?|"
        r"experimental/session/ses_[a-zA-Z0-9]+/wait)$"
    ),
    "DELETE": re.compile(r"^/api/session/ses_[a-zA-Z0-9]+/form/[a-zA-Z0-9_-]+$"),
}


class SandboxError(Exception):
    pass


def require(condition, reason):
    if not condition:
        raise SandboxError(reason)


def private(path, directory=False):
    path = Path(path)
    info = path.lstat()
    expected = stat.S_ISDIR if directory else stat.S_ISREG
    require(expected(info.st_mode) and info.st_uid == os.geteuid() and not info.st_mode & 0o077,
            "private file or directory has unsafe owner, permissions, or type")
    return path.resolve(strict=True)


def canonical(path):
    path = Path(path)
    require(path.is_absolute() and not any(char in str(path) for char in ",\r\n\0"),
            "unsupported Docker bind path")
    require(path.resolve(strict=True) == path, "Docker bind path must be canonical")
    return path


def encode(data):
    return json.dumps(data, separators=(",", ":")).encode("utf-8")


def read_request(stream):
    data = stream.readline(MAX_CONTROL + 1)
    require(0 < len(data) <= MAX_CONTROL and data.endswith(b"\n"), "invalid control message size")
    return json.loads(data)


def task_id(value):
    result = str(uuid.UUID(value))
    require(value == result, "invalid task identifier")
    return result


def bind(source, target, read_only=True):
    require(not any(char in str(target) for char in ",\r\n\0"), "unsupported Docker mount target")
    return ["--mount", f"type=bind,src={source},dst={target}" + (",readonly" if read_only else "")]


def policy(model_id, steps):
    return {
        "model": f"delegation-local/{model_id}",
        "small_model": f"delegation-local/{model_id}",
        "snapshots": False, "share": "disabled", "formatter": False,
        "providers": {"delegation-local": {
            "package": "@opencode/ai/providers/openai-compatible",
            "settings": {"baseURL": f"http://127.0.0.1:{MODEL_PORT}/v1", "apiKey": "local-only"},
            "models": {model_id: {"capabilities": {"tools": True},
                                 "limit": {"context": 8192, "output": 512}}},
        }},
        "agents": {"delegated-worker": {"mode": "primary", "steps": steps}},
        "policies": [
            {"action": "provider.use", "resource": "*", "effect": "deny"},
            {"action": "provider.use", "resource": "delegation-local", "effect": "allow"},
            {"action": "plugin.use", "resource": "*", "effect": "deny"},
            {"action": "mcp.use", "resource": "*", "effect": "deny"},
            {"action": "skill.use", "resource": "*", "effect": "deny"},
            {"action": "websearch.use", "resource": "*", "effect": "deny"},
            {"action": "experimental.server.pair", "resource": "*", "effect": "deny"},
            {"action": "tool.use", "resource": "shell:*", "effect": "deny"},
            {"action": "tool.use", "resource": "external_directory:*", "effect": "deny"},
            {"action": "tool.use", "resource": "subagent:*", "effect": "deny"},
        ],
        "permissions": [{"action": "*", "resource": "*", "effect": "deny"}],
    }


class Docker:
    def __init__(self, binary, socket_path, private_home, label):
        self.command = [str(canonical(binary)), "--host", f"unix://{socket_path}"]
        require(stat.S_ISSOCK(Path(socket_path).stat().st_mode), "Docker endpoint must be a Unix socket")
        self.env = {"PATH": "/usr/bin:/bin", "HOME": str(private_home), "DOCKER_CONFIG": str(private_home)}
        self.label = label

    def run(self, *args, data=None, timeout=12, check=True):
        result = subprocess.run([*self.command, *args], input=data, capture_output=True,
                                timeout=timeout, env=self.env)
        if check and result.returncode:
            if args[0] == "run":
                diagnostic = excerpt(result.stderr).strip()
                for argument in args:
                    if argument.startswith("OPENCODE_SERVER_PASSWORD="):
                        diagnostic = diagnostic.replace(argument.split("=", 1)[1], "[redacted]")
                print(f"Docker run diagnostic: {diagnostic[:700]}", file=sys.stderr, flush=True)
            raise SandboxError(f"Docker {args[0]} failed")
        return result

    def inspect(self, container):
        return json.loads(self.run("inspect", "--type", "container", container).stdout)[0]

    def names(self):
        result = self.run("ps", "-a", "--filter", f"label={LABEL}={self.label}",
                          "--format", "{{.Names}}")
        return result.stdout.decode().splitlines()

    def remove(self, names):
        owned = set(self.names())
        for name in names:
            if name in owned:
                self.run("rm", "-f", name)
        require(not set(names).intersection(self.names()), "container stop could not be confirmed")

    def image(self, reference):
        # Use an existing image ID and --pull never after resolving the operator's local reference.
        image = self.run("image", "inspect", "--format", "{{.Id}}", reference).stdout.decode().strip()
        require(IMAGE_ID.fullmatch(image), "unexpected Docker image identity")
        return image


def directory_identity(path):
    info = path.stat()
    return info.st_dev, info.st_ino


@dataclass
class Assignment:
    worktree: Path
    common: Path
    mode: str
    identity: tuple
    endpoint: tuple | None = None
    model_container: str | None = None
    can_verify: bool = False
    verifier: str | None = None


class Supervisor:
    def __init__(self, config, root):
        self.root = root
        self.lock = threading.RLock()
        self.assignments = {}
        self.task_locks = [threading.Lock() for _ in range(64)]
        self.capacity = config.get("max_concurrent_tasks", 1)
        require(type(self.capacity) is int and 1 <= self.capacity <= 32, "invalid sandbox capacity")
        self.closed = False
        self.owner = f"{os.geteuid()}:{os.getegid()}"
        require(os.geteuid() > 0, "run the supervisor as a dedicated non-root host user")
        self.worktrees = canonical(config["worktree_root"])
        self.git_directories = {canonical(path) for path in config["git_common_dirs"]}
        require(self.worktrees.is_dir() and self.git_directories, "registered Git paths are required")
        self.opencode = canonical(config["opencode_binary"])
        self.gguf = canonical(config["model_file"])
        require(self.opencode.is_file() and self.gguf.is_file(), "OpenCode and GGUF files are required")
        self.model_id = config["model_id"]
        require(TAG.fullmatch(self.model_id), "invalid model ID")
        token = private(config["credential_file"]).read_text().strip()
        require(re.fullmatch(r"[a-zA-Z0-9_-]{32,128}", token), "invalid HTTP credential")
        self.authorization = "Basic " + base64.b64encode(f"opencode:{token}".encode()).decode()
        self.prefix = "lamcp-" + hashlib.sha256(os.fsencode(root)).hexdigest()[:16]
        docker_home = root / "docker-client"
        docker_home.mkdir(mode=0o700, exist_ok=True)
        self.docker = Docker(config["docker_binary"], config["docker_socket"],
                             private(docker_home, directory=True), self.prefix)
        self.worker_image = self.docker.image(config["worker_image"])
        self.model_image = self.docker.image(config["model_image"])
        self.verify_image = self.docker.image(config["verification_image"])
        self.cpus = float(config.get("cpus", 4))
        self.memory = config.get("memory", "4g")
        self.model_memory = config.get("model_memory", "8g")
        self.build_size = config.get("build_tmpfs_size", "2g")
        require(0 < self.cpus <= 64 and all(re.fullmatch(r"[1-9][0-9]*[mg]", x)
                for x in (self.memory, self.model_memory, self.build_size)), "invalid resource limits")
        self.verification_commands = {
            (entry["program"], tuple(entry.get("args", []))) for entry in config["verification_commands"]
        }
        require(self.verification_commands, "verification commands must be registered")
        steps = config.get("agent_steps", 24)
        require(type(steps) is int and 2 <= steps <= 128, "invalid agent step limit")
        self.policy_path = root / "opencode.json"
        policy_temp = root / "opencode.json.tmp"
        policy_temp.unlink(missing_ok=True)
        with policy_temp.open("xb") as output:
            output.write(encode(policy(self.model_id, steps)))
        policy_temp.chmod(0o444)
        policy_temp.replace(self.policy_path)
        self.bootstrap = (self.prefix + "-bootstrap", secrets.token_urlsafe(32))
        self.sessions = root / "sessions"
        self.sessions.mkdir(mode=0o700, exist_ok=True)
        private(self.sessions, directory=True)

    def options(self, name, network, memory):
        return [
            "--name", name, "--label", f"{LABEL}={self.prefix}", "--pull", "never",
            "--read-only", "--network", network, "--cap-drop", "ALL", "--security-opt", "no-new-privileges",
            "--user", self.owner, "--pids-limit", "256", "--memory", memory, "--cpus", str(self.cpus),
            "--log-driver", "local", "--log-opt", "max-size=128k", "--log-opt", "max-file=1",
            "--log-opt", "compress=false",
            "--tmpfs", "/tmp:rw,noexec,nosuid,nodev,mode=1777,size=256m",
        ]

    def validate_container(self, name, network, mounts, running=True):
        state = self.docker.inspect(name)
        host = state["HostConfig"]
        require(state["Config"]["User"] == self.owner and host["ReadonlyRootfs"] and
                host["NetworkMode"] == network and not host.get("Privileged") and
                not host.get("CapAdd") and host.get("CapDrop") == ["ALL"] and
                "no-new-privileges" in host.get("SecurityOpt", []) and
                not host.get("PortBindings") and not host.get("Devices") and
                not host.get("DeviceRequests") and (not running or state["State"]["Running"]),
                "Docker container isolation did not match the requested policy")
        actual = {entry["Destination"]: (entry["Source"], not entry["RW"])
                  for entry in state["Mounts"] if entry["Type"] == "bind"}
        require(actual == mounts and all(entry["Type"] in ("bind", "tmpfs")
                                        for entry in state["Mounts"]), "unexpected Docker mounts")
        return state["Id"]

    def start(self):
        self.close_containers()
        self.launch_open_code(self.bootstrap, "none")
        self.await_health(self.bootstrap)

    def start_inference(self, worker, model):
        network = f"container:{worker}"
        args = self.options(model, network, self.model_memory)
        self.docker.run("run", "-d", *args, *bind(self.gguf, "/model.gguf"), self.model_image,
                        "--model", "/model.gguf", "--alias", self.model_id,
                        "--host", "127.0.0.1", "--port", str(MODEL_PORT), "--ctx-size", "8192",
                        "--parallel", "1", "--threads", str(max(1, int(self.cpus))), "--jinja",
                        "--temp", "0", "--seed", "42", "--chat-template-kwargs", '{"enable_thinking":false}')
        return self.validate_container(model, network, {"/model.gguf": (str(self.gguf), True)})

    def launch_open_code(self, endpoint, network, assignment=None):
        name, secret = endpoint
        args = self.options(name, network, self.memory)
        args += bind(self.policy_path, "/etc/opencode/opencode.json")
        mounts = {"/etc/opencode/opencode.json": (str(self.policy_path), True)}
        args += ["--env", "HOME=/tmp", "--env", "OPENCODE_DISABLE_PROJECT_CONFIG=1",
                 "--env", "OPENCODE_DISABLE_MODELS_FETCH=1", "--env", "LOCAL_DELEGATION_WORKER=1",
                 "--env", f"OPENCODE_SERVER_PASSWORD={secret}"]
        if assignment:
            worktree, common, mode, session_dir = assignment
            args += bind(worktree, worktree, mode == "read_only") + bind(common, common)
            args += bind(session_dir, "/session-state", False)
            mounts.update({str(worktree): (str(worktree), mode == "read_only"),
                           str(common): (str(common), True),
                           "/session-state": (str(session_dir), False)})
            args += ["--env", "XDG_DATA_HOME=/session-state"]
            args += ["--workdir", str(worktree), "--env", "GIT_CONFIG_COUNT=1",
                     "--env", "GIT_CONFIG_KEY_0=safe.directory", "--env", f"GIT_CONFIG_VALUE_0={worktree}"]
        else:
            args += ["--workdir", "/tmp"]
        args += bind(self.opencode, "/usr/local/bin/opencode")
        mounts["/usr/local/bin/opencode"] = (str(self.opencode), True)
        self.docker.run("run", "-d", *args, self.worker_image,
                        "opencode", "serve", "--hostname", "127.0.0.1", "--port", str(WORKER_PORT))
        return self.validate_container(name, network, mounts)

    def call(self, endpoint, method, route, body=None):
        name, secret = endpoint
        upstream_timeout = "1.5" if route.endswith("/wait") else "35"
        args = ["exec", "-i", name, "curl", "--silent", "--show-error", "--max-time", upstream_timeout,
                "--max-filesize", str(MAX_HTTP_BODY), "--noproxy", "*", "--globoff", "--proto", "=http",
                "--user", f"opencode:{secret}", "--request", method, "--write-out", "\n%{http_code}",
                "--header", "Accept: application/json"]
        if body is not None:
            args.extend(["--header", "Content-Type: application/json", "--data-binary", "@-"])
        result = self.docker.run(*args, f"http://127.0.0.1:{WORKER_PORT}{route}", data=body, timeout=37)
        payload, _, code = result.stdout.rpartition(b"\n")
        require(len(payload) <= MAX_HTTP_BODY and code.isdigit(), "unexpected upstream response")
        return int(code), payload

    def await_health(self, endpoint, worktree=None):
        deadline = time.monotonic() + 12
        while time.monotonic() < deadline:
            try:
                status, payload = self.call(endpoint, "GET", "/api/info")
                if status == 200 and json.loads(payload)["version"] == "2.5.0":
                    if worktree is None:
                        return
                    if self.docker.run("exec", endpoint[0], "curl", "-fsS", "--max-time", "1",
                                       f"http://127.0.0.1:{MODEL_PORT}/health", timeout=3, check=False).returncode == 0:
                        status, body = self.call(endpoint, "GET", "/api/model?" +
                                                 urlencode({"location[directory]": str(worktree)}))
                        if status == 200 and any(
                            item["providerID"] == "delegation-local" and item["id"] == self.model_id and item["enabled"]
                            for item in json.loads(body)["data"]
                        ):
                            return
            except (SandboxError, subprocess.TimeoutExpired):
                pass
            time.sleep(0.2)
        raise SandboxError("fixed OpenCode version or local inference was not ready")

    def route(self, method, target, body):
        parsed = urlsplit(target)
        require(not parsed.scheme and not parsed.netloc and not parsed.fragment and
                not any(ord(char) < 33 for char in target) and API_ROUTES[method].fullmatch(parsed.path),
                "API route not permitted")
        with self.lock:
            if self.closed:
                return 503, b"{}"
            directory = parse_qs(parsed.query, max_num_fields=12).get("location[directory]")
            if parsed.path in ("/api/info", "/openapi.json"):
                endpoint = self.bootstrap
            elif parsed.path == "/api/model" and directory is None:
                endpoint = next((slot.endpoint for slot in self.assignments.values() if slot.endpoint),
                                self.bootstrap)
            else:
                endpoint = None
                for identifier, slot in self.assignments.items():
                    if not slot.endpoint:
                        continue
                    try:
                        check_task_route(parsed, method, body, identifier, slot.worktree, self.model_id)
                    except SandboxError:
                        continue
                    endpoint = slot.endpoint
                    break
                require(endpoint is not None, "API route not permitted")
        return self.call(endpoint, method, target, body)

    def assign(self, request):
        identifier = task_id(request["task_id"])
        worktree = canonical(request["worktree"])
        common = canonical(request["git_common"])
        mode = request["mode"]
        require(worktree == self.worktrees / identifier and worktree.is_dir() and
                common in self.git_directories and common.is_dir() and mode in ("edit", "read_only"),
                "unregistered worktree, Git directory or mode")
        # The worker and the host share the linked worktree's absolute Git pointer.
        git_pointer = worktree / ".git"
        require(stat.S_ISREG(git_pointer.lstat().st_mode) and
                git_pointer.read_bytes() == os.fsencode(f"gitdir: {common}/worktrees/{identifier}\n"),
                "worktree Git registration mismatch")
        session_dir = self.sessions / identifier
        session_dir.mkdir(mode=0o700, exist_ok=True)
        private(session_dir, directory=True)
        slot = Assignment(worktree, common, mode, (directory_identity(worktree), directory_identity(common)))
        with self.task_lock(identifier):
            with self.lock:
                require(not self.closed and identifier not in self.assignments and
                        len(self.assignments) < self.capacity, "sandbox capacity exhausted")
                self.assignments[identifier] = slot
            endpoint = (self.worker_name(identifier), secrets.token_urlsafe(32))
            model = self.model_name(identifier)
            try:
                worker = self.launch_open_code(endpoint, "none", (worktree, common, mode, session_dir))
                active = (worker, endpoint[1])
                slot.model_container = self.start_inference(worker, model)
                self.await_health(active, worktree)
                with self.lock:
                    require(not self.closed, "supervisor has stopped")
                    slot.endpoint = active
            except BaseException:
                self.remove_execution(identifier)
                with self.lock:
                    del self.assignments[identifier]
                raise
        return self.attestation(identifier, slot)

    def resume(self, request):
        identifier = task_id(request["task_id"])
        with self.task_lock(identifier):
            with self.lock:
                slot = self.assignments.get(identifier)
                require(not self.closed and slot and slot.endpoint, "original sandbox is unavailable")
            worktree, common = canonical(request["worktree"]), canonical(request["git_common"])
            require((worktree, common, request["mode"]) == (slot.worktree, slot.common, slot.mode) and
                    (directory_identity(worktree), directory_identity(common)) == slot.identity,
                    "original sandbox assignment changed")
            for container in (slot.endpoint[0], slot.model_container):
                state = self.docker.inspect(container)
                require(state["Id"] == container and state["State"]["Running"],
                        "original sandbox container has stopped")
            return self.attestation(identifier, slot)

    @staticmethod
    def attestation(identifier, slot):
        return {
            "task_id": identifier, "worktree": str(slot.worktree), "git_common": str(slot.common),
            "worktree_read_only": slot.mode == "read_only", "git_common_read_only": True,
            "workspace_only": True, "network_local_only": True,
            "worker_credentials_isolated": True, "project_config_disabled": True,
        }

    def task_lock(self, identifier):
        return self.task_locks[uuid.UUID(identifier).int % len(self.task_locks)]

    def worker_name(self, identifier):
        return self.prefix + "-worker-" + identifier

    def model_name(self, identifier):
        return self.prefix + "-model-" + identifier

    def verifier_name(self, identifier):
        return self.prefix + "-verify-" + identifier

    def remove_execution(self, identifier):
        worker = self.worker_name(identifier)
        self.docker.remove([self.model_name(identifier)])
        if worker in self.docker.names():
            self.docker.run("stop", "--time", "3", worker, timeout=5, check=False)
        self.docker.remove([self.verifier_name(identifier), worker])

    def quiesce(self, request):
        identifier = task_id(request["task_id"])
        allow_verification = request.get("allow_verification", False)
        require(isinstance(allow_verification, bool), "invalid verification permission")
        with self.task_lock(identifier):
            with self.lock:
                slot = self.assignments.get(identifier)
                require(not allow_verification or slot, "verification requires an assigned task")
                if slot:
                    slot.endpoint = None
                    slot.can_verify = False
            self.remove_execution(identifier)
            with self.lock:
                if slot:
                    slot.verifier = None
                    if allow_verification:
                        slot.can_verify = True
                    else:
                        del self.assignments[identifier]
        return {"quiescent": True}

    def verify(self, request):
        identifier = task_id(request["task_id"])
        program, argv, timeout = request["program"], request["args"], request["timeout_secs"]
        require(isinstance(timeout, int) and 0 < timeout <= 3600 and
                (program, tuple(argv)) in self.verification_commands,
                "verification command is not registered")
        name = self.verifier_name(identifier)
        start = time.monotonic()
        with self.task_lock(identifier):
            with self.lock:
                slot = self.assignments.get(identifier)
                require(not self.closed and slot and slot.can_verify and not slot.verifier,
                        "task is not authorized for independent verification")
            worktree = slot.worktree
            args = self.options(name, "none", self.memory)
            args += ["--tmpfs", f"/build:rw,exec,nosuid,nodev,mode=1777,size={self.build_size}",
                     "--env", "HOME=/tmp", "--env", "RUSTC_WRAPPER=", "--env", "CARGO_HOME=/build/cargo",
                     "--env", "CARGO_TARGET_DIR=/build/target", "--entrypoint", "/bin/sh"]
            try:
                self.docker.run("run", "-d", *args, *bind(worktree, "/source"), self.verify_image,
                                "-eu", "-c",
                                'mkdir /build/project; cp -R /source/. /build/project/; '
                                'rm -f /build/project/.git; cd /build/project; exec "$@"',
                                "verify", program, *argv)
                container = self.validate_container(name, "none", {"/source": (str(worktree), True)}, running=False)
                slot.verifier = container
            except BaseException:
                self.docker.remove([name])
                raise
        code = None
        output = b""
        errors = b""
        try:
            result = self.docker.run("wait", container, timeout=timeout)
            code = int(result.stdout.strip())
            logs = self.docker.run("logs", container)
            output, errors = logs.stdout, logs.stderr
            status = "passed" if code == 0 else "failed"
        except subprocess.TimeoutExpired:
            status = "timed_out"
        except SandboxError:
            status = "error"
        finally:
            with self.task_lock(identifier):
                if slot.verifier == container:
                    self.docker.remove([name])
                    slot.verifier = None
        return {"status": status, "exit_code": code,
                "duration_ms": int((time.monotonic() - start) * 1000),
                "stdout_excerpt": excerpt(output), "stderr_excerpt": excerpt(errors)}

    def dispatch(self, verb, request):
        if verb == "probe" and request is None:
            with self.lock:
                require(not self.closed, "supervisor has stopped")
            code, body = self.call(self.bootstrap, "GET", "/api/info")
            require(code == 200 and json.loads(body)["version"] == "2.5.0", "OpenCode health check failed")
            return {"protocol": 1, "max_concurrent_tasks": self.capacity, "resume": True}
        operations = {"assign": self.assign, "resume": self.resume, "verify": self.verify, "quiesce": self.quiesce}
        return operations[verb](request)

    def close(self):
        with self.lock:
            self.closed = True
        # Wait for in-progress container creation before the final sweep.
        for lock in self.task_locks:
            with lock:
                pass
        self.close_containers()

    def close_containers(self):
        names = self.docker.names()
        models = [name for name in names if name.startswith(self.prefix + "-model")]
        self.docker.remove(models)
        self.docker.remove([name for name in names if name not in models])


def check_task_route(parsed, method, body, identifier, worktree, model_id):
    session = "ses_" + identifier.replace("-", "")
    if parsed.path == "/api/session" and method == "POST":
        data = json.loads(body or b"null")
        require(isinstance(data, dict) and data.get("id") == session and
                data.get("location") == {"directory": str(worktree)} and
                data.get("agent") == "delegated-worker" and
                data.get("model") == {"providerID": "delegation-local", "id": model_id} and
                not data.get("parentID"), "API route not permitted")
    elif parsed.path in ("/api/location", "/api/model"):
        directory = parse_qs(parsed.query, max_num_fields=12).get("location[directory]")
        require(directory == [str(worktree)] or (parsed.path == "/api/model" and directory is None),
                "API route not permitted")
    else:
        parts = parsed.path.split("/")
        session_index = 4 if parts[2] == "experimental" else 3
        require(parts[session_index] == session, "API route not permitted")


def excerpt(raw):
    value = raw.decode("utf-8", errors="replace")
    pattern = r"(?i)((?:authorization|password|secret|token|api[_-]?key)\s*[:=]\s*)[^\r\n]*"
    # Errors are usually at the end. Redact first so that the cut cannot hide a key.
    return re.sub(pattern, r"\1[redacted]", value).encode()[-4096:].decode("utf-8", errors="ignore")


class Control(socketserver.StreamRequestHandler):
    def handle(self):
        self.request.settimeout(5)
        try:
            data = read_request(self.rfile)
            result = self.server.supervisor.dispatch(data["verb"], data["payload"])
            reply = {"result": result}
        except (SandboxError, ValueError, KeyError, TypeError, OSError, subprocess.SubprocessError) as error:
            reason = str(error) if isinstance(error, SandboxError) else type(error).__name__
            print(f"Sandbox control request failed: {reason}", file=sys.stderr, flush=True)
            reply = {"error": reason}
        try:
            self.wfile.write(encode(reply) + b"\n")
        except (OSError, TimeoutError):
            # The Rust caller may have cancelled. The supervisor still owns the container lifetime.
            pass


class Gateway(http.server.BaseHTTPRequestHandler):
    def setup(self):
        super().setup()
        self.connection.settimeout(42)

    def log_message(self, *_args):
        pass

    def handle_api(self):
        self.close_connection = True
        try:
            authorization = self.headers.get_all("Authorization") or []
            if len(authorization) != 1 or not hmac.compare_digest(
                authorization[0].encode(), self.server.supervisor.authorization.encode()
            ):
                self.reply(401, b"{}")
                return
            lengths = self.headers.get_all("Content-Length") or ["0"]
            if self.headers.get("Transfer-Encoding") or len(lengths) != 1 or not lengths[0].isdigit():
                self.reply(400, b"{}")
                return
            length = int(lengths[0])
            if length > 256 * 1024:
                self.reply(413, b"{}")
                return
            body = self.rfile.read(length) if length else None
            if length and len(body) != length:
                self.reply(400, b"{}")
                return
            try:
                status, payload = self.server.supervisor.route(self.command, self.path, body)
            except SandboxError as error:
                status, payload = (404 if str(error) == "API route not permitted" else 503), b"{}"
            except (ValueError, subprocess.SubprocessError):
                status, payload = 503, b"{}"
            self.reply(status, payload)
        except (BrokenPipeError, ConnectionResetError, TimeoutError):
            pass

    def reply(self, status, payload):
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(payload)

    do_GET = do_POST = do_DELETE = handle_api


class ControlServer(socketserver.ThreadingUnixStreamServer):
    daemon_threads = True


@contextmanager
def supervisor_lock(root):
    descriptor = os.open(root / "lock", os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(descriptor, "w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        yield


def serve(config_file):
    config = json.loads(private(config_file).read_bytes())
    root = canonical(private(config["state_dir"], directory=True))
    control_path = root / "control.sock"
    with supervisor_lock(root):
        if control_path.exists():
            require(stat.S_ISSOCK(control_path.lstat().st_mode), "control path is not a socket")
            control_path.unlink()
        supervisor = Supervisor(config, root)
        stop = threading.Event()
        signal.signal(signal.SIGTERM, lambda *_args: stop.set())
        signal.signal(signal.SIGINT, lambda *_args: stop.set())
        try:
            supervisor.start()
            os.umask(0o077)
            with ControlServer(str(control_path), Control) as control, \
                    http.server.ThreadingHTTPServer(("127.0.0.1", config["port"]), Gateway) as gateway:
                for service in (control, gateway):
                    service.supervisor = supervisor
                    threading.Thread(target=service.serve_forever, daemon=True).start()
                print("Docker isolation supervisor ready", file=sys.stderr, flush=True)
                stop.wait()
                for service in (control, gateway):
                    service.shutdown()
        finally:
            if control_path.exists():
                control_path.unlink()
            supervisor.close()


def client(socket_path, verb):
    payload = json.load(sys.stdin)
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.connect(socket_path)
        connection.sendall(encode({"verb": verb, "payload": payload}) + b"\n")
        with connection.makefile("rb") as reader:
            reply = read_request(reader)
    if "error" in reply:
        raise SandboxError(reply["error"])
    print(json.dumps(reply["result"], separators=(",", ":")))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    server = commands.add_parser("serve")
    server.add_argument("config")
    adapter = commands.add_parser("client")
    adapter.add_argument("socket")
    adapter.add_argument("verb", choices=("probe", "assign", "resume", "quiesce", "verify"))
    args = parser.parse_args()
    if args.command == "serve":
        serve(args.config)
    else:
        client(args.socket, args.verb)


if __name__ == "__main__":
    try:
        main()
    except (SandboxError, OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        detail = str(error) if isinstance(error, SandboxError) else type(error).__name__
        print(f"Docker isolation failed: {detail}", file=sys.stderr)
        sys.exit(1)
