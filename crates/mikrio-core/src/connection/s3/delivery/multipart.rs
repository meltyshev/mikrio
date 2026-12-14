//! Resume only our own upload, and complete only a verified ordered manifest.

use std::sync::atomic::Ordering;

use sha2::{Digest, Sha256};

use super::proof::{confirmed, create_only, identity, source};
use super::worker::{Worker, failed, failure, retry_delay_ms};
use super::{Error, corrupt, publication_fields};
use crate::integrity::{Checksum, ChecksumAlgorithm, ChecksumType};
use crate::metadata::cache::delivery::{Attempt, Cleanup, Outcome, Part};
use crate::multipart::{
    CompleteRequest, CompletionParts, CreateRequest, ListPartsRequest, MultipartChecksum,
    PartNumber, PartPageSize, SelectedPart, UploadRequest,
};
use crate::object::ByteLength;

fn request(worker: &Worker, key: &str, upload_id: String) -> Result<UploadRequest<String>, Error> {
    let target = identity(worker, key)?;

    Ok(UploadRequest {
        bucket: target.bucket,
        key: target.key,
        upload_id,
        expected_owner: target.expected_owner,
    })
}

fn list(upload: &UploadRequest<String>, marker: u32) -> ListPartsRequest<String> {
    ListPartsRequest {
        upload: upload.clone(),
        part_number_marker: marker,
        max_parts: PartPageSize::default(),
    }
}

fn checksum() -> Result<MultipartChecksum, Error> {
    MultipartChecksum::new(ChecksumAlgorithm::Sha256, ChecksumType::Composite)
        .map_err(|_| Error::Unsupported)
}

fn missing(error: &Error) -> bool {
    matches!(error, Error::Service { code: Some(code), .. } if code == "NoSuchUpload")
}

fn restart(attempt: &Attempt, error: &Error) -> Outcome {
    Outcome::Failed {
        code: "UploadInterrupted",
        uncertain: attempt.uncertain,
        retry_ms: Some(retry_delay_ms(attempt, Some(error))),
        restart_upload: true,
        orphan: false,
    }
}

pub(super) async fn upload(worker: &Worker, attempt: &Attempt) -> Result<Outcome, Error> {
    let claim = attempt.claim;

    let mut parts = worker
        .operation
        .cache(move |db| db.delivery_parts(claim))
        .await?;

    let mut offset = 0;

    for (index, part) in parts.iter().enumerate() {
        let expected = (attempt.length - offset).min(attempt.part_bytes);

        if part.offset != offset
            || part.length != expected
            || expected == 0
            || usize::try_from(part.number).ok() != Some(index + 1)
        {
            return Err(corrupt().into());
        }

        offset += expected;
    }

    if offset != attempt.length {
        return Err(corrupt().into());
    }

    let upload = if let Some(upload_id) = &attempt.upload_id {
        let upload = request(worker, &attempt.key, upload_id.clone())?;

        match resume(worker, attempt, &upload, &mut parts).await {
            Ok(()) => upload,
            Err(error) if missing(&error) => return Ok(restart(attempt, &error)),
            Err(error) => return Err(error),
        }
    } else {
        let (representation, metadata) =
            publication_fields(&attempt.representation, &attempt.token)?;
        let target = identity(worker, &attempt.key)?;

        let create = CreateRequest {
            bucket: target.bucket,
            key: target.key,
            expected_owner: target.expected_owner,
            representation,
            metadata,
            tags: None,
            checksum: checksum()?,
        };

        worker
            .operation
            .commit_cache(move |db| db.dispatch_delivery(claim, "Create"))
            .await?;

        let send = worker.origin.attempt(false);

        let created = match worker.origin.create(create, send.clone()).await {
            Ok(created) => created,
            Err(error) => {
                let mut outcome = failure(attempt, &error, false);

                if let Outcome::Failed { orphan, .. } = &mut outcome {
                    *orphan = send.dispatched.load(Ordering::Acquire)
                        && error.mutation_outcome() == crate::MutationOutcome::Unknown;
                }

                return Ok(outcome);
            }
        };

        let upload_id = created.upload_id.clone();

        if let Err(error) = worker
            .operation
            .cache(move |db| db.own_upload(claim, &upload_id))
            .await
        {
            let mut outcome = failure(attempt, &error.into(), false);

            if let Outcome::Failed { orphan, .. } = &mut outcome {
                *orphan = true;
            }

            return Ok(outcome);
        }

        if created.checksum != checksum()? {
            return Err(Error::Unsupported);
        }

        for part in &mut parts {
            part.etag = None;
        }

        request(worker, &attempt.key, created.upload_id)?
    };

    for part in &mut parts {
        if part.etag.is_some() {
            continue;
        }

        let number = part.number;

        let (integrity, body) =
            source(worker, attempt, Some(number), part.length, part.digest).await?;

        worker
            .operation
            .commit_cache(move |db| db.record_part(claim, number, None))
            .await?;

        let result = worker
            .origin
            .part(
                upload.clone(),
                PartNumber::new(number).map_err(|_| corrupt())?,
                integrity,
                body,
                worker.origin.attempt(false),
            )
            .await;

        let written = match result {
            Err(error) if missing(&error) => return Ok(restart(attempt, &error)),
            result => result?,
        };

        if written.checksum_sha256 != Some(Checksum::Sha256(part.digest).encode()) {
            return Ok(failed("PartIntegrity", attempt.uncertain, None));
        }

        let etag = written.etag.clone();

        worker
            .operation
            .cache(move |db| db.record_part(claim, number, Some(&etag)))
            .await?;

        part.etag = Some(written.etag);
    }

    complete(worker, attempt, upload, parts).await
}

