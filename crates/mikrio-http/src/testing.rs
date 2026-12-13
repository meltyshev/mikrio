//! Listener-local scenario control and bounded terminal observations.

mod json;
mod request;
mod response;
mod scenario;

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard};

use mikrio_core::object::{BucketName, ObjectKey};
#[cfg(test)]
use tokio::sync::oneshot;

pub use json::parse_input;
pub(super) use request::{Guard, Record};
pub use scenario::{Action, Failure, Rule, Scenario};

const CAPACITY: usize = 1024;

/// How the server finished a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Offered the response to the transport.
    Response,
    /// Withheld a confirmed success and closed the connection.
    Suppressed,
    /// The request or its response stream ended prematurely.
    Aborted,
}

impl Delivery {
    /// Stable spelling shared by the fixture clients.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Response => "response",
            Self::Suppressed => "suppressed",
            Self::Aborted => "aborted",
        }
    }
}

/// Settlement of a reserved claim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effect {
    /// The selected action took effect.
    Applied,
    /// The claim was consumed without applying the action.
    Missed,
}

impl Effect {
    /// Stable spelling shared by the fixture clients.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applied => "applied",
            Self::Missed => "missed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Committed,
    NotCommitted,
    Partial,
    Unknown,
}

#[derive(Debug, Clone)]
pub struct Event {
    pub seq: u64,
    pub attempt: u64,
    pub request_id: Option<String>,
    pub operation: String,
    pub part_number: Option<u32>,
    pub status: Option<u16>,
    pub error_code: Option<String>,
    pub outcome: Option<Outcome>,
    pub delivery: Delivery,
    pub rule_id: Option<String>,
    pub effect: Option<Effect>,
    pub duration_ms: u64,
    pub delay_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Counts {
    pub id: String,
    pub times: u16,
    pub claimed: u16,
    pub applied: u16,
    pub missed: u16,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidState,
    InvalidRequest,
    InvalidScenario,
    DuplicateRule,
    TraceGap(u64),
    Busy(usize),
    ObservationFailed,
    UnmetRules,
}

#[derive(Debug, Clone)]
pub struct Verification {
    pub rules: Vec<Counts>,
    pub error: Option<Error>,
}

#[derive(Default)]
pub struct Filter {
    pub operation: Option<String>,
    pub bucket: Option<String>,
    pub key: Option<String>,
    pub rule_id: Option<String>,
    pub after: u64,
    pub limit: Option<usize>,
}

#[derive(Debug)]
pub struct Page {
    pub items: Vec<Event>,
    pub next: u64,
    pub through: u64,
    pub dropped: u64,
    pub in_flight: usize,
}

struct Entry {
    event: Event,
    bucket: Option<BucketName>,
    key: Option<ObjectKey>,
}

impl Filter {
    fn valid(&self) -> bool {
        if let Some(name) = self.operation.as_deref()
            && !matches!(name, "Unknown" | "Options")
            && !crate::access::supported(name)
        {
            return false;
        }

        if let Some(bucket) = &self.bucket
            && BucketName::parse(bucket).is_err()
        {
            return false;
        }

        if let Some(key) = &self.key
            && (self.bucket.is_none() || ObjectKey::parse(key).is_err())
        {
            return false;
        }

        self.limit.is_none_or(|limit| (1..=128).contains(&limit))
            && self.rule_id.as_deref().is_none_or(scenario::valid_id)
    }

    fn matches(&self, entry: &Entry) -> bool {
        let bucket = entry.bucket.as_ref().map(BucketName::as_str);
        let key = entry.key.as_ref().map(ObjectKey::as_str);

        self.operation
            .as_ref()
            .is_none_or(|op| *op == entry.event.operation)
            && (self.bucket.is_none() || self.bucket.as_deref() == bucket)
            && (self.key.is_none() || self.key.as_deref() == key)
            && (self.rule_id.is_none() || self.rule_id == entry.event.rule_id)
    }
}

struct Registered {
    rule: Rule,
    counts: Counts,
}

#[derive(Default)]
struct State {
    closing: bool,
    failed: bool,
    in_flight: usize,
    attempts: u64,
    through: u64,
    journal: VecDeque<Entry>,
    rules: Vec<Registered>,
    #[cfg(test)]
    put_output: Option<PutCheckpoint>,
}

#[cfg(test)]
struct PutCheckpoint {
    arrived: oneshot::Sender<()>,
    release: oneshot::Receiver<s3s::S3Result<()>>,
}

impl State {
    fn ready(&self) -> Result<(), Error> {
        if self.closing {
            return Err(Error::InvalidState);
        }

        Ok(())
    }

