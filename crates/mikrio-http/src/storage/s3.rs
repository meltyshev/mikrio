//! Signed SDK and loopback requests share the same scoped S3 operations.

use std::io;
use std::sync::{Arc, Mutex};

use http::{HeaderName, HeaderValue, StatusCode};
use mikrio_core::access::Bootstrap;
use mikrio_core::s3::{Error, Facts, S3Connection};
use s3s::access::{S3Access, S3AccessContext};
use s3s::auth::{S3Auth, SecretKey};
use s3s::dto::{
    self, GetObjectInput, GetObjectOutput, HeadBucketInput, HeadBucketOutput, HeadObjectInput,
    HeadObjectOutput, ListObjectsV2Input, ListObjectsV2Output,
};
use s3s::{S3Error, S3ErrorCode, S3Request, S3Response, S3Result, s3_error};

mod client;
mod uploads;

pub use client::{Client, Response};

use super::{body, error, identity, input, integrity::Integrity, listing, multipart, output};
use crate::access::{self, REQUEST_KEY};

pub(crate) fn listener(
    connection: S3Connection,
    bootstrap: Arc<Bootstrap>,
    host: String,
) -> io::Result<crate::Service> {
    Ok(crate::Service {
        offline: connection.offline(),
        inner: Backend {
            connection,
            embedded: false,
        }
        .service(bootstrap, host)?,
        cors: None,
        public_endpoint: None,
        connections: tokio::sync::Semaphore::new(64),
        #[cfg(feature = "testing")]
        controller: None,
    })
}

#[derive(Clone)]
struct Access {
    bootstrap: Arc<Bootstrap>,
    connection: S3Connection,
    host: String,
}

#[async_trait::async_trait]
impl S3Auth for Access {
    async fn get_secret_key(&self, key: &str) -> S3Result<SecretKey> {
        let signing = self
            .bootstrap
            .resolve(key)
            .ok_or_else(|| s3_error!(InvalidAccessKeyId))?;

        access::register(key, signing)
    }
}

