"""Platform-build lane orchestration: cross-compile one platform's test
executables, native CLI, and wheel, all on Linux, then stage them for the
matching `platform-run` leg to download and execute with no Rust toolchain
on the runner (zackees/ci.yml#6 round 3, deliverable 3).
"""

from __future__ import annotations

import argparse
import json
import shlex
import shutil
import stat
import subprocess
import sys
import zipfile
from collections.abc import Iterator
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT) not in sys.path:
    sys.path.insert(0, str(ROOT))

from ci._env import EnvKey, EnvSnapshot, isolated_soldr_env  # noqa: E402


class BuildProfile(Enum):
    DEV = "dev"
    RELEASE = "release"

    @classmethod
    def parse(cls, value: str) -> BuildProfile:
        return cls.RELEASE if value == cls.RELEASE.value else cls.DEV


class TargetKind(Enum):
    LIB = "lib"
    BIN = "bin"
    TEST = "test"


def _run(cmd: list[str]) -> int:
    print(f"+ {shlex.join(cmd)}", flush=True)
    return subprocess.run(cmd, cwd=ROOT, check=False).returncode


def _run_isolated_soldr(cmd: list[str]) -> int:
    env = isolated_soldr_env()
    print(
        f"+ {shlex.join(cmd)}  (SOLDR_*/ZCCACHE_* stripped -- see docstring)",
        flush=True,
    )
    return subprocess.run(cmd, cwd=ROOT, env=env, check=False).returncode


def cmd_build_json(args: argparse.Namespace) -> int:
    out_path = Path(args.out)
    out_path.parent.mkdir(parents=True, exist_ok=True)
    profile = BuildProfile.parse(args.profile)
    cmd = [
        "soldr",
        "cargo",
        "test",
        "--workspace",
        "--locked",
        "--no-run",
        "--target",
        args.target,
    ]
    if profile is BuildProfile.RELEASE:
        cmd.append("--release")
    cmd.append("--message-format=json")
    print(f"+ {shlex.join(cmd)} > {out_path}", flush=True)
    with out_path.open("w", encoding="utf-8") as fh:
        proc = subprocess.run(cmd, cwd=ROOT, stdout=fh, check=False)
    return proc.returncode


def cmd_wheel_build(args: argparse.Namespace) -> int:
    out_dir = Path(args.out)
    out_dir.mkdir(parents=True, exist_ok=True)
    profile = BuildProfile.parse(args.profile)
    cmd = ["soldr", "wheel"]
    if profile is BuildProfile.RELEASE:
        cmd.append("--release")
    cmd += ["--target", args.target, "--out", str(out_dir)]
    print(f"+ {shlex.join(cmd)}", flush=True)
    rc = subprocess.run(cmd, cwd=ROOT, check=False).returncode
    if rc != 0:
        return rc
    wheels = sorted(out_dir.glob("*.whl"))
    if not wheels:
        print(
            f"ci/platform_build.py: soldr wheel produced no .whl in {out_dir}",
            file=sys.stderr,
        )
        return 1
    wheel_path = wheels[-1]
    print(f"wheel: {wheel_path}")
    gh_out = EnvSnapshot.capture().get_path(EnvKey.GITHUB_OUTPUT)
    if gh_out is not None:
        with gh_out.open("a", encoding="utf-8") as fh:
            fh.write(f"wheel-path={wheel_path}\n")
    return 0


@dataclass(frozen=True)
class StagedBinary:
    name: str
    staged_path: str


@dataclass(frozen=True)
class CompilerArtifact:
    package_id: str
    is_test: bool
    executable: str
    target_kinds: tuple[str, ...]
    target_name: str


@dataclass(frozen=True)
class StageManifest:
    lane_id: str
    target: str
    binaries: tuple[StagedBinary, ...]
    cli_binary: str
    wheel: str


def _declared_name(
    package: str, kinds: tuple[str, ...], target_name: str
) -> str | None:
    if TargetKind.LIB.value in kinds:
        return f"{package}:lib"
    if TargetKind.BIN.value in kinds:
        return f"{package}:bin:{target_name}"
    if TargetKind.TEST.value in kinds:
        return f"{package}:test:{target_name}"
    return None


def _parse_compiler_artifact(raw: object) -> CompilerArtifact | None:
    if not isinstance(raw, dict) or raw.get("reason") != "compiler-artifact":
        return None
    profile = raw.get("profile")
    is_test = isinstance(profile, dict) and profile.get("test") is True
    executable = raw.get("executable")
    target = raw.get("target")
    if (
        not isinstance(executable, str)
        or not executable
        or not isinstance(target, dict)
    ):
        return None
    raw_kinds = target.get("kind")
    target_name = target.get("name")
    if not isinstance(raw_kinds, list) or not isinstance(target_name, str):
        return None
    package_id = raw.get("package_id")
    return CompilerArtifact(
        package_id=package_id if isinstance(package_id, str) else "",
        is_test=is_test,
        executable=executable,
        target_kinds=tuple(str(k) for k in raw_kinds),
        target_name=target_name,
    )


def _iter_compiler_artifacts(artifacts_path: Path) -> Iterator[CompilerArtifact]:
    for raw_line in artifacts_path.read_text(encoding="utf-8").splitlines():
        line = raw_line.strip()
        if not line:
            continue
        try:
            doc = json.loads(line)
        except json.JSONDecodeError:
            continue
        artifact = _parse_compiler_artifact(doc)
        if artifact is not None:
            yield artifact


