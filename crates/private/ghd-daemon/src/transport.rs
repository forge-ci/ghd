//! GitHub transport that survives one hung connection (#81).
//!
//! The pool can hand out a connection on which GitHub never answers. A read
//! gives up sooner than callers do and is sent once more on a new connection.
//! A write is never repeated: GitHub may already have applied it.

use kernal_api::http::{Client, Limits, Method, Request, Response};
use std::io;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Header limit for one read attempt. GitHub ends its own GraphQL queries
/// after 10 s, and two attempts must fit inside a caller's 30 s limit.
const READ_ATTEMPT: Duration = Duration::from_secs(12);

/// A caller that gives up after this long leaves a suspect connection behind.
/// Waits cancel a poll after 8 s, before a read attempt ends by itself.
const STALLED: Duration = Duration::from_secs(5);

/// Whether sending the same request twice is harmless.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Effect {
    Read,
    Write,
}

pub(crate) struct Transport {
    reads: Pool,
    writes: Pool,
    timeouts: AtomicU64,
    recovered: AtomicU64,
}

struct Pool {
    limits: Limits,
    stalled: Duration,
    client: Mutex<Client>,
}

impl Pool {
    fn new(limits: Limits) -> io::Result<Self> {
        Ok(Self {
            limits,
            stalled: STALLED.min(limits.read_timeout / 2),
            client: Mutex::new(Client::new(limits)?),
        })
    }

    fn client(&self) -> Client {
        self.client
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Leave the old connections to requests already using them.
    fn renew(&self) -> io::Result<()> {
        let fresh = Client::new(self.limits)?;
        *self.client.lock().unwrap_or_else(PoisonError::into_inner) = fresh;
        Ok(())
    }
}

impl Transport {
    pub(crate) fn new(limits: Limits) -> io::Result<Self> {
        Self::with_read_attempt(limits, READ_ATTEMPT)
    }

    fn with_read_attempt(limits: Limits, read_attempt: Duration) -> io::Result<Self> {
        Ok(Self {
            reads: Pool::new(Limits {
                read_timeout: read_attempt,
                ..limits
            })?,
            writes: Pool::new(limits)?,
            timeouts: AtomicU64::new(0),
            recovered: AtomicU64::new(0),
        })
    }

    /// Requests GitHub did not answer in time, counting each attempt.
    pub(crate) fn timeouts(&self) -> u64 {
        self.timeouts.load(Ordering::Relaxed)
    }

    /// Reads that succeeded on their second connection.
    pub(crate) fn recovered(&self) -> u64 {
        self.recovered.load(Ordering::Relaxed)
    }

    /// Boxed so callers' nested futures do not grow with this one's type.
    pub(crate) fn send<'a>(
        &'a self,
        effect: Effect,
        method: Method,
        url: &'a str,
        headers: &'a [(&'a str, &'a str)],
        body: &'a [u8],
    ) -> Pin<Box<dyn Future<Output = io::Result<Response>> + Send + 'a>> {
        Box::pin(self.deliver(effect, method, url, headers, body))
    }

    async fn deliver(
        &self,
        effect: Effect,
        method: Method,
        url: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> io::Result<Response> {
        let request = || Request {
            method,
            url,
            headers,
            body,
        };
        let pool = match effect {
            Effect::Read => &self.reads,
            Effect::Write => &self.writes,
        };
        let first = self.attempt(pool, request()).await;
        if effect == Effect::Write || !first.as_ref().is_err_and(timed_out) {
            return first;
        }
        let second = self.attempt(pool, request()).await;
        if second.is_ok() {
            self.recovered.fetch_add(1, Ordering::Relaxed);
        }
        second
    }

    async fn attempt(&self, pool: &Pool, request: Request<'_>) -> io::Result<Response> {
        let mut abandoned = Abandoned {
            transport: self,
            pool,
            sent: Some(Instant::now()),
        };
        let result = pool.client().execute(request).await;
        abandoned.sent = None;
        if result.as_ref().is_err_and(timed_out) {
            self.timeouts.fetch_add(1, Ordering::Relaxed);
            pool.renew()?;
        }
        result
    }
}

/// Replaces the connection when the caller drops a request that got no answer.
struct Abandoned<'a> {
    transport: &'a Transport,
    pool: &'a Pool,
    sent: Option<Instant>,
}

impl Drop for Abandoned<'_> {
    fn drop(&mut self) {
        if self
            .sent
            .is_some_and(|sent| sent.elapsed() >= self.pool.stalled)
        {
            self.transport.timeouts.fetch_add(1, Ordering::Relaxed);
            // The old client still works for the next caller if this fails.
            let _ = self.pool.renew();
        }
    }
}

fn timed_out(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut
}

#[cfg(test)]
#[path = "transport_tests.rs"]
mod tests;
