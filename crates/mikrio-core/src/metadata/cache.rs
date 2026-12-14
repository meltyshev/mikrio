//! An exact response mapping and its single guarded payload charge.

use std::collections::BTreeMap;

use rusqlite::{Connection, OptionalExtension, Transaction, params};

use super::{MetadataDatabase, MetadataError, decode_error, now};
use crate::object::{ByteRange, ReadConditions};
use crate::s3::{Binding, CacheRemoval, CacheStats, Facts, WriteMode};
use crate::{BlobId, CacheValidators, OpenError, OpenFailure, OperationError, OperationFailure};

pub(crate) mod delivery;
pub(crate) mod local;
mod retention;

pub(crate) const REMOVAL_PAGE_SIZE: u32 = 128;

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(crate) struct Selection {
    pub key: String,
    pub selector: String,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Epoch {
    directory: i64,
    key: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct Claim {
    pub epoch: Epoch,
    pub predecessor: Option<BlobId>,
}

pub(crate) struct Validation {
    validators: CacheValidators,
    version_id: Option<String>,
    total: u64,
    checksum: Option<(String, String)>,
}

impl From<&Facts> for Validation {
    fn from(facts: &Facts) -> Self {
        let checksum = facts
            .checksums
            .first_key_value()
            .filter(|_| facts.content_range.is_none())
            .map(|(algorithm, value)| (algorithm.clone(), value.clone()));

        Self {
            validators: CacheValidators::new(&facts.etag, &facts.representation),
            version_id: facts.version_id.clone(),
            total: facts.total,
            checksum,
        }
    }
}

pub(crate) enum Observation {
    Validated(Validation),
    NotModified {
        conditions: ReadConditions,
        validators: Option<Box<CacheValidators>>,
    },
    InvalidRange {
        conditions: ReadConditions,
        range: ByteRange,
    },
    Invalidate,
}

pub(crate) struct Entry {
    pub response: Option<String>,
    pub blob_id: BlobId,
    pub total: u64,
    pub offset: u64,
    pub length: u64,
    pub etag: String,
    pub version_id: Option<String>,
    pub checksums: BTreeMap<String, String>,
    pub digests: Vec<u8>,
}

pub(crate) enum Admission {
    Reserved,
    Full,
    Evicted(BlobId),
}

pub(super) fn initialize(tx: &Transaction<'_>, binding: &Binding) -> Result<(), MetadataError> {
    tx.execute(
        "INSERT INTO cache_metadata (singleton_id, partition, authority, bucket,
         expected_bucket_owner, write_mode, capacity_bytes, min_free_bytes)
         VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            binding.partition,
            binding.authority,
            binding.bucket,
            binding.expected_bucket_owner,
            binding.write_mode.as_str(),
            binding.capacity_bytes.map(stored).transpose()?,
            binding.min_free_bytes.map(stored).transpose()?
        ],
    )?;

    Ok(())
}

pub(super) fn binding(connection: &Connection, region: &str) -> Result<Binding, MetadataError> {
    let (partition, authority, bucket, expected_bucket_owner, mode, capacity, floor) = connection
        .query_row(
            "SELECT partition, authority, bucket, expected_bucket_owner, write_mode,
                    capacity_bytes, min_free_bytes
             FROM cache_metadata WHERE singleton_id = 1 AND reserved_bytes >= 0
             AND resident_bytes >= 0 AND retired_bytes >= 0
             AND capacity_bytes - reserved_bytes - resident_bytes >= retired_bytes",
            [],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get::<_, String>(4)?,
                    bytes(row, 5)?,
                    bytes(row, 6)?,
                ))
            },
        )
        .map_err(decode_error)?;

    let binding = Binding {
        partition,
        authority,
        bucket,
        expected_bucket_owner,
        write_mode: match mode.as_str() {
            "WriteThrough" => WriteMode::WriteThrough,
            "WriteBack" => WriteMode::WriteBack,
            _ => return Err(MetadataError::Corrupt("invalid S3 write mode")),
        },
        region: region.to_owned(),
        capacity_bytes: Some(capacity),
        min_free_bytes: Some(floor),
    };

    binding
        .validate()
        .map_err(|_| MetadataError::Corrupt("invalid S3 binding"))?;

    Ok(binding)
}

