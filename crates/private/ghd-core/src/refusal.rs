//! Why ghd held a call back, in a form a caller can act on.
//!
//! The daemon names the reason in a reply header, the client turns it into a
//! typed error, and the CLI prints it and exits with [`EXIT_CODE`]. ghd refuses
//! a call only before sending it, so repeating the call is always safe.

use crate::governor;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{fmt, io};

/// `EX_TEMPFAIL`: nothing is wrong with the call, only with the moment.
pub const EXIT_CODE: i32 = 75;
pub const HEADER: &str = "x-ghd-refusal";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reason {
    /// GitHub asked for a pause.
    Cooldown,
    /// The bucket is empty, or down to the configured reserve.
    Budget,
    /// Every shared dispatch slot is taken.
    Busy,
}

impl Reason {
    const ALL: [Self; 3] = [Self::Cooldown, Self::Budget, Self::Busy];

    pub fn name(self) -> &'static str {
        match self {
            Self::Cooldown => "github_cooldown",
            Self::Budget => "github_budget_low",
            Self::Busy => "ghd_busy",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused {
    pub reason: Reason,
    /// Epoch second from which a retry can succeed.
    pub until: u64,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

impl Refused {
    /// The refusal behind an error, if it is one rather than a failure.
    pub fn of(error: &io::Error) -> Option<Self> {
        let source = error.get_ref();
        if let Some(refused) = source.and_then(|source| source.downcast_ref::<Self>()) {
            return Some(*refused);
        }
        let (reason, until) = match source.and_then(|source| source.downcast_ref()) {
            Some(governor::Refusal::Cooldown(until)) => (Reason::Cooldown, *until),
            Some(governor::Refusal::Budget(until)) => (Reason::Budget, *until),
            None if error.kind() == io::ErrorKind::WouldBlock => {
                (Reason::Busy, now().saturating_add(1))
            }
            None => return None,
        };
        Some(Self { reason, until })
    }

    pub fn retry_after_seconds(&self) -> u64 {
        self.until.saturating_sub(now()).max(1)
    }

    pub fn header(&self) -> String {
        format!("{} {}", self.reason.name(), self.until)
    }

    pub fn parse(header: &str) -> Option<Self> {
        let (name, until) = header.trim().split_once(' ')?;
        let reason = Reason::ALL
            .into_iter()
            .find(|reason| reason.name() == name)?;
        Some(Self {
            reason,
            until: until.parse().ok()?,
        })
    }

    /// One JSON object, the same shape for every refused command.
    pub fn json(&self) -> String {
        format!(
            "{{\"refused\":true,\"reason\":\"{}\",\"retry_after_seconds\":{}}}",
            self.reason.name(),
            self.retry_after_seconds()
        )
    }
}

impl std::error::Error for Refused {}

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let why = match self.reason {
            Reason::Cooldown => "GitHub asked for a cooldown",
            Reason::Budget => "GitHub budget is used up or reserved",
            Reason::Busy => "shared upstream capacity is busy",
        };
        write!(f, "{why}; retry in {} s", self.retry_after_seconds())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_reason_survives_the_header() {
        for reason in Reason::ALL {
            let refused = Refused { reason, until: 42 };
            assert_eq!(Refused::parse(&refused.header()), Some(refused));
        }
        for bad in ["", "github_cooldown", "github_cooldown x", "other 42"] {
            assert_eq!(Refused::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn only_refusals_are_reported_as_refusals() {
        let budget = io::Error::new(
            io::ErrorKind::WouldBlock,
            governor::Refusal::Budget(u64::MAX),
        );
        assert_eq!(
            Refused::of(&budget).map(|refused| refused.reason),
            Some(Reason::Budget)
        );
        assert_eq!(Refused::of(&io::Error::other("GitHub answered 502")), None);
    }
}
