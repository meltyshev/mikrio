//! One bound S3 connection and independently scoped SDK transports.

mod delivery;

use std::sync::Arc;

use mikrio::S3OpenOptions;
use mikrio_embed::body::Body;
use napi::bindgen_prelude::{BigInt, PromiseRaw, Utf16String};
use napi::{Env, Result};
use napi_derive::napi;

use crate::body::NativeBody;
use crate::values::{try_to_count, try_to_string, unsigned};
use crate::{NativeCancellation, close_store, dispatch, host_error};

#[napi(object)]
pub struct NativeS3Options {
    pub directory: Utf16String,
    pub region: Utf16String,
    pub bucket: Utf16String,
    pub expected_bucket_owner: Utf16String,
    pub capacity_bytes: Option<BigInt>,
    pub min_free_bytes: Option<BigInt>,
    pub create_if_missing: Option<bool>,
    pub profile: Option<Utf16String>,
    pub freshness: Option<Utf16String>,
    pub write_mode: Option<Utf16String>,
    pub offline: Option<bool>,
    pub ttl_seconds: Option<f64>,
}

impl NativeS3Options {
    fn try_into_options(self, env: Env) -> Result<S3OpenOptions> {
        let mut options = S3OpenOptions::new(try_to_string(env, &self.directory)?)
            .region(try_to_string(env, &self.region)?)
            .bucket(try_to_string(env, &self.bucket)?)
            .expected_bucket_owner(try_to_string(env, &self.expected_bucket_owner)?)
            .offline(self.offline.unwrap_or_default());

        if let Some(value) = self.create_if_missing {
            options = options.create_if_missing(value);
        }

        if let Some(value) = self.write_mode {
            options = options.write_mode(match try_to_string(env, &value)?.as_str() {
                "WriteThrough" => mikrio::WriteMode::WriteThrough,
                "WriteBack" => mikrio::WriteMode::WriteBack,
                _ => return Err(host_error(env, "InvalidArgument", "unsupported write mode")),
            });
        }

        if let Some(value) = self.capacity_bytes {
            options = options.capacity_bytes(unsigned(env, &value, "invalid capacityBytes")?);
        }

        if let Some(value) = self.min_free_bytes {
            options = options.min_free_bytes(unsigned(env, &value, "invalid minFreeBytes")?);
        }

        if let Some(profile) = self.profile {
            options = options.profile(try_to_string(env, &profile)?);
        }

        if let Some(value) = self.freshness {
            options = options.freshness(match try_to_string(env, &value)?.as_str() {
                "Strict" => mikrio::Freshness::Strict,
                "Ttl" => mikrio::Freshness::Ttl,
                "Immutable" => mikrio::Freshness::Immutable,
                _ => return Err(host_error(env, "InvalidArgument", "unsupported freshness")),
            });
        }

        if let Some(value) = self.ttl_seconds {
            options = options.ttl_seconds(u64::from(try_to_count(env, value)?));
        }

        Ok(options)
    }
}

#[napi(object, object_from_js = false)]
pub struct NativeS3Info {
    pub store_id: String,
    pub format_version: u32,
    pub directory: String,
    pub region: String,
    pub bucket: String,
    pub expected_bucket_owner: String,
    pub capacity_bytes: BigInt,
    pub min_free_bytes: BigInt,
    pub freshness: String,
    pub write_mode: String,
    pub offline: bool,
    pub ttl_seconds: Option<u32>,
}

#[napi(object, object_from_js = false)]
pub struct NativeCacheStats {
    pub capacity_bytes: BigInt,
    pub resident_bytes: BigInt,
    pub evictable_bytes: BigInt,
    pub pinned_bytes: BigInt,
    pub delivery_bytes: BigInt,
    pub reserved_bytes: BigInt,
    pub retired_bytes: BigInt,
    pub local_read_bytes: BigInt,
    pub remote_read_bytes: BigInt,
    pub remote_requests: BigInt,
    pub validation_requests: BigInt,
    pub evictions: BigInt,
    pub bypasses: BigInt,
}

#[napi(object, object_from_js = false)]
pub struct NativeCacheRemoval {
    pub entries_removed: BigInt,
    pub bytes_retired: BigInt,
    pub entries_skipped: BigInt,
}

