//! Relaxed reuse is local to an open. Epoch checks and pin ownership are shared.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::{
    CacheRemoval, Entry, Epoch, Error, Facts, Freshness, Operation, ReadMode, ReadRequest,
    S3Connection,
};
use crate::metadata::cache::{Observation, REMOVAL_PAGE_SIZE};
use crate::{BlobId, OperationError, OperationFailure};

pub(super) struct Policy {
    freshness: Freshness,
    ttl: Option<Duration>,
    validated: Mutex<HashMap<[u8; 16], Instant>>,
}

impl Policy {
    pub(super) fn new(freshness: Freshness, ttl_seconds: Option<u64>) -> Self {
        Self {
            freshness,
            ttl: ttl_seconds.map(Duration::from_secs),
            validated: Mutex::default(),
        }
    }

    pub(super) fn remember(&self, id: BlobId, instant: Instant) {
        if self.ttl.is_some()
            && let Ok(mut validated) = self.validated.lock()
        {
            // Eviction of a timestamp only costs an additional validation.
            if validated.len() >= 4096 {
                validated.clear();
            }

            validated.insert(*id.as_bytes(), instant);
        }
    }

    fn fresh(&self, id: BlobId, now: Instant) -> bool {
        match self.freshness {
            Freshness::Strict => false,
            Freshness::Immutable => true,
            Freshness::Ttl => {
                let Ok(mut times) = self.validated.lock() else {
                    return false;
                };

                let elapsed = times
                    .get(id.as_bytes())
                    .and_then(|instant| now.checked_duration_since(*instant));

                if elapsed.zip(self.ttl).is_some_and(|(age, ttl)| age < ttl) {
                    return true;
                }

                times.remove(id.as_bytes());
                false
            }
        }
    }

    pub(super) fn reuse(
        &self,
        entry: &Entry,
        request: &ReadRequest,
        checksums: bool,
        allow_unencrypted: bool,
    ) -> Option<Facts> {
        if !self.fresh(entry.blob_id, Instant::now()) {
            return None;
        }

        let mut facts = Facts::cached(entry.response.as_deref()?, request.range.as_ref())?;
        let fields = facts.representation.fields();

        // The origin may disclose a tag count to only some callers.
        if facts.tag_count.is_some() || fields.expires.is_some() {
            return None;
        }

        if fields.cache_control.as_deref().is_some_and(|value| {
            value.split(',').any(|item| {
                !matches!(
                    item.trim().to_ascii_lowercase().as_str(),
                    "public" | "private" | "immutable"
                )
            })
        }) {
            return None;
        }

        if checksums && facts.checksums.is_empty() && request.range.is_none() {
            return None;
        }

        if !checksums {
            facts.checksums.clear();
            facts.checksum_type = None;
        }

        facts.validate_entry(entry, request, allow_unencrypted)
    }
}

impl S3Connection {
    pub(super) async fn observe(
        &self,
        operation: &Arc<Operation>,
        request: &ReadRequest,
        result: Result<&Facts, &Error>,
        claim: Option<super::Claim>,
    ) -> Option<Epoch> {
        let selection = super::Selection::from(request);
        let write_back = self.write_mode == super::WriteMode::WriteBack;

        let (observed, exists) = match result {
            Ok(facts) if facts.eligible(self.origin.allow_unencrypted) => {
                (Observation::Validated(facts.into()), true)
            }
            // These responses establish existence even without a body.
            Err(Error::Service {
                status: 304,
                validators,
                ..
            }) => {
                let observed = Observation::NotModified {
                    conditions: request.conditions.clone(),
                    validators: validators.clone(),
                };

                (observed, true)
            }
            Err(Error::Service { status: 416, .. }) => {
                let observed = Observation::InvalidRange {
                    conditions: request.conditions.clone(),
                    range: request.range.clone()?,
                };

                (observed, true)
            }
            Ok(_) | Err(Error::Service { status: 412, .. }) => (Observation::Invalidate, true),
            Err(Error::Service {
                status: 401 | 403 | 404,
                ..
            }) => (Observation::Invalidate, false),
            Err(_) => return claim.map(|claim| claim.epoch),
        };

        let incumbent = write_back && exists;

        operation
            .cache(move |db| db.observe_cache(&selection, observed, claim, incumbent))
            .await
            .unwrap_or_default()
    }

