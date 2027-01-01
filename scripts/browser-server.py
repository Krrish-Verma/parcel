"""Start an isolated Parcel instance for the browser suite."""

import os
from pathlib import Path
import signal
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
PARCEL = os.environ.get("PARCEL_BINARY", ROOT / "target/debug/parcel")

def interrupted(signum, frame):
    raise KeyboardInterrupt

signal.signal(signal.SIGTERM, interrupted)
with tempfile.TemporaryDirectory(prefix="parcel-browser-") as data:
    with subprocess.Popen([
        PARCEL, "serve", "--bind", "127.0.0.1:3137", "--data", data,
        "--frontend", ROOT / "frontend/dist",
    ]) as server:
        try:
            server.wait()
        except KeyboardInterrupt:
            server.terminate()
            server.wait(timeout=10)
