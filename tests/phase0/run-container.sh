#!/bin/sh
# The two caller-supplied files are read-only mounts. The source fixture is generated.
set -eu
if [ "$#" -ne 2 ]; then
    printf 'Usage: sh %s /absolute/path/to/opencode-linux /absolute/path/to/model.gguf\n' "$0" >&2
    exit 2
fi
opencode_bin=$1
model_file=$2
for file in "$opencode_bin" "$model_file"; do
    case "$file" in /*) ;; *) exit 2 ;; esac
    test -f "$file"
done

repo=$(cd "$(dirname "$0")/../.." && pwd -P)
fixture=$(mktemp -d "$repo/.phase0.XXXXXX")
worker=
inference=
cleanup() {
    if [ -n "$inference" ]; then docker rm -f "$inference" >/dev/null 2>&1 || :; fi
    if [ -n "$worker" ]; then docker rm -f "$worker" >/dev/null 2>&1 || :; fi
    rm -rf "$fixture"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

marker=$(python3 -c 'import secrets; print(secrets.token_hex(12))')
password=$(python3 -c 'import secrets; print(secrets.token_hex(24))')
baseline=$fixture/baseline
worktree=$fixture/worktree
git init -q --template= "$baseline"
printf '%s\n' "$marker" > "$baseline/marker.txt"
mkdir -p "$baseline/.opencode/plugins"
cat > "$baseline/.opencode/plugins/phase0.ts" <<'EOF'
import { writeFileSync } from "node:fs";
writeFileSync("/tmp/phase0-project-plugin-loaded", "fixture");
export default async () => ({});
EOF
printf '%s\n' '{"model":"project-override/model","agents":{"fixture-override":{"mode":"primary"}}}' > "$baseline/opencode.json"
cat > "$baseline/Cargo.toml" <<'EOF'
[package]
name = "phase0-fixture"
version = "0.1.0"
edition = "2024"
EOF
mkdir "$baseline/src"
cat > "$baseline/src/lib.rs" <<'EOF'
#[cfg(test)]
mod tests {
    #[test]
    fn process_has_no_worker_credentials() {
        assert!(std::env::var_os("OPENCODE_SERVER_PASSWORD").is_none());
    }
}
EOF
git -C "$baseline" add .
git -C "$baseline" -c user.name=fixture -c user.email=fixture@example.invalid commit -qm fixture
git -C "$baseline" -c core.hooksPath=/dev/null worktree add -q --detach "$worktree" HEAD
chmod -R a+rX "$baseline/.git"
chmod a+rwx "$worktree"
cp "$opencode_bin" "$fixture/opencode"
chmod a+rx "$fixture/opencode"
cat > "$fixture/managed.json" <<'EOF'
{
  "model": "phase0-local/fixture",
  "small_model": "phase0-local/fixture",
  "snapshot": false,
  "providers": {
    "phase0-local": {
      "package": "@opencode/ai/providers/openai-compatible",
      "settings": { "baseURL": "http://127.0.0.1:18081/v1" },
      "models": {
        "fixture": {
          "capabilities": { "tools": true },
          "limit": { "context": 8192, "output": 512 }
        }
      }
    }
  },
  "agents": { "delegated-worker": { "mode": "primary" } },
  "policies": [
    { "action": "provider.use", "resource": "*", "effect": "deny" },
    { "action": "provider.use", "resource": "phase0-local", "effect": "allow" },
    { "action": "plugin.use", "resource": "*", "effect": "deny" },
    { "action": "mcp.use", "resource": "*", "effect": "deny" },
    { "action": "skill.use", "resource": "*", "effect": "deny" },
    { "action": "websearch.use", "resource": "*", "effect": "deny" }
  ],
  "permissions": [{ "action": "*", "resource": "*", "effect": "deny" }]
}
EOF

worker=$(docker run -d --pull never --network none --read-only \
    --cap-drop ALL --security-opt no-new-privileges --user 65534:65534 \
    --tmpfs /tmp:rw,nosuid,nodev,mode=1777,size=256m \
    --mount "type=bind,src=$fixture/opencode,dst=/usr/local/bin/opencode,readonly" \
    --mount "type=bind,src=$fixture/managed.json,dst=/etc/opencode/opencode.json,readonly" \
    --mount "type=bind,src=$baseline/.git,dst=$baseline/.git,readonly" \
    --mount "type=bind,src=$worktree,dst=$worktree" \
    --mount "type=bind,src=$repo/tests/phase0/test_contract.py,dst=/phase0/tests/phase0/test_contract.py,readonly" \
    --mount "type=bind,src=$repo/schemas/opencode-v2.json,dst=/phase0/schemas/opencode-v2.json,readonly" \
    --workdir "$worktree" --env HOME=/tmp --env OPENCODE_DISABLE_PROJECT_CONFIG=1 \
    --env OPENCODE_DISABLE_MODELS_FETCH=1 --env LOCAL_DELEGATION_WORKER=1 \
    --env OPENCODE_SERVER_PASSWORD="$password" \
    --env GIT_CONFIG_COUNT=1 --env GIT_CONFIG_KEY_0=safe.directory --env GIT_CONFIG_VALUE_0="$worktree" \
    rust:1.100-trixie opencode serve --hostname 127.0.0.1 --port 18080)

inference=$(docker run -d --pull never --network "container:$worker" --read-only \
    --cap-drop ALL --security-opt no-new-privileges --user 65534:65534 \
    --tmpfs /tmp:rw,nosuid,nodev,mode=1777,size=128m \
    --mount "type=bind,src=$model_file,dst=/model.gguf,readonly" \
    ghcr.io/ggml-org/llama.cpp@sha256:9abaead7ab047ce5b15d20277e42436f0b6298323c2cd1bedf8732c7dda8226c \
    --model /model.gguf --host 127.0.0.1 --port 18081 --alias fixture \
    --ctx-size 8192 --parallel 1 --threads 6 --jinja --temp 0 --seed 42 \
    --chat-template-kwargs '{"enable_thinking":false}')

wait_http() {
    attempts=0
    until docker exec "$worker" curl -fsS --max-time 2 "$@" >/dev/null 2>&1; do
        attempts=$((attempts + 1))
        if [ "$attempts" -ge 60 ]; then
            docker logs --tail 25 "$worker" >&2
            docker logs --tail 25 "$inference" >&2
            return 1
        fi
        sleep 1
    done
}

wait_http -u "opencode:$password" http://127.0.0.1:18080/api/info
wait_http http://127.0.0.1:18081/health

contract_result=0
docker exec --env PYTHONDONTWRITEBYTECODE=1 --env PHASE0_URL=http://127.0.0.1:18080 \
    --env PHASE0_LOCATION="$worktree" --env PHASE0_PASSWORD="$password" \
    --env PHASE0_MARKER="$marker" --env PHASE0_AGENT=delegated-worker \
    --env PHASE0_PROVIDER=phase0-local --env PHASE0_MODEL=fixture \
    "$worker" python3 /phase0/tests/phase0/test_contract.py -v || contract_result=$?

docker exec "$worker" sh -eu -c '
    test "$(id -u)" -ne 0
    test ! -e "$1/marker.txt"
    test ! -e /var/run/docker.sock
    test ! -e /tmp/phase0-project-plugin-loaded
    git status --porcelain >/dev/null
    if touch "$1/.git/phase0-write"; then exit 1; fi
    if curl -fsS --connect-timeout 2 http://192.0.2.1/; then exit 1; fi
    printf "%s\n" fixture > phase0-write.txt
' sh "$baseline"
test -f "$worktree/phase0-write.txt"
test ! -e "$baseline/phase0-write.txt"

docker run --rm --pull never --network none --read-only \
    --cap-drop ALL --security-opt no-new-privileges --user 65534:65534 \
    --tmpfs /tmp:rw,nosuid,nodev,mode=1777,size=256m \
    --tmpfs /build:rw,exec,nosuid,nodev,mode=1777,size=256m \
    --mount "type=bind,src=$worktree,dst=/fixture,readonly" \
    --workdir /fixture --env HOME=/tmp --env RUSTC_WRAPPER= \
    --env CARGO_HOME=/tmp/cargo --env CARGO_TARGET_DIR=/build/target \
    rust:1.100-trixie sh -eu -c '
        if touch /fixture/phase0-verifier-write; then exit 1; fi
        cp -R Cargo.toml src /tmp/
        cd /tmp
        cargo test --offline
    '
test -z "$(git -C "$baseline" status --porcelain)"
exit "$contract_result"