#[async_trait::async_trait]
impl S3Access for Access {
    async fn check(&self, cx: &mut S3AccessContext<'_>) -> S3Result<()> {
        let signing = REQUEST_KEY
            .try_with(|slot| slot.borrow_mut().take())
            .map_err(|_| s3_error!(InternalError))?;

        let (key, signing) = signing.ok_or_else(|| s3_error!(AccessDenied))?;
        let headers = cx.headers();

        let credentials = cx.credentials().ok_or_else(|| s3_error!(AccessDenied))?;

        if credentials.access_key != key || !headers.contains_key("authorization") {
            return Err(s3_error!(AccessDenied));
        }

        if headers
            .get("host")
            .is_none_or(|host| host != self.host.as_str())
        {
            return Err(s3_error!(AccessDenied));
        }

        let operation = cx.s3_op().name();
        let read = matches!(operation, "GetObject" | "HeadObject");
        let upload = matches!(operation, "PutObject" | "UploadPart");
        let create = operation == "CreateMultipartUpload";
        let complete = operation == "CompleteMultipartUpload";

        if !matches!(
            operation,
            "HeadBucket"
                | "ListObjectsV2"
                | "GetObject"
                | "HeadObject"
                | "PutObject"
                | "DeleteObject"
                | "CreateMultipartUpload"
                | "UploadPart"
                | "ListParts"
                | "CompleteMultipartUpload"
                | "AbortMultipartUpload"
                | "ListMultipartUploads"
        ) {
            return Err(s3_error!(NotImplemented));
        }

        let bucket = cx
            .s3_path()
            .as_object()
            .map(|(bucket, _)| bucket)
            .or_else(|| cx.s3_path().as_bucket())
            .ok_or_else(|| s3_error!(AccessDenied))?;

        self.connection
            .check_scope(bucket, access::expected_owner(headers)?)
            .map_err(project)?;

        let length = headers.get("content-length");

        if !upload
            && !complete
            && (headers.contains_key("transfer-encoding")
                || length.is_some_and(|value| value != "0"))
        {
            return Err(s3_error!(InvalidRequest));
        }

        for name in headers.keys() {
            let name = name.as_str();

            if headers.get_all(name).iter().count() > 1 {
                return Err(s3_error!(InvalidRequest));
            }

            let allowed = match name {
                "if-match" => read || complete || matches!(operation, "PutObject" | "DeleteObject"),
                "if-none-match" => read || complete || operation == "PutObject",
                "if-modified-since" | "if-unmodified-since" | "range" | "x-amz-checksum-mode" => {
                    read
                }
                "x-amz-checksum-type" => create || complete,
                "x-amz-checksum-algorithm" => create || upload,
                "x-amz-mp-object-size" => complete,
                "x-amz-sdk-checksum-algorithm"
                | "x-amz-decoded-content-length"
                | "x-amz-trailer" => upload,
                "x-amz-checksum-crc32"
                | "x-amz-checksum-crc32c"
                | "x-amz-checksum-crc64nvme"
                | "x-amz-checksum-sha1"
                | "x-amz-checksum-sha256" => upload || complete,
                "x-amz-content-sha256"
                | "x-amz-date"
                | "x-amz-expected-bucket-owner"
                | "x-amz-user-agent" => true,
                _ if name.starts_with("x-amz-meta-") => create || operation == "PutObject",
                _ => !name.starts_with("x-amz-"),
            };

            if !allowed {
                return Err(s3_error!(NotImplemented));
            }
        }

        let mut names = std::collections::HashSet::new();

        for pair in cx
            .uri()
            .query()
            .into_iter()
            .flat_map(|query| query.split('&'))
        {
            let (name, value) = pair.split_once('=').unwrap_or((pair, ""));

            if !names.insert(name) {
                return Err(s3_error!(InvalidRequest));
            }

            if name == "x-id" && value == operation {
                continue;
            }

            let allowed = match operation {
                "ListObjectsV2" => matches!(
                    name,
                    "list-type"
                        | "prefix"
                        | "delimiter"
                        | "continuation-token"
                        | "start-after"
                        | "max-keys"
                        | "encoding-type"
                ),
                "CreateMultipartUpload" => name == "uploads",
                "UploadPart" => matches!(name, "partNumber" | "uploadId"),
                "AbortMultipartUpload" | "CompleteMultipartUpload" => name == "uploadId",
                "ListParts" => matches!(name, "uploadId" | "max-parts" | "part-number-marker"),
                "ListMultipartUploads" => matches!(
                    name,
                    "uploads"
                        | "prefix"
                        | "delimiter"
                        | "key-marker"
                        | "upload-id-marker"
                        | "max-uploads"
                        | "encoding-type"
                ),
                _ => false,
            };

            if !allowed {
                return Err(s3_error!(NotImplemented));
            }
        }

        cx.extensions_mut().insert(Arc::new(signing.verified()));
        Ok(())
    }
}

struct Backend {
    connection: S3Connection,
    embedded: bool,
}

impl Backend {
    fn service(
        self,
        bootstrap: Arc<Bootstrap>,
        host: String,
    ) -> io::Result<s3s::service::S3Service> {
        let config = crate::protocol_config(&self.connection.info().record.region)?;

        let access = Access {
            bootstrap,
            connection: self.connection.clone(),
            host,
        };

        Ok(crate::protocol(self, access, config))
    }
}

#[async_trait::async_trait]
impl s3s::S3 for Backend {
    async fn put_object(
        &self,
        mut request: S3Request<dto::PutObjectInput>,
    ) -> S3Result<S3Response<dto::PutObjectOutput>> {
        identity(&request)?;
        let integrity = Integrity::parse(&request)?;
        let put = input::put(&request, integrity.input.clone(), integrity.length)?;

        let source = request
            .input
            .body
            .take()
            .ok_or_else(|| s3_error!(InvalidRequest))?;

        let result = self
            .connection
            .put_object(put, body::Upload::new(source), move || integrity.finish())
            .await
            .map_err(project)?;

        let mut response = S3Response::new(dto::PutObjectOutput {
            e_tag: Some(result.etag.parse().map_err(|_| s3_error!(InternalError))?),
            version_id: result.version_id,
            checksum_type: result.checksum_type.map(multipart::wire_type),
            checksum_crc32: result.checksum_crc32,
            checksum_crc32c: result.checksum_crc32c,
            checksum_crc64nvme: result.checksum_crc64_nvme,
            checksum_sha1: result.checksum_sha1,
            checksum_sha256: result.checksum_sha256,
            ..dto::PutObjectOutput::default()
        });

        delivery_headers(&mut response.headers, result.delivery)?;
        Ok(response)
    }

