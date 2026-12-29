"""Python static type checking via pyrighter v0.4.0 (GATE-020, forge-ci/ci.yml#775)."""

from __future__ import annotations

import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PYRIGHTER_WHEEL = (
    "https://github.com/forge-ci/pyrighter/releases/download/v0.4.0/"
    "pyrighter-0.4.0-py3-none-any.whl"
)


def run() -> int:
    if shutil.which("uv") is None:
        print("uv not on PATH; cannot run pyrighter gate", file=sys.stderr)
        return 1
    proc = subprocess.run(
        [  # ci-lint: allow GEN-039 soldr lint python skips pyrighter extra until forge-ci/soldr#5777
            "uv",
            "run",
            "--no-project",
            "--with",
            PYRIGHTER_WHEEL,
            "--with",
            "pytest",
            "--with",
            "pyyaml",
            "pyrighter",
            "--threads",
            "4",
            "--baselinemode",
            "lock",
        ],
        cwd=ROOT,
        check=False,
    )
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(run())
