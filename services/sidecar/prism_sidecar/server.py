"""The Prism video sidecar daemon.

The Rust side (`crates/prism-core`) already owns this contract; this file
implements it on the Python side and nothing more. Reading the Rust is the
only way to get it right, and every shape below is quoted from it:

* `POST /v1/video` (`media.rs: sidecar_video_body`) with
  `prompt`, `frames`, `width`, `height`, and optionally `seed`,
  `source_image`, `steps`. Answer with a task id.
* `GET /v1/video/{task_id}` (`media.rs: poll_media`) answered with
  `{"status": ..., "url": ...}`. `status` is matched case-insensitively
  against `succeeded`/`completed`/`done` for done and
  `failed`/`error`/`cancelled` for failed; anything else is treated as
  still-pending and polled again.
* Auth is the header `x-prism-sidecar-token` (`sidecar.rs: TOKEN_HEADER`),
  a per-install token read from a file the user chose.

The daemon binds loopback only: `127.0.0.1`, never `0.0.0.0`. A video
generator is not something to expose on a network port, and the token
exists because an open port is not an open door.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
import threading
import time
import uuid
from dataclasses import dataclass, field
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path
from typing import Any

# The frame count the Rust client sends when the duration is unset, and the
# ceiling it clamps to. Mirrored so a misconfiguration is visible here rather
# than as a silent mismatch.
DEFAULT_FRAMES = 16
MAX_FRAMES = 32

# Terminal statuses the client matches, case-insensitively. Anything else —
# including "" and "queued" — is pending, so a status we do not know about
# only ever means "keep waiting", never "call it failed".
DONE_STATUSES = frozenset({"succeeded", "completed", "done"})
FAILED_STATUSES = frozenset({"failed", "error", "cancelled"})


@dataclass
class Task:
    """One generation. The client polls it by id until it is done."""

    id: str
    prompt: str
    frames: int
    width: int
    height: int
    source_image: str | None = None
    seed: int | None = None
    steps: int | None = None
    status: str = "queued"
    url: str | None = None
    failure_reason: str | None = None
    created_at: float = field(default_factory=time.time)
    # Where the finished file is served from, relative to this daemon.
    # The handler converts this into a full URL for the caller.
    media_path: str | None = None

    def public(self, origin: str = "") -> dict[str, Any]:
        body: dict[str, Any] = {"task_id": self.id, "status": self.status}
        if self.media_path is not None:
            # An absolute URL, because the caller hands this to something
            # that has no idea how to resolve a bare path.
            body["url"] = f"{origin}{self.media_path}" if origin else self.media_path
        if self.url is not None:
            body.setdefault("url", self.url)
        if self.failure_reason is not None:
            body["failure_reason"] = self.failure_reason
        return body


class Engine:
    """The inference backend.

    A stub that answers honestly rather than pretending: without weights on
    disk it reports failed with the reason, instead of hanging or returning
    a placeholder file the caller would hand to a user as their video.
    """

    def __init__(self, model_dir: Path) -> None:
        self._model_dir = Path(model_dir)
        self._pipeline: Any = None
        self._loaded: str | None = None

    def available(self) -> bool:
        for pattern in ("*.safetensors", "*.ckpt", "*.gguf"):
            if any(self._model_dir.glob(pattern)):
                return True
        return False

    def _load(self) -> Any:
        if self._pipeline is not None:
            return self._pipeline
        try:
            import torch  # noqa: F401  (import proves the runtime exists)
            from diffusers import AnimateDiffPipeline, DDIMScheduler
            from diffusers.utils import export_to_video
        except ImportError as error:  # pragma: no cover - env-dependent
            raise RuntimeError(f"inference dependencies missing: {error}") from error
        checkpoints = sorted(self._model_dir.glob("*.safetensors"))
        if not checkpoints:
            raise RuntimeError(f"no motion module under {self._model_dir}")
        # CPU by default: a phone or a headless box is far more likely here
        # than a CUDA machine, and letting torch decide is slower and noisier.
        pipeline = AnimateDiffPipeline.from_single_file(
            str(checkpoints[0]),
            torch_dtype=torch.float32,
        )
        pipeline.scheduler = DDIMScheduler.from_config(pipeline.scheduler.config)
        try:
            pipeline.enable_sequential_cpu_offload()
        except Exception:  # noqa: BLE001 - offload is an optimisation
            pass
        self._pipeline = pipeline
        self._export = export_to_video
        return pipeline

    def generate(self, task: Task, out_dir: Path) -> None:
        pipeline = self._load()
        out_dir.mkdir(parents=True, exist_ok=True)
        target = out_dir / f"{task.id}.mp4"
        prompt = task.prompt
        frames = min(task.frames, MAX_FRAMES)
        if task.source_image:
            from PIL import Image

            image = Image.open(_materialise(task.source_image, out_dir))
            image = image.resize((task.width, task.height))
            result = pipeline(
                prompt=prompt,
                image=image,
                num_frames=frames,
                guidance_scale=7.5,
                num_inference_steps=task.steps or 25,
                generator=None,
            )
        else:
            result = pipeline(
                prompt=prompt,
                num_frames=frames,
                guidance_scale=7.5,
                num_inference_steps=task.steps or 25,
                generator=None,
            )
        out = result.frames[0] if isinstance(result.frames, list) else result.frames
        self._export(out, str(target))
        # The media route is where the file is served from; the handler
        # turns this into a full URL using the origin the client asked on,
        # so whoever the caller hands it to can fetch it.
        task.media_path = f"/media/{target.name}"
        task.status = "succeeded"


def _materialise(spec: str, out_dir: Path) -> str:
    """A `source_image` the client sends is either a path or a data URL."""
    if spec.startswith("data:"):
        import base64
        import binascii

        payload = spec.split(",", 1)[1]
        written = out_dir / "source.png"
        written.write_bytes(base64.b64decode(payload or ""))
        return str(written)
    return spec


class State:
    """Tasks, and the idle clock that stops this process."""

    def __init__(self, out_dir: Path, token: str = "", engine: Any = None) -> None:
        self.out_dir = Path(out_dir)
        self.tasks: dict[str, Task] = {}
        self.lock = threading.Lock()
        self.last_activity = time.monotonic()
        # An empty token means "no auth configured"; the handler treats
        # that as open, which is right for a dev run and wrong for install.
        self.token = token
        self.engine = engine

    def note_activity(self) -> None:
        self.last_activity = time.monotonic()

    def add(self, task: Task) -> None:
        with self.lock:
            self.tasks[task.id] = task
        threading.Thread(target=self._run, args=(task,), daemon=True).start()

    def _run(self, task: Task) -> None:
        try:
            self.engine.generate(task, self.out_dir)
        except Exception as error:  # noqa: BLE001 - reported to the caller
            task.status = "failed"
            task.failure_reason = str(error)

    def get(self, task_id: str) -> Task | None:
        with self.lock:
            return self.tasks.get(task_id)


class Handler(BaseHTTPRequestHandler):
    server_version = "prism-sidecar"
    protocol_version = "HTTP/1.1"

    # Injected at startup; see `serve`.
    state: State = None  # type: ignore[assignment]
    engine: Engine = None  # type: ignore[assignment]

    def log_message(self, fmt: str, *args: Any) -> None:
        sys.stderr.write("%s - %s\n" % (self.address_string(), fmt % args))

    # -- plumbing ----------------------------------------------------------

    def _send(self, status: int, body: dict[str, Any]) -> None:
        payload = json.dumps(body).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(payload)))
        self.end_headers()
        self.wfile.write(payload)

    def _origin(self) -> str:
        """`http://host:port` from the request's Host header."""
        host = (self.headers.get("Host") or "").strip()
        return f"http://{host}" if host else ""

    def _authorised(self) -> bool:
        expected = self.state.token
        if not expected:
            return True
        presented = self.headers.get("x-prism-sidecar-token")
        if presented is None:
            return False
        # Constant-length compare: a timing side channel here would let a
        # local process enumerate the token.
        return _constant_time_eq(presented, expected)

    def _read_json(self) -> dict[str, Any] | None:
        length = int(self.headers.get("Content-Length") or 0)
        raw = self.rfile.read(length) if length else b""
        try:
            return json.loads(raw or b"{}")
        except json.JSONDecodeError:
            return None

    # -- routes ------------------------------------------------------------

    def do_POST(self) -> None:
        if not self._authorised():
            self._send(401, {"error": "missing or invalid sidecar token"})
            return
        path = self.path.split("?", 1)[0]
        if path != "/v1/video":
            self._send(404, {"error": f"no route {path}"})
            return
        body = self._read_json()
        if body is None:
            self._send(400, {"error": "request body is not JSON"})
            return
        prompt = str(body.get("prompt") or "").strip()
        if not prompt:
            # A prompt-less generation is a client mistake; saying so beats
            # burning a slot on it.
            self._send(400, {"error": "prompt is required"})
            return
        self.state.note_activity()
        task = Task(
            id=uuid.uuid4().hex,
            prompt=prompt,
            frames=int(body.get("frames") or DEFAULT_FRAMES),
            width=int(body.get("width") or 512),
            height=int(body.get("height") or 512),
            source_image=body.get("source_image"),
            seed=body.get("seed"),
            steps=body.get("steps"),
        )
        self.state.add(task)
        self._send(202, task.public())

    def do_GET(self) -> None:
        if not self._authorised():
            self._send(401, {"error": "missing or invalid sidecar token"})
            return
        path = self.path.split("?", 1)[0]
        if path.startswith("/v1/video/"):
            task_id = path[len("/v1/video/") :]
            self.state.note_activity()
            task = self.state.get(task_id)
            if task is None:
                self._send(404, {"error": f"no task {task_id}"})
                return
            # The origin the caller asked on: with it the URL is fetchable
            # by whatever they hand it to, without it they got a path.
            self._send(200, task.public(self._origin()))
            return
        if path == "/v1/health":
            self._send(
                200,
                {
                    "status": "ok" if self.engine.available() else "no-model",
                    "token_file": bool(self.state.token),
                },
            )
            return
        if path.startswith("/media/"):
            self._serve_media(path[len("/media/") :])
            return
        self._send(404, {"error": f"no route {path}"})

    def _serve_media(self, name: str) -> None:
        """Stream a finished generation.

        The client reads `url` and hands it to a browser, a phone, or
        whatever asked for the video — so the address has to be fetchable,
        not a path on the daemon's own disk. This is that address.
        """
        # Only a bare file name is served: no traversal, no absolutes.
        if "/" in name or ".." in name or not name:
            self._send(400, {"error": "invalid media name"})
            return
        target = (self.state.out_dir / name).resolve()
        if not target.is_file() or self.state.out_dir.resolve() not in target.parents:
            self._send(404, {"error": "no such media"})
            return
        media_type = "video/mp4" if name.endswith(".mp4") else "application/octet-stream"
        size = target.stat().st_size
        self.send_response(200)
        self.send_header("Content-Type", media_type)
        self.send_header("Content-Length", str(size))
        self.end_headers()
        with open(target, "rb") as handle:
            while chunk := handle.read(64 * 1024):
                self.wfile.write(chunk)


