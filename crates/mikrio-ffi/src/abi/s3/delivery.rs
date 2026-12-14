//! Explicit local handoff and worker ownership.

use std::sync::Arc;

use mikrio::MutationOutcome;
use mikrio_embed::{HostRuntime, ProcessBound};

use super::{
    Body, BodyHandle, Error, OptionalI64, OptionalU64, S3StoreHandle, Span, entry, handles, output,
    required, sized,
};
use crate::abi::{PutInput, put_builder};
use crate::handles::Writer;

pub(crate) struct EnqueueWriter(ProcessBound<Writer>);
pub(crate) struct DeliveryWorkerHandle(ProcessBound<Worker>);

struct Worker {
    runtime: Arc<HostRuntime>,
    worker: Arc<mikrio::DeliveryWorker>,
}

#[derive(Clone, Copy)]
#[repr(C)]
struct EnqueueObjectInput {
    struct_size: u64,
    delivery_id: Span,
    object: *const PutInput,
}

input_layout!(EnqueueObjectInput);

#[derive(Clone, Copy)]
#[repr(C)]
struct DeliveryInput {
    struct_size: u64,
    delivery_id: Span,
}

input_layout!(DeliveryInput);

#[derive(Clone, Copy)]
#[repr(C)]
struct DiscardDeliveryInput {
    struct_size: u64,
    delivery_id: Span,
    sha256: Span,
}

input_layout!(DiscardDeliveryInput);

#[derive(Clone, Copy)]
#[repr(C)]
struct ListDeliveriesInput {
    struct_size: u64,
    key: Span,
    state: Span,
    max_results: OptionalU64,
    continuation_token: Span,
}

input_layout!(
    ListDeliveriesInput,
    key,
    state,
    max_results,
    continuation_token
);

#[derive(Clone, Copy)]
#[repr(C)]
struct FlushDeliveriesInput {
    struct_size: u64,
    timeout_ms: u64,
}

input_layout!(FlushDeliveriesInput);

#[derive(Default)]
#[repr(C)]
struct DeliveryView {
    delivery_id: Span,
    bucket: Span,
    key: Span,
    state: Span,
    content_length: u64,
    sha256: Span,
    attempts: u64,
    accepted_at: i64,
    updated_at: i64,
    local_available: u64,
    next_attempt_at: OptionalI64,
    last_error_code: Span,
    confirmed_at: OptionalI64,
    etag: Span,
    version_id: Span,
    cleanup_pending: u64,
    orphan_risk: u64,
}

#[derive(Default)]
#[repr(C)]
struct DeliverySummaryView {
    complete: u64,
    total: u64,
    confirmed: u64,
    pending: u64,
    uncertain: u64,
    blocked: u64,
    conflicts: u64,
    discarded: u64,
    timed_out: u64,
}

