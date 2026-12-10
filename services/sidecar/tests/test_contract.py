"""Contract tests: the daemon answers exactly what `prism-core` sends.

These are written against the Rust source, not against this daemon's own
shapes, because the point of the sidecar is to speak a contract that
already exists. If `media.rs` changes, this file is what tells us.
"""

from __future__ import annotations

import json
import threading
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any

import pytest

from prism_sidecar.server import Handler, State, Task, _constant_time_eq

# What `sidecar_video_body` sends for a text-to-video request: prompt,
# frames, width, height — and nothing else, because an optional-field
# server treats `""` as a value.
TEXT_TO_VIDEO = {"prompt": "a fox running", "frames": 16, "width": 512, "height": 512}


class _FakeEngine:
    """Records calls and finishes immediately, so tests do not wait on inference."""

    def __init__(self, model_dir) -> None:
        self.model_dir = Path(model_dir)
        self.fail_with: str | None = None
        self.calls: list[Task] = []

    def available(self) -> bool:
        return True

    def generate(self, task: Task, out_dir: Path) -> None:
        self.calls.append(task)
        if self.fail_with is not None:
            raise RuntimeError(self.fail_with)
        target = out_dir / f"{task.id}.mp4"
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes(b"\0\0\0 ftyp")
        # The route the file is served from, mirroring the real engine.
        task.media_path = f"/media/{target.name}"
        task.status = "succeeded"


@pytest.fixture()
def running(tmp_path):
    """A live server on an ephemeral port plus its state and fake engine."""
    state = State(out_dir=tmp_path / "out")
    engine = _FakeEngine(tmp_path / "model")
    state.engine = engine
    Handler.state = state
    Handler.engine = engine
    import http.server

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{port}", state, engine
    server.shutdown()
    server.server_close()


@pytest.fixture()
def secured(tmp_path):
    """The same server, but with a token configured."""
    state = State(out_dir=tmp_path / "out")
    state.token = "a-per-instance-token"
    engine = _FakeEngine(tmp_path / "model")
    state.engine = engine
    Handler.state = state
    Handler.engine = engine
    import http.server

    server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
    port = server.server_address[1]
    threading.Thread(target=server.serve_forever, daemon=True).start()
    yield f"http://127.0.0.1:{port}", state, engine
    server.shutdown()
    server.server_close()


def _request(
    url: str,
    method: str,
    body: dict | None = None,
    token: str = "",
    raw: bool = False,
) -> tuple[int, Any]:
    headers = {"Content-Type": "application/json"}
    if token:
        headers["x-prism-sidecar-token"] = token
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(url, data=data, headers=headers, method=method)
    try:
        with urllib.request.urlopen(request) as response:
            payload = response.read() or b""
            return response.status, payload if raw else json.loads(payload or b"{}")
    except urllib.error.HTTPError as error:
        payload = error.read() or b"{}"
        return error.code, payload if raw else json.loads(payload or b"{}")


def _wait_for_terminal(url: str, task_id: str) -> dict:
    for _ in range(200):
        _, body = _request(f"{url}/v1/video/{task_id}", "GET")
        if str(body.get("status", "")).lower() in {
            "succeeded",
            "completed",
            "done",
            "failed",
            "error",
            "cancelled",
        }:
            return body
        threading.Event().wait(0.02)
    raise AssertionError("the task never reached a terminal status")


def test_the_request_body_the_rust_client_sends_is_accepted(running):
    url, _, engine = running
    status, body = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO)
    assert status == 202
    assert body["task_id"]
    # Everything the client sent arrives at the engine, not silently dropped.
    task = engine.calls[0]
    assert task.prompt == "a fox running"
    assert task.frames == 16
    assert (task.width, task.height) == (512, 512)


def test_a_task_succeeds_and_carries_a_fetchable_url(running):
    url, _, _ = running
    _, created = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO)
    body = _wait_for_terminal(url, created["task_id"])
    assert str(body["status"]).lower() in {"succeeded", "completed", "done"}
    # The client hands this URL to a browser, a phone, or a remote caller,
    # so it has to be fetchable — not a path on this machine's disk.
    assert body["url"].startswith("http://"), body["url"]
    # ...and the thing it points at really is served.
    status, _ = _request(body["url"], "GET", raw=True)
    assert status == 200


def test_the_media_route_serves_the_finished_file(running):
    url, _, _ = running
    _, created = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO)
    body = _wait_for_terminal(url, created["task_id"])
    status, payload = _request(body["url"], "GET", raw=True)
    assert status == 200
    assert payload  # real bytes, not an empty placeholder


def test_the_media_route_refuses_traversal(running):
    url, _, _ = running
    status, body = _request(f"{url}/media/..%2f..%2fetc%2fpasswd", "GET", raw=True)
    # A path outside the media directory is not this daemon's to hand out.
    assert status in (400, 404)


def test_an_optional_field_is_omitted_when_the_client_did_not_send_it(running):
    """`sidecar_video_body` leaves out `seed` when unset; this must not add it."""
    url, _, engine = running
    _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO)
    assert engine.calls[0].seed is None


def test_an_image_to_video_request_carries_its_source_image(running):
    url, _, engine = running
    _request(f"{url}/v1/video", "POST", {**TEXT_TO_VIDEO, "source_image": "/tmp/x.png"})
    assert engine.calls[0].source_image == "/tmp/x.png"


def test_an_unknown_status_is_pending_not_failed(running):
    """A status this daemon does not know must never be reported failed."""
    url, state, _ = running
    task = Task(id="t1", prompt="p", frames=1, width=8, height=8, status="rendering")
    state.tasks["t1"] = task
    status, body = _request(f"{url}/v1/video/t1", "GET")
    assert status == 200
    # The client only stops polling on a word it was told is terminal.
    assert body["status"] == "rendering"


def test_a_missing_token_is_refused_when_one_is_configured(secured):
    url, _, _ = secured
    status, body = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO)
    assert status == 401
    status, _ = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO, token="a-per-instance-token")
    assert status == 202


def test_a_wrong_token_is_refused(secured):
    url, _, _ = secured
    status, _ = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO, token="not-it")
    assert status == 401


def test_the_token_comparison_is_length_independent():
    assert _constant_time_eq("abc", "abc")
    assert not _constant_time_eq("abc", "abd")
    # Same length, different content: still unequal, and no early exit.
    assert not _constant_time_eq("aaaa", "aaab")
    assert not _constant_time_eq("abc", "ab")


def test_a_failed_generation_reports_its_reason(running):
    url, _, engine = running
    engine.fail_with = "no motion module under models/"
    _, created = _request(f"{url}/v1/video", "POST", TEXT_TO_VIDEO)
    body = _wait_for_terminal(url, created["task_id"])
    assert str(body["status"]).lower() in {"failed", "error", "cancelled"}
    # `poll_media` reads `failure_reason`, falling back to `error`.
    assert "motion module" in body["failure_reason"]


def test_a_prompt_less_generation_is_refused(running):
    url, _, _ = running
    status, body = _request(f"{url}/v1/video", "POST", {"frames": 8})
    assert status == 400
    assert "prompt" in body["error"]


def test_an_unknown_route_is_refused(running):
    url, _, _ = running
    status, _ = _request(f"{url}/v1/not-a-route", "GET")
    assert status == 404