"""Unit and workflow-contract parity tests for `ci/ci_plan.py::CiPlan`."""

from __future__ import annotations

import json
import re
import sys
from dataclasses import FrozenInstanceError, fields
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci._env import EnvSnapshot  # noqa: E402
from ci.ci_plan import BuildProfile, CiPlan, build_plan, main  # noqa: E402

_PLAN_FIELD_RE = re.compile(
    r"fromJSON\(\s*needs\.precheck\.outputs\.plan(?:\s*\|\|\s*'\{\}')?\s*\)\.([A-Za-z_][A-Za-z0-9_]*)"
)
_CI_LINT_PIN_RE = re.compile(r'linter\s*=\s*"forge-ci/ci\.yml@([0-9a-f]{40})"')
_WORKFLOW_CI_LINT_REF_RE = re.compile(
    r"repository:\s*forge-ci/ci\.yml\s*\n\s*ref:\s*([0-9a-f]{40})"
)


def _base_env(**overrides: str) -> EnvSnapshot:
    values: dict[str, str] = {
        "PLAN_JSON": json.dumps(
            {"flow": "pr", "publish": "none", "cache_mode": "read"}
        ),
        "CACHE_SAVE": "false",
        "LANE_DIGESTS_JSON": json.dumps(
            {"fast": "a1b2c3d4e5f6", "dylint": "0123456789ab"}
        ),
        "PLATFORM_LANES_TODO_JSON": "[]",
        "SUITES_JSON": json.dumps(["unit", "smoke"]),
        "FAST_SUITES_JSON": json.dumps(["unit", "smoke"]),
        "FAST_REUSED": "false",
        "DYLINT_REUSED": "false",
        "SKIP_DYLINT": "false",
        "POOL_UNAVAILABLE": "false",
        "EVENT_NAME": "pull_request",
        "EVENT_ACTION": "synchronize",
        "GIT_REF": "refs/pull/42/merge",
        "GIT_SHA": "a" * 40,
        "DISPATCH_SHA": "",
        "RESUME_FROM_RUN": "",
        "PR_NUMBER": "42",
        "PR_TITLE": "feat: typed plan",
    }
    values.update(overrides)
    return EnvSnapshot.from_mapping(values)


def test_pr_on_dell_pool_disables_compile_delta_and_cache_save() -> None:
    plan = build_plan(_base_env(POOL_UNAVAILABLE="false"))
    assert plan.is_release is False
    assert plan.profile is BuildProfile.DEV
    assert plan.prebuild_deps_flags == ""
    assert plan.cache_save is False
    assert plan.save_dev_cache is False
    assert plan.run_reuse_decision is False
    assert plan.run_fast is True
    assert plan.run_fast_unit is True
    assert plan.run_fast_integration is False
    assert plan.run_pr_compile_delta is False
    assert plan.run_dylint is True
    assert plan.run_platform_build is False
    assert plan.run_release_verify is False
    assert plan.run_publish is False
    assert plan.run_perf is False
    assert plan.run_init is False
    assert plan.run_cache_janitor is False
    assert plan.fast_digest == "a1b2c3d4e5f6"
    assert plan.dylint_digest == "0123456789ab"
    assert plan.checkout_ref == "a" * 40

    with pytest.raises(FrozenInstanceError):
        setattr(plan, "run_fast", False)


def test_pr_on_hosted_fallback_enables_compile_delta_and_integration() -> None:
    plan = build_plan(
        _base_env(
            POOL_UNAVAILABLE="true",
            FAST_SUITES_JSON=json.dumps(["unit", "smoke", "integration", "init"]),
            SUITES_JSON=json.dumps(["unit", "smoke", "integration", "perf"]),
            PLATFORM_LANES_TODO_JSON=json.dumps([{"id": "windows-x64"}]),
            PR_TITLE="feat: [ci-full] line1\nline2",
        )
    )
    assert plan.run_pr_compile_delta is True
    assert plan.run_fast_unit is True
    assert plan.run_fast_integration is True
    assert plan.run_init is True
    assert plan.run_perf is True
    assert plan.run_platform_build is True
    assert plan.pr_number == "42"
    payload = plan.to_json()
    assert "\n" not in payload
    decoded = json.loads(payload)
    assert decoded["profile"] == "dev"
    assert decoded["run_pr_compile_delta"] is True
    assert decoded["pr_title"] == "feat: [ci-full] line1\nline2"


def test_no_test_pr_and_reused_or_attested_lanes() -> None:
    plan = build_plan(
        _base_env(
            FAST_SUITES_JSON="[]",
            FAST_REUSED="true",
            SKIP_DYLINT="true",
            EVENT_ACTION="closed",
        )
    )
    assert plan.run_fast is False
    assert plan.run_fast_unit is False
    assert plan.run_fast_integration is False
    assert plan.run_dylint is False
    assert plan.run_cache_janitor is True