impl From<mikrio::CacheRemoval> for NativeCacheRemoval {
    fn from(output: mikrio::CacheRemoval) -> Self {
        Self {
            entries_removed: output.entries_removed().into(),
            bytes_retired: output.bytes_retired().into(),
            entries_skipped: output.entries_skipped().into(),
        }
    }
}

#[napi(object)]
pub struct NativeCacheKey {
    pub bucket: Utf16String,
    pub key: Utf16String,
}

impl NativeCacheKey {
    fn try_into_parts(self, env: Env) -> Result<(String, String)> {
        Ok((
            try_to_string(env, &self.bucket)?,
            try_to_string(env, &self.key)?,
        ))
    }
}

#[napi]
pub struct NativeS3Store {
    pub(super) store: mikrio::S3Store,
}

/// Open a bound S3 directory without contacting the origin.
///
/// # Errors
/// Reports invalid options, cancellation, admission and storage failures.
#[napi(catch_unwind)]
pub fn open_s3<'env>(
    env: &'env Env,
    input: NativeS3Options,
    cancellation: &NativeCancellation,
) -> Result<PromiseRaw<'env, NativeS3Store>> {
    let options = input.try_into_options(*env)?;

    dispatch(
        env,
        cancellation,
        false,
        mikrio::S3Store::open(options),
        |_, store| Ok(NativeS3Store { store }),
    )
}

/// Open with an owned loopback fixture.
///
/// # Errors
/// Also rejects any listener outside IPv4 loopback.
#[cfg(feature = "s3-fixture")]
#[napi(catch_unwind)]
pub fn open_s3_fixture<'env>(
    env: &'env Env,
    input: NativeS3Options,
    cancellation: &NativeCancellation,
    server: &crate::listener::NativeServer,
) -> Result<PromiseRaw<'env, NativeS3Store>> {
    let options = input.try_into_options(*env)?;
    let server = server.server.clone();

    dispatch(
        env,
        cancellation,
        false,
        async move { mikrio::embedding::open_s3_fixture(options, &server).await },
        |_, store| Ok(NativeS3Store { store }),
    )
}

#[napi]
impl NativeS3Store {
    #[napi(getter, catch_unwind)]
    pub fn info(&self, env: Env) -> Result<NativeS3Info> {
        let facts = self.store.info();

        let directory = facts.directory().to_str().ok_or_else(|| {
            host_error(
                env,
                "InvalidArgument",
                "directory must be representable as UTF-8",
            )
        })?;

        Ok(NativeS3Info {
            store_id: facts.store_id().to_owned(),
            format_version: facts.format_version(),
            directory: directory.to_owned(),
            region: facts.region().to_owned(),
            bucket: facts.bucket().to_owned(),
            expected_bucket_owner: facts.expected_bucket_owner().to_owned(),
            capacity_bytes: facts.capacity_bytes().into(),
            min_free_bytes: facts.min_free_bytes().into(),
            freshness: facts.freshness().as_str().to_owned(),
            write_mode: facts.write_mode().as_str().to_owned(),
            offline: facts.offline(),
            ttl_seconds: facts
                .ttl_seconds()
                .map(u32::try_from)
                .transpose()
                .map_err(|_| host_error(env, "InvalidArgument", "ttlSeconds out of range"))?,
        })
    }

