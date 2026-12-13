//! Synchronous fixture ownership on the shared, process-bound host runtime.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mikrio::testing::{self, Rule, S3Test, S3TestErrorCode as Code, Scenario};
use mikrio_embed::{CloseGate, CloseWait, HostError, HostRuntime, ProcessBound, check_process};
use pyo3::create_exception;
use pyo3::exceptions::{PyBaseException, PyException};
use pyo3::prelude::*;
use pyo3::types::PyDict;

use crate::runtime::POLL_INTERVAL;
use crate::{chain_cleanup_error, host_error};

mod values;

use values::{EventPage, S3Connection, Verification, counts};

create_exception!(mikrio.testing, S3TestError, PyException);

#[derive(Clone)]
enum Target {
    Ready(S3Test),
    Rollback(testing::S3TestCleanup, Code),
}

struct Owner {
    target: Target,
    runtime: Arc<HostRuntime>,
    close: CloseGate<testing::S3TestError, testing::Verification>,
    closed: AtomicBool,
}

impl Owner {
    fn begin(&self) -> Result<CloseWait<testing::S3TestError, testing::Verification>, HostError> {
        let target = self.target.clone();

        self.close.begin(&self.runtime, async move {
            match target {
                Target::Ready(fixture) => fixture.close().await,
                Target::Rollback(cleanup, _) => cleanup
                    .close()
                    .await
                    .map(|()| testing::Verification::default()),
            }
        })
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        // The last Python reference may own the last runtime reference too.
        let _cleanup = self.begin();
    }
}

#[pyclass(frozen, module = "mikrio.testing")]
struct S3TestCleanup(ProcessBound<Owner>);

impl S3TestCleanup {
    fn new(target: Target, runtime: Arc<HostRuntime>) -> Self {
        Self(ProcessBound::new(Owner {
            target,
            runtime,
            close: CloseGate::default(),
            closed: AtomicBool::new(false),
        }))
    }

    fn owner(&self) -> PyResult<&Owner> {
        self.0.get().map_err(|error| host_error(&error))
    }

    fn fixture(&self, py: Python<'_>) -> PyResult<&S3Test> {
        match &self.owner()?.target {
            Target::Ready(fixture) => Ok(fixture),
            Target::Rollback(..) => Err(failure(py, Code::InvalidState, false)),
        }
    }
}

#[pymethods]
impl S3TestCleanup {
    fn check_process(&self) -> PyResult<()> {
        self.owner().map(|_| ())
    }

    #[getter]
    fn closed(&self) -> PyResult<bool> {
        Ok(self.owner()?.closed.load(Ordering::Relaxed))
    }

    #[getter]
    fn fixture_id(&self, py: Python<'_>) -> PyResult<String> {
        Ok(self.fixture(py)?.fixture_id().to_owned())
    }

    #[getter]
    fn connection(&self, py: Python<'_>) -> PyResult<S3Connection> {
        Ok(self.fixture(py)?.connection().into())
    }

    fn arm(&self, py: Python<'_>, rule: &Bound<'_, PyAny>) -> PyResult<()> {
        let fixture = self.fixture(py)?;

        let value = values::input(rule).ok_or_else(|| failure(py, Code::InvalidScenario, false))?;

        let rule = Rule::from_value(&value).map_err(|error| failure(py, error.code(), false))?;

        fixture.arm(rule).map_err(|error| control_error(py, &error))
    }

    fn events(&self, py: Python<'_>, options: &Bound<'_, PyDict>) -> PyResult<EventPage> {
        let fixture = self.fixture(py)?;

        let filter =
            values::filter(options).ok_or_else(|| failure(py, Code::InvalidRequest, false))?;

        fixture
            .events(&filter)
            .map(EventPage::from)
            .map_err(|error| control_error(py, &error))
    }

    fn verify(&self, py: Python<'_>) -> PyResult<Verification> {
        let result = self
            .fixture(py)?
            .verify()
            .map_err(|error| control_error(py, &error))?;

        Ok(Verification {
            rules: counts(result.rules()),
            closed: false,
        })
    }

    fn close(slf: &Bound<'_, Self>) -> PyResult<Verification> {
        let py = slf.py();
        let owner = slf.get().owner()?;

        let setup = match owner.target {
            Target::Ready(_) => None,
            Target::Rollback(_, code) => Some(code),
        };

        let mut interrupt = None;

        let result = owner
            .begin()
            .and_then(|pending| settle(py, &mut interrupt, |interval| pending.wait(interval)));

        let Ok(Ok(outcome)) = result.as_deref() else {
            let error = project(py, Code::CleanupFailed, false, None, setup, Some(slf));
            return interrupted(py, interrupt, Err(error));
        };

        // A signal can supersede the result, and a retry can run directly on
        // this handle. Record confirmation before returning to either caller.
        let closed = match outcome {
            Ok(_) => true,
            Err(error) => error.closed(),
        };

        if closed {
            owner.closed.store(true, Ordering::Relaxed);
        }

        let result = match outcome {
            Ok(verification) => match setup {
                Some(code) => Err(failure(py, code, true)),
                None => Ok(Verification {
                    rules: counts(verification.rules()),
                    closed: true,
                }),
            },
            Err(error) => Err(project(
                py,
                error.code(),
                closed,
                Some(error),
                setup,
                (!closed).then_some(slf),
            )),
        };

        interrupted(py, interrupt, result)
    }
}

