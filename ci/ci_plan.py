# pyright: strict
"""Typed Stage-1 CI job-decision planner for `.github/workflows/ci.yml`.

Runs once inside `ci-pre.yml`'s `precheck` job (`python3 -m ci.ci_plan`)
after `ci_lint plan`, projecting raw GitHub event/ref/input context and
`ci_lint plan` outputs into a single frozen `CiPlan` JSON object
(`# ci-plan: ci/ci_plan.py::CiPlan`, GEN-043f / GEN-043g).

Downstream jobs in `.github/workflows/ci.yml` read only typed fields from
`fromJSON(needs.precheck.outputs.plan || '{}').<field>` (or guarded by
`needs.precheck.result == 'success' &&`) rather than re-evaluating raw
`github.event.*`, `github.event_name`, `github.ref`, or unguarded
`fromJSON(needs.precheck.outputs.fast_suites_json)` expressions.
"""

from __future__ import annotations

import json
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from typing import TypedDict, cast

from ci._env import EnvKey, EnvSnapshot


class PlanFlow(Enum):
    RELEASE = "release"
    NIGHTLY = "nightly"
    OTHER = "other"


class PublishMode(Enum):
    NONE = "none"
    MOCK = "mock"
    REHEARSAL = "rehearsal"
    OTHER = "other"


class CacheMode(Enum):
    WRITE = "write"
    READ = "read"
    OTHER = "other"


class BuildProfile(Enum):
    DEV = "dev"
    RELEASE = "release"


class SuiteName(Enum):
    UNIT = "unit"
    INTEGRATION = "integration"
    PERF = "perf"
    INIT = "init"


class WorkflowEvent(Enum):
    PULL_REQUEST = "pull_request"
    PUSH = "push"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class EventAction(Enum):
    CLOSED = "closed"
    OTHER = "other"


@dataclass(frozen=True)
class RawCiLintPlan:
    """Subset of `ci_lint plan` JSON decoded eagerly at the boundary."""

    flow: PlanFlow
    publish: PublishMode
    cache_mode: CacheMode


@dataclass(frozen=True)
class LaneDigests:
    """Lane digests decoded eagerly from `LANE_DIGESTS_JSON`."""

    fast: str
    dylint: str


class CiPlanPayload(TypedDict):
    """Concrete wire shape emitted to `GITHUB_OUTPUT` as `plan=<json>`."""

    is_release: bool
    profile: str
    prebuild_deps_flags: str
    cache_save: bool
    save_dev_cache: bool
    run_reuse_decision: bool
    run_fast: bool
    run_fast_unit: bool
    run_fast_integration: bool
    run_pr_compile_delta: bool
    pr_number: str
    pr_title: str
    fast_digest: str
    dylint_digest: str
    run_dylint: bool
    run_platform_build: bool
    run_release_verify: bool
    run_publish: bool
    run_perf: bool
    run_init: bool
    run_cache_janitor: bool
    event_name: str
    checkout_ref: str
    dispatch_sha: str
    has_resume_from_run: bool
    resume_from_run: str
    resume_manifest: str


@dataclass(frozen=True)
class CiPlan:
    """Frozen Stage-1 CI plan consumed by `.github/workflows/ci.yml`."""

    is_release: bool
    profile: BuildProfile
    prebuild_deps_flags: str
    cache_save: bool
    save_dev_cache: bool
    run_reuse_decision: bool
    run_fast: bool
    run_fast_unit: bool
    run_fast_integration: bool
    run_pr_compile_delta: bool
    pr_number: str
    pr_title: str
    fast_digest: str
    dylint_digest: str
    run_dylint: bool
    run_platform_build: bool
    run_release_verify: bool
    run_publish: bool
    run_perf: bool
    run_init: bool
    run_cache_janitor: bool
    event_name: str
    checkout_ref: str
    dispatch_sha: str
    has_resume_from_run: bool
    resume_from_run: str
    resume_manifest: str

    def to_json(self) -> str:
        return serialize_plan(self)


def parse_plan_flow(raw: object) -> PlanFlow:
    if not isinstance(raw, str):
        return PlanFlow.OTHER
    try:
        return PlanFlow(raw)
    except ValueError:
        return PlanFlow.OTHER


def parse_publish_mode(raw: object) -> PublishMode:
    if not isinstance(raw, str):
        return PublishMode.OTHER
    try:
        return PublishMode(raw)
    except ValueError:
        return PublishMode.OTHER


