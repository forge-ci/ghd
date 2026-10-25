# `crates/`

The Rust workspace for `ghd`. Shaped by [zackees/ci.yml#6](https://github.com/zackees/ci.yml/issues/6)
(round 1) around one rule: **one published amalgam, several unpublished
crates that are each compiled and tested exactly once.**

## Layout

```
crates/
├── ghd/                  # PUBLIC: the amalgam. pub use re-exports only.
├── ghd-cli/              # PUBLIC-ish: the `ghd` binary. Bundled into the
│                         # wheel by soldr (bundle-bins).
├── ghd-py/               # PUBLIC-ish: the PyO3 `_native` extension.
└── private/              # publish = false. No [features]. No optional deps.
    ├── ghd-core/         # client side: proto, wire, service, client, cli, fields
    └── ghd-daemon/       # daemon side: server (routes + cache), upstream (GitHub)
```

## Dependency direction (don't break this)

```
ghd-cli ──► ghd[daemon] ──┬──► ghd-core ──► kernal-api
ghd-py  ──► ghd       ────┘
                          └──► ghd-daemon ──► ghd-core   (only with `daemon`)
```

`ghd` is the only crate `ghd-cli` and `ghd-py` depend on — never
`ghd-core`/`ghd-daemon` directly. `ghd` itself carries no logic: it is
`pub use` re-exports gated by one Cargo feature
(`daemon = ["dep:ghd-daemon"]`), so the private crates stay compiled and
unit-tested exactly once regardless of how many public surfaces consume
them. `ghd-cli` enables `daemon` because `ghd daemon` runs the server;
`ghd-py` does not, because Python callers only talk to a running daemon
(the bundled `ghd` binary is what gets spawned).

The split also keeps the hot path cheap: `ghd-core` has no async runtime
and no TLS: it uses only kernal-api's synchronous broker v2 connect and
local-socket IPC, while everything that needs kernal-api's async engine,
HTTP client and JSON lives in `ghd-daemon`.

## Why a public/private split

Without it, every new capability either bloats one crate's API or grows
a second public crate — no controlled way to ship an optional capability
without shipping its compile cost to every consumer. `crates/private/*`
fixes that: each private crate is `publish = false`, declares no
`[features]` of its own, and is wired into the public surface with plain
`dep:` feature gating on the `ghd` amalgam. Adding a capability means
adding a private crate and one line in `ghd`'s `[features]` table —
never a `#[cfg(feature = ...)]` branch inside shared logic.

## No platform code of our own

No Rust crate in this workspace selects on the host. Every OS mechanic
(owner-private local socket / named pipe, broker v2 endpoint naming and
identity, executable lookup, detached daemon spawn) comes from kernal-api
(`broker_v2`, `platform::ipc`, `platform::executable`,
`platform::process`, `daemon_registration_v2`), which owns the only
`cfg_select!`. `ci.toml`'s `[allow] platform-selector = ""` and the
`platform_boundary` Dylint keep it that way. (The former hand-rolled
`ghd-platform` facade crate was deleted.)

## Adding a new crate

1. `soldr cargo new --lib crates/private/<name>` (or the public
   `crates/<name>` if it genuinely needs its own published artifact —
   rare; prefer adding to `ghd`'s feature table instead).
2. Add `<name>` to `members` in the root `Cargo.toml`.
3. Use `version.workspace = true`, `edition.workspace = true`, and the
   other inherited package fields.
4. Private crates: `publish = false`, no `[features]`, no optional
   deps, `[lib] doctest = false`, and at least one real `#[test]`.
5. Add a README.md (this directory's `readme_guard` requires it).
6. Register the crate's test binary in `ci.toml`'s
   `[rust.tests].binaries` — an undeclared test binary is a precheck
   finding (`ci.yml#6` §2 group 7).

## Workspace conventions

- `Cargo.toml` at the repo root owns `version`, `edition`,
  `rust-version`, `license`, `repository`, `homepage`, and
  `[workspace.metadata.soldr] targets` (must match `ci.toml`'s
  `[platforms]`). Member crates inherit the package fields with
  `.workspace = true`.
- Shared deps go in `[workspace.dependencies]` (`kernal-api`, `prost`,
  `pyo3`, `anyhow`); member crates pin with `{ workspace = true }`.
- Toolchain is pinned by `rust-toolchain.toml` at the repo root; do
  not override per-crate.
- Every Rust command goes through `soldr` (`soldr cargo ...`) — never
  bare `cargo`. See `ci/gates/*.py` for the canonical invocations.