    fn register(&mut self, rule: Rule) -> Result<(), Error> {
        if self.rules.iter().any(|other| other.rule.id == rule.id) {
            return Err(Error::DuplicateRule);
        }

        if self.rules.len() == scenario::MAX_RULES {
            return Err(Error::InvalidScenario);
        }

        let counts = Counts {
            id: rule.id.clone(),
            times: rule.times,
            claimed: 0,
            applied: 0,
            missed: 0,
        };

        self.rules.push(Registered { rule, counts });
        Ok(())
    }

    fn snapshot(&self) -> Verification {
        let rules: Vec<_> = self.rules.iter().map(|rule| rule.counts.clone()).collect();

        let error = if self.in_flight != 0 {
            Some(Error::Busy(self.in_flight))
        } else if self.failed
            || rules
                .iter()
                .any(|rule| rule.claimed != rule.applied + rule.missed)
        {
            Some(Error::ObservationFailed)
        } else if rules.iter().any(|rule| rule.applied != rule.times) {
            Some(Error::UnmetRules)
        } else {
            None
        };

        Verification { rules, error }
    }
}

#[derive(Clone, Default)]
pub struct Controller {
    state: Arc<Mutex<State>>,
    closing: Arc<tokio::sync::Notify>,
}

impl Controller {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|error| {
            let mut state = error.into_inner();
            state.failed = true;
            state
        })
    }

    /// # Errors
    /// Rejects invalid rules, duplicate IDs, excess rules and registration during shutdown.
    pub fn arm(&self, rule: Rule) -> Result<(), Error> {
        rule.validate()?;

        let mut state = self.state();
        state.ready()?;

        state.register(rule)
    }

    #[cfg(test)]
    pub(crate) fn pause_put_output(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<s3s::S3Result<()>>) {
        let (arrived, observed) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        self.state().put_output = Some(PutCheckpoint { arrived, release });
        (observed, resume)
    }

    /// # Errors
    /// Rejects invalid filters, stale or future cursors and closed fixtures.
    pub fn events(&self, filter: &Filter) -> Result<Page, Error> {
        let valid = filter.valid();
        let state = self.state();
        state.ready()?;

        if !valid || filter.after > state.through {
            return Err(Error::InvalidRequest);
        }

        let dropped = state.journal.front().map_or(0, |entry| entry.event.seq - 1);

        if filter.after < dropped {
            return Err(Error::TraceGap(dropped + 1));
        }

        let mut page = Page {
            items: Vec::new(),
            next: filter.after,
            through: state.through,
            dropped,
            in_flight: state.in_flight,
        };

        for entry in &state.journal {
            if entry.event.seq <= filter.after {
                continue;
            }

            page.next = entry.event.seq;

            if filter.matches(entry) {
                page.items.push(entry.event.clone());

                if page.items.len() == filter.limit.unwrap_or(64) {
                    break;
                }
            }
        }

        Ok(page)
    }

    /// # Errors
    /// Only a live fixture permits intermediate verification.
    pub fn verify(&self) -> Result<Verification, Error> {
        let state = self.state();
        state.ready()?;
        Ok(state.snapshot())
    }

    pub fn begin_close(&self) {
        self.state().closing = true;
        self.closing.notify_waiters();
    }

    /// Called only after the listener has joined all request tasks.
    #[must_use]
    pub fn finish(&self) -> Verification {
        let mut state = self.state();
        let snapshot = state.snapshot();

        if state.in_flight == 0 {
            state.journal.clear();
            state.rules.clear();
        }

        snapshot
    }
}

#[cfg(test)]
mod tests;
