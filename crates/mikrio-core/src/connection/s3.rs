//! A bound S3 connection. Origin I/O never runs on the metadata worker.

mod delivery;
mod local;
mod multipart;
mod options;
mod origin;
mod retention;
mod stream;
#[cfg(all(test, feature = "testing"))]
mod tests;
mod write;

pub use delivery::{
    Delivery, DeliveryPage, DeliveryState, DeliverySummary, DeliveryWorker, ListDeliveries,
    delivery_deadline, delivery_digest, validate_delivery_id, validate_delivery_list,
    validate_enqueue,
};
pub use multipart::{PartPage, UploadPage, UploadSummary, validate_upload_id};
pub(crate) use options::Binding;
pub use options::{Freshness, Options, WriteMode};
pub use write::{Deleted, Written};

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use tokio::sync::{SemaphorePermit, oneshot, watch};

use super::objects::STREAM_SLOTS;
use super::{ADMISSION_TIMEOUT, Connection, Operation};
use crate::body::ReadBody;
use crate::initialize::Target;
use crate::integrity::ChecksumType;
use crate::metadata::cache::{Claim, Entry, Epoch, Selection};
use crate::object::{
    ByteLength, ListObjectsRequest, ObjectPage, ReadRequest, Representation, UserMetadata,
};
use crate::{
    ConnectionError, ConnectionInfo, EpochMillis, MetadataDatabase, OpenError, OpenFailure,
    OpenMode, OperationError, OperationFailure,
};
use origin::Origin;

pub(crate) const DELIVERY_MAX_BYTES: u64 = 5 << 40;

pub(super) type Command = Box<dyn FnOnce(Option<&mut MetadataDatabase>) + Send>;

/// Detached current S3 response. The whole length and offset are never inferred
/// from the size of a previous download.
#[derive(Clone, Debug)]
pub struct Facts {
    pub content_length: u64,
    pub etag: String,
    pub last_modified: EpochMillis,
    pub metadata: UserMetadata,
    pub tag_count: Option<u32>,
    pub version_id: Option<String>,
    pub representation: Representation,
    pub content_range: Option<String>,
    pub parts_count: Option<u32>,
    pub checksums: BTreeMap<String, String>,
    pub checksum_type: Option<ChecksumType>,
    pub headers: BTreeMap<String, String>,
    pub(crate) request_id: Option<String>,
    pub(crate) response: String,
    pub(crate) total: u64,
    pub(crate) offset: u64,
}

fn version(id: Option<&str>) -> Option<&str> {
    id.filter(|value| *value != "null")
}

impl From<&ReadRequest> for Selection {
    fn from(request: &ReadRequest) -> Self {
        Self {
            key: request.key.as_str().to_owned(),
            selector: request
                .range
                .as_ref()
                .map(|range| range.as_str().to_owned())
                .unwrap_or_default(),
        }
    }
}

impl Facts {
    fn eligible(&self, allow_unencrypted: bool) -> bool {
        let fields = self.representation.fields();

        if fields.cache_control.as_deref().is_some_and(|value| {
            value
                .split(',')
                .any(|item| item.trim().eq_ignore_ascii_case("no-store"))
        }) {
            return false;
        }

        let storage = self.headers.get("x-amz-storage-class");

        let encryption_supported = self
            .headers
            .get("x-amz-server-side-encryption")
            .map_or(allow_unencrypted, |value| value == "AES256");

        if storage.is_some_and(|value| value != "STANDARD") || !encryption_supported {
            return false;
        }

        if self.headers.contains_key("x-amz-restore")
            || self.headers.contains_key("x-amz-archive-status")
            || self.headers.contains_key("x-amz-delete-marker")
            || self
                .headers
                .contains_key("x-amz-server-side-encryption-aws-kms-key-id")
        {
            return false;
        }

        let tag = self
            .etag
            .strip_prefix('"')
            .and_then(|value| value.strip_suffix('"'));

        let Some(tag) = tag.filter(|tag| !tag.is_empty()) else {
            return false;
        };

        // For a mutable version, require an ordinary single-part validator.
        let strong = tag.len() == 32 && tag.bytes().all(|byte| byte.is_ascii_hexdigit());

        if version(self.version_id.as_deref()).is_none() && !strong {
            return false;
        }

        self.checksum_type != Some(ChecksumType::Composite)
            && self.checksums.len() <= 1
            && self
                .checksums
                .keys()
                .all(|key| crate::integrity::ChecksumAlgorithm::parse(key).is_ok())
    }

