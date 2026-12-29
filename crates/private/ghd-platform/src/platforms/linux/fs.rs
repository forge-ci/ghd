//! Linux state directory (`$XDG_STATE_HOME` or `~/.local/state`) and
//! mode-0600 atomic writes.

use crate::NormalizedPath;
use crate::platform::env::{self, PlatformEnvKey};
use std::fs;
use std::io::{self, Write};
use std::path::Path;

pub(crate) fn state_base() -> io::Result<NormalizedPath> {
    if let Some(dir) = env::get_os_non_empty(PlatformEnvKey::XdgStateHome) {
        return Ok(NormalizedPath::new(dir));
    }
    let home = env::get_os(PlatformEnvKey::Home)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "HOME is not set"))?;
    Ok(NormalizedPath::new(home).join(".local/state"))
}

pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    // Creation and validation are separate kernel contracts. Existing paths
    // must also satisfy the strict state reader's current-user policy.
    kernal_api::platform::fs::create_dir_all_private(dir)?;
    kernal_api::platform::ipc::ensure_owner_private_directory(dir)?;
    Ok(())
}

pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    // Deliberately shared publication policy across the native adapters;
    // kernel primitives enforce each host's private ownership and permissions.
    let parent = path.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "private state file needs a parent",
        )
    })?;
    let stage = kernal_api::platform::fs::TemporaryDirectory::in_directory(parent, ".ghd-write-")?;
    create_private_dir(stage.path())?;
    let staged = NormalizedPath::new(stage.path()).join("data");
    let mut file = kernal_api::platform::fs::create_private_file(&staged)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&staged, path)?;
    stage.close()
}
