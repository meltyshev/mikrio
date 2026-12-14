//! Synchronous S3 access and scoped delivery for signed botocore requests.

mod delivery;

use std::sync::{Arc, Mutex};

use mikrio::S3OpenOptions;
use mikrio_embed::body::Body;
use mikrio_embed::{CloseGate, HostRuntime, ProcessBound, check_process};
use pyo3::prelude::*;
use pyo3::types::{PyMapping, PyString};

use self::delivery::{Delivery, DeliverySummary, DeliveryWorker, ListDeliveriesOutput};
use crate::{
    StoreOwner, before_mutation, body, context_exit, directory_path, host_error, inputs, listener,
    listing, multipart, native_error, outputs, storage_error, upload, values, wait, wait_close,
};

#[pyclass(frozen, module = "mikrio", get_all)]
#[derive(Clone)]
struct S3StoreInfo {
    store_id: String,
    format_version: u32,
    directory: String,
    region: String,
    bucket: String,
    expected_bucket_owner: String,
    capacity_bytes: u64,
    min_free_bytes: u64,
    freshness: String,
    write_mode: String,
    offline: bool,
    ttl_seconds: Option<u64>,
}

#[pyclass(frozen, module = "mikrio", get_all)]
struct CacheStats {
    capacity_bytes: u64,
    resident_bytes: u64,
    evictable_bytes: u64,
    pinned_bytes: u64,
    delivery_bytes: u64,
    reserved_bytes: u64,
    retired_bytes: u64,
    local_read_bytes: u64,
    remote_read_bytes: u64,
    remote_requests: u64,
    validation_requests: u64,
    evictions: u64,
    bypasses: u64,
}

#[pyclass(frozen, module = "mikrio", get_all)]
struct CacheRemoval {
    entries_removed: u64,
    bytes_retired: u64,
    entries_skipped: u64,
}

impl From<mikrio::CacheRemoval> for CacheRemoval {
    fn from(output: mikrio::CacheRemoval) -> Self {
        Self {
            entries_removed: output.entries_removed(),
            bytes_retired: output.bytes_retired(),
            entries_skipped: output.entries_skipped(),
        }
    }
}

#[pyclass(frozen, module = "mikrio", get_all)]
struct S3DeleteObjectOutput {
    version_id: Option<String>,
    delete_marker: Option<bool>,
}

/// A bound connection to one regional bucket and its persistent cache.
#[pyclass(frozen, module = "mikrio")]
struct S3Store {
    owner: ProcessBound<StoreOwner<mikrio::S3Store>>,
    info: S3StoreInfo,
    clients: Mutex<Option<Vec<Py<PyAny>>>>,
}

impl S3Store {
    fn owner(&self) -> PyResult<&StoreOwner<mikrio::S3Store>> {
        self.owner.get().map_err(|error| host_error(&error))
    }

    fn from_store(store: mikrio::S3Store, runtime: Arc<HostRuntime>) -> PyResult<Self> {
        let facts = store.info();

        let info = S3StoreInfo {
            store_id: facts.store_id().to_owned(),
            format_version: facts.format_version(),
            directory: facts
                .directory()
                .to_str()
                .ok_or_else(|| {
                    pyo3::exceptions::PyValueError::new_err(
                        "directory must be representable as UTF-8",
                    )
                })?
                .to_owned(),
            region: facts.region().to_owned(),
            bucket: facts.bucket().to_owned(),
            expected_bucket_owner: facts.expected_bucket_owner().to_owned(),
            capacity_bytes: facts.capacity_bytes(),
            min_free_bytes: facts.min_free_bytes(),
            freshness: facts.freshness().as_str().to_owned(),
            write_mode: facts.write_mode().as_str().to_owned(),
            offline: facts.offline(),
            ttl_seconds: facts.ttl_seconds(),
        };

        Ok(Self {
            owner: ProcessBound::new(StoreOwner {
                store,
                runtime,
                close: CloseGate::default(),
            }),
            info,
            clients: Mutex::new(Some(Vec::new())),
        })
    }
}

