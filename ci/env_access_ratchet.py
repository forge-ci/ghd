"""Reject raw environment access (ENV-002, forge-ci/ghd#57, forge-ci/ci.yml#768).

Scan every tracked Rust and Python file, even without a merge base. Use
`--base-ref` to enforce shrink-only semantics against a base ref. Only the
typed environment adapters are exempt.

Counted, per file:

* Rust (`*.rs`, comments and string literals masked): `env::var(`,
  `env::var_os(`, `env::vars(`, `env::vars_os(`, `env::set_var(`,
  `env::remove_var(`, and child builders `.env(`, `.envs(`, `.env_remove(`,
  `.env_clear(`.
* Python (`*.py`, AST): `os.environ`, `os.getenv`, `os.putenv`,
  `os.unsetenv`, those names imported from `os`, and `env=` keywords unless
  built by the imported `ci._env` adapter, directly or through an unmodified
  local.

Usage:
    python3 ci/env_access_ratchet.py [--base-ref origin/main] [--list] [--prod-only]
"""

from __future__ import annotations

import argparse
import ast
import re
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path, PurePosixPath

ADAPTERS = frozenset(
    {
        "crates/private/ghd-core/src/env.rs",
        "crates/private/ghd-platform/src/platform/env.rs",
        "ci/_env.py",
    }
)
# Standalone self-copied scripts that cannot import `ci._env` at runtime keep
# their raw env lookup confined to a single named typed-Enum adapter function.
SCOPED_ADAPTER_FUNCTIONS: dict[str, frozenset[str]] = {
    "agent-plugin/bootstrap.py": frozenset({"_env_get"}),
}
EXCLUDED_DIR_NAMES = {"target", ".venv", "__pycache__", ".ci-lint"}

RUST_PROCESS_ENV_RE = re.compile(
    r"\benv\s*::\s*(?:var|var_os|vars|vars_os|set_var|remove_var)\s*\("
)
RUST_CHILD_ENV_RE = re.compile(r"\.\s*(?:env|envs|env_remove|env_clear)\s*\(")
RUST_MASK_RE = re.compile(
    r'//[^\n]*|/\*.*?\*/|b?r(#*)".*?"\1|b?"(?:\\.|[^"\\])*"|b?\'(?:\\.|[^\'\\])\'',
    re.DOTALL,
)
PY_OS_ENV_NAMES = frozenset({"environ", "getenv", "putenv", "unsetenv"})


def mask_rust(source: str) -> str:
    """Blank comments and string/char literals, keeping newlines."""
    return RUST_MASK_RE.sub(lambda match: re.sub(r"[^\n]", " ", match.group(0)), source)


def rust_count(source: str) -> int:
    masked = mask_rust(source)
    return len(RUST_PROCESS_ENV_RE.findall(masked)) + len(
        RUST_CHILD_ENV_RE.findall(masked)
    )


def _is_adapter_expr(
    value: ast.AST,
    module_aliases: set[str],
    fn_aliases: set[str],
    cls_aliases: set[str],
) -> bool:
    if isinstance(value, ast.IfExp):
        return _is_adapter_expr(
            value.body, module_aliases, fn_aliases, cls_aliases
        ) and _is_adapter_expr(value.orelse, module_aliases, fn_aliases, cls_aliases)
    if not isinstance(value, ast.Call):
        return False
    func = value.func
    if isinstance(func, ast.Name) and func.id in fn_aliases:
        return True
    if isinstance(func, ast.Attribute):
        if (
            isinstance(func.value, ast.Name)
            and func.value.id in module_aliases
            and func.attr in {"isolated_soldr_env", "child_env"}
        ):
            return True
        if func.attr == "build":
            root: ast.AST = func.value
            while isinstance(root, ast.Call) and isinstance(root.func, ast.Attribute):
                root = root.func.value
            if isinstance(root, ast.Name) and root.id in (module_aliases | cls_aliases):
                return True
            if isinstance(root, ast.Call) and isinstance(root.func, ast.Name):
                return root.func.id in (fn_aliases | cls_aliases)
    return False