#[derive(Default)]
#[repr(C)]
struct ListDeliveriesOutputView {
    item_count: u64,
    next_continuation_token: Span,
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_begin_enqueue_object(
    store: *const S3StoreHandle,
    input: *const EnqueueObjectInput,
    result: *mut *mut EnqueueWriter,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let object = sized(input.object)?;
            let (upload, source) = mikrio_embed::upload::Upload::channel();

            let input = mikrio::EnqueueObjectInput::from_put_builder(
                input.delivery_id.text()?,
                put_builder(&object, source)?,
            )?;

            let store = owner.store.clone();

            let writer = Writer::begin_enqueue(&owner.runtime, upload, async move {
                store.enqueue_object(input).await
            })?;

            let value = EnqueueWriter(ProcessBound::new(writer));

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_get_delivery(
    store: *const S3StoreHandle,
    input: *const DeliveryInput,
    result: *mut *mut mikrio::Delivery,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::GetDeliveryInput::builder(input.delivery_id.text()?).build()?;
            let value = owner.call(|store| async move { store.get_delivery(input).await })?;

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_get_delivery_body(
    store: *const S3StoreHandle,
    input: *const DeliveryInput,
    result: *mut *mut BodyHandle,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::GetDeliveryBodyInput::builder(input.delivery_id.text()?).build()?;

            let body = owner.call(|store| async move {
                let (body, length) = mikrio::embedding::delivery_body(&store, input).await?;
                Ok(mikrio_embed::body::Body::new(body, length))
            })?;

            let value = BodyHandle(ProcessBound::new(Body {
                runtime: Arc::clone(&owner.runtime),
                body,
            }));

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_list_deliveries(
    store: *const S3StoreHandle,
    input: *const ListDeliveriesInput,
    result: *mut *mut mikrio::ListDeliveriesOutput,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let mut builder = mikrio::ListDeliveriesInput::builder();

            if let Some(key) = input.key.optional_text()? {
                builder = builder.key(key);
            }

            if let Some(state) = input.state.optional_text()? {
                builder = builder.state(
                    mikrio::DeliveryState::parse(state)
                        .ok_or_else(|| Error::invalid("invalid delivery state"))?,
                );
            }

            if let Some(limit) = input.max_results.get()? {
                builder = builder.max_results(
                    u32::try_from(limit)
                        .map_err(|_| Error::invalid("invalid delivery page size"))?,
                );
            }

            if let Some(token) = input.continuation_token.optional_text()? {
                builder = builder.continuation_token(token);
            }

            let input = builder.build()?;
            let value = owner.call(|store| async move { store.list_deliveries(input).await })?;

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_retry_delivery(
    store: *const S3StoreHandle,
    input: *const DeliveryInput,
    result: *mut *mut mikrio::Delivery,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::RetryDeliveryInput::builder(input.delivery_id.text()?).build()?;
            let value = owner.mutate(|store| async move { store.retry_delivery(input).await })?;

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_discard_delivery(
    store: *const S3StoreHandle,
    input: *const DiscardDeliveryInput,
    result: *mut *mut mikrio::Delivery,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::DiscardDeliveryInput::builder(
                input.delivery_id.text()?,
                input.sha256.text()?,
            )
            .build()?;

            let value = owner.mutate(|store| async move { store.discard_delivery(input).await })?;

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_start_delivery(
    store: *const S3StoreHandle,
    result: *mut *mut DeliveryWorkerHandle,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;

            let worker = owner.call(|store| async move { store.start_delivery().await })?;

            let value = DeliveryWorkerHandle(ProcessBound::new(Worker {
                runtime: Arc::clone(&owner.runtime),
                worker: Arc::new(worker),
            }));

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep all handles and inputs live and immutable, with disjoint writable
/// output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_flush_deliveries(
    store: *const S3StoreHandle,
    input: *const FlushDeliveriesInput,
    result: *mut *mut mikrio::DeliverySummary,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller supplies live inputs and disjoint output slots.
    unsafe {
        entry(error, None, || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;

            let input = mikrio::FlushDeliveriesInput::builder(input.timeout_ms).build()?;
            let value = owner.call(|store| async move { store.flush_deliveries(input).await })?;

            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep the handle live and the error slot writable. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_delivery_worker_close(
    worker: *const DeliveryWorkerHandle,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller retains this handle and a disjoint error slot.
    unsafe {
        entry(error, None, || {
            let owner = required(worker)?.0.get()?;
            let worker = Arc::clone(&owner.worker);
            handles::wait(owner.runtime.submit(async move { worker.close().await })?)??;
            Ok(())
        })
    }
}

/// # Safety
/// Serialize access to the live, aligned writer, including against release.
/// Keep any input buffer readable and immutable for this call, and provide
/// aligned, disjoint writable output slots as specified in `include/mikrio.h`.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_enqueue_writer_write(
    writer: *mut EnqueueWriter,
    bytes: Span,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: exclusive writer use; caller bytes are borrowed only until return.
    unsafe {
        entry(error, Some(MutationOutcome::Unknown), || {
            let bytes = bytes.bytes()?;

            let writer = writer
                .as_mut()
                .ok_or_else(|| Error::invalid("null writer"))?;

            writer.0.get_mut()?.write(bytes)
        })
    }
}

/// # Safety
/// Serialize access to the live, aligned writer, including against release.
/// Output slots must be aligned, writable and disjoint, as specified in
/// `include/mikrio.h`.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_enqueue_writer_finish(
    writer: *mut EnqueueWriter,
    result: *mut *mut mikrio::Delivery,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: exclusive writer use and disjoint initialized output slots.
    unsafe {
        entry(error, Some(MutationOutcome::Unknown), || {
            let result = output(result)?;

            let writer = writer
                .as_mut()
                .ok_or_else(|| Error::invalid("null writer"))?;

            *result = Box::into_raw(writer.0.get_mut()?.finish_enqueue()?);
            Ok(())
        })
    }
}

/// # Safety
/// Serialize access to the live, aligned writer, including against release.
/// Output slots must be aligned, writable and disjoint, as specified in
/// `include/mikrio.h`.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_enqueue_writer_abort(
    writer: *mut EnqueueWriter,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: caller serializes all uses of this live writer allocation.
    unsafe {
        entry(error, Some(MutationOutcome::Unknown), || {
            let writer = writer
                .as_mut()
                .ok_or_else(|| Error::invalid("null writer"))?;

            writer.0.get_mut()?.abort()
        })
    }
}

impl From<&mikrio::Delivery> for DeliveryView {
    fn from(value: &mikrio::Delivery) -> Self {
        Self {
            delivery_id: Span::borrowed(value.delivery_id()),
            bucket: Span::borrowed(value.bucket()),
            key: Span::borrowed(value.key()),
            state: Span::borrowed(value.state().as_str()),
            content_length: value.content_length(),
            sha256: Span::borrowed(value.sha256()),
            attempts: u64::from(value.attempts()),
            accepted_at: value.accepted_at().as_unix_millis(),
            updated_at: value.updated_at().as_unix_millis(),
            local_available: u64::from(value.local_available()),
            next_attempt_at: OptionalI64::from_timestamp(value.next_attempt_at()),
            last_error_code: Span::optional(value.last_error_code()),
            confirmed_at: OptionalI64::from_timestamp(value.confirmed_at()),
            etag: Span::optional(value.etag()),
            version_id: Span::optional(value.version_id()),
            cleanup_pending: u64::from(value.cleanup_pending()),
            orphan_risk: u64::from(value.orphan_risk()),
        }
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_delivery_view(value: *const mikrio::Delivery) -> DeliveryView {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return DeliveryView::default();
    };

    value.into()
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_delivery_summary_view(
    value: *const mikrio::DeliverySummary,
) -> DeliverySummaryView {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return DeliverySummaryView::default();
    };

    DeliverySummaryView {
        complete: u64::from(value.complete()),
        total: value.total(),
        confirmed: value.confirmed(),
        pending: value.pending(),
        uncertain: value.uncertain(),
        blocked: value.blocked(),
        conflicts: value.conflicts(),
        discarded: value.discarded(),
        timed_out: u64::from(value.timed_out()),
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_list_deliveries_output_view(
    value: *const mikrio::ListDeliveriesOutput,
) -> ListDeliveriesOutputView {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return ListDeliveriesOutputView::default();
    };

    ListDeliveriesOutputView {
        item_count: u64::try_from(value.items().len()).unwrap_or_default(),
        next_continuation_token: Span::optional(value.next_continuation_token()),
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_list_deliveries_output_item(
    value: *const mikrio::ListDeliveriesOutput,
    index: u64,
) -> DeliveryView {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return DeliveryView::default();
    };

    usize::try_from(index)
        .ok()
        .and_then(|index| value.items().get(index))
        .map_or_else(DeliveryView::default, DeliveryView::from)
}

release!(mikrio_v1_delivery_release, mikrio::Delivery);
release!(mikrio_v1_delivery_summary_release, mikrio::DeliverySummary);
release!(
    mikrio_v1_list_deliveries_output_release,
    mikrio::ListDeliveriesOutput
);
release!(mikrio_v1_enqueue_writer_release, EnqueueWriter);
release!(mikrio_v1_delivery_worker_release, DeliveryWorkerHandle);
