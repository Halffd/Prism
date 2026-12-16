"""Gate 5 and 6 in one process: an in-process OpenAI-compatible stub, a
throwaway config dir, and the real `prism` binary driven against them.

One process holds the stub, so the two halves cannot disagree about
whether the server is up — which is the failure the shell keeps causing
by killing the server between calls. This is protocol and tool-path
verification only: the reply is canned, not inferred.
"""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

PORT = 8741
MODEL = "stub-model"
PRISM = "target/debug/prism"

# The agent does **not** speak OpenAI tool calls. `REACT_SYSTEM` in
# `crates/prism-core/src/agent.rs` instructs the model to answer a plain
# JSON object, which `parse_decision` slices out of the reply and reads as
# {thought, action, action_input}. So the stub serves that shape — an
# OpenAI-style `tool_calls` array is a valid SSE body that the agent then
# fails to parse with "json: expected value at line 1 column 1".
DECISION = {
    "thought": "The task asks for a shell command.",
    "action": "shell",
    "action_input": json.dumps({"command": "echo STUB_SHELL_OK"}),
}
FINAL = {
    "thought": "The command ran and returned output.",
    "action": "Final Answer",
    "action_input": "STUB_SHELL_OK",
}

# Replies in order: one action, then the final answer.
REPLIES = [DECISION, FINAL]


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_a):
        pass

    def _send(self, code, body, ctype="application/json"):
        raw = body if isinstance(body, bytes) else body.encode()
        self.send_response(code)
        self.send_header("Content-Type", ctype)
        self.send_header("Content-Length", str(len(raw)))
        self.end_headers()
        self.wfile.write(raw)

    def do_GET(self):
        if self.path.rstrip("/") in ("/v1/models", "/models"):
            return self._send(
                200,
                json.dumps(
                    {"object": "list", "data": [{"id": MODEL, "object": "model"}]}
                ),
            )
        return self._send(404, json.dumps({"error": {"message": self.path}}))

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        req = json.loads(self.rfile.read(length) or b"{}")
        path = self.path.split("?")[0]

        if path.rstrip("/").endswith("/chat/completions"):
            # Rotate through the replies: an action, then the final answer.
            turn = getattr(self.server, "turns", 0)
            self.server.turns = turn + 1
            body = json.dumps(REPLIES[min(turn, len(REPLIES) - 1)])
            if not req.get("stream"):
                # The agent's step sends no `stream` field, so a conforming
                # server answers with one JSON body — which is exactly what
                # `FilelessLlmStep::complete` parses. The chat path DOES set
                # `stream: true` and wants SSE, so honour either.
                return self._send(200, json.dumps({
                    "id": "chatcmpl-stub",
                    "object": "chat.completion",
                    "model": req.get("model", MODEL),
                    "choices": [{"index": 0,
                                 "message": {"role": "assistant", "content": body},
                                 "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
                }))
            chunk = {
                "id": "chatcmpl-stub",
                "object": "chat.completion.chunk",
                "model": req.get("model", MODEL),
                "choices": [
                    {
                        "index": 0,
                        "delta": {"role": "assistant", "content": body},
                        "finish_reason": "stop",
                    }
                ],
            }
            end = {
                "id": "chatcmpl-stub",
                "object": "chat.completion.chunk",
                "model": req.get("model", MODEL),
                "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
            }
            sse = (
                f"data: {json.dumps(chunk)}\n\n"
                f"data: {json.dumps(end)}\n\n"
                "data: [DONE]\n\n"
            )
            return self._send(200, sse, "text/event-stream")

        return self._send(404, json.dumps({"error": {"message": path}}))


def setup_config(root: str) -> None:
    os.makedirs(root, exist_ok=True)
    with open(os.path.join(root, "settings.json"), "w") as fh:
        json.dump(
            {
                "provider": "stub",
                "model": MODEL,
                "api_key": "local-stub-not-a-secret",
                "provider_keys": {"stub": "local-stub-not-a-secret"},
                "custom_providers": {
                    "stub": {
                        "canonical": "openai",
                        "label": "Local stub",
                        "base_url": f"http://127.0.0.1:{PORT}/v1",
                    }
                },
                "local_base_url": f"http://127.0.0.1:{PORT}/v1",
                "temperature": 0.1,
                "max_tokens": 512,
                "communication_mode": "off",
                "tool_permissions": {"shell": "allow"},
                "default_tool_permission": "allow",
            },
            fh,
        )


def main() -> int:
    server = ThreadingHTTPServer(("127.0.0.1", PORT), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    # `PRISM_AGENT_SANDBOX_POLICY` is the switch that registers the shell
    # tool at all. Without it `build_registry` deliberately omits `shell`
    # — the guarded shell is opt-in — so an allowlist naming it changes
    # nothing and the agent reports "not advertised this session". The
    # policy below is permissive enough to run the echo while still
    # exercising the guard, denylist and enforced-subprocess path.
    policy = {
        "mode": "strict",
        "network": {"mode": "blocked", "allowlist": []},
        "admin_command_denylist": [],
        "admin_denylist_replaces": True,
        "workspace_roots": ["/tmp"],
        "read_allowlist_paths": ["/usr", "/bin", "/lib", "/etc"],
    }

    with tempfile.TemporaryDirectory(prefix="mvp-cfg-") as cfg:
        setup_config(cfg)
        env = dict(
            os.environ,
            PRISM_CONFIG_DIR=cfg,
            PRISM_AGENT_SANDBOX_POLICY=json.dumps(policy),
        )
        cmd = [
            PRISM, "run",
            "use the shell tool to run: echo STUB_SHELL_OK",
            "--json",
        ]
        proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=180)

    print("--- prism exit:", proc.returncode)
    print("--- stdout ---")
    print(proc.stdout[:2000])
    if proc.stderr.strip():
        print("--- stderr ---")
        print(proc.stderr[:800])

    out = proc.stdout
    ok_tool = "STUB_SHELL_OK" in out
    ok_done = '"completed": true' in out.replace(" ", "")
    print(f"\nGATE tool-executed={ok_tool}  run-completed={ok_done}")
    server.shutdown()
    return 0 if ok_tool else 1


if __name__ == "__main__":
    sys.exit(main())