"""Python static type checking via basedpyright (GATE-020).

Runs `basedpyright` using `[tool.basedpyright]` in `pyproject.toml` via
`uv run --no-project` so we get a hermetic basedpyright without triggering
the maturin/soldr wheel build.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def run() -> int:
    if shutil.which("uv") is None:
        print("uv not on PATH; cannot run basedpyright gate", file=sys.stderr)
        return 1
    cmd = [
        "uv",
        "run",
        "--no-project",
        "--with",
        "basedpyright",
        "--with",
        "pytest",
        "--with",
        "pyyaml",
        "basedpyright",
    ]
    print(f"+ {' '.join(cmd)}", flush=True)
    env = {
        k: v
        for k, v in os.environ.items()
        if k != "VIRTUAL_ENV" and not k.startswith("UV_")
    }
    proc = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    return proc.returncode


if __name__ == "__main__":
    raise SystemExit(run())
