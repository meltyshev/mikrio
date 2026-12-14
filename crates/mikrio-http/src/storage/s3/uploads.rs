use mikrio_core::multipart::UploadRequest;
use mikrio_core::object::{BucketName, ObjectKey};
use mikrio_core::s3::S3Connection;
use s3s::{S3Request, S3Response, S3Result, dto, s3_error};

use super::multipart::listing;
use super::{Integrity, identity, multipart, output, project};

pub(super) fn target(
    bucket: &str,
    key: &str,
    id: &str,
    headers: &http::HeaderMap,
) -> S3Result<UploadRequest<String>> {
    Ok(UploadRequest {
        bucket: BucketName::parse(bucket).map_err(|_| s3_error!(InvalidBucketName))?,
        key: ObjectKey::parse(key).map_err(|_| s3_error!(InvalidArgument))?,
        upload_id: id.to_owned(),
        expected_owner: crate::access::expected_owner(headers)?.map(str::to_owned),
    })
}

pub(super) async fn parts(
    connection: &S3Connection,
    request: S3Request<dto::ListPartsInput>,
) -> S3Result<S3Response<dto::ListPartsOutput>> {
    identity(&request)?;
    Integrity::bodyless(&request)?;
    let operation = listing::part_request(&request, target)?;
    let page = connection.list_parts(operation).await.map_err(project)?;

    listing::part_response(
        request.input,
        page.parts,
        page.next_part_number_marker,
        page.checksum,
        page.initiator,
        page.owner,
        page.storage_class.map(dto::StorageClass::from),
    )
}

pub(super) async fn list(
    connection: &S3Connection,
    request: S3Request<dto::ListMultipartUploadsInput>,
) -> S3Result<S3Response<dto::ListMultipartUploadsOutput>> {
    identity(&request)?;
    Integrity::bodyless(&request)?;
    let (operation, encoded) = listing::upload_request(&request)?;

    let page = connection
        .list_multipart_uploads(operation)
        .await
        .map_err(project)?;

    let uploads = page
        .uploads
        .into_iter()
        .map(|upload| {
            Ok(dto::MultipartUpload {
                key: Some(upload.key),
                initiated: Some(output::timestamp(upload.initiated)?),
                upload_id: Some(upload.upload_id),
                checksum_algorithm: upload
                    .checksum_algorithm
                    .map(|algorithm| dto::ChecksumAlgorithm::from_static(algorithm.as_str())),
                checksum_type: upload.checksum_type.map(multipart::wire_type),
                owner: upload.owner.map(listing::owner),
                initiator: upload.initiator.map(listing::initiator),
                storage_class: upload.storage_class.map(dto::StorageClass::from),
            })
        })
        .collect::<S3Result<Vec<_>>>()?;

    Ok(listing::upload_response(
        request.input,
        uploads,
        page.common_prefixes,
        page.next_marker,
        encoded,
    ))
}
