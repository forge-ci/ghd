"""Typed environment access adapter for ghd Python CI and action scripts.

Every Python script under `ci/` and `action/` reads environment variables and
constructs child process environments through this module using the closed
`EnvKey` enum (synchronized with `docs/env.json`) rather than raw `os.environ`
lookups or ad-hoc `env={...}` dicts.
"""

from __future__ import annotations

import os
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

_TRUTHY = frozenset({"1", "true", "yes", "on"})
_FALSY = frozenset({"0", "false", "no", "off"})


class EnvKey(Enum):
    """Closed enum of environment variables accessed by ghd Python scripts."""

    CACHE_SAVE = "CACHE_SAVE"
    CANDIDATE_SHA = "CANDIDATE_SHA"
    CARGO_BIN_EXE_GHD = "CARGO_BIN_EXE_ghd"
    CARGO_TARGET_DIR = "CARGO_TARGET_DIR"
    CI_OK_DEFAULT_BRANCH_REUSE = "CI_OK_DEFAULT_BRANCH_REUSE"
    CI_OK_EVENT_JSON = "CI_OK_EVENT_JSON"
    CI_OK_NEEDS_JSON = "CI_OK_NEEDS_JSON"
    CI_OK_PLAN_JSON = "CI_OK_PLAN_JSON"
    CI_OK_REUSE_JSON = "CI_OK_REUSE_JSON"
    DISPATCH_SHA = "DISPATCH_SHA"
    DYLINT_REUSED = "DYLINT_REUSED"
    EVENT_ACTION = "EVENT_ACTION"
    EVENT_NAME = "EVENT_NAME"
    FAST_DIGEST = "FAST_DIGEST"
    FAST_REUSED = "FAST_REUSED"
    FAST_SUITES_JSON = "FAST_SUITES_JSON"
    FULL_CI_RUN_ID = "FULL_CI_RUN_ID"
    GHD_FRESH_MS = "GHD_FRESH_MS"
    GHD_PUBLISHER = "GHD_PUBLISHER"
    GITHUB_EVENT_NAME = "GITHUB_EVENT_NAME"
    GITHUB_OUTPUT = "GITHUB_OUTPUT"
    GITHUB_PATH = "GITHUB_PATH"
    GITHUB_REF = "GITHUB_REF"
    GITHUB_REPOSITORY = "GITHUB_REPOSITORY"
    GITHUB_RUN_ID = "GITHUB_RUN_ID"
    GITHUB_SHA = "GITHUB_SHA"
    GITHUB_STEP_SUMMARY = "GITHUB_STEP_SUMMARY"
    GITHUB_TOKEN = "GITHUB_TOKEN"
    GIT_REF = "GIT_REF"
    GIT_SHA = "GIT_SHA"
    GIT_TERMINAL_PROMPT = "GIT_TERMINAL_PROMPT"
    LANE_DIGESTS_JSON = "LANE_DIGESTS_JSON"
    PATH = "PATH"
    PLAN_JSON = "PLAN_JSON"
    PLATFORM_LANES_TODO_JSON = "PLATFORM_LANES_TODO_JSON"
    POOL_UNAVAILABLE = "POOL_UNAVAILABLE"
    PR_NUMBER = "PR_NUMBER"
    PR_TITLE = "PR_TITLE"
    PYTHONPATH = "PYTHONPATH"
    RELEASE_GUARD_EVENT = "RELEASE_GUARD_EVENT"
    RELEASE_GUARD_MAIN_REF = "RELEASE_GUARD_MAIN_REF"
    RELEASE_GUARD_SHA = "RELEASE_GUARD_SHA"
    RESUME_FROM_RUN = "RESUME_FROM_RUN"
    RUNNER_TEMP = "RUNNER_TEMP"
    RUSTUP_TOOLCHAIN = "RUSTUP_TOOLCHAIN"
    SKIP_DYLINT = "SKIP_DYLINT"
    SUITES_JSON = "SUITES_JSON"
    TAG = "TAG"


def env_flag(value: str | None) -> bool | None:
    """Parse a canonical boolean environment value.

    Accepts case-insensitive 1/true/yes/on as True and 0/false/no/off as False.
    Unset, empty, or invalid values return None.
    """
    if value is None:
        return None
    normalized = value.strip().lower()
    if not normalized:
        return None
    if normalized in _TRUTHY:
        return True
    if normalized in _FALSY:
        return False
    return None


@dataclass(frozen=True)
class EnvSnapshot:
    """Immutable snapshot of process environment variables."""

    _values: Mapping[str, str]

    @classmethod
    def capture(cls) -> EnvSnapshot:
        return cls(_values=dict(os.environ))

    @classmethod
    def from_mapping(cls, mapping: Mapping[str, str]) -> EnvSnapshot:
        return cls(_values=dict(mapping))

    def get(self, key: EnvKey, default: str | None = None) -> str | None:
        return self._values.get(key.value, default)

    def get_str(self, key: EnvKey, default: str = "") -> str:
        return self._values.get(key.value, default)

    def require(self, key: EnvKey) -> str:
        if key.value not in self._values:
            raise KeyError(key.value)
        return self._values[key.value]

    def get_path(self, key: EnvKey) -> Path | None:
        raw = self._values.get(key.value)
        if not raw:
            return None
        return Path(raw)

    def flag(self, key: EnvKey) -> bool | None:
        return env_flag(self._values.get(key.value))

    def flag_or(self, key: EnvKey, default: bool = False) -> bool:
        parsed = self.flag(key)
        return default if parsed is None else parsed

    def as_dict(self) -> dict[str, str]:
        return dict(self._values)


class ChildEnv:
    """Allowlisted builder for child-process environment mappings."""

    def __init__(self, base: Mapping[str, str]) -> None:
        self._env: dict[str, str] = dict(base)

    @classmethod
    def inherit(cls, snap: EnvSnapshot | None = None) -> ChildEnv:
        source = EnvSnapshot.capture() if snap is None else snap
        return cls(source.as_dict())

    def set(self, key: EnvKey, value: str) -> ChildEnv:
        self._env[key.value] = value
        return self

    def remove(self, key: EnvKey) -> ChildEnv:
        self._env.pop(key.value, None)
        return self

    def remove_prefixes(self, *prefixes: str) -> ChildEnv:
        self._env = {k: v for k, v in self._env.items() if not k.startswith(prefixes)}
        return self

    def prepend_path(self, directory: Path) -> ChildEnv:
        current = self._env.get(EnvKey.PATH.value, "")
        self._env[EnvKey.PATH.value] = (
            os.pathsep.join([str(directory), current]) if current else str(directory)
        )
        return self

    def build(self) -> dict[str, str]:
        return dict(self._env)


def snapshot() -> EnvSnapshot:
    """Capture the current process environment."""
    return EnvSnapshot.capture()


def child_env(snap: EnvSnapshot | None = None) -> ChildEnv:
    """Create a child environment builder inheriting the current environment."""
    return ChildEnv.inherit(snap)


def isolated_soldr_env(snap: EnvSnapshot | None = None) -> dict[str, str]:
    """Return an inherited environment with SOLDR_* and ZCCACHE_* stripped."""
    return ChildEnv.inherit(snap).remove_prefixes("SOLDR_", "ZCCACHE_").build()
