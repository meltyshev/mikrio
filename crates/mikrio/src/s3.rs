//! Bound access to one existing regional S3 bucket.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use mikrio_core::s3::{self, Error, S3Connection};

use crate::{
    ChecksumType, ErrorCause, ErrorCode, GetObjectInput, HeadBucketInput, HeadBucketOutput,
    HeadObjectInput, ListObjectsV2Input, ListObjectsV2Output, ObjectBody, StorageError, Timestamp,
};

mod cache;
mod delivery;

pub use cache::*;
pub use delivery::*;
pub use mikrio_core::s3::{DeliveryState, Freshness, WriteMode};

/// Settings for a private directory bound to one bucket, region and account.
#[derive(Clone, Debug)]
pub struct S3OpenOptions(pub(crate) s3::Options);

impl S3OpenOptions {
    /// Select a persistent directory. Supply the bucket, region and owner before open.
    #[must_use]
    pub fn new(directory: impl AsRef<Path>) -> Self {
        Self(s3::Options {
            directory: directory.as_ref().to_owned(),
            bucket: String::new(),
            region: String::new(),
            expected_bucket_owner: String::new(),
            profile: None,
            freshness: None,
            write_mode: WriteMode::WriteThrough,
            offline: false,
            ttl_seconds: None,
            capacity_bytes: None,
            min_free_bytes: None,
            create_if_missing: None,
        })
    }

    /// Select an existing general purpose S3 bucket.
    #[must_use]
    pub fn bucket(mut self, value: impl Into<String>) -> Self {
        self.0.bucket = value.into();
        self
    }

    /// Select the AWS region used for requests and signing.
    #[must_use]
    pub fn region(mut self, value: impl Into<String>) -> Self {
        self.0.region = value.into();
        self
    }

    /// Require this twelve-digit account on every request.
    #[must_use]
    pub fn expected_bucket_owner(mut self, value: impl Into<String>) -> Self {
        self.0.expected_bucket_owner = value.into();
        self
    }

    /// Select the directory's acknowledgment contract. Reopens must match.
    #[must_use]
    pub const fn write_mode(mut self, mode: WriteMode) -> Self {
        self.0.write_mode = mode;
        self
    }

    /// Use only locally retained data in an existing directory. No worker can start.
    #[must_use]
    pub const fn offline(mut self, value: bool) -> Self {
        self.0.offline = value;
        self
    }

    /// Choose when previously verified bytes may be reused without contacting S3.
    #[must_use]
    pub const fn freshness(mut self, freshness: Freshness) -> Self {
        self.0.freshness = Some(freshness);
        self
    }

    /// Set a positive lifetime for `Freshness::Ttl` only. Hits do not renew it.
    #[must_use]
    pub const fn ttl_seconds(mut self, seconds: u64) -> Self {
        self.0.ttl_seconds = Some(seconds);
        self
    }

    /// Select an AWS credential profile for this connection only.
    #[must_use]
    pub fn profile(mut self, value: impl Into<String>) -> Self {
        self.0.profile = Some(value.into());
        self
    }

    /// Set a positive payload budget. New directories default to 1 GiB.
    #[must_use]
    pub const fn capacity_bytes(mut self, value: u64) -> Self {
        self.0.capacity_bytes = Some(value);
        self
    }

    /// Set the free space floor. The creation default is 5% of the volume, capped at 1 GiB.
    #[must_use]
    pub const fn min_free_bytes(mut self, value: u64) -> Self {
        self.0.min_free_bytes = Some(value);
        self
    }

    /// Permit creation of a missing directory, enabled by default online.
    #[must_use]
    pub const fn create_if_missing(mut self, value: bool) -> Self {
        self.0.create_if_missing = Some(value);
        self
    }

    /// Validate all options without accessing the directory or credentials.
    ///
    /// # Errors
    /// Returns `InvalidArgument` for missing or invalid settings.
    pub fn validate(&self) -> Result<(), StorageError> {
        self.0
            .validate()
            .map_err(|error| StorageError::from_core(error.into()))
    }
}

/// Detached S3 directory identity and effective limits, available after close.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct S3StoreInfo {
    store_id: String,
    format_version: u32,
    directory: PathBuf,
    region: String,
    bucket: String,
    expected_bucket_owner: String,
    capacity_bytes: u64,
    min_free_bytes: u64,
    freshness: Freshness,
    write_mode: WriteMode,
    offline: bool,
    ttl_seconds: Option<u64>,
}

impl S3StoreInfo {
    /// Stable directory identity.
    #[must_use]
    pub fn store_id(&self) -> &str {
        &self.store_id
    }

