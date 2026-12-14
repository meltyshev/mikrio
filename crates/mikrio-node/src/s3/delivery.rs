use std::sync::Arc;

use mikrio_embed::body::Body;
use napi::bindgen_prelude::{BigInt, PromiseRaw, Utf16String};
use napi::{Env, Result};
use napi_derive::napi;

use super::NativeS3Store;
use crate::body::NativeBody;
use crate::upload::NativeUpload;
use crate::values::{NativePutInput, try_to_count, try_to_string};
use crate::{
    NativeCancellation, close_store, dispatch, host_error, mutation_input_error, native_error,
    with_outcome,
};

#[napi(object, object_from_js = false)]
pub struct NativeDelivery {
    pub delivery_id: String,
    pub bucket: String,
    pub key: String,
    pub state: String,
    pub content_length: BigInt,
    pub sha256: String,
    pub attempts: u32,
    pub accepted_at: i64,
    pub updated_at: i64,
    pub local_available: bool,
    pub next_attempt_at: Option<i64>,
    pub last_error_code: Option<String>,
    pub confirmed_at: Option<i64>,
    pub etag: Option<String>,
    pub version_id: Option<String>,
    pub cleanup_pending: bool,
    pub orphan_risk: bool,
}

impl From<&mikrio::Delivery> for NativeDelivery {
    fn from(value: &mikrio::Delivery) -> Self {
        Self {
            delivery_id: value.delivery_id().to_owned(),
            bucket: value.bucket().to_owned(),
            key: value.key().to_owned(),
            state: value.state().as_str().to_owned(),
            content_length: value.content_length().into(),
            sha256: value.sha256().to_owned(),
            attempts: value.attempts(),
            accepted_at: value.accepted_at().as_unix_millis(),
            updated_at: value.updated_at().as_unix_millis(),
            local_available: value.local_available(),
            next_attempt_at: value
                .next_attempt_at()
                .map(mikrio::Timestamp::as_unix_millis),
            last_error_code: value.last_error_code().map(str::to_owned),
            confirmed_at: value.confirmed_at().map(mikrio::Timestamp::as_unix_millis),
            etag: value.etag().map(str::to_owned),
            version_id: value.version_id().map(str::to_owned),
            cleanup_pending: value.cleanup_pending(),
            orphan_risk: value.orphan_risk(),
        }
    }
}

#[napi(object, object_from_js = false)]
pub struct NativeDeliverySummary {
    pub complete: bool,
    pub total: BigInt,
    pub confirmed: BigInt,
    pub pending: BigInt,
    pub uncertain: BigInt,
    pub blocked: BigInt,
    pub conflicts: BigInt,
    pub discarded: BigInt,
    pub timed_out: bool,
}

#[napi(object, object_from_js = false)]
pub struct NativeDeliveryPage {
    pub items: Vec<NativeDelivery>,
    pub next_continuation_token: Option<String>,
}

#[napi(object)]
pub struct NativeListDeliveriesInput {
    pub key: Option<Utf16String>,
    pub state: Option<Utf16String>,
    pub max_results: Option<f64>,
    pub continuation_token: Option<Utf16String>,
}

#[napi(object)]
pub struct NativeDeliveryInput {
    pub delivery_id: Utf16String,
}

#[napi(object)]
pub struct NativeDiscardDeliveryInput {
    pub delivery_id: Utf16String,
    pub sha256: Utf16String,
}

#[napi]
pub struct NativeDeliveryWorker {
    worker: Arc<mikrio::DeliveryWorker>,
}

#[napi]
impl NativeDeliveryWorker {
    #[napi(catch_unwind)]
    pub fn close<'env>(&self, env: &'env Env) -> Result<PromiseRaw<'env, ()>> {
        let worker = Arc::clone(&self.worker);
        close_store(env, async move { worker.close().await })
    }
}

impl NativeDeliveryInput {
    fn try_into_id(self, env: Env) -> Result<String> {
        try_to_string(env, &self.delivery_id)
    }
}

impl NativeDiscardDeliveryInput {
    fn try_into_input(self, env: Env) -> Result<mikrio::DiscardDeliveryInput> {
        mikrio::DiscardDeliveryInput::builder(
            try_to_string(env, &self.delivery_id)?,
            try_to_string(env, &self.sha256)?,
        )
        .build()
        .map_err(|error| mutation_input_error(env, &error))
    }
}

