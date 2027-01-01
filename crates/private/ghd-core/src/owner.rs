//! Names the process behind a durable record, so a dead one can be released.

use crate::platform;
use prost::Message;

/// Process keys are comparable only within one build's native encoding.
const BUILD: &str = env!("CARGO_PKG_VERSION");

#[derive(Clone, PartialEq, Message)]
pub(crate) struct Process {
    #[prost(uint32, tag = "1")]
    pid: u32,
    #[prost(string, tag = "2")]
    key: String,
    #[prost(string, tag = "3")]
    build: String,
}

/// Whether the host could tell, and if so whether the process is gone.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Liveness {
    Running,
    Exited,
    Unknown,
}

fn digest(key: &str) -> String {
    let mut digest = kernal_api::hash::blake3_bytes(key.as_bytes()).to_hex();
    digest.truncate(16);
    digest
}

impl Process {
    pub(crate) fn pid(&self) -> u32 {
        self.pid
    }

    pub(crate) fn capture(pid: u32) -> Self {
        let key = match platform::process::instance_key(pid) {
            Ok(Some(key)) => digest(&key),
            // Unidentified: the PID alone cannot prove a later exit.
            Ok(None) | Err(_) => String::new(),
        };
        Self {
            pid,
            key,
            build: BUILD.into(),
        }
    }

    pub(crate) fn liveness(&self) -> Liveness {
        match platform::process::instance_key(self.pid) {
            Ok(None) => Liveness::Exited,
            Ok(Some(key)) if self.build == BUILD && !self.key.is_empty() => {
                if digest(&key) == self.key {
                    Liveness::Running
                } else {
                    Liveness::Exited
                }
            }
            Ok(Some(_)) | Err(_) => Liveness::Unknown,
        }
    }

    /// The recorded PID now belongs to some other process.
    #[cfg(test)]
    pub(crate) fn replaced_for_test(&mut self) {
        self.key = digest("another process that had this PID");
    }
}
