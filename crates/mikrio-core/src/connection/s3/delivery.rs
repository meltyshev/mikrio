//! Explicit custody of immutable submissions. Only an owned worker contacts S3.

pub(super) mod acceptance;
mod multipart;
mod proof;
mod worker;

use std::sync::Arc;
use std::time::Duration;

use tokio::time::Instant;

use super::{DELIVERY_MAX_BYTES, Error, Operation, S3Connection};
use crate::metadata::cache::delivery::Submission;
use crate::object::{
    METADATA_MAX_BYTES, METADATA_MAX_ENTRIES, ObjectKey, PutRequest, Representation,
    RepresentationInput, UserMetadata,
};
use crate::{EpochMillis, MetadataDatabase, OperationError, OperationFailure};

pub use worker::DeliveryWorker;

const TOKEN: &str = "mikrio-delivery-token";
const TOKEN_BYTES: usize = 32;
const POLL_INTERVAL: Duration = Duration::from_millis(250);

/// Durable state of a single create-only delivery.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DeliveryState {
    Pending,
    Uploading,
    RetryScheduled,
    Uncertain,
    Blocked,
    Conflict,
    Confirmed,
    Discarded,
}

impl DeliveryState {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "Pending",
            Self::Uploading => "Uploading",
            Self::RetryScheduled => "RetryScheduled",
            Self::Uncertain => "Uncertain",
            Self::Blocked => "Blocked",
            Self::Conflict => "Conflict",
            Self::Confirmed => "Confirmed",
            Self::Discarded => "Discarded",
        }
    }

    #[must_use]
    pub fn parse(state: &str) -> Option<Self> {
        match state {
            "Pending" => Some(Self::Pending),
            "Uploading" => Some(Self::Uploading),
            "RetryScheduled" => Some(Self::RetryScheduled),
            "Uncertain" => Some(Self::Uncertain),
            "Blocked" => Some(Self::Blocked),
            "Conflict" => Some(Self::Conflict),
            "Confirmed" => Some(Self::Confirmed),
            "Discarded" => Some(Self::Discarded),
            _ => None,
        }
    }
}

/// Detached receipt. No token, credentials or payload path leaves the engine.
#[derive(Debug)]
pub struct Delivery {
    pub(crate) local_checksum: crate::integrity::ObjectChecksum,
    pub delivery_id: String,
    pub bucket: String,
    pub key: String,
    pub state: DeliveryState,
    pub content_length: u64,
    pub sha256: String,
    pub attempts: u32,
    pub accepted_at: EpochMillis,
    pub updated_at: EpochMillis,
    pub local_available: bool,
    pub next_attempt_at: Option<EpochMillis>,
    pub last_error_code: Option<String>,
    pub confirmed_at: Option<EpochMillis>,
    pub etag: Option<String>,
    pub version_id: Option<String>,
    pub cleanup_pending: bool,
    pub orphan_risk: bool,
}

#[derive(Debug)]
pub struct ListDeliveries {
    pub key: Option<String>,
    pub state: Option<DeliveryState>,
    pub max_results: u32,
    pub continuation_token: Option<String>,
}

#[derive(Debug)]
pub struct DeliveryPage {
    pub items: Vec<Delivery>,
    pub next_continuation_token: Option<String>,
}

#[derive(Default, Debug)]
pub struct DeliverySummary {
    pub complete: bool,
    pub total: u64,
    pub confirmed: u64,
    pub pending: u64,
    pub uncertain: u64,
    pub blocked: u64,
    pub conflicts: u64,
    pub discarded: u64,
    pub timed_out: bool,
}

fn invalid() -> OperationError {
    OperationError::new(OperationFailure::InvalidArgument)
}

fn corrupt() -> OperationError {
    OperationError::new(OperationFailure::StoreCorrupt)
}

/// # Errors
/// Rejects malformed receipt IDs, including those used for operator lookup.
pub fn validate_delivery_id(delivery_id: &str) -> Result<(), OperationError> {
    if !(1..=128).contains(&delivery_id.len()) {
        return Err(invalid());
    }

    if !delivery_id
        .bytes()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
    {
        return Err(invalid());
    }

    Ok(())
}

/// # Errors
/// Requires a declared length and representation that can be sent with the marker.
pub fn validate_enqueue(delivery_id: &str, request: &PutRequest) -> Result<(), OperationError> {
    validate_delivery_id(delivery_id)?;

    if delivery_id.starts_with("mikrio-") {
        return Err(invalid());
    }

    validate_submission(request)
}

