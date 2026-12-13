//! Detached observations contain only controlled labels and bounded facts.

use mikrio_http::testing as http;

use super::{Delivery, Effect, S3TestError, S3TestErrorCode};
use crate::MutationOutcome;

/// Exact filters over terminal events. An empty filter starts at sequence zero.
#[derive(Default)]
pub struct EventFilter(pub(super) http::Filter);

impl EventFilter {
    /// Select an exact operation name, including `Unknown` and `Options`.
    #[must_use]
    pub fn operation(mut self, operation: impl Into<String>) -> Self {
        self.0.operation = Some(operation.into());
        self
    }

    /// Select a bucket.
    #[must_use]
    pub fn bucket(mut self, bucket: impl Into<String>) -> Self {
        self.0.bucket = Some(bucket.into());
        self
    }

    /// Select a decoded key. Requires a bucket.
    #[must_use]
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.0.key = Some(key.into());
        self
    }

    /// Select a synthetic rule ID.
    #[must_use]
    pub fn rule_id(mut self, id: impl Into<String>) -> Self {
        self.0.rule_id = Some(id.into());
        self
    }

    /// Resume after this exclusive sequence cursor.
    #[must_use]
    pub fn after(mut self, after: u64) -> Self {
        self.0.after = after;
        self
    }

    /// Return at most this many matches (1-128, default 64).
    #[must_use]
    pub fn limit(mut self, limit: usize) -> Self {
        self.0.limit = Some(limit);
        self
    }
}

/// One snapshot in terminal sequence order.
#[derive(Debug)]
pub struct EventPage {
    items: Vec<Event>,
    next: u64,
    through: u64,
    dropped: u64,
    in_flight: usize,
}

impl EventPage {
    /// Matching events in ascending sequence order.
    #[must_use]
    pub fn items(&self) -> &[Event] {
        &self.items
    }

    /// Last scanned sequence, including nonmatches.
    #[must_use]
    pub fn next(&self) -> u64 {
        self.next
    }

    /// High-water mark at query time.
    #[must_use]
    pub fn through(&self) -> u64 {
        self.through
    }

    /// Cumulative number of evicted events.
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped
    }

    /// Requests awaiting terminal settlement.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.in_flight
    }
}

impl From<http::Page> for EventPage {
    fn from(page: http::Page) -> Self {
        Self {
            items: page.items.into_iter().map(Event).collect(),
            next: page.next,
            through: page.through,
            dropped: page.dropped,
            in_flight: page.in_flight,
        }
    }
}

/// One immutable server attempt, without its private matching selectors.
#[derive(Debug, Clone)]
pub struct Event(http::Event);

impl Event {
    /// Terminal event sequence, starting at one.
    #[must_use]
    pub fn seq(&self) -> u64 {
        self.0.seq
    }

    /// Admission or rejection order, starting at one.
    #[must_use]
    pub fn attempt(&self) -> u64 {
        self.0.attempt
    }

    /// Service identifier when available.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        self.0.request_id.as_deref()
    }

    /// Resolved operation, Options or Unknown.
    #[must_use]
    pub fn operation(&self) -> &str {
        &self.0.operation
    }

    /// Validated part number when available.
    #[must_use]
    pub fn part_number(&self) -> Option<u32> {
        self.0.part_number
    }

    /// HTTP status selected by the service.
    #[must_use]
    pub fn status(&self) -> Option<u16> {
        self.0.status
    }

    /// Controlled S3 error code when available.
    #[must_use]
    pub fn error_code(&self) -> Option<&str> {
        self.0.error_code.as_deref()
    }

    /// Server-side delivery decision.
    #[must_use]
    pub fn delivery(&self) -> Delivery {
        self.0.delivery
    }

    /// Synthetic ID of the claimed rule.
    #[must_use]
    pub fn rule_id(&self) -> Option<&str> {
        self.0.rule_id.as_deref()
    }

    /// Settlement of the claim, if any.
    #[must_use]
    pub fn effect(&self) -> Option<Effect> {
        self.0.effect
    }

    /// Elapsed monotonic milliseconds, rounded down.
    #[must_use]
    pub fn duration_ms(&self) -> u64 {
        self.0.duration_ms
    }

    /// Actual time spent waiting for a delay rule, rounded down to milliseconds.
    #[must_use]
    pub fn delay_ms(&self) -> Option<u64> {
        self.0.delay_ms
    }

    /// Native mutation evidence. Reads have no outcome.
    #[must_use]
    pub fn outcome(&self) -> Option<MutationOutcome> {
        self.0.outcome.map(|outcome| match outcome {
            http::Outcome::Committed => MutationOutcome::Committed,
            http::Outcome::NotCommitted => MutationOutcome::NotCommitted,
            http::Outcome::Unknown => MutationOutcome::Unknown,
            http::Outcome::Partial => MutationOutcome::Partial,
        })
    }
}

/// Lifetime counters for one rule, independent of event eviction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleCounts(http::Counts);

impl RuleCounts {
    /// Synthetic rule ID.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.0.id
    }

    /// Required applications.
    #[must_use]
    pub fn times(&self) -> u16 {
        self.0.times
    }

    /// Reserved claims, including pending attempts.
    #[must_use]
    pub fn claimed(&self) -> u16 {
        self.0.claimed
    }

    /// Settled applications.
    #[must_use]
    pub fn applied(&self) -> u16 {
        self.0.applied
    }

    /// Settled claims that did not take effect.
    #[must_use]
    pub fn missed(&self) -> u16 {
        self.0.missed
    }
}

/// Detached counters in registration order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verification {
    pub(super) rules: Vec<RuleCounts>,
    pub(super) error: Option<S3TestErrorCode>,
    pub(super) in_flight: Option<usize>,
}

impl Verification {
    /// Rule totals at verification or final shutdown.
    #[must_use]
    pub fn rules(&self) -> &[RuleCounts] {
        &self.rules
    }

    pub(super) fn check(self, closed: bool) -> Result<Self, S3TestError> {
        if let Some(code) = self.error {
            let mut error = S3TestError::new(code, "fixture verification failed", closed);
            error.verification = Some(Box::new(self));
            return Err(error);
        }

        Ok(self)
    }
}

impl From<http::Verification> for Verification {
    fn from(snapshot: http::Verification) -> Self {
        Self {
            rules: snapshot.rules.into_iter().map(RuleCounts).collect(),
            error: snapshot.error.map(S3TestErrorCode::from),
            in_flight: match snapshot.error {
                Some(http::Error::Busy(count)) => Some(count),
                _ => None,
            },
        }
    }
}
