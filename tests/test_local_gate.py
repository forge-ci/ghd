"""Lane-shape contract for `local-gate.toml` and `ci/local_gate.py`.

Lint never runs under Bosn: the `lint` lane runs host `soldr lint`, no lane
replays a lint job, and gate trust credits the remote `dylint` job to that
lane.
"""

from __future__ import annotations

import importlib
import re
from pathlib import Path
from types import SimpleNamespace

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]

# tomllib is stdlib from 3.11; requires-python still admits 3.10.
tomllib = pytest.importorskip("tomllib")
local_gate = importlib.import_module("ci.local_gate")
act_orchestrate = importlib.import_module("ci.localrun.act_orchestrate")


def _gate() -> dict:
    with (REPO_ROOT / "local-gate.toml").open("rb") as fh:
        return tomllib.load(fh)["gate"]


def test_declared_lanes_match_script() -> None:
    gate = _gate()
    assert tuple(gate["lanes"]) == local_gate.LANES
    for lane_id, lane in gate["lanes"].items():
        assert lane["run"] == [*gate["run"], "--lane", lane_id]


def test_lint_lane_runs_soldr_lint_and_python_lint_on_host() -> None:
    assert local_gate.lane_commands("lint") == [
        ["soldr", "lint", "rust", "--check", "--cross-dylint"],
    ]
    assert local_gate.lane_commands("py-static") == [
        list(command) for command in local_gate.PY_STATIC_COMMANDS
    ]
    tools = _gate()["lanes"]["lint"]["tools"]
    assert "soldr" in tools
    assert "bosn" not in tools


@pytest.mark.parametrize("lane", local_gate.BOSN_LANES)
def test_bosn_lanes_never_select_a_lint_job(lane: str) -> None:
    (command,) = local_gate.lane_commands(lane)
    assert command[:3] == ["bosn", "ci", "run"]
    job = command[command.index("--job") + 1]
    assert job == lane
    assert job not in act_orchestrate.LINT_JOBS


def test_no_whole_workflow_full_run() -> None:
    assert "full-run" not in _gate()


def test_trust_credits_dylint_to_lint_lane() -> None:
    trust = _gate()["trust"]
    assert trust["covered-by"]["ci.yml:dylint"] == ["lint", "py-static"]


def test_act_refuses_lint_jobs(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    passed = SimpleNamespace(exit_code=0)
    monkeypatch.setattr(act_orchestrate, "run_precheck", lambda *_a, **_k: passed)
    assert act_orchestrate.run_act(tmp_path, lanes_arg="dylint", title="") == 1
    assert act_orchestrate.run_act(tmp_path, lanes_arg=None, title="[ci-full] x") == 1


# `run:` fragments of the unified lint step; it must live in the `dylint` job
# (attested by the host `lint` + `py-static` lanes), never in the Bosn-replayed `fast` job.
LINT_RUN_FRAGMENTS = ("soldr lint rust --check --cross-dylint",)


def _run_lines(workflow: str, job: str, next_job: str) -> list[str]:
    start = workflow.index(f"\n  {job}:\n")
    end = workflow.index(f"\n  {next_job}:\n", start)
    return [line for line in workflow[start:end].splitlines() if "run:" in line]


def test_lint_steps_live_in_dylint_job_not_fast() -> None:
    workflow = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
        encoding="utf-8"
    )
    fast = _run_lines(workflow, "fast", "dylint")
    dylint = _run_lines(workflow, "dylint", "platform-build")
    for fragment in LINT_RUN_FRAGMENTS:
        assert not any(fragment in line for line in fast), fragment
        assert any(fragment in line for line in dylint), fragment


def _ci_job_needs() -> dict[str, list[str]]:
    """Each `ci.yml` job's literal `needs:` list (the test venv has no YAML parser)."""
    workflow = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
        encoding="utf-8"
    )
    needs: dict[str, list[str]] = {}
    job = ""
    for line in workflow[workflow.index("\njobs:\n") :].splitlines():
        if match := re.fullmatch(r"  ([\w-]+):", line):
            job = match[1]
            needs[job] = []
        elif line.startswith("    needs:"):
            value = re.fullmatch(r"    needs: (?:\[([^\]]+)\]|([\w-]+))", line)
            assert value, f"{job}: unsupported needs form: {line!r}"
            needs[job] = re.findall(r"[\w-]+", value[1] or value[2])
    return needs


def test_replay_declares_every_dependency_of_each_selection() -> None:
    """`local-gate run` refuses a replay whose declared jobs differ from the
    selected job's `needs:` closure; `ci-lint precheck` does not check it."""
    replay = _gate()["replay"]
    needs = _ci_job_needs()
    for selection in replay["selections"]:
        closure: set[str] = set()
        queue = [selection["job"]]
        while queue:
            job = queue.pop()
            if job not in closure:
                closure.add(job)
                queue.extend(needs[job])
        # `precheck` only calls ci-pre.yml, so its jobs are declared there.
        expected = {f"ci.yml:{job}" for job in closure - {"precheck"}}
        declared = {
            job["source-job"]
            for job in replay["jobs"]
            if selection["lane"] in job["lanes"]
            and job["source-job"].startswith("ci.yml:")
        }
        assert declared == expected, selection["lane"]


def test_captured_outputs_are_declared_by_their_source_job() -> None:
    """The gate refuses to start a lane that requests an undeclared output."""
    for declared in _gate()["replay"]["jobs"]:
        workflow, job = declared["source-job"].split(":")
        text = (REPO_ROOT / ".github" / "workflows" / workflow).read_text(
            encoding="utf-8"
        )
        block = re.search(
            rf"^  {re.escape(job)}:\n((?:    .*\n|\s*\n|  #.*\n)*)", text, re.MULTILINE
        )
        assert block, declared["source-job"]
        outputs = re.search(r"^    outputs:\n((?:      .*\n)+)", block[1], re.MULTILINE)
        names = (
            re.findall(r"^      ([\w-]+):", outputs[1], re.MULTILINE) if outputs else []
        )
        assert set(declared.get("capture-outputs", [])) <= set(names), declared
