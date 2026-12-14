//! Regional S3 operations. Only the credential provider loads process configuration.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use aws_config::default_provider::credentials::DefaultCredentialsChain;
use aws_credential_types::provider::error::CredentialsError;
use aws_sdk_s3::config::{
    BehaviorVersion, Region, ResponseChecksumValidation, retry::RetryConfig, timeout::TimeoutConfig,
};
use aws_sdk_s3::error::{ProvideErrorMetadata, SdkError};
use aws_sdk_s3::primitives::{ByteStream, DateTime, DateTimeFormat};
use aws_sdk_s3::types::{ChecksumMode, EncodingType};
use aws_sdk_s3::{Client, Config};
use aws_smithy_runtime_api::client::interceptors::{
    Intercept,
    context::{BeforeDeserializationInterceptorContextRef, BeforeTransmitInterceptorContextRef},
};
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::config_bag::ConfigBag;
use tokio::sync::OnceCell;

use super::{Error, Facts, Traffic};
use crate::EpochMillis;
use crate::integrity::ChecksumType;
use crate::object::{
    ByteLength, ByteRange, ListObjectsRequest, ListedObject, ObjectPage, ReadRequest,
    Representation, RepresentationInput, UserMetadata,
};

mod multipart;
#[cfg(test)]
mod tests;
mod write;

type Failure = Box<dyn std::error::Error + Send + Sync>;
type Headers = BTreeMap<String, String>;

pub(super) struct Origin {
    pub(super) bucket: String,
    pub(super) owner: String,
    pub(super) region: String,
    pub(super) traffic: Arc<Traffic>,
    pub(super) allow_unencrypted: bool,
    endpoint: String,
    profile: Option<String>,
    client: OnceCell<Client>,
}

impl Origin {
    pub(super) fn new(
        bucket: String,
        owner: String,
        region: String,
        authority: &str,
        profile: Option<String>,
    ) -> Self {
        Self {
            bucket,
            owner,
            region,
            traffic: Arc::default(),
            allow_unencrypted: false,
            endpoint: format!("https://{authority}"),
            profile,
            client: OnceCell::new(),
        }
    }

    #[cfg(feature = "testing")]
    pub(super) fn use_fixture(
        &mut self,
        port: u16,
        key: &str,
        secret: &str,
    ) -> Result<(), crate::ConnectionError> {
        use aws_sdk_s3::config::Credentials;

        let endpoint = format!("http://127.0.0.1:{port}");
        let credentials = Credentials::new(key, secret, None, None, "fixture");

        let client = Client::from_conf(
            self.config(&endpoint)
                .credentials_provider(credentials)
                .build(),
        );

        self.client
            .set(client)
            .map_err(|_| crate::ConnectionError::StoreClosing)?;

        self.endpoint = endpoint;
        self.allow_unencrypted = true;
        Ok(())
    }

    fn config(&self, endpoint: &str) -> aws_sdk_s3::config::Builder {
        let timeout = TimeoutConfig::builder()
            .connect_timeout(Duration::from_secs(5))
            .operation_timeout(Duration::from_secs(30))
            .build();

        // Start from the service builder so endpoint, redirects and alternate
        // addressing settings cannot be inherited from an SDK profile.
        Config::builder()
            .behavior_version(BehaviorVersion::latest())
            .region(Region::new(self.region.clone()))
            .endpoint_url(endpoint)
            .force_path_style(true)
            .retry_config(RetryConfig::disabled())
            .timeout_config(timeout)
            // Preserve an omitted mode. Explicit ENABLED still verifies the stream.
            .response_checksum_validation(ResponseChecksumValidation::WhenRequired)
    }

    pub(super) async fn client(&self) -> &Client {
        self.client
            .get_or_init(|| async {
                let mut chain =
                    DefaultCredentialsChain::builder().region(Region::new(self.region.clone()));

                if let Some(profile) = &self.profile {
                    chain = chain.profile_name(profile);
                }

                Client::from_conf(
                    self.config(&self.endpoint)
                        .credentials_provider(chain.build().await)
                        .build(),
                )
            })
            .await
    }

