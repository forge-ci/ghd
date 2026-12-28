//! Typed environment adapter for the low-level `ghd-platform` crate.
//!
//! `ghd-platform` sits below `ghd-core` in the dependency graph and only reads
//! the four host state-directory keys declared in `docs/env.json`.

use std::ffi::OsString;

/// Closed enum of environment variables read by `ghd-platform`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlatformEnvKey {
    /// `GHD_STATE_DIR`: absolute override for per-user ghd state storage.
    GhdStateDir,
    /// `XDG_STATE_HOME`: Linux XDG state directory.
    XdgStateHome,
    /// `HOME`: Unix home directory.
    Home,
    /// `LOCALAPPDATA`: Windows local application data directory.
    LocalAppdata,
}

impl PlatformEnvKey {
    pub const ALL: &'static [Self] = &[
        Self::GhdStateDir,
        Self::XdgStateHome,
        Self::Home,
        Self::LocalAppdata,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::GhdStateDir => "GHD_STATE_DIR",
            Self::XdgStateHome => "XDG_STATE_HOME",
            Self::Home => "HOME",
            Self::LocalAppdata => "LOCALAPPDATA",
        }
    }
}

/// Read an allowlisted platform environment variable as a raw native string.
pub fn get_os(key: PlatformEnvKey) -> Option<OsString> {
    std::env::var_os(key.name())
}

/// Read an allowlisted platform environment variable, ignoring empty values.
pub fn get_os_non_empty(key: PlatformEnvKey) -> Option<OsString> {
    get_os(key).filter(|value| !value.is_empty())
}