// A Pending normally aborts its caller future on drop. Retain the waiter and
// runtime through delivery so an interrupt can close an undelivered fixture,
// including when no other Python object has a runtime reference.
fn settle<T: Send>(
    py: Python<'_>,
    interrupt: &mut Option<PyErr>,
    mut wait: impl FnMut(Duration) -> Result<Option<T>, HostError> + Send,
) -> Result<T, HostError> {
    loop {
        let result = py.detach(|| wait(POLL_INTERVAL))?;

        if let Err(signal) = py.check_signals() {
            interrupt.get_or_insert(signal);
        }

        check_process()?;

        if let Some(value) = result {
            return Ok(value);
        }
    }
}

fn interrupted<T>(py: Python<'_>, interrupt: Option<PyErr>, outcome: PyResult<T>) -> PyResult<T> {
    let Some(signal) = interrupt else {
        return outcome;
    };

    if let Err(error) = outcome {
        chain_cleanup_error(py, &signal, error);
    }

    Err(signal)
}

#[pyfunction]
fn start_s3_test<'py>(
    py: Python<'py>,
    scenario: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, S3TestCleanup>> {
    check_process().map_err(|error| host_error(&error))?;

    let value = values::input(scenario).ok_or_else(|| failure(py, Code::InvalidScenario, true))?;

    let scenario = Scenario::from_value(&value).map_err(|error| control_error(py, &error))?;

    let runtime = py
        .detach(HostRuntime::shared)
        .map_err(|_| failure(py, Code::OpenFailed, true))?;

    let mut pending = runtime
        .submit(S3Test::builder().scenario(scenario).start())
        .map_err(|_| failure(py, Code::OpenFailed, true))?;

    let mut interrupt = None;

    let result = settle(py, &mut interrupt, |interval| pending.wait(interval))
        .map_err(|_| failure(py, Code::OpenFailed, true))?;

    let fixture = match result {
        Ok(fixture) => fixture,
        Err(error) => {
            let Some((cleanup, setup)) = error.cleanup().zip(error.open_error()) else {
                return interrupted(py, interrupt, Err(control_error(py, &error)));
            };

            let target = Target::Rollback(cleanup.clone(), setup);
            let retry = Bound::new(py, S3TestCleanup::new(target, runtime))?;

            let error = project(
                py,
                error.code(),
                false,
                Some(&error),
                Some(setup),
                Some(&retry),
            );

            return interrupted(py, interrupt, Err(error));
        }
    };

    let handle = Bound::new(py, S3TestCleanup::new(Target::Ready(fixture), runtime))?;

    if let Some(signal) = interrupt {
        if let Err(error) = S3TestCleanup::close(&handle) {
            chain_cleanup_error(py, &signal, error);
        }

        return Err(signal);
    }

    Ok(handle)
}

fn failure(py: Python<'_>, code: Code, closed: bool) -> PyErr {
    project(py, code, closed, None, None, None)
}

fn control_error(py: Python<'_>, error: &testing::S3TestError) -> PyErr {
    project(py, error.code(), error.closed(), Some(error), None, None)
}

fn project(
    py: Python<'_>,
    code: Code,
    closed: bool,
    cause: Option<&testing::S3TestError>,
    setup: Option<Code>,
    cleanup: Option<&Bound<'_, S3TestCleanup>>,
) -> PyErr {
    let error = S3TestError::new_err(code.as_str());
    let value = error.value(py);

    let verification = cause.and_then(testing::S3TestError::verification_error);

    let attributes = (|| -> PyResult<()> {
        value.setattr("code", code.as_str())?;
        value.setattr("closed", closed)?;
        value.setattr("oldest", cause.and_then(testing::S3TestError::oldest))?;
        value.setattr("in_flight", cause.and_then(testing::S3TestError::in_flight))?;

        value.setattr(
            "rules",
            cause.and_then(testing::S3TestError::rules).map(counts),
        )?;

        value.setattr("open_error", setup.map(Code::as_str))?;
        value.setattr("verification_error", verification.map(Code::as_str))?;
        value.setattr("cleanup", cleanup)
    })();

    attributes.err().unwrap_or(error)
}

#[pyfunction]
fn chain_s3_cleanup(
    py: Python<'_>,
    primary: Bound<'_, PyBaseException>,
    cleanup: Bound<'_, PyBaseException>,
) {
    let primary = PyErr::from_value(primary.into_any());
    chain_cleanup_error(py, &primary, PyErr::from_value(cleanup.into_any()));
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    values::register(module)?;
    module.add_class::<S3TestCleanup>()?;
    module.add("S3TestError", module.py().get_type::<S3TestError>())?;
    module.add_function(wrap_pyfunction!(start_s3_test, module)?)?;
    module.add_function(wrap_pyfunction!(chain_s3_cleanup, module)?)
}