    fn matches_entry(&self, entry: &Entry, allow_unencrypted: bool) -> bool {
        self.eligible(allow_unencrypted)
            && self.etag == entry.etag
            && self.total == entry.total
            && version(self.version_id.as_deref()) == version(entry.version_id.as_deref())
    }

    fn matches_checksums(&self, entry: &Entry) -> bool {
        self.checksums
            .iter()
            .all(|(algorithm, value)| entry.checksums.get(algorithm) == Some(value))
    }

    fn validate_entry(
        mut self,
        entry: &Entry,
        request: &ReadRequest,
        allow_unencrypted: bool,
    ) -> Option<Self> {
        if !self.matches_entry(entry, allow_unencrypted) {
            return None;
        }

        if request
            .conditions
            .fields()
            .if_match
            .as_ref()
            .is_some_and(|value| *value != self.etag)
        {
            return None;
        }

        if let Some(range) = &request.range {
            let length = ByteLength::new(self.total).ok()?;
            let selected = range.select(length).ok()?;
            self.content_length = selected.length();
            self.offset = selected.offset();
            self.content_range = Some(selected.content_range(length));
            self.checksums.clear();
            self.checksum_type = None;
        } else if !self.matches_checksums(entry) {
            return None;
        }

        (entry.offset == self.offset && entry.length == self.content_length).then_some(self)
    }
}

#[derive(Debug)]
pub enum Error {
    Local(OperationError),
    Unsupported,
    CapacityExceeded,
    OfflineMiss,
    Unavailable,
    BeforeDispatch,
    InvalidResponse,
    Service {
        status: u16,
        code: Option<String>,
        request_id: Option<String>,
        retry_after: Option<u64>,
        validators: Option<Box<crate::CacheValidators>>,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(error) => error.fmt(formatter),
            Self::OfflineMiss => formatter.write_str("no complete local object available"),
            Self::CapacityExceeded => formatter.write_str("insufficient cache capacity"),
            Self::Unsupported => formatter.write_str("unsupported S3 operation or option"),
            Self::Unavailable | Self::BeforeDispatch => {
                formatter.write_str("S3 origin unavailable")
            }
            Self::InvalidResponse => formatter.write_str("invalid S3 response"),
            Self::Service { status, .. } => {
                write!(formatter, "S3 request failed with status {status}")
            }
        }
    }
}

impl std::error::Error for Error {}

impl From<OperationError> for Error {
    fn from(error: OperationError) -> Self {
        Self::Local(error)
    }
}

impl From<ConnectionError> for Error {
    fn from(error: ConnectionError) -> Self {
        Self::Local(error.into())
    }
}

#[derive(Debug, Default)]
pub struct CacheRemoval {
    pub entries_removed: u64,
    pub bytes_retired: u64,
    pub entries_skipped: u64,
}

/// Committed directory gauges and traffic since this connection opened.
#[derive(Debug, Default)]
pub struct CacheStats {
    pub capacity_bytes: u64,
    pub resident_bytes: u64,
    pub evictable_bytes: u64,
    pub pinned_bytes: u64,
    pub delivery_bytes: u64,
    pub reserved_bytes: u64,
    pub retired_bytes: u64,
    pub local_read_bytes: u64,
    pub remote_read_bytes: u64,
    pub remote_requests: u64,
    pub validation_requests: u64,
    pub evictions: u64,
    pub bypasses: u64,
}

