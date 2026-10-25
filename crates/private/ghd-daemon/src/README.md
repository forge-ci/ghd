# `crates/private/ghd-daemon/src/`

The long-lived side of ghd. Built on kernal-api only (async engine,
HTTP client, JSON, broker v2, local-socket IPC); nothing here names tokio,
reqwest or hyper.

## Files

| File | What it owns |
|---|---|
| `lib.rs` | `pub mod server; pub mod upstream; pub use server::run;` |
| `server.rs` | `run()`, the broker v2 accept loop, routing, the per-PR cache and `/v1/stats`. |
| `upstream.rs` | `Upstream`: REST sentinels, the GraphQL batcher, `Counters`, `build_query()`, `split()`. |

## `server.rs`

- `run()` gets a GitHub token (`GH_TOKEN`, `GITHUB_TOKEN`, else
  `gh auth token`), builds a multi-thread runtime, binds the broker-assigned or
  `broker_v2::backend_endpoint("ghd")` owner-private socket, registers
  the v2 service and publishes its identity; each connection carries
  one `ghd_core::wire` `Call` → `Reply`.
- `route()` serves `GET /v1/health`, `GET /v1/stats`,
  `POST /v1/pr/view` and `POST /v1/graphql`; anything else is 404.
  There is no auth layer: only this user can dial the socket.
- `pr_view()` decodes `PrViewRequest`, validates owner/repo and every
  field against `ghd_core::fields` (400 on failure), takes the PR's
  slot lock, and returns pretty-printed JSON of just the requested
  fields in a `PrViewResponse`. Upstream failures are 502.
- `read()` decides the `source`: `fresh` (validated < 2 s ago),
  `revalidated` (sentinel 304), or `fetched` (GraphQL).

## `upstream.rs`

- `sentinel(path, etag)` — conditional GET with `If-None-Match`;
  returns `(status, etag)` and stores `x-ratelimit-remaining`.
- `pull_request(owner, repo, number, fields)` — joins the open batch
  for that repo or opens one and schedules `flush` after the window
  (50 ms). Waiters get the result over a broadcast channel.
- `build_query()` aliases every PR (`p<n>: pullRequest(number: n)`)
  with its union of fields and adds `rateLimit{cost remaining}`;
  `split()` hands each alias back to its PR.
- Redirects are followed (max 3) because renamed repos answer 301.

## Why per-PR locks plus per-repo batches

The lock collapses identical concurrent reads into one upstream trip;
the batch merges *different* PRs of one repo into one GraphQL query.
Together, ten parallel agents reading five PRs cost five free-or-cheap
sentinels and one query.

## Testing

`upstream.rs` has unit tests for query aliasing and splitting
(`ghd-daemon:lib`). Nothing here is tested against live GitHub.

```bash
soldr cargo test -p ghd-daemon --locked
```
