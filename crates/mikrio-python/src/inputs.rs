//! Build object and multipart requests for `Store` and `S3Store`.

use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyMapping, PyString};

use crate::{multipart, native_error, values};

pub(super) fn head_bucket(
    bucket: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
) -> PyResult<mikrio::HeadBucketInput> {
    let mut builder = mikrio::HeadBucketInput::builder(values::string(bucket)?);

    if let Some(owner) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(owner)?);
    }

    builder
        .build()
        .map_err(|error| native_error(bucket.py(), &error))
}

pub(super) struct ListObjectsInput<'a, 'py> {
    pub(super) bucket: &'a Bound<'py, PyString>,
    pub(super) expected_bucket_owner: Option<&'a Bound<'py, PyString>>,
    pub(super) prefix: Option<&'a Bound<'py, PyString>>,
    pub(super) delimiter: Option<&'a Bound<'py, PyString>>,
    pub(super) max_keys: Option<&'a Bound<'py, PyAny>>,
    pub(super) continuation_token: Option<&'a Bound<'py, PyString>>,
    pub(super) start_after: Option<&'a Bound<'py, PyString>>,
}

impl ListObjectsInput<'_, '_> {
    pub(super) fn try_into_input(self) -> PyResult<mikrio::ListObjectsV2Input> {
        let mut builder = mikrio::ListObjectsV2Input::builder(values::string(self.bucket)?);

        if let Some(value) = self.expected_bucket_owner {
            builder = builder.expected_bucket_owner(values::string(value)?);
        }

        if let Some(value) = self.prefix {
            builder = builder.prefix(values::string(value)?);
        }

        if let Some(value) = self.delimiter {
            builder = builder.delimiter(values::string(value)?);
        }

        if let Some(value) = self.start_after {
            builder = builder.start_after(values::string(value)?);
        }

        if let Some(value) = self.continuation_token {
            builder = builder.continuation_token(values::string(value)?);
        }

        if let Some(value) = self.max_keys {
            let value = u32::try_from(values::integer(value)?).map_err(|_| {
                crate::storage_error(
                    self.bucket.py(),
                    "InvalidArgument",
                    "page size is outside the supported range",
                )
            })?;

            builder = builder.max_keys(value);
        }

        builder
            .build()
            .map_err(|error| native_error(self.bucket.py(), &error))
    }
}

/// Keyword arguments shared by GET and HEAD.
pub(super) struct ReadInput<'a, 'py> {
    pub(super) bucket: &'a Bound<'py, PyString>,
    pub(super) key: &'a Bound<'py, PyString>,
    pub(super) expected_bucket_owner: Option<&'a Bound<'py, PyString>>,
    pub(super) checksum_mode: Option<&'a Bound<'py, PyString>>,
    pub(super) range: Option<&'a Bound<'py, PyString>>,
    pub(super) part_number: Option<&'a Bound<'py, PyAny>>,
    pub(super) if_match: Option<&'a Bound<'py, PyString>>,
    pub(super) if_none_match: Option<&'a Bound<'py, PyString>>,
    pub(super) if_modified_since: Option<&'a Bound<'py, PyAny>>,
    pub(super) if_unmodified_since: Option<&'a Bound<'py, PyAny>>,
    pub(super) response_content_type: Option<&'a Bound<'py, PyString>>,
    pub(super) response_content_encoding: Option<&'a Bound<'py, PyString>>,
    pub(super) response_content_disposition: Option<&'a Bound<'py, PyString>>,
    pub(super) response_content_language: Option<&'a Bound<'py, PyString>>,
    pub(super) response_cache_control: Option<&'a Bound<'py, PyString>>,
    pub(super) response_expires: Option<&'a Bound<'py, PyAny>>,
}