def parse_cache_mode(raw: object) -> CacheMode:
    if not isinstance(raw, str):
        return CacheMode.OTHER
    try:
        return CacheMode(raw)
    except ValueError:
        return CacheMode.OTHER


def parse_workflow_event(raw: str) -> WorkflowEvent:
    try:
        return WorkflowEvent(raw)
    except ValueError:
        return WorkflowEvent.OTHER


def parse_event_action(raw: str) -> EventAction:
    try:
        return EventAction(raw)
    except ValueError:
        return EventAction.OTHER


def parse_ci_lint_plan(raw: str) -> RawCiLintPlan:  # pyrighter: edge
    if not raw:
        raise ValueError("PLAN_JSON is empty")
    try:
        parsed: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValueError(f"PLAN_JSON is not valid JSON: {exc}") from exc
    if not isinstance(parsed, dict):
        raise ValueError("PLAN_JSON must be a JSON object")
    obj = cast(Mapping[object, object], parsed)
    return RawCiLintPlan(
        flow=parse_plan_flow(obj.get("flow")),
        publish=parse_publish_mode(obj.get("publish")),
        cache_mode=parse_cache_mode(obj.get("cache_mode")),
    )


def parse_lane_digests(raw: str) -> LaneDigests:  # pyrighter: edge
    if not raw:
        return LaneDigests(fast="", dylint="")
    try:
        parsed: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise ValueError(f"LANE_DIGESTS_JSON is not valid JSON: {exc}") from exc
    if not isinstance(parsed, dict):
        raise ValueError("LANE_DIGESTS_JSON must be a JSON object")
    obj = cast(Mapping[object, object], parsed)
    fast_raw = obj.get("fast")
    dylint_raw = obj.get("dylint")
    return LaneDigests(
        fast=fast_raw if isinstance(fast_raw, str) else "",
        dylint=dylint_raw if isinstance(dylint_raw, str) else "",
    )


def parse_has_platform_lanes(raw: str) -> bool:  # pyrighter: edge
    if not raw:
        return False
    parsed: object = json.loads(raw)
    if not isinstance(parsed, list):
        return False
    return len(cast(Sequence[object], parsed)) > 0


def parse_suites(raw: str) -> frozenset[SuiteName]:  # pyrighter: edge
    if not raw:
        return frozenset()
    parsed: object = json.loads(raw)
    if not isinstance(parsed, list):
        return frozenset()
    found: set[SuiteName] = set()
    for item in cast(Sequence[object], parsed):
        if isinstance(item, str):
            try:
                found.add(SuiteName(item))
            except ValueError:
                continue
    return frozenset(found)


def serialize_plan_payload(plan: CiPlan) -> CiPlanPayload:  # pyrighter: edge
    return CiPlanPayload(
        is_release=plan.is_release,
        profile=plan.profile.value,
        prebuild_deps_flags=plan.prebuild_deps_flags,
        cache_save=plan.cache_save,
        save_dev_cache=plan.save_dev_cache,
        run_reuse_decision=plan.run_reuse_decision,
        run_fast=plan.run_fast,
        run_fast_unit=plan.run_fast_unit,
        run_fast_integration=plan.run_fast_integration,
        run_pr_compile_delta=plan.run_pr_compile_delta,
        pr_number=plan.pr_number,
        pr_title=plan.pr_title,
        fast_digest=plan.fast_digest,
        dylint_digest=plan.dylint_digest,
        run_dylint=plan.run_dylint,
        run_platform_build=plan.run_platform_build,
        run_release_verify=plan.run_release_verify,
        run_publish=plan.run_publish,
        run_perf=plan.run_perf,
        run_init=plan.run_init,
        run_cache_janitor=plan.run_cache_janitor,
        event_name=plan.event_name,
        checkout_ref=plan.checkout_ref,
        dispatch_sha=plan.dispatch_sha,
        has_resume_from_run=plan.has_resume_from_run,
        resume_from_run=plan.resume_from_run,
        resume_manifest=plan.resume_manifest,
    )


def serialize_plan(plan: CiPlan) -> str:  # pyrighter: edge
    return json.dumps(
        serialize_plan_payload(plan), separators=(",", ":"), sort_keys=True
    )


