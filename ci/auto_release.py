#!/usr/bin/env python3
"""Automatic release: a version bump on main ships itself.

    python3 ci/auto_release.py detect             # auto-release.yml `prepare`
    python3 ci/auto_release.py dispatch-candidate # prepare: start the release flow
    python3 ci/auto_release.py handoff            # ci.yml `release-handoff`
    python3 ci/auto_release.py github-release     # auto-release.yml `github-release`
    python3 ci/auto_release.py prune-dist         # auto-release.yml `publish`

The chain (no `workflow_run`, SEC-003; every hop is an explicit dispatch):

1. A **push** to main that changes `[workspace.package].version` runs
   `auto-release.yml`. `detect` says ``candidate``; `dispatch-candidate`
   dispatches `ci.yml` with ``sha=<bump commit>``: the full release flow
   (every platform wheel, smokes, ``ci-lint release verify``), which
   uploads ``release-dist-verified``.
2. That run's last job, `release-handoff`, runs only once release-verify
   and the OIDC proof succeeded, and dispatches `auto-release.yml` with
   ``candidate_sha`` and ``full_ci_run_id`` (its own run id).
3. `detect` checks that run through the API (ci.yml, workflow_dispatch,
   titled ``release <sha>``, release-verify green) and says ``publish``:
   `github-release` tags and attaches the dist, then `publish` uploads the
   same bytes to PyPI over OIDC. The dist is downloaded by run id and
   never rebuilt (REL-005).

A maintainer can run step 3 by hand: dispatch `auto-release.yml` with a
candidate sha and the id of a green release-flow run for it.

Fails closed: any git/API error raises rather than guessing. Stdlib only.
"""

from __future__ import annotations

import json
import re
import subprocess
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

import tomllib

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci._env import EnvKey, EnvSnapshot  # noqa: E402

SEMVER = re.compile(r"[0-9]+\.[0-9]+\.[0-9]+(?:-[0-9A-Za-z.-]+)?")
SHA = re.compile(r"[0-9a-f]{40}")
RESERVATION = "0.0.0"
CI_WORKFLOW = ".github/workflows/ci.yml"
VERIFY_JOB = "release-verify"
MAIN_REF = "refs/heads/main"


class ReleaseAction(Enum):
    NONE = "none"
    CANDIDATE = "candidate"
    PUBLISH = "publish"


class TriggerEvent(Enum):
    PUSH = "push"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"

    @classmethod
    def parse(cls, value: str) -> TriggerEvent:
        if value == cls.PUSH.value:
            return cls.PUSH
        if value == cls.WORKFLOW_DISPATCH.value:
            return cls.WORKFLOW_DISPATCH
        return cls.OTHER


class JobConclusion(Enum):
    SUCCESS = "success"
    OTHER = "other"

    @classmethod
    def parse(cls, value: object) -> JobConclusion:
        return cls.SUCCESS if value == cls.SUCCESS.value else cls.OTHER


class AutoReleaseCommand(Enum):
    DETECT = "detect"
    DISPATCH_CANDIDATE = "dispatch-candidate"
    HANDOFF = "handoff"
    GITHUB_RELEASE = "github-release"
    PRUNE_DIST = "prune-dist"

    @classmethod
    def parse(cls, value: str) -> AutoReleaseCommand | None:
        for member in cls:
            if member.value == value:
                return member
        return None


@dataclass(frozen=True)
class WorkflowRunSummary:
    path: str
    event: str
    display_title: str

    @classmethod
    def from_mapping(cls, raw: Mapping[str, object]) -> WorkflowRunSummary:
        path = raw.get("path")
        event = raw.get("event")
        title = raw.get("display_title")
        return cls(
            path=path if isinstance(path, str) else "",
            event=event if isinstance(event, str) else "",
            display_title=title if isinstance(title, str) else "",
        )