    async fn delete_object(
        &self,
        request: S3Request<dto::DeleteObjectInput>,
    ) -> S3Result<S3Response<dto::DeleteObjectOutput>> {
        identity(&request)?;
        Integrity::bodyless(&request)?;
        let (read, condition) = input::delete(&request)?;

        let result = self
            .connection
            .delete_object(read, condition)
            .await
            .map_err(project)?;

        Ok(S3Response::new(dto::DeleteObjectOutput {
            version_id: result.version_id,
            delete_marker: result.delete_marker,
            ..dto::DeleteObjectOutput::default()
        }))
    }

    async fn create_multipart_upload(
        &self,
        request: S3Request<dto::CreateMultipartUploadInput>,
    ) -> S3Result<S3Response<dto::CreateMultipartUploadOutput>> {
        identity(&request)?;
        let operation = multipart::create_request(&request)?;

        let created = self
            .connection
            .create_multipart_upload(operation)
            .await
            .map_err(project)?;

        Ok(S3Response::new(dto::CreateMultipartUploadOutput {
            bucket: Some(request.input.bucket),
            key: Some(request.input.key),
            upload_id: Some(created.upload_id),
            checksum_algorithm: Some(dto::ChecksumAlgorithm::from_static(
                created.checksum.algorithm().as_str(),
            )),
            checksum_type: Some(multipart::wire_type(created.checksum.checksum_type())),
            ..dto::CreateMultipartUploadOutput::default()
        }))
    }

    async fn upload_part(
        &self,
        mut request: S3Request<dto::UploadPartInput>,
    ) -> S3Result<S3Response<dto::UploadPartOutput>> {
        identity(&request)?;
        let integrity = Integrity::from_request(&request, request.input.content_length)?;
        let input = &mut request.input;

        let target = uploads::target(
            &input.bucket,
            &input.key,
            &input.upload_id,
            &request.headers,
        )?;

        let source = input.body.take().ok_or_else(|| s3_error!(InvalidRequest))?;

        let result = self
            .connection
            .upload_part(
                target,
                multipart::number(input.part_number)?,
                integrity.length,
                integrity.input.clone(),
                body::Upload::new(source),
                move || integrity.finish(),
            )
            .await
            .map_err(project)?;

        Ok(S3Response::new(dto::UploadPartOutput {
            e_tag: Some(result.etag.parse().map_err(|_| s3_error!(InternalError))?),
            checksum_crc32: result.checksum_crc32,
            checksum_crc32c: result.checksum_crc32c,
            checksum_crc64nvme: result.checksum_crc64_nvme,
            checksum_sha1: result.checksum_sha1,
            checksum_sha256: result.checksum_sha256,
            ..dto::UploadPartOutput::default()
        }))
    }

    async fn complete_multipart_upload(
        &self,
        mut request: S3Request<dto::CompleteMultipartUploadInput>,
    ) -> S3Result<S3Response<dto::CompleteMultipartUploadOutput>> {
        identity(&request)?;

        let operation = multipart::completion::parse(
            &mut request,
            uploads::target,
            mikrio_core::multipart::CompletionParts::from_origin,
        )?;

        let result = self
            .connection
            .complete_multipart_upload(operation)
            .await
            .map_err(project)?;

        let mut response = S3Response::new(dto::CompleteMultipartUploadOutput {
            bucket: Some(request.input.bucket),
            key: Some(request.input.key),
            e_tag: Some(result.etag.parse().map_err(|_| s3_error!(InternalError))?),
            version_id: result.version_id,
            checksum_type: result.checksum_type.map(multipart::wire_type),
            checksum_crc32: result.checksum_crc32,
            checksum_crc32c: result.checksum_crc32c,
            checksum_crc64nvme: result.checksum_crc64_nvme,
            checksum_sha1: result.checksum_sha1,
            checksum_sha256: result.checksum_sha256,
            ..dto::CompleteMultipartUploadOutput::default()
        });

        delivery_headers(&mut response.headers, result.delivery)?;
        Ok(response)
    }

