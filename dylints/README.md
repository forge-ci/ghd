# `dylints/`

The repository's Dylint lint libraries. Each subdirectory is its own crate
(and its own Cargo *workspace* — see below), wired into the main
workspace only through `Cargo.toml`'s `[workspace.metadata.dylint]
libraries` table, never through `[workspace] members`.

## Why a separate workspace per library

Dylint lint libraries compile against `rustc_private` — unstable,
internal compiler crates (`rustc_ast`, `rustc_lint`, `rustc_span`, …) only
available on a nightly toolchain with the `rustc-dev` and `llvm-tools`
components. The main workspace is pinned to the same dated nightly
(`rust-toolchain.toml`), so that Clippy and Dylint share compiled
dependencies (forge-ci/soldr#5952). The published crates still declare a
stable MSRV (`rust-version`), and `[workspace.metadata.soldr]
allow_features = []` rejects `#![feature(...)]` in workspace crates.

Each `dylints/<name>/` directory is a **standalone** crate with its own
`[workspace]` table (making it its own workspace root) and its own
`rust-toolchain.toml`. `soldr lint rust --cross-dylint` finds it through
`[workspace.metadata.dylint].libraries` in the main `Cargo.toml`, builds
it, and loads the resulting `cdylib` into the Dylint driver that checks
the main workspace's source.

## Pinning the library's nightly (read before bumping either toolchain)

A Dylint library only loads into a driver built for the **exact** nightly
declared in the library's own `rust-toolchain.toml`.

**Move the root `rust-toolchain.toml`, every
`dylints/*/rust-toolchain.toml` and the `dylint-toolchain:` input in
`.github/workflows/ci.yml` in the same commit.** `tests/test_toolchain.py`
fails when they differ.

## Libraries

| Library | What it bans | Docs |
|---|---|---|
| [`platform_boundary/`](./platform_boundary/README.md) | Host-platform `#[cfg]`/`#[cfg_attr]`/`cfg!`/`cfg_select!` and native platform paths (`std::os::*`, `libc::`, `windows_sys::`) outside `ghd-platform`'s selector file and `platforms/**` trees | its own README |

## Where this runs

The `dylint` job in `.github/workflows/ci.yml` (`ci/dylint.py`) — one
Linux job checks the host target **and** every declared cross target
(`ci.toml`'s `[platforms]`) using this same compiled library, per
[zackees/ci.yml#6](https://github.com/zackees/ci.yml/issues/6) §5. It is
never invoked with bare `cargo`/`cargo-dylint` — always through
`soldr cargo dylint` / `soldr dylint prepare --target` (RUST-002).

## Adding a second library

1. `dylints/<name>/` as its own crate + `[workspace]` (copy
   `platform_boundary/Cargo.toml`'s shape: `crate-type = ["cdylib"]`,
   `dylint_linting`/`dylint_testing` dependencies, `.cargo/config.toml`'s
   `linker = "dylint-link"` rustflags).
2. Add `{ path = "dylints/<name>" }` to the root `Cargo.toml`'s
   `[workspace.metadata.dylint].libraries`.
3. Pin its `rust-toolchain.toml` to the SAME nightly every other library
   here uses (see above) — they all check the same workspace in the same
   driver invocation, so a mismatched nightly among them breaks the whole
   pass, not just the new library.
4. Give it `ui/` tests (`dylint_testing::ui_test`) and unit tests for any
   pure detection logic, mirroring `platform_boundary/`'s split between
   rustc-integration UI tests and plain `#[test]` string-scanning tests.
