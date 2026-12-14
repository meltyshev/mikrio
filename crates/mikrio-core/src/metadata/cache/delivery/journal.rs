//! A claim alone cannot publish. Commit dispatch intent before the first
//! possible write, and retain earlier ambiguity across conditional retries.

use rusqlite::{OptionalExtension, Transaction, params};

use super::{
    BlobId, MAX_RETRY_MS, MetadataDatabase, OperationError, OperationFailure, bytes, corrupt,
    next_sequence, now, retention, retire,
};

#[derive(Clone, Copy)]
pub(crate) struct Claim {
    pub blob_id: BlobId,
    pub epoch: i64,
    pub number: u32,
}

pub(crate) struct Attempt {
    pub claim: Claim,
    pub delivery_id: String,
    pub key: String,
    pub length: u64,
    pub part_bytes: u64,
    pub digest: [u8; 32],
    pub token: [u8; 32],
    pub representation: Vec<u8>,
    pub uncertain: bool,
    pub upload_id: Option<String>,
    pub proof_reads: u32,
}

pub(crate) struct Proof {
    pub kind: &'static str,
    pub composite_sha256: Option<String>,
    pub etag: String,
    pub version_id: Option<String>,
    pub request_id: Option<String>,
}

pub(crate) enum Outcome {
    Confirmed(Proof),
    Conflict,
    TimedOut(i64),
    Failed {
        code: &'static str,
        uncertain: bool,
        retry_ms: Option<i64>,
        restart_upload: bool,
        orphan: bool,
    },
}

impl Claim {
    pub(super) fn check(self, tx: &Transaction<'_>) -> Result<String, OperationError> {
        tx.query_row(
            "SELECT delivery_id FROM deliveries WHERE blob_id = ?1 AND state = 'Uploading'
             AND attempts = ?2 AND worker_epoch = ?3
             AND worker_epoch = (SELECT worker_epoch FROM cache_metadata WHERE singleton_id = 1)",
            params![self.blob_id.as_bytes().as_slice(), self.number, self.epoch],
            |row| row.get(0),
        )
        .optional()?
        .ok_or_else(|| OperationError::new(OperationFailure::StoreBusy))
    }
}

impl MetadataDatabase {
    pub(crate) fn has_delivery_claim(&mut self) -> Result<bool, OperationError> {
        self.read(|tx| {
            Ok(tx
                .prepare_cached("SELECT 1 FROM deliveries WHERE state = 'Uploading'")?
                .exists([])?)
        })
    }

    // Only the exclusive delivery guard owner can retire a dead worker epoch.
    pub(crate) fn recover_deliveries(&mut self) -> Result<i64, OperationError> {
        self.write(|tx| {
            let epoch = tx.query_row(
                "UPDATE cache_metadata SET worker_epoch = worker_epoch + 1
                 WHERE singleton_id = 1 RETURNING worker_epoch",
                [],
                |row| row.get(0),
            )?;

            tx.execute(
                "UPDATE deliveries SET worker_epoch = NULL,
                 updated_at_ms = ?1, next_attempt_ms = ?1,
                 state = CASE WHEN uncertain THEN 'Uncertain' ELSE 'Pending' END,
                 last_error_code = CASE WHEN uncertain THEN 'ResponseLost' ELSE 'Interrupted' END,
                 orphan_risk = orphan_risk OR EXISTS (
                     SELECT 1 FROM delivery_attempts a WHERE a.delivery_id = deliveries.delivery_id
                     AND a.attempt = deliveries.attempts AND a.dispatch = 'Create'
                     AND NOT EXISTS (SELECT 1 FROM delivery_uploads u
                         WHERE u.delivery_id = deliveries.delivery_id AND u.cleanup_at_ms IS NULL))
                 WHERE state = 'Uploading'",
                [now()?.get()],
            )?;

            Ok(epoch)
        })
    }