    async fn abort_multipart_upload(
        &self,
        request: S3Request<dto::AbortMultipartUploadInput>,
    ) -> S3Result<S3Response<dto::AbortMultipartUploadOutput>> {
        identity(&request)?;
        Integrity::bodyless(&request)?;
        let input = request.input;

        let target = uploads::target(
            &input.bucket,
            &input.key,
            &input.upload_id,
            &request.headers,
        )?;

        self.connection
            .abort_multipart_upload(target)
            .await
            .map_err(project)?;

        Ok(S3Response::new(dto::AbortMultipartUploadOutput::default()))
    }

    async fn list_parts(
        &self,
        request: S3Request<dto::ListPartsInput>,
    ) -> S3Result<S3Response<dto::ListPartsOutput>> {
        uploads::parts(&self.connection, request).await
    }

    async fn list_multipart_uploads(
        &self,
        request: S3Request<dto::ListMultipartUploadsInput>,
    ) -> S3Result<S3Response<dto::ListMultipartUploadsOutput>> {
        uploads::list(&self.connection, request).await
    }

    async fn head_bucket(
        &self,
        request: S3Request<HeadBucketInput>,
    ) -> S3Result<S3Response<HeadBucketOutput>> {
        identity(&request)?;
        Integrity::bodyless(&request)?;

        let region = self
            .connection
            .head_bucket(
                &request.input.bucket,
                request.input.expected_bucket_owner.as_deref(),
            )
            .await
            .map_err(project)?;

        Ok(S3Response::new(HeadBucketOutput {
            bucket_region: Some(region),
            ..HeadBucketOutput::default()
        }))
    }

    async fn list_objects_v2(
        &self,
        request: S3Request<ListObjectsV2Input>,
    ) -> S3Result<S3Response<ListObjectsV2Output>> {
        identity(&request)?;
        Integrity::bodyless(&request)?;
        let (operation, encoded) = listing::object_request(&request)?;

        let page = self
            .connection
            .list_objects_v2(operation)
            .await
            .map_err(project)?;

        listing::object_response(request.input, page, encoded)
    }

    async fn head_object(
        &self,
        request: S3Request<HeadObjectInput>,
    ) -> S3Result<S3Response<HeadObjectOutput>> {
        let request = request.map_input(input::head);
        identity(&request)?;
        Integrity::bodyless(&request)?;
        let checksums = input::checksums(&request.headers)?;

        let facts = self
            .connection
            .head_object(input::read(&request)?, checksums)
            .await
            .map_err(project)?;

        let (metadata, headers) = metadata(facts)?;
        let mut response = S3Response::new(metadata);
        response.headers = headers;
        Ok(response)
    }

    async fn get_object(
        &self,
        request: S3Request<GetObjectInput>,
    ) -> S3Result<S3Response<GetObjectOutput>> {
        identity(&request)?;
        Integrity::bodyless(&request)?;
        let checksums = input::checksums(&request.headers)?;

        let (facts, body) = self
            .connection
            .get_object(input::read(&request)?, checksums)
            .await
            .map_err(project)?;

        let length = facts.content_length;
        let (metadata, headers) = metadata(facts)?;

        let mut response = if self.embedded {
            let mut response = S3Response::new(output::get(metadata, None));
            let cursor: client::Cursor = Arc::new(Mutex::new(Some((body, length))));
            response.extensions.insert(cursor);
            response
        } else {
            S3Response::new(output::get(metadata, Some(body::download(body))))
        };

        response.headers = headers;
        Ok(response)
    }
}