impl MetadataDatabase {
    pub(crate) fn resize_cache(&mut self, request: &Binding) -> Result<(), OpenError> {
        let changed = self
            .write(|tx| {
                Ok(tx.execute(
                    "UPDATE cache_metadata SET capacity_bytes = coalesce(?1, capacity_bytes),
                     min_free_bytes = coalesce(?2, min_free_bytes) WHERE singleton_id = 1
                     AND coalesce(?1, capacity_bytes) - resident_bytes - reserved_bytes >= retired_bytes",
                    params![
                        request.capacity_bytes.map(stored).transpose()?,
                        request.min_free_bytes.map(stored).transpose()?
                    ],
                )?)
            })
            .map_err(|error| OpenError::caused(OpenFailure::IoError, error))?;

        if changed != 1 {
            return Err(OpenError::new(OpenFailure::CapacityExceeded));
        }

        Ok(())
    }

    pub(crate) fn cache_stats(&mut self) -> Result<CacheStats, OperationError> {
        self.read(usage)
    }

    pub(crate) fn cache_entry(
        &mut self,
        selection: &Selection,
        pin: bool,
    ) -> Result<Option<(Epoch, Option<Entry>)>, OperationError> {
        self.read(|tx| {
            if pin {
                delivery::check_mutation(tx, &selection.key)?;
            }

            let Some(epoch) = epoch(tx, &selection.key)? else {
                return Ok(None);
            };

            let row = tx.query_row(
                "SELECT e.blob_id, e.total_length, e.first_byte, e.end_byte, e.etag, e.version_id,
                        e.checksums_json, b.block_digests, b.byte_length,
                        CASE WHEN e.validated_epoch >= (SELECT offline_epoch FROM cache_metadata)
                             THEN e.response_json END
                 FROM cache_entries e JOIN blobs b ON b.blob_id = e.blob_id AND b.state = 'ready'
                 WHERE e.key = ?1 AND e.selector = ?2
                   AND b.target_key = e.key AND b.selector = e.selector",
                params![selection.key.as_bytes(), selection.selector],
                |row| {
                    Ok((
                        row.get::<_, [u8; 16]>(0)?,
                        bytes(row, 1)?,
                        bytes(row, 2)?,
                        bytes(row, 3)?,
                        row.get(4)?,
                        row.get(5)?,
                        row.get::<_, String>(6)?,
                        row.get::<_, Vec<u8>>(7)?,
                        bytes(row, 8)?,
                        row.get(9)?,
                    ))
                },
            ).optional().map_err(decode_error)?;

            let Some((
                id,
                total,
                offset,
                end,
                etag,
                version_id,
                checksums,
                digests,
                length,
                response,
            )) = row
            else {
                return Ok(Some((epoch, None)));
            };

            if end > total
                || end.checked_sub(offset) != Some(length)
                || length > crate::object::PUT_MAX_BYTES
                || u64::try_from(digests.len()).ok() != Some(length.div_ceil(1 << 20) * 32)
            {
                return Err(corrupt());
            }

            Ok(Some((
                epoch,
                Some(Entry {
                    response,
                    blob_id: BlobId::from_bytes(id),
                    total,
                    offset,
                    length,
                    etag,
                    version_id,
                    checksums: serde_json::from_str(&checksums).map_err(|_| corrupt())?,
                    digests,
                }),
            )))
        })
    }