def _local_child_env(
    value: ast.AST,
    parents: dict[ast.AST, ast.AST],
    module_aliases: set[str],
    fn_aliases: set[str],
    cls_aliases: set[str],
) -> bool:
    """Accept a single local assignment built from ci._env used as env=."""
    if not isinstance(value, ast.Name):
        return False
    scope: ast.AST = value
    while not isinstance(scope, (ast.FunctionDef, ast.AsyncFunctionDef)):
        if isinstance(scope, (ast.Module, ast.Lambda, ast.ClassDef)):
            return False
        scope = parents[scope]
    bound = False
    for node in ast.walk(scope):
        if isinstance(node, ast.arg) and node.arg == value.id:
            return False
        if not isinstance(node, ast.Name) or node.id != value.id:
            continue
        owner = parents[node]
        if isinstance(owner, ast.keyword) and owner.arg == "env":
            continue
        if (
            bound
            or not isinstance(owner, ast.Assign)
            or owner.targets != [node]
            or parents[owner] is not scope
            or owner.lineno >= value.lineno
            or not _is_adapter_expr(
                owner.value, module_aliases, fn_aliases, cls_aliases
            )
        ):
            return False
        bound = True
    return bound


def _collect_imports(
    tree: ast.AST,
) -> tuple[set[str], set[str], set[str], set[str]]:
    import_nodes = [n for n in ast.walk(tree) if isinstance(n, ast.ImportFrom)]
    imported = {
        alias.asname or alias.name
        for node in import_nodes
        if node.module == "os"
        for alias in node.names
        if alias.name in PY_OS_ENV_NAMES
    }
    module_aliases = {
        alias.asname or alias.name
        for node in import_nodes
        if node.module == "ci"
        for alias in node.names
        if alias.name == "_env"
    }
    ci_env_aliases = [
        (alias.name, alias.asname or alias.name)
        for node in import_nodes
        if node.module == "ci._env"
        for alias in node.names
    ]
    fn_aliases = {
        local
        for name, local in ci_env_aliases
        if name in {"isolated_soldr_env", "child_env"}
    }
    cls_aliases = {local for name, local in ci_env_aliases if name == "ChildEnv"}
    return imported, module_aliases, fn_aliases, cls_aliases


def _in_scoped_adapter(
    node: ast.AST,
    parents: dict[ast.AST, ast.AST],
    adapter_functions: frozenset[str],
) -> bool:
    if not adapter_functions:
        return False
    cur: ast.AST | None = parents.get(node)
    while cur is not None:
        if isinstance(cur, ast.FunctionDef) and cur.name in adapter_functions:
            return isinstance(parents.get(cur), ast.Module)
        cur = parents.get(cur)
    return False


def _is_raw_python_env_node(
    node: ast.AST,
    parents: dict[ast.AST, ast.AST],
    imported: set[str],
    module_aliases: set[str],
    fn_aliases: set[str],
    cls_aliases: set[str],
) -> bool:
    if (
        isinstance(node, ast.Attribute)
        and node.attr in PY_OS_ENV_NAMES
        and isinstance(node.value, ast.Name)
        and node.value.id == "os"
    ):
        return True
    if (
        isinstance(node, ast.Name)
        and node.id in imported
        and isinstance(node.ctx, ast.Load)
    ):
        return True
    if isinstance(node, ast.keyword) and node.arg == "env":
        value = node.value
        return not _is_adapter_expr(
            value, module_aliases, fn_aliases, cls_aliases
        ) and not _local_child_env(
            value, parents, module_aliases, fn_aliases, cls_aliases
        )
    return False


def python_count(
    source: str, *, adapter_functions: frozenset[str] = frozenset()
) -> int:
    try:
        tree = ast.parse(source)
    except (SyntaxError, ValueError):
        return 0
    imported, module_aliases, fn_aliases, cls_aliases = _collect_imports(tree)
    parents = {
        child: node for node in ast.walk(tree) for child in ast.iter_child_nodes(node)
    }
    return sum(
        1
        for node in ast.walk(tree)
        if not _in_scoped_adapter(node, parents, adapter_functions)
        and _is_raw_python_env_node(
            node, parents, imported, module_aliases, fn_aliases, cls_aliases
        )
    )


def count(path: str, source: str | None) -> int:
    if source is None or path in ADAPTERS:
        return 0
    suffix = PurePosixPath(path).suffix
    if suffix == ".rs":
        return rust_count(source)
    if suffix == ".py":
        return python_count(
            source,
            adapter_functions=SCOPED_ADAPTER_FUNCTIONS.get(path, frozenset()),
        )
    return 0


def is_test_path(path: str) -> bool:
    parts = PurePosixPath(path).parts
    return (
        "tests" in parts
        or "ui" in parts
        or path.startswith("docs/demo/")
        or path.endswith("_test.rs")
    )