@dataclass(frozen=True)
class WorkflowJobSummary:
    name: str
    conclusion: JobConclusion

    @classmethod
    def from_mapping(cls, raw: Mapping[str, object]) -> WorkflowJobSummary:
        name = raw.get("name")
        return cls(
            name=name if isinstance(name, str) else "",
            conclusion=JobConclusion.parse(raw.get("conclusion")),
        )


@dataclass(frozen=True)
class Decision:
    action: ReleaseAction
    sha: str = ""
    version: str = ""
    tag: str = ""
    run_id: str = ""
    reason: str = ""


def workspace_version(cargo_toml: str) -> str:
    doc = tomllib.loads(cargo_toml)
    version = doc["workspace"]["package"]["version"]
    if not isinstance(version, str) or not SEMVER.fullmatch(version):
        raise ValueError(f"Cargo.toml version {version!r} is not semantic")
    return version


def project_version(pyproject_toml: str) -> str:
    doc = tomllib.loads(pyproject_toml)
    return str(doc["project"]["version"])


def run_problem(
    run: WorkflowRunSummary, jobs: Sequence[WorkflowJobSummary], sha: str
) -> str | None:
    """Why `run` is not a green release-flow run for `sha`, or None."""
    if run.path != CI_WORKFLOW:
        return f"run is {run.path!r}, not {CI_WORKFLOW}"
    if TriggerEvent.parse(run.event) is not TriggerEvent.WORKFLOW_DISPATCH:
        return f"run event is {run.event!r}, not workflow_dispatch"
    if run.display_title != f"release {sha}":
        return f"run is titled {run.display_title!r}, not 'release {sha}'"
    verify = [j for j in jobs if j.name == VERIFY_JOB]
    if not verify or verify[0].conclusion is not JobConclusion.SUCCESS:
        return f"{VERIFY_JOB} did not succeed in that run"
    return None


def _candidate(
    event: TriggerEvent,
    raw_event: str,
    head_sha: str,
    candidate_sha: str,
    run_id: str,
    show: Callable[[str, str], str | None],
) -> tuple[str, str] | Decision:
    """`(sha, version)` this event proposes to release, or a `none` Decision."""
    if event is TriggerEvent.PUSH:
        if not SHA.fullmatch(head_sha):
            raise ValueError(f"bad head sha {head_sha!r}")
        head_toml = show(head_sha, "Cargo.toml")
        if head_toml is None:
            raise ValueError(f"{head_sha[:12]} has no Cargo.toml")
        version = workspace_version(head_toml)
        parent = show(f"{head_sha}^", "Cargo.toml")
        if parent is None:
            return Decision(
                ReleaseAction.NONE,
                reason=f"{head_sha[:12]} has no parent Cargo.toml (initial commit)",
            )
        if workspace_version(parent) == version:
            return Decision(
                ReleaseAction.NONE,
                reason=f"version {version} unchanged by {head_sha[:12]}",
            )
        return head_sha, version
    if event is TriggerEvent.WORKFLOW_DISPATCH:
        if not SHA.fullmatch(candidate_sha):
            raise ValueError(f"candidate_sha {candidate_sha!r} is not a 40-hex commit")
        if not run_id.isdigit():
            raise ValueError(f"full_ci_run_id {run_id!r} is not a run id")
        candidate_toml = show(candidate_sha, "Cargo.toml")
        if candidate_toml is None:
            raise ValueError(f"{candidate_sha[:12]} has no Cargo.toml")
        return candidate_sha, workspace_version(candidate_toml)
    return Decision(ReleaseAction.NONE, reason=f"event {raw_event!r} never releases")


