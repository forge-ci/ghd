"""Run the pinned Python type checker used by Soldr's lint extras."""

import subprocess


def run() -> int:
    return subprocess.run(
        ["uvx", "--with", "pytest", "--with", "pyyaml", "basedpyright==1.40.2"],
        check=False,
    ).returncode
