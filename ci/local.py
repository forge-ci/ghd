#!/usr/bin/env python3
"""`ci/local.py` -- the one entry point for the local CI loop.

zackees/ci.yml#6 section 11 ("bosn -> act: local CI is first class").

    python3 ci/local.py precheck              # ~seconds; the agent Stop-hook / pre-push gate
    python3 ci/local.py act                   # precheck, then the local gate lanes (lint via host soldr lint)
    python3 ci/local.py act --lanes fast      # selected-job diagnostic (lint jobs refused)
    python3 ci/local.py act --title "[ci-full] ..." --lanes fast  # a different tag selection

All logic lives in `ci/localrun/` (stdlib only, except where it shells
out to `uv run --no-project --with pyyaml` for `ci_lint` itself, which
needs PyYAML) -- this file is only argument parsing and dispatch, same
convention as `ci.py`/`ci/gates/`.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
if str(REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(REPO_ROOT))

# pylint: disable-next=wrong-import-position
from ci.lint import main as run_lint  # noqa: E402

# pylint: disable-next=wrong-import-position
from ci.localrun.act_orchestrate import run_act  # noqa: E402

# pylint: disable-next=wrong-import-position
from ci.localrun.precheck import run_precheck  # noqa: E402


def _cmd_precheck(args: argparse.Namespace) -> int:
    return run_precheck(REPO_ROOT, title=args.title or "").exit_code


def _cmd_lint(args: argparse.Namespace) -> int:
    argv = ["--no-cache"] if args.no_cache else []
    argv.extend(args.extra)
    return run_lint(argv)


def _cmd_act(args: argparse.Namespace) -> int:
    return run_act(REPO_ROOT, lanes_arg=args.lanes, title=args.title or "")


def _cmd_act_inner(_args: argparse.Namespace) -> int:
    print(
        "act-inner is retired; use python3 ci/local.py act for Bosn → act2",
        file=sys.stderr,
    )
    return 1


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(prog="ci/local.py")
    sub = parser.add_subparsers(dest="command", required=True)

    p_precheck = sub.add_parser(
        "precheck", help="ci_lint precheck --local (agent gate)"
    )
    p_precheck.add_argument(
        "--title", default=None, help="PR title to check tags against"
    )
    p_precheck.set_defaults(func=_cmd_precheck)

    p_lint = sub.add_parser(
        "lint",
        help="run unified soldr lint with client-side zccache fp caching",
    )
    p_lint.add_argument(
        "--no-cache",
        action="store_true",
        help="bypass the client-side zccache fp fingerprint cache",
    )
    p_lint.add_argument(
        "extra",
        nargs=argparse.REMAINDER,
        help="optional extra arguments forwarded to soldr lint --check",
    )
    p_lint.set_defaults(func=_cmd_lint)

    p_act = sub.add_parser(
        "act",
        help="precheck, then the local gate lanes (lint never runs under Bosn)",
    )
    p_act.add_argument(
        "--lanes",
        default=None,
        help="comma-separated non-lint job IDs for Bosn diagnostics (default: local gate)",
    )
    p_act.add_argument(
        "--title", default=None, help="PR title driving the act event (tags -> plan)"
    )
    p_act.set_defaults(func=_cmd_act)

    p_inner = sub.add_parser(
        "act-inner", help=argparse.SUPPRESS
    )  # container-only, see ci/localrun/act_inner.py
    p_inner.set_defaults(func=_cmd_act_inner)

    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