def decide(  # pylint: disable=too-many-arguments
    *,
    event: str,
    ref: str,
    head_sha: str,
    candidate_sha: str,
    run_id: str,
    show: Callable[[str, str], str | None],
    tag_exists: Callable[[str], bool],
    fetch_run: Callable[[str], tuple[WorkflowRunSummary, list[WorkflowJobSummary]]],
) -> Decision:
    """Pure decision logic. I/O is injected."""
    if ref != MAIN_REF:
        return Decision(ReleaseAction.NONE, reason=f"ref {ref!r} is not main")
    trigger = TriggerEvent.parse(event)
    candidate = _candidate(trigger, event, head_sha, candidate_sha, run_id, show)
    if isinstance(candidate, Decision):
        return candidate
    sha, version = candidate
    if version == RESERVATION:
        return Decision(
            ReleaseAction.NONE,
            reason="0.0.0 is the name reservation and is never released",
        )
    pyproject = show(sha, "pyproject.toml")
    if pyproject is not None and project_version(pyproject) != version:
        raise ValueError(
            f"pyproject.toml version {project_version(pyproject)!r} != Cargo.toml {version!r}"
        )
    tag = f"v{version}"
    if tag_exists(tag):
        return Decision(
            ReleaseAction.NONE,
            sha=sha,
            version=version,
            tag=tag,
            reason=f"{tag} is already released",
        )
    if trigger is TriggerEvent.PUSH:
        return Decision(
            ReleaseAction.CANDIDATE,
            sha=sha,
            version=version,
            tag=tag,
            reason=f"bump to {version} at {sha[:12]}",
        )
    run_data, jobs = fetch_run(run_id)
    problem = run_problem(run_data, jobs, sha)
    if problem:
        raise ValueError(f"refusing to publish {tag} from run {run_id}: {problem}")
    return Decision(
        ReleaseAction.PUBLISH,
        sha=sha,
        version=version,
        tag=tag,
        run_id=run_id,
        reason=f"publish {tag} from run {run_id}",
    )


# --- I/O -------------------------------------------------------------------


