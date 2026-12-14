//! Mutation intent, protection and explicit reclamation share the fill ledger.

use rusqlite::{OptionalExtension, Transaction, params};

use super::{
    BlobId, CacheRemoval, Epoch, MetadataDatabase, Observation, OperationError, OperationFailure,
    Validation, bytes, epoch, retire,
};
use crate::object::{ByteLength, ByteRange, ReadConditionFailure, ReadConditions};
use crate::s3::Facts;
use crate::{CacheValidators, MetadataError, MutationOutcome};

impl MetadataDatabase {
    pub(crate) fn has_mutations(&self) -> Result<bool, MetadataError> {
        Ok(self
            .connection
            .prepare("SELECT 1 FROM cache_keys WHERE mutation_id IS NOT NULL")?
            .exists([])?)
    }

    // Exclusive store use proves that no writer can still settle these intents.
    // The origin may still commit, so keep the key fenced against cache reuse.
    pub(crate) fn recover_mutations(&mut self) -> Result<(), OperationError> {
        self.write(|tx| {
            tx.execute(
                "UPDATE cache_keys SET epoch = epoch + 1, mutation_id = NULL, uncertain = 1
                 WHERE mutation_id IS NOT NULL",
                [],
            )?;

            Ok(())
        })
    }

    pub(crate) fn begin_mutation(&mut self, key: &str, id: [u8; 16]) -> Result<(), OperationError> {
        #[cfg(test)]
        let _scope = crate::protocol_fault::Scope::enter("s3.mutation");

        self.write(|tx| {
            super::delivery::check_mutation(tx, key)?;

            let changed = tx.execute(
                "INSERT INTO cache_keys (key, epoch, mutation_id) VALUES (?1, 1, ?2)
                 ON CONFLICT(key) DO UPDATE SET epoch = epoch + 1, mutation_id = excluded.mutation_id
                 WHERE mutation_id IS NULL",
                params![key.as_bytes(), id.as_slice()],
            )?;

            if changed != 1 {
                return Err(busy());
            }

            Ok(())
        })
    }

