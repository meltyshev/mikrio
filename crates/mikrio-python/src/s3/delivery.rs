use std::sync::Arc;

use mikrio_embed::ProcessBound;
use pyo3::prelude::*;

use crate::{StoreOwner, context_exit, host_error, native_error, values, wait_close};

#[pyclass(frozen, module = "mikrio", get_all)]
pub(super) struct Delivery {
    #[pyo3(name = "delivery_id")]
    id: String,
    bucket: String,
    key: String,
    state: String,
    content_length: u64,
    sha256: String,
    attempts: u32,
    accepted_at: Py<PyAny>,
    updated_at: Py<PyAny>,
    local_available: bool,
    next_attempt_at: Option<Py<PyAny>>,
    last_error_code: Option<String>,
    confirmed_at: Option<Py<PyAny>>,
    etag: Option<String>,
    version_id: Option<String>,
    cleanup_pending: bool,
    orphan_risk: bool,
}

impl Delivery {
    pub(super) fn new(py: Python<'_>, value: &mikrio::Delivery) -> PyResult<Self> {
        Ok(Self {
            id: value.delivery_id().to_owned(),
            bucket: value.bucket().to_owned(),
            key: value.key().to_owned(),
            state: value.state().as_str().to_owned(),
            content_length: value.content_length(),
            sha256: value.sha256().to_owned(),
            attempts: value.attempts(),
            accepted_at: values::datetime(py, value.accepted_at())?,
            updated_at: values::datetime(py, value.updated_at())?,
            local_available: value.local_available(),
            next_attempt_at: value
                .next_attempt_at()
                .map(|time| values::datetime(py, time))
                .transpose()?,
            last_error_code: value.last_error_code().map(str::to_owned),
            confirmed_at: value
                .confirmed_at()
                .map(|time| values::datetime(py, time))
                .transpose()?,
            etag: value.etag().map(str::to_owned),
            version_id: value.version_id().map(str::to_owned),
            cleanup_pending: value.cleanup_pending(),
            orphan_risk: value.orphan_risk(),
        })
    }
}

#[pyclass(frozen, module = "mikrio", get_all)]
pub(super) struct ListDeliveriesOutput {
    pub(super) items: Py<pyo3::types::PyTuple>,
    pub(super) next_continuation_token: Option<String>,
}

#[pyclass(frozen, module = "mikrio", get_all)]
pub(super) struct DeliverySummary {
    pub(super) complete: bool,
    pub(super) total: u64,
    pub(super) confirmed: u64,
    pub(super) pending: u64,
    pub(super) uncertain: u64,
    pub(super) blocked: u64,
    pub(super) conflicts: u64,
    pub(super) discarded: u64,
    pub(super) timed_out: bool,
}

#[pyclass(frozen, module = "mikrio")]
pub(super) struct DeliveryWorker {
    pub(super) owner: ProcessBound<StoreOwner<Arc<mikrio::DeliveryWorker>>>,
}

#[pymethods]
impl DeliveryWorker {
    fn close(&self, py: Python<'_>) -> PyResult<()> {
        let owner = self.owner.get().map_err(|error| host_error(&error))?;
        let worker = Arc::clone(&owner.store);

        let pending = owner
            .close
            .begin(&owner.runtime, async move { worker.close().await })
            .map_err(|error| host_error(&error))?;

        wait_close(py, &pending, native_error)
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        slf.owner.get().map_err(|error| host_error(&error))?;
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