    /// Operational schema version.
    #[must_use]
    pub const fn format_version(&self) -> u32 {
        self.format_version
    }

    /// Resolved directory.
    #[must_use]
    pub fn directory(&self) -> &Path {
        &self.directory
    }

    /// Bound AWS region.
    #[must_use]
    pub fn region(&self) -> &str {
        &self.region
    }

    /// Bound bucket name.
    #[must_use]
    pub fn bucket(&self) -> &str {
        &self.bucket
    }

    /// Required AWS account assertion.
    #[must_use]
    pub fn expected_bucket_owner(&self) -> &str {
        &self.expected_bucket_owner
    }

    /// Effective payload budget.
    #[must_use]
    pub const fn capacity_bytes(&self) -> u64 {
        self.capacity_bytes
    }

    /// Effective free space floor.
    #[must_use]
    pub const fn min_free_bytes(&self) -> u64 {
        self.min_free_bytes
    }

    /// The acknowledgment contract bound to this directory.
    #[must_use]
    pub const fn write_mode(&self) -> WriteMode {
        self.write_mode
    }

    /// Whether this open selects only local data.
    #[must_use]
    pub const fn offline(&self) -> bool {
        self.offline
    }

    /// Trust policy for this connection.
    #[must_use]
    pub const fn freshness(&self) -> Freshness {
        self.freshness
    }

    /// Lifetime of successful validations for the TTL policy.
    #[must_use]
    pub const fn ttl_seconds(&self) -> Option<u64> {
        self.ttl_seconds
    }
}

/// An S3 connection. Clones share close and cancellation.
///
/// Use a dedicated directory and the twelve-digit account ID of the bucket owner.
/// Opening is local. The default mode writes through to S3 and validates reads
/// at the origin. Write-back accepts create-only submissions locally. Read the
/// delivery receipt before relying on visibility outside this directory.
///
/// ```no_run
/// use mikrio::{S3OpenOptions, S3Store, StorageError};
///
/// # async fn example() -> Result<(), StorageError> {
/// let options = S3OpenOptions::new("./photos-data")
///     .bucket("field-photos")
///     .region("eu-west-1")
///     .expected_bucket_owner("123456789012");
///
/// let store = S3Store::open(options).await?;
/// let stats = store.get_cache_stats().await;
/// store.close().await?;
/// println!("{}", stats?.resident_bytes());
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct S3Store {
    pub(crate) connection: S3Connection,
    info: Arc<S3StoreInfo>,
}

/// Remote deletion facts. Versioned buckets can create a delete marker.
#[derive(Debug)]
pub struct S3DeleteObjectOutput(s3::Deleted);

impl S3DeleteObjectOutput {
    /// Version returned by the service.
    #[must_use]
    pub fn version_id(&self) -> Option<&str> {
        self.0.version_id.as_deref()
    }

    /// Delete-marker status, when reported.
    #[must_use]
    pub const fn delete_marker(&self) -> Option<bool> {
        self.0.delete_marker
    }
}

impl S3Store {
    /// Open locally without requesting credentials or contacting S3.
    ///
    /// # Errors
    /// Reports invalid settings, other store kinds, binding conflicts, busy
    /// limit changes and budgets below the currently charged bytes.
    pub async fn open(options: S3OpenOptions) -> Result<Self, StorageError> {
        let freshness = options.0.freshness.unwrap_or_default();
        let write_mode = options.0.write_mode;
        let offline = options.0.offline;
        let ttl_seconds = options.0.ttl_seconds;
        let bucket = options.0.bucket.clone();
        let expected_bucket_owner = options.0.expected_bucket_owner.clone();

        let connection = S3Connection::open(options.0)
            .await
            .map_err(StorageError::from_core)?;

        let facts = connection.info();

        let info = Arc::new(S3StoreInfo {
            store_id: facts.record.store_id.to_string(),
            format_version: facts.record.format_version,
            directory: facts.directory.clone(),
            region: facts.record.region.clone(),
            bucket,
            expected_bucket_owner,
            capacity_bytes: connection.capacity_bytes(),
            min_free_bytes: connection.min_free_bytes(),
            freshness,
            write_mode,
            offline,
            ttl_seconds,
        });

        Ok(Self { connection, info })
    }

    /// Inspect the local binding even after close.
    #[must_use]
    pub fn info(&self) -> &S3StoreInfo {
        &self.info
    }

    /// Fence new work, close bodies and join native operations.
    ///
    /// # Errors
    /// A failed close retains ownership and can be retried.
    pub async fn close(&self) -> Result<(), StorageError> {
        self.connection
            .close()
            .await
            .map_err(StorageError::from_core)
    }