#[pymethods]
impl S3Store {
    #[staticmethod]
    #[pyo3(signature = (*, directory, bucket, region, expected_bucket_owner, capacity_bytes=None, min_free_bytes=None, create_if_missing=None, profile=None, freshness=None, ttl_seconds=None, write_mode="WriteThrough", offline=false))]
    fn open(
        py: Python<'_>,
        directory: &Bound<'_, PyAny>,
        bucket: &Bound<'_, PyString>,
        region: &Bound<'_, PyString>,
        expected_bucket_owner: &Bound<'_, PyString>,
        capacity_bytes: Option<&Bound<'_, PyAny>>,
        min_free_bytes: Option<&Bound<'_, PyAny>>,
        create_if_missing: Option<bool>,
        profile: Option<&Bound<'_, PyString>>,
        freshness: Option<&str>,
        ttl_seconds: Option<&Bound<'_, PyAny>>,
        write_mode: &str,
        offline: bool,
    ) -> PyResult<Self> {
        check_process().map_err(|error| host_error(&error))?;

        let mut options = S3OpenOptions::new(directory_path(py, directory)?)
            .bucket(values::string(bucket)?)
            .region(values::string(region)?)
            .expected_bucket_owner(values::string(expected_bucket_owner)?)
            .offline(offline)
            .write_mode(match write_mode {
                "WriteThrough" => mikrio::WriteMode::WriteThrough,
                "WriteBack" => mikrio::WriteMode::WriteBack,
                _ => {
                    return Err(storage_error(
                        py,
                        "InvalidArgument",
                        "unsupported write mode",
                    ));
                }
            });

        if let Some(value) = create_if_missing {
            options = options.create_if_missing(value);
        }

        if let Some(freshness) = freshness {
            options = options.freshness(match freshness {
                "Strict" => mikrio::Freshness::Strict,
                "Ttl" => mikrio::Freshness::Ttl,
                "Immutable" => mikrio::Freshness::Immutable,
                _ => {
                    return Err(storage_error(
                        py,
                        "InvalidArgument",
                        "unsupported freshness",
                    ));
                }
            });
        }

        if let Some(value) = ttl_seconds {
            options = options.ttl_seconds(values::integer(value)?);
        }

        if let Some(value) = capacity_bytes {
            options = options.capacity_bytes(values::integer(value)?);
        }

        if let Some(value) = min_free_bytes {
            options = options.min_free_bytes(values::integer(value)?);
        }

        if let Some(value) = profile {
            options = options.profile(values::string(value)?);
        }

        let runtime = py
            .detach(HostRuntime::shared)
            .map_err(|error| host_error(&error))?;

        let pending = runtime
            .submit(mikrio::S3Store::open(options))
            .map_err(|error| host_error(&error))?;

        let store = wait(py, pending)?.map_err(|error| native_error(py, &error))?;

        Self::from_store(store, runtime)
    }

    #[getter]
    fn info(&self) -> PyResult<S3StoreInfo> {
        self.owner()?;
        Ok(self.info.clone())
    }

    #[pyo3(signature = (*, host=None, port=None, public_endpoint=None, credentials=None))]
    fn listen(
        &self,
        py: Python<'_>,
        host: Option<&Bound<'_, PyString>>,
        port: Option<&Bound<'_, PyAny>>,
        public_endpoint: Option<&Bound<'_, PyString>>,
        credentials: Option<&listener::Credentials>,
    ) -> PyResult<listener::Server> {
        let owner = self.owner()?;
        let options = listener::options(py, host, port, public_endpoint, credentials)?;
        let server = owner.call(py, |store| async move { store.listen(options).await })?;

        Ok(listener::server(server, Arc::clone(&owner.runtime)))
    }

    /// Construct a classic boto3 client scoped to this connection.
    fn boto3_client(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let owner = self.owner()?;

        if self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_none()
        {
            return Err(storage_error(py, "StoreClosed", "S3 connection is closed"));
        }

        let client = Arc::new(mikrio::embedding::s3_client(&owner.store)?);

        let transport = Transport(ProcessBound::new((
            Arc::clone(&client),
            Arc::clone(&owner.runtime),
        )));

        let factory = py.import("mikrio._s3")?.getattr("embedded_client")?;

        let sdk = factory.call1((
            transport,
            client.endpoint(),
            &self.info.region,
            client.access_key_id(),
            client.secret_access_key(),
        ))?;

        let mut clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let Some(active) = clients.as_mut() else {
            drop(clients);
            sdk.call_method0("close")?;
            return Err(storage_error(py, "StoreClosed", "S3 connection is closed"));
        };

        active.push(sdk.clone().unbind());
        Ok(sdk.unbind())
    }

    #[pyo3(signature = (*, bucket, expected_bucket_owner=None))]
    fn head_bucket(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
    ) -> PyResult<outputs::HeadBucketOutput> {
        let owner = self.owner()?;
        let input = inputs::head_bucket(bucket, expected_bucket_owner)?;

        let output = owner.call(py, |store| async move { store.head_bucket(input).await })?;

        Ok(outputs::HeadBucketOutput {
            bucket_region: output.bucket_region().to_owned(),
        })
    }

