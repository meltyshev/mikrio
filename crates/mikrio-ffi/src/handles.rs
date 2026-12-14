//! Safe ownership of native operations behind foreign wrappers.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use mikrio::{MutationOutcome, PutObjectOutput, Store};
use mikrio_embed::upload::Upload;
use mikrio_embed::{CloseGate, HostRuntime, Pending, ProcessBound};

use crate::error::Error;

const POLL_INTERVAL: Duration = Duration::from_millis(100);

pub(crate) struct Connection {
    pub runtime: Arc<HostRuntime>,
    pub store: Store,
    pub close: CloseGate,
    pub diagnostics: mikrio::embedding::Diagnostics,
    pub registered: Arc<AtomicBool>,
    // Close publishes revocation with Release; the observer checks it with
    // Acquire before taking another event. An in-flight callback drains separately.
    pub diagnostic_closed: Arc<AtomicBool>,
}

pub(crate) struct StoreHandle(pub ProcessBound<Connection>);

pub(crate) struct ServerHandle(pub ProcessBound<Listener>);

pub(crate) struct Listener {
    pub runtime: Arc<HostRuntime>,
    pub server: mikrio::Server,
    pub close: CloseGate,
}

impl Listener {
    pub(crate) fn close(&self) -> Result<(), Error> {
        let server = self.server.clone();

        let wait = self
            .close
            .begin(&self.runtime, async move { server.close().await })?;

        wait_close(&wait)
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        let server = self.server.clone();

        let _cleanup = self
            .close
            .begin(&self.runtime, async move { server.close().await });
    }
}

pub(crate) fn wait_close(wait: &mikrio_embed::CloseWait) -> Result<(), Error> {
    loop {
        let Some(outcome) = wait.wait(POLL_INTERVAL)? else {
            continue;
        };

        return match outcome.as_ref() {
            Ok(Ok(())) => Ok(()),
            Ok(Err(error)) => Err(Error::from(error)),
            Err(error) => Err(Error::from(error)),
        };
    }
}

impl Connection {
    pub(crate) fn close(&self) -> Result<(), Error> {
        self.diagnostic_closed.store(true, Ordering::Release);
        let store = self.store.clone();

        let wait = self
            .close
            .begin(&self.runtime, async move { store.close().await })?;

        wait_close(&wait)
    }

    pub(crate) fn call<T, F>(&self, operation: impl FnOnce(Store) -> F) -> Result<T, Error>
    where
        F: Future<Output = Result<T, mikrio::StorageError>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self.runtime.submit(operation(self.store.clone()))?;
        wait(pending)?.map_err(Error::from)
    }

    pub(crate) fn mutate<T, F>(&self, operation: impl FnOnce(Store) -> F) -> Result<T, Error>
    where
        F: Future<Output = Result<T, mikrio::StorageError>> + Send + 'static,
        T: Send + 'static,
    {
        let pending = self.runtime.submit(operation(self.store.clone()))?;

        // Once admitted, a lost host result cannot prove whether publication ran.
        // Preserve the inner native result and its authoritative mutation outcome.
        wait(pending)
            .map_err(|error| error.mutation(MutationOutcome::Unknown))?
            .map_err(Error::from)
    }
}

impl Drop for Connection {
    fn drop(&mut self) {
        self.diagnostic_closed.store(true, Ordering::Release);

        // The close task retains the runtime and connection through native
        // settlement. Foreign release never waits for or frees active I/O.
        let store = self.store.clone();

        let _cleanup = self
            .close
            .begin(&self.runtime, async move { store.close().await });
    }
}

pub(crate) fn wait<T>(mut pending: Pending<T>) -> Result<T, Error> {
    loop {
        if let Some(result) = pending.wait(POLL_INTERVAL)? {
            return Ok(result);
        }
    }
}

pub(crate) fn transfer<F>(runtime: &HostRuntime, future: F) -> Result<F::Output, Error>
where
    F: Future + Send,
    F::Output: Send,
{
    let mut future = std::pin::pin!(future);

    loop {
        if let Some(result) = runtime.wait_transfer(future.as_mut(), POLL_INTERVAL)? {
            return Ok(result);
        }
    }
}

pub(crate) struct WriterHandle(pub ProcessBound<Writer>);

#[derive(Clone, Copy, PartialEq, Eq)]
enum WriterKind {
    Object,
    Part,
    Enqueue,
}

enum Written {
    Delivery(Box<mikrio::Delivery>),
    Object(PutObjectOutput),
    Part(mikrio::UploadPartOutput),
}

