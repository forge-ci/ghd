"""Platform-run lane orchestration: execute one platform's pre-built test
binaries and smoke the wheel, with NO Rust toolchain on this runner
(zackees/ci.yml#6 round 3, deliverable 4). Everything Rust-shaped was
already built on Linux by the matching `platform-build` leg
(`ci/platform_build.py`) and downloaded here as a plain artifact.
"""

from __future__ import annotations

import argparse
import json
import shlex
import stat
import subprocess
import sys
import time
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))
sys.path.insert(0, str(ROOT / "src"))

from ci._env import ChildEnv, EnvKey, EnvSnapshot  # noqa: E402
from ghd.platforms import is_windows  # noqa: E402


class SpecialTarget(Enum):
    WINDOWS_ARM64 = "aarch64-pc-windows-msvc"


def _venv_python(venv_dir: Path) -> Path:
    if is_windows():
        return venv_dir / "Scripts" / "python.exe"
    return venv_dir / "bin" / "python3"


def _uv_python_spec(python_version: str, target: str) -> str:
    if target == SpecialTarget.WINDOWS_ARM64.value:
        return f"cpython-{python_version}-windows-aarch64-none"
    return python_version


def _make_executable(path: Path) -> None:
    mode = path.stat().st_mode
    path.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


@dataclass(frozen=True)
class StagedBinaryEntry:
    name: str
    file: str


@dataclass(frozen=True)
class StageManifest:
    lane_id: str
    target: str
    binaries: tuple[StagedBinaryEntry, ...]
    cli_binary: str | None
    wheel: str | None


def _parse_manifest_binaries(raw: object) -> tuple[StagedBinaryEntry, ...]:
    if not isinstance(raw, list):
        return ()
    entries: list[StagedBinaryEntry] = []
    for item in raw:
        if not isinstance(item, dict):
            continue
        name = item.get("name")
        rel = item.get("file")
        if isinstance(name, str) and isinstance(rel, str):
            entries.append(StagedBinaryEntry(name=name, file=rel))
    return tuple(entries)


def _load_manifest(artifact_dir: Path) -> StageManifest:
    manifest_path = artifact_dir / "manifest.json"
    if not manifest_path.is_file():
        raise SystemExit(
            f"ci/platform_run.py: no manifest.json in {artifact_dir} (platform-build didn't stage it)"
        )
    raw = json.loads(manifest_path.read_text(encoding="utf-8"))
    if not isinstance(raw, dict):
        raise SystemExit(
            f"ci/platform_run.py: manifest.json in {artifact_dir} must be a JSON object"
        )
    lane_id = raw.get("lane_id")
    target = raw.get("target")
    cli_binary = raw.get("cli_binary")
    wheel = raw.get("wheel")
    return StageManifest(
        lane_id=lane_id if isinstance(lane_id, str) else "unknown",
        target=target if isinstance(target, str) else "",
        binaries=_parse_manifest_binaries(raw.get("binaries")),
        cli_binary=cli_binary if isinstance(cli_binary, str) and cli_binary else None,
        wheel=wheel if isinstance(wheel, str) and wheel else None,
    )


@dataclass(frozen=True)
class BinaryRunResult:
    name: str
    seconds: float
    returncode: int


def _encode_results(results: list[BinaryRunResult]) -> str:
    return json.dumps(
        [
            {
                "name": r.name,
                "seconds": round(r.seconds, 3),
                "returncode": r.returncode,
            }
            for r in results
        ],
        indent=2,
    )


@dataclass(frozen=True)
class SmokeResult:
    platform: str
    wheel: str
    passed: bool
    detail: str


def _write_smoke_result(out_path: Path, result: SmokeResult) -> None:
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(
        json.dumps(
            {
                "platform": result.platform,
                "wheel": result.wheel,
                "passed": result.passed,
                "detail": result.detail,
            },
            indent=2,
        ),
        encoding="utf-8",
    )


def _write_run_summary(lane_id: str, results: list[BinaryRunResult]) -> None:
    total_seconds = sum(r.seconds for r in results)
    print(
        f"platform-run ({lane_id}): {len(results)} binary(s), {total_seconds:.1f}s total"
    )
    summary_path = EnvSnapshot.capture().get_path(EnvKey.GITHUB_STEP_SUMMARY)
    if summary_path is not None:
        with summary_path.open("a", encoding="utf-8") as fh:
            fh.write(f"\n### platform-run ({lane_id}) test binaries\n\n")
            fh.write("| binary | seconds | rc |\n|---|---|---|\n")
            for r in results:
                fh.write(f"| {r.name} | {r.seconds:.2f} | {r.returncode} |\n")
            fh.write(f"\n**total**: {total_seconds:.1f}s\n")


