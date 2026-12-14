//! Conditional publication and independent, uncached object proof.

use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use super::super::write::{Upload, Written};
use super::acceptance::open_body;
use super::worker::{Worker, failed, failure};
use super::{Error, TOKEN, corrupt, publication_fields};
use crate::body::UploadReader;
use crate::integrity::{
    Checksum, ChecksumAlgorithm, ChecksumType, ExpectedDigests, PutIntegrity, PutIntegrityInput,
};
use crate::metadata::cache::delivery::{Attempt, Outcome, Proof};
use crate::object::{
    BucketName, ByteLength, ObjectKey, PutRequest, ReadRequest, RepresentationInput,
    WriteConditions,
};
use crate::{OperationError, OperationFailure};

pub(super) fn identity(worker: &Worker, key: &str) -> Result<ReadRequest, Error> {
    Ok(ReadRequest::new(
        BucketName::parse(&worker.origin.bucket).map_err(|_| corrupt())?,
        ObjectKey::parse(key).map_err(|_| corrupt())?,
        Some(worker.origin.owner.clone()),
    ))
}

pub(super) fn create_only() -> Result<WriteConditions, OperationError> {
    WriteConditions::new(None, Some("*".to_owned())).map_err(|_| corrupt())
}

pub(super) async fn source(
    worker: &Worker,
    attempt: &Attempt,
    part: Option<u32>,
    length: u64,
    digest: [u8; 32],
) -> Result<(PutIntegrity, Upload), Error> {
    let (body, selected) = open_body(
        Arc::new(worker.operation.state.admit()?),
        worker.path.clone(),
        attempt.delivery_id.clone(),
        part,
        Arc::clone(&worker.origin.traffic),
    )
    .await?;

    if selected != length {
        return Err(corrupt().into());
    }

    let integrity = PutIntegrity::new(PutIntegrityInput {
        checksum_algorithm: Some(ChecksumAlgorithm::Sha256),
        checksum_sha256: Some(Checksum::Sha256(digest).encode()),
        ..PutIntegrityInput::default()
    })
    .map_err(|_| corrupt())?;

    let upload = Upload::new(
        UploadReader(body),
        Some(ByteLength::for_put(length).map_err(|_| corrupt())?),
        &integrity,
        || Ok(ExpectedDigests::default()),
    )?;

    Ok((integrity, upload))
}

pub(super) async fn put(worker: &Worker, attempt: &Attempt) -> Result<Outcome, Error> {
    let (representation, metadata) = publication_fields(&attempt.representation, &attempt.token)?;
    let target = identity(worker, &attempt.key)?;
    let (integrity, body) = source(worker, attempt, None, attempt.length, attempt.digest).await?;

    let request = PutRequest {
        bucket: target.bucket,
        key: target.key,
        expected_owner: target.expected_owner,
        content_length: Some(ByteLength::for_put(attempt.length).map_err(|_| corrupt())?),
        representation,
        metadata,
        tags: None,
        integrity,
        conditions: create_only()?,
    };

    let claim = attempt.claim;

    worker
        .operation
        .commit_cache(move |db| db.dispatch_delivery(claim, "Put"))
        .await?;

    let send = worker.origin.attempt(false);
    let result = worker.origin.put(request, body, send.clone()).await;

    match result {
        Ok(output)
            if output.checksum_type != Some(ChecksumType::Composite)
                && output.checksum_sha256 == Some(Checksum::Sha256(attempt.digest).encode()) =>
        {
            Ok(confirmed("Put", output, send.request_id()))
        }
        Ok(_) => Ok(failed("MissingProof", true, Some(100))),
        Err(error) => {
            let started = send.dispatched.load(Ordering::Acquire);
            Ok(failure(attempt, &error, started))
        }
    }
}

pub(super) fn confirmed(
    kind: &'static str,
    output: Written,
    request_id: Option<String>,
) -> Outcome {
    if !(2..=1024).contains(&output.etag.len()) {
        return failed("MissingProof", true, Some(100));
    }

    if output
        .version_id
        .as_ref()
        .is_some_and(|id| !(1..=1024).contains(&id.len()))
    {
        return failed("MissingProof", true, Some(100));
    }

    Outcome::Confirmed(Proof {
        kind,
        composite_sha256: if kind == "Complete" {
            output.checksum_sha256
        } else {
            None
        },
        etag: output.etag,
        version_id: output.version_id,
        request_id,
    })
}

