//! Multipart part and upload listing projections.

use mikrio_core::multipart::{
    ListPartsRequest, ListedPart, MultipartChecksum, UploadMarker, UploadRequest,
};
use s3s::s3_error;

use super::{
    BucketName, ChecksumAlgorithm, Dispatch, Integrity, S3Request, S3Response, S3Result, Storage,
    active_options, dto, identity, output, upload, wire_type,
};

const DEFAULT_PAGE_SIZE: i32 = 1000;

pub(in crate::storage) fn initiator(id: String) -> dto::Initiator {
    dto::Initiator {
        id: Some(id),
        ..dto::Initiator::default()
    }
}

pub(in crate::storage) fn owner(id: String) -> dto::Owner {
    dto::Owner {
        id: Some(id),
        ..dto::Owner::default()
    }
}

pub(in crate::storage) async fn parts(
    storage: &Storage,
    request: S3Request<dto::ListPartsInput>,
) -> S3Result<S3Response<dto::ListPartsOutput>> {
    let identity = identity(&request)?;
    active_options(&request.headers)?;
    Integrity::bodyless(&request)?;
    let operation = part_request(&request, upload)?;

    let page = Dispatch::new(&request.extensions)
        .run(storage.0.list_parts_http(identity, operation))
        .await?;

    part_response(
        request.input,
        page.parts,
        page.next_part_number_marker,
        page.checksum,
        Some(page.initiator),
        Some(page.owner.canonical_id().into()),
        Some(dto::StorageClass::from_static("STANDARD")),
    )
}

pub(in crate::storage) fn part_request<Id>(
    request: &S3Request<dto::ListPartsInput>,
    upload: impl FnOnce(&str, &str, &str, &http::HeaderMap) -> S3Result<UploadRequest<Id>>,
) -> S3Result<ListPartsRequest<Id>> {
    let input = &request.input;
    super::xml_key(&input.key)?;

    let marker = u32::try_from(input.part_number_marker.unwrap_or(0))
        .map_err(|_| s3_error!(InvalidArgument))?;

    let limit = u32::try_from(input.max_parts.unwrap_or(DEFAULT_PAGE_SIZE))
        .map_err(|_| s3_error!(InvalidArgument))?;

    let limit =
        mikrio_core::multipart::PartPageSize::new(limit).map_err(|_| s3_error!(InvalidArgument))?;

    Ok(ListPartsRequest {
        upload: upload(
            &input.bucket,
            &input.key,
            &input.upload_id,
            &request.headers,
        )?,
        part_number_marker: marker,
        max_parts: limit,
    })
}

pub(in crate::storage) fn part_response(
    input: dto::ListPartsInput,
    parts: Vec<ListedPart>,
    next_marker: Option<u32>,
    checksum: MultipartChecksum,
    initiator_id: Option<String>,
    owner_id: Option<String>,
    storage_class: Option<dto::StorageClass>,
) -> S3Result<S3Response<dto::ListPartsOutput>> {
    Ok(S3Response::new(dto::ListPartsOutput {
        bucket: Some(input.bucket),
        key: Some(input.key),
        upload_id: Some(input.upload_id),
        part_number_marker: Some(input.part_number_marker.unwrap_or(0)),
        max_parts: Some(input.max_parts.unwrap_or(DEFAULT_PAGE_SIZE)),
        is_truncated: Some(next_marker.is_some()),
        next_part_number_marker: next_marker
            .map(i32::try_from)
            .transpose()
            .map_err(|_| s3_error!(InternalError))?,
        checksum_algorithm: Some(dto::ChecksumAlgorithm::from_static(
            checksum.algorithm().as_str(),
        )),
        checksum_type: Some(wire_type(checksum.checksum_type())),
        initiator: initiator_id.map(initiator),
        owner: owner_id.map(owner),
        storage_class,
        parts: Some(part_outputs(parts)?),
        ..dto::ListPartsOutput::default()
    }))
}

pub(in crate::storage) fn upload_request(
    request: &S3Request<dto::ListMultipartUploadsInput>,
) -> S3Result<(mikrio_core::multipart::ListUploadsRequest, bool)> {
    let input = &request.input;

    // Upload ID markers are echoed literally even with encoding-type=url.
    if let Some(marker) = &input.upload_id_marker
        && !output::xml_text(marker)
    {
        return Err(s3_error!(InvalidArgument));
    }

    let encoded = match input.encoding_type.as_ref().map(dto::EncodingType::as_str) {
        None => false,
        Some("url") => true,
        Some(_) => return Err(s3_error!(InvalidArgument)),
    };

    let limit = u32::try_from(input.max_uploads.unwrap_or(DEFAULT_PAGE_SIZE))
        .map_err(|_| s3_error!(InvalidArgument))?;

    let limit = mikrio_core::multipart::UploadPageSize::new(limit)
        .map_err(|_| s3_error!(InvalidArgument))?;

    let operation = mikrio_core::multipart::ListUploadsRequest {
        bucket: BucketName::parse(&input.bucket).map_err(|_| s3_error!(InvalidBucketName))?,
        expected_owner: crate::access::expected_owner(&request.headers)?.map(str::to_owned),
        prefix: input.prefix.clone(),
        delimiter: input.delimiter.clone(),
        key_marker: input.key_marker.clone(),
        upload_id_marker: input.upload_id_marker.clone(),
        max_uploads: limit,
    };

    Ok((operation, encoded))
}

