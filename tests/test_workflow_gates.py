"""Fail-closed job gates in `ci.yml` (forge-ci/ci.yml#741; no YAML parser here)."""

from __future__ import annotations

import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")


def _job(name: str) -> str:
    match = re.search(rf"(?ms)^  {name}:\n(.*?)(?=^  (?:[\w-]+:|#)|\Z)", WORKFLOW)
    assert match, name
    return match[1]


def _needs(job: str) -> list[str]:
    match = re.search(r"(?m)^    needs: \[([^\]]+)\]$", job)
    assert match, job
    return re.findall(r"[\w-]+", match[1])


def _condition(job: str) -> str:
    match = re.search(r"(?m)^    if: (.+)$", job)
    assert match, job
    return match[1]


def test_job_outputs_are_never_parsed_without_a_default() -> None:
    """A skipped producer leaves its output empty, and `fromJSON('')` errors."""
    assert re.findall(r"fromJSON\(needs\.[\w.-]+\)", WORKFLOW) == []


def test_a_skipped_producer_never_reaches_a_publish() -> None:
    """`!failure()` admits a skipped producer, so name each required result."""
    for name in ("release-verify", "publish"):
        job = _job(name)
        condition = _condition(job)
        for producer in _needs(job):
            assert f"needs.{producer}.result == 'success'" in condition or (
                # `publish` reads only precheck's plan; release-verify's
                # success already requires precheck's.
                name == "publish" and producer == "precheck"
            ), (name, producer)


def test_a_release_requires_the_real_lint_of_the_same_commit() -> None:
    """Attested PRs skip `dylint` (`soldr lint rust`), so nothing is published
    unless it ran and passed in the release run, on the candidate commit."""
    job = _job("release-verify")
    assert "dylint" in _needs(job)
    # A [release] PR rehearsal never publishes and may skip dylint on a proof.
    assert (
        "(github.event_name == 'pull_request' || needs.dylint.result == 'success')"
        in _condition(job)
    )
    assert "soldr lint rust --check --cross-dylint" in _job("dylint")
    # A release dispatch runs from main, which may have moved past the candidate.
    assert (
        "ref: ${{ fromJSON(needs.precheck.outputs.plan || '{}').checkout_ref }}"
        in _job("dylint")
    )


def test_python_lint_runs_in_the_job_ci_ok_and_the_release_require() -> None:
    """`soldr lint rust` runs the pyrighter extra but skips the built-in `python`
    step (ruff check and format), so that needs its own `soldr lint` run."""
    assert "\n        run: soldr lint python --check\n" in _job("dylint")
    assert "dylint" in _needs(_job("release-verify"))
    assert "dylint" in _needs(_job("ci-ok"))
