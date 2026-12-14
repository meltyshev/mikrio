//! Cache statistics, pin ownership and eviction.

use mikrio::MutationOutcome;

use super::{Error, S3StoreHandle, Span, entry, output, required, sized};

#[derive(Default)]
#[repr(C)]
struct CacheStatsView {
    capacity_bytes: u64,
    resident_bytes: u64,
    evictable_bytes: u64,
    reserved_bytes: u64,
    retired_bytes: u64,
    local_read_bytes: u64,
    remote_read_bytes: u64,
    remote_requests: u64,
    validation_requests: u64,
    evictions: u64,
    bypasses: u64,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct CacheKeyInput {
    struct_size: u64,
    bucket: Span,
    key: Span,
}

input_layout!(CacheKeyInput);

#[derive(Default)]
#[repr(C)]
struct CacheRemovalView {
    entries_removed: u64,
    bytes_retired: u64,
    entries_skipped: u64,
}

/// # Safety
/// Keep the aligned handle live and all output slots writable and disjoint.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_get_cache_stats(
    store: *const S3StoreHandle,
    result: *mut *mut mikrio::CacheStats,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the handle and output slots meet the header contract.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let stats = owner.call(|store| async move { store.get_cache_stats().await })?;

            *result = Box::into_raw(Box::new(stats));
            Ok(())
        })
    }
}

/// # Safety
/// Keep a nonnull, aligned stats allocation live for this call.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_cache_stats_view(
    value: *const mikrio::CacheStats,
) -> CacheStatsView {
    // SAFETY: caller keeps this immutable allocation live.
    let Some(stats) = (unsafe { value.as_ref() }) else {
        return CacheStatsView::default();
    };

    CacheStatsView {
        capacity_bytes: stats.capacity_bytes(),
        resident_bytes: stats.resident_bytes(),
        evictable_bytes: stats.evictable_bytes(),
        reserved_bytes: stats.reserved_bytes(),
        retired_bytes: stats.retired_bytes(),
        local_read_bytes: stats.local_read_bytes(),
        remote_read_bytes: stats.remote_read_bytes(),
        remote_requests: stats.remote_requests(),
        validation_requests: stats.validation_requests(),
        evictions: stats.evictions(),
        bypasses: stats.bypasses(),
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_cache_stats_pinned_bytes(value: *const mikrio::CacheStats) -> u64 {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return u64::default();
    };

    value.pinned_bytes()
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_cache_stats_delivery_bytes(value: *const mikrio::CacheStats) -> u64 {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return u64::default();
    };

    value.delivery_bytes()
}

/// # Safety
/// Keep the aligned handle and input spans live and immutable, with disjoint
/// writable output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_pin_object(
    store: *const S3StoreHandle,
    input: *const CacheKeyInput,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller keeps the handle, inputs and output slots valid for this call.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input =
                mikrio::PinObjectInput::builder(input.bucket.text()?, input.key.text()?).build()?;

            owner.mutate(|store| async move { store.pin_object(input).await })?;
            Ok(())
        })
    }
}

/// # Safety
/// Keep the aligned handle and input spans live and immutable, with disjoint
/// writable output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_unpin_object(
    store: *const S3StoreHandle,
    input: *const CacheKeyInput,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller keeps the handle, inputs and output slots valid for this call.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::UnpinObjectInput::builder(input.bucket.text()?, input.key.text()?)
                .build()?;

            owner.mutate(|store| async move { store.unpin_object(input).await })?;
            Ok(())
        })
    }
}

/// # Safety
/// Keep the aligned handle and input spans live and immutable, with disjoint
/// writable output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_evict_object(
    store: *const S3StoreHandle,
    input: *const CacheKeyInput,
    result: *mut *mut mikrio::CacheRemoval,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller keeps the handle, inputs and output slots valid for this call.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::EvictObjectInput::builder(input.bucket.text()?, input.key.text()?)
                .build()?;

            let value = owner.mutate(|store| async move { store.evict_object(input).await })?;
            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep the aligned handle and input spans live and immutable, with disjoint
/// writable output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_clear_cache(
    store: *const S3StoreHandle,
    result: *mut *mut mikrio::CacheRemoval,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller keeps the handle, inputs and output slots valid for this call.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;

            let value = owner.mutate(|store| async move { store.clear_cache().await })?;
            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_cache_removal_view(
    value: *const mikrio::CacheRemoval,
) -> CacheRemovalView {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return CacheRemovalView::default();
    };

    CacheRemovalView {
        entries_removed: value.entries_removed(),
        bytes_retired: value.bytes_retired(),
        entries_skipped: value.entries_skipped(),
    }
}

release!(mikrio_v1_cache_stats_release, mikrio::CacheStats);
release!(mikrio_v1_cache_removal_release, mikrio::CacheRemoval);