def _constant_time_eq(a: str, b: str) -> bool:
    if len(a) != len(b):
        return False
    result = 0
    for left, right in zip(a.encode("utf-8"), b.encode("utf-8")):
        result |= left ^ right
    return result == 0


def serve(
    *,
    port: int,
    token: str,
    idle_secs: int,
    config_root: Path,
    out_dir: Path,
    model_dir: Path,
    host: str = "127.0.0.1",
) -> None:
    """Run the daemon until the idle window elapses.

    Idle is measured from the last request, not from the last generation,
    because the caller's polling *is* activity: a long render should not be
    reaped halfway through.
    """
    state = State(out_dir=out_dir, token=token, engine=Engine(model_dir=model_dir))
    Handler.state = state
    Handler.engine = state.engine

    server = ThreadingHTTPServer((host, port), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    # A second process holding the port is not this one to fix: refusing to
    # start is far better than serving on a port somebody else owns.
    sys.stderr.write(
        "prism-sidecar listening on %s:%d (idle %ds, %s)\n"
        % (
            host,
            port,
            idle_secs,
            "model found" if state.engine.available() else "no model configured",
        )
    )
    stop = threading.Event()

    def watch() -> None:
        while not stop.wait(1.0):
            if time.monotonic() - state.last_activity > idle_secs:
                sys.stderr.write("idle window elapsed; shutting down\n")
                server.shutdown()
                stop.set()

    threading.Thread(target=watch, daemon=True).start()
    try:
        while not stop.wait(0.5):
            pass
    except KeyboardInterrupt:  # pragma: no cover - interactive
        pass
    finally:
        server.server_close()


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(prog="prism-sidecar")
    parser.add_argument("--port", type=int, default=8190)
    parser.add_argument("--token", default="")
    parser.add_argument("--idle-secs", type=int, default=300)
    parser.add_argument("--config-root", default=os.path.expanduser("~/.config/prism"))
    parser.add_argument("--check-config", action="store_true")
    args = parser.parse_args(argv)

    config_root = Path(args.config_root)
    out_dir = config_root / "media" / "video"
    model_dir = config_root / "models"
    if args.check_config:
        engine = Engine(model_dir)
        print(json.dumps({"port": args.port, "model_dir": str(model_dir), "model_found": engine.available()}))
        return 0
    serve(
        port=args.port,
        token=args.token,
        idle_secs=args.idle_secs,
        config_root=config_root,
        out_dir=out_dir,
        model_dir=model_dir,
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())