#[derive(Debug, Default)]
struct Traffic {
    local_read_bytes: AtomicU64,
    remote_read_bytes: AtomicU64,
    remote_requests: AtomicU64,
    validation_requests: AtomicU64,
    evictions: AtomicU64,
    bypasses: AtomicU64,
}

enum ReadMode {
    Get { checksums: bool },
    Pin,
}

type Pending = (Selection, Option<String>, bool);
type Fills = Arc<Mutex<HashMap<Pending, watch::Sender<()>>>>;

struct Leader {
    fills: Fills,
    pending: Pending,
}

impl Drop for Leader {
    fn drop(&mut self) {
        if let Ok(mut fills) = self.fills.lock() {
            fills.remove(&self.pending);
        }
    }
}

/// Each open owns its own origin identity, fill waiters and admission fence.
#[derive(Clone)]
pub struct S3Connection {
    local: Connection,
    write_mode: WriteMode,
    offline: bool,
    origin: Arc<Origin>,
    fills: Fills,
    delivery_wake: Arc<tokio::sync::Notify>,
    policy: Arc<retention::Policy>,
    capacity_bytes: u64,
    min_free_bytes: u64,
}

impl S3Connection {
    /// Open or resume a dedicated directory. Does not resolve credentials.
    ///
    /// # Errors
    /// Refuses other directory kinds, mismatched bindings and invalid limits.
    pub async fn open(options: Options) -> Result<Self, ConnectionError> {
        let binding = Arc::new(options.binding()?);

        let mode = if options.create_if_missing.unwrap_or(!options.offline) {
            OpenMode::CreateIfMissing
        } else {
            OpenMode::ExistingOnly
        };

        let local = Connection::open_inner(
            options.directory,
            Some(options.region.clone()),
            mode,
            Target::S3 {
                binding: Arc::clone(&binding),
                offline: options.offline,
            },
            #[cfg(feature = "testing")]
            None,
        )
        .await?;

        let corrupt = || OpenError::new(OpenFailure::StoreCorrupt);
        let stored = local.info.record.binding.as_ref().ok_or_else(corrupt)?;
        let capacity_bytes = stored.capacity_bytes.ok_or_else(corrupt)?;
        let min_free_bytes = stored.min_free_bytes.ok_or_else(corrupt)?;

        if options.offline {
            let operation = Arc::new(local.admit()?);

            operation
                .cache(MetadataDatabase::begin_offline)
                .await
                .map_err(|error| OpenError::caused(OpenFailure::IoError, error))?;
        }

        let origin = Origin::new(
            options.bucket,
            options.expected_bucket_owner,
            options.region,
            &binding.authority,
            options.profile,
        );

        Ok(Self {
            local,
            origin: Arc::new(origin),
            write_mode: options.write_mode,
            offline: options.offline,
            fills: Arc::default(),
            delivery_wake: Arc::default(),
            policy: Arc::new(retention::Policy::new(
                options.freshness.unwrap_or_default(),
                options.ttl_seconds,
            )),
            capacity_bytes,
            min_free_bytes,
        })
    }

    /// Reserve the same close scope as a local listener. Only the scoped
    /// connection admits work for this server.
    ///
    /// # Errors
    /// Rejects closing connections and a second listener.
    pub fn reserve_listener(&self) -> Result<(crate::ListenerLease, Self), ConnectionError> {
        let lease = self.local.reserve_listener()?;

        let scoped = Self {
            local: lease.connection().clone(),
            ..self.clone()
        };

        Ok((lease, scoped))
    }

    /// Use the credentials of a process-owned loopback test listener.
    ///
    /// # Errors
    /// Refuses a connection that is already shared or has initialized its client.
    #[cfg(feature = "testing")]
    pub fn use_fixture(
        &mut self,
        port: u16,
        key: &str,
        secret: &str,
    ) -> Result<(), ConnectionError> {
        let origin = Arc::get_mut(&mut self.origin).ok_or(ConnectionError::StoreClosing)?;
        origin.use_fixture(port, key, secret)
    }

    #[must_use]
    pub const fn offline(&self) -> bool {
        self.offline
    }

