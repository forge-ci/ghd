"""One compiler for builds, tests, Clippy and Dylint (forge-ci/soldr#5952).

Clippy and Dylint only share compiled dependencies when the root toolchain is
the nightly the Dylint libraries pin (forge-ci/soldr#5278).
"""

from __future__ import annotations

import re
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]

# tomllib is stdlib from 3.11; requires-python still admits 3.10.
tomllib = pytest.importorskip("tomllib")


def _toml(relative: str) -> dict:
    with (REPO_ROOT / relative).open("rb") as fh:
        return tomllib.load(fh)


def _root_channel() -> str:
    return _toml("rust-toolchain.toml")["toolchain"]["channel"]


def test_root_and_dylint_share_one_nightly() -> None:
    libraries = sorted(REPO_ROOT.glob("dylints/*/rust-toolchain.toml"))
    assert libraries
    pins = {"rust-toolchain.toml": _root_channel()}
    for path in libraries:
        relative = path.relative_to(REPO_ROOT).as_posix()
        pins[relative] = _toml(relative)["toolchain"]["channel"]
    assert len(set(pins.values())) == 1, pins
    assert re.fullmatch(r"nightly-\d{4}-\d{2}-\d{2}", pins["rust-toolchain.toml"])


def test_workflows_request_the_same_dylint_nightly() -> None:
    requested = []
    for path in sorted((REPO_ROOT / ".github").rglob("*.yml")):
        text = path.read_text(encoding="utf-8")
        requested += re.findall(r'dylint-toolchain: "([^"$]+)"', text)
        # A literal `toolchain:` input would override rust-toolchain.toml.
        assert not re.search(r"(?m)^\s+toolchain: ", text), path
    assert requested
    assert set(requested) == {_root_channel()}


def test_workspace_crates_stay_off_unstable_features() -> None:
    """The published crates keep their stable MSRV on a nightly root."""
    manifest = _toml("Cargo.toml")
    assert manifest["workspace"]["metadata"]["soldr"].get("allow_features") == []
    assert manifest["workspace"]["package"]["rust-version"] == "1.95.0"
