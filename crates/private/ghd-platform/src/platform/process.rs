//! Host-neutral process facade.

use std::io;
use std::process::{Command, ExitStatus};

/// Spawn `command` so it outlives the caller and is not signalled with it.
pub fn spawn_detached(
    command: &mut Command,
    log: &std::fs::File,
) -> io::Result<kernal_api::platform::process::DaemonChild> {
    use kernal_api::platform::process::{DaemonStdio, DaemonStdioSource, SyncEnvironment};
    // The native boundary inherits only these explicit file handles. In
    // particular a Windows daemon must not keep a launcher's capture pipes open.
    kernal_api::spawn_sync_daemon(
        command,
        DaemonStdio {
            stdout: DaemonStdioSource::File(log),
            stderr: DaemonStdioSource::File(log),
        },
        SyncEnvironment::Inherit,
        false,
    )
}

/// Names one running process instance, so a reused PID compares unequal.
///
/// `None` means it has exited, an unreaped zombie included. An error means the
/// host would not say, which is not evidence that the process is gone. Compare
/// keys only for equality, and only between builds of the same ghd version.
pub fn instance_key(pid: u32) -> io::Result<Option<String>> {
    use kernal_api::platform::process::{
        ProcessIdentityCapture, ProcessInspectErrorKind, ProcessLiveness, capture_identity,
    };
    match ProcessLiveness::open(pid) {
        Ok(process) if process.has_exited()? => return Ok(None),
        Ok(_) => {}
        Err(error) if matches!(error.kind, ProcessInspectErrorKind::NotFound) => return Ok(None),
        Err(error) => return Err(error.source),
    }
    match capture_identity(pid) {
        ProcessIdentityCapture::Found(identity) => Ok(Some(format!("{identity:?}"))),
        ProcessIdentityCapture::Exited => Ok(None),
        ProcessIdentityCapture::Unavailable(reason) => Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("process identity unavailable: {reason:?}"),
        )),
        ProcessIdentityCapture::Error(error) => Err(error),
    }
}

/// Preserve native command exit codes, including Unix signal conventions.
pub fn exit_status_code(status: ExitStatus) -> i32 {
    crate::platform_imp::process::exit_status_code(status)
}

/// Convert the bounded runner's native status without confusing Windows codes
/// with Unix's negative signal representation.
pub fn bounded_exit_code(raw: i32) -> io::Result<i32> {
    crate::platform_imp::process::bounded_exit_code(raw)
}
