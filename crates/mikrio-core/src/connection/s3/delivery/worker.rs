use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Notify, watch};

use super::super::origin::Origin;
use super::{Error, Operation, POLL_INTERVAL, S3Connection, multipart, proof};
use crate::connection::objects::{contain, native};
use crate::metadata::cache::delivery::{Attempt, MAX_RETRY_MS, Outcome};
use crate::{Guard, GuardMode, GuardTarget, MetadataDatabase, OperationError, OperationFailure};

/// One joinable owner. Dropping the handle requests shutdown.
pub struct DeliveryWorker {
    cancellation: crate::connection::CancelOnDrop,
    finished: watch::Receiver<Option<Result<(), OperationFailure>>>,
}

impl DeliveryWorker {
    /// Stop claiming work and join local settlement. Never drains the queue.
    ///
    /// # Errors
    /// Reports an interrupted worker or failure to persist the final state.
    pub async fn close(&self) -> Result<(), Error> {
        self.cancellation.0.send_replace(true);
        self.wait().await
    }

    /// # Errors
    /// Reports unexpected worker exit to a foreground supervisor.
    pub async fn wait(&self) -> Result<(), Error> {
        let mut finished = self.finished.clone();

        loop {
            if let Some(result) = *finished.borrow_and_update() {
                return result.map_err(|failure| OperationError::new(failure).into());
            }

            finished
                .changed()
                .await
                .map_err(|_| OperationError::new(OperationFailure::IoError))?;
        }
    }
}

async fn guard(operation: &Arc<Operation>, path: PathBuf) -> Result<Option<Guard>, OperationError> {
    let owner = Arc::clone(operation);

    native(move || {
        Ok(owner
            .guards(&path)?
            .try_acquire(GuardTarget::Delivery, GuardMode::Exclusive)?)
    })
    .await
}

pub(super) struct Worker {
    pub operation: Arc<Operation>,
    pub origin: Arc<Origin>,
    pub path: PathBuf,
    wake: Arc<Notify>,
    epoch: i64,
    _guard: Arc<Guard>,
}

impl S3Connection {
    pub(in crate::connection::s3) async fn recover_deliveries(
        &self,
        operation: &Arc<Operation>,
    ) -> Result<(), OperationError> {
        if !operation
            .cache(MetadataDatabase::has_delivery_claim)
            .await?
        {
            return Ok(());
        }

        if let Some(guard) = guard(operation, self.local.info.directory.clone()).await? {
            operation
                .cache(move |db| {
                    let _guard = guard;
                    db.recover_deliveries()
                })
                .await?;
        }

        Ok(())
    }

    /// Acquire the directory worker guard and recover abandoned claims.
    ///
    /// # Errors
    /// Returns `StoreBusy` when another owner holds the guard.
    pub async fn start_delivery(&self) -> Result<DeliveryWorker, Error> {
        self.require_online()?;
        let operation = Arc::new(self.local.admit()?);
        let cancellation = operation.cancel_on_drop();
        let path = self.local.info.directory.clone();

        let guard = guard(&operation, path.clone())
            .await?
            .ok_or_else(|| OperationError::new(OperationFailure::StoreBusy))?;

        let guard = Arc::new(guard);
        let protection = Arc::clone(&guard);

        let epoch = operation
            .commit_cache(move |db| {
                let _guard = protection;
                db.recover_deliveries()
            })
            .await?;

        let worker = Worker {
            operation,
            origin: Arc::clone(&self.origin),
            path,
            wake: Arc::clone(&self.delivery_wake),
            epoch,
            _guard: guard,
        };

        let (sender, finished) = watch::channel(None);

        drop(tokio::spawn(async move {
            let result = contain(worker.run()).await;
            drop(worker);
            sender.send_replace(Some(result.map_err(|error| error.failure())));
        }));

        Ok(DeliveryWorker {
            cancellation,
            finished,
        })
    }
}

impl Worker {
    async fn run(&self) -> Result<(), OperationError> {
        let result = self.operation.interrupted(Box::pin(self.drive())).await;

        // A canceled send may already have reached S3. The metadata queue
        // orders recovery after any outstanding intent or settlement command.
        if self
            .operation
            .cache(MetadataDatabase::has_delivery_claim)
            .await?
        {
            self.operation
                .cache(MetadataDatabase::recover_deliveries)
                .await?;
        }

        result.unwrap_or(Ok(()))
    }