    /// Check the bound bucket and return its verified region.
    ///
    /// # Errors
    /// Reports scope, connection and origin failures.
    pub async fn head_bucket(
        &self,
        input: HeadBucketInput,
    ) -> Result<HeadBucketOutput, StorageError> {
        let bucket_region = self
            .connection
            .head_bucket(input.bucket(), input.expected_bucket_owner())
            .await
            .map_err(StorageError::from_s3)?;

        Ok(HeadBucketOutput { bucket_region })
    }

    /// List one page of the selected view. Keep continuation tokens within that view.
    /// Online write-back pages require an authorized origin list. Offline pages
    /// contain only locally readable keys.
    ///
    /// # Errors
    /// Reports scope, connection, pagination and origin failures.
    pub async fn list_objects_v2(
        &self,
        input: ListObjectsV2Input,
    ) -> Result<ListObjectsV2Output, StorageError> {
        self.connection
            .list_objects_v2(input.into_core())
            .await
            .map(ListObjectsV2Output::from_core)
            .map_err(StorageError::from_s3)
    }

    /// Read metadata from the selected view without filling the cache.
    ///
    /// # Errors
    /// Reports scope, unsupported options, condition and origin failures.
    pub async fn head_object(
        &self,
        input: HeadObjectInput,
    ) -> Result<S3HeadObjectOutput, StorageError> {
        let checksums = input.0.checksum_mode.is_some();

        let details = self
            .connection
            .head_object(input.0.into_core(), checksums)
            .await
            .map_err(StorageError::from_s3)?;

        Ok(S3HeadObjectOutput { details })
    }

    /// Select a complete response or one exact range. A retained response
    /// follows the configured trust policy. Drain or close the owned body.
    ///
    /// # Errors
    /// Reports scope, unsupported options, condition and origin failures.
    /// Integrity and transport errors after selection terminate the body.
    pub async fn get_object(
        &self,
        input: GetObjectInput,
    ) -> Result<S3GetObjectOutput, StorageError> {
        let checksums = input.0.checksum_mode.is_some();

        let (details, body) = self
            .connection
            .get_object(input.0.into_core(), checksums)
            .await
            .map_err(StorageError::from_s3)?;

        Ok(S3GetObjectOutput {
            details: S3HeadObjectOutput { details },
            body: ObjectBody { body },
        })
    }

    /// Delete the current object in online write-through mode. Pins remain protected.
    ///
    /// # Errors
    /// Reports scope, fencing, condition and service failures with mutation outcome.
    pub async fn delete_object(
        &self,
        input: crate::DeleteObjectInput,
    ) -> Result<S3DeleteObjectOutput, StorageError> {
        let (request, condition) = input.into_core();

        self.connection
            .delete_object(request, condition)
            .await
            .map(S3DeleteObjectOutput)
            .map_err(StorageError::from_s3_write)
    }
}

impl StorageError {
    pub(crate) fn from_s3_write(error: Error) -> Self {
        let outcome = crate::MutationOutcome::from_core(error.mutation_outcome());
        let mut failure = Self::from_s3(error);
        failure.mutation_outcome = Some(outcome);
        failure
    }

    pub(crate) fn from_s3(error: Error) -> Self {
        let code = match error {
            Error::Local(cause) => {
                let mut failure = Self::from_operation(cause);
                failure.mutation_outcome = None;
                return failure;
            }
            Error::BeforeDispatch | Error::Unavailable => ErrorCode::RemoteUnavailable,
            Error::InvalidResponse => ErrorCode::RemoteError,
            Error::OfflineMiss => ErrorCode::OfflineMiss,
            Error::CapacityExceeded => ErrorCode::CapacityExceeded,
            Error::Unsupported => ErrorCode::UnsupportedOperation,
            Error::Service {
                status, ref code, ..
            } => match (status, code.as_deref()) {
                (304, _) => ErrorCode::NotModified,
                (403, _) => ErrorCode::AccessDenied,
                (412, _) => ErrorCode::PreconditionFailed,
                (416, _) => ErrorCode::InvalidRange,
                (_, Some("NoSuchBucket")) => ErrorCode::NoSuchBucket,
                (_, Some("NoSuchKey")) => ErrorCode::NoSuchKey,
                (_, Some("InvalidArgument")) => ErrorCode::InvalidArgument,
                (_, Some("BadDigest")) => ErrorCode::BadDigest,
                (_, Some("InvalidPart")) => ErrorCode::InvalidPart,
                (_, Some("InvalidPartOrder")) => ErrorCode::InvalidPartOrder,
                (_, Some("NoSuchUpload")) => ErrorCode::NoSuchUpload,
                (_, Some("EntityTooSmall")) => ErrorCode::EntityTooSmall,
                (_, Some("EntityTooLarge")) => ErrorCode::EntityTooLarge,
                (_, Some("OperationAborted")) => ErrorCode::OperationAborted,
                (_, Some("InvalidRequest")) => ErrorCode::InvalidRequest,
                _ => ErrorCode::RemoteError,
            },
        };

        Self {
            code,
            cause: ErrorCause::S3(error),
            mutation_outcome: None,
            partial_result: None,
        }
    }