    #[pyo3(signature = (*, bucket, expected_bucket_owner=None, prefix=None, delimiter=None, max_keys=None, continuation_token=None, start_after=None))]
    fn list_objects_v2<'py>(
        &self,
        py: Python<'py>,
        bucket: &Bound<'py, PyString>,
        expected_bucket_owner: Option<&Bound<'py, PyString>>,
        prefix: Option<&Bound<'py, PyString>>,
        delimiter: Option<&Bound<'py, PyString>>,
        max_keys: Option<&Bound<'py, PyAny>>,
        continuation_token: Option<&Bound<'py, PyString>>,
        start_after: Option<&Bound<'py, PyString>>,
    ) -> PyResult<listing::ListObjectsV2Output> {
        let owner = self.owner()?;

        let input = inputs::ListObjectsInput {
            bucket,
            expected_bucket_owner,
            prefix,
            delimiter,
            max_keys,
            continuation_token,
            start_after,
        }
        .try_into_input()?;

        let output = owner.call(
            py,
            |store| async move { store.list_objects_v2(input).await },
        )?;

        listing::ListObjectsV2Output::new(py, &output)
    }

    #[pyo3(signature = (*, bucket, key, expected_bucket_owner=None, checksum_mode=None, range=None, part_number=None, if_match=None, if_none_match=None, if_modified_since=None, if_unmodified_since=None, response_content_type=None, response_content_encoding=None, response_content_disposition=None, response_content_language=None, response_cache_control=None, response_expires=None))]
    fn get_object<'py>(
        &self,
        py: Python<'py>,
        bucket: &Bound<'py, PyString>,
        key: &Bound<'py, PyString>,
        expected_bucket_owner: Option<&Bound<'py, PyString>>,
        checksum_mode: Option<&Bound<'py, PyString>>,
        range: Option<&Bound<'py, PyString>>,
        part_number: Option<&Bound<'py, PyAny>>,
        if_match: Option<&Bound<'py, PyString>>,
        if_none_match: Option<&Bound<'py, PyString>>,
        if_modified_since: Option<&Bound<'py, PyAny>>,
        if_unmodified_since: Option<&Bound<'py, PyAny>>,
        response_content_type: Option<&Bound<'py, PyString>>,
        response_content_encoding: Option<&Bound<'py, PyString>>,
        response_content_disposition: Option<&Bound<'py, PyString>>,
        response_content_language: Option<&Bound<'py, PyString>>,
        response_cache_control: Option<&Bound<'py, PyString>>,
        response_expires: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<outputs::S3GetObjectOutput> {
        let owner = self.owner()?;

        let input = inputs::ReadInput {
            bucket,
            key,
            expected_bucket_owner,
            checksum_mode,
            range,
            part_number,
            if_match,
            if_none_match,
            if_modified_since,
            if_unmodified_since,
            response_content_type,
            response_content_encoding,
            response_content_disposition,
            response_content_language,
            response_cache_control,
            response_expires,
        }
        .try_into_input()?;

        let (fields, body) = owner.call(py, |store| async move {
            let (facts, body) = mikrio::embedding::split_s3_get(store.get_object(input).await?);
            let body = Body::new(body, facts.content_length());

            Ok((facts, body))
        })?;

        let body = Py::new(py, body::ObjectBody::new(body, Arc::clone(&owner.runtime)))?;
        outputs::S3GetObjectOutput::new(py, &fields, body)
    }

    #[pyo3(signature = (*, bucket, key, expected_bucket_owner=None, checksum_mode=None, range=None, part_number=None, if_match=None, if_none_match=None, if_modified_since=None, if_unmodified_since=None, response_content_type=None, response_content_encoding=None, response_content_disposition=None, response_content_language=None, response_cache_control=None, response_expires=None))]
    fn head_object<'py>(
        &self,
        py: Python<'py>,
        bucket: &Bound<'py, PyString>,
        key: &Bound<'py, PyString>,
        expected_bucket_owner: Option<&Bound<'py, PyString>>,
        checksum_mode: Option<&Bound<'py, PyString>>,
        range: Option<&Bound<'py, PyString>>,
        part_number: Option<&Bound<'py, PyAny>>,
        if_match: Option<&Bound<'py, PyString>>,
        if_none_match: Option<&Bound<'py, PyString>>,
        if_modified_since: Option<&Bound<'py, PyAny>>,
        if_unmodified_since: Option<&Bound<'py, PyAny>>,
        response_content_type: Option<&Bound<'py, PyString>>,
        response_content_encoding: Option<&Bound<'py, PyString>>,
        response_content_disposition: Option<&Bound<'py, PyString>>,
        response_content_language: Option<&Bound<'py, PyString>>,
        response_cache_control: Option<&Bound<'py, PyString>>,
        response_expires: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<outputs::S3HeadObjectOutput> {
        let owner = self.owner()?;

        let input = inputs::ReadInput {
            bucket,
            key,
            expected_bucket_owner,
            checksum_mode,
            range,
            part_number,
            if_match,
            if_none_match,
            if_modified_since,
            if_unmodified_since,
            response_content_type,
            response_content_encoding,
            response_content_disposition,
            response_content_language,
            response_cache_control,
            response_expires,
        }
        .try_into_input()?;

        let input = mikrio::embedding::into_head_input(input);
        let output = owner.call(py, |store| async move { store.head_object(input).await })?;

        outputs::S3HeadObjectOutput::new(py, &output)
    }

    #[pyo3(signature = (*, bucket, key, body, expected_bucket_owner=None, content_length=None, content_type=None, content_encoding=None, content_disposition=None, content_language=None, cache_control=None, expires=None, metadata=None, tags=None, checksum_algorithm=None, content_md5=None, checksum_crc32=None, checksum_crc32c=None, checksum_sha1=None, checksum_sha256=None, checksum_crc64_nvme=None, if_match=None, if_none_match=None))]
    fn put_object<'py>(
        &self,
        py: Python<'py>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
        body: &Bound<'py, PyAny>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
        content_length: Option<&Bound<'_, PyAny>>,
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
    ) -> PyResult<outputs::PutObjectOutput> {
        let owner = self.owner()?;
        let (upload, source) = mikrio_embed::upload::Upload::channel();

        let input = inputs::put_builder(
            bucket,
            key,
            expected_bucket_owner,
            content_length,
            body.cast().ok(),
            content_type,
            content_encoding,
            content_disposition,
            content_language,
            cache_control,
            expires,
            metadata,
            tags,
            checksum_algorithm,
            content_md5,
            checksum_crc32,
            checksum_crc32c,
            checksum_sha1,
            checksum_sha256,
            checksum_crc64_nvme,
            if_match,
            if_none_match,
            source,
        )
        .and_then(|builder| builder.build().map_err(|error| native_error(py, &error)))
        .map_err(|error| before_mutation(py, error))?;

        let store = owner.store.clone();

        let output = upload::execute(
            py,
            &owner.runtime,
            async move { store.put_object(input).await },
            upload,
            body,
        )?;

        Ok(outputs::PutObjectOutput::from(output))
    }

    #[pyo3(signature = (*, bucket, key, expected_bucket_owner=None, if_match=None))]
    fn delete_object(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
        if_match: Option<&Bound<'_, PyString>>,
    ) -> PyResult<S3DeleteObjectOutput> {
        let owner = self.owner()?;

        let input = inputs::delete_object(py, bucket, key, expected_bucket_owner, if_match)
            .map_err(|error| before_mutation(py, error))?;

        let output = owner.mutate(py, |store| async move { store.delete_object(input).await })?;

        Ok(S3DeleteObjectOutput {
            version_id: output.version_id().map(str::to_owned),
            delete_marker: output.delete_marker(),
        })
    }

    #[pyo3(signature = (*, bucket, key, expected_bucket_owner=None, content_type=None, content_encoding=None, content_disposition=None, content_language=None, cache_control=None, expires=None, metadata=None, tags=None, checksum_algorithm=None, checksum_type=None))]
    fn create_multipart_upload(
        &self,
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
    ) -> PyResult<multipart::CreateMultipartUploadOutput> {
        let owner = self.owner()?;

        let input = inputs::create_multipart_upload(
            py,
            bucket,
            key,
            expected_bucket_owner,
            content_type,
            content_encoding,
            content_disposition,
            content_language,
            cache_control,
            expires,
            metadata,
            tags,
            checksum_algorithm,
            checksum_type,
        )
        .map_err(|error| before_mutation(py, error))?;

        let output = owner.mutate(py, |store| async move {
            store.create_multipart_upload(input).await
        })?;

        Ok(multipart::CreateMultipartUploadOutput::new(&output))
    }

    #[pyo3(signature = (*, bucket, key, upload_id, part_number, body, expected_bucket_owner=None, content_length=None, checksum_algorithm=None, content_md5=None, checksum_crc32=None, checksum_crc32c=None, checksum_sha1=None, checksum_sha256=None, checksum_crc64_nvme=None))]
    fn upload_part<'py>(
        &self,
        py: Python<'py>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
        upload_id: &Bound<'_, PyString>,
        part_number: &Bound<'_, PyAny>,
        body: &Bound<'py, PyAny>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
        content_length: Option<&Bound<'_, PyAny>>,
        checksum_algorithm: Option<&Bound<'_, PyString>>,
        content_md5: Option<&Bound<'_, PyString>>,
        checksum_crc32: Option<&Bound<'_, PyString>>,
        checksum_crc32c: Option<&Bound<'_, PyString>>,
        checksum_sha1: Option<&Bound<'_, PyString>>,
        checksum_sha256: Option<&Bound<'_, PyString>>,
        checksum_crc64_nvme: Option<&Bound<'_, PyString>>,
    ) -> PyResult<multipart::UploadPartOutput> {
        let owner = self.owner()?;
        let (upload, source) = mikrio_embed::upload::Upload::channel();

        let input = inputs::upload_part(
            py,
            bucket,
            key,
            upload_id,
            part_number,
            expected_bucket_owner,
            content_length,
            body.cast().ok(),
            checksum_algorithm,
            content_md5,
            checksum_crc32,
            checksum_crc32c,
            checksum_sha1,
            checksum_sha256,
            checksum_crc64_nvme,
            source,
        )
        .map_err(|error| before_mutation(py, error))?;

        let store = owner.store.clone();

        let output = upload::execute(
            py,
            &owner.runtime,
            async move { store.upload_part(input).await },
            upload,
            body,
        )?;

        Ok(multipart::UploadPartOutput::new(&output))
    }

    #[pyo3(signature = (*, bucket, key, upload_id, parts, expected_bucket_owner=None, if_match=None, if_none_match=None, content_length=None, checksum_type=None, checksum_crc32=None, checksum_crc32c=None, checksum_sha1=None, checksum_sha256=None, checksum_crc64_nvme=None))]
    fn complete_multipart_upload(
        &self,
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
    ) -> PyResult<multipart::CompleteMultipartUploadOutput> {
        let owner = self.owner()?;

        let input = inputs::complete_multipart_upload(
            py,
            bucket,
            key,
            upload_id,
            parts,
            expected_bucket_owner,
            if_match,
            if_none_match,
            content_length,
            checksum_type,
            checksum_crc32,
            checksum_crc32c,
            checksum_sha1,
            checksum_sha256,
            checksum_crc64_nvme,
        )
        .map_err(|error| before_mutation(py, error))?;

        let output = owner.mutate(py, |store| async move {
            store.complete_multipart_upload(input).await
        })?;

        Ok(multipart::CompleteMultipartUploadOutput::new(&output))
    }

    #[pyo3(signature = (*, bucket, key, upload_id, expected_bucket_owner=None))]
    fn abort_multipart_upload(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
        upload_id: &Bound<'_, PyString>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
    ) -> PyResult<multipart::AbortMultipartUploadOutput> {
        let owner = self.owner()?;

        let input =
            inputs::abort_multipart_upload(py, bucket, key, upload_id, expected_bucket_owner)
                .map_err(|error| before_mutation(py, error))?;

        let output = owner.mutate(py, |store| async move {
            store.abort_multipart_upload(input).await
        })?;

        Ok(multipart::AbortMultipartUploadOutput::new(output))
    }

    #[pyo3(signature = (*, bucket, key, upload_id, expected_bucket_owner=None, part_number_marker=None, max_parts=None))]
    fn list_parts(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
        upload_id: &Bound<'_, PyString>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
        part_number_marker: Option<&Bound<'_, PyAny>>,
        max_parts: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<multipart::ListPartsOutput> {
        let owner = self.owner()?;

        let input = inputs::list_parts(
            py,
            bucket,
            key,
            upload_id,
            expected_bucket_owner,
            part_number_marker,
            max_parts,
        )?;

        let output = owner.call(py, |store| async move { store.list_parts(input).await })?;

        multipart::ListPartsOutput::new(py, &output)
    }

    #[pyo3(signature = (*, bucket, expected_bucket_owner=None, prefix=None, delimiter=None, key_marker=None, upload_id_marker=None, max_uploads=None))]
    fn list_multipart_uploads(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
        prefix: Option<&Bound<'_, PyString>>,
        delimiter: Option<&Bound<'_, PyString>>,
        key_marker: Option<&Bound<'_, PyString>>,
        upload_id_marker: Option<&Bound<'_, PyString>>,
        max_uploads: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<multipart::ListMultipartUploadsOutput> {
        let owner = self.owner()?;

        let input = inputs::list_multipart_uploads(
            py,
            bucket,
            expected_bucket_owner,
            prefix,
            delimiter,
            key_marker,
            upload_id_marker,
            max_uploads,
        )?;

        let output = owner.call(py, |store| async move {
            store.list_multipart_uploads(input).await
        })?;

        multipart::ListMultipartUploadsOutput::new(py, &output)
    }

    fn get_cache_stats(&self, py: Python<'_>) -> PyResult<CacheStats> {
        let stats = self
            .owner()?
            .call(py, |store| async move { store.get_cache_stats().await })?;

        Ok(CacheStats {
            capacity_bytes: stats.capacity_bytes(),
            resident_bytes: stats.resident_bytes(),
            evictable_bytes: stats.evictable_bytes(),
            pinned_bytes: stats.pinned_bytes(),
            delivery_bytes: stats.delivery_bytes(),
            reserved_bytes: stats.reserved_bytes(),
            retired_bytes: stats.retired_bytes(),
            local_read_bytes: stats.local_read_bytes(),
            remote_read_bytes: stats.remote_read_bytes(),
            remote_requests: stats.remote_requests(),
            validation_requests: stats.validation_requests(),
            evictions: stats.evictions(),
            bypasses: stats.bypasses(),
        })
    }

    #[pyo3(signature = (*, bucket, key))]
    fn pin_object(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
    ) -> PyResult<()> {
        let owner = self.owner()?;

        let input = mikrio::PinObjectInput::builder(values::string(bucket)?, values::string(key)?)
            .build()
            .map_err(|error| before_mutation(py, native_error(py, &error)))?;

        owner.mutate(py, |store| async move { store.pin_object(input).await })
    }

    #[pyo3(signature = (*, bucket, key))]
    fn unpin_object(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
    ) -> PyResult<()> {
        let owner = self.owner()?;

        let input =
            mikrio::UnpinObjectInput::builder(values::string(bucket)?, values::string(key)?)
                .build()
                .map_err(|error| before_mutation(py, native_error(py, &error)))?;

        owner.mutate(py, |store| async move { store.unpin_object(input).await })
    }

    #[pyo3(signature = (*, bucket, key))]
    fn evict_object(
        &self,
        py: Python<'_>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
    ) -> PyResult<CacheRemoval> {
        let owner = self.owner()?;

        let input =
            mikrio::EvictObjectInput::builder(values::string(bucket)?, values::string(key)?)
                .build()
                .map_err(|error| before_mutation(py, native_error(py, &error)))?;

        owner
            .mutate(py, |store| async move { store.evict_object(input).await })
            .map(CacheRemoval::from)
    }

    fn clear_cache(&self, py: Python<'_>) -> PyResult<CacheRemoval> {
        self.owner()?
            .mutate(py, |store| async move { store.clear_cache().await })
            .map(CacheRemoval::from)
    }

    #[pyo3(signature = (*, bucket, key, delivery_id, body, content_length, expected_bucket_owner=None, content_type=None, content_encoding=None, content_disposition=None, content_language=None, cache_control=None, expires=None, metadata=None, checksum_algorithm=None, content_md5=None, checksum_crc32=None, checksum_crc32c=None, checksum_sha1=None, checksum_sha256=None, checksum_crc64_nvme=None))]
    fn enqueue_object<'py>(
        &self,
        py: Python<'py>,
        bucket: &Bound<'_, PyString>,
        key: &Bound<'_, PyString>,
        delivery_id: &Bound<'_, PyString>,
        body: &Bound<'py, PyAny>,
        content_length: &Bound<'_, PyAny>,
        expected_bucket_owner: Option<&Bound<'_, PyString>>,
        content_type: Option<&Bound<'_, PyString>>,
        content_encoding: Option<&Bound<'_, PyString>>,
        content_disposition: Option<&Bound<'_, PyString>>,
        content_language: Option<&Bound<'_, PyString>>,
        cache_control: Option<&Bound<'_, PyString>>,
        expires: Option<&Bound<'_, PyAny>>,
        metadata: Option<&Bound<'_, PyMapping>>,
        checksum_algorithm: Option<&Bound<'_, PyString>>,
        content_md5: Option<&Bound<'_, PyString>>,
        checksum_crc32: Option<&Bound<'_, PyString>>,
        checksum_crc32c: Option<&Bound<'_, PyString>>,
        checksum_sha1: Option<&Bound<'_, PyString>>,
        checksum_sha256: Option<&Bound<'_, PyString>>,
        checksum_crc64_nvme: Option<&Bound<'_, PyString>>,
    ) -> PyResult<Delivery> {
        let owner = self.owner()?;
        let (upload, source) = mikrio_embed::upload::Upload::channel();

        let input = inputs::put_builder(
            bucket,
            key,
            expected_bucket_owner,
            Some(content_length),
            body.cast().ok(),
            content_type,
            content_encoding,
            content_disposition,
            content_language,
            cache_control,
            expires,
            metadata,
            None,
            checksum_algorithm,
            content_md5,
            checksum_crc32,
            checksum_crc32c,
            checksum_sha1,
            checksum_sha256,
            checksum_crc64_nvme,
            None,
            None,
            source,
        )
        .and_then(|builder| {
            mikrio::EnqueueObjectInput::from_put_builder(values::string(delivery_id)?, builder)
                .map_err(|error| native_error(py, &error))
        })
        .map_err(|error| before_mutation(py, error))?;

        let store = owner.store.clone();

        let output = upload::execute(
            py,
            &owner.runtime,
            async move { store.enqueue_object(input).await },
            upload,
            body,
        )?;

        Delivery::new(py, &output)
    }

    #[pyo3(signature = (*, delivery_id))]
    fn get_delivery(
        &self,
        py: Python<'_>,
        delivery_id: &Bound<'_, PyString>,
    ) -> PyResult<Delivery> {
        let owner = self.owner()?;

        let input = mikrio::GetDeliveryInput::builder(values::string(delivery_id)?)
            .build()
            .map_err(|error| native_error(py, &error))?;

        let value = owner.call(py, |store| async move { store.get_delivery(input).await })?;
        Delivery::new(py, &value)
    }

    #[pyo3(signature = (*, delivery_id))]
    fn get_delivery_body(
        &self,
        py: Python<'_>,
        delivery_id: &Bound<'_, PyString>,
    ) -> PyResult<body::ObjectBody> {
        let owner = self.owner()?;

        let input = mikrio::GetDeliveryBodyInput::builder(values::string(delivery_id)?)
            .build()
            .map_err(|error| native_error(py, &error))?;

        let body = owner.call(py, |store| async move {
            let (body, length) = mikrio::embedding::delivery_body(&store, input).await?;
            Ok(Body::new(body, length))
        })?;

        Ok(body::ObjectBody::new(body, Arc::clone(&owner.runtime)))
    }

    #[pyo3(signature = (*, key=None, state=None, max_results=None, continuation_token=None))]
    fn list_deliveries(
        &self,
        py: Python<'_>,
        key: Option<&Bound<'_, PyString>>,
        state: Option<&Bound<'_, PyString>>,
        max_results: Option<&Bound<'_, PyAny>>,
        continuation_token: Option<&Bound<'_, PyString>>,
    ) -> PyResult<ListDeliveriesOutput> {
        let owner = self.owner()?;
        let mut builder = mikrio::ListDeliveriesInput::builder();

        if let Some(key) = key {
            builder = builder.key(values::string(key)?);
        }

        if let Some(state) = state {
            let state = mikrio::DeliveryState::parse(&values::string(state)?)
                .ok_or_else(|| storage_error(py, "InvalidArgument", "invalid delivery state"))?;

            builder = builder.state(state);
        }

        if let Some(limit) = max_results {
            let limit = u32::try_from(values::integer(limit)?)
                .map_err(|_| storage_error(py, "InvalidArgument", "invalid page size"))?;

            builder = builder.max_results(limit);
        }

        if let Some(token) = continuation_token {
            builder = builder.continuation_token(values::string(token)?);
        }

        let input = builder.build().map_err(|error| native_error(py, &error))?;

        let page = owner.call(
            py,
            |store| async move { store.list_deliveries(input).await },
        )?;

        let items = page
            .items()
            .iter()
            .map(|value| Py::new(py, Delivery::new(py, value)?))
            .collect::<PyResult<Vec<_>>>()?;

        Ok(ListDeliveriesOutput {
            items: pyo3::types::PyTuple::new(py, items)?.unbind(),
            next_continuation_token: page.next_continuation_token().map(str::to_owned),
        })
    }

    #[pyo3(signature = (*, delivery_id))]
    fn retry_delivery(
        &self,
        py: Python<'_>,
        delivery_id: &Bound<'_, PyString>,
    ) -> PyResult<Delivery> {
        let owner = self.owner()?;

        let input = mikrio::RetryDeliveryInput::builder(values::string(delivery_id)?)
            .build()
            .map_err(|error| before_mutation(py, native_error(py, &error)))?;

        let value = owner.mutate(py, |store| async move { store.retry_delivery(input).await })?;
        Delivery::new(py, &value)
    }

    #[pyo3(signature = (*, delivery_id, sha256))]
    fn discard_delivery(
        &self,
        py: Python<'_>,
        delivery_id: &Bound<'_, PyString>,
        sha256: &Bound<'_, PyString>,
    ) -> PyResult<Delivery> {
        let owner = self.owner()?;

        let input = mikrio::DiscardDeliveryInput::builder(
            values::string(delivery_id)?,
            values::string(sha256)?,
        )
        .build()
        .map_err(|error| before_mutation(py, native_error(py, &error)))?;

        let value = owner.mutate(
            py,
            |store| async move { store.discard_delivery(input).await },
        )?;

        Delivery::new(py, &value)
    }

    fn start_delivery(&self, py: Python<'_>) -> PyResult<DeliveryWorker> {
        let owner = self.owner()?;
        let worker = owner.call(py, |store| async move { store.start_delivery().await })?;

        Ok(DeliveryWorker {
            owner: ProcessBound::new(StoreOwner {
                runtime: Arc::clone(&owner.runtime),
                store: Arc::new(worker),
                close: CloseGate::default(),
            }),
        })
    }

    #[pyo3(signature = (*, timeout_ms))]
    fn flush_deliveries(
        &self,
        py: Python<'_>,
        timeout_ms: &Bound<'_, PyAny>,
    ) -> PyResult<DeliverySummary> {
        let owner = self.owner()?;

        let input = mikrio::FlushDeliveriesInput::builder(values::integer(timeout_ms)?)
            .build()
            .map_err(|error| native_error(py, &error))?;

        let value = owner.call(
            py,
            |store| async move { store.flush_deliveries(input).await },
        )?;

        Ok(DeliverySummary {
            complete: value.complete(),
            total: value.total(),
            confirmed: value.confirmed(),
            pending: value.pending(),
            uncertain: value.uncertain(),
            blocked: value.blocked(),
            conflicts: value.conflicts(),
            discarded: value.discarded(),
            timed_out: value.timed_out(),
        })
    }

    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let owner = self.owner()?;

        let clients = self
            .clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();

        let mut failure = None;

        for client in clients.into_iter().flatten() {
            if let Err(error) = client.call_method0(py, "close") {
                failure.get_or_insert(error);
            }
        }

        let store = owner.store.clone();

        let pending = owner
            .close
            .begin(&owner.runtime, async move { store.close().await })
            .map_err(|error| host_error(&error))?;

        wait_close(py, &pending, native_error)?;
        failure.map_or(Ok(()), Err)
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        slf.owner()?;
        Ok(slf)
    }

    fn __exit__(
        &self,
        py: Python<'_>,
        _exception_type: &Bound<'_, PyAny>,
        exception: &Bound<'_, PyAny>,
        _traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        context_exit(py, exception, self.close(py))
    }
}