    pub(super) fn attempt(&self, validation: bool) -> Attempt {
        Attempt {
            prefix: format!("{}/{}/", self.endpoint, self.bucket),
            owner: self.owner.clone(),
            traffic: Arc::clone(&self.traffic),
            validation,
            response: Arc::default(),
            dispatched: Arc::default(),
        }
    }

    pub(super) async fn head_bucket(&self) -> Result<String, Error> {
        let output = self
            .client()
            .await
            .head_bucket()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .customize()
            .interceptor(self.attempt(false))
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        let region = output.bucket_region.ok_or(Error::InvalidResponse)?;

        if region != self.region {
            return Err(Error::InvalidResponse);
        }

        Ok(region)
    }

    pub(super) async fn list(&self, request: ListObjectsRequest) -> Result<ObjectPage, Error> {
        let output = self
            .client()
            .await
            .list_objects_v2()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .encoding_type(EncodingType::Url)
            .set_prefix(request.prefix)
            .set_delimiter(request.delimiter)
            .set_start_after(request.start_after)
            .set_continuation_token(request.continuation_token)
            .max_keys(i32::try_from(request.max_keys.get()).map_err(|_| Error::InvalidResponse)?)
            .customize()
            .interceptor(self.attempt(false))
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        if output.encoding_type != Some(EncodingType::Url)
            || output.is_truncated != Some(output.next_continuation_token.is_some())
            || output.contents().len() + output.common_prefixes().len() > 1000
        {
            return Err(Error::InvalidResponse);
        }

        let contents = output
            .contents()
            .iter()
            .map(|item| {
                Ok(ListedObject {
                    key: decode(item.key())?,
                    size: u64::try_from(item.size().ok_or(Error::InvalidResponse)?)
                        .map_err(|_| Error::InvalidResponse)?,
                    etag: item.e_tag().ok_or(Error::InvalidResponse)?.to_owned(),
                    last_modified: timestamp(*item.last_modified().ok_or(Error::InvalidResponse)?)?,
                    storage_class: item.storage_class().map(|value| value.as_str().to_owned()),
                })
            })
            .collect::<Result<_, Error>>()?;

        let common_prefixes = output
            .common_prefixes()
            .iter()
            .map(|item| decode(item.prefix()))
            .collect::<Result<_, _>>()?;

        Ok(ObjectPage {
            contents,
            common_prefixes,
            next_continuation_token: output.next_continuation_token,
        })
    }

    pub(super) async fn head(
        &self,
        request: &ReadRequest,
        checksums: bool,
        validation: bool,
    ) -> Result<Facts, Error> {
        let conditions = request.conditions.fields();
        let range = request.range.as_ref().filter(|_| !validation);
        let attempt = self.attempt(validation);

        self.client()
            .await
            .head_object()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.key.as_str())
            .set_range(range.map(|value| value.as_str().to_owned()))
            .set_checksum_mode(checksums.then_some(ChecksumMode::Enabled))
            .set_if_match(conditions.if_match.clone())
            .set_if_none_match(conditions.if_none_match.clone())
            .set_if_modified_since(conditions.if_modified_since.map(date))
            .set_if_unmodified_since(conditions.if_unmodified_since.map(date))
            .customize()
            .interceptor(attempt.clone())
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        attempt.facts(range, true)
    }

    pub(super) async fn get(
        &self,
        request: &ReadRequest,
        checksums: bool,
    ) -> Result<(Facts, ByteStream), Error> {
        let conditions = request.conditions.fields();
        let range = request.range.as_ref();
        let attempt = self.attempt(false);

        let output = self
            .client()
            .await
            .get_object()
            .bucket(&self.bucket)
            .expected_bucket_owner(&self.owner)
            .key(request.key.as_str())
            .set_range(range.map(|value| value.as_str().to_owned()))
            .set_checksum_mode(checksums.then_some(ChecksumMode::Enabled))
            .set_if_match(conditions.if_match.clone())
            .set_if_none_match(conditions.if_none_match.clone())
            .set_if_modified_since(conditions.if_modified_since.map(date))
            .set_if_unmodified_since(conditions.if_unmodified_since.map(date))
            .customize()
            .interceptor(attempt.clone())
            .send()
            .await
            .map_err(|error| service_error(&error))?;

        Ok((attempt.facts(range, false)?, output.body))
    }
}

