"""Prism's video sidecar: a loopback daemon Prism owns.

The Rust core speaks to an already-running sidecar over the contract in
`crates/prism-core/src/media.rs`. This package implements that contract and
the daemon's lifecycle — lazy start, reuse, and an idle self-stop.
"""

from .server import DEFAULT_FRAMES, DONE_STATUSES, FAILED_STATUSES, Task, serve, main

__all__ = [
    "DEFAULT_FRAMES",
    "DONE_STATUSES",
    "FAILED_STATUSES",
    "Task",
    "serve",
    "main",
]