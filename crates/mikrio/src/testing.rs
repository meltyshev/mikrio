//! Disposable S3 listeners for integration tests on a local filesystem.
//!
//! Enable the `testing` feature and keep the Tokio runtime alive until
//! [`S3Test::close`] completes. Each fixture owns a fresh store and credentials.
//! A `PutObject` rule with [`Action::LoseResponse`] closes the connection after
//! a successful write, before sending the final response. For a selected PUT
//! that returns an error, the service preserves the error and marks the claim
//! as missed.

use std::fmt;
use std::sync::{Arc, Mutex};

use mikrio_core::{FixtureDirectory, StoreId};
use mikrio_http::testing as http;
use tokio::runtime::Handle;
use tokio::sync::{mpsc, watch};

use crate::{CreateBucketInput, Credentials, ListenOptions, Server, Store};

mod events;
mod scenario;
#[cfg(test)]
mod tests;

pub use events::{Event, EventFilter, EventPage, RuleCounts, Verification};
#[doc(hidden)]
pub use http::parse_input;
pub use http::{Action, Delivery, Effect, Failure};
pub use scenario::{Rule, RuleBuilder, Scenario};

/// One isolated store and loopback listener. Clones share a single lifetime.
/// Dropping the last handle requests cleanup. Await close to confirm it.
#[derive(Clone)]
pub struct S3Test {
    fixture_id: String,
    connection: S3Connection,
    controller: http::Controller,
    cleanup: S3TestCleanup,
}

impl S3Test {
    /// Configure an empty fixture without allocating storage or binding a port.
    #[must_use]
    pub fn builder() -> S3TestBuilder {
        S3TestBuilder::default()
    }

    /// Random identifier independent of the store, endpoint and credentials.
    #[must_use]
    pub fn fixture_id(&self) -> &str {
        &self.fixture_id
    }

    /// Copy the SDK settings without extending the fixture's lifetime.
    #[must_use]
    pub fn connection(&self) -> S3Connection {
        self.connection.clone()
    }

    /// Append one expectation without changing earlier registrations.
    ///
    /// # Errors
    /// Rejects duplicate IDs, excess rules and registration during shutdown.
    pub fn arm(&self, rule: Rule) -> Result<(), S3TestError> {
        self.controller
            .arm(rule.0)
            .map_err(|error| self.control_error(error))
    }

    /// Read a page from the last 1024 terminal events.
    ///
    /// # Errors
    /// Reports invalid filters or cursors, eviction gaps and shutdown.
    pub fn events(&self, filter: &EventFilter) -> Result<EventPage, S3TestError> {
        self.controller
            .events(&filter.0)
            .map(EventPage::from)
            .map_err(|error| self.control_error(error))
    }

    /// Check the current rule totals without consuming or closing anything.
    ///
    /// # Errors
    /// Reports active requests, observation failures, unmet rules or shutdown.
    pub fn verify(&self) -> Result<Verification, S3TestError> {
        let snapshot = self
            .controller
            .verify()
            .map_err(|error| self.control_error(error))?;

        Verification::from(snapshot).check(false)
    }

    fn control_error(&self, error: http::Error) -> S3TestError {
        let mut failure = S3TestError::new(
            error.into(),
            "fixture request rejected",
            self.cleanup.closed(),
        );

        if let http::Error::TraceGap(oldest) = error {
            failure.oldest = Some(oldest);
        }

        failure
    }

    /// Stop the listener, verify, close the store and remove its directory.
    /// Concurrent callers share an attempt. Confirmed results are permanent.
    ///
    /// # Errors
    /// Verification failure preserves the final counters. If cleanup is
    /// unconfirmed, call close again to resume it.
    pub async fn close(&self) -> Result<Verification, S3TestError> {
        self.controller.begin_close();
        let result = self.cleanup.wait().await?;

        if let Err(detail) = result.cleanup {
            let mut error = S3TestError::cleanup_failed(detail);
            error.verification = result.verification.map(Box::new);
            return Err(error);
        }

        let verification = result.verification.ok_or_else(|| {
            S3TestError::new(
                S3TestErrorCode::ObservationFailed,
                "fixture closed without final verification",
                true,
            )
        })?;

        verification.check(true)
    }
}

/// Detached settings for a path-style S3 client.
#[derive(Clone)]
pub struct S3Connection {
    endpoint: String,
    region: String,
    credentials: Credentials,
}

impl S3Connection {
    /// Bound loopback origin without a trailing slash.
    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Signing region for this store.
    #[must_use]
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Listener-specific signing credentials.
    #[must_use]
    pub fn credentials(&self) -> &Credentials {
        &self.credentials
    }