impl ReadInput<'_, '_> {
    pub(super) fn try_into_input(self) -> PyResult<mikrio::GetObjectInput> {
        let mut builder = mikrio::GetObjectInput::builder(
            values::string(self.bucket)?,
            values::string(self.key)?,
        );

        if let Some(value) = self.expected_bucket_owner {
            builder = builder.expected_bucket_owner(values::string(value)?);
        }

        if let Some(value) = self.checksum_mode {
            builder = builder.checksum_mode(values::checksum_mode(value)?);
        }

        if let Some(value) = self.range {
            builder = builder.range(values::string(value)?);
        }

        if let Some(value) = self.part_number {
            builder = builder.part_number(multipart::count(value)?);
        }

        if let Some(value) = self.response_content_type {
            builder = builder.response_content_type(values::string(value)?);
        }

        if let Some(value) = self.response_content_encoding {
            builder = builder.response_content_encoding(values::string(value)?);
        }

        if let Some(value) = self.response_content_disposition {
            builder = builder.response_content_disposition(values::string(value)?);
        }

        if let Some(value) = self.response_content_language {
            builder = builder.response_content_language(values::string(value)?);
        }

        if let Some(value) = self.response_cache_control {
            builder = builder.response_cache_control(values::string(value)?);
        }

        if let Some(value) = self.response_expires {
            builder = builder.response_expires(values::timestamp(value)?);
        }

        if let Some(value) = self.if_match {
            builder = builder.if_match(values::string(value)?);
        }

        if let Some(value) = self.if_none_match {
            builder = builder.if_none_match(values::string(value)?);
        }

        if let Some(value) = self.if_modified_since {
            builder = builder.if_modified_since(values::timestamp(value)?);
        }

        if let Some(value) = self.if_unmodified_since {
            builder = builder.if_unmodified_since(values::timestamp(value)?);
        }

        builder
            .build()
            .map_err(|error| native_error(self.bucket.py(), &error))
    }
}

fn upload_length(
    declared: Option<&Bound<'_, PyAny>>,
    bytes: Option<&Bound<'_, PyBytes>>,
) -> PyResult<Option<u64>> {
    if let Some(value) = declared {
        return values::integer(value).map(Some);
    }

    Ok(bytes.and_then(|bytes| u64::try_from(bytes.as_bytes().len()).ok()))
}

pub(super) fn put_builder(
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    content_length: Option<&Bound<'_, PyAny>>,
    bytes: Option<&Bound<'_, PyBytes>>,
    content_type: Option<&Bound<'_, PyString>>,
    content_encoding: Option<&Bound<'_, PyString>>,
    content_disposition: Option<&Bound<'_, PyString>>,
    content_language: Option<&Bound<'_, PyString>>,
    cache_control: Option<&Bound<'_, PyString>>,
    expires: Option<&Bound<'_, PyAny>>,
    metadata: Option<&Bound<'_, PyMapping>>,
    tags: Option<&Bound<'_, PyAny>>,
    checksum_algorithm: Option<&Bound<'_, PyString>>,
    content_md5: Option<&Bound<'_, PyString>>,
    checksum_crc32: Option<&Bound<'_, PyString>>,
    checksum_crc32c: Option<&Bound<'_, PyString>>,
    checksum_sha1: Option<&Bound<'_, PyString>>,
    checksum_sha256: Option<&Bound<'_, PyString>>,
    checksum_crc64_nvme: Option<&Bound<'_, PyString>>,
    if_match: Option<&Bound<'_, PyString>>,
    if_none_match: Option<&Bound<'_, PyString>>,
    source: mikrio::BodySource,
) -> PyResult<mikrio::PutObjectInputBuilder> {
    let mut builder =
        mikrio::PutObjectInput::builder(values::string(bucket)?, values::string(key)?, source);

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = upload_length(content_length, bytes)? {
        builder = builder.content_length(value);
    }

    if let Some(value) = content_type {
        builder = builder.content_type(values::string(value)?);
    }

    if let Some(value) = content_encoding {
        builder = builder.content_encoding(values::string(value)?);
    }

    if let Some(value) = content_disposition {
        builder = builder.content_disposition(values::string(value)?);
    }

    if let Some(value) = content_language {
        builder = builder.content_language(values::string(value)?);
    }

    if let Some(value) = cache_control {
        builder = builder.cache_control(values::string(value)?);
    }

    if let Some(value) = expires {
        builder = builder.expires(values::timestamp(value)?);
    }

    if let Some(value) = metadata {
        builder = builder.metadata(values::metadata(value.as_any())?);
    }

    if let Some(value) = tags {
        builder = builder.tags(values::tags(value)?);
    }

    if let Some(value) = checksum_algorithm {
        builder = builder.checksum_algorithm(values::checksum_algorithm(value)?);
    }

    if let Some(value) = content_md5 {
        builder = builder.content_md5(values::string(value)?);
    }

    if let Some(value) = checksum_crc32 {
        builder = builder.checksum_crc32(values::string(value)?);
    }

    if let Some(value) = checksum_crc32c {
        builder = builder.checksum_crc32c(values::string(value)?);
    }

    if let Some(value) = checksum_sha1 {
        builder = builder.checksum_sha1(values::string(value)?);
    }

    if let Some(value) = checksum_sha256 {
        builder = builder.checksum_sha256(values::string(value)?);
    }

    if let Some(value) = checksum_crc64_nvme {
        builder = builder.checksum_crc64_nvme(values::string(value)?);
    }

    if let Some(value) = if_match {
        builder = builder.if_match(values::string(value)?);
    }

    if let Some(value) = if_none_match {
        builder = builder.if_none_match(values::string(value)?);
    }

    Ok(builder)
}