def is_scanned(path: str, *, prod_only: bool = False) -> bool:
    posix = PurePosixPath(path)
    if posix.suffix not in (".rs", ".py"):
        return False
    if any(part in EXCLUDED_DIR_NAMES for part in posix.parts[:-1]):
        return False
    return not (prod_only and is_test_path(path))


@dataclass(frozen=True)
class Growth:
    path: str
    base_path: str | None
    before: int
    after: int

    def describe(self) -> str:
        origin = (
            "" if self.base_path in (None, self.path) else f" (from {self.base_path})"
        )
        return (
            f"{self.path}{origin}: raw env access {self.before} -> {self.after}. "
            "Route through ghd_core::env / ghd_platform::env / ci._env instead."
        )


class NoMergeBase(Exception):
    """The base ref is unreachable, usually a shallow checkout."""


def _git(*args: str) -> str:
    return subprocess.run(
        ["git", *args],
        check=True,
        capture_output=True,
        text=True,
        encoding="utf-8",
        errors="replace",
    ).stdout


def resolve_base(base_ref: str) -> str:
    try:
        return _git("merge-base", base_ref, "HEAD").strip()
    except subprocess.CalledProcessError as error:
        raise NoMergeBase(base_ref) from error


def changed_files(
    base: str, *, prod_only: bool = False
) -> list[tuple[str, str | None]]:
    raw = _git("diff", "--name-status", "-M", "--diff-filter=AMR", base, "HEAD")
    pairs: list[tuple[str, str | None]] = []
    for line in raw.splitlines():
        fields = line.split("\t")
        status = fields[0]
        if status.startswith("R") and len(fields) == 3:
            pairs.append((fields[2], fields[1]))
        elif status == "A" and len(fields) == 2:
            pairs.append((fields[1], None))
        elif status == "M" and len(fields) == 2:
            pairs.append((fields[1], fields[1]))
    return sorted(pair for pair in pairs if is_scanned(pair[0], prod_only=prod_only))


def read_worktree(path: str) -> str | None:
    try:
        return Path(path).read_bytes().decode("utf-8", errors="replace")
    except OSError:
        return None


def read_at_ref(ref: str, path: str) -> str | None:
    try:
        blob = subprocess.run(
            ["git", "show", f"{ref}:{path}"], check=True, capture_output=True
        ).stdout
    except subprocess.CalledProcessError:
        return None
    return blob.decode("utf-8", errors="replace")


def evaluate(base_ref: str, *, prod_only: bool = False) -> tuple[list[Growth], int]:
    base = resolve_base(base_ref)
    growth: list[Growth] = []
    files = changed_files(base, prod_only=prod_only)
    for path, base_path in files:
        after = count(path, read_worktree(path))
        before = (
            0 if base_path is None else count(base_path, read_at_ref(base, base_path))
        )
        if after > before:
            growth.append(Growth(path, base_path, before, after))
    return growth, len(files)


def inventory(*, prod_only: bool = False) -> list[tuple[str, int]]:
    rows: list[tuple[str, int]] = []
    for path in _git("ls-files").splitlines():
        if is_scanned(path, prod_only=prod_only):
            found = count(path, read_worktree(path))
            if found:
                rows.append((path, found))
    rows.sort(key=lambda row: (-row[1], row[0]))
    return rows


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--base-ref", default=None)
    parser.add_argument("--list", dest="list_all", action="store_true")
    parser.add_argument("--prod-only", action="store_true")
    args = parser.parse_args(argv)

    rows = inventory(prod_only=args.prod_only)
    if args.list_all or not args.base_ref:
        print(
            f"env_access_ratchet: {sum(n for _, n in rows)} raw sites in {len(rows)} files"
        )
        for path, found in rows:
            print(f"  {found:5d} {path}")
        if rows and not args.list_all:
            print("env_access_ratchet: FAIL (ENV-002)", file=sys.stderr)
            return 1
        return 0

    try:
        growth, checked = evaluate(args.base_ref, prod_only=args.prod_only)
    except NoMergeBase:
        print(
            f"env_access_ratchet: no merge base with {args.base_ref}.",
            file=sys.stderr,
        )
        return 0
    if not growth:
        print(f"env_access_ratchet: {checked} changed file(s) checked, no growth.")
        return 0
    print("env_access_ratchet: FAIL (ENV-002, forge-ci/ghd#57)", file=sys.stderr)
    for item in growth:
        print(f"  - {item.describe()}", file=sys.stderr)
    return 1


if __name__ == "__main__":
    sys.exit(main())