    fn require_online(&self) -> Result<(), Error> {
        if self.offline {
            return Err(Error::Unsupported);
        }

        Ok(())
    }

    #[must_use]
    pub fn info(&self) -> &ConnectionInfo {
        self.local.info()
    }

    #[must_use]
    pub const fn capacity_bytes(&self) -> u64 {
        self.capacity_bytes
    }

    #[must_use]
    pub const fn min_free_bytes(&self) -> u64 {
        self.min_free_bytes
    }

    /// # Errors
    /// Failed close keeps ownership for another attempt.
    pub async fn close(&self) -> Result<(), ConnectionError> {
        self.local.close().await
    }

    /// # Errors
    /// Rejects closing connections and unavailable metadata.
    pub async fn get_cache_stats(&self) -> Result<CacheStats, Error> {
        let owner = Arc::new(self.local.admit()?);
        let mut stats = owner.cache(MetadataDatabase::cache_stats).await?;
        let traffic = &self.origin.traffic;
        stats.local_read_bytes = traffic.local_read_bytes.load(Ordering::Relaxed);
        stats.remote_read_bytes = traffic.remote_read_bytes.load(Ordering::Relaxed);
        stats.remote_requests = traffic.remote_requests.load(Ordering::Relaxed);
        stats.validation_requests = traffic.validation_requests.load(Ordering::Relaxed);
        stats.evictions = traffic.evictions.load(Ordering::Relaxed);
        stats.bypasses = traffic.bypasses.load(Ordering::Relaxed);
        Ok(stats)
    }

    /// # Errors
    /// Refuses mismatched scope before any metadata or network access.
    pub fn check_scope(&self, bucket: &str, owner: Option<&str>) -> Result<(), Error> {
        if self.origin.bucket != bucket || owner.is_some_and(|value| value != self.origin.owner) {
            return Err(OperationError::new(OperationFailure::AccessDenied).into());
        }

        Ok(())
    }

    /// # Errors
    /// Reports scope, connection and origin failures.
    pub async fn head_bucket(&self, bucket: &str, owner: Option<&str>) -> Result<String, Error> {
        self.check_scope(bucket, owner)?;
        self.require_online()?;
        let operation = self.local.admit()?;
        operation.interrupted(self.origin.head_bucket()).await?
    }

    /// # Errors
    /// Reports invalid requests, scope, connection and origin failures.
    pub async fn list_objects_v2(&self, request: ListObjectsRequest) -> Result<ObjectPage, Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;
        request.validate()?;

        if self.offline || self.write_mode == WriteMode::WriteBack {
            return self.list_view(request).await;
        }