    pub(crate) fn claim_delivery(&mut self, epoch: i64) -> Result<Option<Attempt>, OperationError> {
        let now_ms = now()?.get();

        // A server can request a long delay. Only a settlement timestamp in
        // the future establishes that the local clock moved back.
        let latest_ms = now_ms.saturating_add(i64::from(MAX_RETRY_MS));

        // Avoid taking a write lock on an idle directory.
        let due = self.read(|tx| {
            let mut statement = tx.prepare_cached(
                "SELECT 1 FROM deliveries WHERE next_attempt_ms <= ?1
                 OR (next_attempt_ms > ?2 AND updated_at_ms > ?1)",
            )?;

            Ok(statement.exists(params![now_ms, latest_ms])?)
        })?;

        if !due {
            return Ok(None);
        }

        #[cfg(test)]
        let _scope = crate::protocol_fault::Scope::enter("delivery.claim");

        self.write(|tx| {
            let delivery_id = tx
                .query_row(
                    "SELECT delivery_id FROM deliveries WHERE next_attempt_ms IS NOT NULL
                     AND (next_attempt_ms <= ?1 OR (next_attempt_ms > ?2 AND updated_at_ms > ?1))
                     ORDER BY next_attempt_ms, accepted_sequence LIMIT 1",
                    params![now_ms, latest_ms],
                    |row| row.get::<_, String>(0),
                )
                .optional()?;

            let Some(delivery_id) = delivery_id else {
                return Ok(None);
            };

            let changed = tx.execute(
                "UPDATE deliveries SET state = 'Uploading', worker_epoch = ?2,
                 updated_at_ms = ?3, next_attempt_ms = NULL, attempts = attempts + (1 - uncertain)
                 WHERE delivery_id = ?1 AND state IN ('Pending', 'RetryScheduled', 'Uncertain')
                 AND ?2 = (SELECT worker_epoch FROM cache_metadata WHERE singleton_id = 1)",
                params![delivery_id, epoch, now_ms],
            )?;

            if changed != 1 {
                return Err(OperationError::new(OperationFailure::StoreBusy));
            }

            tx.execute(
                "INSERT INTO delivery_attempts (delivery_id, attempt, worker_epoch, started_at_ms)
                 SELECT delivery_id, attempts, worker_epoch, updated_at_ms FROM deliveries
                 WHERE delivery_id = ?1 AND uncertain = 0",
                [&delivery_id],
            )?;

            let attempt = load(tx, delivery_id, epoch)?;

            if attempt.uncertain {
                tx.execute(
                    "UPDATE delivery_attempts SET proof_reads = proof_reads + 1
                     WHERE delivery_id = ?1 AND attempt = ?2",
                    params![attempt.delivery_id, attempt.claim.number],
                )?;
            }

            Ok(Some(attempt))
        })
    }

    pub(crate) fn conditional_retry(&mut self, claim: Claim) -> Result<Attempt, OperationError> {
        self.write(|tx| {
            let delivery_id = claim.check(tx)?;
            let now_ms = now()?.get();

            let changed = tx.execute(
                "UPDATE deliveries SET attempts = attempts + 1, updated_at_ms = ?2
                 WHERE delivery_id = ?1 AND uncertain = 1",
                params![delivery_id, now_ms],
            )?;

            if changed != 1 {
                return Err(corrupt());
            }

            tx.execute(
                "INSERT INTO delivery_attempts (delivery_id, attempt, worker_epoch, started_at_ms)
                 SELECT delivery_id, attempts, worker_epoch, updated_at_ms FROM deliveries
                 WHERE delivery_id = ?1",
                [&delivery_id],
            )?;

            load(tx, delivery_id, claim.epoch)
        })
    }

    pub(crate) fn dispatch_delivery(
        &mut self,
        claim: Claim,
        kind: &'static str,
    ) -> Result<(), OperationError> {
        #[cfg(test)]
        let _scope = crate::protocol_fault::Scope::enter("delivery.dispatch");

        self.write(|tx| {
            let delivery_id = claim.check(tx)?;
            let now_ms = now()?.get();

            if kind == "Complete" {
                let frozen = tx.execute(
                    "UPDATE delivery_uploads SET frozen = 1 WHERE delivery_id = ?1
                     AND cleanup_at_ms IS NULL AND NOT EXISTS (
                         SELECT 1 FROM delivery_parts p WHERE p.blob_id = ?2
                         AND (p.upload_id IS NOT delivery_uploads.upload_id OR p.etag IS NULL))",
                    params![delivery_id, claim.blob_id.as_bytes().as_slice()],
                )?;

                if frozen != 1 {
                    return Err(corrupt());
                }
            }

            let changed = tx.execute(
                "UPDATE delivery_attempts SET dispatch = ?3, dispatched_ms = ?4,
                 create_ms = CASE WHEN ?3 = 'Create' THEN ?4 ELSE create_ms END
                 WHERE delivery_id = ?1 AND attempt = ?2 AND worker_epoch = ?5
                 AND (dispatch IS NULL OR (dispatch = 'Create' AND ?3 = 'Complete'))",
                params![delivery_id, claim.number, kind, now_ms, claim.epoch],
            )?;

            if changed != 1 {
                return Err(corrupt());
            }

            if kind != "Create" {
                tx.execute(
                    "UPDATE deliveries SET uncertain = 1, updated_at_ms = ?2
                     WHERE delivery_id = ?1",
                    params![delivery_id, now_ms],
                )?;

                // Any relaxed selection made before a possible publication is stale.
                invalidate(tx, &delivery_id)?;
            }

            Ok(())
        })
    }