async fn resume(
    worker: &Worker,
    attempt: &Attempt,
    upload: &UploadRequest<String>,
    parts: &mut [Part],
) -> Result<(), Error> {
    let mut marker = 0;
    let mut seen = vec![false; parts.len()];

    loop {
        let page = worker.origin.parts(list(upload, marker)).await?;

        if page.checksum != checksum()? {
            return Err(Error::InvalidResponse);
        }

        for remote in page.parts {
            let number = remote.part_number.get();
            let index = usize::try_from(number - 1).map_err(|_| corrupt())?;
            let part = parts.get_mut(index).ok_or(Error::InvalidResponse)?;

            if number <= marker
                || !part.sent
                || seen[index]
                || remote.size.get() != part.length
                || remote.checksum != Checksum::Sha256(part.digest)
                || part.etag.as_ref().is_some_and(|etag| etag != &remote.etag)
            {
                return Err(Error::InvalidResponse);
            }

            if part.etag.is_none() {
                let claim = attempt.claim;
                let etag = remote.etag.clone();

                worker
                    .operation
                    .cache(move |db| db.record_part(claim, number, Some(&etag)))
                    .await?;

                part.etag = Some(remote.etag);
            }

            seen[index] = true;
        }

        let Some(next) = page.next_part_number_marker else {
            break;
        };

        if next <= marker || next > 10_000 {
            return Err(Error::InvalidResponse);
        }

        marker = next;
    }

    if parts
        .iter()
        .zip(seen)
        .any(|(part, present)| part.etag.is_some() && !present)
    {
        return Err(Error::InvalidResponse);
    }

    Ok(())
}

async fn complete(
    worker: &Worker,
    attempt: &Attempt,
    upload: UploadRequest<String>,
    parts: Vec<Part>,
) -> Result<Outcome, Error> {
    let mut composite = Sha256::new();
    let mut selected = Vec::with_capacity(parts.len());

    for part in parts {
        composite.update(part.digest);

        selected.push(SelectedPart {
            part_number: PartNumber::new(part.number).map_err(|_| corrupt())?,
            etag: part.etag.ok_or_else(corrupt)?,
            checksum: Some(Checksum::Sha256(part.digest)),
        });
    }

    let digest = Checksum::Sha256(composite.finalize().into()).encode();
    let expected = format!("{digest}-{}", selected.len());

    let request = CompleteRequest {
        upload,
        parts: CompletionParts::from_origin(selected)?,
        conditions: create_only()?,
        content_length: Some(ByteLength::new(attempt.length).map_err(|_| corrupt())?),
        checksum: None,
        checksum_type: Some(ChecksumType::Composite),
    };

    let claim = attempt.claim;

    worker
        .operation
        .commit_cache(move |db| db.dispatch_delivery(claim, "Complete"))
        .await?;

    let send = worker.origin.attempt(false);

    match worker.origin.complete(request, send.clone()).await {
        Ok(written)
            if written.checksum_type == Some(ChecksumType::Composite)
                && written.checksum_sha256.as_deref() == Some(&expected) =>
        {
            Ok(confirmed("Complete", written, send.request_id()))
        }
        Ok(_) => Ok(failed("MissingProof", true, Some(100))),
        Err(error) if missing(&error) || matches!(error, Error::Service { status: 409, .. }) => {
            Ok(restart(attempt, &error))
        }
        Err(error) => Ok(failure(
            attempt,
            &error,
            send.dispatched.load(Ordering::Acquire),
        )),
    }
}

pub(super) async fn cleanup(worker: &Worker, cleanup: &Cleanup) -> bool {
    let Ok(upload) = request(worker, &cleanup.key, cleanup.upload_id.clone()) else {
        return false;
    };

    if let Err(error) = worker
        .origin
        .abort(upload.clone(), worker.origin.attempt(false))
        .await
        && !missing(&error)
    {
        return false;
    }

    matches!(worker.origin.parts(list(&upload, 0)).await, Err(error) if missing(&error))
}