    async fn drive(&self) -> Result<(), OperationError> {
        loop {
            let epoch = self.epoch;

            let next = self
                .operation
                .commit_cache(move |db| db.claim_delivery(epoch))
                .await?;

            let idle = next.is_none();

            if let Some(mut attempt) = next {
                let outcome = self.deliver(&mut attempt).await;
                let claim = attempt.claim;

                self.operation
                    .cache(move |db| db.settle_delivery(claim, outcome))
                    .await?;

                self.operation.state.context.wake_maintenance.notify_one();
            }

            if let Some(cleanup) = self
                .operation
                .cache(MetadataDatabase::delivery_cleanup)
                .await?
            {
                let done = multipart::cleanup(self, &cleanup).await;

                self.operation
                    .cache(move |db| db.finish_delivery_cleanup(epoch, &cleanup.upload_id, done))
                    .await?;
            }

            if idle {
                let _wake = tokio::time::timeout(POLL_INTERVAL, self.wake.notified()).await;
            }
        }
    }

    async fn deliver(&self, attempt: &mut Attempt) -> Outcome {
        let timeout = Duration::from_secs(120 + attempt.length / (128 << 10));

        match tokio::time::timeout(timeout, self.send(attempt)).await {
            Ok(Ok(outcome)) => outcome,
            Ok(Err(error)) => failure(attempt, &error, false),
            Err(_) => Outcome::TimedOut(retry_delay_ms(attempt, None)),
        }
    }

    async fn send(&self, attempt: &mut Attempt) -> Result<Outcome, Error> {
        if attempt.uncertain {
            if let Some(outcome) = proof::reconcile(self, attempt).await? {
                return Ok(outcome);
            }

            let claim = attempt.claim;

            *attempt = self
                .operation
                .commit_cache(move |db| db.conditional_retry(claim))
                .await?;
        }

        if attempt.length <= attempt.part_bytes {
            proof::put(self, attempt).await
        } else {
            multipart::upload(self, attempt).await
        }
    }
}

pub(super) fn failed(code: &'static str, uncertain: bool, retry_ms: Option<i64>) -> Outcome {
    Outcome::Failed {
        code,
        uncertain,
        retry_ms,
        restart_upload: false,
        orphan: false,
    }
}

pub(super) fn retry_delay_ms(attempt: &Attempt, error: Option<&Error>) -> i64 {
    let exponent = attempt
        .claim
        .number
        .saturating_sub(1)
        .saturating_add(attempt.proof_reads)
        .min(9);

    let min_ms = 100;
    let max_ms = u64::from(MAX_RETRY_MS);
    let window_ms = (1_000_u64 << exponent).min(max_ms);
    let random = getrandom::u64().unwrap_or(window_ms - 1);
    let jitter_ms = min_ms + random % (window_ms - min_ms + 1);

    let floor_ms = match error {
        Some(Error::Service {
            retry_after: Some(seconds),
            ..
        }) => seconds.saturating_mul(1_000),
        _ => 0,
    };

    // The local backoff window does not cap a server's Retry-After.
    i64::try_from(jitter_ms.max(floor_ms)).unwrap_or(i64::MAX)
}

pub(super) fn failure(attempt: &Attempt, error: &Error, publication: bool) -> Outcome {
    let (code, ambiguous, retry) = match error {
        Error::Service { status: 412, .. } if publication => {
            // The condition rejected this write. A prior lost reply still needs proof.
            if !attempt.uncertain {
                return Outcome::Conflict;
            }

            ("PreconditionFailed", false, true)
        }
        Error::Service { status: 409, .. } => ("ConditionalRequestConflict", false, true),
        Error::Service {
            status: 401 | 403, ..
        } => ("AccessDenied", false, false),
        Error::Service { status: 429, .. } => ("Throttled", false, true),
        Error::Service {
            status: 503, code, ..
        } if code.as_deref() == Some("SlowDown") => ("SlowDown", false, true),
        Error::Service {
            status: 400, code, ..
        } if code.as_deref() == Some("RequestTimeout") => ("RequestTimeout", publication, true),
        Error::Service {
            status: 408 | 500..,
            ..
        } => ("RemoteUnavailable", publication, true),
        Error::Service {
            status: 200..=299, ..
        } => ("InvalidResponse", publication, true),
        Error::Service { .. } => ("RemoteError", false, false),
        Error::Unavailable => ("ResponseLost", publication, true),
        Error::BeforeDispatch => ("Configuration", false, false),
        Error::InvalidResponse => ("InvalidResponse", publication, publication),
        Error::Local(error) if error.failure() == OperationFailure::StoreBusy => {
            ("StoreBusy", false, true)
        }
        Error::Local(error) => {
            // A failed source can withhold the final frame after dispatch.
            let ambiguous =
                publication && error.outcome() != Some(crate::MutationOutcome::NotCommitted);
            ("LocalIntegrity", ambiguous, false)
        }
        Error::OfflineMiss | Error::Unsupported | Error::CapacityExceeded => {
            ("UnsupportedOperation", false, false)
        }
    };

    let retry_ms = retry.then(|| retry_delay_ms(attempt, Some(error)));
    failed(code, attempt.uncertain || ambiguous, retry_ms)
}
