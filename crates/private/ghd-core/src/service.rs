//! ghd's identity on the kernal-api broker v2: one service, named `ghd`,
//! served by the `ghd daemon` process.
//!
//! The daemon registers a v2 service definition (so a bound broker can route
//! `ghd`) and publishes its backend endpoint; clients reach it through
//! `kernal_api::broker_v2::connect`. Everything host-specific (socket vs
//! named pipe, runtime directory, identity file) is decided by kernal-api.

use kernal_api::broker_v2;
use kernal_api::daemon_registration_v2::ServiceDefinitionBuilder;
use std::io;
use std::path::{Path, PathBuf};

/// The broker v2 program and service name.
pub const SERVICE: &str = "ghd";

/// This build's service version: a broker only routes a matching daemon.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Directory holding ghd's start lock and daemon log: the owner-private
/// broker v2 runtime directory.
pub fn runtime_dir() -> io::Result<PathBuf> {
    let dir = broker_v2::runtime_dir();
    kernal_api::platform::ipc::ensure_owner_private_directory(&dir)?;
    Ok(dir)
}

/// Install the v2 service definition naming `exe` as ghd's daemon binary.
pub fn register(exe: &Path) -> io::Result<PathBuf> {
    ServiceDefinitionBuilder::shared_broker(SERVICE, exe.display().to_string())
        .min_version(VERSION)
        .allow_version(VERSION)
        .label("consumer", "ghd")
        .label("repo", "forge-ci/ghd")
        .install()
        .map_err(io::Error::other)
}

pub fn to_io(error: broker_v2::BrokerV2Error) -> io::Error {
    io::Error::other(error)
}