    pub(crate) fn finish_mutation(
        &mut self,
        key: &str,
        id: [u8; 16],
        outcome: MutationOutcome,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            let changed = tx.execute(
                "UPDATE cache_keys SET epoch = epoch + 1, mutation_id = NULL,
                 uncertain = uncertain OR ?3 WHERE key = ?1 AND mutation_id = ?2",
                params![
                    key.as_bytes(),
                    id.as_slice(),
                    outcome == MutationOutcome::Unknown
                ],
            )?;

            if changed != 1 {
                return Err(busy());
            }

            if outcome == MutationOutcome::NotCommitted {
                // A failed condition still requires revalidation on the next read.
                tx.execute(
                    "UPDATE cache_entries SET response_json = NULL WHERE key = ?1",
                    [key.as_bytes()],
                )?;

                return Ok(());
            }

            invalidate(tx, key)
        })
    }

    // A definitive denial or conflicting representation also rules out relaxed
    // reuse of other selectors. Do not clear an outstanding mutation intent.
    pub(crate) fn observe_cache(
        &mut self,
        selection: &super::Selection,
        observed: Observation,
        claim: Option<super::Claim>,
        incumbent: bool,
    ) -> Result<Option<Epoch>, OperationError> {
        self.write(|tx| {
            let key = &selection.key;
            let before = epoch(tx, key)?;

            // A concurrent eviction can supersede the fill, but cannot undo
            // evidence that this write-back key already exists.
            if incumbent {
                super::local::record_incumbent(tx, key)?;
            }

            if before.is_none() || claim.is_some_and(|claim| Some(claim.epoch) != before) {
                return Ok(None);
            }

            let consistent = match observed {
                Observation::Validated(validation) => {
                    // A delayed GET cannot retire a response published since its lookup.
                    if let Some(claim) = claim
                        && super::current(tx, selection)? != claim.predecessor
                    {
                        return Ok(None);
                    }

                    let conflict = validation.conflicts(tx, key)?;

                    // HEAD and a switch between whole and ranged reads have no
                    // shared predecessor. Fence the pending fill even if this
                    // reader closes early. Parallel ranges can fill independently.
                    let pending = tx
                        .prepare_cached(
                            "SELECT 1 FROM blobs WHERE gc_pending = 1 AND state = 'reserved'
                             AND write_kind = 'cache_fill' AND target_key = ?1
                             AND (?2 OR (selector = '' AND ?3 <> '')
                                  OR (selector <> '' AND ?3 = ''))",
                        )?
                        .exists(params![key.as_bytes(), claim.is_none(), selection.selector])?;

                    if pending && !conflict {
                        advance(tx, key)?;
                    }

                    !conflict
                }
                // A compatible error preserves the existing snapshot without
                // extending its freshness or authorizing this read.
                Observation::NotModified {
                    conditions,
                    validators,
                } => {
                    cached_facts(tx, key)?.is_some_and(|facts| {
                        // A wildcard can match both the old and the new object.
                        validators.is_none_or(|value| compatible(&value, &facts))
                            && conditions.evaluate(&facts.etag, facts.last_modified)
                                == Err(ReadConditionFailure::NotModified)
                    })
                }
                Observation::InvalidRange { conditions, range } => {
                    let total: Option<i64> = tx.query_row(
                        "SELECT max(total_length) FROM cache_entries WHERE key = ?1",
                        [key.as_bytes()],
                        |row| row.get(0),
                    )?;

                    // Range selection follows successful precondition checks.
                    let unsatisfiable = total
                        .and_then(|value| ByteLength::from_stored(value).ok())
                        .is_some_and(|length| range.select(length).is_err());

                    unsatisfiable
                        && (conditions == ReadConditions::default()
                            || cached_facts(tx, key)?.is_some_and(|facts| {
                                conditions
                                    .evaluate(&facts.etag, facts.last_modified)
                                    .is_ok()
                            }))
                }
                Observation::Invalidate => false,
            };

            if !consistent {
                advance(tx, key)?;
                invalidate(tx, key)?;
            }

            epoch(tx, key)
        })
    }

    pub(crate) fn pin_cache(
        &mut self,
        key: &str,
        id: BlobId,
        expected: Epoch,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            super::delivery::check_mutation(tx, key)?;

            if epoch(tx, key)? != Some(expected) {
                return Err(busy());
            }

            release(tx, key)?;

            let inserted = tx.execute(
                "INSERT INTO cache_pins (key, blob_id, response_json)
                 SELECT key, blob_id, response_json FROM cache_entries
                 WHERE key = ?1 AND selector = '' AND blob_id = ?2 AND response_json IS NOT NULL",
                params![key.as_bytes(), id.as_bytes().as_slice()],
            )?;

            if inserted != 1 {
                return Err(busy());
            }

            Ok(())
        })
    }

    pub(crate) fn unpin_cache(&mut self, key: &str) -> Result<(), OperationError> {
        self.write(|tx| release(tx, key))
    }

    pub(crate) fn begin_removal(
        &mut self,
        key: Option<&str>,
    ) -> Result<(i64, u64), OperationError> {
        self.write(|tx| {
            if let Some(key) = key {
                advance(tx, key)?;
            } else {
                tx.execute(
                    "UPDATE cache_metadata SET clear_epoch = clear_epoch + 1 WHERE singleton_id = 1",
                    [],
                )?;
            }

            Ok(tx.query_row(
                "SELECT coalesce(max(row_id), 0),
                   (SELECT count(*) FROM cache_pins WHERE ?1 IS NULL OR key = ?1)
                   + (SELECT count(*) FROM deliveries
                      WHERE terminal_sequence IS NULL AND (?1 IS NULL OR key = ?1))
                 FROM cache_entries",
                [key.map(str::as_bytes)],
                |row| Ok((row.get(0)?, bytes(row, 1)?)),
            )?)
        })
    }

    pub(crate) fn remove_page(
        &mut self,
        key: Option<&str>,
        upper: i64,
    ) -> Result<CacheRemoval, OperationError> {
        self.write(|tx| {
            let mut statement = tx.prepare_cached(
                "SELECT e.blob_id, e.end_byte - e.first_byte FROM cache_entries e
                 WHERE e.row_id <= ?1 AND (?2 IS NULL OR e.key = ?2)
                 AND NOT EXISTS (SELECT 1 FROM cache_pins p WHERE p.blob_id = e.blob_id)
                 ORDER BY e.row_id LIMIT ?3",
            )?;

            let entries = statement
                .query_map(
                    params![upper, key.map(str::as_bytes), super::REMOVAL_PAGE_SIZE],
                    |row| Ok((BlobId::from_bytes(row.get(0)?), bytes(row, 1)?)),
                )?
                .collect::<Result<Vec<_>, _>>()?;

            let mut removed = CacheRemoval::default();

            for (id, length) in entries {
                retire(tx, id)?;
                removed.entries_removed += 1;
                removed.bytes_retired += length;
            }

            Ok(removed)
        })
    }
}