fn date(value: EpochMillis) -> DateTime {
    DateTime::from_millis(value.get())
}

fn timestamp(value: DateTime) -> Result<EpochMillis, Error> {
    let milliseconds = value.to_millis().map_err(|_| Error::InvalidResponse)?;
    EpochMillis::new(milliseconds).map_err(|_| Error::InvalidResponse)
}

fn http_date(value: &str) -> Result<EpochMillis, Error> {
    timestamp(
        DateTime::from_str(value, DateTimeFormat::HttpDate).map_err(|_| Error::InvalidResponse)?,
    )
}

fn decode(value: Option<&str>) -> Result<String, Error> {
    urlencoding::decode(value.ok_or(Error::InvalidResponse)?)
        .map(std::borrow::Cow::into_owned)
        .map_err(|_| Error::InvalidResponse)
}

fn retry_after(value: &str) -> Option<u64> {
    if let Ok(seconds) = value.parse() {
        return Some(seconds);
    }

    let due = http_date(value).ok()?;
    let now = EpochMillis::from_system_time(std::time::SystemTime::now()).ok()?;
    Some(u64::try_from(due.get() - now.get()).ok()?.div_ceil(1000))
}

fn service_error<E: ProvideErrorMetadata>(error: &SdkError<E>) -> Error {
    if matches!(error, SdkError::ConstructionFailure(_)) {
        return Error::BeforeDispatch;
    }

    // The SDK wraps credential resolution in a dispatch failure. Provider
    // timeouts and temporary provider errors still use normal backoff.
    if let SdkError::DispatchFailure(failure) = error {
        let mut source = failure
            .as_connector_error()
            .and_then(std::error::Error::source);

        while let Some(cause) = source {
            if matches!(
                cause.downcast_ref::<CredentialsError>(),
                Some(
                    CredentialsError::CredentialsNotLoaded(_)
                        | CredentialsError::InvalidConfiguration(_)
                )
            ) {
                return Error::BeforeDispatch;
            }

            source = cause.source();
        }
    }

    let Some(response) = error.raw_response() else {
        return Error::Unavailable;
    };

    let code = error
        .as_service_error()
        .and_then(ProvideErrorMetadata::code);

    let status = response.status().as_u16();

    // A decoding failure can still carry a successful HTTP status. It must
    // never turn an SDK error document into a successful object response.
    if (200..300).contains(&status) && code.is_none() {
        return Error::InvalidResponse;
    }

    let headers = response.headers();
    let validators = if status == 304 {
        headers.get("etag").map(|etag| {
            Box::new(crate::CacheValidators {
                etag: etag.to_owned(),
                cache_control: headers.get("cache-control").map(str::to_owned),
                expires: headers
                    .get("expires")
                    .and_then(|value| http_date(value).ok()),
            })
        })
    } else {
        None
    };

    Error::Service {
        status,
        validators,
        retry_after: headers.get("retry-after").and_then(retry_after),
        code: code
            .filter(|code| {
                code.len() <= 128 && code.bytes().all(|byte| byte.is_ascii_alphanumeric())
            })
            .map(str::to_owned),
        request_id: headers
            .get("x-amz-request-id")
            .filter(|id| id.len() <= 256 && id.is_ascii())
            .map(str::to_owned),
    }
}

// Inspect the signed destination and raw response at the SDK boundary. Both
// operations use the same decoder, including conditional presence of tag count.
#[derive(Clone, Debug)]
pub(super) struct Attempt {
    pub(super) dispatched: Arc<AtomicBool>,
    prefix: String,
    owner: String,
    traffic: Arc<Traffic>,
    validation: bool,
    response: Arc<OnceLock<(u16, Headers)>>,
}

