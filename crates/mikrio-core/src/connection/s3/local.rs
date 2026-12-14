//! Explicit local S3 views. Select and recheck under the payload guard.

use std::collections::BTreeMap;
use std::sync::Arc;

use super::{
    DeliveryState, Error, Facts, Operation, ReadRequest, S3Connection, WriteMode, delivery,
    stream::Reader,
};
use crate::connection::objects::acquire;
use crate::integrity::{ChecksumAlgorithm, ObjectChecksum};
use crate::metadata::cache::local::{Payload, Pending, Snapshot, delivery_etag};
use crate::object::{
    ByteLength, ListObjectsRequest, ObjectPage, ObjectPageSize, ReadConditionFailure,
};
use crate::{OperationError, OperationFailure};

mod uploads;

pub(super) use uploads::Assembly;

impl S3Connection {
    pub(super) async fn list_view(
        &self,
        mut request: ListObjectsRequest,
    ) -> Result<ObjectPage, Error> {
        let operation = Arc::new(self.local.admit()?);
        let offline = self.offline;
        let local = request.clone();

        let mut page = operation
            .cache(move |db| db.local_page(&local, offline))
            .await?;

        let limit = request.max_keys.get();

        if !offline {
            // Let S3 group its own keys. StartAfter excludes the last group
            // as well as a literal key. Never send the local cursor to S3.
            request.start_after = page.after.take();
            request.continuation_token = None;
            let mut remaining = if limit == 0 { 0 } else { limit + 1 };
            let mut keys = Vec::new();

            loop {
                let size = remaining.min(1000);
                request.max_keys = ObjectPageSize::new(size).map_err(|_| Error::InvalidResponse)?;

                let origin = operation
                    .interrupted(self.origin.list(request.clone()))
                    .await??;

                let count = u32::try_from(origin.contents.len() + origin.common_prefixes.len())
                    .map_err(|_| Error::InvalidResponse)?;

                remaining = remaining.checked_sub(count).ok_or(Error::InvalidResponse)?;

                keys.extend(origin.contents.iter().map(|object| object.key.clone()));
                page.merge(origin.contents, origin.common_prefixes);

                if remaining == 0 || origin.next_continuation_token.is_none() {
                    break;
                }

                if count == 0 || request.continuation_token == origin.next_continuation_token {
                    return Err(Error::InvalidResponse);
                }

                request.continuation_token = origin.next_continuation_token;
                request.start_after = None;
            }

            if !keys.is_empty() {
                operation
                    .cache(move |db| db.record_incumbents(&keys))
                    .await?;
            }
        }

        let limit = usize::try_from(limit).map_err(|_| Error::InvalidResponse)?;
        page.finish(limit).map_err(Error::from)
    }

    pub(super) async fn select_local(
        &self,
        operation: &Arc<Operation>,
        request: &ReadRequest,
        checksums: bool,
    ) -> Result<Option<(Facts, Reader)>, Error> {
        let offline = self.offline;

        if !offline && self.write_mode == WriteMode::WriteThrough {
            return Ok(None);
        }

        let key = request.key.as_str().to_owned();

        let candidate = operation
            .cache(move |db| db.local_blob(&key, offline))
            .await?;

        let Some(id) = candidate else {
            return if offline {
                Err(Error::OfflineMiss)
            } else {
                Ok(None)
            };
        };

        let path = self.local.info.directory.clone();
        let guard = acquire(Arc::clone(operation), path.clone(), id).await?;
        let snapshot = || {
            let key = request.key.as_str().to_owned();
            operation.cache(move |db| db.local_snapshot(&key, offline, id))
        };

        let mut selected = snapshot().await?;

        if let Snapshot::Pending(pending) = &selected
            && pending.state == DeliveryState::Uploading
        {
            self.recover_deliveries(operation).await?;
            selected = snapshot().await?;
        }

        let (mut facts, payload) = match selected {
            Snapshot::Pending(pending) => (pending.facts()?, Payload::Delivery(pending.body)),
            Snapshot::Retained(facts, payload) => (*facts, payload),
        };

        request
            .conditions
            .evaluate(&facts.etag, facts.last_modified)
            .map_err(|error| match error {
                ReadConditionFailure::NotModified => {
                    OperationError::not_modified(&facts.etag, &facts.representation)
                }
                ReadConditionFailure::PreconditionFailed => {
                    OperationError::new(OperationFailure::PreconditionFailed)
                }
            })?;

        if let Some(range) = &request.range {
            let length = ByteLength::new(facts.total)
                .map_err(|_| OperationError::new(OperationFailure::StoreCorrupt))?;

            let selected = range.select(length)?;
            facts.offset = selected.offset();
            facts.content_length = selected.length();
            facts.content_range = Some(selected.content_range(length));
        }

        if !checksums || request.range.is_some() {
            facts.checksums.clear();
            facts.checksum_type = None;
        }

        let reader =
            Reader::snapshot(Arc::clone(operation), path, guard, payload, facts.offset).await?;

        Ok(Some((facts, reader)))
    }
}

impl Pending {
    fn facts(&self) -> Result<Facts, OperationError> {
        let (representation, metadata) = delivery::decode_fields(&self.representation)?;
        let algorithm = self.checksum.digest().algorithm().as_str();

        Ok(Facts {
            content_length: self.body.length,
            etag: self.etag.clone(),
            last_modified: self.accepted_at,
            metadata,
            representation,
            tag_count: None,
            version_id: None,
            content_range: None,
            parts_count: None,
            checksums: BTreeMap::from([(algorithm.to_owned(), self.checksum.encode())]),
            checksum_type: Some(self.checksum.checksum_type()),
            headers: BTreeMap::from([
                ("x-mikrio-delivery-id".to_owned(), self.delivery_id.clone()),
                (
                    "x-mikrio-delivery-state".to_owned(),
                    self.state.as_str().to_owned(),
                ),
            ]),
            request_id: None,
            response: String::new(),
            total: self.body.length,
            offset: 0,
        })
    }
}

impl super::Delivery {
    pub(super) fn written(self) -> super::Written {
        let mut result = super::Written::local(delivery_etag(&self.sha256), self.local_checksum);
        result.delivery = Some((self.delivery_id, self.state));
        result
    }
}

impl super::Written {
    pub(super) fn local(etag: String, checksum: ObjectChecksum) -> Self {
        let algorithm = checksum.digest().algorithm();
        let value = |kind| (algorithm == kind).then(|| checksum.encode());

        Self {
            delivery: None,
            etag,
            version_id: None,
            checksum_type: Some(checksum.checksum_type()),
            checksum_crc32: value(ChecksumAlgorithm::Crc32),
            checksum_crc32c: value(ChecksumAlgorithm::Crc32c),
            checksum_crc64_nvme: value(ChecksumAlgorithm::Crc64Nvme),
            checksum_sha1: value(ChecksumAlgorithm::Sha1),
            checksum_sha256: value(ChecksumAlgorithm::Sha256),
        }
    }
}
