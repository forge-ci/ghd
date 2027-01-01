//! Typed, request-scoped environment access for `ghd` (forge-ci/ghd#57).
//!
//! Every process-environment read and child-process environment write across
//! the Rust workspace routes through this module using the closed [`EnvKey`]
//! enum (kept in lockstep with `docs/env.json`) rather than raw string keys.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::process::Command;

/// Ownership classification of an environment key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyScope {
    /// Owned by ghd itself (`GHD_*`).
    Owned,
    /// Provided by GitHub CLI, CI, or the host OS.
    External,
}

/// Closed enum of every environment variable read or set by Rust crates in `ghd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EnvKey {
    AllProxy,
    AllProxyLower,
    Appdata,
    CargoBinExeGhd,
    Clicolor,
    ClicolorForce,
    Comspec,
    CurlCaBundle,
    Debug,
    DyldLibraryPath,
    GhAccessibleColors,
    GhColorLabels,
    GhConfigDir,
    GhDebug,
    GhEnterpriseToken,
    GhForceTty,
    GhHost,
    GhMdv2,
    GhNoExtensionUpdateNotifier,
    GhNoUpdateNotifier,
    GhPager,
    GhPromptDisabled,
    GhRepo,
    GhToken,
    GhdCacheDisk,
    GhdCacheMaxBytes,
    GhdCacheMaxEntries,
    GhdCacheSettledMs,
    GhdCacheTtls,
    GhdCallerId,
    GhdCapacityFixture,
    GhdConfig,
    GhdDebug,
    GhdExe,
    GhdFixture,
    GhdFreshMs,
    GhdGhPath,
    GhdIdentityTest,
    GhdIdleExitMs,
    GhdLogArgs,
    GhdManagedGhDir,
    GhdPassthrough,
    GhdRateReserve,
    GhdRealGh,
    GhdRelaying,
    GhdReplyTest,
    GhdSignalTokenFile,
    GhdSignalUrl,
    GhdStateDir,
    GithubEnterpriseToken,
    GithubToken,
    Home,
    HttpProxy,
    HttpProxyLower,
    HttpsProxy,
    HttpsProxyLower,
    Lang,
    LcAll,
    LcCtype,
    LcTime,
    LdLibraryPath,
    LocalAppdata,
    NoColor,
    NoProxy,
    NoProxyLower,
    Pager,
    Path,
    Pathext,
    SslCertDir,
    SslCertFile,
    Systemroot,
    Temp,
    Term,
    Tmp,
    Tmpdir,
    Tz,
    Userprofile,
    Windir,
    XdgCacheHome,
    XdgConfigHome,
    XdgStateHome,
}