// A 304 can omit policy fields. Compare the ones it actually supplies.
fn compatible(validators: &CacheValidators, facts: &Facts) -> bool {
    let fields = facts.representation.fields();

    validators.etag == facts.etag
        && (validators.cache_control.is_none() || validators.cache_control == fields.cache_control)
        && (validators.expires.is_none() || validators.expires == fields.expires)
}

impl Validation {
    pub(super) fn conflicts(self, tx: &Transaction<'_>, key: &str) -> Result<bool, OperationError> {
        // The same bytes can acquire a stricter revalidation policy.
        if (self.validators.cache_control.is_some() || self.validators.expires.is_some())
            && let Some(previous) = cached_facts(tx, key)?
            && !compatible(&self.validators, &previous)
        {
            return Ok(true);
        }

        // Only a full response owns a payload checksum. Missing evidence
        // for this algorithm does not contradict a different checksum.
        let (algorithm, checksum) = self.checksum.unzip();

        Ok(tx
            .prepare_cached(
                "SELECT 1 FROM cache_entries WHERE key = ?1 AND
                 (etag <> ?2 OR version_id IS NOT ?3 OR total_length <> ?4
                  OR (selector = '' AND ?5 IS NOT NULL
                      AND json_extract(checksums_json, '$.' || ?5) <> ?6))
                 LIMIT 1",
            )?
            .exists(params![
                key.as_bytes(),
                self.validators.etag,
                self.version_id,
                super::stored(self.total)?,
                algorithm,
                checksum,
            ])?)
    }
}

fn cached_facts(tx: &Transaction<'_>, key: &str) -> Result<Option<Facts>, OperationError> {
    let cached = tx
        .query_row(
            "SELECT selector, response_json FROM cache_entries
             WHERE key = ?1 AND response_json IS NOT NULL ORDER BY selector LIMIT 1",
            [key.as_bytes()],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;

    Ok(cached.and_then(|(selector, response)| {
        let range = ByteRange::parse(&selector).ok();
        Facts::cached(&response, range.as_ref())
    }))
}

fn release(tx: &Transaction<'_>, key: &str) -> Result<(), OperationError> {
    let old = tx
        .query_row(
            "DELETE FROM cache_pins WHERE key = ?1 RETURNING blob_id",
            [key.as_bytes()],
            |row| row.get::<_, [u8; 16]>(0),
        )
        .optional()?;

    if let Some(id) = old {
        let online = tx
            .prepare_cached("SELECT 1 FROM cache_entries WHERE blob_id = ?1")?
            .exists([id.as_slice()])?;

        if !online {
            retire(tx, BlobId::from_bytes(id))?;
        }
    }

    Ok(())
}

pub(super) fn advance(tx: &Transaction<'_>, key: &str) -> Result<(), OperationError> {
    tx.execute(
        "INSERT INTO cache_keys (key, epoch) VALUES (?1, 1)
         ON CONFLICT(key) DO UPDATE SET epoch = epoch + 1",
        [key.as_bytes()],
    )?;

    Ok(())
}

pub(super) fn invalidate(tx: &Transaction<'_>, key: &str) -> Result<(), OperationError> {
    tx.execute("DELETE FROM cache_entries WHERE key = ?1", [key.as_bytes()])?;

    tx.execute(
        "UPDATE blobs SET state = 'deleting', gc_pending = 1, block_digests = NULL
         WHERE target_key = ?1 AND state = 'ready' AND write_kind = 'cache_fill'
         AND NOT EXISTS (SELECT 1 FROM cache_pins WHERE blob_id = blobs.blob_id)
         AND NOT EXISTS (SELECT 1 FROM local_parts WHERE blob_id = blobs.blob_id)",
        [key.as_bytes()],
    )?;

    Ok(())
}

fn busy() -> OperationError {
    OperationError::new(OperationFailure::StoreBusy)
}