def cmd_run_tests(args: argparse.Namespace) -> int:
    artifact_dir = Path(args.artifact_dir)
    manifest = _load_manifest(artifact_dir)
    if not manifest.binaries:
        print(
            f"ci/platform_run.py: manifest.json has no 'binaries' entries in {artifact_dir}",
            file=sys.stderr,
        )
        return 1

    cli_path: Path | None = None
    if manifest.cli_binary is not None:
        cli_path = (artifact_dir / manifest.cli_binary).resolve()
        if not cli_path.is_file():
            print(
                f"ci/platform_run.py: manifest cli_binary missing on disk: {cli_path}",
                file=sys.stderr,
            )
            return 1
        _make_executable(cli_path)
        print(f"{EnvKey.CARGO_BIN_EXE_GHD.value}={cli_path}")

    env = (
        ChildEnv.inherit().set(EnvKey.CARGO_BIN_EXE_GHD, str(cli_path)).build()
        if cli_path is not None
        else ChildEnv.inherit().build()
    )
    results: list[BinaryRunResult] = []
    failed = False
    for entry in manifest.binaries:
        exe = (artifact_dir / entry.file).resolve()
        _make_executable(exe)
        print(f"+ {exe}  # {entry.name}", flush=True)
        start = time.monotonic()
        proc = subprocess.run([str(exe)], cwd=ROOT, env=env, check=False)
        seconds = time.monotonic() - start
        results.append(
            BinaryRunResult(
                name=entry.name, seconds=seconds, returncode=proc.returncode
            )
        )
        print(f"  -> rc={proc.returncode} in {seconds:.2f}s")
        if proc.returncode != 0:
            failed = True

    _write_run_summary(manifest.lane_id, results)
    if args.results_out:
        Path(args.results_out).write_text(_encode_results(results), encoding="utf-8")

    return 1 if failed else 0


def cmd_wheel_install(args: argparse.Namespace) -> int:
    artifact_dir = Path(args.artifact_dir)
    manifest = _load_manifest(artifact_dir)
    if manifest.wheel is None:
        print(
            f"ci/platform_run.py: manifest.json has no 'wheel' entry in {artifact_dir}",
            file=sys.stderr,
        )
        return 1
    wheel_path = (artifact_dir / manifest.wheel).resolve()
    if not wheel_path.is_file():
        print(
            f"ci/platform_run.py: manifest wheel missing on disk: {wheel_path}",
            file=sys.stderr,
        )
        return 1

    venv_dir = Path(args.venv)
    python_spec = _uv_python_spec(args.python, manifest.target)
    rc = subprocess.run(
        ["uv", "venv", str(venv_dir), "--python", python_spec], cwd=ROOT, check=False
    ).returncode
    if rc != 0:
        return rc
    venv_python = _venv_python(venv_dir)
    rc = subprocess.run(
        ["uv", "pip", "install", "--python", str(venv_python), str(wheel_path)],
        cwd=ROOT,
        check=False,
    ).returncode
    if rc != 0:
        return rc

    print(f"wheel: {wheel_path}")
    gh_out = EnvSnapshot.capture().get_path(EnvKey.GITHUB_OUTPUT)
    if gh_out is not None:
        with gh_out.open("a", encoding="utf-8") as fh:
            fh.write(f"wheel-path={wheel_path}\n")

    if args.smoke_out:
        cli_name = args.cli_name + (".exe" if is_windows() else "")
        cli_dir = venv_dir / "Scripts" if is_windows() else venv_dir / "bin"
        cli_path = cli_dir / cli_name
        passed = False
        detail = f"installed wheel has no {cli_path}"
        if cli_path.is_file():
            if not is_windows():
                _make_executable(cli_path)
            proc = subprocess.run([str(cli_path), "--version"], cwd=ROOT, check=False)
            passed = proc.returncode == 0
            detail = f"{args.cli_name} --version exit {proc.returncode}"
        _write_smoke_result(
            Path(args.smoke_out),
            SmokeResult(
                platform=manifest.lane_id,
                wheel=wheel_path.name,
                passed=passed,
                detail=detail,
            ),
        )
        print(
            f"smoke ({manifest.lane_id}): passed={passed} ({detail}) -> {args.smoke_out}"
        )

    return 0


def cmd_integration_test(args: argparse.Namespace) -> int:
    venv_dir = Path(args.venv)
    venv_python = _venv_python(venv_dir)
    rc = subprocess.run(
        ["uv", "pip", "install", "--python", str(venv_python), "pytest"],
        cwd=ROOT,
        check=False,
    ).returncode
    if rc != 0:
        return rc
    env = ChildEnv.inherit().prepend_path(venv_python.parent).build()
    cmd = [
        str(venv_python),
        "-m",
        "pytest",
        "-o",
        "pythonpath=",
        "-o",
        "faulthandler_timeout=60",
        "tests/integration",
    ]
    print(f"+ {shlex.join(cmd)}", flush=True)
    return subprocess.run(cmd, cwd=ROOT, env=env, check=False).returncode


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("run-tests")
    p.add_argument("--artifact-dir", required=True)
    p.add_argument("--results-out", default=None)
    p.set_defaults(func=cmd_run_tests)

    p = sub.add_parser("wheel-install")
    p.add_argument("--artifact-dir", required=True)
    p.add_argument("--venv", required=True)
    p.add_argument("--python", default="3.11")
    p.add_argument("--cli-name", default="ghd")
    p.add_argument("--smoke-out", default=None)
    p.set_defaults(func=cmd_wheel_install)

    p = sub.add_parser("integration-test")
    p.add_argument("--venv", required=True)
    p.set_defaults(func=cmd_integration_test)

    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
