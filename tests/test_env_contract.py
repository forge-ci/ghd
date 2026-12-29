"""Contract tests for docs/env.json, ci/_env.py, ci/plan_profile.py, and ci/env_access_ratchet.py."""

from __future__ import annotations

import ast
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci import env_access_ratchet  # noqa: E402
from ci._env import (  # noqa: E402
    ChildEnv,
    EnvKey,
    EnvSnapshot,
    env_flag,
    isolated_soldr_env,
)
from ci.plan_profile import BuildProfile, derive_flags  # noqa: E402


def test_docs_env_json_schema_and_python_sync() -> None:
    doc = json.loads((ROOT / "docs" / "env.json").read_text(encoding="utf-8"))
    assert isinstance(doc, dict)
    keys = doc.get("keys")
    assert isinstance(keys, list) and keys
    required_fields = {
        "name",
        "symbol",
        "type",
        "owner",
        "visibility",
        "default",
        "help",
    }
    names: list[str] = []
    for entry in keys:
        assert isinstance(entry, dict)
        assert required_fields.issubset(entry.keys())
        assert isinstance(entry["name"], str) and entry["name"]
        assert isinstance(entry["symbol"], str) and entry["symbol"]
        assert entry["type"] in {"string", "path", "int", "bool"}
        assert entry["owner"] in {"ghd", "foreign"}
        assert entry["visibility"] in {"public", "internal"}
        assert isinstance(entry["help"], str) and entry["help"]
        names.append(entry["name"])
    assert names == sorted(names), "docs/env.json keys must be sorted by name"
    assert len(names) == len(set(names)), "docs/env.json must not contain duplicates"

    documented = set(names)
    for key in EnvKey:
        assert key.value in documented, (
            f"ci._env.EnvKey.{key.name} missing from docs/env.json"
        )

    bootstrap_tree = ast.parse(
        (ROOT / "agent-plugin" / "bootstrap.py").read_text(encoding="utf-8")
    )
    bootstrap_keys: list[str] = []
    for node in bootstrap_tree.body:
        if isinstance(node, ast.ClassDef) and node.name == "BootstrapEnvKey":
            for stmt in node.body:
                if (
                    isinstance(stmt, ast.Assign)
                    and isinstance(stmt.value, ast.Constant)
                    and isinstance(stmt.value.value, str)
                ):
                    bootstrap_keys.append(stmt.value.value)
    assert bootstrap_keys, "BootstrapEnvKey enum not found in agent-plugin/bootstrap.py"
    for key_name in bootstrap_keys:
        assert key_name in documented, (
            f"agent-plugin/bootstrap.py BootstrapEnvKey {key_name!r} missing from docs/env.json"
        )


@pytest.mark.parametrize(
    ("raw", "expected"),
    [
        ("1", True),
        ("true", True),
        ("TRUE", True),
        (" yes ", True),
        ("On", True),
        ("0", False),
        ("false", False),
        ("FALSE", False),
        (" no ", False),
        ("Off", False),
        (None, None),
        ("", None),
        ("   ", None),
        ("2", None),
        ("maybe", None),
    ],
)
def test_env_flag_canonical_parsing(raw: str | None, expected: bool | None) -> None:
    assert env_flag(raw) is expected


def test_snapshot_and_child_env_builder(tmp_path: Path) -> None:
    snap = EnvSnapshot.from_mapping(
        {
            "GITHUB_OUTPUT": str(tmp_path / "out"),
            "FAST_REUSED": "true",
            "SOLDR_BROKER": "drop-me",
            "ZCCACHE_DIR": "drop-me-too",
            "PATH": "/usr/bin",
        }
    )
    assert snap.get_path(EnvKey.GITHUB_OUTPUT) == tmp_path / "out"
    assert snap.get_path(EnvKey.GITHUB_PATH) is None
    assert snap.flag(EnvKey.FAST_REUSED) is True
    assert snap.flag_or(EnvKey.DYLINT_REUSED, default=False) is False

    isolated = isolated_soldr_env(snap)
    assert "SOLDR_BROKER" not in isolated
    assert "ZCCACHE_DIR" not in isolated
    assert isolated["PATH"] == "/usr/bin"

    child = (
        ChildEnv.inherit(snap)
        .remove(EnvKey.FAST_REUSED)
        .set(EnvKey.GIT_TERMINAL_PROMPT, "0")
        .prepend_path(tmp_path / "bin")
        .build()
    )
    assert "FAST_REUSED" not in child
    assert child["GIT_TERMINAL_PROMPT"] == "0"
    assert child["PATH"].startswith(str(tmp_path / "bin"))


