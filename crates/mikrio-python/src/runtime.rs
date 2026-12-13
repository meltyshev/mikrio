//! Interruptible Python waits on the process-bound host runtime.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use mikrio::{StorageError, Store};
use mikrio_embed::{CloseGate, CloseWait, HostRuntime, Pending, check_process};
use pyo3::prelude::*;

use crate::{before_mutation, host_error, native_error, uncertain_mutation};

pub(super) const POLL_INTERVAL: Duration = Duration::from_millis(50);

pub(super) struct StoreOwner {
    pub(super) store: Store,
    pub(super) runtime: Arc<HostRuntime>,
    pub(super) close: CloseGate,
}

impl StoreOwner {
    pub(super) fn call<T, F>(
        &self,
        py: Python<'_>,
        operation: impl FnOnce(Store) -> F,
    ) -> PyResult<T>
    where
        F: Future<Output = Result<T, StorageError>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self
            .runtime
            .submit(operation(self.store.clone()))
            .map_err(|error| host_error(&error))?;

        wait(py, pending)?.map_err(|error| native_error(py, &error))
    }

    pub(super) fn mutate<T, F>(
        &self,
        py: Python<'_>,
        operation: impl FnOnce(Store) -> F,
    ) -> PyResult<T>
    where
        F: Future<Output = Result<T, StorageError>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self
            .runtime
            .submit(operation(self.store.clone()))
            .map_err(|error| before_mutation(py, host_error(&error)))?;

        wait_mutation(py, pending)?.map_err(|error| native_error(py, &error))
    }
}

pub(super) fn wait<T: Send>(py: Python<'_>, mut pending: Pending<T>) -> PyResult<T> {
    loop {
        check_process().map_err(|error| host_error(&error))?;
        py.check_signals()?;

        if let Some(value) = py
            .detach(|| pending.wait(POLL_INTERVAL))
            .map_err(|error| host_error(&error))?
        {
            return Ok(value);
        }
    }
}

// Admission failures precede publication. A lost host result after admission
// leaves the outcome unknown, but a delivered native error carries its own outcome.
pub(super) fn wait_mutation<T: Send>(py: Python<'_>, pending: Pending<T>) -> PyResult<T> {
    wait(py, pending).map_err(|error| uncertain_mutation(py, error))
}

pub(super) fn wait_transfer<F>(
    py: Python<'_>,
    runtime: &HostRuntime,
    future: F,
) -> PyResult<F::Output>
where
    F: Future + Send,
    F::Output: Send,
{
    let mut future = std::pin::pin!(future);

    loop {
        check_process().map_err(|error| host_error(&error))?;
        py.check_signals()?;

        if let Some(value) = py
            .detach(|| runtime.wait_transfer(future.as_mut(), POLL_INTERVAL))
            .map_err(|error| host_error(&error))?
        {
            return Ok(value);
        }
    }
}

pub(super) fn wait_close<E: Send + Sync>(
    py: Python<'_>,
    pending: &CloseWait<E>,
    failure: fn(Python<'_>, &E) -> PyErr,
) -> PyResult<()> {
    loop {
        py.check_signals()?;

        let Some(outcome) = py
            .detach(|| pending.wait(POLL_INTERVAL))
            .map_err(|error| host_error(&error))?
        else {
            continue;
        };

        return match outcome.as_ref() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(failure(py, error)),
            Err(error) => Err(host_error(error)),
        };
    }
}
