"""Python static type checking via `soldr lint python --check` (GATE-020, forge-ci/ci.yml#775)."""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def run() -> int:
    if shutil.which("soldr") is None:
        print("soldr not on PATH; cannot run basedpyright gate", file=sys.stderr)
        return 1
    proc = subprocess.run(
        ["soldr", "lint", "python", "--check"],
        cwd=ROOT,
        check=False,
    )
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(run())