    pub(crate) fn touch_cache(
        &mut self,
        selection: &Selection,
        blob_id: BlobId,
        expected: Epoch,
        response: Option<&str>,
    ) -> Result<bool, OperationError> {
        self.write(|tx| {
            if epoch(tx, &selection.key)? != Some(expected) {
                return Ok(false);
            }

            let changed = tx.execute(
                "UPDATE cache_entries SET last_used = (SELECT max(last_used) + 1 FROM cache_entries),
                 response_json = coalesce(?4, response_json),
                 validated_epoch = CASE WHEN ?4 IS NULL THEN validated_epoch ELSE ?5 END
                 WHERE key = ?1 AND selector = ?2 AND blob_id = ?3",
                params![
                    selection.key.as_bytes(),
                    selection.selector,
                    blob_id.as_bytes().as_slice(),
                    response,
                    expected.directory,
                ],
            )?;

            Ok(changed == 1)
        })
    }

    pub(crate) fn reserve_cache(
        &mut self,
        selection: &Selection,
        claim: Claim,
        blob_id: BlobId,
        length: u64,
        free: u64,
    ) -> Result<Admission, OperationError> {
        self.write(|tx| {
            if !claim.matches(tx, selection)? {
                return Err(OperationError::new(OperationFailure::StoreBusy));
            }

            reserve(tx, selection, None, blob_id, length, free)
        })
    }

    pub(crate) fn publish_cache(
        &mut self,
        selection: &Selection,
        claim: Claim,
        blob_id: BlobId,
        facts: &Facts,
        digests: &[u8],
    ) -> Result<bool, OperationError> {
        let checksums = serde_json::to_string(&facts.checksums).map_err(|_| corrupt())?;
        let validation = Validation::from(facts);

        self.write(|tx| {
            // A different selector can have finished while this body was streaming.
            if !claim.matches(tx, selection)? || validation.conflicts(tx, &selection.key)? {
                retire(tx, blob_id)?;
                return Ok(false);
            }

            if let Some(old) = claim.predecessor {
                retire(tx, old)?;
            }

            let changed = tx.execute(
                "UPDATE blobs SET state = 'ready', gc_pending = 0, block_digests = ?2
                 WHERE blob_id = ?1 AND state = 'reserved' AND target_key = ?3 AND selector = ?4
                 AND byte_length = ?5",
                params![
                    blob_id.as_bytes().as_slice(),
                    digests,
                    selection.key.as_bytes(),
                    selection.selector,
                    stored(facts.content_length)?,
                ],
            )?;

            if changed != 1 {
                return Err(corrupt());
            }

            tx.execute(
                "INSERT INTO cache_entries (key, selector, blob_id, total_length, first_byte, end_byte,
                 etag, version_id, checksums_json, response_json, validated_epoch, last_used)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11,
                         (SELECT coalesce(max(last_used), 0) + 1 FROM cache_entries))",
                params![
                    selection.key.as_bytes(),
                    selection.selector,
                    blob_id.as_bytes().as_slice(),
                    stored(facts.total)?,
                    stored(facts.offset)?,
                    stored(facts.offset + facts.content_length)?,
                    facts.etag,
                    facts.version_id,
                    checksums,
                    facts.response,
                    claim.epoch.directory,
                ],
            )?;

            Ok(true)
        })
    }

    pub(crate) fn retire_cache(&mut self, blob_id: BlobId) -> Result<(), OperationError> {
        self.write(|tx| retire(tx, blob_id))
    }

    // Only the exclusive shard owner may treat a reservation as abandoned.
    pub(super) fn mark_cache_blob(&mut self, blob_id: BlobId) -> Result<bool, OperationError> {
        self.write(|tx| {
            let id = blob_id.as_bytes().as_slice();

            if tx
                .prepare_cached(
                    "SELECT 1 FROM cache_entries WHERE blob_id = ?1
                    UNION ALL SELECT 1 FROM cache_pins WHERE blob_id = ?1
                    UNION ALL SELECT 1 FROM deliveries WHERE blob_id = ?1
                    UNION ALL SELECT 1 FROM local_parts WHERE blob_id = ?1",
                )?
                .exists([id])?
            {
                return Ok(false);
            }

            let state: Option<String> = tx
                .query_row(
                    "SELECT state FROM blobs WHERE blob_id = ?1 AND shard = ?2 AND gc_pending = 1",
                    params![id, blob_id.shard()],
                    |row| row.get(0),
                )
                .optional()?;

            match state.as_deref() {
                Some("reserved") => retire(tx, blob_id)?,
                Some("deleting") => {}
                None => return Ok(false),
                Some(_) => return Err(corrupt()),
            }

            Ok(true)
        })
    }

    pub(super) fn finish_cache_blob(&mut self, blob_id: BlobId) -> Result<(), OperationError> {
        self.write(|tx| {
            tx.execute(
                "DELETE FROM blobs WHERE blob_id = ?1 AND state = 'deleting'
                 AND NOT EXISTS (SELECT 1 FROM cache_entries WHERE blob_id = ?1)
                 AND NOT EXISTS (SELECT 1 FROM cache_pins WHERE blob_id = ?1)
                 AND NOT EXISTS (SELECT 1 FROM deliveries WHERE blob_id = ?1)
                 AND NOT EXISTS (SELECT 1 FROM local_parts WHERE blob_id = ?1)",
                [blob_id.as_bytes().as_slice()],
            )?;

            Ok(())
        })
    }
}