#[pyclass(frozen, module = "mikrio._native")]
struct Transport(ProcessBound<(Arc<mikrio::embedding::S3Client>, Arc<HostRuntime>)>);

type Headers = Vec<(String, String)>;

#[pymethods]
impl Transport {
    fn send(
        &self,
        py: Python<'_>,
        method: String,
        url: String,
        headers: Headers,
        body: &Bound<'_, PyAny>,
    ) -> PyResult<(u16, Headers, body::ObjectBody)> {
        let (client, runtime) = self.0.get().map_err(|error| host_error(&error))?;
        let client = Arc::clone(client);

        let (upload, source) = mikrio_embed::upload::Upload::channel();

        let work = async move {
            let failure =
                |error| mikrio::embedding::response::error(mikrio::ErrorCode::IoError, None, error);

            let mut response = client
                .send(&method, &url, headers, source)
                .await
                .map_err(failure)?;

            let (body, length) =
                mikrio::embedding::response::s3_body(&mut response).map_err(failure)?;

            Ok((response.status, response.headers, Body::new(body, length)))
        };

        let (status, headers, cursor) = upload::execute(py, runtime, work, upload, body)?;

        Ok((
            status,
            headers,
            body::ObjectBody::new(cursor, Arc::clone(runtime)),
        ))
    }
}

