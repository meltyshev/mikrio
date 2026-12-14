use mikrio_core::object::ReadRequest;

use super::{S3Store, StorageError, s3};
use crate::ObjectRef;

/// Directory byte gauges and counters for the lifetime of this connection.
#[derive(Debug)]
pub struct CacheStats(s3::CacheStats);

impl CacheStats {
    /// Persisted payload budget.
    #[must_use]
    pub const fn capacity_bytes(&self) -> u64 {
        self.0.capacity_bytes
    }

    /// Bytes held by ready payloads, including pins, deliveries and upload parts.
    #[must_use]
    pub const fn resident_bytes(&self) -> u64 {
        self.0.resident_bytes
    }

    /// Resident bytes eligible for replacement.
    #[must_use]
    pub const fn evictable_bytes(&self) -> u64 {
        self.0.evictable_bytes
    }

    /// Resident bytes protected by explicit pins.
    #[must_use]
    pub const fn pinned_bytes(&self) -> u64 {
        self.0.pinned_bytes
    }

    /// Resident bytes protected by nonterminal deliveries and local upload parts.
    #[must_use]
    pub const fn delivery_bytes(&self) -> u64 {
        self.0.delivery_bytes
    }

    /// Bytes charged to pending fills.
    #[must_use]
    pub const fn reserved_bytes(&self) -> u64 {
        self.0.reserved_bytes
    }

    /// Detached bytes awaiting physical reclamation.
    #[must_use]
    pub const fn retired_bytes(&self) -> u64 {
        self.0.retired_bytes
    }

    /// Bytes read from retained responses on this connection.
    #[must_use]
    pub const fn local_read_bytes(&self) -> u64 {
        self.0.local_read_bytes
    }

    /// Object bytes consumed from the origin on this connection.
    #[must_use]
    pub const fn remote_read_bytes(&self) -> u64 {
        self.0.remote_read_bytes
    }

    /// Origin requests dispatched on this connection.
    #[must_use]
    pub const fn remote_requests(&self) -> u64 {
        self.0.remote_requests
    }

    /// Internal validation requests on this connection.
    #[must_use]
    pub const fn validation_requests(&self) -> u64 {
        self.0.validation_requests
    }

    /// Entries removed for space by this connection.
    #[must_use]
    pub const fn evictions(&self) -> u64 {
        self.0.evictions
    }

    /// Completed origin responses left uncached by this connection.
    #[must_use]
    pub const fn bypasses(&self) -> u64 {
        self.0.bypasses
    }
}

/// Counts from one explicit eviction or clear. Physical removal may follow later.
#[derive(Debug)]
pub struct CacheRemoval(s3::CacheRemoval);

impl CacheRemoval {
    /// Number of detached responses.
    #[must_use]
    pub const fn entries_removed(&self) -> u64 {
        self.0.entries_removed
    }

    /// Bytes awaiting guarded reclamation at retirement.
    #[must_use]
    pub const fn bytes_retired(&self) -> u64 {
        self.0.bytes_retired
    }

    /// Protected snapshots retained.
    #[must_use]
    pub const fn entries_skipped(&self) -> u64 {
        self.0.entries_skipped
    }
}

macro_rules! cache_input {
    ($input:ident, $builder:ident) => {
        /// A literal key in the bound bucket.
        #[derive(Debug, Clone)]
        pub struct $input(ObjectRef);

        impl $input {
            /// Select the bucket and key.
            #[must_use]
            pub fn builder(bucket: impl Into<String>, key: impl Into<String>) -> $builder {
                $builder {
                    bucket: bucket.into(),
                    key: key.into(),
                }
            }

            /// Bound bucket name.
            #[must_use]
            pub fn bucket(&self) -> &str {
                self.0.bucket()
            }

            /// Literal object key.
            #[must_use]
            pub fn key(&self) -> &str {
                self.0.key()
            }
        }

        /// Builder for a cache operation on one object.
        #[derive(Debug, Clone)]
        pub struct $builder {
            bucket: String,
            key: String,
        }

        impl $builder {
            /// # Errors
            /// Rejects invalid bucket names or object keys before I/O.
            pub fn build(self) -> Result<$input, StorageError> {
                ObjectRef::new(&self.bucket, &self.key).map($input)
            }
        }
    };
}

cache_input!(PinObjectInput, PinObjectInputBuilder);
cache_input!(UnpinObjectInput, UnpinObjectInputBuilder);
cache_input!(EvictObjectInput, EvictObjectInputBuilder);

fn cache_error(error: s3::Error) -> StorageError {
    if let s3::Error::Local(_) = error {
        return StorageError::from_s3_write(error);
    }

    // Only pinning contacts the origin, before the local swap.
    let mut failure = StorageError::from_s3(error);
    failure.mutation_outcome = Some(crate::MutationOutcome::NotCommitted);
    failure
}

impl S3Store {
    /// Read local accounting without accessing S3.
    ///
    /// # Errors
    /// Reports connection or storage failures.
    pub async fn get_cache_stats(&self) -> Result<CacheStats, StorageError> {
        self.connection
            .get_cache_stats()
            .await
            .map(CacheStats)
            .map_err(StorageError::from_s3)
    }

    /// Protect the current complete representation after strict validation.
    ///
    /// # Errors
    /// Reports scope, origin, integrity and capacity failures. A failed
    /// replacement preserves the previous pin.
    pub async fn pin_object(&self, input: PinObjectInput) -> Result<(), StorageError> {
        let (bucket, key) = input.0.into_core();

        self.connection
            .pin_object(ReadRequest::new(bucket, key, None))
            .await
            .map_err(cache_error)
    }

    /// Release a pin, if present.
    ///
    /// # Errors
    /// Reports scope, connection or storage failures.
    pub async fn unpin_object(&self, input: UnpinObjectInput) -> Result<(), StorageError> {
        self.connection
            .unpin_object(input.bucket(), input.key().to_owned())
            .await
            .map_err(cache_error)
    }

    /// Retire eligible responses for a key without contacting S3.
    ///
    /// # Errors
    /// Reports scope, connection or storage failures.
    pub async fn evict_object(
        &self,
        input: EvictObjectInput,
    ) -> Result<CacheRemoval, StorageError> {
        self.connection
            .evict_object(input.bucket(), input.key().to_owned())
            .await
            .map(CacheRemoval)
            .map_err(cache_error)
    }

    /// Fence earlier fills and retire replaceable entries in bounded pages.
    ///
    /// # Errors
    /// Reports connection or storage failures.
    pub async fn clear_cache(&self) -> Result<CacheRemoval, StorageError> {
        self.connection
            .clear_cache()
            .await
            .map(CacheRemoval)
            .map_err(cache_error)
    }
}