def build_plan(snap: EnvSnapshot) -> CiPlan:
    """Derive a frozen `CiPlan` from the Stage-1 `EnvSnapshot`."""

    raw_plan = parse_ci_lint_plan(snap.get_str(EnvKey.PLAN_JSON))
    digests = parse_lane_digests(snap.get_str(EnvKey.LANE_DIGESTS_JSON))

    is_release = raw_plan.flow in (PlanFlow.RELEASE, PlanFlow.NIGHTLY)
    profile = BuildProfile.RELEASE if is_release else BuildProfile.DEV
    prebuild_deps_flags = "--release" if is_release else ""

    cache_save_flag = snap.flag(EnvKey.CACHE_SAVE)
    cache_save = (
        cache_save_flag
        if cache_save_flag is not None
        else raw_plan.cache_mode is CacheMode.WRITE
    )
    save_dev_cache = cache_save and (not is_release)

    event_name = snap.get_str(EnvKey.EVENT_NAME).strip()
    event = parse_workflow_event(event_name)
    event_action = parse_event_action(snap.get_str(EnvKey.EVENT_ACTION).strip())
    git_ref = snap.get_str(EnvKey.GIT_REF).strip()
    git_sha = snap.get_str(EnvKey.GIT_SHA).strip()
    dispatch_sha = snap.get_str(EnvKey.DISPATCH_SHA).strip()
    resume_from_run = snap.get_str(EnvKey.RESUME_FROM_RUN).strip()
    pr_number = snap.get_str(EnvKey.PR_NUMBER).strip()
    pr_title = snap.get_str(EnvKey.PR_TITLE)

    pool_unavailable = snap.flag_or(EnvKey.POOL_UNAVAILABLE, default=False)
    fast_reused = snap.flag_or(EnvKey.FAST_REUSED, default=False)
    dylint_reused = snap.flag_or(EnvKey.DYLINT_REUSED, default=False)
    skip_dylint = snap.flag_or(EnvKey.SKIP_DYLINT, default=False)
    has_platform_lanes = parse_has_platform_lanes(
        snap.get_str(EnvKey.PLATFORM_LANES_TODO_JSON)
    )
    suites = parse_suites(snap.get_str(EnvKey.SUITES_JSON))
    fast_suites = parse_suites(snap.get_str(EnvKey.FAST_SUITES_JSON))

    has_resume_from_run = bool(resume_from_run)
    resume_manifest = "frozen/release-manifest.json" if has_resume_from_run else ""

    return CiPlan(
        is_release=is_release,
        profile=profile,
        prebuild_deps_flags=prebuild_deps_flags,
        cache_save=cache_save,
        save_dev_cache=save_dev_cache,
        run_reuse_decision=(
            event is WorkflowEvent.PUSH and git_ref == "refs/heads/main"
        ),
        run_fast=not fast_reused,
        run_fast_unit=SuiteName.UNIT in fast_suites,
        run_fast_integration=SuiteName.INTEGRATION in fast_suites,
        run_pr_compile_delta=(event is WorkflowEvent.PULL_REQUEST and pool_unavailable),
        pr_number=pr_number,
        pr_title=pr_title,
        fast_digest=digests.fast,
        dylint_digest=digests.dylint,
        run_dylint=(not dylint_reused) and (not skip_dylint),
        run_platform_build=has_platform_lanes,
        run_release_verify=raw_plan.publish is not PublishMode.NONE,
        run_publish=(
            raw_plan.publish is PublishMode.MOCK
            and event is WorkflowEvent.WORKFLOW_DISPATCH
        ),
        run_perf=SuiteName.PERF in suites,
        run_init=SuiteName.INIT in fast_suites,
        run_cache_janitor=(
            event is not WorkflowEvent.PULL_REQUEST
            or event_action is EventAction.CLOSED
        ),
        event_name=event_name,
        checkout_ref=dispatch_sha or git_sha,
        dispatch_sha=dispatch_sha,
        has_resume_from_run=has_resume_from_run,
        resume_from_run=resume_from_run,
        resume_manifest=resume_manifest,
    )


def main() -> int:
    snap = EnvSnapshot.capture()
    try:
        plan = build_plan(snap)
    except (ValueError, json.JSONDecodeError) as exc:
        print(f"ci/ci_plan.py: {exc}", file=sys.stderr)
        return 1

    payload = serialize_plan(plan)
    print(
        f"ci/ci_plan.py: is_release={plan.is_release}, "
        f"profile={plan.profile.name}, run_fast={plan.run_fast}, "
        f"run_fast_unit={plan.run_fast_unit}, "
        f"run_fast_integration={plan.run_fast_integration}, "
        f"run_dylint={plan.run_dylint}, "
        f"run_platform_build={plan.run_platform_build}"
    )

    gh_out = snap.get_path(EnvKey.GITHUB_OUTPUT)
    if gh_out is not None:
        with gh_out.open("a", encoding="utf-8") as fh:
            fh.write(f"plan={payload}\n")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