    /// Origin status, when the request received a service error.
    #[must_use]
    pub const fn remote_status(&self) -> Option<u16> {
        match &self.cause {
            ErrorCause::S3(Error::Service { status, .. }) => Some(*status),
            _ => None,
        }
    }

    /// Origin error code, absent for a bodyless error without a code.
    #[must_use]
    pub fn remote_code(&self) -> Option<&str> {
        match &self.cause {
            ErrorCause::S3(Error::Service { code, .. }) => code.as_deref(),
            _ => None,
        }
    }

    /// Request identifier from the failed origin operation.
    #[must_use]
    pub fn request_id(&self) -> Option<&str> {
        match &self.cause {
            ErrorCause::S3(Error::Service { request_id, .. }) => request_id.as_deref(),
            _ => None,
        }
    }
}

/// Detached current S3 response facts, including conditional fields.
#[derive(Clone, Debug)]
pub struct S3HeadObjectOutput {
    details: s3::Facts,
}

/// An owned response cursor and its detached S3 facts.
#[derive(Debug)]
pub struct S3GetObjectOutput {
    pub(crate) details: S3HeadObjectOutput,
    pub(crate) body: ObjectBody,
}

impl S3HeadObjectOutput {
    /// Byte count GET would return for the same selection.
    #[must_use]
    pub fn content_length(&self) -> u64 {
        self.details.content_length
    }

    /// Opaque quoted entity tag, independent of object generation identity.
    #[must_use]
    pub fn etag(&self) -> &str {
        &self.details.etag
    }

    /// The object's UTC modification instant at millisecond precision.
    #[must_use]
    pub fn last_modified(&self) -> Timestamp {
        Timestamp::from_core(self.details.last_modified)
    }

    /// User metadata with canonical lowercase keys; present even when empty.
    #[must_use]
    pub fn metadata(&self) -> &BTreeMap<String, String> {
        self.details.metadata.entries()
    }

    /// Number of object tags when the origin discloses it.
    #[must_use]
    pub fn tag_count(&self) -> Option<u32> {
        self.details.tag_count
    }

    /// Selected version, preserving a literal "null" version.
    #[must_use]
    pub fn version_id(&self) -> Option<&str> {
        self.details.version_id.as_deref()
    }

    /// Optional media type, retaining absence versus an explicit empty string.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.details.representation.fields().content_type.as_deref()
    }

    /// Optional user representation encoding, without transfer framing.
    #[must_use]
    pub fn content_encoding(&self) -> Option<&str> {
        self.details
            .representation
            .fields()
            .content_encoding
            .as_deref()
    }

    /// Optional content disposition.
    #[must_use]
    pub fn content_disposition(&self) -> Option<&str> {
        self.details
            .representation
            .fields()
            .content_disposition
            .as_deref()
    }

    /// Optional representation language.
    #[must_use]
    pub fn content_language(&self) -> Option<&str> {
        self.details
            .representation
            .fields()
            .content_language
            .as_deref()
    }

    /// Optional cache policy.
    #[must_use]
    pub fn cache_control(&self) -> Option<&str> {
        self.details
            .representation
            .fields()
            .cache_control
            .as_deref()
    }

    /// Optional cache expiry instant, not an object deletion deadline.
    #[must_use]
    pub fn expires(&self) -> Option<Timestamp> {
        self.details
            .representation
            .fields()
            .expires
            .map(Timestamp::from_core)
    }

    /// The selected byte range in S3 content-range form, when present.
    #[must_use]
    pub fn content_range(&self) -> Option<&str> {
        self.details.content_range.as_deref()
    }

    /// Completed-object part count when applicable to this response.
    #[must_use]
    pub fn parts_count(&self) -> Option<u32> {
        self.details.parts_count
    }

    /// Optional S3-encoded CRC32 value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_crc32(&self) -> Option<&str> {
        self.details.checksums.get("CRC32").map(String::as_str)
    }

    /// Optional S3-encoded CRC32C value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_crc32c(&self) -> Option<&str> {
        self.details.checksums.get("CRC32C").map(String::as_str)
    }

    /// Optional S3-encoded SHA1 value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_sha1(&self) -> Option<&str> {
        self.details.checksums.get("SHA1").map(String::as_str)
    }

    /// Optional S3-encoded SHA256 value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_sha256(&self) -> Option<&str> {
        self.details.checksums.get("SHA256").map(String::as_str)
    }

    /// Optional S3-encoded CRC64NVME full-object value.
    #[must_use]
    pub fn checksum_crc64_nvme(&self) -> Option<&str> {
        self.details.checksums.get("CRC64NVME").map(String::as_str)
    }

    /// Whether returned checksum facts describe the full object or its part digests.
    #[must_use]
    pub fn checksum_type(&self) -> Option<ChecksumType> {
        self.details.checksum_type.map(ChecksumType::from_core)
    }
}