#[cfg(feature = "s3-fixture")]
#[pyfunction(name = "_open_s3_fixture")]
fn open_s3_fixture(
    py: Python<'_>,
    directory: String,
    bucket: String,
    owner: String,
    server: &crate::listener::Server,
) -> PyResult<S3Store> {
    let server = server.fixture()?;

    let options = S3OpenOptions::new(directory)
        .bucket(bucket)
        .region(server.region())
        .expected_bucket_owner(owner)
        .min_free_bytes(0);

    let runtime = py
        .detach(HostRuntime::shared)
        .map_err(|error| host_error(&error))?;

    let pending = runtime
        .submit(async move { mikrio::embedding::open_s3_fixture(options, &server).await })
        .map_err(|error| host_error(&error))?;

    S3Store::from_store(
        wait(py, pending)?.map_err(|error| native_error(py, &error))?,
        runtime,
    )
}

pub(crate) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<S3Store>()?;
    module.add_class::<S3StoreInfo>()?;
    module.add_class::<CacheStats>()?;
    module.add_class::<Delivery>()?;
    module.add_class::<DeliverySummary>()?;
    module.add_class::<DeliveryWorker>()?;
    module.add_class::<ListDeliveriesOutput>()?;
    module.add_class::<CacheRemoval>()?;
    module.add_class::<S3DeleteObjectOutput>()?;

    #[cfg(feature = "s3-fixture")]
    module.add_function(wrap_pyfunction!(open_s3_fixture, module)?)?;

    Ok(())
}