impl Intercept for Attempt {
    fn name(&self) -> &'static str {
        "Origin"
    }

    fn read_before_transmit(
        &self,
        context: &BeforeTransmitInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Failure> {
        let headers = context.request().headers();

        if headers.get("x-amz-expected-bucket-owner") != Some(self.owner.as_str()) {
            return Err("unbound S3 request".into());
        }

        if headers
            .get("authorization")
            .is_none_or(|value| !value.starts_with("AWS4-HMAC-SHA256 "))
        {
            return Err("unsigned S3 request".into());
        }

        let uri = context.request().uri();
        let bucket = self.prefix.trim_end_matches('/');

        if !uri.starts_with(&self.prefix) && uri.split('?').next() != Some(bucket) {
            return Err("unexpected S3 destination".into());
        }

        self.dispatched.store(true, Ordering::Release);

        self.traffic
            .remote_requests
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

        if self.validation {
            self.traffic
                .validation_requests
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }

        Ok(())
    }

    fn read_after_transmit(
        &self,
        context: &BeforeDeserializationInterceptorContextRef<'_>,
        _: &RuntimeComponents,
        _: &mut ConfigBag,
    ) -> Result<(), Failure> {
        let response = context.response();
        let mut headers = Headers::new();
        let mut remaining = 32 * 1024_usize;

        for (name, value) in response.headers().iter_bytes() {
            remaining = remaining
                .checked_sub(name.len() + value.len())
                .ok_or("oversized S3 headers")?;

            let capture = name.starts_with("x-amz-meta-")
                || matches!(
                    name,
                    "content-length"
                        | "x-amz-request-id"
                        | "content-type"
                        | "content-disposition"
                        | "content-language"
                        | "content-encoding"
                        | "content-range"
                        | "expires"
                        | "etag"
                        | "last-modified"
                        | "cache-control"
                        | "accept-ranges"
                        | "x-amz-tagging-count"
                        | "x-amz-version-id"
                        | "x-amz-mp-parts-count"
                        | "x-amz-storage-class"
                        | "x-amz-server-side-encryption"
                        | "x-amz-restore"
                        | "x-amz-archive-status"
                        | "x-amz-delete-marker"
                        | "x-amz-server-side-encryption-aws-kms-key-id"
                        | "x-amz-server-side-encryption-bucket-key-enabled"
                )
                || name.starts_with("x-amz-checksum-");

            if capture
                && headers
                    .insert(name.to_owned(), std::str::from_utf8(value)?.to_owned())
                    .is_some()
            {
                return Err("duplicate S3 response field".into());
            }
        }

        self.response
            .set((response.status().as_u16(), headers))
            .map_err(|_| "duplicate S3 response")?;

        Ok(())
    }
}

// PUT and UploadPart both stream an exact-length body, regardless of write mode.
fn upload_config(body: &ByteStream) -> aws_sdk_s3::config::Builder {
    let (length, _) = body.size_hint();
    let timeout = TimeoutConfig::builder()
        .connect_timeout(Duration::from_secs(5))
        .operation_timeout(Duration::from_secs(60 + length / (128 << 10)))
        .build();

    Config::builder().timeout_config(timeout)
}

impl Attempt {
    pub(super) fn request_id(&self) -> Option<String> {
        self.response
            .get()?
            .1
            .get("x-amz-request-id")
            .filter(|id| id.is_ascii() && (1..=256).contains(&id.len()))
            .cloned()
    }

    fn facts(self, range: Option<&ByteRange>, head: bool) -> Result<Facts, Error> {
        let (status, headers) = Arc::unwrap_or_clone(self.response)
            .into_inner()
            .ok_or(Error::InvalidResponse)?;

        Facts::decode(status, headers, range, head)
    }
}

impl Facts {
    pub(crate) fn cached(value: &str, range: Option<&ByteRange>) -> Option<Self> {
        let (status, headers) = serde_json::from_str(value).ok()?;
        let selection = range.filter(|_| status == 206);
        Self::decode(status, headers, selection, false).ok()
    }

