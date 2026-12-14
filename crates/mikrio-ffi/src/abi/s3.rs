//! S3 ABI. Results and bodies have independent lifetimes.

mod cache;
mod delivery;
mod write;

use std::future::Future;
use std::sync::Arc;

use mikrio_embed::{CloseGate, HostRuntime, ProcessBound};

use super::listing::{ListObjectsInput, list_input};
use super::{
    Body, BodyHandle, BucketInput, Error, OptionalI64, OptionalU64, Pair, ReadInput, Span, entry,
    handles, output, read_input, required, sized,
};

#[derive(Clone, Copy)]
#[repr(C)]
pub(super) struct S3OpenOptions {
    struct_size: u64,
    directory: Span,
    bucket: Span,
    region: Span,
    expected_bucket_owner: Span,
    capacity_bytes: OptionalU64,
    min_free_bytes: OptionalU64,
    create_if_missing: OptionalU64,
    profile: Span,
    freshness: u64,
    ttl_seconds: OptionalU64,
    write_mode: u64,
    offline: u64,
}

input_layout!(
    S3OpenOptions,
    capacity_bytes,
    min_free_bytes,
    create_if_missing,
    profile,
    freshness,
    ttl_seconds,
    write_mode,
    offline
);

pub(super) struct S3StoreHandle(pub(super) ProcessBound<Connection>);

pub(super) struct Connection {
    pub(super) runtime: Arc<HostRuntime>,
    pub(super) store: mikrio::S3Store,
    close: CloseGate,
}

impl Connection {
    fn close(&self) -> Result<(), Error> {
        let store = self.store.clone();

        let wait = self
            .close
            .begin(&self.runtime, async move { store.close().await })?;

        handles::wait_close(&wait)
    }

    pub(super) fn mutate<T, F>(
        &self,
        operation: impl FnOnce(mikrio::S3Store) -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, mikrio::StorageError>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self.runtime.submit(operation(self.store.clone()))?;

        handles::wait(pending)
            .map_err(|error| error.mutation(mikrio::MutationOutcome::Unknown))?
            .map_err(Error::from)
    }

    pub(super) fn call<T, F>(
        &self,
        operation: impl FnOnce(mikrio::S3Store) -> F,
    ) -> Result<T, Error>
    where
        F: Future<Output = Result<T, mikrio::StorageError>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self.runtime.submit(operation(self.store.clone()))?;
        handles::wait(pending)?.map_err(Error::from)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        let store = self.store.clone();

        let _cleanup = self
            .close
            .begin(&self.runtime, async move { store.close().await });
    }
}

pub(super) struct S3Info {
    info: mikrio::S3StoreInfo,
    directory: String,
}

#[derive(Default)]
#[repr(C)]
pub(super) struct S3InfoView {
    store_id: Span,
    format_version: u32,
    reserved: u32,
    directory: Span,
    region: Span,
    bucket: Span,
    expected_bucket_owner: Span,
    capacity_bytes: u64,
    min_free_bytes: u64,
}

#[derive(Default)]
#[repr(C)]
pub(super) struct RemoteErrorView {
    remote_status: OptionalU64,
    remote_code: Span,
    request_id: Span,
}

#[derive(Default)]
#[repr(C)]
pub(super) struct S3ReadView {
    content_length: u64,
    etag: Span,
    last_modified_ms: i64,
    metadata: *const Pair,
    metadata_count: u64,
    tag_count: OptionalU64,
    version_id: Span,
    content_type: Span,
    content_encoding: Span,
    content_disposition: Span,
    content_language: Span,
    cache_control: Span,
    expires: OptionalI64,
    content_range: Span,
    parts_count: OptionalU64,
    checksum_crc32: Span,
    checksum_crc32c: Span,
    checksum_sha1: Span,
    checksum_sha256: Span,
    checksum_crc64_nvme: Span,
    checksum_type: Span,
}

pub(super) struct S3ReadOutput {
    facts: mikrio::S3HeadObjectOutput,
    metadata: Vec<Pair>,
}

impl S3ReadOutput {
    fn new(facts: mikrio::S3HeadObjectOutput) -> Self {
        let metadata = facts
            .metadata()
            .iter()
            .map(|(key, value)| Pair {
                key: Span::borrowed(key),
                value: Span::borrowed(value),
            })
            .collect();

        Self { facts, metadata }
    }
}