def _git_show(sha: str, path: str) -> str | None:
    proc = subprocess.run(
        ["git", "show", f"{sha}:{path}"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode == 0:
        return proc.stdout
    if re.search(
        r"does not exist|unknown revision|bad revision|invalid object name", proc.stderr
    ):
        return None
    raise RuntimeError(f"git show {sha}:{path} failed: {proc.stderr.strip()}")


def _gh(*args: str) -> str:
    return subprocess.run(
        ["gh", *args],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=True,
    ).stdout


def _tag_exists(tag: str) -> bool:
    repo = EnvSnapshot.capture().require(EnvKey.GITHUB_REPOSITORY)
    proc = subprocess.run(
        ["gh", "api", f"repos/{repo}/git/ref/tags/{tag}"],
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
        check=False,
    )
    if proc.returncode == 0:
        return True
    if "HTTP 404" in proc.stderr or "Not Found" in proc.stderr:
        return False
    raise RuntimeError(f"tag lookup for {tag} failed: {proc.stderr.strip()}")


def _fetch_run(run_id: str) -> tuple[WorkflowRunSummary, list[WorkflowJobSummary]]:
    repo = EnvSnapshot.capture().require(EnvKey.GITHUB_REPOSITORY)
    raw_run = json.loads(_gh("api", f"repos/{repo}/actions/runs/{run_id}"))
    if not isinstance(raw_run, dict):
        raise RuntimeError(f"unexpected run payload for run {run_id}")
    run_summary = WorkflowRunSummary.from_mapping(raw_run)
    # gh rejects `--slurp` together with `--jq`: slurp the pages, flatten here.
    pages = json.loads(
        _gh(
            "api",
            "--paginate",
            f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100",
            "--slurp",
        )
    )
    jobs: list[WorkflowJobSummary] = []
    if isinstance(pages, list):
        for page in pages:
            if not isinstance(page, dict):
                continue
            raw_jobs = page.get("jobs")
            if isinstance(raw_jobs, list):
                for raw_job in raw_jobs:
                    if isinstance(raw_job, dict):
                        jobs.append(WorkflowJobSummary.from_mapping(raw_job))
    return run_summary, jobs


def _output(**values: str) -> None:
    lines = "".join(f"{k}={v}\n" for k, v in values.items())
    out = EnvSnapshot.capture().get_path(EnvKey.GITHUB_OUTPUT)
    if out is not None:
        with out.open("a", encoding="utf-8") as fh:
            fh.write(lines)
    else:
        print(lines, end="")


def cmd_detect() -> None:
    snap = EnvSnapshot.capture()
    d = decide(
        event=snap.require(EnvKey.GITHUB_EVENT_NAME),
        ref=snap.require(EnvKey.GITHUB_REF),
        head_sha=snap.require(EnvKey.GITHUB_SHA),
        candidate_sha=snap.get_str(EnvKey.CANDIDATE_SHA),
        run_id=snap.get_str(EnvKey.FULL_CI_RUN_ID),
        show=_git_show,
        tag_exists=_tag_exists,
        fetch_run=_fetch_run,
    )
    print(f"auto_release: {d.action.value}: {d.reason}")
    _output(
        action=d.action.value,
        sha=d.sha,
        version=d.version,
        tag=d.tag,
        run_id=d.run_id,
    )


def cmd_dispatch_candidate() -> None:
    sha = EnvSnapshot.capture().require(EnvKey.CANDIDATE_SHA)
    _gh("workflow", "run", "ci.yml", "--ref", "main", "-f", f"sha={sha}")
    print(f"auto_release: dispatched the release flow (ci.yml) for {sha}")


def cmd_handoff() -> None:
    snap = EnvSnapshot.capture()
    sha = snap.require(EnvKey.CANDIDATE_SHA)
    run_id = snap.require(EnvKey.GITHUB_RUN_ID)
    _gh(
        "workflow",
        "run",
        "auto-release.yml",
        "--ref",
        "main",
        "-f",
        f"candidate_sha={sha}",
        "-f",
        f"full_ci_run_id={run_id}",
    )
    print(f"auto_release: handed {sha} (run {run_id}) to auto-release.yml")


def _dists(dist: Path) -> list[Path]:
    return sorted(
        p for p in dist.iterdir() if p.suffix == ".whl" or p.name.endswith(".tar.gz")
    )


def cmd_github_release() -> None:
    snap = EnvSnapshot.capture()
    tag = snap.require(EnvKey.TAG)
    sha = snap.require(EnvKey.CANDIDATE_SHA)
    full_run_id = snap.require(EnvKey.FULL_CI_RUN_ID)
    files = _dists(Path("dist"))
    if not files:
        raise RuntimeError("dist/ holds no wheel or sdist")
    notes = f"Verified by run {full_run_id}. Install: `pip install ghd=={tag.removeprefix('v')}`."
    _gh(
        "release",
        "create",
        tag,
        *map(str, files),
        "--target",
        sha,
        "--title",
        f"ghd {tag}",
        "--generate-notes",
        "--notes",
        notes,
    )
    print(f"auto_release: released {tag} at {sha} with {len(files)} file(s)")


def cmd_prune_dist() -> None:
    dist = Path("dist")
    keep = set(_dists(dist))
    for path in dist.iterdir():
        if path not in keep:
            path.unlink()
    print("auto_release: uploading " + ", ".join(p.name for p in sorted(keep)))


COMMANDS: dict[AutoReleaseCommand, Callable[[], None]] = {
    AutoReleaseCommand.DETECT: cmd_detect,
    AutoReleaseCommand.DISPATCH_CANDIDATE: cmd_dispatch_candidate,
    AutoReleaseCommand.HANDOFF: cmd_handoff,
    AutoReleaseCommand.GITHUB_RELEASE: cmd_github_release,
    AutoReleaseCommand.PRUNE_DIST: cmd_prune_dist,
}


def main(argv: list[str]) -> int:
    if len(argv) != 1:
        print(__doc__, file=sys.stderr)
        return 2
    command = AutoReleaseCommand.parse(argv[0])
    if command is None:
        print(__doc__, file=sys.stderr)
        return 2
    COMMANDS[command]()
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