impl EnvKey {
    pub const ALL: &'static [Self] = &[
        Self::AllProxy,
        Self::AllProxyLower,
        Self::Appdata,
        Self::CargoBinExeGhd,
        Self::Clicolor,
        Self::ClicolorForce,
        Self::Comspec,
        Self::CurlCaBundle,
        Self::Debug,
        Self::DyldLibraryPath,
        Self::GhAccessibleColors,
        Self::GhColorLabels,
        Self::GhConfigDir,
        Self::GhDebug,
        Self::GhEnterpriseToken,
        Self::GhForceTty,
        Self::GhHost,
        Self::GhMdv2,
        Self::GhNoExtensionUpdateNotifier,
        Self::GhNoUpdateNotifier,
        Self::GhPager,
        Self::GhPromptDisabled,
        Self::GhRepo,
        Self::GhToken,
        Self::GhdCacheDisk,
        Self::GhdCacheMaxBytes,
        Self::GhdCacheMaxEntries,
        Self::GhdCacheSettledMs,
        Self::GhdCacheTtls,
        Self::GhdCallerId,
        Self::GhdCapacityFixture,
        Self::GhdConfig,
        Self::GhdDebug,
        Self::GhdExe,
        Self::GhdFixture,
        Self::GhdFreshMs,
        Self::GhdGhPath,
        Self::GhdIdentityTest,
        Self::GhdIdleExitMs,
        Self::GhdLogArgs,
        Self::GhdManagedGhDir,
        Self::GhdPassthrough,
        Self::GhdRateReserve,
        Self::GhdRealGh,
        Self::GhdRelaying,
        Self::GhdReplyTest,
        Self::GhdSignalTokenFile,
        Self::GhdSignalUrl,
        Self::GhdStateDir,
        Self::GithubEnterpriseToken,
        Self::GithubToken,
        Self::Home,
        Self::HttpProxy,
        Self::HttpProxyLower,
        Self::HttpsProxy,
        Self::HttpsProxyLower,
        Self::Lang,
        Self::LcAll,
        Self::LcCtype,
        Self::LcTime,
        Self::LdLibraryPath,
        Self::LocalAppdata,
        Self::NoColor,
        Self::NoProxy,
        Self::NoProxyLower,
        Self::Pager,
        Self::Path,
        Self::Pathext,
        Self::SslCertDir,
        Self::SslCertFile,
        Self::Systemroot,
        Self::Temp,
        Self::Term,
        Self::Tmp,
        Self::Tmpdir,
        Self::Tz,
        Self::Userprofile,
        Self::Windir,
        Self::XdgCacheHome,
        Self::XdgConfigHome,
        Self::XdgStateHome,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::AllProxy => "ALL_PROXY",
            Self::AllProxyLower => "all_proxy",
            Self::Appdata => "APPDATA",
            Self::CargoBinExeGhd => "CARGO_BIN_EXE_ghd",
            Self::Clicolor => "CLICOLOR",
            Self::ClicolorForce => "CLICOLOR_FORCE",
            Self::Comspec => "COMSPEC",
            Self::CurlCaBundle => "CURL_CA_BUNDLE",
            Self::Debug => "DEBUG",
            Self::DyldLibraryPath => "DYLD_LIBRARY_PATH",
            Self::GhAccessibleColors => "GH_ACCESSIBLE_COLORS",
            Self::GhColorLabels => "GH_COLOR_LABELS",
            Self::GhConfigDir => "GH_CONFIG_DIR",
            Self::GhDebug => "GH_DEBUG",
            Self::GhEnterpriseToken => "GH_ENTERPRISE_TOKEN",
            Self::GhForceTty => "GH_FORCE_TTY",
            Self::GhHost => "GH_HOST",
            Self::GhMdv2 => "GH_MDV2",
            Self::GhNoExtensionUpdateNotifier => "GH_NO_EXTENSION_UPDATE_NOTIFIER",
            Self::GhNoUpdateNotifier => "GH_NO_UPDATE_NOTIFIER",
            Self::GhPager => "GH_PAGER",
            Self::GhPromptDisabled => "GH_PROMPT_DISABLED",
            Self::GhRepo => "GH_REPO",
            Self::GhToken => "GH_TOKEN",
            Self::GhdCacheDisk => "GHD_CACHE_DISK",
            Self::GhdCacheMaxBytes => "GHD_CACHE_MAX_BYTES",
            Self::GhdCacheMaxEntries => "GHD_CACHE_MAX_ENTRIES",
            Self::GhdCacheSettledMs => "GHD_CACHE_SETTLED_MS",
            Self::GhdCacheTtls => "GHD_CACHE_TTLS",
            Self::GhdCallerId => "GHD_CALLER_ID",
            Self::GhdCapacityFixture => "GHD_CAPACITY_FIXTURE",
            Self::GhdConfig => "GHD_CONFIG",
            Self::GhdDebug => "GHD_DEBUG",
            Self::GhdExe => "GHD_EXE",
            Self::GhdFixture => "GHD_FIXTURE",
            Self::GhdFreshMs => "GHD_FRESH_MS",
            Self::GhdGhPath => "GHD_GH_PATH",
            Self::GhdIdentityTest => "GHD_IDENTITY_TEST",
            Self::GhdIdleExitMs => "GHD_IDLE_EXIT_MS",
            Self::GhdLogArgs => "GHD_LOG_ARGS",
            Self::GhdManagedGhDir => "GHD_MANAGED_GH_DIR",
            Self::GhdPassthrough => "GHD_PASSTHROUGH",
            Self::GhdRateReserve => "GHD_RATE_RESERVE",
            Self::GhdRealGh => "GHD_REAL_GH",
            Self::GhdRelaying => "GHD_RELAYING",
            Self::GhdReplyTest => "GHD_REPLY_TEST",
            Self::GhdSignalTokenFile => "GHD_SIGNAL_TOKEN_FILE",
            Self::GhdSignalUrl => "GHD_SIGNAL_URL",
            Self::GhdStateDir => "GHD_STATE_DIR",
            Self::GithubEnterpriseToken => "GITHUB_ENTERPRISE_TOKEN",
            Self::GithubToken => "GITHUB_TOKEN",
            Self::Home => "HOME",
            Self::HttpProxy => "HTTP_PROXY",
            Self::HttpProxyLower => "http_proxy",
            Self::HttpsProxy => "HTTPS_PROXY",
            Self::HttpsProxyLower => "https_proxy",
            Self::Lang => "LANG",
            Self::LcAll => "LC_ALL",
            Self::LcCtype => "LC_CTYPE",
            Self::LcTime => "LC_TIME",
            Self::LdLibraryPath => "LD_LIBRARY_PATH",
            Self::LocalAppdata => "LOCALAPPDATA",
            Self::NoColor => "NO_COLOR",
            Self::NoProxy => "NO_PROXY",
            Self::NoProxyLower => "no_proxy",
            Self::Pager => "PAGER",
            Self::Path => "PATH",
            Self::Pathext => "PATHEXT",
            Self::SslCertDir => "SSL_CERT_DIR",
            Self::SslCertFile => "SSL_CERT_FILE",
            Self::Systemroot => "SYSTEMROOT",
            Self::Temp => "TEMP",
            Self::Term => "TERM",
            Self::Tmp => "TMP",
            Self::Tmpdir => "TMPDIR",
            Self::Tz => "TZ",
            Self::Userprofile => "USERPROFILE",
            Self::Windir => "WINDIR",
            Self::XdgCacheHome => "XDG_CACHE_HOME",
            Self::XdgConfigHome => "XDG_CONFIG_HOME",
            Self::XdgStateHome => "XDG_STATE_HOME",
        }
    }

    pub const fn scope(self) -> KeyScope {
        match self {
            Self::GhdCacheDisk
            | Self::GhdCacheMaxBytes
            | Self::GhdCacheMaxEntries
            | Self::GhdCacheSettledMs
            | Self::GhdCacheTtls
            | Self::GhdCallerId
            | Self::GhdCapacityFixture
            | Self::GhdConfig
            | Self::GhdDebug
            | Self::GhdExe
            | Self::GhdFixture
            | Self::GhdFreshMs
            | Self::GhdGhPath
            | Self::GhdIdentityTest
            | Self::GhdIdleExitMs
            | Self::GhdLogArgs
            | Self::GhdManagedGhDir
            | Self::GhdPassthrough
            | Self::GhdRateReserve
            | Self::GhdRealGh
            | Self::GhdRelaying
            | Self::GhdReplyTest
            | Self::GhdSignalTokenFile
            | Self::GhdSignalUrl
            | Self::GhdStateDir => KeyScope::Owned,
            _ => KeyScope::External,
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|key| key.name() == name)
    }
}