    fn decode(
        status: u16,
        mut headers: Headers,
        range: Option<&ByteRange>,
        head: bool,
    ) -> Result<Self, Error> {
        let request_id = headers
            .remove("x-amz-request-id")
            .filter(|id| id.is_ascii() && (1..=256).contains(&id.len()));

        let response =
            serde_json::to_string(&(status, &headers)).map_err(|_| Error::InvalidResponse)?;

        let content_length =
            number(&mut headers, "content-length")?.ok_or(Error::InvalidResponse)?;

        let content_range = headers.remove("content-range");

        let (total, offset) = match (range, &content_range, status) {
            (None, None, 200) => (content_length, 0),
            (Some(_), None, 200) if head => (content_length, 0),
            (Some(range), Some(value), status) if status == 206 || (head && status == 200) => {
                let total = value
                    .rsplit_once('/')
                    .and_then(|(_, size)| size.parse().ok())
                    .ok_or(Error::InvalidResponse)?;

                let length = ByteLength::new(total).map_err(|_| Error::InvalidResponse)?;
                let selected = range.select(length).map_err(|_| Error::InvalidResponse)?;

                if selected.content_range(length) != *value || selected.length() != content_length {
                    return Err(Error::InvalidResponse);
                }

                (total, selected.offset())
            }
            _ => return Err(Error::InvalidResponse),
        };

        ByteLength::new(total).map_err(|_| Error::InvalidResponse)?;
        let etag = headers.remove("etag").ok_or(Error::InvalidResponse)?;
        let last_modified = http_date(headers.get("last-modified").ok_or(Error::InvalidResponse)?)?;

        let representation = Representation::new(RepresentationInput {
            content_type: headers.remove("content-type"),
            content_encoding: headers.remove("content-encoding"),
            content_disposition: headers.remove("content-disposition"),
            content_language: headers.remove("content-language"),
            cache_control: headers.remove("cache-control"),
            expires: headers
                .remove("expires")
                .as_deref()
                .map(http_date)
                .transpose()?,
        })
        .map_err(|_| Error::InvalidResponse)?;

        let metadata = UserMetadata::new(headers.iter().filter_map(|(name, value)| {
            name.strip_prefix("x-amz-meta-")
                .map(|name| (name.to_owned(), value.clone()))
        }))
        .map_err(|_| Error::InvalidResponse)?;

        let checksum_type = match headers.remove("x-amz-checksum-type").as_deref() {
            Some("FULL_OBJECT") => Some(ChecksumType::FullObject),
            Some("COMPOSITE") => Some(ChecksumType::Composite),
            None => None,
            _ => return Err(Error::InvalidResponse),
        };

        let mut checksums = BTreeMap::new();

        for (name, value) in &headers {
            if let Some(algorithm) = name.strip_prefix("x-amz-checksum-") {
                checksums.insert(algorithm.to_ascii_uppercase(), value.clone());
            }
        }

        let tag_count = number(&mut headers, "x-amz-tagging-count")?;
        let parts_count = number(&mut headers, "x-amz-mp-parts-count")?;
        let version_id = headers.remove("x-amz-version-id");

        if tag_count.is_some_and(|count| count > 10)
            || version_id.as_ref().is_some_and(String::is_empty)
        {
            return Err(Error::InvalidResponse);
        }

        headers.retain(|name, _| {
            name.starts_with("x-amz-")
                && !name.starts_with("x-amz-meta-")
                && !name.starts_with("x-amz-checksum-")
        });

        Ok(Facts {
            content_length,
            etag,
            last_modified,
            metadata,
            tag_count,
            version_id,
            representation,
            content_range,
            parts_count,
            checksums,
            checksum_type,
            headers,
            request_id,
            response,
            total,
            offset,
        })
    }
}

fn number<T: std::str::FromStr>(headers: &mut Headers, name: &str) -> Result<Option<T>, Error> {
    headers
        .remove(name)
        .map(|value| value.parse().map_err(|_| Error::InvalidResponse))
        .transpose()
}