    /// Whether the bucket belongs in the request path.
    #[must_use]
    pub const fn path_style(&self) -> bool {
        true
    }
}

impl fmt::Debug for S3Connection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("S3Connection")
            .field("region", &self.region)
            .field("path_style", &self.path_style())
            .finish_non_exhaustive()
    }
}

/// Side-effect-free fixture setup.
#[derive(Default)]
pub struct S3TestBuilder {
    buckets: Option<Vec<String>>,
    rules: Option<Vec<http::Rule>>,
    scenario: Option<Scenario>,
    #[cfg(test)]
    checkpoint: Option<tests::Checkpoint>,
}

impl S3TestBuilder {
    /// Seed a bucket before accepting requests. Up to 64 distinct names are allowed.
    #[must_use]
    pub fn bucket(mut self, name: impl Into<String>) -> Self {
        self.buckets.get_or_insert_default().push(name.into());
        self
    }

    /// Supply initial buckets in iteration order.
    #[must_use]
    pub fn buckets(mut self, names: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.buckets
            .get_or_insert_default()
            .extend(names.into_iter().map(Into::into));

        self
    }

    /// Supply initial expectations in registration order.
    #[must_use]
    pub fn rules(mut self, rules: impl IntoIterator<Item = Rule>) -> Self {
        self.rules
            .get_or_insert_default()
            .extend(rules.into_iter().map(|rule| rule.0));

        self
    }

    /// Use a complete scenario instead of bucket or rule lists.
    #[must_use]
    pub fn scenario(mut self, scenario: Scenario) -> Self {
        self.scenario = Some(scenario);
        self
    }

    /// Validate the complete setup and start on the current Tokio runtime.
    /// Requires I/O and time drivers and a private, local temporary directory.
    ///
    /// # Errors
    /// Rejects invalid scenarios before opening storage.
    /// Reports setup failures after rollback. If rollback fails,
    /// [`S3TestError::cleanup`] retains ownership.
    pub async fn start(self) -> Result<S3Test, S3TestError> {
        let scenario = match self.scenario {
            Some(_) if self.buckets.is_some() || self.rules.is_some() => {
                return Err(S3TestError::invalid(http::Error::InvalidScenario));
            }
            Some(scenario) => scenario.0,
            None => http::Scenario {
                buckets: self.buckets.unwrap_or_default(),
                rules: self.rules.unwrap_or_default(),
            },
        };

        scenario.validate().map_err(S3TestError::invalid)?;
        let controller = http::Controller::default();

        for rule in scenario.rules {
            controller.arm(rule).map_err(S3TestError::invalid)?;
        }

        let buckets = scenario
            .buckets
            .into_iter()
            .map(|name| {
                CreateBucketInput::builder(name)
                    .build()
                    .map_err(|_| S3TestError::invalid(http::Error::InvalidScenario))
            })
            .collect::<Result<_, _>>()?;

        let runtime = Handle::try_current()
            .map_err(|_| S3TestError::open("fixture requires a Tokio runtime"))?;

        // Queue admission needs the time driver before listener validation.
        let _timer = std::panic::catch_unwind(|| tokio::time::sleep(std::time::Duration::ZERO))
            .map_err(|_| S3TestError::open("fixture requires the Tokio time driver"))?;

        // A canceled waiter detaches this task. An undelivered result drops
        // its last cleanup sender, including cancellation after publication.
        let startup = runtime.spawn(async move {
            let fixture_id = StoreId::generate()
                .map_err(|_| S3TestError::open("fixture ID generation failed"))?
                .to_string();

            let directory = FixtureDirectory::create()
                .await
                .map_err(|_| S3TestError::open("private temporary storage unavailable"))?;

            let mut resources = Resources {
                directory,
                store: None,
                server: None,
                controller: controller.clone(),
                verification: None,
                #[cfg(test)]
                checkpoint: self.checkpoint,
            };

            let result = resources.open(buckets).await;
            let cleanup = S3TestCleanup::new(resources);

            match result {
                Ok(connection) => Ok(S3Test {
                    fixture_id,
                    connection,
                    controller,
                    cleanup,
                }),
                Err(setup) => {
                    if let Err(mut error) = cleanup.close().await {
                        error.rollback = Some(Box::new(Rollback { setup, cleanup }));
                        return Err(error);
                    }

                    Err(setup)
                }
            }
        });

        startup
            .await
            .map_err(|_| S3TestError::cleanup_failed("fixture startup task stopped"))?
    }
}

