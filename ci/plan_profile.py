"""Derive release-profile and flat single-flag job gates from `ci_lint plan`.

`ci.toml`'s `[flow.release]` and `[flow.nightly]` are the only two flows that
build the full wheel matrix for every platform ("full sweep" / "release
rehearsal"); `pr` and `main` stay dev profile.

This script runs once inside `ci-pre.yml`'s `precheck` job, reading `ci_lint
plan`'s outputs and emitting flat boolean flags (`is-release`, `profile`,
`run_fast`, `run_dylint`, `run_platform_build`, `run_release_verify`,
`run_publish`, `run_perf`, `run_init`) so `.github/workflows/ci.yml` keeps
single-flag job `if:` gates (DCT-05 / GEN-043).
"""

from __future__ import annotations

import json
import sys
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci._env import EnvKey, EnvSnapshot  # noqa: E402


class PlanFlow(Enum):
    RELEASE = "release"
    NIGHTLY = "nightly"
    OTHER = "other"

    @classmethod
    def parse(cls, value: object) -> PlanFlow:
        if value == cls.RELEASE.value:
            return cls.RELEASE
        if value == cls.NIGHTLY.value:
            return cls.NIGHTLY
        return cls.OTHER


class PublishMode(Enum):
    NONE = "none"
    MOCK = "mock"
    REHEARSAL = "rehearsal"
    OTHER = "other"

    @classmethod
    def parse(cls, value: object) -> PublishMode:
        for member in cls:
            if member is not cls.OTHER and value == member.value:
                return member
        return cls.OTHER


class BuildProfile(Enum):
    DEV = "dev"
    RELEASE = "release"


class SuiteName(Enum):
    PERF = "perf"
    INIT = "init"


@dataclass(frozen=True)
class DerivedPlanFlags:
    is_release: bool
    profile: BuildProfile
    run_fast: bool
    run_dylint: bool
    run_platform_build: bool
    run_release_verify: bool
    run_publish: bool
    run_perf: bool
    run_init: bool


def _parse_json_list(raw: str) -> list[object]:
    if not raw:
        return []
    parsed = json.loads(raw)
    return parsed if isinstance(parsed, list) else []


def derive_flags(snap: EnvSnapshot) -> DerivedPlanFlags:
    raw = snap.get_str(EnvKey.PLAN_JSON)
    if not raw:
        raise ValueError("PLAN_JSON is empty")
    try:
        plan = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValueError(f"PLAN_JSON is not valid JSON: {exc}") from exc
    if not isinstance(plan, dict):
        raise ValueError("PLAN_JSON must be a JSON object")

    flow = PlanFlow.parse(plan.get("flow"))
    publish = PublishMode.parse(plan.get("publish"))
    is_release = flow in (PlanFlow.RELEASE, PlanFlow.NIGHTLY)
    profile = BuildProfile.RELEASE if is_release else BuildProfile.DEV

    fast_reused = snap.flag_or(EnvKey.FAST_REUSED, default=False)
    dylint_reused = snap.flag_or(EnvKey.DYLINT_REUSED, default=False)
    skip_dylint = snap.flag_or(EnvKey.SKIP_DYLINT, default=False)
    platform_lanes = _parse_json_list(snap.get_str(EnvKey.PLATFORM_LANES_TODO_JSON))
    suites = {str(s) for s in _parse_json_list(snap.get_str(EnvKey.SUITES_JSON))}
    fast_suites = {
        str(s) for s in _parse_json_list(snap.get_str(EnvKey.FAST_SUITES_JSON))
    }

    return DerivedPlanFlags(
        is_release=is_release,
        profile=profile,
        run_fast=not fast_reused,
        run_dylint=(not dylint_reused) and (not skip_dylint),
        run_platform_build=bool(platform_lanes),
        run_release_verify=publish is not PublishMode.NONE,
        run_publish=publish is PublishMode.MOCK,
        run_perf=SuiteName.PERF.value in suites,
        run_init=SuiteName.INIT.value in fast_suites,
    )


def _bool_str(value: bool) -> str:
    return "true" if value else "false"


def main() -> int:
    snap = EnvSnapshot.capture()
    try:
        flags = derive_flags(snap)
    except (ValueError, json.JSONDecodeError) as exc:
        print(f"ci/plan_profile.py: {exc}", file=sys.stderr)
        return 1

    print(
        f"ci/plan_profile.py: is-release={flags.is_release}, "
        f"profile={flags.profile.value!r}, run_fast={flags.run_fast}, "
        f"run_dylint={flags.run_dylint}, run_platform_build={flags.run_platform_build}"
    )

    gh_out = snap.get_path(EnvKey.GITHUB_OUTPUT)
    if gh_out is not None:
        with gh_out.open("a", encoding="utf-8") as fh:
            fh.write(f"is-release={_bool_str(flags.is_release)}\n")
            fh.write(f"profile={flags.profile.value}\n")
            fh.write(f"run_fast={_bool_str(flags.run_fast)}\n")
            fh.write(f"run_dylint={_bool_str(flags.run_dylint)}\n")
            fh.write(f"run_platform_build={_bool_str(flags.run_platform_build)}\n")
            fh.write(f"run_release_verify={_bool_str(flags.run_release_verify)}\n")
            fh.write(f"run_publish={_bool_str(flags.run_publish)}\n")
            fh.write(f"run_perf={_bool_str(flags.run_perf)}\n")
            fh.write(f"run_init={_bool_str(flags.run_init)}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
