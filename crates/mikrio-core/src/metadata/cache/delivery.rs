//! Local receipt history and protected payload ownership.

mod journal;
mod parts;

pub(crate) use journal::{Attempt, Outcome, Proof};
pub(crate) use parts::{Cleanup, Part};

use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::{Admission, Selection, bytes, corrupt, now, reserve, retention, retire, stored};
use crate::metadata::token::{TokenSigner, invalid_token};
use crate::s3::{Delivery, DeliveryPage, DeliveryState, DeliverySummary, ListDeliveries};
use crate::{BlobId, EpochMillis, MetadataDatabase, OperationError, OperationFailure};

pub(crate) const MAX_RETRY_MS: u32 = 300_000;

pub(crate) struct Completion {
    pub upload_id: String,
    pub manifest: [u8; 32],
    pub revision: i64,
    pub composite: Option<crate::integrity::ObjectChecksum>,
    pub expected: Option<crate::integrity::ObjectChecksum>,
}

pub(crate) struct Submission {
    pub completion: Option<Completion>,
    pub delivery_id: String,
    pub key: String,
    pub length: u64,
    pub representation: Vec<u8>,
    pub part_bytes: u64,
}

pub(crate) enum Reservation {
    Replay,
    New(Admission),
}

pub(crate) struct Body {
    pub blob_id: BlobId,
    pub length: u64,
    pub part_bytes: u64,
}

pub(super) fn conflict() -> OperationError {
    OperationError::new(OperationFailure::DeliveryConflict)
}

fn refused() -> OperationError {
    OperationError::new(OperationFailure::InvalidRequest)
}

pub(super) fn check_mutation(tx: &Transaction<'_>, key: &str) -> Result<(), OperationError> {
    let reserved = tx
        .prepare_cached(
            "SELECT 1 FROM deliveries WHERE key = ?1 AND terminal_sequence IS NULL
             UNION ALL SELECT 1 FROM blobs WHERE target_key = ?1 AND write_kind = 'delivery'
             AND state = 'reserved'",
        )?
        .exists([key.as_bytes()])?;

    if reserved {
        return Err(conflict());
    }

    Ok(())
}

fn existing(tx: &Transaction<'_>, input: &Submission) -> Result<Option<Delivery>, OperationError> {
    let mut statement = tx.prepare_cached(
        "SELECT delivery_id, key, byte_length, representation
         FROM deliveries WHERE delivery_id = ?1 OR key = ?2",
    )?;

    let mut rows = statement.query(params![input.delivery_id, input.key.as_bytes()])?;

    let Some(row) = rows.next()? else {
        return Ok(None);
    };

    if row.get::<_, String>(0)? != input.delivery_id
        || row.get::<_, Vec<u8>>(1)? != input.key.as_bytes()
        || bytes(row, 2)? != input.length
        || row.get::<_, Vec<u8>>(3)? != input.representation
    {
        return Err(conflict());
    }

    replay_receipt(tx, &input.delivery_id).map(Some)
}

fn verify_replay(
    previous: Delivery,
    digest: &[u8; 32],
    checksum: crate::integrity::ObjectChecksum,
) -> Result<Delivery, OperationError> {
    if previous.sha256 != hex(digest) || previous.local_checksum != checksum {
        return Err(conflict());
    }

    Ok(previous)
}

impl MetadataDatabase {
    pub(crate) fn delivery_exists(&mut self, input: &Submission) -> Result<bool, OperationError> {
        self.read(|tx| Ok(existing(tx, input)?.is_some()))
    }

    pub(crate) fn replay_delivery(
        &mut self,
        input: &Submission,
        digest: [u8; 32],
        checksum: crate::integrity::ObjectChecksum,
    ) -> Result<Delivery, OperationError> {
        self.read(|tx| {
            let previous = existing(tx, input)?.ok_or_else(conflict)?;
            verify_replay(previous, &digest, checksum)
        })
    }