#[napi]
impl NativeS3Store {
    #[napi(catch_unwind)]
    pub fn enqueue_object<'env>(
        &self,
        env: &'env Env,
        id: NativeDeliveryInput,
        input: NativePutInput,
        upload: &NativeUpload,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDelivery>> {
        let input = upload
            .take_source(*env)
            .and_then(|source| input.try_into_builder(*env, source))
            .and_then(|builder| {
                mikrio::EnqueueObjectInput::from_put_builder(id.try_into_id(*env)?, builder)
                    .map_err(|error| native_error(*env, &error))
            })
            .map_err(|error| with_outcome(*env, error, "NotCommitted"))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.enqueue_object(input).await },
            |_, value| Ok(NativeDelivery::from(&value)),
        )
    }

    #[napi(catch_unwind)]
    pub fn get_delivery<'env>(
        &self,
        env: &'env Env,
        input: NativeDeliveryInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDelivery>> {
        let input = mikrio::GetDeliveryInput::builder(input.try_into_id(*env)?)
            .build()
            .map_err(|error| native_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move { store.get_delivery(input).await },
            |_, value| Ok(NativeDelivery::from(&value)),
        )
    }

    #[napi(catch_unwind)]
    pub fn get_delivery_body<'env>(
        &self,
        env: &'env Env,
        input: NativeDeliveryInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeBody>> {
        let input = mikrio::GetDeliveryBodyInput::builder(input.try_into_id(*env)?)
            .build()
            .map_err(|error| native_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move {
                let (body, length) = mikrio::embedding::delivery_body(&store, input).await?;

                Ok(NativeBody {
                    body: Body::new(body, length),
                })
            },
            |_, output| Ok(output),
        )
    }

    #[napi(catch_unwind)]
    pub fn retry_delivery<'env>(
        &self,
        env: &'env Env,
        input: NativeDeliveryInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDelivery>> {
        let input = mikrio::RetryDeliveryInput::builder(input.try_into_id(*env)?)
            .build()
            .map_err(|error| mutation_input_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.retry_delivery(input).await },
            |_, value| Ok(NativeDelivery::from(&value)),
        )
    }

    #[napi(catch_unwind)]
    pub fn discard_delivery<'env>(
        &self,
        env: &'env Env,
        input: NativeDiscardDeliveryInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDelivery>> {
        let input = input.try_into_input(*env)?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.discard_delivery(input).await },
            |_, value| Ok(NativeDelivery::from(&value)),
        )
    }

    #[napi(catch_unwind)]
    pub fn list_deliveries<'env>(
        &self,
        env: &'env Env,
        input: NativeListDeliveriesInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDeliveryPage>> {
        let mut builder = mikrio::ListDeliveriesInput::builder();

        if let Some(key) = input.key {
            builder = builder.key(try_to_string(*env, &key)?);
        }

        if let Some(state) = input.state {
            let state = mikrio::DeliveryState::parse(&try_to_string(*env, &state)?)
                .ok_or_else(|| host_error(*env, "InvalidArgument", "invalid delivery state"))?;

            builder = builder.state(state);
        }

        if let Some(limit) = input.max_results {
            builder = builder.max_results(try_to_count(*env, limit)?);
        }

        if let Some(token) = input.continuation_token {
            builder = builder.continuation_token(try_to_string(*env, &token)?);
        }

        let input = builder
            .build()
            .map_err(|error| native_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move { store.list_deliveries(input).await },
            |_, page| {
                Ok(NativeDeliveryPage {
                    items: page.items().iter().map(NativeDelivery::from).collect(),
                    next_continuation_token: page.next_continuation_token().map(str::to_owned),
                })
            },
        )
    }

    #[napi(catch_unwind)]
    pub fn start_delivery<'env>(
        &self,
        env: &'env Env,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDeliveryWorker>> {
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move { store.start_delivery().await },
            |_, worker| {
                Ok(NativeDeliveryWorker {
                    worker: Arc::new(worker),
                })
            },
        )
    }

    #[napi(catch_unwind)]
    pub fn flush_deliveries<'env>(
        &self,
        env: &'env Env,
        timeout_ms: f64,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeDeliverySummary>> {
        let input =
            mikrio::FlushDeliveriesInput::builder(u64::from(try_to_count(*env, timeout_ms)?))
                .build()
                .map_err(|error| native_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move { store.flush_deliveries(input).await },
            |_, value| {
                Ok(NativeDeliverySummary {
                    complete: value.complete(),
                    total: value.total().into(),
                    confirmed: value.confirmed().into(),
                    pending: value.pending().into(),
                    uncertain: value.uncertain().into(),
                    blocked: value.blocked().into(),
                    conflicts: value.conflicts().into(),
                    discarded: value.discarded().into(),
                    timed_out: value.timed_out(),
                })
            },
        )
    }
}
