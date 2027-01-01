//! One governed dispatch pool and durable policy per credential identity.

use ghd_core::{
    governor::Refusal,
    governor_ledger::{Ledger, Reservation},
    json_codec::{ObjectWriter, ToJsonValue},
    refusal::Refused,
};
use kernal_api::{
    async_engine::{self, Semaphore, SemaphorePermit},
    json::Value,
};
use std::{
    collections::BTreeMap,
    io,
    sync::{Arc, Mutex},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

kernal_api::task_local! { pub(crate) static CALLER: String = CALLER_STORAGE; }

#[derive(Clone, Copy)]
pub(crate) enum Event {
    Request,
    Hit,
    Http,
    Process,
    Refused,
    Revalidated,
    Uncertain,
    Throttled,
}
#[derive(Clone, Default)]
pub(crate) struct Counts {
    values: [u64; 8],
}
impl Counts {
    fn add(&mut self, event: Event) {
        let value = &mut self.values[event as usize];
        *value = value.saturating_add(1);
    }
}
impl ToJsonValue for Counts {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_u64("requests", self.values[0])
            .field_u64("cache_hits", self.values[1])
            .field_u64("http_dispatches", self.values[2])
            .field_u64("gh_dispatches", self.values[3])
            .field_u64("refused", self.values[4])
            .field_u64("revalidated", self.values[5])
            .field_u64("uncertain", self.values[6])
            .field_u64("throttled", self.values[7])
            .finish()
    }
}

#[derive(Clone, Debug)]
pub(crate) struct GovernorBudgetStats {
    remaining_estimate: u64,
    reset: u64,
}

impl ToJsonValue for GovernorBudgetStats {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_u64("remaining_estimate", self.remaining_estimate)
            .field_u64("reset", self.reset)
            .finish()
    }
}

#[derive(Clone)]
pub(crate) struct GovernorStats {
    totals: Counts,
    callers: BTreeMap<String, Counts>,
    blocked_until: u64,
    budgets: BTreeMap<String, GovernorBudgetStats>,
}

impl ToJsonValue for GovernorStats {
    fn to_json_value(&self) -> Value {
        ObjectWriter::new()
            .field_struct("totals", &self.totals)
            .field_struct_map("callers", &self.callers)
            .field_u64("blocked_until", self.blocked_until)
            .field_struct_map("budgets", &self.budgets)
            .finish()
    }
}

pub(crate) fn caller() -> String {
    CALLER
        .try_with(Clone::clone)
        .unwrap_or_else(|_| "anonymous".into())
}
pub(crate) fn now() -> io::Result<u64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|value| value.as_secs())
        .map_err(io::Error::other)
}

pub(crate) struct Control {
    ledger: Ledger,
    total: Semaphore,
    routine: Semaphore,
    metrics: Mutex<(Counts, BTreeMap<String, Counts>)>,
}

impl Control {
    pub(crate) fn new(identity: &ghd_core::identity::Identity) -> io::Result<Arc<Self>> {
        let reserve = u64::try_from(crate::retention::limit("GHD_RATE_RESERVE", 0)?)
            .map_err(io::Error::other)?;
        Ok(Self::at(
            ghd_core::endpoint::directory(identity)?.join("governor-v1"),
            identity.key().into(),
            reserve,
        ))
    }
    pub(crate) fn at(directory: std::path::PathBuf, identity: String, reserve: u64) -> Arc<Self> {
        Arc::new(Self {
            ledger: Ledger::at(directory, identity, reserve),
            total: Semaphore::new(4),
            routine: Semaphore::new(3),
            metrics: Mutex::new((Counts::default(), BTreeMap::new())),
        })
    }
    pub(crate) fn idle(&self) -> bool {
        self.total.available_permits() == 4
    }
    #[cfg(test)]
    pub(crate) fn available_for_test(&self) -> (usize, usize) {
        (
            self.total.available_permits(),
            self.routine.available_permits(),
        )
    }

    pub(crate) fn event(&self, who: &str, event: Event) {
        if let Ok(mut metrics) = self.metrics.lock() {
            metrics.0.add(event);
            let key = if metrics.1.len() >= 31 && !metrics.1.contains_key(who) {
                "overflow"
            } else {
                who
            };
            metrics.1.entry(key.into()).or_default().add(event);
        }
    }
    pub(crate) fn answer(&self, source: &str) {
        match source {
            "fresh" | "shared" => self.event(&caller(), Event::Hit),
            "revalidated" => self.event(&caller(), Event::Revalidated),
            _ => {}
        }
    }