pub(crate) struct Writer {
    kind: WriterKind,
    runtime: Arc<HostRuntime>,
    upload: Option<Upload>,
    pending: Option<Pending<Result<Written, mikrio::StorageError>>>,
    failure: Option<Error>,
    outcome: Option<MutationOutcome>,
}

impl Writer {
    pub(crate) fn begin(
        runtime: &Arc<HostRuntime>,
        upload: Upload,
        operation: impl Future<Output = Result<PutObjectOutput, mikrio::StorageError>> + Send + 'static,
    ) -> Result<Self, Error> {
        Self::start(runtime, upload, WriterKind::Object, async move {
            operation.await.map(Written::Object)
        })
    }

    pub(crate) fn begin_part(
        runtime: &Arc<HostRuntime>,
        upload: Upload,
        operation: impl Future<Output = Result<mikrio::UploadPartOutput, mikrio::StorageError>>
        + Send
        + 'static,
    ) -> Result<Self, Error> {
        Self::start(runtime, upload, WriterKind::Part, async move {
            operation.await.map(Written::Part)
        })
    }

    pub(crate) fn begin_enqueue(
        runtime: &Arc<HostRuntime>,
        upload: Upload,
        operation: impl Future<Output = Result<mikrio::Delivery, mikrio::StorageError>> + Send + 'static,
    ) -> Result<Self, Error> {
        Self::start(runtime, upload, WriterKind::Enqueue, async move {
            operation.await.map(Box::new).map(Written::Delivery)
        })
    }

    fn start(
        runtime: &Arc<HostRuntime>,
        upload: Upload,
        kind: WriterKind,
        operation: impl Future<Output = Result<Written, mikrio::StorageError>> + Send + 'static,
    ) -> Result<Self, Error> {
        let pending = runtime
            .submit(operation)
            .map_err(|error| Error::from(error).mutation(MutationOutcome::NotCommitted))?;

        Ok(Self {
            kind,
            runtime: Arc::clone(runtime),
            upload: Some(upload),
            pending: Some(pending),
            failure: None,
            outcome: None,
        })
    }

