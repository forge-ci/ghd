"""Shape contracts for `ci.yml` (the test venv has no YAML parser)."""

from __future__ import annotations

import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")


def _job(name: str) -> str:
    match = re.search(rf"(?ms)^  {name}:\n(.*?)(?=^  (?:[\w-]+:|#)|\Z)", WORKFLOW)
    assert match, name
    return match[1]


def test_lint_job_leases_a_pool_runner() -> None:
    """The shared `pool` job cannot select the pool (no runner token, and
    SEC-002 grants `id-token: write` only to a lease-only selector), so the
    lint job takes its own lease (GEN-034/GEN-040)."""
    selector = _job("pool-lint")
    assert re.search(r"(?m)^      id-token: write$", selector)
    for line in (
        "source: lease",
        "lease-job: dylint",
        "labels: ${{ vars.FORGE_POOL_LABELS }}",
        "onboarded-labels: ${{ vars.FORGE_POOL_LABELS }}",
        "fallback: ${{ vars.FORGE_POOL_LABELS || 'ubuntu-24.04' }}",
    ):
        assert f"          {line}\n" in selector, line
    # The Dell fallback must never be offered to a fork's pull request.
    assert (
        "github.event.pull_request.head.repo.full_name == github.repository"
        in (selector.split("\n    runs-on:", 1)[0])
    )
    lint = _job("dylint")
    assert re.search(r"(?m)^    needs: \[.*\bpool-lint\b.*\]$", lint)
    assert "needs.pool-lint.outputs.runs-on" in lint


def test_lint_uses_soldr_c_cross_compilers() -> None:
    """soldr supplies a C compiler per target (glibc and musl); a system cross
    gcc costs an apt install and overrides it."""
    assert not re.search(r"(?m)^\s+(CC|CXX)_\w+:", WORKFLOW)
    assert "apt-get" not in WORKFLOW
    assert "install_cross_gcc" not in WORKFLOW