/// # Safety
/// Options must provide an aligned readable size word and all declared input
/// bytes and spans for this call. Output slots must be aligned, writable and
/// disjoint, following the allocation rules in `include/mikrio.h`.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_open(
    options: *const S3OpenOptions,
    result: *mut *mut S3StoreHandle,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: header requires valid/disjoint pointers for the duration of this call.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let options = sized(options)?;

            let offline = match options.offline {
                0 => false,
                1 => true,
                _ => return Err(Error::invalid("offline must be zero or one")),
            };

            let mode = match options.write_mode {
                0 => mikrio::WriteMode::WriteThrough,
                1 => mikrio::WriteMode::WriteBack,
                _ => return Err(Error::invalid("invalid write mode")),
            };

            let mut input = mikrio::S3OpenOptions::new(options.directory.text()?)
                .bucket(options.bucket.text()?)
                .region(options.region.text()?)
                .expected_bucket_owner(options.expected_bucket_owner.text()?)
                .write_mode(mode)
                .offline(offline);

            if let Some(value) = options.create_if_missing.get()? {
                input = input.create_if_missing(match value {
                    0 => false,
                    1 => true,
                    _ => return Err(Error::invalid("create_if_missing must be zero or one")),
                });
            }

            if let Some(value) = options.capacity_bytes.get()? {
                input = input.capacity_bytes(value);
            }

            if let Some(value) = options.min_free_bytes.get()? {
                input = input.min_free_bytes(value);
            }

            if let Some(value) = options.profile.optional_text()? {
                input = input.profile(value);
            }

            match options.freshness {
                0 => {}
                1 => input = input.freshness(mikrio::Freshness::Ttl),
                2 => input = input.freshness(mikrio::Freshness::Immutable),
                _ => return Err(Error::invalid("invalid freshness")),
            }

            if let Some(value) = options.ttl_seconds.get()? {
                input = input.ttl_seconds(value);
            }

            input.validate()?;
            let runtime = HostRuntime::shared()?;
            let store = handles::wait(runtime.submit(mikrio::S3Store::open(input))?)??;

            *result = Box::into_raw(Box::new(S3StoreHandle(ProcessBound::new(Connection {
                runtime,
                store,
                close: CloseGate::default(),
            }))));

            Ok(())
        })
    }
}

/// # Safety
/// The handle must remain live and aligned throughout this call, without racing
/// release. Any error slot must be aligned, writable and disjoint from the handle.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_close(
    store: *const S3StoreHandle,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: live immutable handle and writable disjoint error slot.
    unsafe { entry(error, None, || required(store)?.0.get()?.close()) }
}

/// # Safety
/// Keep the aligned handle live and immutable throughout this call, without
/// racing release. Output slots must be aligned, writable and disjoint, as
/// specified in `include/mikrio.h`.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_info(
    store: *const S3StoreHandle,
    result: *mut *mut S3Info,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: live handle and exclusive output slots; all values are copied.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let info = required(store)?.0.get()?.store.info().clone();

            let directory = info
                .directory()
                .to_str()
                .ok_or_else(|| Error::invalid("store directory is not UTF-8"))?
                .to_owned();

            *result = Box::into_raw(Box::new(S3Info { info, directory }));
            Ok(())
        })
    }
}

/// # Safety
/// A nonnull pointer must identify the matching live, aligned library allocation.
/// Keep it immutable and unreleased until all returned borrowed views expire.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_info_view(info: *const S3Info) -> S3InfoView {
    // SAFETY: caller keeps this immutable allocation alive while using its views.
    let Some(info) = (unsafe { info.as_ref() }) else {
        return S3InfoView::default();
    };

    S3InfoView {
        store_id: Span::borrowed(info.info.store_id()),
        format_version: info.info.format_version(),
        reserved: 0,
        directory: Span::borrowed(&info.directory),
        region: Span::borrowed(info.info.region()),
        bucket: Span::borrowed(info.info.bucket()),
        expected_bucket_owner: Span::borrowed(info.info.expected_bucket_owner()),
        capacity_bytes: info.info.capacity_bytes(),
        min_free_bytes: info.info.min_free_bytes(),
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_info_write_mode(value: *const S3Info) -> u64 {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return u64::default();
    };

    match value.info.write_mode() {
        mikrio::WriteMode::WriteThrough => 0,
        mikrio::WriteMode::WriteBack => 1,
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_info_offline(value: *const S3Info) -> u64 {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return u64::default();
    };

    u64::from(value.info.offline())
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_info_freshness(value: *const S3Info) -> u64 {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return u64::default();
    };

    match value.info.freshness() {
        mikrio::Freshness::Strict => 0,
        mikrio::Freshness::Ttl => 1,
        mikrio::Freshness::Immutable => 2,
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_info_ttl_seconds(value: *const S3Info) -> OptionalU64 {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return OptionalU64::default();
    };

    value.info.ttl_seconds().into()
}

/// # Safety
/// Follow `include/mikrio.h`: keep handles and declared input bytes live and
/// immutable for this call. Input records and arrays must be aligned; output
/// slots must be aligned, writable and disjoint. Do not race handle release.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_head_bucket(
    store: *const S3StoreHandle,
    input: *const BucketInput,
    result: *mut *mut String,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: live inputs and exclusive output slots; values are copied before wait.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let mut builder = mikrio::HeadBucketInput::builder(input.bucket.text()?);

            if let Some(value) = input.expected_bucket_owner.optional_text()? {
                builder = builder.expected_bucket_owner(value);
            }

            let input = builder.build()?;

            let value = owner.call(|store| async move { store.head_bucket(input).await })?;

            *result = Box::into_raw(Box::new(value.bucket_region().to_owned()));
            Ok(())
        })
    }
}