def test_main_push_enables_reuse_decision_and_dev_cache_save() -> None:
    plan = build_plan(
        _base_env(
            PLAN_JSON=json.dumps(
                {"flow": "main", "publish": "none", "cache_mode": "write"}
            ),
            CACHE_SAVE="true",
            EVENT_NAME="push",
            EVENT_ACTION="",
            GIT_REF="refs/heads/main",
            POOL_UNAVAILABLE="true",
            PR_NUMBER="",
            PR_TITLE="",
        )
    )
    assert plan.is_release is False
    assert plan.cache_save is True
    assert plan.save_dev_cache is True
    assert plan.run_reuse_decision is True
    assert plan.run_pr_compile_delta is False
    assert plan.run_cache_janitor is True


def test_nightly_schedule_disables_dev_cache_save_on_release_profile() -> None:
    plan = build_plan(
        _base_env(
            PLAN_JSON=json.dumps(
                {"flow": "nightly", "publish": "none", "cache_mode": "write"}
            ),
            CACHE_SAVE="true",
            EVENT_NAME="schedule",
            GIT_REF="refs/heads/main",
        )
    )
    assert plan.is_release is True
    assert plan.profile is BuildProfile.RELEASE
    assert plan.prebuild_deps_flags == "--release"
    assert plan.cache_save is True
    assert plan.save_dev_cache is False
    assert plan.run_reuse_decision is False
    assert plan.run_release_verify is False
    assert plan.run_publish is False
    assert plan.run_cache_janitor is True


def test_pr_release_rehearsal_runs_verify_but_not_publish() -> None:
    plan = build_plan(
        _base_env(
            PLAN_JSON=json.dumps(
                {"flow": "release", "publish": "rehearsal", "cache_mode": "read"}
            ),
            EVENT_NAME="pull_request",
        )
    )
    assert plan.is_release is True
    assert plan.run_release_verify is True
    assert plan.run_publish is False


def test_workflow_dispatch_release_with_resume_from_run() -> None:
    candidate = "b" * 40
    plan = build_plan(
        _base_env(
            PLAN_JSON=json.dumps(
                {"flow": "release", "publish": "mock", "cache_mode": "read"}
            ),
            EVENT_NAME="workflow_dispatch",
            GIT_REF="refs/heads/main",
            DISPATCH_SHA=candidate,
            RESUME_FROM_RUN="987654321",
        )
    )
    assert plan.is_release is True
    assert plan.profile is BuildProfile.RELEASE
    assert plan.run_release_verify is True
    assert plan.run_publish is True
    assert plan.checkout_ref == candidate
    assert plan.dispatch_sha == candidate
    assert plan.has_resume_from_run is True
    assert plan.resume_from_run == "987654321"
    assert plan.resume_manifest == "frozen/release-manifest.json"


def test_build_plan_rejects_missing_or_malformed_plan_json() -> None:
    with pytest.raises(ValueError, match="PLAN_JSON is empty"):
        build_plan(_base_env(PLAN_JSON=""))
    with pytest.raises(ValueError, match="PLAN_JSON is not valid JSON"):
        build_plan(_base_env(PLAN_JSON="{bad"))
    with pytest.raises(ValueError, match="PLAN_JSON must be a JSON object"):
        build_plan(_base_env(PLAN_JSON="[]"))


def test_main_writes_single_line_plan_to_github_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out_file = tmp_path / "github_output"
    snap = _base_env(GITHUB_OUTPUT=str(out_file))
    monkeypatch.setattr("ci.ci_plan.EnvSnapshot.capture", classmethod(lambda cls: snap))

    assert main() == 0
    lines = out_file.read_text(encoding="utf-8").splitlines()
    assert len(lines) == 1
    assert lines[0].startswith("plan=")
    decoded = json.loads(lines[0].removeprefix("plan="))
    assert decoded["run_fast"] is True
    assert decoded["run_fast_unit"] is True


def test_ci_yml_plan_binding_and_field_parity() -> None:
    ci_yml = (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    assert "# ci-plan: ci/ci_plan.py::CiPlan" in ci_yml
    assert "fromJSON(needs.precheck.outputs.fast_suites_json)" not in ci_yml

    declared = {f.name for f in fields(CiPlan)}
    consumed = set(_PLAN_FIELD_RE.findall(ci_yml))
    assert consumed, "ci.yml must consume fields from needs.precheck.outputs.plan"
    assert consumed == declared, (
        f"CiPlan field mismatch: unknown={consumed - declared}, unused={declared - consumed}"
    )


def test_ci_lint_sha_lockstep_across_ci_toml_and_workflows() -> None:
    ci_toml = (ROOT / "ci.toml").read_text(encoding="utf-8")
    match = _CI_LINT_PIN_RE.search(ci_toml)
    assert match is not None, "ci.toml must pin forge-ci/ci.yml@<40-hex>"
    pinned = match.group(1)

    for rel in (".github/workflows/ci.yml", ".github/workflows/ci-pre.yml"):
        text = (ROOT / rel).read_text(encoding="utf-8")
        refs = _WORKFLOW_CI_LINT_REF_RE.findall(text)
        assert refs, f"{rel} has no forge-ci/ci.yml checkout refs"
        assert set(refs) == {pinned}, f"{rel} refs {set(refs)} != ci.toml pin {pinned}"