fn epoch(tx: &Transaction<'_>, key: &str) -> Result<Option<Epoch>, OperationError> {
    Ok(tx
        .query_row(
            "SELECT clear_epoch, coalesce(epoch, 0) FROM cache_metadata
             LEFT JOIN cache_keys ON key = ?1 WHERE singleton_id = 1
             AND mutation_id IS NULL AND coalesce(uncertain, 0) = 0
             AND NOT EXISTS (SELECT 1 FROM deliveries d WHERE d.key = ?1 AND d.uncertain = 1)",
            [key.as_bytes()],
            |row| {
                Ok(Epoch {
                    directory: row.get(0)?,
                    key: row.get(1)?,
                })
            },
        )
        .optional()?)
}

impl Claim {
    fn matches(self, tx: &Transaction<'_>, selection: &Selection) -> Result<bool, OperationError> {
        Ok(epoch(tx, &selection.key)? == Some(self.epoch)
            && current(tx, selection)? == self.predecessor)
    }
}

fn current(tx: &Transaction<'_>, selection: &Selection) -> Result<Option<BlobId>, OperationError> {
    Ok(tx
        .query_row(
            "SELECT blob_id FROM cache_entries WHERE key = ?1 AND selector = ?2",
            params![selection.key.as_bytes(), selection.selector],
            |row| row.get(0),
        )
        .optional()?
        .map(BlobId::from_bytes))
}

fn retire(tx: &Transaction<'_>, blob_id: BlobId) -> Result<(), OperationError> {
    let id = blob_id.as_bytes().as_slice();
    tx.execute("DELETE FROM cache_entries WHERE blob_id = ?1", [id])?;

    tx.execute(
        "UPDATE blobs SET state = 'deleting', gc_pending = 1, block_digests = NULL
         WHERE blob_id = ?1 AND state IN ('ready', 'reserved')
         AND NOT EXISTS (SELECT 1 FROM cache_pins WHERE blob_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM deliveries WHERE blob_id = ?1)
         AND NOT EXISTS (SELECT 1 FROM local_parts WHERE blob_id = ?1)",
        [id],
    )?;

    Ok(())
}

fn corrupt() -> OperationError {
    OperationError::new(OperationFailure::StoreCorrupt)
}

fn bytes(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<u64> {
    let value = row.get::<_, i64>(index)?;
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(index, value))
}

fn stored(value: u64) -> Result<i64, MetadataError> {
    i64::try_from(value).map_err(|_| MetadataError::Corrupt("cache length overflow"))
}

