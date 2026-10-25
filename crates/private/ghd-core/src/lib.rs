//! `ghd-core`: everything on the caller's side of the broker v2 daemon.
//!
//! - [`proto`]: the protobuf messages carried between client and daemon
//! - [`wire`]: their length-prefixed framing on a backend connection
//! - [`service`]: ghd's broker v2 service name, version and registration
//! - [`client`]: one blocking call through kernal-api's broker v2, starting
//!   the daemon if needed
//! - [`cli`]: the gh-compatible command surface (`ghd pr view`, `ghd stats`)
//! - [`fields`]: the `gh pr view --json` fields ghd can answer
//! - [`graphql`]: `ghd api graphql`, gh's `-f`/`-F` argument shape
//!
//! No async runtime and no TLS run here, so a warm `ghd` invocation costs
//! one local-socket round trip. The daemon itself is `ghd-daemon`.
//!
//! Reaches the OS only through kernal-api (`broker_v2`, `platform::*`); this
//! workspace has no platform bindings of its own.

pub mod cli;
pub mod client;
pub mod fields;
pub mod graphql;
pub mod proto;
pub mod service;
pub mod wire;

/// `ghd <version> (<os>)`, printed by `ghd --version`.
pub fn version_banner() -> String {
    format!(
        "ghd {} ({})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_banner_contains_the_crate_version() {
        assert!(version_banner().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn version_banner_contains_a_known_host_os() {
        let banner = version_banner();
        assert!(
            ["windows", "linux", "macos"]
                .iter()
                .any(|os| banner.contains(os)),
            "banner {banner:?} did not name a known host OS",
        );
    }
}
