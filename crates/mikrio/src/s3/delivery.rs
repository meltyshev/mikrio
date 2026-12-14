//! Locally acknowledged handoff and explicit remote settlement.

use mikrio_core::object::{ByteLength, PutRequest};

use super::{DeliveryState, ObjectBody, S3Store, StorageError, Timestamp, s3};
use crate::{BodySource, ChecksumAlgorithm, PutObjectInput, PutObjectInputBuilder};

/// A historical receipt. Confirmation does not imply continued remote existence.
#[derive(Debug)]
pub struct Delivery(s3::Delivery);

impl Delivery {
    /// Application-stable submission identity.
    #[must_use]
    pub fn delivery_id(&self) -> &str {
        &self.0.delivery_id
    }

    /// Bound bucket.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.0.bucket
    }

    /// Exact destination key.
    #[must_use]
    pub fn key(&self) -> &str {
        &self.0.key
    }

    /// State at the time of this observation.
    #[must_use]
    pub const fn state(&self) -> DeliveryState {
        self.0.state
    }

    /// Accepted byte count.
    #[must_use]
    pub const fn content_length(&self) -> u64 {
        self.0.content_length
    }

    /// Lowercase SHA-256 of the entire accepted body.
    #[must_use]
    pub fn sha256(&self) -> &str {
        &self.0.sha256
    }

    /// Logical upload attempts, including interrupted claims.
    #[must_use]
    pub const fn attempts(&self) -> u32 {
        self.0.attempts
    }

    /// Local acceptance time.
    #[must_use]
    pub fn accepted_at(&self) -> Timestamp {
        Timestamp::from_core(self.0.accepted_at)
    }

    /// Last state change.
    #[must_use]
    pub fn updated_at(&self) -> Timestamp {
        Timestamp::from_core(self.0.updated_at)
    }

    /// Whether a retained body is available for reading. Quarantined bytes stay protected.
    #[must_use]
    pub const fn local_available(&self) -> bool {
        self.0.local_available
    }

    /// Next scheduled upload or proof, when automatic progress is enabled.
    #[must_use]
    pub fn next_attempt_at(&self) -> Option<Timestamp> {
        self.0.next_attempt_at.map(Timestamp::from_core)
    }

    /// Redacted reason for the last failure.
    #[must_use]
    pub fn last_error_code(&self) -> Option<&str> {
        self.0.last_error_code.as_deref()
    }

    /// Time remote evidence was committed.
    #[must_use]
    pub fn confirmed_at(&self) -> Option<Timestamp> {
        self.0.confirmed_at.map(Timestamp::from_core)
    }

    /// Proven remote entity tag.
    #[must_use]
    pub fn etag(&self) -> Option<&str> {
        self.0.etag.as_deref()
    }

    /// Proven remote version, when returned.
    #[must_use]
    pub fn version_id(&self) -> Option<&str> {
        self.0.version_id.as_deref()
    }

    /// Whether an owned multipart upload still requires cleanup.
    #[must_use]
    pub const fn cleanup_pending(&self) -> bool {
        self.0.cleanup_pending
    }

    /// Whether an unacknowledged initiation may need lifecycle cleanup.
    #[must_use]
    pub const fn orphan_risk(&self) -> bool {
        self.0.orphan_risk
    }
}

/// The finite set observed by one flush.
#[derive(Debug)]
pub struct DeliverySummary(s3::DeliverySummary);

impl DeliverySummary {
    /// Every captured delivery is confirmed, including an empty set.
    #[must_use]
    pub const fn complete(&self) -> bool {
        self.0.complete
    }

    /// Deliveries open at the initial snapshot.
    #[must_use]
    pub const fn total(&self) -> u64 {
        self.0.total
    }

    /// Confirmed during this observation.
    #[must_use]
    pub const fn confirmed(&self) -> u64 {
        self.0.confirmed
    }

    /// Pending, uploading or scheduled for safe retry.
    #[must_use]
    pub const fn pending(&self) -> u64 {
        self.0.pending
    }

    /// Awaiting reconciliation.
    #[must_use]
    pub const fn uncertain(&self) -> u64 {
        self.0.uncertain
    }

    /// Blocked without unresolved publication.
    #[must_use]
    pub const fn blocked(&self) -> u64 {
        self.0.blocked
    }

    /// Conflicting destination objects.
    #[must_use]
    pub const fn conflicts(&self) -> u64 {
        self.0.conflicts
    }

    /// Discarded during this observation.
    #[must_use]
    pub const fn discarded(&self) -> u64 {
        self.0.discarded
    }

    /// The monotonic deadline expired before completion.
    #[must_use]
    pub const fn timed_out(&self) -> bool {
        self.0.timed_out
    }
}