    pub(crate) fn write(&mut self, bytes: &[u8]) -> Result<(), Error> {
        if self.upload.is_none() {
            return Err(self.ended());
        }

        for chunk in bytes.chunks(mikrio_embed::chunks::CHUNK_BYTES) {
            let upload = self
                .upload
                .as_mut()
                .ok_or_else(|| Error::new("BodyClosed", "upload writer is terminal"))?;

            let request = match transfer(&self.runtime, upload.next()) {
                Ok(request) => request,
                Err(error) => return Err(self.transfer_failed(error)),
            };

            let Some(request) = request else {
                return self.result().map(|_| ());
            };

            if request.write(chunk).is_err() {
                return self.result().map(|_| ());
            }
        }

        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<PutObjectOutput, Error> {
        if self.kind != WriterKind::Object {
            return Err(Error::invalid("part writer requires writer_finish_part")
                .mutation(self.outcome.unwrap_or(MutationOutcome::NotCommitted)));
        }

        match self.finish_value()? {
            Written::Object(value) => Ok(value),
            Written::Part(_) | Written::Delivery(_) => {
                Err(Error::new("IoError", "writer result kind mismatch")
                    .mutation(MutationOutcome::Committed))
            }
        }
    }

    pub(crate) fn finish_part(&mut self) -> Result<mikrio::UploadPartOutput, Error> {
        if self.kind != WriterKind::Part {
            return Err(Error::invalid("object writer requires writer_finish")
                .mutation(self.outcome.unwrap_or(MutationOutcome::NotCommitted)));
        }

        match self.finish_value()? {
            Written::Part(value) => Ok(value),
            Written::Object(_) | Written::Delivery(_) => {
                Err(Error::new("IoError", "writer result kind mismatch")
                    .mutation(MutationOutcome::Committed))
            }
        }
    }

    pub(crate) fn finish_enqueue(&mut self) -> Result<Box<mikrio::Delivery>, Error> {
        match self.finish_value()? {
            Written::Delivery(value) => Ok(value),
            Written::Object(_) | Written::Part(_) => {
                Err(Error::new("IoError", "writer result kind mismatch")
                    .mutation(MutationOutcome::Committed))
            }
        }
    }

    pub(crate) fn abort(&mut self) -> Result<(), Error> {
        if self.pending.is_none() {
            return Err(self.ended());
        }

        // Closing demand fails the source. Await the actual operation result;
        // release alone drops Pending and requests cancellation without EOF.
        self.upload.take();

        match self.result() {
            Err(error) if error.outcome == Some(MutationOutcome::NotCommitted) => Ok(()),
            Err(error) => Err(error),
            Ok(_) => Err(
                Error::new("IoError", "aborted upload unexpectedly committed")
                    .mutation(MutationOutcome::Committed),
            ),
        }
    }

    fn finish_value(&mut self) -> Result<Written, Error> {
        let Some(upload) = self.upload.as_mut() else {
            return Err(self.ended());
        };

        let request = match transfer(&self.runtime, upload.next()) {
            Ok(request) => request,
            Err(error) => return Err(self.transfer_failed(error)),
        };

        if let Some(request) = request {
            request.finish();
        }

        self.result()
    }

    fn ended(&self) -> Error {
        self.failure.clone().unwrap_or_else(|| {
            let mut error = Error::new("BodyClosed", "upload writer is terminal");
            error.outcome = self.outcome;

            error
        })
    }

    fn result(&mut self) -> Result<Written, Error> {
        self.upload.take();

        let Some(pending) = self.pending.take() else {
            return Err(self.ended());
        };

        let result = wait(pending)
            .map_err(|error| error.mutation(MutationOutcome::Unknown))
            .and_then(|result| result.map_err(Error::from));

        if let Err(error) = &result {
            self.failure = Some(error.clone());
            self.outcome = error.outcome;
        } else {
            self.outcome = Some(MutationOutcome::Committed);
        }

        result
    }

    fn transfer_failed(&mut self, mut primary: Error) -> Error {
        // A failed waiter cannot make this cursor reusable. Revoke its producer
        // and join the actual PUT before assigning mutation context.
        self.upload.take();

        match self.result() {
            Ok(_) => primary.outcome = Some(MutationOutcome::Committed),
            Err(settlement) => {
                primary.outcome = settlement.outcome.or(Some(MutationOutcome::Unknown));
                primary.cause = Some(settlement.message);
            }
        }

        self.failure = Some(primary.clone());
        self.outcome = primary.outcome;

        primary
    }
}

pub(crate) struct BodyHandle(pub ProcessBound<Body>);

pub(crate) struct Body {
    pub runtime: Arc<HostRuntime>,
    pub body: mikrio_embed::body::Body,
}

impl Drop for Body {
    fn drop(&mut self) {
        let body = self.body.clone();
        let close = CloseGate::default();

        // Keep the executor alive through cleanup even if this was its last
        // foreign wrapper. No per-chunk task or ordinary admission is needed.
        let _cleanup = close.begin(&self.runtime, async move { body.close().await });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failed_transfer_joins_real_put_before_making_the_writer_terminal() -> Result<(), String> {
        crate::test_store::run("transfer", |owner| {
            let store = owner.store.clone();

            wait(
                owner
                    .runtime
                    .submit(async move {
                        store
                            .create_bucket(
                                mikrio::CreateBucketInput::builder("attachments").build()?,
                            )
                            .await
                    })
                    .expect("bucket admission"),
            )
            .expect("bucket delivery")
            .expect("bucket creation");

            let (upload, source) = Upload::channel();

            let input = mikrio::PutObjectInput::builder("attachments", "owned", source)
                .build()
                .expect("valid upload");

            let store = owner.store.clone();

            let mut writer = Writer::begin(&owner.runtime, upload, async move {
                store.put_object(input).await
            })
            .expect("writer admission");

            writer.write(b"prefix").expect("real source consumption");

            let failure =
                writer.transfer_failed(Error::new("IoError", "controlled transfer failure"));

            assert_eq!(failure.outcome, Some(MutationOutcome::NotCommitted));
            assert!(failure.cause.is_some());
            assert!(writer.pending.is_none() && writer.upload.is_none());

            assert_eq!(
                writer.write(b"late").expect_err("terminal writer").message,
                failure.message
            );

            let store = owner.store.clone();

            let selected = wait(
                owner
                    .runtime
                    .submit(async move {
                        store
                            .head_object(
                                mikrio::HeadObjectInput::builder("attachments", "owned").build()?,
                            )
                            .await
                    })
                    .expect("read admission"),
            )
            .expect("read delivery");

            assert_eq!(
                selected.expect_err("failed producer cannot publish").code(),
                mikrio::ErrorCode::NoSuchKey
            );
        })
    }
}