pub(in crate::storage) async fn uploads(
    storage: &Storage,
    request: S3Request<dto::ListMultipartUploadsInput>,
) -> S3Result<S3Response<dto::ListMultipartUploadsOutput>> {
    let identity = identity(&request)?;
    active_options(&request.headers)?;
    Integrity::bodyless(&request)?;
    let (operation, encoded) = upload_request(&request)?;

    let page = Dispatch::new(&request.extensions)
        .run(storage.0.list_multipart_uploads_http(identity, operation))
        .await?;

    let owner = owner(page.owner.canonical_id().into());

    let uploads = page
        .uploads
        .into_iter()
        .map(|upload| {
            Ok(dto::MultipartUpload {
                key: Some(upload.key),
                initiated: Some(output::timestamp(upload.upload_id.initiated_at())?),
                upload_id: Some(upload.upload_id.to_string()),
                checksum_algorithm: Some(dto::ChecksumAlgorithm::from_static(
                    upload.checksum.algorithm().as_str(),
                )),
                checksum_type: Some(wire_type(upload.checksum.checksum_type())),
                owner: Some(owner.clone()),
                initiator: Some(initiator(upload.initiator)),
                storage_class: Some(dto::StorageClass::from_static("STANDARD")),
            })
        })
        .collect::<S3Result<Vec<_>>>()?;

    Ok(upload_response(
        request.input,
        uploads,
        page.common_prefixes,
        page.next_marker,
        encoded,
    ))
}

pub(in crate::storage) fn upload_response(
    input: dto::ListMultipartUploadsInput,
    mut uploads: Vec<dto::MultipartUpload>,
    prefixes: Vec<String>,
    next: Option<UploadMarker>,
    encoded: bool,
) -> S3Response<dto::ListMultipartUploadsOutput> {
    let encoded = encoded
        || uploads
            .iter()
            .filter_map(|upload| upload.key.as_ref())
            .chain(&prefixes)
            .chain(next.as_ref().map(|marker| &marker.key))
            .chain(&input.prefix)
            .chain(&input.delimiter)
            .chain(&input.key_marker)
            .any(|value| !output::xml_text(value));

    let encode = |value: String| {
        if encoded {
            urlencoding::encode(&value).into_owned()
        } else {
            value
        }
    };

    if encoded {
        for upload in &mut uploads {
            upload.key = upload.key.take().map(encode);
        }
    }

    let is_truncated = next.is_some();

    let (next_key, next_upload_id) = next.map_or((None, None), |marker| {
        (Some(encode(marker.key)), marker.upload_id)
    });

    S3Response::new(dto::ListMultipartUploadsOutput {
        bucket: Some(input.bucket),
        prefix: Some(encode(input.prefix.unwrap_or_default())),
        delimiter: input.delimiter.map(encode),
        key_marker: Some(encode(input.key_marker.unwrap_or_default())),
        upload_id_marker: input.upload_id_marker,
        max_uploads: Some(input.max_uploads.unwrap_or(DEFAULT_PAGE_SIZE)),
        encoding_type: encoded.then(|| dto::EncodingType::from_static("url")),
        next_key_marker: next_key,
        next_upload_id_marker: next_upload_id,
        is_truncated: Some(is_truncated),
        uploads: Some(uploads),
        common_prefixes: Some(
            prefixes
                .into_iter()
                .map(|prefix| dto::CommonPrefix {
                    prefix: Some(encode(prefix)),
                })
                .collect(),
        ),
        ..dto::ListMultipartUploadsOutput::default()
    })
}

fn part_outputs(parts: Vec<ListedPart>) -> S3Result<Vec<dto::Part>> {
    parts
        .into_iter()
        .map(|part| {
            let mut output = dto::Part {
                part_number: Some(
                    i32::try_from(part.part_number.get()).map_err(|_| s3_error!(InternalError))?,
                ),
                e_tag: Some(part.etag.parse().map_err(|_| s3_error!(InternalError))?),
                size: Some(i64::try_from(part.size.get()).map_err(|_| s3_error!(InternalError))?),
                last_modified: Some(output::timestamp(part.last_modified)?),
                ..dto::Part::default()
            };

            let checksum = Some(part.checksum.encode());

            match part.checksum.algorithm() {
                ChecksumAlgorithm::Crc32 => output.checksum_crc32 = checksum,
                ChecksumAlgorithm::Crc32c => output.checksum_crc32c = checksum,
                ChecksumAlgorithm::Crc64Nvme => output.checksum_crc64nvme = checksum,
                ChecksumAlgorithm::Sha1 => output.checksum_sha1 = checksum,
                ChecksumAlgorithm::Sha256 => output.checksum_sha256 = checksum,
            }

            Ok(output)
        })
        .collect()
}