/// # Safety
/// Follow `include/mikrio.h`: keep handles and declared input bytes live and
/// immutable for this call. Input records and arrays must be aligned; output
/// slots must be aligned, writable and disjoint. Do not race handle release.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_list_objects_v2(
    store: *const S3StoreHandle,
    input: *const ListObjectsInput,
    result: *mut *mut mikrio::ListObjectsV2Output,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: live store, readable sized input/spans and disjoint writable slots.
    // All input strings are copied before submission; no foreign borrow escapes.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = list_input(input)?;

            let value = owner.call(|store| async move { store.list_objects_v2(input).await })?;
            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Follow `include/mikrio.h`: keep handles and declared input bytes live and
/// immutable for this call. Input records and arrays must be aligned; output
/// slots must be aligned, writable and disjoint. Do not race handle release.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_head_object(
    store: *const S3StoreHandle,
    input: *const ReadInput,
    result: *mut *mut S3ReadOutput,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: live/sized inputs and disjoint writable output slots.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::embedding::into_head_input(read_input(&input)?);

            let facts = owner.call(|store| async move { store.head_object(input).await })?;

            *result = Box::into_raw(Box::new(S3ReadOutput::new(facts)));
            Ok(())
        })
    }
}

/// # Safety
/// Follow `include/mikrio.h`: keep handles and declared input bytes live and
/// immutable for this call. Input records and arrays must be aligned; output
/// slots must be aligned, writable and disjoint. Do not race handle release.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_store_get_object(
    store: *const S3StoreHandle,
    input: *const ReadInput,
    result: *mut *mut S3ReadOutput,
    body: *mut *mut BodyHandle,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: all output slots are disjoint; caller inputs outlive conversion.
    unsafe {
        entry(error, None, || {
            let result = output(result);
            let body = output(body);
            let result = result?;
            let body = body?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = read_input(&input)?;

            let (facts, cursor) = owner.call(|store| async move {
                let (facts, body) = mikrio::embedding::split_s3_get(store.get_object(input).await?);
                let body = mikrio_embed::body::Body::new(body, facts.content_length());

                Ok((facts, body))
            })?;

            let facts = Box::new(S3ReadOutput::new(facts));

            let cursor = Box::new(BodyHandle(ProcessBound::new(Body {
                runtime: Arc::clone(&owner.runtime),
                body: cursor,
            })));

            *result = Box::into_raw(facts);
            *body = Box::into_raw(cursor);
            Ok(())
        })
    }
}

/// # Safety
/// A nonnull pointer must identify the matching live, aligned library allocation.
/// Keep it immutable and unreleased until all returned borrowed views expire.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_s3_read_output_view(
    value: *const S3ReadOutput,
) -> S3ReadView {
    // SAFETY: immutable output and its pair array remain live until release.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return S3ReadView::default();
    };

    let facts = &value.facts;

    S3ReadView {
        content_length: facts.content_length(),
        etag: Span::borrowed(facts.etag()),
        last_modified_ms: facts.last_modified().as_unix_millis(),
        metadata: value.metadata.as_ptr(),
        metadata_count: u64::try_from(value.metadata.len()).unwrap_or(u64::MAX),
        tag_count: facts.tag_count().into(),
        version_id: Span::optional(facts.version_id()),
        content_type: Span::optional(facts.content_type()),
        content_encoding: Span::optional(facts.content_encoding()),
        content_disposition: Span::optional(facts.content_disposition()),
        content_language: Span::optional(facts.content_language()),
        cache_control: Span::optional(facts.cache_control()),
        expires: OptionalI64::from_timestamp(facts.expires()),
        content_range: Span::optional(facts.content_range()),
        parts_count: facts.parts_count().into(),
        checksum_crc32: Span::optional(facts.checksum_crc32()),
        checksum_crc32c: Span::optional(facts.checksum_crc32c()),
        checksum_sha1: Span::optional(facts.checksum_sha1()),
        checksum_sha256: Span::optional(facts.checksum_sha256()),
        checksum_crc64_nvme: Span::optional(facts.checksum_crc64_nvme()),
        checksum_type: Span::optional(facts.checksum_type().map(mikrio::ChecksumType::as_str)),
    }
}

/// # Safety
/// A nonnull pointer must identify a live, aligned error allocation.
/// Keep it immutable and unreleased until all returned borrowed views expire.
#[unsafe(no_mangle)]
pub(super) unsafe extern "C" fn mikrio_v1_error_remote_view(
    value: *const Error,
) -> RemoteErrorView {
    // SAFETY: caller keeps this detached allocation live.
    let Some(remote) = (unsafe { value.as_ref() }).and_then(|error| error.remote.as_deref()) else {
        return RemoteErrorView::default();
    };

    RemoteErrorView {
        remote_status: Some(remote.status).into(),
        remote_code: Span::optional(remote.code.as_deref()),
        request_id: Span::optional(remote.request_id.as_deref()),
    }
}

release!(mikrio_v1_s3_store_release, S3StoreHandle);
release!(mikrio_v1_s3_info_release, S3Info);
release!(mikrio_v1_s3_read_output_release, S3ReadOutput);
