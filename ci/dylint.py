"""Dylint lane helper: resolves declared cross targets and delegates to `soldr lint`.

`.github/workflows/ci.yml`'s `dylint` job runs `ci/dylint.py --print-cross-targets`
to feed `setup-soldr`'s `dylint-targets` input from `ci.toml`'s `[platforms]`
table, and then invokes `soldr lint rust --check --cross-dylint` directly.
Invoking `ci/dylint.py` directly delegates to that same unified `soldr lint`
command (GEN-039: `soldr lint` is the sole lint entry point).
"""

from __future__ import annotations

import argparse
import json
import shlex
import subprocess
import sys
import time
from dataclasses import dataclass
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci._env import ChildEnv, EnvKey, EnvSnapshot  # noqa: E402

HOST_PLATFORM_ID = "linux-x64"
SOLDR_LINT_CMD: tuple[str, ...] = (
    "soldr",
    "lint",
    "rust",
    "--check",
    "--cross-dylint",
)


@dataclass(frozen=True)
class DylintTarget:
    """One declared platform's Dylint identity (ci.toml `[platforms]`)."""

    platform_id: str
    triple: str
    is_host: bool


@dataclass(frozen=True)
class DylintPassResult:
    """Outcome of the unified `soldr lint` invocation."""

    targets: tuple[str, ...]
    command: tuple[str, ...]
    seconds: float
    returncode: int


def _encode_results(results: list[DylintPassResult]) -> str:
    return json.dumps(
        [
            {
                "targets": list(r.targets),
                "command": list(r.command),
                "seconds": round(r.seconds, 3),
                "returncode": r.returncode,
            }
            for r in results
        ],
        indent=2,
    )


def parse_platforms(repo: Path) -> list[DylintTarget]:
    ci_toml_path = repo / "ci.toml"
    with ci_toml_path.open("rb") as fh:
        data: object = tomllib.load(fh)
    if not isinstance(data, dict):
        raise SystemExit(f"ci/dylint.py: ci.toml root is not a table at {ci_toml_path}")
    platforms: object = data.get("platforms", {})
    if not isinstance(platforms, dict) or not platforms:
        raise SystemExit(
            f"ci/dylint.py: ci.toml has no [platforms] table at {ci_toml_path}"
        )
    out: list[DylintTarget] = []
    for platform_id, entry in sorted(platforms.items()):
        if not isinstance(platform_id, str) or not isinstance(entry, dict):
            continue
        triple = entry.get("target")
        if not isinstance(triple, str):
            raise SystemExit(
                f"ci/dylint.py: platform {platform_id!r} missing string target"
            )
        out.append(
            DylintTarget(
                platform_id=platform_id,
                triple=triple,
                is_host=(platform_id == HOST_PLATFORM_ID),
            )
        )
    if not any(t.is_host for t in out):
        raise SystemExit(
            f"ci/dylint.py: ci.toml [platforms] has no '{HOST_PLATFORM_ID}' entry"
        )
    return out


def _run(cmd: list[str]) -> tuple[int, float]:
    print(f"+ {shlex.join(cmd)}", flush=True)
    start = time.monotonic()
    env = ChildEnv.inherit().remove(EnvKey.RUSTUP_TOOLCHAIN).build()
    proc = subprocess.run(cmd, cwd=ROOT, env=env, check=False)
    return proc.returncode, time.monotonic() - start


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--repo", default=str(ROOT))
    parser.add_argument(
        "--results-out", default=None, help="write DylintPassResult[] JSON here"
    )
    parser.add_argument(
        "--print-cross-targets",
        action="store_true",
        help=(
            "Print 'targets=<comma-separated cross triples>' to stdout "
            "(GITHUB_OUTPUT format) and exit; used by the workflow step "
            "that resolves the Setup-soldr `dylint-targets` input."
        ),
    )
    args = parser.parse_args(argv)
    repo = Path(args.repo).resolve()

    platforms = parse_platforms(repo)
    host = next(t for t in platforms if t.is_host)
    cross = [t for t in platforms if not t.is_host]

    if args.print_cross_targets:
        print(f"targets={','.join(t.triple for t in cross)}")
        return 0

    print(f"dylint lane: host={host.triple} cross={[t.triple for t in cross]}")
    cmd = list(SOLDR_LINT_CMD)
    rc, seconds = _run(cmd)
    all_targets = (host.triple, *(t.triple for t in cross))
    results = [DylintPassResult(all_targets, SOLDR_LINT_CMD, seconds, rc)]

    print(f"dylint lane: 1 pass, {seconds:.1f}s total")
    summary_path = EnvSnapshot.capture().get_path(EnvKey.GITHUB_STEP_SUMMARY)
    if summary_path is not None:
        with summary_path.open("a", encoding="utf-8") as fh:
            fh.write("\n### Dylint lane (soldr lint)\n\n")
            fh.write("| targets | seconds | rc |\n|---|---|---|\n")
            for r in results:
                fh.write(
                    f"| {', '.join(r.targets)} | {r.seconds:.1f} | {r.returncode} |\n"
                )
            fh.write(f"\n**total**: {seconds:.1f}s\n")

    if args.results_out:
        Path(args.results_out).write_text(_encode_results(results), encoding="utf-8")

    return rc


if __name__ == "__main__":
    raise SystemExit(main())
