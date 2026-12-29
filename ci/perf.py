"""Perf-lane orchestration (zackees/ci.yml#6 round 5, deliverable 4):
`ci.toml [suites].perf = { run = "ci/perf.py", kind = "bench", gating =
false }`. Each `.github/workflows/ci.yml` `perf` job step is one line
calling `python3 ci/perf.py <subcommand>` (CLAUDE.md rule 6 / `GEN-005`).

Benchmark samples, reports, and GitHub API responses are frozen dataclasses
and plain enums; JSON serialization lives strictly at the wire boundary.
"""

from __future__ import annotations

import argparse
import io
import json
import shlex
import statistics
import subprocess
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci._env import EnvKey, EnvSnapshot, isolated_soldr_env  # noqa: E402

BENCHMARK_SCHEMA_VERSION = 1
API_TIMEOUT_SECONDS = 15


class BenchUnit(Enum):
    SECONDS = "s"


class RunConclusion(Enum):
    SUCCESS = "success"
    OTHER = "other"

    @classmethod
    def parse(cls, value: object) -> RunConclusion:
        return cls.SUCCESS if value == cls.SUCCESS.value else cls.OTHER


def _run_isolated_soldr(cmd: list[str]) -> int:
    """See `ci/fast.py::_run_isolated_soldr` -- identical reasoning."""
    env = isolated_soldr_env()
    print(
        f"+ {shlex.join(cmd)}  (SOLDR_*/ZCCACHE_* stripped -- see docstring)",
        flush=True,
    )
    return subprocess.run(cmd, cwd=ROOT, env=env, check=False).returncode


@dataclass(frozen=True)
class BenchmarkRecord:
    name: str
    unit: BenchUnit
    samples: tuple[float, ...]
    median: float


@dataclass(frozen=True)
class BenchmarkFile:
    schema_version: int
    benchmarks: tuple[BenchmarkRecord, ...]


def _record(name: str, unit: BenchUnit, samples: list[float]) -> BenchmarkRecord:
    if not samples:
        raise ValueError(f"benchmark {name!r} produced zero samples")
    return BenchmarkRecord(
        name=name, unit=unit, samples=tuple(samples), median=statistics.median(samples)
    )


def _encode_benchmark_file(bench_file: BenchmarkFile) -> str:
    payload = {
        "schema_version": bench_file.schema_version,
        "benchmarks": [
            {
                "name": b.name,
                "unit": b.unit.value,
                "samples": list(b.samples),
                "median": b.median,
            }
            for b in bench_file.benchmarks
        ],
    }
    return json.dumps(payload, indent=2)


def _write_benchmark_file(path: Path, records: list[BenchmarkRecord]) -> None:
    bench_file = BenchmarkFile(
        schema_version=BENCHMARK_SCHEMA_VERSION, benchmarks=tuple(records)
    )
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(_encode_benchmark_file(bench_file), encoding="utf-8")


# ---------------------------------------------------------------------------
# bench
# ---------------------------------------------------------------------------


def _time_cli_startup(cli_path: Path, iterations: int) -> list[float]:
    samples: list[float] = []
    for _ in range(iterations):
        start = time.perf_counter()
        proc = subprocess.run(
            [str(cli_path), "--version"], cwd=ROOT, check=False, capture_output=True
        )
        elapsed = time.perf_counter() - start
        if proc.returncode != 0:
            raise RuntimeError(f"{cli_path} --version exited {proc.returncode}")
        samples.append(elapsed)
    return samples


def _time_pyo3_calls(venv_python: Path, iterations: int) -> list[float]:
    proc = subprocess.run(
        [
            str(venv_python),
            str(ROOT / "ci" / "perf_pyo3_bench.py"),
            "--iterations",
            str(iterations),
        ],
        cwd=ROOT,
        check=False,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    )
    if proc.returncode != 0:
        raise RuntimeError(
            f"perf_pyo3_bench.py exited {proc.returncode}: {proc.stderr.strip()}"
        )
    samples = json.loads(proc.stdout.strip().splitlines()[-1])
    if not isinstance(samples, list) or not samples:
        raise RuntimeError(f"perf_pyo3_bench.py produced no samples: {proc.stdout!r}")
    return [float(s) for s in samples]


