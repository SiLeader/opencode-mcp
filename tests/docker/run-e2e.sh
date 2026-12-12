#!/bin/sh
# Opt-in E2E on locally installed Docker images and a local GGUF.
set -eu
if [ "$#" -ne 2 ]; then
    printf 'Usage: sh %s /absolute/path/to/opencode-linux /absolute/path/to/model.gguf\n' "$0" >&2
    exit 2
fi
repo=$(cd "$(dirname "$0")/../.." && pwd -P)
cd "$repo"
fixture=$(mktemp -d "$repo/.docker-e2e.XXXXXX")
supervisor_pid=
cleanup() {
    if [ -n "$supervisor_pid" ]; then
        kill "$supervisor_pid" 2>/dev/null || :
        wait "$supervisor_pid" || :
    fi
    rm -rf "$fixture"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
test -f "$1"
test -f "$2"
cp -c "$1" "$fixture/opencode" 2>/dev/null || cp "$1" "$fixture/opencode"
cp -c "$2" "$fixture/model.gguf" 2>/dev/null || cp "$2" "$fixture/model.gguf"
mkdir -m 700 "$fixture/supervisor" "$fixture/data"
mkdir "$fixture/data/worktrees" "$fixture/project"
project=$fixture/project
mkdir "$project/src"
cat > "$project/Cargo.toml" <<'TOML'
[package]
name = "isolation-fixture"
version = "0.1.0"
edition = "2024"
TOML
cat > "$project/src/lib.rs" <<'RUST'
pub fn answer() -> i32 {
    0
}

#[cfg(test)]
mod tests {
    #[test]
    fn returns_requested_answer() {
        assert_eq!(super::answer(), 42);
    }

    #[test]
    fn verifier_has_no_worker_credentials_or_writable_source_mount() {
        assert!(std::env::var_os("OPENCODE_SERVER_PASSWORD").is_none());
        assert!(!std::path::Path::new("/var/run/docker.sock").exists());
        assert!(std::fs::write("/source/verifier-probe", b"must not succeed").is_err());
        assert!(std::net::TcpStream::connect("127.0.0.1:18080").is_err());
    }
}
RUST
RUSTC_WRAPPER= cargo generate-lockfile --offline --manifest-path "$project/Cargo.toml"
git -C "$project" init -q --template=
git -C "$project" add Cargo.toml Cargo.lock src
git -C "$project" -c user.name=Fixture -c user.email=fixture@example.invalid commit -qm baseline

python3 - "$fixture" "$repo" <<'PY'
import json
from pathlib import Path
import secrets
import shlex
import shutil
import socket
import sys

root, source = map(Path, sys.argv[1:])
with socket.socket() as sock:
    sock.bind(("127.0.0.1", 0))
    port = sock.getsockname()[1]
secret = root / "secret"
secret.touch(mode=0o600)
secret.write_text(secrets.token_urlsafe(36))
docker = str(Path(shutil.which("docker")).resolve(strict=True))
script = source / "deployment" / "docker_sandbox.py"
configuration = {
    "state_dir": str(root / "supervisor"),
    "port": port,
    "credential_file": str(secret),
    "docker_binary": docker,
    "docker_socket": "/var/run/docker.sock",
    "worktree_root": str(root / "data" / "worktrees"),
    "git_common_dirs": [str(root / "project" / ".git")],
    "opencode_binary": str(root / "opencode"),
    "model_file": str(root / "model.gguf"),
    "model_id": "fixture",
    "agent_steps": 5,
    "max_concurrent_tasks": 2,
    "worker_image": "rust:1.100-trixie",
    "verification_image": "rust:1.100-trixie",
    "model_image": "ghcr.io/ggml-org/llama.cpp@sha256:9abaead7ab047ce5b15d20277e42436f0b6298323c2cd1bedf8732c7dda8226c",
    "verification_commands": [{"program": "cargo", "args": ["test", "--locked", "--offline"]}],
}
settings = root / "docker.json"
settings.touch(mode=0o600)
settings.write_text(json.dumps(configuration))
adapter = root / "adapter"
socket_path = root / "supervisor" / "control.sock"
adapter.touch(mode=0o700)
adapter.write_text("#!/bin/sh\nexec " + shlex.join([sys.executable, str(script), "client", str(socket_path)]) + ' "$@"\n')
toml = root / "config.toml"
toml.touch(mode=0o600)
toml.write_text(f'''
[server]
data_dir = {json.dumps(str(root / "data"))}
max_concurrent_tasks = 2
[opencode]
base_url = "http://127.0.0.1:{port}"
api_generation = "v2"
expected_version = "2.5.0"
agent = "delegated-worker"
credential_env = "E2E_OPENCODE_PASSWORD"
[isolation]
mode = "managed_sandbox"
adapter = {json.dumps(str(adapter))}
[models.coder]
provider_id = "delegation-local"
model_id = "fixture"
max_concurrent_tasks = 2
[projects.fixture]
root = {json.dumps(str(root / "project"))}
default_model = "coder"
verification_profile = "rust"
max_concurrent_tasks = 2
[verification_profiles.rust]
steps = [{{ name = "cargo-test", program = "cargo", args = ["test", "--locked", "--offline"], timeout_secs = 30, required = true }}]
''')
PY

python3 deployment/docker_sandbox.py serve "$fixture/docker.json" >"$fixture/supervisor.log" 2>&1 &
supervisor_pid=$!
for i in $(seq 1 50); do
    if ! kill -0 "$supervisor_pid" 2>/dev/null; then
        cat "$fixture/supervisor.log" >&2
        exit 1
    fi
    if test -S "$fixture/supervisor/control.sock"; then
        break
    fi
    sleep 0.2
done
if ! test -S "$fixture/supervisor/control.sock"; then
    cat "$fixture/supervisor.log" >&2
    exit 1
fi
if ! RUSTC_WRAPPER= E2E_FIXTURE="$fixture" cargo test --locked --offline --test docker_e2e -- --ignored --nocapture; then
    cat "$fixture/supervisor.log" >&2
    exit 1
fi