/// Canonical boolean environment flag parser.
///
/// Accepts case-insensitive `"1"`, `"true"`, `"yes"`, `"on"` as `Some(true)`
/// and `"0"`, `"false"`, `"no"`, `"off"` as `Some(false)`. Unset, empty, or
/// invalid values return `None`.
pub fn env_flag(value: Option<&OsStr>) -> Option<bool> {
    let raw = value?.to_str()?.trim();
    if raw.is_empty() {
        return None;
    }
    match raw.to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Read an allowlisted key from the process environment as an `OsString`.
pub fn get_os(key: EnvKey) -> Option<OsString> {
    std::env::var_os(key.name())
}

/// Read an allowlisted key from the process environment as UTF-8.
pub fn get(key: EnvKey) -> Result<String, std::env::VarError> {
    std::env::var(key.name())
}

/// Read an allowlisted key from the process environment as `Option<String>`.
pub fn get_opt(key: EnvKey) -> Option<String> {
    std::env::var(key.name()).ok()
}

/// Read an allowlisted key as a non-empty `OsString`.
pub fn get_os_non_empty(key: EnvKey) -> Option<OsString> {
    get_os(key).filter(|value| !value.is_empty())
}

/// Read an allowlisted key as a non-empty UTF-8 `String`.
pub fn get_non_empty(key: EnvKey) -> Option<String> {
    get_opt(key).filter(|value| !value.is_empty())
}

/// True when the allowlisted key is present in the process environment.
pub fn is_set(key: EnvKey) -> bool {
    get_os(key).is_some()
}

/// True when the allowlisted key is present and non-empty.
pub fn is_non_empty(key: EnvKey) -> bool {
    get_os_non_empty(key).is_some()
}

/// Parse an allowlisted process environment key with [`env_flag`].
pub fn flag(key: EnvKey) -> Option<bool> {
    env_flag(get_os(key).as_deref())
}

/// Parse an allowlisted process environment key with [`env_flag`], falling back to `default`.
pub fn flag_or(key: EnvKey, default: bool) -> bool {
    flag(key).unwrap_or(default)
}

/// Immutable, typed environment snapshot captured from the OS or injected in tests.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    known: BTreeMap<EnvKey, OsString>,
}