pub(super) fn delete_object(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    if_match: Option<&Bound<'_, PyString>>,
) -> PyResult<mikrio::DeleteObjectInput> {
    let mut builder =
        mikrio::DeleteObjectInput::builder(values::string(bucket)?, values::string(key)?);

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = if_match {
        builder = builder.if_match(values::string(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}

pub(super) fn create_multipart_upload(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    content_type: Option<&Bound<'_, PyString>>,
    content_encoding: Option<&Bound<'_, PyString>>,
    content_disposition: Option<&Bound<'_, PyString>>,
    content_language: Option<&Bound<'_, PyString>>,
    cache_control: Option<&Bound<'_, PyString>>,
    expires: Option<&Bound<'_, PyAny>>,
    metadata: Option<&Bound<'_, PyMapping>>,
    tags: Option<&Bound<'_, PyAny>>,
    checksum_algorithm: Option<&Bound<'_, PyString>>,
    checksum_type: Option<&Bound<'_, PyString>>,
) -> PyResult<mikrio::CreateMultipartUploadInput> {
    let mut builder =
        mikrio::CreateMultipartUploadInput::builder(values::string(bucket)?, values::string(key)?);

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = content_type {
        builder = builder.content_type(values::string(value)?);
    }

    if let Some(value) = content_encoding {
        builder = builder.content_encoding(values::string(value)?);
    }

    if let Some(value) = content_disposition {
        builder = builder.content_disposition(values::string(value)?);
    }

    if let Some(value) = content_language {
        builder = builder.content_language(values::string(value)?);
    }

    if let Some(value) = cache_control {
        builder = builder.cache_control(values::string(value)?);
    }

    if let Some(value) = expires {
        builder = builder.expires(values::timestamp(value)?);
    }

    if let Some(value) = metadata {
        builder = builder.metadata(values::metadata(value.as_any())?);
    }

    if let Some(value) = tags {
        builder = builder.tags(values::tags(value)?);
    }

    if let Some(value) = checksum_algorithm {
        builder = builder.checksum_algorithm(values::checksum_algorithm(value)?);
    }

    if let Some(value) = checksum_type {
        builder = builder.checksum_type(multipart::checksum_type(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}

pub(super) fn upload_part(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    upload_id: &Bound<'_, PyString>,
    part_number: &Bound<'_, PyAny>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    content_length: Option<&Bound<'_, PyAny>>,
    bytes: Option<&Bound<'_, PyBytes>>,
    checksum_algorithm: Option<&Bound<'_, PyString>>,
    content_md5: Option<&Bound<'_, PyString>>,
    checksum_crc32: Option<&Bound<'_, PyString>>,
    checksum_crc32c: Option<&Bound<'_, PyString>>,
    checksum_sha1: Option<&Bound<'_, PyString>>,
    checksum_sha256: Option<&Bound<'_, PyString>>,
    checksum_crc64_nvme: Option<&Bound<'_, PyString>>,
    source: mikrio::BodySource,
) -> PyResult<mikrio::UploadPartInput> {
    let mut builder = mikrio::UploadPartInput::builder(
        values::string(bucket)?,
        values::string(key)?,
        values::string(upload_id)?,
        multipart::count(part_number)?,
        source,
    );

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = upload_length(content_length, bytes)? {
        builder = builder.content_length(value);
    }

    if let Some(value) = checksum_algorithm {
        builder = builder.checksum_algorithm(values::checksum_algorithm(value)?);
    }

    if let Some(value) = content_md5 {
        builder = builder.content_md5(values::string(value)?);
    }

    if let Some(value) = checksum_crc32 {
        builder = builder.checksum_crc32(values::string(value)?);
    }

    if let Some(value) = checksum_crc32c {
        builder = builder.checksum_crc32c(values::string(value)?);
    }

    if let Some(value) = checksum_sha1 {
        builder = builder.checksum_sha1(values::string(value)?);
    }

    if let Some(value) = checksum_sha256 {
        builder = builder.checksum_sha256(values::string(value)?);
    }

    if let Some(value) = checksum_crc64_nvme {
        builder = builder.checksum_crc64_nvme(values::string(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}

pub(super) fn complete_multipart_upload(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    upload_id: &Bound<'_, PyString>,
    parts: &Bound<'_, PyAny>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    if_match: Option<&Bound<'_, PyString>>,
    if_none_match: Option<&Bound<'_, PyString>>,
    content_length: Option<&Bound<'_, PyAny>>,
    checksum_type: Option<&Bound<'_, PyString>>,
    checksum_crc32: Option<&Bound<'_, PyString>>,
    checksum_crc32c: Option<&Bound<'_, PyString>>,
    checksum_sha1: Option<&Bound<'_, PyString>>,
    checksum_sha256: Option<&Bound<'_, PyString>>,
    checksum_crc64_nvme: Option<&Bound<'_, PyString>>,
) -> PyResult<mikrio::CompleteMultipartUploadInput> {
    let mut builder = mikrio::CompleteMultipartUploadInput::builder(
        values::string(bucket)?,
        values::string(key)?,
        values::string(upload_id)?,
        multipart::parts(parts)?,
    );

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = if_match {
        builder = builder.if_match(values::string(value)?);
    }

    if let Some(value) = if_none_match {
        builder = builder.if_none_match(values::string(value)?);
    }

    if let Some(value) = content_length {
        builder = builder.content_length(values::integer(value)?);
    }

    if let Some(value) = checksum_type {
        builder = builder.checksum_type(multipart::checksum_type(value)?);
    }

    if let Some(value) = checksum_crc32 {
        builder = builder.checksum_crc32(values::string(value)?);
    }

    if let Some(value) = checksum_crc32c {
        builder = builder.checksum_crc32c(values::string(value)?);
    }

    if let Some(value) = checksum_sha1 {
        builder = builder.checksum_sha1(values::string(value)?);
    }

    if let Some(value) = checksum_sha256 {
        builder = builder.checksum_sha256(values::string(value)?);
    }

    if let Some(value) = checksum_crc64_nvme {
        builder = builder.checksum_crc64_nvme(values::string(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}

pub(super) fn abort_multipart_upload(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    upload_id: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
) -> PyResult<mikrio::AbortMultipartUploadInput> {
    let mut builder = mikrio::AbortMultipartUploadInput::builder(
        values::string(bucket)?,
        values::string(key)?,
        values::string(upload_id)?,
    );

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}

pub(super) fn list_parts(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    key: &Bound<'_, PyString>,
    upload_id: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    part_number_marker: Option<&Bound<'_, PyAny>>,
    max_parts: Option<&Bound<'_, PyAny>>,
) -> PyResult<mikrio::ListPartsInput> {
    let mut builder = mikrio::ListPartsInput::builder(
        values::string(bucket)?,
        values::string(key)?,
        values::string(upload_id)?,
    );

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = part_number_marker {
        builder = builder.part_number_marker(multipart::count(value)?);
    }

    if let Some(value) = max_parts {
        builder = builder.max_parts(multipart::count(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}

pub(super) fn list_multipart_uploads(
    py: Python<'_>,
    bucket: &Bound<'_, PyString>,
    expected_bucket_owner: Option<&Bound<'_, PyString>>,
    prefix: Option<&Bound<'_, PyString>>,
    delimiter: Option<&Bound<'_, PyString>>,
    key_marker: Option<&Bound<'_, PyString>>,
    upload_id_marker: Option<&Bound<'_, PyString>>,
    max_uploads: Option<&Bound<'_, PyAny>>,
) -> PyResult<mikrio::ListMultipartUploadsInput> {
    let mut builder = mikrio::ListMultipartUploadsInput::builder(values::string(bucket)?);

    if let Some(value) = expected_bucket_owner {
        builder = builder.expected_bucket_owner(values::string(value)?);
    }

    if let Some(value) = prefix {
        builder = builder.prefix(values::string(value)?);
    }

    if let Some(value) = delimiter {
        builder = builder.delimiter(values::string(value)?);
    }

    if let Some(value) = key_marker {
        builder = builder.key_marker(values::string(value)?);
    }

    if let Some(value) = upload_id_marker {
        builder = builder.upload_id_marker(values::string(value)?);
    }

    if let Some(value) = max_uploads {
        builder = builder.max_uploads(multipart::count(value)?);
    }

    builder.build().map_err(|error| native_error(py, &error))
}
