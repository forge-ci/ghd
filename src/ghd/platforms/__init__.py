"""Host-platform facade for the Python side of this repo.

Every host check — Windows vs. Linux vs. macOS, native executable
suffix — lives here and nowhere else. The Rust side has no
host code of its own (kernal-api owns every OS mechanic); this is the
only host facade left in the repo: one
neutral surface with real, host-specific answers, no `sys.platform`,
`os.name`, or `platform.system()` call anywhere else in the tree.

`ci.toml`'s `[allow] platform-code` lists exactly one allowed location
for native/host-branching code in this workspace:
`src/ghd/platforms/**` (this package). `platform-selector` is empty:
no Rust file may select on host.
Nothing else may call `sys.platform` / `os.name` / `platform.system()`
— that includes test files and the `ci/` build scripts, which import
this module the same way application code would (it has zero runtime
dependencies, so importing it never requires the `_native` extension
to be built).

Deliberately small: this proves the boundary shape
with one real capability (executable suffix / OS name) rather than a
full platform SDK. Grow it here, not with an inline check somewhere
else, when a second one is needed.
"""

from __future__ import annotations

import sys

__all__ = [
    "binary_suffix",
    "cli_binary_name",
    "is_linux",
    "is_macos",
    "is_windows",
    "os_name",
]


def is_windows() -> bool:
    """True when running on Windows."""
    return sys.platform == "win32"


def is_linux() -> bool:
    """True when running on Linux."""
    return sys.platform.startswith("linux")


def is_macos() -> bool:
    """True when running on macOS."""
    return sys.platform == "darwin"


def os_name() -> str:
    """The running host's OS name: `"windows"`, `"linux"`, or `"macos"`.

    Mirrors Rust's `std::env::consts::OS` (what `ghd --version` prints),
    with `"macos"` for Darwin.
    Raises `RuntimeError` on an unsupported host rather than guessing —
    a "no silent fallback" rule.
    """
    if is_windows():
        return "windows"
    if is_linux():
        return "linux"
    if is_macos():
        return "macos"
    raise RuntimeError(f"unsupported host platform: {sys.platform!r}")


def binary_suffix() -> str:
    """Suffix appended to native executables on this host.

    `".exe"` on Windows, empty everywhere else — the same convention
    kernal-api's `platform::executable::file_name()` applies on the Rust side.
    """
    return ".exe" if is_windows() else ""


def cli_binary_name() -> str:
    """Expected filename of the native `ghd` binary on this host."""
    return f"ghd{binary_suffix()}"