impl Snapshot {
    /// Capture the current process environment once.
    pub fn capture() -> Self {
        let windows = crate::platform::host::os_name() == "windows";
        Self::from_pairs_for(std::env::vars_os(), windows)
    }

    /// Construct a snapshot from injected `(key, value)` pairs without touching
    /// global process state.
    pub fn from_pairs<K, V>(pairs: impl IntoIterator<Item = (K, V)>) -> Self
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let windows = crate::platform::host::os_name() == "windows";
        Self::from_pairs_for(pairs, windows)
    }

    /// Construct a snapshot using explicit platform case-sensitivity rules.
    pub fn from_pairs_for<K, V>(pairs: impl IntoIterator<Item = (K, V)>, windows: bool) -> Self
    where
        K: Into<OsString>,
        V: Into<OsString>,
    {
        let mut known = BTreeMap::new();
        for (raw_key, raw_val) in pairs {
            let k: OsString = raw_key.into();
            let v: OsString = raw_val.into();
            if let Some(name) = k.to_str()
                && let Some(&key) = EnvKey::ALL.iter().find(|candidate| {
                    name == candidate.name()
                        || (windows && name.eq_ignore_ascii_case(candidate.name()))
                })
            {
                known.insert(key, v);
            }
        }
        Self { known }
    }

    pub fn get_os(&self, key: EnvKey) -> Option<&OsStr> {
        self.known.get(&key).map(OsString::as_os_str)
    }

    pub fn get_str(&self, key: EnvKey) -> Option<&str> {
        self.get_os(key).and_then(OsStr::to_str)
    }

    pub fn get_non_empty_os(&self, key: EnvKey) -> Option<&OsStr> {
        self.get_os(key).filter(|value| !value.is_empty())
    }

    pub fn get_non_empty_str(&self, key: EnvKey) -> Option<&str> {
        self.get_str(key).filter(|value| !value.is_empty())
    }

    pub fn get_path(&self, key: EnvKey) -> Option<PathBuf> {
        self.get_non_empty_os(key).map(PathBuf::from)
    }

    pub fn is_set(&self, key: EnvKey) -> bool {
        self.get_os(key).is_some()
    }

    pub fn is_non_empty(&self, key: EnvKey) -> bool {
        self.get_non_empty_os(key).is_some()
    }

    pub fn flag(&self, key: EnvKey) -> Option<bool> {
        env_flag(self.get_os(key))
    }

    pub fn flag_or(&self, key: EnvKey, default: bool) -> bool {
        self.flag(key).unwrap_or(default)
    }
}

/// Allowlisted child-process environment overrides.
#[derive(Debug, Default, Clone)]
pub struct ChildEnv {
    set: BTreeMap<EnvKey, OsString>,
    remove: Vec<EnvKey>,
}

impl ChildEnv {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set(mut self, key: EnvKey, value: impl Into<OsString>) -> Self {
        self.remove.retain(|existing| *existing != key);
        self.set.insert(key, value.into());
        self
    }

    pub fn remove(mut self, key: EnvKey) -> Self {
        self.set.remove(&key);
        if !self.remove.contains(&key) {
            self.remove.push(key);
        }
        self
    }

    /// Apply only the allowlisted mutations to a child [`Command`].
    pub fn apply(&self, command: &mut Command) {
        for &key in &self.remove {
            command.env_remove(key.name());
        }
        for (&key, value) in &self.set {
            command.env(key.name(), value);
        }
    }
}

/// Typed extension trait for configuring [`std::process::Command`] environments.
pub trait CommandEnvExt {
    fn env_key(&mut self, key: EnvKey, value: impl AsRef<OsStr>) -> &mut Self;
    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self;
    fn apply_child_env(&mut self, child_env: &ChildEnv) -> &mut Self;
}

impl CommandEnvExt for Command {
    fn env_key(&mut self, key: EnvKey, value: impl AsRef<OsStr>) -> &mut Self {
        self.env(key.name(), value)
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.env_remove(key.name())
    }

    fn apply_child_env(&mut self, child_env: &ChildEnv) -> &mut Self {
        child_env.apply(self);
        self
    }
}

/// Typed extension trait for configuring [`kernal_api::SpawnSpec`] environments.
pub trait SpawnSpecEnvExt {
    fn with_env_key(self, key: EnvKey, value: impl Into<OsString>) -> Self;
    fn with_inherited_env_keys(self, keys: &[EnvKey]) -> Self;
}