    #[expect(
        deprecated,
        reason = "semaphore acquires here are already wrapped in async_engine::timeout(1s)"
    )]
    pub(crate) async fn enter(
        self: &Arc<Self>,
        category: &str,
        essential: bool,
        measurement: bool,
        event: Event,
    ) -> io::Result<Dispatch> {
        let result = async {
            let routine = if essential {
                None
            } else {
                Some(
                    async_engine::timeout(Duration::from_secs(1), self.routine.acquire())
                        .await
                        .map_err(|_| busy())?,
                )
            };
            let total = async_engine::timeout(Duration::from_secs(1), self.total.acquire())
                .await
                .map_err(|_| busy())?;
            let deadline = Instant::now() + Duration::from_secs(1);
            loop {
                let ledger = self.ledger.clone();
                let category = category.to_owned();
                let reservation = async_engine::launch_blocking(move || {
                    ledger.reserve(&category, essential, measurement, now()?)
                })
                .await
                .map_err(io::Error::other)?;
                match reservation {
                    Ok(reservation) => {
                        return Ok(Dispatch {
                            control: Arc::clone(self),
                            reservation: Some(reservation),
                            who: caller(),
                            event,
                            evidence: crate::ledger::capture(),
                            started: false,
                            completed: false,
                            _routine: routine,
                            _total: total,
                        });
                    }
                    Err(error)
                        if error.kind() == io::ErrorKind::WouldBlock
                            && !error.get_ref().is_some_and(|source| source.is::<Refusal>())
                            && Instant::now() < deadline =>
                    {
                        async_engine::sleep(Duration::from_millis(5)).await;
                    }
                    Err(error) => return Err(error),
                }
            }
        }
        .await;
        if let Err(error) = &result {
            self.event(&caller(), Event::Refused);
            if let Some(refused) = Refused::of(error) {
                crate::ledger::refused(refused);
            }
        }
        result
    }

    pub(crate) fn stats(&self) -> io::Result<GovernorStats> {
        let metrics = self
            .metrics
            .lock()
            .map_err(|_| io::Error::other("governor metrics poisoned"))?;
        let state = self.ledger.snapshot()?;
        Ok(GovernorStats {
            totals: metrics.0.clone(),
            callers: metrics.1.clone(),
            blocked_until: state.blocked_until,
            budgets: state
                .buckets
                .into_iter()
                .map(|(name, budget)| {
                    (
                        name,
                        GovernorBudgetStats {
                            remaining_estimate: budget.remaining,
                            reset: budget.reset,
                        },
                    )
                })
                .collect(),
        })
    }
}

fn busy() -> io::Error {
    io::Error::new(
        io::ErrorKind::WouldBlock,
        "shared upstream capacity is busy; retry",
    )
}

pub(crate) struct Dispatch {
    control: Arc<Control>,
    reservation: Option<Reservation>,
    who: String,
    event: Event,
    evidence: Option<crate::ledger::Capture>,
    started: bool,
    completed: bool,
    _routine: Option<SemaphorePermit>,
    _total: SemaphorePermit,
}
impl Dispatch {
    fn cancel(mut self) -> io::Result<()> {
        let reservation = self
            .reservation
            .take()
            .ok_or_else(|| io::Error::other("missing governor reservation"))?;
        self.control
            .ledger
            .cancel_before_dispatch(reservation, now()?)?;
        self.completed = true;
        Ok(())
    }

    pub(crate) fn start(&mut self) {
        self.started = true;
        if let Some(evidence) = &self.evidence {
            evidence.dispatched();
        }
        self.control.event(&self.who, self.event);
    }
    pub(crate) fn complete(mut self, status: u16, headers: &str, body: &[u8]) -> io::Result<()> {
        let reservation = self
            .reservation
            .take()
            .ok_or_else(|| io::Error::other("missing governor reservation"))?;
        if self
            .control
            .ledger
            .finish(reservation, status, headers, body, now()?)?
        {
            self.control.event(&self.who, Event::Throttled);
        }
        self.completed = true;
        Ok(())
    }
}
impl Drop for Dispatch {
    fn drop(&mut self) {
        if self.started && !self.completed {
            self.control.event(&self.who, Event::Uncertain);
        }
        // Whoever held this has stopped: a canceled request closed its
        // connection, and a child's owner reaps it first. Freeing the slot is
        // best effort here, because the lease frees it in the end.
        if let Some(reservation) = self.reservation.take() {
            let _ = if self.started {
                self.control.ledger.abandon(reservation)
            } else {
                now().and_then(|now| self.control.ledger.cancel_before_dispatch(reservation, now))
            };
        }
    }
}

pub(crate) async fn complete(
    dispatch: Dispatch,
    status: u16,
    headers: String,
    body: Vec<u8>,
) -> io::Result<Vec<u8>> {
    async_engine::launch_blocking(move || {
        dispatch.complete(status, &headers, &body)?;
        Ok(body)
    })
    .await
    .map_err(io::Error::other)?
}

pub(crate) async fn cancel(dispatch: Dispatch) -> io::Result<()> {
    async_engine::launch_blocking(move || dispatch.cancel())
        .await
        .map_err(io::Error::other)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[expect(
        deprecated,
        reason = "test drives bounded futures on a dedicated test runtime"
    )]
    #[test]
    fn lost_requests_leave_every_slot_free_and_start_no_cooldown() {
        let directory =
            std::env::temp_dir().join(format!("ghd-lost-request-{}", std::process::id()));
        assert!(!directory.exists(), "test owns a fresh directory");
        let control = Control::at(directory.clone(), "lost-fixture".into(), 0);
        let runtime = async_engine::RuntimeBuilder::multi_thread()
            .enable_all()
            .build()
            .expect("runtime");
        let results: Vec<_> = runtime.run(async {
            let mut results = Vec::new();
            for started in [true, false, true, false, true, false] {
                let dispatch = control.enter("core", false, false, Event::Http).await;
                results.push(dispatch.map(|mut dispatch| {
                    if started {
                        dispatch.start();
                    }
                }));
            }
            results
        });
        let blocked = control.stats().expect("stats").blocked_until;
        std::fs::remove_dir_all(directory).expect("clean fixture");
        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(blocked, 0);
    }
}
