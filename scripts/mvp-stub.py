"""A throwaway OpenAI-compatible server, for verifying Prism's wire
protocol only. It is not inference: every request gets one canned,
deterministic completion, and `/v1/models` lists one fake model whose
scenario is decided by a global the request itself selects.

This exists so the chat, session, and tool paths can be exercised with no
credential and no GPU. The word ECHOED appears in every reply so a grep
for it proves Prism's response parsing assembled it.
"""

from __future__ import annotations

import json
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer

MODEL = "stub-model"
SCENARIO = {"mode": "plain"}


def _completion(prompt: str) -> str:
    """Pick the reply the scenario wants."""
    mode = SCENARIO["mode"]
    if mode == "tool":
        # The exact JSON shape an agent call has to parse back out.
        return json.dumps(
            {
                "tool_calls": [
                    {
                        "id": "call_stub_1",
                        "function": {
                            "name": "shell",
                            "arguments": json.dumps({"command": "echo STUB_SHELL_OK"}),
                        },
                    }
                ]
            }
        )
    if mode == "error":
        # A refusal the client should surface as an error, not panic on.
        raise RuntimeError("STUB_REFUSES")
    return f"ECHOED: {prompt.strip()}"


class Handler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"

    def log_message(self, *_a):  # keep the log readable
        pass

    def _json(self, obj, code=200):
        body = json.dumps(obj).encode()
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        if self.path in ("/v1/models", "/models"):
            return self._json(
                {
                    "object": "list",
                    "data": [
                        {
                            "id": MODEL,
                            "object": "model",
                            "created": 0,
                            "owned_by": "stub",
                        }
                    ],
                }
            )
        return self._json({"error": {"message": f"no route {self.path}"}}, 404)

    def do_POST(self):
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            req = json.loads(raw or b"{}")
        except Exception:
            return self._json({"error": {"message": "bad json"}}, 400)

        path = self.path.split("?")[0]
        if path == "/__scenario":
            # test-only: choose which canned reply to give
            SCENARIO["mode"] = req.get("mode", "plain")
            return self._json({"ok": True, "mode": SCENARIO["mode"]})

        if path in ("/v1/chat/completions", "/chat/completions"):
            try:
                content = _completion(
                    "\n".join(
                        m.get("content", "")
                        for m in req.get("messages", [])
                        if isinstance(m, dict)
                    )
                )
            except RuntimeError as exc:
                return self._json({"error": {"message": str(exc)}}, 400)

            # Prism streams by default (`stream: true`) and decodes SSE, so a
            # single JSON body yields no `data:` lines and an empty reply. The
            # whole completion goes out as one delta, which is legal SSE and is
            # what the client is looking for.
            if req.get("stream"):
                if SCENARIO["mode"] == "tool":
                    message = {
                        "role": "assistant",
                        "content": None,
                        "tool_calls": json.loads(content)["tool_calls"],
                    }
                    finish = "tool_calls"
                else:
                    message = {"role": "assistant", "content": content}
                    finish = "stop"
                chunk = {
                    "id": "chatcmpl-stub",
                    "object": "chat.completion.chunk",
                    "created": 0,
                    "model": req.get("model", MODEL),
                    "choices": [
                        {"index": 0, "delta": message, "finish_reason": finish}
                    ],
                }
                done = dict(chunk)
                done["choices"] = [{"index": 0, "delta": {}, "finish_reason": "stop"}]
                body = (
                    f"data: {json.dumps(chunk)}\n\n"
                    f"data: {json.dumps(done)}\n\n"
                    "data: [DONE]\n\n"
                ).encode()
                self.send_response(200)
                self.send_header("Content-Type", "text/event-stream")
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)
                return None

            payload = {
                "id": "chatcmpl-stub",
                "object": "chat.completion",
                "created": 0,
                "model": req.get("model", MODEL),
                "choices": [
                    {
                        "index": 0,
                        "message": {"role": "assistant", "content": content},
                        "finish_reason": "stop",
                    }
                ],
                "usage": {"prompt_tokens": 1, "completion_tokens": 1, "total_tokens": 2},
            }
            # The tool scenario must put the call where a client looks
            # for tool calls, since that is what the agent path parses.
            if SCENARIO["mode"] == "tool":
                payload["choices"][0]["message"]["content"] = None
                payload["choices"][0]["message"]["tool_calls"] = json.loads(
                    content
                )["tool_calls"]
                payload["choices"][0]["finish_reason"] = "tool_calls"
            return self._json(payload)

        return self._json({"error": {"message": f"no route {path}"}}, 404)


if __name__ == "__main__":
    import sys

    port = int(sys.argv[1]) if len(sys.argv) > 1 else 8731
    ThreadingHTTPServer(("127.0.0.1", port), Handler).serve_forever()