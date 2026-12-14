use rusqlite::{OptionalExtension, params};

use super::journal::Claim;
use super::{BlobId, MetadataDatabase, OperationError, bytes, corrupt, now, stored};

pub(crate) struct Part {
    pub number: u32,
    pub offset: u64,
    pub length: u64,
    pub digest: [u8; 32],
    pub sent: bool,
    pub etag: Option<String>,
}

pub(crate) struct Cleanup {
    pub key: String,
    pub upload_id: String,
}

impl MetadataDatabase {
    pub(crate) fn stage_delivery_part(
        &mut self,
        blob_id: BlobId,
        part: &Part,
        blocks: &[u8],
    ) -> Result<(), OperationError> {
        #[cfg(test)]
        let _scope = crate::protocol_fault::Scope::enter("delivery.part");

        self.write(|tx| {
            let changed = tx.execute(
                "INSERT INTO delivery_parts (blob_id, part_number, byte_offset, byte_length,
                 sha256, block_digests)
                 SELECT blob_id, ?2, ?3, ?4, ?5, ?6 FROM blobs
                 WHERE blob_id = ?1 AND state = 'reserved' AND write_kind = 'delivery'
                 AND ?3 + ?4 <= byte_length",
                params![
                    blob_id.as_bytes().as_slice(),
                    part.number,
                    stored(part.offset)?,
                    stored(part.length)?,
                    part.digest.as_slice(),
                    blocks,
                ],
            )?;

            if changed != 1 {
                return Err(corrupt());
            }

            Ok(())
        })
    }

    pub(crate) fn delivery_digests(
        &mut self,
        blob_id: BlobId,
        number: u32,
    ) -> Result<Vec<u8>, OperationError> {
        self.read(|tx| {
            tx.query_row(
                "SELECT block_digests FROM delivery_parts WHERE blob_id = ?1 AND part_number = ?2",
                params![blob_id.as_bytes().as_slice(), number],
                |row| row.get(0),
            )
            .optional()?
            .ok_or_else(corrupt)
        })
    }

    pub(crate) fn delivery_parts(&mut self, claim: Claim) -> Result<Vec<Part>, OperationError> {
        self.read(|tx| {
            claim.check(tx)?;

            let mut statement = tx.prepare_cached(
                "SELECT part_number, byte_offset, byte_length, sha256, etag,
                 sent_attempt IS NOT NULL FROM delivery_parts
                 WHERE blob_id = ?1 ORDER BY part_number",
            )?;

            let parts = statement
                .query_map([claim.blob_id.as_bytes().as_slice()], |row| {
                    Ok(Part {
                        number: row.get(0)?,
                        offset: bytes(row, 1)?,
                        length: bytes(row, 2)?,
                        digest: row.get(3)?,
                        etag: row.get(4)?,
                        sent: row.get(5)?,
                    })
                })?
                .collect::<Result<Vec<_>, _>>()?;

            Ok(parts)
        })
    }

    pub(crate) fn own_upload(
        &mut self,
        claim: Claim,
        upload_id: &str,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            let delivery_id = claim.check(tx)?;

            tx.execute(
                "INSERT INTO delivery_uploads (upload_id, delivery_id, attempt)
                 VALUES (?1, ?2, ?3)",
                params![upload_id, delivery_id, claim.number],
            )?;

            tx.execute(
                "UPDATE delivery_parts SET upload_id = ?2, sent_attempt = NULL, etag = NULL
                 WHERE blob_id = ?1",
                params![claim.blob_id.as_bytes().as_slice(), upload_id],
            )?;

            Ok(())
        })
    }

    pub(crate) fn record_part(
        &mut self,
        claim: Claim,
        number: u32,
        etag: Option<&str>,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            let delivery_id = claim.check(tx)?;

            if let Some(etag) = etag {
                let changed = tx.execute(
                    "UPDATE delivery_parts SET etag = ?3 WHERE blob_id = ?1 AND part_number = ?2
                     AND upload_id IN (
                         SELECT upload_id FROM delivery_uploads WHERE delivery_id = ?4
                         AND cleanup_at_ms IS NULL AND frozen = 0)",
                    params![
                        claim.blob_id.as_bytes().as_slice(),
                        number,
                        etag,
                        delivery_id
                    ],
                )?;

                if changed != 1 {
                    return Err(corrupt());
                }
            } else {
                let changed = tx.execute(
                    "UPDATE delivery_parts SET sent_attempt = ?3
                     WHERE blob_id = ?1 AND part_number = ?2 AND etag IS NULL
                     AND upload_id IN (
                         SELECT upload_id FROM delivery_uploads WHERE delivery_id = ?4
                         AND cleanup_at_ms IS NULL AND frozen = 0)",
                    params![
                        claim.blob_id.as_bytes().as_slice(),
                        number,
                        claim.number,
                        delivery_id
                    ],
                )?;

                if changed != 1 {
                    return Err(corrupt());
                }

                tx.execute(
                    "UPDATE delivery_attempts SET part_requests = part_requests + 1
                     WHERE delivery_id = ?1 AND attempt = ?2",
                    params![delivery_id, claim.number],
                )?;
            }

            Ok(())
        })
    }

    pub(crate) fn delivery_cleanup(&mut self) -> Result<Option<Cleanup>, OperationError> {
        self.read(|tx| {
            let item = tx
                .query_row(
                    "SELECT d.key, u.upload_id FROM delivery_uploads u
                 JOIN deliveries d USING (delivery_id) WHERE u.cleanup_at_ms <= ?1
                 ORDER BY u.cleanup_at_ms LIMIT 1",
                    [now()?.get()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()?;

            let Some((key, upload_id)) = item else {
                return Ok(None);
            };

            Ok(Some(Cleanup {
                key: String::from_utf8(key).map_err(|_| corrupt())?,
                upload_id,
            }))
        })
    }

    pub(crate) fn finish_delivery_cleanup(
        &mut self,
        epoch: i64,
        upload_id: &str,
        done: bool,
    ) -> Result<(), OperationError> {
        self.write(|tx| {
            let owned = tx
                .prepare_cached(
                    "SELECT 1 FROM delivery_uploads
                     WHERE upload_id = ?1 AND cleanup_at_ms IS NOT NULL
                     AND ?2 = (SELECT worker_epoch FROM cache_metadata WHERE singleton_id = 1)",
                )?
                .exists(params![upload_id, epoch])?;

            if !owned {
                return Err(corrupt());
            }

            if !done {
                tx.execute(
                    "UPDATE delivery_uploads SET cleanup_at_ms = ?2 WHERE upload_id = ?1",
                    params![upload_id, now()?.get() + 60_000],
                )?;

                return Ok(());
            }

            tx.execute(
                "UPDATE delivery_parts SET upload_id = NULL, sent_attempt = NULL, etag = NULL
                 WHERE upload_id = ?1",
                [upload_id],
            )?;

            tx.execute(
                "DELETE FROM delivery_uploads WHERE upload_id = ?1",
                [upload_id],
            )?;

            Ok(())
        })
    }
}