fn delivery_headers(
    headers: &mut http::HeaderMap,
    delivery: Option<(String, mikrio_core::s3::DeliveryState)>,
) -> S3Result<()> {
    if let Some((id, state)) = delivery {
        headers.insert(
            "x-mikrio-delivery-id",
            HeaderValue::try_from(id).map_err(|_| s3_error!(InternalError))?,
        );

        headers.insert(
            "x-mikrio-delivery-state",
            HeaderValue::from_static(state.as_str()),
        );
    }

    Ok(())
}

fn metadata(facts: Facts) -> S3Result<(HeadObjectOutput, http::HeaderMap)> {
    let invalid = || s3_error!(InternalError);
    let mut headers = http::HeaderMap::new();

    for (name, value) in facts.headers {
        headers.insert(
            HeaderName::try_from(name).map_err(|_| invalid())?,
            HeaderValue::try_from(value).map_err(|_| invalid())?,
        );
    }

    for (name, value) in facts.checksums {
        let name = format!("x-amz-checksum-{}", name.to_ascii_lowercase());

        headers.insert(
            HeaderName::try_from(name).map_err(|_| invalid())?,
            HeaderValue::try_from(value).map_err(|_| invalid())?,
        );
    }

    let fields = facts.representation.fields();

    let output = HeadObjectOutput {
        accept_ranges: Some("bytes".into()),
        content_length: Some(i64::try_from(facts.content_length).map_err(|_| invalid())?),
        content_range: facts.content_range,
        content_type: fields.content_type.clone(),
        content_disposition: fields.content_disposition.clone(),
        content_encoding: fields.content_encoding.clone(),
        content_language: fields.content_language.clone(),
        cache_control: fields.cache_control.clone(),
        expires: fields.expires.map(output::expires).transpose()?,
        e_tag: Some(facts.etag.parse().map_err(|_| invalid())?),
        last_modified: Some(output::timestamp(facts.last_modified)?),
        metadata: Some(facts.metadata.into_entries().into_iter().collect()),
        parts_count: facts
            .parts_count
            .map(i32::try_from)
            .transpose()
            .map_err(|_| invalid())?,
        tag_count: facts
            .tag_count
            .map(i32::try_from)
            .transpose()
            .map_err(|_| invalid())?,
        version_id: facts.version_id,
        checksum_type: facts.checksum_type.map(multipart::wire_type),
        ..HeadObjectOutput::default()
    };

    Ok((output, headers))
}

fn project(error: Error) -> S3Error {
    match error {
        Error::Local(cause) => error::operation(&cause),
        Error::OfflineMiss => s3_error!(ServiceUnavailable),
        Error::CapacityExceeded => {
            let mut error = s3_error!(InternalError);
            error.set_status_code(StatusCode::INSUFFICIENT_STORAGE);
            error
        }
        Error::Unsupported => s3_error!(NotImplemented),
        Error::Service {
            status,
            code,
            request_id,
            validators,
            ..
        } => {
            let code = code
                .as_deref()
                .and_then(|code| S3ErrorCode::from_bytes(code.as_bytes()))
                .unwrap_or_else(|| match status {
                    304 => S3ErrorCode::NotModified,
                    403 => S3ErrorCode::AccessDenied,
                    412 => S3ErrorCode::PreconditionFailed,
                    416 => S3ErrorCode::InvalidRange,
                    _ => S3ErrorCode::InternalError,
                });

            let mut error = if let Some(validators) = validators {
                output::not_modified(&validators).unwrap_or_else(|error| error)
            } else {
                S3Error::new(code)
            };

            if let Some(id) = request_id {
                error.set_request_id(id);
            }

            // Embedded completion failures can arrive with a 200 transport
            // status. Preserve the modeled failure instead of emitting success.
            if status >= 300 {
                error.set_status_code(
                    StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_GATEWAY),
                );
            }

            error
        }
        Error::Unavailable | Error::BeforeDispatch | Error::InvalidResponse => {
            let mut error = s3_error!(InternalError);
            error.set_status_code(StatusCode::BAD_GATEWAY);
            error
        }
    }
}
