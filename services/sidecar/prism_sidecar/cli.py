"""The `prism-sidecar` entry point.

Thin on purpose: argument parsing and `--check-config` live next to the
daemon so one process can validate its own environment, and the real work
stays in `server.py` where it can be imported and tested.
"""

from __future__ import annotations

import sys

from .server import main

if __name__ == "__main__":
    sys.exit(main())