fn usage(tx: &Transaction<'_>) -> Result<CacheStats, OperationError> {
    Ok(tx.query_row(
        "SELECT capacity_bytes, resident_bytes, reserved_bytes, retired_bytes,
            (SELECT coalesce(sum(byte_length), 0) FROM cache_pins JOIN blobs USING (blob_id)),
            (SELECT coalesce(sum(byte_length), 0) FROM deliveries WHERE terminal_sequence IS NULL)
            + (SELECT coalesce(sum(byte_length), 0) FROM local_parts JOIN blobs USING (blob_id))
         FROM cache_metadata WHERE singleton_id = 1",
        [],
        |row| {
            let resident_bytes = bytes(row, 1)?;
            let pinned_bytes = bytes(row, 4)?;
            let delivery_bytes = bytes(row, 5)?;

            let evictable_bytes = resident_bytes
                .checked_sub(pinned_bytes)
                .and_then(|remaining| remaining.checked_sub(delivery_bytes))
                .ok_or(rusqlite::Error::InvalidQuery)?;

            Ok(CacheStats {
                capacity_bytes: bytes(row, 0)?,
                resident_bytes,
                pinned_bytes,
                delivery_bytes,
                evictable_bytes,
                reserved_bytes: bytes(row, 2)?,
                retired_bytes: bytes(row, 3)?,
                ..CacheStats::default()
            })
        },
    )?)
}

fn reserve(
    tx: &Transaction<'_>,
    selection: &Selection,
    delivery_id: Option<&str>,
    blob_id: BlobId,
    length: u64,
    free: u64,
) -> Result<Admission, OperationError> {
    let (capacity, floor, resident, reserved, retired) = tx.query_row(
        "SELECT capacity_bytes, min_free_bytes, resident_bytes, reserved_bytes, retired_bytes
         FROM cache_metadata WHERE singleton_id = 1",
        [],
        |row| {
            Ok((
                bytes(row, 0)?,
                bytes(row, 1)?,
                bytes(row, 2)?,
                bytes(row, 3)?,
                bytes(row, 4)?,
            ))
        },
    )?;

    let available = capacity
        .checked_sub(reserved)
        .and_then(|bytes| bytes.checked_sub(retired))
        .and_then(|bytes| bytes.checked_sub(resident))
        .ok_or_else(corrupt)?;

    let required = floor.saturating_add(reserved).saturating_add(length);
    let reclaim = length
        .saturating_sub(available)
        .max(required.saturating_sub(free));

    if reclaim > 0 {
        // Check both limits before retiring any entry. Pins and pending writes stay charged.
        if reclaim > resident || reclaim > usage(tx)?.evictable_bytes {
            return Ok(Admission::Full);
        }

        let victim: Option<[u8; 16]> = tx
            .query_row(
                "SELECT blob_id FROM cache_entries e WHERE end_byte > first_byte
                 AND NOT EXISTS (SELECT 1 FROM cache_pins p WHERE p.blob_id = e.blob_id)
                 ORDER BY last_used, row_id LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?;

        let Some(victim) = victim else {
            return Ok(Admission::Full);
        };

        let victim = BlobId::from_bytes(victim);
        retire(tx, victim)?;
        return Ok(Admission::Evicted(victim));
    }

    tx.execute(
        "INSERT INTO blobs (blob_id, shard, write_kind, target_key, selector, state,
             byte_length, created_at_ms, gc_pending, delivery_id)
         VALUES (?1, ?2, ?7, ?3, ?4, 'reserved', ?5, ?6, 1, ?8)",
        params![
            blob_id.as_bytes().as_slice(),
            blob_id.shard(),
            selection.key.as_bytes(),
            selection.selector,
            stored(length)?,
            now()?.get(),
            if delivery_id.is_some() {
                "delivery"
            } else {
                "cache_fill"
            },
            delivery_id,
        ],
    )?;

    Ok(Admission::Reserved)
}