    pub(crate) fn settle_delivery(
        &mut self,
        claim: Claim,
        outcome: Outcome,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            let delivery_id = claim.check(tx)?;
            let now_ms = now()?.get();

            let cleanup = match outcome {
                Outcome::TimedOut(delay) => {
                    // A deadline can race a queued dispatch intent. Use the
                    // settled journal to select proof or another safe upload.
                    tx.execute(
                        "UPDATE deliveries SET worker_epoch = NULL, updated_at_ms = ?2,
                         next_attempt_ms = ?2 + ?3, last_error_code = 'Timeout',
                         state = CASE WHEN uncertain THEN 'Uncertain' ELSE 'RetryScheduled' END,
                         orphan_risk = orphan_risk OR EXISTS (
                             SELECT 1 FROM delivery_attempts a WHERE a.delivery_id = ?1
                             AND a.attempt = deliveries.attempts AND a.dispatch = 'Create'
                             AND NOT EXISTS (SELECT 1 FROM delivery_uploads u
                                 WHERE u.delivery_id = ?1 AND u.attempt = a.attempt))
                         WHERE delivery_id = ?1",
                        params![delivery_id, now_ms, delay],
                    )?;

                    false
                }
                Outcome::Confirmed(proof) => {
                    tx.execute(
                        "UPDATE deliveries SET state = 'Confirmed', terminal_sequence = ?2,
                         blob_id = NULL, worker_epoch = NULL, uncertain = 0, last_error_code = NULL,
                         updated_at_ms = ?3, proof = ?4, etag = ?5, version_id = ?6,
                         request_id = ?7, composite_sha256 = ?8
                         WHERE delivery_id = ?1",
                        params![
                            delivery_id,
                            next_sequence(tx)?,
                            now_ms,
                            proof.kind,
                            proof.etag,
                            proof.version_id,
                            proof.request_id,
                            proof.composite_sha256,
                        ],
                    )?;

                    retire(tx, claim.blob_id)?;
                    true
                }
                Outcome::Conflict => {
                    tx.execute(
                        "UPDATE deliveries SET state = 'Conflict', worker_epoch = NULL,
                         uncertain = 0, updated_at_ms = ?2, last_error_code = 'DeliveryConflict'
                         WHERE delivery_id = ?1",
                        params![delivery_id, now_ms],
                    )?;

                    true
                }
                Outcome::Failed {
                    code,
                    uncertain,
                    retry_ms,
                    restart_upload,
                    orphan,
                } => {
                    // Pause if the requested deadline cannot be stored in a receipt.
                    let retry_ms = retry_ms.filter(|delay| {
                        crate::EpochMillis::new(now_ms.saturating_add(*delay)).is_ok()
                    });

                    let state = match (uncertain, retry_ms) {
                        (true, _) => "Uncertain",
                        (false, Some(_)) => "RetryScheduled",
                        (false, None) => "Blocked",
                    };

                    tx.execute(
                        "UPDATE deliveries SET state = ?2, worker_epoch = NULL, uncertain = ?3,
                         updated_at_ms = ?4, next_attempt_ms = ?4 + ?5, last_error_code = ?6,
                         orphan_risk = orphan_risk OR ?7 WHERE delivery_id = ?1",
                        params![
                            delivery_id,
                            state,
                            uncertain,
                            now_ms,
                            retry_ms,
                            code,
                            orphan
                        ],
                    )?;

                    restart_upload || (!uncertain && retry_ms.is_none())
                }
            };

            if cleanup {
                tx.execute(
                    "UPDATE delivery_uploads SET cleanup_at_ms = ?2
                     WHERE delivery_id = ?1 AND cleanup_at_ms IS NULL",
                    params![delivery_id, now_ms],
                )?;
            }

            invalidate(tx, &delivery_id)?;
            Ok(())
        })
    }
}

fn invalidate(tx: &Transaction<'_>, delivery_id: &str) -> Result<(), OperationError> {
    let key = tx.query_row(
        "SELECT key FROM deliveries WHERE delivery_id = ?1",
        [delivery_id],
        |row| row.get(0),
    )?;

    let key = String::from_utf8(key).map_err(|_| corrupt())?;
    retention::advance(tx, &key)?;
    retention::invalidate(tx, &key)
}

fn load(tx: &Transaction<'_>, delivery_id: String, epoch: i64) -> Result<Attempt, OperationError> {
    let mut statement = tx.prepare_cached(
        "SELECT d.blob_id, d.key, d.byte_length, d.part_bytes, d.sha256, d.token, d.representation,
         d.uncertain, d.attempts, u.upload_id, a.proof_reads
         FROM deliveries d JOIN delivery_attempts a
         ON d.delivery_id = a.delivery_id AND d.attempts = a.attempt
         LEFT JOIN delivery_uploads u ON d.delivery_id = u.delivery_id AND u.cleanup_at_ms IS NULL
         WHERE d.delivery_id = ?1 AND d.worker_epoch = ?2",
    )?;

    let mut rows = statement.query(params![delivery_id, epoch])?;
    let row = rows.next()?.ok_or_else(corrupt)?;

    Ok(Attempt {
        delivery_id,
        claim: Claim {
            blob_id: BlobId::from_bytes(row.get(0)?),
            epoch,
            number: row.get(8)?,
        },
        key: String::from_utf8(row.get(1)?).map_err(|_| corrupt())?,
        length: bytes(row, 2)?,
        part_bytes: bytes(row, 3)?,
        digest: row.get(4)?,
        token: row.get(5)?,
        representation: row.get(6)?,
        uncertain: row.get(7)?,
        upload_id: row.get(9)?,
        proof_reads: row.get(10)?,
    })
}