/// One live page in acceptance order.
#[derive(Debug)]
pub struct ListDeliveriesOutput {
    items: Vec<Delivery>,
    next_continuation_token: Option<String>,
}

impl ListDeliveriesOutput {
    /// Detached receipts.
    #[must_use]
    pub fn items(&self) -> &[Delivery] {
        &self.items
    }

    /// Opaque cursor bound to this directory and the original filters.
    #[must_use]
    pub fn next_continuation_token(&self) -> Option<&str> {
        self.next_continuation_token.as_deref()
    }
}

/// A page of receipt history, optionally filtered by key or state.
#[derive(Debug)]
pub struct ListDeliveriesInput(s3::ListDeliveries);

impl ListDeliveriesInput {
    /// Default to 100 receipts without filters.
    #[must_use]
    pub fn builder() -> ListDeliveriesInputBuilder {
        ListDeliveriesInputBuilder(s3::ListDeliveries {
            key: None,
            state: None,
            max_results: 100,
            continuation_token: None,
        })
    }
}

/// Builder for one receipt page.
#[derive(Debug)]
pub struct ListDeliveriesInputBuilder(s3::ListDeliveries);

impl ListDeliveriesInputBuilder {
    /// Filter by exact destination key.
    #[must_use]
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.0.key = Some(key.into());
        self
    }

    /// Filter by current state.
    #[must_use]
    pub const fn state(mut self, state: DeliveryState) -> Self {
        self.0.state = Some(state);
        self
    }

    /// Limit a page to between 1 and 1,000 receipts.
    #[must_use]
    pub const fn max_results(mut self, limit: u32) -> Self {
        self.0.max_results = limit;
        self
    }

    /// Resume a previous page.
    #[must_use]
    pub fn continuation_token(mut self, token: impl Into<String>) -> Self {
        self.0.continuation_token = Some(token.into());
        self
    }

    /// # Errors
    /// Rejects invalid page sizes or keys.
    pub fn build(self) -> Result<ListDeliveriesInput, StorageError> {
        s3::validate_delivery_list(&self.0).map_err(StorageError::from_operation)?;
        Ok(ListDeliveriesInput(self.0))
    }
}

macro_rules! delivery_input {
    ($input:ident, $builder:ident) => {
        /// Select a single delivery by its stable ID.
        #[derive(Debug, Clone)]
        pub struct $input(String);

        impl $input {
            /// Select one receipt in the current directory.
            #[must_use]
            pub fn builder(delivery_id: impl Into<String>) -> $builder {
                $builder(delivery_id.into())
            }

            /// Exact application-supplied ID.
            #[must_use]
            pub fn delivery_id(&self) -> &str {
                &self.0
            }
        }

        /// Builder for a receipt operation.
        #[derive(Debug, Clone)]
        pub struct $builder(String);

        impl $builder {
            /// # Errors
            /// Rejects malformed or reserved IDs.
            pub fn build(self) -> Result<$input, StorageError> {
                s3::validate_delivery_id(&self.0).map_err(StorageError::from_operation)?;
                Ok($input(self.0))
            }
        }
    };
}

delivery_input!(GetDeliveryInput, GetDeliveryInputBuilder);
delivery_input!(GetDeliveryBodyInput, GetDeliveryBodyInputBuilder);
delivery_input!(RetryDeliveryInput, RetryDeliveryInputBuilder);

/// Explicit abandonment of an exact local body.
#[derive(Debug)]
pub struct DiscardDeliveryInput {
    delivery_id: String,
    sha256: String,
}

impl DiscardDeliveryInput {
    /// Supply the ID and the full lowercase SHA-256 from the receipt.
    #[must_use]
    pub fn builder(
        delivery_id: impl Into<String>,
        sha256: impl Into<String>,
    ) -> DiscardDeliveryInputBuilder {
        DiscardDeliveryInputBuilder(Self {
            delivery_id: delivery_id.into(),
            sha256: sha256.into(),
        })
    }
}

/// Builder for local abandonment.
#[derive(Debug)]
pub struct DiscardDeliveryInputBuilder(DiscardDeliveryInput);

impl DiscardDeliveryInputBuilder {
    /// # Errors
    /// Rejects an invalid ID or digest before I/O.
    pub fn build(self) -> Result<DiscardDeliveryInput, StorageError> {
        s3::validate_delivery_id(&self.0.delivery_id).map_err(StorageError::from_operation)?;
        s3::delivery_digest(&self.0.sha256).map_err(StorageError::from_operation)?;
        Ok(self.0)
    }
}

/// Monotonic time budget for observing a finite set of deliveries.
#[derive(Debug)]
pub struct FlushDeliveriesInput(u64);