    #[napi(catch_unwind)]
    pub fn close<'env>(&self, env: &'env Env) -> Result<PromiseRaw<'env, ()>> {
        let store = self.store.clone();
        close_store(env, async move { store.close().await })
    }

    #[napi(catch_unwind)]
    pub fn get_cache_stats<'env>(
        &self,
        env: &'env Env,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeCacheStats>> {
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move { store.get_cache_stats().await },
            |_, stats| {
                Ok(NativeCacheStats {
                    capacity_bytes: stats.capacity_bytes().into(),
                    resident_bytes: stats.resident_bytes().into(),
                    evictable_bytes: stats.evictable_bytes().into(),
                    pinned_bytes: stats.pinned_bytes().into(),
                    delivery_bytes: stats.delivery_bytes().into(),
                    reserved_bytes: stats.reserved_bytes().into(),
                    retired_bytes: stats.retired_bytes().into(),
                    local_read_bytes: stats.local_read_bytes().into(),
                    remote_read_bytes: stats.remote_read_bytes().into(),
                    remote_requests: stats.remote_requests().into(),
                    validation_requests: stats.validation_requests().into(),
                    evictions: stats.evictions().into(),
                    bypasses: stats.bypasses().into(),
                })
            },
        )
    }

    #[napi(catch_unwind)]
    pub fn pin_object<'env>(
        &self,
        env: &'env Env,
        input: NativeCacheKey,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, ()>> {
        let (bucket, key) = input.try_into_parts(*env)?;

        let input = mikrio::PinObjectInput::builder(bucket, key)
            .build()
            .map_err(|error| crate::mutation_input_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.pin_object(input).await },
            |_, ()| Ok(()),
        )
    }

    #[napi(catch_unwind)]
    pub fn unpin_object<'env>(
        &self,
        env: &'env Env,
        input: NativeCacheKey,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, ()>> {
        let (bucket, key) = input.try_into_parts(*env)?;

        let input = mikrio::UnpinObjectInput::builder(bucket, key)
            .build()
            .map_err(|error| crate::mutation_input_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.unpin_object(input).await },
            |_, ()| Ok(()),
        )
    }

    #[napi(catch_unwind)]
    pub fn evict_object<'env>(
        &self,
        env: &'env Env,
        input: NativeCacheKey,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeCacheRemoval>> {
        let (bucket, key) = input.try_into_parts(*env)?;

        let input = mikrio::EvictObjectInput::builder(bucket, key)
            .build()
            .map_err(|error| crate::mutation_input_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.evict_object(input).await },
            |_, output| Ok(output.into()),
        )
    }

    #[napi(catch_unwind)]
    pub fn clear_cache<'env>(
        &self,
        env: &'env Env,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeCacheRemoval>> {
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.clear_cache().await },
            |_, output| Ok(output.into()),
        )
    }

    #[napi(catch_unwind)]
    pub fn client(&self) -> Result<NativeS3Client> {
        let client = mikrio::embedding::s3_client(&self.store)
            .map_err(|error| napi::Error::from_reason(error.to_string()))?;

        Ok(NativeS3Client(Arc::new(client)))
    }
}

#[napi]
pub struct NativeS3Client(Arc<mikrio::embedding::S3Client>);

#[napi(object)]
pub struct NativeHeader {
    pub name: String,
    pub value: String,
}

#[napi(object, object_from_js = false)]
pub struct NativeResponse {
    pub status_code: u32,
    pub headers: Vec<NativeHeader>,
    pub body: NativeBody,
}

#[napi]
impl NativeS3Client {
    #[napi(getter, catch_unwind)]
    pub fn endpoint(&self) -> String {
        self.0.endpoint().to_owned()
    }

    #[napi(getter, catch_unwind)]
    pub fn access_key_id(&self) -> String {
        self.0.access_key_id().to_owned()
    }

    #[napi(getter, catch_unwind)]
    pub fn secret_access_key(&self) -> String {
        self.0.secret_access_key().to_owned()
    }

    #[napi(catch_unwind)]
    pub fn send<'env>(
        &self,
        env: &'env Env,
        method: String,
        url: String,
        headers: Vec<NativeHeader>,
        upload: &crate::upload::NativeUpload,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeResponse>> {
        let client = Arc::clone(&self.0);
        let source = upload.take_source(*env)?;

        let headers = headers
            .into_iter()
            .map(|header| (header.name, header.value))
            .collect();

        dispatch(
            env,
            cancellation,
            false,
            async move {
                let failure = |error| {
                    mikrio::embedding::response::error(mikrio::ErrorCode::IoError, None, error)
                };

                let mut response = client
                    .send(&method, &url, headers, source)
                    .await
                    .map_err(failure)?;

                let (body, length) =
                    mikrio::embedding::response::s3_body(&mut response).map_err(failure)?;

                Ok(NativeResponse {
                    status_code: response.status.into(),
                    headers: response
                        .headers
                        .into_iter()
                        .map(|(name, value)| NativeHeader { name, value })
                        .collect(),
                    body: NativeBody {
                        body: Body::new(body, length),
                    },
                })
            },
            |_, output| Ok(output),
        )
    }
}
