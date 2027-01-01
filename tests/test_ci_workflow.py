"""Shape contracts for `ci.yml` (the test venv has no YAML parser)."""

from __future__ import annotations

import re
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
WORKFLOW = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")


def _input(step: str, name: str) -> str | None:
    match = re.search(rf"^          {name}: (.+)$", step, re.MULTILINE)
    return match[1].strip() if match else None


def test_pool_select_can_select_the_pool() -> None:
    """pool-select sends every job to a hosted runner unless `onboarded-labels`
    equals `labels` (GEN-034/GEN-040)."""
    steps = re.split(r"(?m)^      - ", WORKFLOW)
    selects = [step for step in steps if "/actions/pool-select@" in step]
    assert selects
    for step in selects:
        assert _input(step, "labels"), step
        assert _input(step, "onboarded-labels") == _input(step, "labels"), step


def test_lint_uses_soldr_c_cross_compilers() -> None:
    """soldr supplies a C compiler per target (glibc and musl); a system cross
    gcc costs an apt install and overrides it."""
    assert not re.search(r"(?m)^\s+(CC|CXX)_\w+:", WORKFLOW)
    assert "apt-get" not in WORKFLOW
    assert "install_cross_gcc" not in WORKFLOW