pub(super) fn validate_submission(request: &PutRequest) -> Result<(), OperationError> {
    let length = request.content_length.ok_or_else(invalid)?.get();

    if length > DELIVERY_MAX_BYTES {
        return Err(OperationError::new(OperationFailure::EntityTooLarge));
    }

    if request.tags.is_some()
        || request.conditions.if_match().is_some()
        || request.conditions.if_none_match().is_some()
    {
        return Err(invalid());
    }

    validate_metadata(&request.metadata)
}

pub(super) fn validate_metadata(metadata: &UserMetadata) -> Result<(), OperationError> {
    const PREFIX: &str = "x-amz-meta-";
    let entries = metadata.entries();

    // Reserve one header for the token generated when the submission is accepted.
    if entries.contains_key(TOKEN) || entries.len() >= METADATA_MAX_ENTRIES {
        return Err(invalid());
    }

    let token_size =
        PREFIX.len() + TOKEN.len() + base64_simd::URL_SAFE_NO_PAD.encoded_length(TOKEN_BYTES);
    let mut budget = METADATA_MAX_BYTES - token_size;

    for (name, value) in entries {
        if !value.is_ascii() {
            return Err(invalid());
        }

        budget = budget
            .checked_sub(PREFIX.len() + name.len() + value.len())
            .ok_or_else(invalid)?;
    }

    Ok(())
}

pub(super) fn encode_fields(
    representation: &Representation,
    metadata: &UserMetadata,
) -> Result<Vec<u8>, OperationError> {
    let fields = representation.fields();
    let expires = fields.expires.map(|value| value.get().to_string());
    let mut encoded = Vec::new();

    // HTTP strips surrounding whitespace. Bind replay, local reads and
    // publication proof to the same header values the origin receives.
    for value in [
        &fields.content_type,
        &fields.content_encoding,
        &fields.content_disposition,
        &fields.content_language,
        &fields.cache_control,
        &expires,
    ] {
        match value {
            Some(value) => {
                let value = value.trim_ascii();
                let length = u16::try_from(value.len()).map_err(|_| invalid())?;
                encoded.extend_from_slice(&length.to_be_bytes());
                encoded.extend_from_slice(value.as_bytes());
            }
            None => encoded.extend_from_slice(&u16::MAX.to_be_bytes()),
        }
    }

    let metadata = UserMetadata::new(
        metadata
            .entries()
            .iter()
            .map(|(key, value)| (key.clone(), value.trim_ascii().to_owned())),
    )
    .map_err(|_| invalid())?;

    encoded.extend_from_slice(metadata.to_json().map_err(|_| invalid())?.as_bytes());

    Ok(encoded)
}

fn publication_fields(
    bytes: &[u8],
    token: &[u8; TOKEN_BYTES],
) -> Result<(Representation, UserMetadata), OperationError> {
    let (representation, metadata) = decode_fields(bytes)?;
    validate_metadata(&metadata).map_err(|_| corrupt())?;

    let marker = (
        TOKEN.to_owned(),
        base64_simd::URL_SAFE_NO_PAD.encode_to_string(token),
    );
    let entries = metadata.into_entries().into_iter().chain([marker]);
    let metadata = UserMetadata::new(entries).map_err(|_| corrupt())?;

    Ok((representation, metadata))
}

pub(super) fn decode_fields(
    mut bytes: &[u8],
) -> Result<(Representation, UserMetadata), OperationError> {
    let mut field = || -> Result<Option<String>, OperationError> {
        let length = u16::from_be_bytes(
            *bytes
                .split_off(..2)
                .and_then(|value| value.first_chunk())
                .ok_or_else(corrupt)?,
        );

        if length == u16::MAX {
            return Ok(None);
        }

        let value = bytes.split_off(..usize::from(length)).ok_or_else(corrupt)?;

        Ok(Some(
            std::str::from_utf8(value)
                .map_err(|_| corrupt())?
                .to_owned(),
        ))
    };

    let representation = Representation::new(RepresentationInput {
        content_type: field()?,
        content_encoding: field()?,
        content_disposition: field()?,
        content_language: field()?,
        cache_control: field()?,
        expires: field()?
            .map(|value| {
                EpochMillis::new(value.parse().map_err(|_| corrupt())?).map_err(|_| corrupt())
            })
            .transpose()?,
    })
    .map_err(|_| corrupt())?;

    let metadata = UserMetadata::from_json(std::str::from_utf8(bytes).map_err(|_| corrupt())?)
        .map_err(|_| corrupt())?;

    Ok((representation, metadata))
}