        let operation = self.local.admit()?;
        operation.interrupted(self.origin.list(request)).await?
    }

    fn check_read(&self, request: &ReadRequest) -> Result<(), Error> {
        self.check_scope(request.bucket.as_str(), request.expected_owner.as_deref())?;

        if request.part_number.is_some() || request.response != Representation::default() {
            return Err(Error::Unsupported);
        }

        Ok(())
    }

    /// # Errors
    /// Reports invalid requests, scope, connection and origin failures.
    pub async fn head_object(&self, request: ReadRequest, checksums: bool) -> Result<Facts, Error> {
        self.check_read(&request)?;
        let operation = Arc::new(self.local.admit()?);

        if let Some((facts, _)) = self.select_local(&operation, &request, checksums).await? {
            return Ok(facts);
        }

        let result = operation
            .interrupted(self.origin.head(&request, checksums, false))
            .await?;

        self.observe(&operation, &request, result.as_ref(), None)
            .await;

        result
    }

    /// # Errors
    /// Reports scope, connection, origin and response errors. Later stream
    /// failures terminate the returned body without switching representations.
    pub async fn get_object(
        &self,
        request: ReadRequest,
        checksums: bool,
    ) -> Result<(Facts, ReadBody), Error> {
        let (facts, body, _) = Box::pin(self.read(request, ReadMode::Get { checksums })).await?;
        Ok((facts, body))
    }

    async fn read(
        &self,
        request: ReadRequest,
        mode: ReadMode,
    ) -> Result<(Facts, ReadBody, Option<(crate::BlobId, Epoch)>), Error> {
        self.check_read(&request)?;
        let pin = matches!(mode, ReadMode::Pin);
        let checksums = matches!(mode, ReadMode::Get { checksums: true });
        let operation = Arc::new(self.local.admit()?);
        let cancellation = operation.cancel_on_drop();

        let slot = operation.stream_slot().await?;

        if !pin
            && let Some((facts, reader)) =
                self.select_local(&operation, &request, checksums).await?
        {
            let body = reader.body(
                operation,
                cancellation,
                slot,
                Arc::clone(&self.origin.traffic),
                facts.content_length,
            );

            return Ok((facts, body, None));
        }

        let selection = Selection::from(&request);
        let conditions = request.conditions.fields();

        let eligible = conditions.if_none_match.is_none()
            && conditions.if_modified_since.is_none()
            && conditions.if_unmodified_since.is_none()
            && conditions.if_match.as_deref().is_none_or(|value| {
                value.starts_with('"') && value.ends_with('"') && value.matches('"').count() == 2
            });

        let leader = if eligible {
            let pending = (selection.clone(), conditions.if_match.clone(), checksums);
            operation.interrupted(self.lead(pending)).await?
        } else {
            None
        };

        let target = selection.clone();
        let lookup = operation
            .cache(move |db| db.cache_entry(&target, pin))
            .await;

        let snapshot = if pin {
            lookup?
        } else {
            lookup.unwrap_or_default()
        };

        let mut epoch = snapshot.as_ref().map(|(epoch, _)| *epoch);
        let entry = snapshot.and_then(|(_, entry)| entry);
        let mut predecessor = entry.as_ref().map(|entry| entry.blob_id);
        let path = self.local.info.directory.clone();
        let traffic = Arc::clone(&self.origin.traffic);

        if eligible && let (Some(entry), Some(expected)) = (entry, epoch) {
            let id = entry.blob_id;

            let (current, validated) = if !pin
                && let Some(facts) =
                    self.policy
                        .reuse(&entry, &request, checksums, self.origin.allow_unencrypted)
            {
                (Some(facts), None)
            } else {
                let head = operation
                    .interrupted(self.origin.head(&request, checksums, true))
                    .await?;

                let validated = std::time::Instant::now();

                // A validation HEAD can change cache policy for other ranges
                // even when the bytes still match this entry.
                let observe = match &head {
                    Ok(facts) => {
                        let fields = facts.representation.fields();
                        fields.cache_control.is_some()
                            || fields.expires.is_some()
                            || !facts.matches_entry(&entry, self.origin.allow_unencrypted)
                            || !facts.matches_checksums(&entry)
                    }
                    Err(_) => true,
                };

                if observe {
                    let claim = Claim {
                        epoch: expected,
                        predecessor,
                    };

                    epoch = self
                        .observe(&operation, &request, head.as_ref(), Some(claim))
                        .await;

                    if epoch != Some(expected) {
                        predecessor = None;
                    }
                }

                let current = match head {
                    Ok(facts) if epoch == Some(expected) => {
                        facts.validate_entry(&entry, &request, self.origin.allow_unencrypted)
                    }
                    Ok(_) | Err(Error::Service { .. } | Error::InvalidResponse) => None,
                    Err(error) => return Err(error),
                };

                (current, Some(validated))
            };

            if let Some(facts) = current {
                let response = validated.map(|_| facts.response.clone());

                if let Ok(reader) =
                    stream::Reader::open(&operation, &path, &selection, entry, expected, response)
                        .await
                {
                    drop(leader);

                    if let Some(instant) = validated {
                        self.policy.remember(id, instant);
                    }

                    let body =
                        reader.body(operation, cancellation, slot, traffic, facts.content_length);

                    return Ok((facts, body, Some((id, expected))));
                }

                predecessor = None;
            }
        }

        let result = operation
            .interrupted(self.origin.get(&request, checksums))
            .await?;

        let validated = std::time::Instant::now();

        let observed = self
            .observe(
                &operation,
                &request,
                result.as_ref().map(|(facts, _)| facts),
                epoch.map(|epoch| Claim { epoch, predecessor }),
            )
            .await;

        let (facts, body) = result?;

        if observed != epoch {
            predecessor = None;
        }

        let cacheable = eligible
            && facts.eligible(self.origin.allow_unencrypted)
            && (facts.content_range.is_none() || facts.checksums.is_empty());

        if pin && !cacheable {
            return Err(Error::Unsupported);
        }

        let mut selected = None;

        let fill = if cacheable
            && epoch.is_some()
            && let Some(epoch) = observed
            && facts.content_length <= self.capacity_bytes.min(crate::object::PUT_MAX_BYTES)
        {
            let claim = Claim { epoch, predecessor };

            match stream::Fill::reserve(&operation, path, selection, claim, &facts, &traffic).await
            {
                Ok(Some(fill)) => {
                    selected = Some((fill.blob_id, epoch));
                    self.policy.remember(fill.blob_id, validated);
                    Some(fill)
                }
                Err(error) if pin => return Err(error.into()),
                Ok(None) | Err(_) => None,
            }
        } else {
            None
        };

        if pin && fill.is_none() {
            return Err(if epoch.is_none() || observed.is_none() {
                OperationError::new(OperationFailure::StoreBusy).into()
            } else {
                Error::CapacityExceeded
            });
        }

        let download = stream::Download::new(body, &facts, traffic, fill, leader)?;
        let body = download.body(operation, cancellation, slot).await?;
        Ok((facts, body, selected))
    }

    // The global stream slots also bound this map and all waiting followers.
    async fn lead(&self, pending: Pending) -> Option<Leader> {
        let mut waiting = {
            let mut fills = self.fills.lock().ok()?;

            if let Some(sender) = fills.get(&pending) {
                sender.subscribe()
            } else {
                fills.insert(pending.clone(), watch::channel(()).0);

                return Some(Leader {
                    pending,
                    fills: Arc::clone(&self.fills),
                });
            }
        };

        let _result = tokio::time::timeout(ADMISSION_TIMEOUT, waiting.changed()).await;
        None
    }
}