def _package_name(package_id: str) -> str:
    if " " in package_id:
        return package_id.split(" ", 1)[0]
    if "#" in package_id:
        head, _, tail = package_id.rpartition("#")
        if "@" in tail:
            return tail.rsplit("@", 1)[0]
        return head.rstrip("/").rsplit("/", 1)[-1] if head else ""
    return package_id


def _make_executable(path: Path) -> None:
    mode = path.stat().st_mode
    path.chmod(mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)


def _stage_test_binaries(artifacts_path: Path, bin_dir: Path) -> list[StagedBinary]:
    staged: list[StagedBinary] = []
    for artifact in _iter_compiler_artifacts(artifacts_path):
        if not artifact.is_test:
            continue
        name = _declared_name(
            _package_name(artifact.package_id),
            artifact.target_kinds,
            artifact.target_name,
        )
        if name is None:
            continue
        src = Path(artifact.executable)
        if not src.is_file():
            raise FileNotFoundError(
                f"ci/platform_build.py: recorded executable missing on disk: {src}"
            )
        staged_name = name.replace(":", "__") + (".exe" if src.suffix == ".exe" else "")
        dest = bin_dir / staged_name
        shutil.copy2(src, dest)
        _make_executable(dest)
        staged.append(StagedBinary(name=name, staged_path=f"bin/{staged_name}"))
    return sorted(staged, key=lambda s: s.name)


def _extract_cli_from_wheel(wheel_dest: Path, cli_dir: Path, cli_name: str) -> str:
    with zipfile.ZipFile(wheel_dest) as zf:
        candidates = [
            n
            for n in zf.namelist()
            if ".data/scripts/" in n and Path(n).name.startswith(cli_name)
        ]
        if not candidates:
            raise FileNotFoundError(
                f"ci/platform_build.py: no '{cli_name}[.exe]' found in {wheel_dest.name}'s "
                "<dist>.data/scripts/ -- bundle-bins did not stage the CLI into this wheel "
                "(PKG-003)"
            )
        member = candidates[0]
        cli_filename = Path(member).name
        cli_dest = cli_dir / cli_filename
        with zf.open(member) as src_fh, cli_dest.open("wb") as dst_fh:
            shutil.copyfileobj(src_fh, dst_fh)
        _make_executable(cli_dest)
        return f"cli/{cli_filename}"


def _encode_manifest(manifest: StageManifest) -> str:
    return json.dumps(
        {
            "lane_id": manifest.lane_id,
            "target": manifest.target,
            "binaries": [
                {"name": s.name, "file": s.staged_path} for s in manifest.binaries
            ],
            "cli_binary": manifest.cli_binary,
            "wheel": manifest.wheel,
        },
        indent=2,
    )


def cmd_stage(args: argparse.Namespace) -> int:
    stage_dir = Path(args.out)
    bin_dir = stage_dir / "bin"
    cli_dir = stage_dir / "cli"
    wheel_dir = stage_dir / "wheel"
    for d in (bin_dir, cli_dir, wheel_dir):
        d.mkdir(parents=True, exist_ok=True)

    try:
        staged = _stage_test_binaries(Path(args.artifacts), bin_dir)
    except FileNotFoundError as exc:
        print(str(exc), file=sys.stderr)
        return 1

    if not staged:
        print(
            f"ci/platform_build.py: no declared test binaries found in {args.artifacts}",
            file=sys.stderr,
        )
        return 1

    wheels = sorted(Path(args.wheel_dir).glob("*.whl"))
    if not wheels:
        print(
            f"ci/platform_build.py: no wheel found in {args.wheel_dir}", file=sys.stderr
        )
        return 1
    wheel_src = wheels[-1]
    wheel_dest = wheel_dir / wheel_src.name
    shutil.copy2(wheel_src, wheel_dest)

    try:
        cli_relpath = _extract_cli_from_wheel(wheel_dest, cli_dir, args.cli_name)
    except FileNotFoundError as exc:
        print(str(exc), file=sys.stderr)
        return 1

    manifest = StageManifest(
        lane_id=args.lane_id,
        target=args.target,
        binaries=tuple(staged),
        cli_binary=cli_relpath,
        wheel=f"wheel/{wheel_dest.name}",
    )
    (stage_dir / "manifest.json").write_text(
        _encode_manifest(manifest), encoding="utf-8"
    )

    print(
        f"staged {len(manifest.binaries)} test binaries + cli + wheel for lane '{manifest.lane_id}' ({manifest.target}) -> {stage_dir}"
    )
    for binary in manifest.binaries:
        print(f"  {binary.name:<32} {binary.staged_path}")
    print(f"  cli_binary                      {manifest.cli_binary}")
    print(f"  wheel                           {manifest.wheel}")
    return 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    profile_choices = [p.value for p in BuildProfile]

    p = sub.add_parser("build-json")
    p.add_argument("--target", required=True)
    p.add_argument("--profile", choices=profile_choices, default=BuildProfile.DEV.value)
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_build_json)

    p = sub.add_parser("wheel-build")
    p.add_argument("--target", required=True)
    p.add_argument("--profile", choices=profile_choices, default=BuildProfile.DEV.value)
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_wheel_build)

    p = sub.add_parser("stage")
    p.add_argument("--lane-id", required=True)
    p.add_argument("--target", required=True)
    p.add_argument("--artifacts", required=True)
    p.add_argument("--wheel-dir", required=True)
    p.add_argument("--cli-name", default="ghd")
    p.add_argument("--out", required=True)
    p.set_defaults(func=cmd_stage)

    args = parser.parse_args(argv)
    return int(args.func(args))


if __name__ == "__main__":
    raise SystemExit(main())