def cmd_bench(args: argparse.Namespace) -> int:
    wheel_dir = Path(args.wheel_dir)
    wheel_dir.mkdir(parents=True, exist_ok=True)
    rc = _run_isolated_soldr(
        [
            "uv",
            "build",
            "--wheel",
            "--config-setting",
            "profile=release",
            "--out-dir",
            str(wheel_dir),
        ]
    )
    if rc != 0:
        return rc
    wheels = sorted(wheel_dir.glob("*.whl"))
    if not wheels:
        print(f"ci/perf.py: uv build produced no .whl in {wheel_dir}", file=sys.stderr)
        return 1
    wheel_path = wheels[-1]

    venv_dir = Path(args.venv)
    rc = subprocess.run(
        ["uv", "venv", str(venv_dir), "--python", args.python], cwd=ROOT, check=False
    ).returncode
    if rc != 0:
        return rc
    venv_python = venv_dir / "bin" / "python3"
    rc = subprocess.run(
        ["uv", "pip", "install", "--python", str(venv_python), str(wheel_path)],
        cwd=ROOT,
        check=False,
    ).returncode
    if rc != 0:
        return rc

    cli_path = venv_dir / "bin" / args.cli_name
    if not cli_path.is_file():
        print(f"ci/perf.py: installed wheel has no {cli_path}", file=sys.stderr)
        return 1

    try:
        cli_samples = _time_cli_startup(cli_path, args.cli_iterations)
        pyo3_samples = _time_pyo3_calls(venv_python, args.pyo3_iterations)
    except (RuntimeError, json.JSONDecodeError) as exc:
        print(f"ci/perf.py: {exc}", file=sys.stderr)
        return 1

    records = [
        _record(f"{args.cli_name}_startup", BenchUnit.SECONDS, cli_samples),
        _record("pyo3_version_banner_call", BenchUnit.SECONDS, pyo3_samples),
    ]
    out_path = Path(args.out)
    _write_benchmark_file(out_path, records)
    for r in records:
        print(f"{r.name}: median={r.median * 1000:.3f}ms over {len(r.samples)} samples")
    print(f"wrote {out_path}")
    return 0


# ---------------------------------------------------------------------------
# fetch-baseline
# ---------------------------------------------------------------------------


@dataclass(frozen=True)
class _ArtifactRecord:
    """Typed slice of one GitHub Actions artifact list item."""

    artifact_id: int
    name: str
    created_at: str
    expired: bool
    workflow_run_id: int | None
    head_branch: str | None


@dataclass(frozen=True)
class _ArtifactPage:
    records: tuple[_ArtifactRecord, ...]
    raw_count: int


def _api_get_bytes(url: str, token: str) -> bytes:
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    with urllib.request.urlopen(req, timeout=API_TIMEOUT_SECONDS) as resp:  # noqa: S310 (github API only)
        return resp.read()


def _parse_artifact_record(raw: object) -> _ArtifactRecord | None:
    if not isinstance(raw, dict):
        return None
    artifact_id = raw.get("id")
    created_at = raw.get("created_at")
    if not isinstance(artifact_id, int) or not isinstance(created_at, str):
        return None
    workflow_run = raw.get("workflow_run")
    run_id: int | None = None
    head_branch: str | None = None
    if isinstance(workflow_run, dict):
        raw_run_id = workflow_run.get("id")
        run_id = raw_run_id if isinstance(raw_run_id, int) else None
        raw_branch = workflow_run.get("head_branch")
        head_branch = raw_branch if isinstance(raw_branch, str) else None
    return _ArtifactRecord(
        artifact_id=artifact_id,
        name=str(raw.get("name", "")),
        created_at=created_at,
        expired=bool(raw.get("expired")),
        workflow_run_id=run_id,
        head_branch=head_branch,
    )


def _fetch_artifact_page(url: str, token: str) -> _ArtifactPage:
    body = json.loads(_api_get_bytes(url, token).decode("utf-8"))
    if not isinstance(body, dict):
        raise RuntimeError(
            f"GET {url}: expected a JSON object, got {type(body).__name__}"
        )
    raw_artifacts = body.get("artifacts")
    if not isinstance(raw_artifacts, list):
        return _ArtifactPage(records=(), raw_count=0)
    parsed = [
        rec for raw in raw_artifacts if (rec := _parse_artifact_record(raw)) is not None
    ]
    return _ArtifactPage(records=tuple(parsed), raw_count=len(raw_artifacts))


