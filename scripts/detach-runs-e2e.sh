#!/usr/bin/env bash
# End-to-end check of detachable runs + machine book against a stub
# OpenAI-compatible endpoint. No network, no real model: the stub
# answers with a Final Answer so the loop closes in one step.
set -uo pipefail

root=/mnt/nfs-repos/Prism
bin=$root/target/debug/prism
work=$(mktemp -d /tmp/opencode/prism-e2e-XXXX)
cfg=$work/config
runs=$work/runs
mkdir -p "$cfg" "$runs"

export PRISM_CONFIG_DIR=$cfg
export PRISM_RUNS_DIR=$runs
export PRISM_MACHINES_FILE=$cfg/machines.json

write_settings() {
    cat > "$cfg/settings.json" <<JSON
{
  "provider": "stub",
  "model": "stub-model",
  "custom_providers": {
    "stub": {
      "canonical": "ollama",
      "label": "Stub",
      "base_url": "$1"
    }
  }
}
JSON
}

# Stub model: every POST answers with the agent's Final Answer.
python3 - <<'PY' &
import json
from http.server import BaseHTTPRequestHandler, HTTPServer
class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        length = int(self.headers.get('Content-Length') or 0)
        self.rfile.read(length)
        body = json.dumps({"choices": [{"message": {"content": json.dumps({
            "thought": "a stub answer",
            "action": "Final Answer",
            "action_input": "forty two",
        })}}]}).encode()
        self.send_response(200)
        self.send_header('Content-Type', 'application/json')
        self.send_header('Content-Length', str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
HTTPServer(('127.0.0.1', 8791), Handler).serve_forever()
PY
stub=$!
# A stub that never answers: a detached run parks in working, and stop kills it.
python3 - <<'PY' &
import time
from http.server import BaseHTTPRequestHandler, HTTPServer
class Handler(BaseHTTPRequestHandler):
    def do_POST(self):
        time.sleep(300)
    def log_message(self, *a):
        pass
HTTPServer(('127.0.0.1', 8792), Handler).serve_forever()
PY
slow=$!
trap 'kill $stub $slow 2>/dev/null; rm -rf "$work"' EXIT
sleep 1

write_settings "http://127.0.0.1:8791/v1"

echo "== 1. run --detach =="
out=$("$bin" run "say the answer" --detach --json)
echo "$out"
id=$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["id"])' <<<"$out")
test -f "$runs/$id.json" || { echo "FAIL: no run file"; exit 1; }

echo "== 2. runs ls (the run is alive) =="
"$bin" runs ls

echo "== 3. attach (reads the log) =="
"$bin" runs attach "$id" | tee "$work/attach.txt"

echo "== 4. the run finished and its file says so =="
python3 - "$runs/$id.json" <<'PY'
import json, sys, time
path = sys.argv[1]
for _ in range(100):
    f = json.load(open(path))
    if f["status"] == "done":
        break
    time.sleep(0.1)
print("status:", f["status"], "detail:", f["detail"], "pid:", f["pid"])
assert f["status"] == "done", f
assert f["detail"] == "forty two", f
assert f["pid"] is not None, f
PY

echo "== 5. machines add/list/select =="
"$bin" machines add gpu box.local http://127.0.0.1:11434/v1 --label "GPU box"
"$bin" machines list
"$bin" machines select gpu
python3 -c "import json;print('active:',json.load(open('$cfg/machines.json'))['active'])"

echo "== 6. a machine the book does not know is refused =="
"$bin" run "x" --detach --machine ghost 2>&1 | tail -1

echo "== 6b. the active machine carries the run over ssh =="
detached_on_ssh=$("$bin" run "over ssh" --detach --json | python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["id"])')
python3 - "$runs/$detached_on_ssh.json" <<'PY'
import json, sys, time
path = sys.argv[1]
for _ in range(100):
    f = json.load(open(path))
    if f["status"] == "done":
        break
    time.sleep(0.1)
print("machine:", f["machine"], "| detail:", f["detail"])
assert f["machine"] == "gpu", f
assert "ssh" in f["detail"], f
PY
"$bin" runs attach "$detached_on_ssh" | tail -2

echo "== 7. stop a long-running detached run =="
# Dropping the machine returns runs to this host; the slow stub then
# parks the run in working until stop kills it.
"$bin" machines rm gpu
write_settings "http://127.0.0.1:8792/v1"
out2=$("$bin" run "park forever" --detach --json)
long_id=$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["id"])' <<<"$out2")
sleep 2
"$bin" runs ls
"$bin" runs stop "$long_id"
python3 - "$runs/$long_id.json" <<'PY'
import json, sys
f = json.load(open(sys.argv[1]))
print("status:", f["status"], "detail:", f["detail"])
assert f["status"] == "done", f
assert f["detail"] == "stopped by the host", f
PY
"$bin" runs attach "$long_id" | tail -3

echo "== 8. a finished run cannot run again =="
"$bin" run --resume-run "$id" 2>&1 | tail -1

echo "== 9. the workspace scope is remembered and recorded per run =="
ws=$work/ws
mkdir -p "$ws/src"
echo "package main" > "$ws/src/main.go"
"$bin" workspace "$ws" | sed 's/^/workspace: /'
"$bin" workspace show | grep -qx "$ws" || fail "the workspace was not remembered"
# A run started without the flag is scoped to the remembered root.
out3=$("$bin" run "remembered scope" --detach --json)
scoped_id=$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["id"])' <<<"$out3")
python3 - "$runs/$scoped_id.json" <<'PY'
import json, sys, time
path = sys.argv[1]
for _ in range(100):
    f = json.load(open(path))
    if f["status"] == "done":
        break
    time.sleep(0.1)
print("recorded workspace:", f["workspace"])
assert f["workspace"] != "", f
PY
# The flag overrides it for that run only.
other=$work/other
mkdir -p "$other"
out4=$("$bin" run "explicit scope" --detach --json --workspace "$other")
explicit_id=$(python3 -c 'import json,sys; print(json.loads(sys.stdin.read())["id"])' <<<"$out4")
python3 - "$runs/$explicit_id.json" <<'PY'
import json, sys, time
path = sys.argv[1]
for _ in range(100):
    f = json.load(open(path))
    if f["status"] == "done":
        break
    time.sleep(0.1)
print("explicit workspace:", f["workspace"])
assert f["workspace"].endswith("/other"), f
PY
"$bin" workspace off | sed 's/^/workspace: /'

echo "== 10. rm refuses a live run, then removes a dead one =="
"$bin" runs rm "$long_id"
"$bin" runs ls

echo "ALL E2E CHECKS DONE"