/// # Errors
/// Requires a lowercase, full SHA-256 digest.
pub fn delivery_digest(value: &str) -> Result<[u8; 32], OperationError> {
    crate::values::decode_hex(value.as_bytes()).map_err(|_| invalid())
}

/// # Errors
/// Rejects invalid page sizes and malformed exact keys.
pub fn validate_delivery_list(request: &ListDeliveries) -> Result<(), OperationError> {
    if !(1..=1000).contains(&request.max_results) {
        return Err(invalid());
    }

    if let Some(key) = &request.key {
        ObjectKey::parse(key).map_err(|_| invalid())?;
    }

    Ok(())
}

/// # Errors
/// Rejects zero or overflowing deadlines.
pub fn delivery_deadline(timeout_ms: u64) -> Result<Instant, OperationError> {
    if timeout_ms == 0 {
        return Err(invalid());
    }

    Instant::now()
        .checked_add(Duration::from_millis(timeout_ms))
        .ok_or_else(invalid)
}

impl S3Connection {
    async fn inspect_deliveries(&self) -> Result<Arc<Operation>, Error> {
        let operation = Arc::new(self.local.admit()?);
        self.recover_deliveries(&operation).await?;
        Ok(operation)
    }

    /// # Errors
    /// Requires a retained receipt in this directory.
    pub async fn get_delivery(&self, delivery_id: String) -> Result<Delivery, Error> {
        validate_delivery_id(&delivery_id)?;
        let operation = self.inspect_deliveries().await?;
        Ok(operation.cache(move |db| db.delivery(&delivery_id)).await?)
    }

    /// # Errors
    /// Rejects invalid page sizes, filters and out-of-scope cursors.
    pub async fn list_deliveries(&self, request: ListDeliveries) -> Result<DeliveryPage, Error> {
        validate_delivery_list(&request)?;
        let operation = self.inspect_deliveries().await?;

        Ok(operation
            .cache(move |db| db.list_deliveries(&request))
            .await?)
    }

    /// # Errors
    /// Only inactive, nonterminal work without a proven conflict can be retried.
    pub async fn retry_delivery(&self, delivery_id: String) -> Result<Delivery, Error> {
        validate_delivery_id(&delivery_id)?;
        let operation = self.inspect_deliveries().await?;
        let _cancellation = operation.cancel_on_drop();

        let receipt = operation
            .commit_cache(move |db| db.retry_delivery(&delivery_id))
            .await?;

        self.delivery_wake.notify_one();
        Ok(receipt)
    }

    /// # Errors
    /// Rejects the wrong digest, active claims, live parts and unresolved effects.
    pub async fn discard_delivery(
        &self,
        delivery_id: String,
        sha256: String,
    ) -> Result<Delivery, Error> {
        validate_delivery_id(&delivery_id)?;
        let digest = delivery_digest(&sha256)?;
        let operation = self.inspect_deliveries().await?;
        let _cancellation = operation.cancel_on_drop();

        let receipt = operation
            .commit_cache(move |db| db.discard_delivery(&delivery_id, digest))
            .await?;

        operation.state.context.wake_maintenance.notify_one();
        Ok(receipt)
    }

    /// Observe only submissions open at the initial sequence.
    ///
    /// # Errors
    /// Requires a positive, representable timeout. Closing cancels the observation.
    pub async fn flush_deliveries(&self, timeout_ms: u64) -> Result<DeliverySummary, Error> {
        let deadline = delivery_deadline(timeout_ms)?;
        let operation = self.inspect_deliveries().await?;
        let _cancellation = operation.cancel_on_drop();
        let sequence = operation.cache(MetadataDatabase::delivery_sequence).await?;

        loop {
            let (mut summary, paused) = operation
                .cache(move |db| db.delivery_summary(sequence))
                .await?;

            if summary.complete || paused {
                return Ok(summary);
            }

            if Instant::now() >= deadline {
                summary.timed_out = true;
                return Ok(summary);
            }

            operation
                .interrupted(tokio::time::sleep_until(
                    deadline.min(Instant::now() + POLL_INTERVAL),
                ))
                .await?;

            self.recover_deliveries(&operation).await?;
        }
    }
}
