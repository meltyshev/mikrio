//! Basic operations translate owned values and execute on the managed runtime.

use mikrio_embed::body::{Body, split_get};
use napi::bindgen_prelude::{PromiseRaw, Utf16String};
use napi::{Env, Result};
use napi_derive::napi;

use crate::body::NativeBody;
use crate::listing::{NativeListObjectsInput, NativeListObjectsOutput};
use crate::s3::NativeS3Store;
use crate::upload::NativeUpload;
use crate::values::{
    NativeBucketInput, NativeDeleteInput, NativePutInput, NativePutOutput, NativeReadInput,
    NativeReadOutput, try_to_string,
};
use crate::{
    NativeCancellation, NativeStore, dispatch, mutation_input_error, native_error, with_outcome,
};

#[napi(object, object_from_js = false)]
pub struct NativeGetOutput {
    pub facts: NativeReadOutput,
    pub body: NativeBody,
}

#[napi]
impl NativeStore {
    /// Create a bucket with the shared regional repeat-create semantics.
    ///
    /// # Errors
    /// Returns typed validation, namespace and native mutation failures.
    #[napi(catch_unwind)]
    #[allow(
        clippy::needless_pass_by_value,
        reason = "NAPI owns the decoded UTF-16 argument"
    )]
    pub fn create_bucket<'env>(
        &self,
        env: &'env Env,
        bucket: Utf16String,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, ()>> {
        let bucket = try_to_string(*env, &bucket)
            .map_err(|error| with_outcome(*env, error, "NotCommitted"))?;

        let input = mikrio::CreateBucketInput::builder(bucket)
            .build()
            .map_err(|error| mutation_input_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.create_bucket(input).await },
            |_, _| Ok(()),
        )
    }

    /// Read the bucket location, preserving the us-east-1 absence convention.
    ///
    /// # Errors
    /// Returns namespace, assertion and native read failures.
    #[napi(catch_unwind)]
    pub fn get_bucket_location<'env>(
        &self,
        env: &'env Env,
        input: NativeBucketInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, Option<String>>> {
        let mut builder =
            mikrio::GetBucketLocationInput::builder(try_to_string(*env, &input.bucket)?);

        if let Some(owner) = input.expected_bucket_owner {
            builder = builder.expected_bucket_owner(try_to_string(*env, &owner)?);
        }

        let input = builder
            .build()
            .map_err(|error| native_error(*env, &error))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move { store.get_bucket_location(input).await },
            |_, output| Ok(output.location_constraint().map(str::to_owned)),
        )
    }

    /// Retire an empty bucket without deleting another namespace generation.
    ///
    /// # Errors
    /// Returns typed validation, nonempty, namespace and mutation failures.
    #[napi(catch_unwind)]
    pub fn delete_bucket<'env>(
        &self,
        env: &'env Env,
        input: NativeBucketInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, ()>> {
        let input = (|| {
            let mut builder =
                mikrio::DeleteBucketInput::builder(try_to_string(*env, &input.bucket)?);

            if let Some(owner) = input.expected_bucket_owner {
                builder = builder.expected_bucket_owner(try_to_string(*env, &owner)?);
            }

            builder.build().map_err(|error| native_error(*env, &error))
        })()
        .map_err(|error| with_outcome(*env, error, "NotCommitted"))?;

        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.delete_bucket(input).await },
            |_, _| Ok(()),
        )
    }

    /// Select a protected body and coherent detached facts.
    ///
    /// # Errors
    /// Returns condition, namespace, assertion and native selection failures.
    #[napi(catch_unwind)]
    pub fn get_object<'env>(
        &self,
        env: &'env Env,
        input: NativeReadInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeGetOutput>> {
        let input = input.try_into_input(*env)?;
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move {
                let (facts, body) = split_get(store.get_object(input).await?);

                Ok(NativeGetOutput {
                    facts: NativeReadOutput::from(&facts),
                    body: NativeBody { body },
                })
            },
            |_, output| Ok(output),
        )
    }

    /// Delete atomically under the requested entity-tag condition.
    ///
    /// # Errors
    /// Returns typed validation, condition, namespace and mutation failures.
    #[napi(catch_unwind)]
    pub fn delete_object<'env>(
        &self,
        env: &'env Env,
        input: NativeDeleteInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, ()>> {
        let input = delete_input(*env, input)?;
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.delete_object(input).await },
            |_, _| Ok(()),
        )
    }
}