impl S3GetObjectOutput {
    /// Borrow the single response cursor.
    #[must_use]
    pub const fn body_mut(&mut self) -> &mut ObjectBody {
        &mut self.body
    }

    /// Transfer the cursor and discard detached metadata.
    #[must_use]
    pub fn into_body(self) -> ObjectBody {
        self.body
    }

    /// Number of bytes in the selected response body.
    #[must_use]
    pub fn content_length(&self) -> u64 {
        self.details.content_length()
    }

    /// Opaque quoted entity tag, independent of object generation identity.
    #[must_use]
    pub fn etag(&self) -> &str {
        self.details.etag()
    }

    /// The object's UTC modification instant at millisecond precision.
    #[must_use]
    pub fn last_modified(&self) -> Timestamp {
        self.details.last_modified()
    }

    /// User metadata with canonical lowercase keys; present even when empty.
    #[must_use]
    pub fn metadata(&self) -> &BTreeMap<String, String> {
        self.details.metadata()
    }

    /// Number of object tags when the origin discloses it.
    #[must_use]
    pub fn tag_count(&self) -> Option<u32> {
        self.details.tag_count()
    }

    /// Selected version, preserving a literal "null" version.
    #[must_use]
    pub fn version_id(&self) -> Option<&str> {
        self.details.version_id()
    }

    /// Optional media type, retaining absence versus an explicit empty string.
    #[must_use]
    pub fn content_type(&self) -> Option<&str> {
        self.details.content_type()
    }

    /// Optional user representation encoding, without transfer framing.
    #[must_use]
    pub fn content_encoding(&self) -> Option<&str> {
        self.details.content_encoding()
    }

    /// Optional content disposition.
    #[must_use]
    pub fn content_disposition(&self) -> Option<&str> {
        self.details.content_disposition()
    }

    /// Optional representation language.
    #[must_use]
    pub fn content_language(&self) -> Option<&str> {
        self.details.content_language()
    }

    /// Optional cache policy.
    #[must_use]
    pub fn cache_control(&self) -> Option<&str> {
        self.details.cache_control()
    }

    /// Optional cache expiry instant, not an object deletion deadline.
    #[must_use]
    pub fn expires(&self) -> Option<Timestamp> {
        self.details.expires()
    }

    /// The selected byte range in S3 content-range form, when present.
    #[must_use]
    pub fn content_range(&self) -> Option<&str> {
        self.details.content_range()
    }

    /// Completed-object part count when applicable to this response.
    #[must_use]
    pub fn parts_count(&self) -> Option<u32> {
        self.details.parts_count()
    }

    /// Optional S3-encoded CRC32 value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_crc32(&self) -> Option<&str> {
        self.details.checksum_crc32()
    }

    /// Optional S3-encoded CRC32C value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_crc32c(&self) -> Option<&str> {
        self.details.checksum_crc32c()
    }

    /// Optional S3-encoded SHA1 value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_sha1(&self) -> Option<&str> {
        self.details.checksum_sha1()
    }

    /// Optional S3-encoded SHA256 value, retaining any composite suffix.
    #[must_use]
    pub fn checksum_sha256(&self) -> Option<&str> {
        self.details.checksum_sha256()
    }

    /// Optional S3-encoded CRC64NVME full-object value.
    #[must_use]
    pub fn checksum_crc64_nvme(&self) -> Option<&str> {
        self.details.checksum_crc64_nvme()
    }

    /// Whether returned checksum facts describe the full object or its part digests.
    #[must_use]
    pub fn checksum_type(&self) -> Option<ChecksumType> {
        self.details.checksum_type()
    }
}
