//! `ghd-daemon`: the long-lived side of ghd.
//!
//! - [`server`]: a broker v2 backend serving routes over a per-PR cache (`fresh` →
//!   `revalidated` via a free ETag 304 → `fetched`)
//! - [`upstream`]: GitHub itself: conditional REST sentinels and the
//!   batched, alias-merged GraphQL reader
//!
//! Built on kernal-api only: its async engine, HTTP client, JSON and broker
//! v2 lifecycle. No crate here names tokio, reqwest, hyper or running-process.

pub mod graphql;
pub mod server;
pub mod upstream;

pub use server::run;
