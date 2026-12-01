"""Run the host publishing checks, or replay a CI job explicitly with Bosn."""

from __future__ import annotations

import argparse
import os
import subprocess
import sys

WORKFLOW = ".github/workflows/ci.yml"

BOSN_LANES = ("precheck", "fast")
LOCAL_LANES = ("lint", "compile", "py-static")
LANES = (*LOCAL_LANES, *BOSN_LANES)

HOST_COMMANDS = {
    "lint": (
        ("python3", "-m", "ci_lint", "precheck", "--repo", ".", "--local"),
        ("./ci.py", "loc"),
        ("./ci.py", "action_yaml"),
        ("./ci.py", "action_surface"),
    ),
    "compile": (("python3", "ci/fast.py", "static"),),
    "py-static": (("soldr", "lint", "rust", "--check", "--cross-dylint"),),
}


def lane_commands(lane: str) -> list[list[str]]:
    """The argv list one lane runs, in order; the first failure stops it."""
    if lane in HOST_COMMANDS:
        return [list(command) for command in HOST_COMMANDS[lane]]
    if lane in BOSN_LANES:
        return [
            [
                "bosn",
                "ci",
                "run",
                "--workspace",
                ".",
                "--workflow",
                WORKFLOW,
                "--trigger",
                "pr",
                "--wait",
                "--json",
                "--job",
                lane,
            ]
        ]
    raise ValueError(f"unknown lane {lane!r}; expected one of {', '.join(LANES)}")


def _run_lane(lane: str) -> int:
    for command in lane_commands(lane):
        print(f"[local_gate] {lane}: {' '.join(command)}", file=sys.stderr)
        sys.stderr.flush()
        try:
            returncode = subprocess.run(command, check=False).returncode
        except OSError as error:
            print(f"[local_gate] cannot start {command[0]}: {error}", file=sys.stderr)
            return 1
        if returncode != 0:
            return returncode
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--lane", choices=LANES, default=None)
    args = parser.parse_args(argv)

    if args.lane in BOSN_LANES:
        # Replace this process so Bosn's `--json` report reaches stdout
        # untouched for the `[gate.replay]` evidence check.
        (command,) = lane_commands(args.lane)
        print(f"[local_gate] {args.lane}: {' '.join(command)}", file=sys.stderr)
        sys.stderr.flush()
        try:
            os.execvp(command[0], command)
        except OSError as error:
            print(f"[local_gate] cannot start {command[0]}: {error}", file=sys.stderr)
            return 1

    for lane in (args.lane,) if args.lane else LOCAL_LANES:
        returncode = _run_lane(lane)
        if returncode != 0:
            return returncode
    return 0


if __name__ == "__main__":
    sys.exit(main())