/// Stable fixture failures independent of storage and S3 error codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum S3TestErrorCode {
    /// The scenario is invalid.
    InvalidScenario,
    /// The rule ID has already been registered.
    DuplicateRule,
    /// A filter or cursor is invalid.
    InvalidRequest,
    /// The fixture is shutting down or closed.
    InvalidState,
    /// Events after the supplied cursor have been evicted.
    TraceGap,
    /// At least one request is still in flight.
    Busy,
    /// The server could not reliably observe an attempt.
    ObservationFailed,
    /// The registered expectations were not met.
    UnmetRules,
    /// Setup failed and no cleanup remains.
    OpenFailed,
    /// The owner could not confirm a shutdown or removal step.
    CleanupFailed,
}

impl S3TestErrorCode {
    /// Stable spelling shared with fixture clients.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::InvalidScenario => "InvalidScenario",
            Self::DuplicateRule => "DuplicateRule",
            Self::InvalidRequest => "InvalidRequest",
            Self::InvalidState => "InvalidState",
            Self::TraceGap => "TraceGap",
            Self::Busy => "Busy",
            Self::ObservationFailed => "ObservationFailed",
            Self::UnmetRules => "UnmetRules",
            Self::OpenFailed => "OpenFailed",
            Self::CleanupFailed => "CleanupFailed",
        }
    }
}

impl From<http::Error> for S3TestErrorCode {
    fn from(error: http::Error) -> Self {
        match error {
            http::Error::InvalidScenario => Self::InvalidScenario,
            http::Error::DuplicateRule => Self::DuplicateRule,
            http::Error::InvalidRequest => Self::InvalidRequest,
            http::Error::InvalidState => Self::InvalidState,
            http::Error::TraceGap(_) => Self::TraceGap,
            http::Error::Busy(_) => Self::Busy,
            http::Error::ObservationFailed => Self::ObservationFailed,
            http::Error::UnmetRules => Self::UnmetRules,
        }
    }
}

/// A fixture failure with no paths or signing material in its diagnostics.
pub struct S3TestError {
    code: S3TestErrorCode,
    detail: &'static str,
    closed: bool,
    oldest: Option<u64>,
    verification: Option<Box<Verification>>,
    rollback: Option<Box<Rollback>>,
}

struct Rollback {
    setup: S3TestError,
    cleanup: S3TestCleanup,
}

impl S3TestError {
    fn new(code: S3TestErrorCode, detail: &'static str, closed: bool) -> Self {
        Self {
            code,
            detail,
            closed,
            oldest: None,
            verification: None,
            rollback: None,
        }
    }

    fn invalid(error: http::Error) -> Self {
        Self::new(error.into(), "invalid fixture scenario", true)
    }

    fn open(detail: &'static str) -> Self {
        Self::new(S3TestErrorCode::OpenFailed, detail, true)
    }

    fn cleanup_failed(detail: &'static str) -> Self {
        Self::new(S3TestErrorCode::CleanupFailed, detail, false)
    }

    /// Oldest sequence retained when a cursor fell behind.
    #[must_use]
    pub fn oldest(&self) -> Option<u64> {
        self.oldest
    }

    /// Pending request count on a busy verification.
    #[must_use]
    pub fn in_flight(&self) -> Option<usize> {
        self.verification.as_ref()?.in_flight
    }

    /// Rule totals when verification ran, including on cleanup failure.
    #[must_use]
    pub fn rules(&self) -> Option<&[RuleCounts]> {
        Some(self.verification.as_ref()?.rules())
    }

    /// Verification failure retained independently of cleanup.
    #[must_use]
    pub fn verification_error(&self) -> Option<S3TestErrorCode> {
        self.verification.as_ref()?.error
    }

    /// Original setup failure when rollback still needs a close retry.
    #[must_use]
    pub fn open_error(&self) -> Option<S3TestErrorCode> {
        Some(self.rollback.as_ref()?.setup.code())
    }

    /// Stable failure classification.
    #[must_use]
    pub const fn code(&self) -> S3TestErrorCode {
        self.code
    }

    /// Whether all acquired resources have been released.
    #[must_use]
    pub const fn closed(&self) -> bool {
        self.closed
    }

    /// Close-only owner when startup failed and rollback was incomplete.
    /// The original setup error is available through [`std::error::Error::source`].
    /// For an ordinary close failure, retry on the original fixture.
    #[must_use]
    pub fn cleanup(&self) -> Option<&S3TestCleanup> {
        self.rollback.as_ref().map(|rollback| &rollback.cleanup)
    }
}

impl fmt::Debug for S3TestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("S3TestError")
            .field("code", &self.code)
            .field("detail", &self.detail)
            .field("closed", &self.closed())
            .finish_non_exhaustive()
    }
}

impl fmt::Display for S3TestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}: {}", self.code.as_str(), self.detail)
    }
}

impl std::error::Error for S3TestError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.rollback.as_ref()?.setup)
    }
}

#[derive(Clone)]
struct CloseResult {
    cleanup: Result<(), &'static str>,
    verification: Option<Verification>,
}