impl FlushDeliveriesInput {
    /// Set a positive timeout in milliseconds.
    #[must_use]
    pub const fn builder(timeout_ms: u64) -> FlushDeliveriesInputBuilder {
        FlushDeliveriesInputBuilder(timeout_ms)
    }
}

/// Builder for one flush.
#[derive(Debug)]
pub struct FlushDeliveriesInputBuilder(u64);

impl FlushDeliveriesInputBuilder {
    /// # Errors
    /// Rejects zero or unrepresentable deadlines.
    pub fn build(self) -> Result<FlushDeliveriesInput, StorageError> {
        s3::delivery_deadline(self.0).map_err(StorageError::from_operation)?;
        Ok(FlushDeliveriesInput(self.0))
    }
}

/// An immutable local submission with a required declared byte length.
pub struct EnqueueObjectInput {
    delivery_id: String,
    request: PutRequest,
    body: BodySource,
}

impl EnqueueObjectInput {
    /// Take ownership of an unconsumed source and its application identity.
    #[must_use]
    pub fn builder(
        bucket: impl Into<String>,
        key: impl Into<String>,
        delivery_id: impl Into<String>,
        body: impl Into<BodySource>,
    ) -> EnqueueObjectInputBuilder {
        EnqueueObjectInputBuilder {
            delivery_id: delivery_id.into(),
            object: PutObjectInput::builder(bucket, key, body),
        }
    }

    /// Validate a submission using the same representation and integrity fields as PUT.
    ///
    /// # Errors
    /// Rejects tags, conditions, reserved metadata, invalid IDs and lengths
    /// outside the delivery profile.
    pub fn from_put_builder(
        delivery_id: impl Into<String>,
        object: PutObjectInputBuilder,
    ) -> Result<Self, StorageError> {
        let delivery_id = delivery_id.into();
        let (request, body) = object.build_with_length(ByteLength::new)?.into_core()?;
        s3::validate_enqueue(&delivery_id, &request).map_err(StorageError::from_operation)?;

        Ok(Self {
            delivery_id,
            request,
            body,
        })
    }
}

/// Builder for an explicit local handoff. No body bytes are read during validation.
#[derive(Debug)]
pub struct EnqueueObjectInputBuilder {
    delivery_id: String,
    object: PutObjectInputBuilder,
}

impl EnqueueObjectInputBuilder {
    /// Declare the exact byte length, up to 5 TiB.
    #[must_use]
    pub fn content_length(mut self, value: u64) -> Self {
        self.object = self.object.content_length(value);
        self
    }

    /// Set the expected bucket owner field.
    #[must_use]
    pub fn expected_bucket_owner(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.expected_bucket_owner(value);
        self
    }

    /// Set the content type field.
    #[must_use]
    pub fn content_type(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.content_type(value);
        self
    }

    /// Set the content encoding field.
    #[must_use]
    pub fn content_encoding(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.content_encoding(value);
        self
    }

    /// Set the content disposition field.
    #[must_use]
    pub fn content_disposition(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.content_disposition(value);
        self
    }

    /// Set the content language field.
    #[must_use]
    pub fn content_language(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.content_language(value);
        self
    }

    /// Set the cache control field.
    #[must_use]
    pub fn cache_control(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.cache_control(value);
        self
    }

    /// Set the expires field.
    #[must_use]
    pub fn expires(mut self, value: Timestamp) -> Self {
        self.object = self.object.expires(value);
        self
    }

    /// Set the metadata field.
    #[must_use]
    pub fn metadata(mut self, value: Vec<(String, String)>) -> Self {
        self.object = self.object.metadata(value);
        self
    }

    /// Set the checksum algorithm field.
    #[must_use]
    pub fn checksum_algorithm(mut self, value: ChecksumAlgorithm) -> Self {
        self.object = self.object.checksum_algorithm(value);
        self
    }

    /// Set the content MD5 field.
    #[must_use]
    pub fn content_md5(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.content_md5(value);
        self
    }

    /// Set the checksum CRC32 field.
    #[must_use]
    pub fn checksum_crc32(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.checksum_crc32(value);
        self
    }

    /// Set the checksum CRC32C field.
    #[must_use]
    pub fn checksum_crc32c(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.checksum_crc32c(value);
        self
    }

    /// Set the checksum CRC64NVME field.
    #[must_use]
    pub fn checksum_crc64_nvme(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.checksum_crc64_nvme(value);
        self
    }

    /// Set the checksum SHA-1 field.
    #[must_use]
    pub fn checksum_sha1(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.checksum_sha1(value);
        self
    }