impl SpawnSpecEnvExt for kernal_api::SpawnSpec {
    fn with_env_key(self, key: EnvKey, value: impl Into<OsString>) -> Self {
        self.env(key.name(), value.into())
    }

    fn with_inherited_env_keys(mut self, keys: &[EnvKey]) -> Self {
        for &key in keys {
            if let Some(value) = get_os(key) {
                self = self.env(key.name(), value);
            }
        }
        self
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::json::{self, Value};

    #[test]
    fn env_flag_parses_canonical_values_and_rejects_invalid() {
        for truthy in ["1", "true", "TRUE", " yes ", "On"] {
            assert_eq!(env_flag(Some(OsStr::new(truthy))), Some(true), "{truthy:?}");
        }
        for falsy in ["0", "false", "FALSE", " no ", "Off"] {
            assert_eq!(env_flag(Some(OsStr::new(falsy))), Some(false), "{falsy:?}");
        }
        for invalid in ["", "   ", "2", "maybe", "enabled", "yep"] {
            assert_eq!(env_flag(Some(OsStr::new(invalid))), None, "{invalid:?}");
        }
        assert_eq!(env_flag(None), None);
    }

    #[test]
    fn snapshot_handles_unset_empty_and_windows_case_insensitivity() {
        let empty = Snapshot::from_pairs(Vec::<(&str, &str)>::new());
        assert!(!empty.is_set(EnvKey::GhdDebug));
        assert_eq!(empty.flag(EnvKey::GhdDebug), None);
        assert!(!empty.flag_or(EnvKey::GhdDebug, false));
        assert!(empty.get_path(EnvKey::GhdExe).is_none());

        let populated = Snapshot::from_pairs_for(
            [
                ("ghd_debug", "true"),
                ("ghd_exe", ""),
                ("gh_host", "git.example.com"),
            ],
            true,
        );
        assert_eq!(populated.flag(EnvKey::GhdDebug), Some(true));
        assert!(populated.get_path(EnvKey::GhdExe).is_none());
        assert_eq!(populated.get_str(EnvKey::GhHost), Some("git.example.com"));

        let unix = Snapshot::from_pairs_for([("ghd_debug", "true")], false);
        assert!(!unix.is_set(EnvKey::GhdDebug));
    }

    #[test]
    fn child_env_set_and_remove_are_mutually_exclusive() {
        let env = ChildEnv::new()
            .set(EnvKey::GhToken, "secret")
            .remove(EnvKey::GhToken)
            .set(EnvKey::GhdPassthrough, "1");
        assert!(!env.set.contains_key(&EnvKey::GhToken));
        assert!(env.remove.contains(&EnvKey::GhToken));
        assert_eq!(
            env.set.get(&EnvKey::GhdPassthrough),
            Some(&OsString::from("1"))
        );
    }

    #[test]
    fn docs_env_json_contains_every_rust_env_key() {
        // Embedded: CI runs this prebuilt on hosts that have no checkout.
        let bytes = include_bytes!("../../../../docs/env.json");
        let Value::Object(root) = json::parse(bytes).expect("parse docs/env.json") else {
            panic!("docs/env.json root must be an object");
        };
        let Some(Value::Array(entries)) = root.get("keys") else {
            panic!("docs/env.json must contain a keys array");
        };
        let mut by_name = BTreeMap::new();
        for entry in entries {
            let Value::Object(obj) = entry else {
                panic!("docs/env.json key entry must be an object");
            };
            let Some(Value::String(name)) = obj.get("name") else {
                panic!("docs/env.json entry missing string name");
            };
            let Some(Value::String(owner)) = obj.get("owner") else {
                panic!("docs/env.json entry missing string owner");
            };
            assert!(
                by_name.insert(name.clone(), owner.clone()).is_none(),
                "duplicate docs/env.json key {name}"
            );
        }
        for &key in EnvKey::ALL {
            let Some(owner) = by_name.get(key.name()) else {
                panic!(
                    "EnvKey::{key:?} ({}) missing from docs/env.json",
                    key.name()
                );
            };
            let expected_owner = match key.scope() {
                KeyScope::Owned => "ghd",
                KeyScope::External => "foreign",
            };
            assert_eq!(
                owner.as_str(),
                expected_owner,
                "owner mismatch for {}",
                key.name()
            );
            assert_eq!(EnvKey::from_name(key.name()), Some(key));
        }
    }
}