    /// # Errors
    /// Requires a complete verified response and enough capacity for both generations.
    pub async fn pin_object(&self, request: ReadRequest) -> Result<(), Error> {
        self.check_read(&request)?;
        self.require_online()?;
        let key = request.key.as_str().to_owned();

        // The pin swap retains its own admission after the read body ends.
        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();
        let (_, mut body, selected) = Box::pin(self.read(request, ReadMode::Pin)).await?;

        while body
            .read_chunk(64 * 1024)
            .await
            .map_err(|error| OperationError::caused(OperationFailure::BodyReadFailed, error))?
            .is_some()
        {}

        let (id, epoch) = selected.ok_or(Error::CapacityExceeded)?;

        operation
            .commit_cache(move |db| db.pin_cache(&key, id, epoch))
            .await?;

        operation.state.context.wake_maintenance.notify_one();
        Ok(())
    }

    /// # Errors
    /// Reports scope and local storage failures.
    pub async fn unpin_object(&self, bucket: &str, key: String) -> Result<(), Error> {
        self.check_scope(bucket, None)?;
        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();

        operation
            .commit_cache(move |db| db.unpin_cache(&key))
            .await?;

        operation.state.context.wake_maintenance.notify_one();
        Ok(())
    }

    /// # Errors
    /// Reports scope and local storage failures. Never deletes origin data.
    pub async fn evict_object(&self, bucket: &str, key: String) -> Result<CacheRemoval, Error> {
        self.check_scope(bucket, None)?;
        self.remove(Some(key)).await
    }

    /// # Errors
    /// Reports local storage failures. Preserves protected snapshots.
    pub async fn clear_cache(&self) -> Result<CacheRemoval, Error> {
        self.remove(None).await
    }

    async fn remove(&self, key: Option<String>) -> Result<CacheRemoval, Error> {
        let operation = Arc::new(self.local.admit()?);
        let _cancellation = operation.cancel_on_drop();
        let target = key.clone();

        let (upper, entries_skipped) = operation
            .commit_cache(move |db| db.begin_removal(target.as_deref()))
            .await?;

        let mut removed = CacheRemoval {
            entries_skipped,
            ..CacheRemoval::default()
        };

        loop {
            let target = key.clone();

            let page = operation
                .commit_cache(move |db| db.remove_page(target.as_deref(), upper))
                .await
                .map_err(|error| {
                    if removed.entries_removed == 0 {
                        error
                    } else {
                        error.mutation(crate::MutationOutcome::Unknown)
                    }
                })?;

            removed.entries_removed += page.entries_removed;
            removed.bytes_retired += page.bytes_retired;

            if page.entries_removed < u64::from(REMOVAL_PAGE_SIZE) {
                operation.state.context.wake_maintenance.notify_one();
                return Ok(removed);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_is_fixed_per_validation_and_requires_known_elapsed_time() {
        let id = BlobId::from_bytes([7; 16]);
        let policy = Policy::new(Freshness::Ttl, Some(10));
        let now = Instant::now();
        let start = now + Duration::from_secs(1);
        assert!(!policy.fresh(id, start));
        policy.remember(id, start);
        assert!(!policy.fresh(id, now));
        assert!(!policy.fresh(id, start));
        policy.remember(id, start);
        assert!(policy.fresh(id, start + Duration::from_secs(9)));
        assert!(!policy.fresh(id, start + Duration::from_secs(10)));
        assert!(!Policy::new(Freshness::Ttl, Some(20)).fresh(id, start));
    }
}