    /// Set the checksum SHA-256 field.
    #[must_use]
    pub fn checksum_sha256(mut self, value: impl Into<String>) -> Self {
        self.object = self.object.checksum_sha256(value);
        self
    }

    /// # Errors
    /// Rejects invalid identity, representation, integrity fields or missing length.
    pub fn build(self) -> Result<EnqueueObjectInput, StorageError> {
        EnqueueObjectInput::from_put_builder(self.delivery_id, self.object)
    }
}

/// Explicit owner of one directory worker. Dropping requests shutdown.
pub struct DeliveryWorker(s3::DeliveryWorker);

impl DeliveryWorker {
    /// Wait for shutdown without requesting it.
    ///
    /// # Errors
    /// Reports unexpected worker exit to a foreground supervisor.
    pub async fn wait(&self) -> Result<(), StorageError> {
        self.0.wait().await.map_err(StorageError::from_s3)
    }

    /// Stop claiming work and join the active operation without flushing.
    ///
    /// # Errors
    /// Reports worker execution and settlement failures.
    pub async fn close(&self) -> Result<(), StorageError> {
        self.0.close().await.map_err(StorageError::from_s3)
    }
}

impl S3Store {
    /// Commit custody locally. Write-back directories also publish a local object.
    ///
    /// # Errors
    /// Reports source, capacity, identity, integrity and local commit failures.
    pub async fn enqueue_object(
        &self,
        input: EnqueueObjectInput,
    ) -> Result<Delivery, StorageError> {
        self.connection
            .enqueue_object(input.delivery_id, input.request, input.body)
            .await
            .map(Delivery)
            .map_err(StorageError::from_s3_write)
    }

    /// Inspect a receipt without contacting S3.
    ///
    /// # Errors
    /// Reports missing receipts and storage failures.
    pub async fn get_delivery(&self, input: GetDeliveryInput) -> Result<Delivery, StorageError> {
        self.connection
            .get_delivery(input.0)
            .await
            .map(Delivery)
            .map_err(StorageError::from_s3)
    }

    /// List local history without contacting S3.
    ///
    /// # Errors
    /// Reports invalid cursors or storage failures.
    pub async fn list_deliveries(
        &self,
        input: ListDeliveriesInput,
    ) -> Result<ListDeliveriesOutput, StorageError> {
        let page = self
            .connection
            .list_deliveries(input.0)
            .await
            .map_err(StorageError::from_s3)?;

        Ok(ListDeliveriesOutput {
            items: page.items.into_iter().map(Delivery).collect(),
            next_continuation_token: page.next_continuation_token,
        })
    }

    /// Open a guarded local cursor, independent of remote visibility.
    ///
    /// # Errors
    /// Reports missing receipts, unavailable bodies or damaged local storage.
    pub async fn get_delivery_body(
        &self,
        input: GetDeliveryBodyInput,
    ) -> Result<ObjectBody, StorageError> {
        let (body, _) = crate::embedding::delivery_body(self, input).await?;
        Ok(body)
    }

    /// Schedule the next safe action. A possible publication always needs proof.
    ///
    /// # Errors
    /// Rejects active, conflicting and terminal receipts.
    pub async fn retry_delivery(
        &self,
        input: RetryDeliveryInput,
    ) -> Result<Delivery, StorageError> {
        self.connection
            .retry_delivery(input.0)
            .await
            .map(Delivery)
            .map_err(StorageError::from_s3_write)
    }

    /// Release local custody without deleting an origin object. This can destroy the last copy.
    ///
    /// # Errors
    /// Rejects a mismatched digest, active claim or unresolved remote effect.
    pub async fn discard_delivery(
        &self,
        input: DiscardDeliveryInput,
    ) -> Result<Delivery, StorageError> {
        self.connection
            .discard_delivery(input.delivery_id, input.sha256)
            .await
            .map(Delivery)
            .map_err(StorageError::from_s3_write)
    }

    /// Start a single directory worker. Open never starts one implicitly.
    ///
    /// # Errors
    /// Reports contention or recovery failure.
    pub async fn start_delivery(&self) -> Result<DeliveryWorker, StorageError> {
        self.connection
            .start_delivery()
            .await
            .map(DeliveryWorker)
            .map_err(StorageError::from_s3)
    }

    /// Observe the deliveries open at the start without initiating work.
    ///
    /// # Errors
    /// Reports cancellation and metadata errors. Timeouts return a summary.
    pub async fn flush_deliveries(
        &self,
        input: FlushDeliveriesInput,
    ) -> Result<DeliverySummary, StorageError> {
        self.connection
            .flush_deliveries(input.0)
            .await
            .map(DeliverySummary)
            .map_err(StorageError::from_s3)
    }
}