def _list_artifacts(repo: str, token: str, artifact_name: str) -> list[_ArtifactRecord]:
    records: list[_ArtifactRecord] = []
    page = 1
    while page <= 5:
        url = (
            f"https://api.github.com/repos/{repo}/actions/artifacts"
            f"?name={urllib.parse.quote(artifact_name)}&per_page=100&page={page}"
        )
        batch = _fetch_artifact_page(url, token)
        if batch.raw_count == 0:
            break
        records.extend(batch.records)
        if batch.raw_count < 100:
            break
        page += 1
    return records


def _run_succeeded(repo: str, token: str, run_id: int) -> bool:
    url = f"https://api.github.com/repos/{repo}/actions/runs/{run_id}"
    body = json.loads(_api_get_bytes(url, token).decode("utf-8"))
    if not isinstance(body, dict):
        raise RuntimeError(
            f"GET {url}: expected a JSON object, got {type(body).__name__}"
        )
    return RunConclusion.parse(body.get("conclusion")) is RunConclusion.SUCCESS


def _download_artifact_json(
    repo: str, token: str, artifact_id: int, out_path: Path
) -> bool:
    url = f"https://api.github.com/repos/{repo}/actions/artifacts/{artifact_id}/zip"
    req = urllib.request.Request(
        url,
        headers={
            "Authorization": f"Bearer {token}",
            "Accept": "application/vnd.github+json",
        },
    )
    with urllib.request.urlopen(req, timeout=API_TIMEOUT_SECONDS) as resp:  # noqa: S310
        payload = resp.read()
    with zipfile.ZipFile(io.BytesIO(payload)) as zf:
        json_members = [n for n in zf.namelist() if n.endswith(".json")]
        if not json_members:
            return False
        out_path.parent.mkdir(parents=True, exist_ok=True)
        out_path.write_bytes(zf.read(json_members[0]))
    return True


def cmd_fetch_baseline(args: argparse.Namespace) -> int:
    out_path = Path(args.out)
    token = EnvSnapshot.capture().get_str(EnvKey.GITHUB_TOKEN)
    if not token:
        print("ci/perf.py: fetch-baseline: no baseline (GITHUB_TOKEN not set)")
        _write_benchmark_file(out_path, [])
        return 0

    try:
        candidates = _list_artifacts(args.repo, token, args.artifact_name)
    except (urllib.error.URLError, RuntimeError, json.JSONDecodeError) as exc:
        print(
            f"ci/perf.py: fetch-baseline: no baseline (artifact list lookup failed: {exc})"
        )
        _write_benchmark_file(out_path, [])
        return 0

    on_branch = [
        c
        for c in candidates
        if not c.expired
        and c.head_branch == args.branch
        and c.workflow_run_id is not None
    ]
    on_branch.sort(key=lambda c: c.created_at, reverse=True)

    for candidate in on_branch:
        run_id = candidate.workflow_run_id
        if run_id is None:
            continue
        try:
            if not _run_succeeded(args.repo, token, run_id):
                continue
            if _download_artifact_json(
                args.repo, token, candidate.artifact_id, out_path
            ):
                print(
                    f"ci/perf.py: fetch-baseline: using artifact {candidate.artifact_id} "
                    f"from run {run_id} (created {candidate.created_at})"
                )
                return 0
        except (urllib.error.URLError, RuntimeError) as exc:
            print(
                f"ci/perf.py: fetch-baseline: candidate {candidate.artifact_id} failed ({exc}), trying next"
            )
            continue

    print(
        f"ci/perf.py: fetch-baseline: no baseline (no successful '{args.artifact_name}' "
        f"artifact found on branch {args.branch!r} yet)"
    )
    _write_benchmark_file(out_path, [])
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p = sub.add_parser("bench")
    p.add_argument("--wheel-dir", required=True)
    p.add_argument("--venv", required=True)
    p.add_argument("--python", default="3.11")
    p.add_argument("--cli-name", default="ghd")
    p.add_argument("--cli-iterations", type=int, default=30)
    p.add_argument("--pyo3-iterations", type=int, default=2000)
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_bench)

    p = sub.add_parser("fetch-baseline")
    p.add_argument("--repo", required=True, help="owner/repo")
    p.add_argument("--artifact-name", default="perf-results")
    p.add_argument("--branch", default="main")
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_fetch_baseline)

    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