macro_rules! object_methods {
    ($store:ident) => {
        #[napi]
        impl $store {
            /// Check access and return the bucket region.
            ///
            /// # Errors
            /// Returns namespace, assertion and native read failures.
            #[napi(catch_unwind)]
            pub fn head_bucket<'env>(
                &self,
                env: &'env Env,
                input: NativeBucketInput,
                cancellation: &NativeCancellation,
            ) -> Result<PromiseRaw<'env, String>> {
                let input = input.try_into_head_input(*env)?;
                let store = self.store.clone();

                dispatch(
                    env,
                    cancellation,
                    false,
                    async move { store.head_bucket(input).await },
                    |_, output| Ok(output.bucket_region().to_owned()),
                )
            }

            /// Read a detached page with shared semantic and current namespace checks.
            ///
            /// # Errors
            /// Preserves host/semantic input, scope, lifecycle and storage failures.
            #[napi(catch_unwind)]
            pub fn list_objects_v2<'env>(
                &self,
                env: &'env Env,
                input: NativeListObjectsInput,
                cancellation: &NativeCancellation,
            ) -> Result<PromiseRaw<'env, NativeListObjectsOutput>> {
                let input = input.try_into_input(*env)?;
                let store = self.store.clone();

                dispatch(
                    env,
                    cancellation,
                    false,
                    async move { store.list_objects_v2(input).await },
                    |_, output| Ok(NativeListObjectsOutput::from(&output)),
                )
            }

            /// Read object metadata without returning a body.
            ///
            /// # Errors
            /// Returns condition, namespace, assertion and native selection failures.
            #[napi(catch_unwind)]
            pub fn head_object<'env>(
                &self,
                env: &'env Env,
                input: NativeReadInput,
                cancellation: &NativeCancellation,
            ) -> Result<PromiseRaw<'env, NativeReadOutput>> {
                let input = mikrio::embedding::into_head_input(input.try_into_input(*env)?);
                let store = self.store.clone();

                dispatch(
                    env,
                    cancellation,
                    false,
                    async move { store.head_object(input).await },
                    |_, output| Ok(NativeReadOutput::from(&output)),
                )
            }

            /// Stream the source once and return the write acknowledgment.
            ///
            /// # Errors
            /// Returns validation, source, integrity, condition and mutation outcomes.
            #[napi(catch_unwind)]
            pub fn put_object<'env>(
                &self,
                env: &'env Env,
                input: NativePutInput,
                upload: &NativeUpload,
                cancellation: &NativeCancellation,
            ) -> Result<PromiseRaw<'env, NativePutOutput>> {
                let input = upload
                    .take_source(*env)
                    .and_then(|source| input.try_into_input(*env, source))
                    .map_err(|error| with_outcome(*env, error, "NotCommitted"))?;

                let store = self.store.clone();

                dispatch(
                    env,
                    cancellation,
                    true,
                    async move { store.put_object(input).await },
                    |_, output| Ok(output.into()),
                )
            }
        }
    };
}

object_methods!(NativeStore);
object_methods!(NativeS3Store);

fn delete_input(env: Env, input: NativeDeleteInput) -> Result<mikrio::DeleteObjectInput> {
    (|| {
        let mut builder = mikrio::DeleteObjectInput::builder(
            try_to_string(env, &input.bucket)?,
            try_to_string(env, &input.key)?,
        );

        if let Some(owner) = input.expected_bucket_owner {
            builder = builder.expected_bucket_owner(try_to_string(env, &owner)?);
        }

        if let Some(value) = input.if_match {
            builder = builder.if_match(try_to_string(env, &value)?);
        }

        builder.build().map_err(|error| native_error(env, &error))
    })()
    .map_err(|error| with_outcome(env, error, "NotCommitted"))
}

#[napi(object, object_from_js = false)]
pub struct NativeS3DeleteOutput {
    pub version_id: Option<String>,
    pub delete_marker: Option<bool>,
}

#[napi]
impl NativeS3Store {
    #[napi(catch_unwind)]
    pub fn get_object<'env>(
        &self,
        env: &'env Env,
        input: NativeReadInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeGetOutput>> {
        let input = input.try_into_input(*env)?;
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            false,
            async move {
                let (facts, body) = mikrio::embedding::split_s3_get(store.get_object(input).await?);
                let body = Body::new(body, facts.content_length());

                Ok(NativeGetOutput {
                    facts: NativeReadOutput::from(&facts),
                    body: NativeBody { body },
                })
            },
            |_, output| Ok(output),
        )
    }

    #[napi(catch_unwind)]
    pub fn delete_object<'env>(
        &self,
        env: &'env Env,
        input: NativeDeleteInput,
        cancellation: &NativeCancellation,
    ) -> Result<PromiseRaw<'env, NativeS3DeleteOutput>> {
        let input = delete_input(*env, input)?;
        let store = self.store.clone();

        dispatch(
            env,
            cancellation,
            true,
            async move { store.delete_object(input).await },
            |_, output| {
                Ok(NativeS3DeleteOutput {
                    version_id: output.version_id().map(str::to_owned),
                    delete_marker: output.delete_marker(),
                })
            },
        )
    }
}