// Without a marker, only fields actually returned by the origin can prove
// that this is a different representation.
fn contradicts(actual: &RepresentationInput, expected: &RepresentationInput) -> bool {
    [
        (&actual.content_type, &expected.content_type),
        (&actual.content_encoding, &expected.content_encoding),
        (&actual.content_disposition, &expected.content_disposition),
        (&actual.content_language, &expected.content_language),
        (&actual.cache_control, &expected.cache_control),
    ]
    .into_iter()
    .any(|(actual, expected)| actual.is_some() && actual != expected)
        || (actual.expires.is_some() && actual.expires != expected.expires)
}

// Only an explicit missing key permits a new conditional contender. Denial,
// a missing bucket or a bodyless error cannot establish that fact.
pub(super) async fn reconcile(
    worker: &Worker,
    attempt: &Attempt,
) -> Result<Option<Outcome>, Error> {
    let request = identity(worker, &attempt.key)?;

    let (facts, body) = match worker.origin.get(&request, false).await {
        Err(Error::Service {
            status: 404,
            code: Some(code),
            ..
        }) if code == "NoSuchKey" => return Ok(None),
        result => result?,
    };

    let (representation, metadata) = publication_fields(&attempt.representation, &attempt.token)?;
    let token = facts.metadata.entries().get(TOKEN);
    let actual = facts.representation.fields();
    let mut expected = representation.fields().clone();
    expected.expires = expected.expires.map(crate::EpochMillis::floor_to_second);

    if expected.content_type.is_none()
        && matches!(
            actual.content_type.as_deref(),
            Some("binary/octet-stream" | "application/octet-stream")
        )
    {
        expected.content_type.clone_from(&actual.content_type);
    }

    if let Some(token) = token {
        if Some(token) != metadata.entries().get(TOKEN) {
            return Ok(Some(Outcome::Conflict));
        }

        if facts.content_length != attempt.length
            || &expected != actual
            || facts.metadata != metadata
        {
            return Ok(Some(failed("IntegrityMismatch", true, None)));
        }
    } else if facts.content_length != attempt.length
        || contradicts(actual, &expected)
        || facts
            .metadata
            .entries()
            .iter()
            .any(|(key, value)| metadata.entries().get(key) != Some(value))
    {
        return Ok(Some(Outcome::Conflict));
    }

    let mut reader = body.into_async_read();
    let mut buffer = vec![0; crate::connection::objects::CHUNK_BYTES];
    let mut hash = Sha256::new();
    let mut length = 0_u64;

    loop {
        let count = tokio::time::timeout(Duration::from_secs(30), reader.read(&mut buffer))
            .await
            .map_err(|_| Error::Unavailable)?
            .map_err(|_| Error::Unavailable)?;

        if count == 0 {
            break;
        }

        hash.update(&buffer[..count]);

        let count =
            u64::try_from(count).map_err(|_| OperationError::new(OperationFailure::IoError))?;

        length = length.checked_add(count).ok_or_else(corrupt)?;

        worker
            .origin
            .traffic
            .remote_read_bytes
            .fetch_add(count, Ordering::Relaxed);
    }

    let digest: [u8; 32] = hash.finalize().into();

    // Without a marker, different bytes prove a conflict. Identical bytes
    // alone cannot identify the writer.
    if token.is_none() {
        if length == attempt.length && digest != attempt.digest {
            return Ok(Some(Outcome::Conflict));
        }

        return Ok(Some(failed("MissingProof", true, None)));
    }

    if length != attempt.length || digest != attempt.digest {
        return Ok(Some(failed("IntegrityMismatch", true, None)));
    }

    Ok(Some(Outcome::Confirmed(Proof {
        kind: "Get",
        composite_sha256: None,
        etag: facts.etag,
        version_id: facts.version_id,
        request_id: facts.request_id,
    })))
}
