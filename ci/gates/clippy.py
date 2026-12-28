"""`soldr lint --check --only clippy` gate."""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def run() -> int:
    if shutil.which("soldr") is None:
        print("soldr not on PATH; cannot run clippy gate", file=sys.stderr)
        return 1
    proc = subprocess.run(
        ["soldr", "lint", "--check", "--only", "clippy", "--locked"],
        cwd=ROOT,
        check=False,
    )
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(run())