    pub(crate) fn reserve_delivery(
        &mut self,
        input: &Submission,
        blob_id: BlobId,
        free: u64,
    ) -> Result<Reservation, OperationError> {
        #[cfg(test)]
        let _scope = crate::protocol_fault::Scope::enter("delivery.reserve");

        self.write(|tx| {
            if existing(tx, input)?.is_some() {
                return Ok(Reservation::Replay);
            }

            if super::epoch(tx, &input.key)?.is_none() {
                return Err(conflict());
            }

            super::local::check_submission(tx, input)?;

            let busy = tx
                .prepare_cached(
                    "SELECT 1 FROM blobs WHERE state = 'reserved' AND write_kind = 'delivery'
                     AND (delivery_id = ?1 OR target_key = ?2)",
                )?
                .exists(params![input.delivery_id, input.key.as_bytes()])?;

            if busy {
                return Err(OperationError::new(OperationFailure::StoreBusy));
            }

            let target = Selection {
                key: input.key.clone(),
                selector: String::new(),
            };

            reserve(
                tx,
                &target,
                Some(&input.delivery_id),
                blob_id,
                input.length,
                free,
            )
            .map(Reservation::New)
        })
    }

    pub(crate) fn accept_delivery(
        &mut self,
        input: &Submission,
        blob_id: BlobId,
        digest: [u8; 32],
        token: [u8; 32],
        checksum: crate::integrity::ObjectChecksum,
    ) -> Result<Delivery, OperationError> {
        #[cfg(test)]
        let _scope = crate::protocol_fault::Scope::enter("delivery.accept");

        self.write(|tx| {
            if let Some(previous) = existing(tx, input)? {
                let previous = verify_replay(previous, &digest, checksum)?;
                retire(tx, blob_id)?;
                return Ok(previous);
            }

            if super::epoch(tx, &input.key)?.is_none() {
                return Err(conflict());
            }

            super::local::check_submission(tx, input)?;
            let length = stored(input.length)?;

            let changed = tx.execute(
                "UPDATE blobs SET state = 'ready', gc_pending = 0
                 WHERE blob_id = ?1 AND delivery_id = ?2 AND target_key = ?3
                 AND write_kind = 'delivery' AND state = 'reserved' AND byte_length = ?4
                 AND (SELECT count(*) FROM delivery_parts WHERE blob_id = ?1) = ?5
                 AND (SELECT sum(byte_length) FROM delivery_parts WHERE blob_id = ?1) = ?4",
                params![
                    blob_id.as_bytes().as_slice(),
                    input.delivery_id,
                    input.key.as_bytes(),
                    length,
                    stored(input.length.div_ceil(input.part_bytes).max(1))?
                ],
            )?;

            if changed != 1 {
                return Err(corrupt());
            }

            let sequence = next_sequence(tx)?;
            let now_ms = now()?.get();

            tx.execute(
                "INSERT INTO deliveries (delivery_id, key, accepted_sequence, state, blob_id,
                 byte_length, sha256, token, representation, part_bytes,
                 accepted_at_ms, updated_at_ms, next_attempt_ms, local_algorithm, local_checksum)
                 VALUES (?1, ?2, ?3, 'Pending', ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10, ?10, ?11, ?12)",
                params![
                    input.delivery_id,
                    input.key.as_bytes(),
                    sequence,
                    blob_id.as_bytes().as_slice(),
                    length,
                    digest.as_slice(),
                    token.as_slice(),
                    input.representation,
                    stored(input.part_bytes)?,
                    now_ms,
                    checksum.digest().algorithm().as_str(),
                    checksum.encode(),
                ],
            )?;

            if let Some(completion) = &input.completion {
                super::local::finish_upload(tx, completion, &input.delivery_id)?;
            }

            retention::advance(tx, &input.key)?;
            receipt(tx, &input.delivery_id)
        })
    }

    pub(crate) fn delivery_body(&mut self, delivery_id: &str) -> Result<Body, OperationError> {
        self.read(|tx| {
            let (blob, length, part_bytes, valid) = tx
                .query_row(
                    "SELECT d.blob_id, d.byte_length, d.part_bytes, b.blob_id IS NOT NULL
                     FROM deliveries d LEFT JOIN blobs b ON d.blob_id = b.blob_id
                     AND b.state = 'ready' AND NOT b.quarantined
                     AND b.delivery_id = d.delivery_id AND d.byte_length = b.byte_length
                     AND b.target_key = d.key WHERE d.delivery_id = ?1",
                    [delivery_id],
                    |row| {
                        Ok((
                            row.get::<_, Option<[u8; 16]>>(0)?,
                            bytes(row, 1)?,
                            bytes(row, 2)?,
                            row.get::<_, bool>(3)?,
                        ))
                    },
                )
                .optional()?
                .ok_or_else(missing)?;

            let blob =
                blob.ok_or_else(|| OperationError::new(OperationFailure::BodyUnavailable))?;

            let blob_id = BlobId::from_bytes(blob);

            if !valid {
                return Err(corrupt());
            }

            Ok(Body {
                blob_id,
                length,
                part_bytes,
            })
        })
    }

    pub(crate) fn delivery(&mut self, delivery_id: &str) -> Result<Delivery, OperationError> {
        self.read(|tx| receipt(tx, delivery_id))
    }

    pub(crate) fn replay_receipt(&mut self, delivery_id: &str) -> Result<Delivery, OperationError> {
        self.read(|tx| replay_receipt(tx, delivery_id))
    }

    pub(crate) fn list_deliveries(
        &mut self,
        request: &ListDeliveries,
    ) -> Result<DeliveryPage, OperationError> {
        self.read(|tx| {
            let signer = TokenSigner::load(tx)?;
            let state = request.state.map(DeliveryState::as_str);
            let mut prefix = b"DLV1".to_vec();
            prefix.extend_from_slice(&signer.store_id);
            prefix.extend_from_slice(state.unwrap_or_default().as_bytes());
            prefix.push(0);
            prefix.extend_from_slice(request.key.as_deref().unwrap_or_default().as_bytes());

            let after = match &request.continuation_token {
                None => 0,
                Some(token) => {
                    let payload = signer.decode(token, prefix.len() + 16)?;

                    let cursor = payload
                        .strip_prefix(prefix.as_slice())
                        .ok_or_else(invalid_token)?;

                    let (timestamp, sequence) =
                        cursor.split_at_checked(8).ok_or_else(invalid_token)?;

                    let expires =
                        i64::from_be_bytes(timestamp.try_into().map_err(|_| invalid_token())?);

                    if now()?.get() >= expires {
                        return Err(invalid_token());
                    }

                    i64::from_be_bytes(sequence.try_into().map_err(|_| invalid_token())?)
                }
            };

            let filter = match (&request.key, state) {
                (Some(_), _) => "AND d.key = ?3 AND (?2 IS NULL OR d.state = ?2)",
                (None, Some(_)) => "AND d.state = ?2",
                (None, None) => "",
            };

            let query = format!(
                "{RECEIPT} WHERE d.accepted_sequence > ?1 {filter}
                ORDER BY d.accepted_sequence LIMIT ?4"
            );

            let mut statement = tx.prepare_cached(&query)?;

            let mut rows = statement.query(params![
                after,
                state,
                request.key.as_deref().map(str::as_bytes),
                request.max_results + 1
            ])?;

            let mut items = Vec::new();
            let mut position = after;
            let mut next_continuation_token = None;

            while let Some(row) = rows.next()? {
                if items.len() == usize::try_from(request.max_results).map_err(|_| corrupt())? {
                    let expires = now()?.get().checked_add(86_400_000).ok_or_else(corrupt)?;
                    prefix.extend_from_slice(&expires.to_be_bytes());
                    prefix.extend_from_slice(&position.to_be_bytes());
                    next_continuation_token = Some(signer.encode(prefix)?);
                    break;
                }

                position = row.get(0)?;
                items.push(decode(row)?);
            }

            Ok(DeliveryPage {
                items,
                next_continuation_token,
            })
        })
    }

    pub(crate) fn retry_delivery(&mut self, delivery_id: &str) -> Result<Delivery, OperationError> {
        self.write(|tx| {
            let current = receipt(tx, delivery_id)?;

            match current.state {
                DeliveryState::Pending => return Ok(current),
                DeliveryState::Blocked
                | DeliveryState::RetryScheduled
                | DeliveryState::Uncertain => {}
                _ => return Err(refused()),
            }

            let now_ms = now()?.get();

            if current
                .next_attempt_at
                .is_some_and(|due| due.get() <= now_ms)
            {
                return Ok(current);
            }

            tx.execute(
                "UPDATE deliveries SET next_attempt_ms = ?2, updated_at_ms = ?2,
                 state = CASE WHEN uncertain THEN 'Uncertain' ELSE 'Pending' END
                 WHERE delivery_id = ?1",
                params![delivery_id, now_ms],
            )?;

            receipt(tx, delivery_id)
        })
    }

    pub(crate) fn discard_delivery(
        &mut self,
        delivery_id: &str,
        digest: [u8; 32],
    ) -> Result<Delivery, OperationError> {
        self.write(|tx| {
            let current = receipt(tx, delivery_id)?;

            if current.sha256 != hex(&digest) {
                return Err(conflict());
            }

            if current.state == DeliveryState::Discarded {
                return Ok(current);
            }

            let active = tx
                .prepare_cached("SELECT 1 FROM delivery_uploads WHERE delivery_id = ?1")?
                .exists([delivery_id])?;

            if active
                || !matches!(
                    current.state,
                    DeliveryState::Pending
                        | DeliveryState::RetryScheduled
                        | DeliveryState::Blocked
                        | DeliveryState::Conflict
                )
            {
                return Err(refused());
            }

            let blob = tx.query_row(
                "SELECT blob_id FROM deliveries WHERE delivery_id = ?1 AND uncertain = 0",
                [delivery_id],
                |row| row.get::<_, [u8; 16]>(0),
            )?;

            tx.execute(
                "UPDATE deliveries SET state = 'Discarded', terminal_sequence = ?2, blob_id = NULL,
                 next_attempt_ms = NULL, updated_at_ms = ?3 WHERE delivery_id = ?1",
                params![delivery_id, next_sequence(tx)?, now()?.get()],
            )?;

            retention::advance(tx, &current.key)?;
            retire(tx, BlobId::from_bytes(blob))?;
            receipt(tx, delivery_id)
        })
    }

    pub(crate) fn delivery_sequence(&mut self) -> Result<i64, OperationError> {
        self.read(|tx| {
            Ok(tx.query_row(
                "SELECT delivery_sequence FROM cache_metadata WHERE singleton_id = 1",
                [],
                |row| row.get(0),
            )?)
        })
    }

    pub(crate) fn delivery_summary(
        &mut self,
        sequence: i64,
    ) -> Result<(DeliverySummary, bool), OperationError> {
        self.read(|tx| {
            let mut statement = tx.prepare_cached(
                "SELECT state, count(*), count(next_attempt_ms) FROM (
                 SELECT state, next_attempt_ms FROM deliveries
                 WHERE terminal_sequence IS NULL AND accepted_sequence <= ?1
                 UNION ALL SELECT state, next_attempt_ms FROM deliveries
                 WHERE terminal_sequence > ?1 AND accepted_sequence <= ?1) GROUP BY state",
            )?;

            let mut rows = statement.query([sequence])?;
            let mut summary = DeliverySummary::default();
            let mut scheduled_uncertain = 0;

            while let Some(row) = rows.next()? {
                let count = bytes(row, 1)?;
                summary.total += count;

                match row.get::<_, String>(0)?.as_str() {
                    "Pending" | "RetryScheduled" | "Uploading" => summary.pending += count,
                    "Uncertain" => {
                        summary.uncertain = count;
                        scheduled_uncertain = bytes(row, 2)?;
                    }
                    "Blocked" => summary.blocked = count,
                    "Conflict" => summary.conflicts = count,
                    "Confirmed" => summary.confirmed = count,
                    "Discarded" => summary.discarded = count,
                    _ => return Err(corrupt()),
                }
            }

            summary.complete = summary.total == summary.confirmed;

            // A paused receipt only stops the wait when no other captured work can advance.
            let paused = !summary.complete && summary.pending == 0 && scheduled_uncertain == 0;

            Ok((summary, paused))
        })
    }
}