impl Operation {
    async fn stream_slot(&self) -> Result<SemaphorePermit<'static>, OperationError> {
        self.interrupted(tokio::time::timeout(
            ADMISSION_TIMEOUT,
            STREAM_SLOTS.acquire(),
        ))
        .await?
        .map_err(|_| OperationError::new(OperationFailure::StoreBusy))?
        .map_err(|_| OperationError::new(OperationFailure::IoError))
    }

    // Check cancellation on the metadata worker just before entering the
    // transaction. Settlement of an already-dispatched write must still run.
    async fn commit_cache<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&mut MetadataDatabase) -> Result<T, OperationError> + Send + 'static,
    ) -> Result<T, OperationError> {
        let owner = Arc::clone(self);

        self.cache(move |db| {
            owner.check_commit()?;
            work(db)
        })
        .await
    }

    async fn cache<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&mut MetadataDatabase) -> Result<T, OperationError> + Send + 'static,
    ) -> Result<T, OperationError> {
        let (reply, response) = oneshot::channel();
        let owner = Arc::clone(self);

        let command = super::Command::Cache(Box::new(move |database| {
            let _owner = owner;

            let result = database
                .ok_or_else(|| OperationError::new(OperationFailure::IoError))
                .and_then(work);

            let _delivery = reply.send(result);
        }));

        tokio::time::timeout(ADMISSION_TIMEOUT, self.state.context.sender.send(command))
            .await
            .map_err(|_| OperationError::new(OperationFailure::StoreBusy))?
            .map_err(|_| OperationError::new(OperationFailure::IoError))?;

        response
            .await
            .map_err(|_| OperationError::new(OperationFailure::IoError))?
    }
}