type CloseAttempt = watch::Receiver<Option<CloseResult>>;

/// Ownership retained for retry after an incomplete startup rollback.
#[derive(Clone)]
pub struct S3TestCleanup {
    requests: mpsc::Sender<watch::Sender<Option<CloseResult>>>,
    attempt: Arc<Mutex<Option<CloseAttempt>>>,
}

impl S3TestCleanup {
    fn new(mut resources: Resources) -> Self {
        let (requests, mut receiver) = mpsc::channel::<watch::Sender<Option<CloseResult>>>(1);

        drop(tokio::spawn(async move {
            while let Some(reply) = receiver.recv().await {
                let cleanup = resources.close().await;

                reply.send_replace(Some(CloseResult {
                    cleanup,
                    verification: resources.verification.clone(),
                }));

                if cleanup.is_ok() {
                    return;
                }
            }

            // All owners disappeared. Never unlink synchronously from Drop.
            let _fallback = resources.close().await;
        }));

        Self {
            requests,
            attempt: Arc::new(Mutex::new(None)),
        }
    }

    /// Wait for removal, resuming at the first unconfirmed step.
    ///
    /// # Errors
    /// Returns `CleanupFailed` while ownership must be retained for retry.
    pub async fn close(&self) -> Result<(), S3TestError> {
        // A failed start never handed the caller a chance to fulfill its rules.
        // Rollback confirms disposal independently of scenario verification.
        self.wait()
            .await?
            .cleanup
            .map_err(S3TestError::cleanup_failed)
    }

    fn closed(&self) -> bool {
        let Ok(current) = self.attempt.lock() else {
            return false;
        };

        let Some(attempt) = current.as_ref() else {
            return false;
        };

        attempt
            .borrow()
            .as_ref()
            .is_some_and(|result| result.cleanup.is_ok())
    }

    async fn wait(&self) -> Result<CloseResult, S3TestError> {
        let unavailable = || S3TestError::cleanup_failed("fixture cleanup task unavailable");

        let mut attempt = {
            let mut current = self.attempt.lock().map_err(|_| unavailable())?;

            if let Some(attempt) = &*current
                && attempt
                    .borrow()
                    .as_ref()
                    .is_none_or(|result| result.cleanup.is_ok())
            {
                attempt.clone()
            } else {
                let (reply, attempt) = watch::channel(None);
                self.requests.try_send(reply).map_err(|_| unavailable())?;
                *current = Some(attempt.clone());
                attempt
            }
        };

        let result = attempt
            .wait_for(Option::is_some)
            .await
            .map_err(|_| unavailable())?;

        result.clone().ok_or_else(unavailable)
    }
}

struct Resources {
    directory: FixtureDirectory,
    store: Option<Store>,
    server: Option<Server>,
    controller: http::Controller,
    verification: Option<Verification>,
    #[cfg(test)]
    checkpoint: Option<tests::Checkpoint>,
}

impl Resources {
    async fn open(&mut self, buckets: Vec<CreateBucketInput>) -> Result<S3Connection, S3TestError> {
        let connection = self
            .directory
            .open()
            .await
            .map_err(|_| S3TestError::open("fixture store failed to open"))?;

        let store = self.store.insert(Store::from_connection(connection));

        for bucket in buckets {
            store
                .create_bucket(bucket)
                .await
                .map_err(|_| S3TestError::open("initial bucket creation failed"))?;
        }

        #[cfg(test)]
        if let Some(hook) = &mut self.checkpoint {
            hook.arrive(store, tests::Startup::Seeded).await?;
        }

        let server = store
            .start_listener(ListenOptions::default(), Some(self.controller.clone()))
            .await
            .map_err(|_| S3TestError::open("fixture listener failed to start"))?;

        let server = self.server.insert(server);

        #[cfg(test)]
        if let Some(hook) = &mut self.checkpoint {
            hook.arrive(store, tests::Startup::Bound).await?;
        }

        Ok(S3Connection {
            endpoint: server.endpoint().to_owned(),
            region: server.region().to_owned(),
            credentials: server.credentials().clone(),
        })
    }

    async fn close(&mut self) -> Result<(), &'static str> {
        self.controller.begin_close();

        if let Some(server) = &self.server {
            server
                .close()
                .await
                .map_err(|_| "fixture listener failed to close")?;

            self.server = None;
            self.verification = Some(self.controller.finish().into());
        }

        if let Some(store) = &self.store {
            store
                .close()
                .await
                .map_err(|_| "fixture store failed to close")?;

            self.store = None;
        }

        self.directory
            .remove()
            .await
            .map_err(|_| "fixture directory cleanup unconfirmed")
    }
}
