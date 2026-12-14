//! S3 deletion and write acknowledgments.

use mikrio::MutationOutcome;

use super::{Error, OptionalU64, S3StoreHandle, Span, entry, output, required, sized};
use crate::abi::{DeleteInput, delete_input};

#[derive(Default)]
#[repr(C)]
struct DeleteOutputView {
    version_id: Span,
    delete_marker: OptionalU64,
}

/// # Safety
/// Keep the aligned handle and input spans live and immutable, with disjoint
/// writable output slots. Do not race release.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_store_delete_object(
    store: *const S3StoreHandle,
    input: *const DeleteInput,
    result: *mut *mut mikrio::S3DeleteObjectOutput,
    error: *mut *mut Error,
) -> u32 {
    // SAFETY: the caller keeps the handle, inputs and output slots valid for this call.
    unsafe {
        entry(error, Some(MutationOutcome::NotCommitted), || {
            let result = output(result)?;
            let owner = required(store)?.0.get()?;
            let input = sized(input)?;
            let input = delete_input(&input)?;

            let value = owner.mutate(|store| async move { store.delete_object(input).await })?;
            *result = Box::into_raw(Box::new(value));
            Ok(())
        })
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_s3_delete_object_output_view(
    value: *const mikrio::S3DeleteObjectOutput,
) -> DeleteOutputView {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return DeleteOutputView::default();
    };

    DeleteOutputView {
        version_id: Span::optional(value.version_id()),
        delete_marker: value.delete_marker().into(),
    }
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_put_output_delivery_id(
    value: *const mikrio::PutObjectOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.delivery_id())
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_put_output_delivery_state(
    value: *const mikrio::PutObjectOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.delivery_state().map(mikrio::DeliveryState::as_str))
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_put_output_version_id(
    value: *const mikrio::PutObjectOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.version_id())
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_put_output_checksum_type(
    value: *const mikrio::PutObjectOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.checksum_type().map(mikrio::ChecksumType::as_str))
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_complete_multipart_upload_output_delivery_id(
    value: *const mikrio::CompleteMultipartUploadOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.delivery_id())
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_complete_multipart_upload_output_delivery_state(
    value: *const mikrio::CompleteMultipartUploadOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.delivery_state().map(mikrio::DeliveryState::as_str))
}

/// # Safety
/// Keep the matching allocation live and immutable while using its view.
#[unsafe(no_mangle)]
unsafe extern "C" fn mikrio_v1_complete_multipart_upload_output_version_id(
    value: *const mikrio::CompleteMultipartUploadOutput,
) -> Span {
    // SAFETY: the caller retains this immutable allocation through view use.
    let Some(value) = (unsafe { value.as_ref() }) else {
        return Span::default();
    };

    Span::optional(value.version_id())
}

release!(
    mikrio_v1_s3_delete_object_output_release,
    mikrio::S3DeleteObjectOutput
);
