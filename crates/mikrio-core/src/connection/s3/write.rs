//! One-shot remote mutations. Leave the durable intent in place if settlement fails.

use std::sync::Arc;
use std::sync::atomic::Ordering;

use tokio::io::AsyncRead;

use super::origin::{Attempt, Origin};
use super::{Error, S3Connection};
use crate::diagnostics::{Diagnostic, Work};
use crate::integrity::{ChecksumType, ExpectedDigests};
use crate::object::{PutRequest, ReadRequest};
use crate::{MutationOutcome, OperationError, OperationFailure};

mod upload;
pub(super) use upload::Upload;

/// Acknowledgment of a PUT, part or completion.
#[derive(Debug)]
pub struct Written {
    pub delivery: Option<(String, super::DeliveryState)>,
    pub etag: String,
    pub version_id: Option<String>,
    pub checksum_type: Option<ChecksumType>,
    pub checksum_crc32: Option<String>,
    pub checksum_crc32c: Option<String>,
    pub checksum_crc64_nvme: Option<String>,
    pub checksum_sha1: Option<String>,
    pub checksum_sha256: Option<String>,
}

/// Origin acknowledgment of a current-object deletion.
#[derive(Debug)]
pub struct Deleted {
    pub version_id: Option<String>,
    pub delete_marker: Option<bool>,
}

impl Error {
    /// Outcome of a failed origin mutation, shared by settlement and callers.
    #[must_use]
    pub fn mutation_outcome(&self) -> MutationOutcome {
        match self {
            Self::Local(error) => error.outcome().unwrap_or(MutationOutcome::NotCommitted),
            Self::Unavailable | Self::InvalidResponse | Self::Service { status: 500.., .. } => {
                MutationOutcome::Unknown
            }
            _ => MutationOutcome::NotCommitted,
        }
    }
}

impl S3Connection {
    /// # Errors
    /// Requires a supported bounded request. Never retries an upload.
    pub async fn put_object(
        &self,
        request: PutRequest,
        body: impl AsyncRead + Send + 'static,
        terminal: impl FnOnce() -> std::io::Result<ExpectedDigests> + Send + 'static,
    ) -> Result<Written, Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;

        if request.tags.is_some() {
            return Err(Error::Unsupported);
        }

        if self.write_mode == super::WriteMode::WriteBack {
            return Box::pin(self.local_put(request, body, terminal)).await;
        }

        self.require_online()?;
        let key = request.key.as_str().to_owned();
        let upload = Upload::new(body, request.content_length, &request.integrity, terminal)?;

        self.mutate(
            Work::PutObject,
            Some(key),
            move |origin, attempt| async move { origin.put(request, upload, attempt).await },
        )
        .await
    }

    /// # Errors
    /// Reports scope, fencing, conditional and origin failures.
    pub async fn delete_object(
        &self,
        request: ReadRequest,
        condition: Option<String>,
    ) -> Result<Deleted, Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;

        if self.write_mode == super::WriteMode::WriteBack {
            return Err(Error::Unsupported);
        }

        let key = request.key.as_str().to_owned();

        self.mutate(
            Work::DeleteObject,
            Some(key.clone()),
            move |origin, attempt| async move { origin.delete(key, condition, attempt).await },
        )
        .await
    }

    pub(super) async fn mutate<T, F, Fut>(
        &self,
        work: Work,
        key: Option<String>,
        send: F,
    ) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(Arc<Origin>, Attempt) -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, Error>> + Send,
    {
        self.require_online()?;
        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();

        let slot = operation.stream_slot().await?;

        let origin = Arc::clone(&self.origin);
        let mut id = [0; 16];
        getrandom::fill(&mut id).map_err(|_| OperationError::new(OperationFailure::IoError))?;

        // The task keeps its operation ticket through settlement even when
        // cancellation drops the calling future during dispatch.
        tokio::spawn(async move {
            let _slot = slot;

            if let Some(target) = key.clone() {
                operation
                    .commit_cache(move |db| db.begin_mutation(&target, id))
                    .await
                    .map_err(OperationError::uncommitted)?;
            }

            let attempt = origin.attempt(false);
            let dispatched = Arc::clone(&attempt.dispatched);
            let result = operation.interrupted(send(origin, attempt)).await;
            let started = dispatched.load(Ordering::Acquire);

            let result = match result {
                Err(error) if started => {
                    Err(Error::Local(error.mutation(MutationOutcome::Unknown)))
                }
                Err(error) => Err(Error::Local(error.uncommitted())),
                Ok(Err(Error::Unavailable)) if !started => Err(Error::BeforeDispatch),
                Ok(result) => result,
            };

            let context = &operation.state.context;

            let outcome = result
                .as_ref()
                .map_or_else(Error::mutation_outcome, |_| MutationOutcome::Committed);

            if outcome == MutationOutcome::Unknown
                && let Some(id) = context.store_id.get()
            {
                context
                    .diagnostics
                    .record(Diagnostic::unknown_outcome(*id, work));
            }

            if let Some(key) = key {
                // A failed local commit cannot undo S3 success. The original
                // intent still prevents reuse by any process.
                if let Err(error) = operation
                    .cache(move |db| db.finish_mutation(&key, id, outcome))
                    .await
                    && let Some(id) = context.store_id.get()
                {
                    context
                        .diagnostics
                        .record(Diagnostic::operation(*id, Work::Metadata, &error));
                }

                context.wake_maintenance.notify_one();
            }

            result
        })
        .await
        .map_err(|_| Error::Unavailable)?
    }
}