fn next_sequence(tx: &Transaction<'_>) -> Result<i64, OperationError> {
    Ok(tx.query_row(
        "UPDATE cache_metadata SET delivery_sequence = delivery_sequence + 1
         WHERE singleton_id = 1 RETURNING delivery_sequence",
        [],
        |row| row.get(0),
    )?)
}

fn missing() -> OperationError {
    OperationError::new(OperationFailure::NoSuchDelivery)
}

const RECEIPT: &str = "SELECT d.accepted_sequence, d.delivery_id, m.bucket, d.key, d.state,
    d.byte_length, d.sha256, d.attempts, d.accepted_at_ms, d.updated_at_ms, b.blob_id IS NOT NULL,
    d.next_attempt_ms, d.last_error_code, d.etag, d.version_id, d.orphan_risk,
    EXISTS (SELECT 1 FROM delivery_uploads u
        WHERE u.delivery_id = d.delivery_id AND u.cleanup_at_ms IS NOT NULL),
    d.local_algorithm, d.local_checksum
    FROM deliveries d CROSS JOIN cache_metadata m
    LEFT JOIN blobs b ON b.blob_id = d.blob_id AND b.state = 'ready' AND NOT b.quarantined";

fn receipt(tx: &Transaction<'_>, delivery_id: &str) -> Result<Delivery, OperationError> {
    let mut statement = tx.prepare_cached(&format!("{RECEIPT} WHERE d.delivery_id = ?1"))?;
    let mut rows = statement.query([delivery_id])?;
    decode(rows.next()?.ok_or_else(missing)?)
}

