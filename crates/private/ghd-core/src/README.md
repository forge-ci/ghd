# `crates/private/ghd-core/src/`

Everything on the caller's side of the ghd broker v2 daemon. No async
runtime and no TLS live here, so a warm `ghd` invocation costs one
owner-private local-socket round trip (~11 ms measured, cached read).

## Files

| File | What it owns |
|---|---|
| `lib.rs` | Module index and `version_banner()` (`ghd <version> (<os>)`, `<os>` from `std::env::consts::OS`). |
| `proto.rs` | prost messages: `Call { method, path, body }` / `Reply { status, body }` (the wire envelope), `PrViewRequest { owner, repo, number, fields }` and `PrViewResponse { json, source, error }`. Tags are stable — retire with `reserved`, never reuse. |
| `wire.rs` | One length-prefixed (u32 LE) protobuf frame each way per connection: `Call` out, `Reply` back. |
| `service.rs` | `SERVICE = "ghd"`, `VERSION`, `runtime_dir()` (kernal-api's owner-private broker v2 runtime dir), `register()` (best-effort v2 service definition). |
| `client.rs` | `call(method, path, body)`: `kernal_api::broker_v2::connect("ghd", "ghd", VERSION, ..)` (via a bound v2 broker if one exists, else the published identity), one `Call`/`Reply` exchange. Starts the daemon when nothing answers. |
| `cli.rs` | `run(args)` for every subcommand except `daemon`; `parse_pr_view()`, `pr_view_request()`, `owner_repo_from_url()`, `USAGE`. |
| `fields.rs` | `PR_FIELDS` (the 20 `gh pr view --json` scalars ghd answers) and `valid_name()` (safe owner/repo names). |

## How a `ghd pr view` flows through here

1. `cli::parse_pr_view` turns `<n> [-R owner/repo] --json a,b` into a
   `PrViewRequest`. Without `-R`, the repo comes from `git remote
   get-url origin` (`git@`, `https://` and `ssh://` GitHub forms).
2. `cli::pr_view_request` encodes it and `client::call("POST",
   "/v1/pr/view", ...)` sends it.
3. If no daemon answers, `client` takes `ghd-start.lock` in the
   runtime dir, reconnects, else launches `ghd daemon` detached via
   `kernal_api::platform::process::spawn_sync_daemon` (log:
   `ghd-daemon.log` in the runtime dir), and waits up to 5 s for it to
   publish its identity (cold call ~0.24 s measured).
4. The reply is decoded; a non-empty `error` becomes an `io::Error`.
   `GHD_DEBUG` prints the `source` (`fresh`/`revalidated`/`fetched`).

The daemon executable is `$GHD_EXE`, else the current process if it is
`ghd`, else `ghd` on PATH (the Python binding's case).

## Why `fields` lives on the client side

The daemon builds its GraphQL selection only from `PR_FIELDS` and
checks owner/repo with `valid_name`, so this list is also the injection
allowlist. Both crates need it; `ghd-daemon` depends on `ghd-core`, not
the other way round.

## Dependency direction

`ghd-core → kernal-api`. OS access (runtime dir, local socket, identity,
executable lookup, detached spawn) goes only through kernal-api's
`broker_v2` and `platform::*`. Also depends on `anyhow` and `prost`;
never on `ghd-daemon`. No async runtime runs here.

## Testing

Unit tests sit in `#[cfg(test)] mod tests` in `lib.rs`, `wire.rs`,
`cli.rs`, `graphql.rs` and `fields.rs` (`ghd-core:lib` in `ci.toml`).
None touch the network: argument parsing takes an injectable
default-repo function, and framing works on byte buffers.

```bash
soldr cargo test -p ghd-core --locked
```