def test_ratchet_red_then_green_for_python_and_rust() -> None:
    # RED: legacy raw reads and raw child env dicts are counted.
    raw_py = (
        "import os, subprocess\n"
        "x = os.environ.get('GITHUB_OUTPUT')\n"
        "subprocess.run(['echo'], env={'FOO': '1'})\n"
    )
    assert env_access_ratchet.count("ci/example.py", raw_py) == 2

    # GREEN: typed ci._env adapter calls pass with 0 violations.
    typed_py = (
        "import subprocess\n"
        "from ci._env import ChildEnv, EnvKey, EnvSnapshot\n"
        "def f() -> None:\n"
        "    _ = EnvSnapshot.capture().get_path(EnvKey.GITHUB_OUTPUT)\n"
        "    env = ChildEnv.inherit().set(EnvKey.GIT_TERMINAL_PROMPT, '0').build()\n"
        "    subprocess.run(['echo'], env=env)\n"
    )
    assert env_access_ratchet.count("ci/example.py", typed_py) == 0

    # RED: raw Rust env::var and .env(...) are counted.
    raw_rs = (
        'fn f() { let _ = std::env::var("GH_HOST"); '
        'std::process::Command::new("gh").env("GH_HOST", "github.com"); }\n'
    )
    assert (
        env_access_ratchet.count("crates/private/ghd-core/src/example.rs", raw_rs) == 2
    )

    # GREEN: typed ghd_core::env calls pass with 0 violations.
    typed_rs = (
        "use crate::env::{self, CommandEnvExt, EnvKey};\n"
        "fn f() { let _ = env::get_opt(EnvKey::GhHost); "
        'std::process::Command::new("gh").env_key(EnvKey::GhHost, "github.com"); }\n'
    )
    assert (
        env_access_ratchet.count("crates/private/ghd-core/src/example.rs", typed_rs)
        == 0
    )


def test_plan_profile_derives_flat_gates() -> None:
    snap = EnvSnapshot.from_mapping(
        {
            "PLAN_JSON": json.dumps({"flow": "release", "publish": "mock"}),
            "PLATFORM_LANES_TODO_JSON": json.dumps([{"id": "macos-arm64"}]),
            "SUITES_JSON": json.dumps(["unit", "perf"]),
            "FAST_SUITES_JSON": json.dumps(["unit", "init"]),
            "FAST_REUSED": "false",
            "DYLINT_REUSED": "false",
            "SKIP_DYLINT": "true",
        }
    )
    flags = derive_flags(snap)
    assert flags.is_release is True
    assert flags.profile is BuildProfile.RELEASE
    assert flags.run_fast is True
    assert flags.run_dylint is False
    assert flags.run_platform_build is True
    assert flags.run_release_verify is True
    assert flags.run_publish is True
    assert flags.run_perf is True
    assert flags.run_init is True


def test_bootstrap_scoped_adapter_ratchet() -> None:
    scoped_only = (
        "import os\ndef _env_get(key):\n    return os.environ.get(key.value)\n"
    )
    assert env_access_ratchet.count("agent-plugin/bootstrap.py", scoped_only) == 0
    assert env_access_ratchet.count("ci/other.py", scoped_only) == 1

    leaked = scoped_only + "def caller():\n    return os.environ.get('RAW_KEY')\n"
    assert env_access_ratchet.count("agent-plugin/bootstrap.py", leaked) == 1


def test_prod_env_access_ratchet_is_zero(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.chdir(ROOT)
    assert env_access_ratchet.inventory(prod_only=True) == []