pub(super) fn replay_receipt(tx: &Transaction<'_>, id: &str) -> Result<Delivery, OperationError> {
    let previous = receipt(tx, id)?;

    if previous.state == DeliveryState::Discarded
        || (id.starts_with("mikrio-") && previous.state == DeliveryState::Conflict)
    {
        return Err(conflict());
    }

    if previous.state != DeliveryState::Confirmed && !previous.local_available {
        return Err(corrupt());
    }

    Ok(previous)
}

pub(super) fn hex(bytes: &[u8; 32]) -> String {
    use std::fmt::Write;

    let mut output = String::with_capacity(64);

    for byte in bytes {
        let _written = write!(output, "{byte:02x}");
    }

    output
}

fn decode(row: &Row<'_>) -> Result<Delivery, OperationError> {
    let state = DeliveryState::parse(&row.get::<_, String>(4)?).ok_or_else(corrupt)?;
    let timestamp = |value| EpochMillis::new(value).map_err(|_| corrupt());
    let updated_at = timestamp(row.get(9)?)?;

    Ok(Delivery {
        local_checksum: super::local::checksum(
            &row.get::<_, String>(17)?,
            &row.get::<_, String>(18)?,
        )?,
        delivery_id: row.get(1)?,
        bucket: row.get(2)?,
        key: String::from_utf8(row.get(3)?).map_err(|_| corrupt())?,
        state,
        content_length: bytes(row, 5)?,
        sha256: hex(&row.get(6)?),
        attempts: row.get(7)?,
        accepted_at: timestamp(row.get(8)?)?,
        updated_at,
        local_available: row.get(10)?,
        next_attempt_at: row.get::<_, Option<i64>>(11)?.map(timestamp).transpose()?,
        last_error_code: row.get(12)?,
        confirmed_at: (state == DeliveryState::Confirmed).then_some(updated_at),
        etag: row.get(13)?,
        version_id: row.get(14)?,
        orphan_risk: row.get(15)?,
        cleanup_pending: row.get(16)?,
    })
}
