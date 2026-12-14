//! Do not release the last frame until the source, including trailers, has
//! terminated and the exact declared length and digests have been checked.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{Context, Poll, ready};

use aws_sdk_s3::primitives::ByteStream;
use bytes::Bytes;
use http_body::{Body, Frame, SizeHint};
use tokio::io::{AsyncRead, ReadBuf};

use super::{Error, ExpectedDigests};
use crate::connection::objects::CHUNK_BYTES;
use crate::integrity::{PayloadVerifier, PutIntegrity};
use crate::object::ByteLength;
use crate::{OperationError, OperationFailure};

type Terminal = Box<dyn FnOnce() -> io::Result<ExpectedDigests> + Send>;

pub(in crate::connection::s3) struct Upload {
    reader: Pin<Box<dyn AsyncRead + Send>>,
    verifier: PayloadVerifier,
    terminal: Terminal,
    remaining: u64,
    buffer: Vec<u8>,
}

impl Upload {
    pub(in crate::connection::s3) fn new(
        reader: impl AsyncRead + Send + 'static,
        length: Option<ByteLength>,
        integrity: &PutIntegrity,
        terminal: impl FnOnce() -> io::Result<ExpectedDigests> + Send + 'static,
    ) -> Result<Self, Error> {
        let length = length.ok_or(Error::Unsupported)?.get();

        Ok(Self {
            reader: Box::pin(reader),
            verifier: integrity
                .verifier(Some(length))
                .map_err(OperationError::from)?,
            terminal: Box::new(terminal),
            remaining: length,
            buffer: Vec::new(),
        })
    }

    pub(in crate::connection::s3) async fn stream(
        self,
        failure: Arc<OnceLock<OperationFailure>>,
    ) -> Result<ByteStream, Error> {
        let mut body = Source {
            upload: Mutex::new(Some(self)),
            failure,
        };

        if body.size_hint().exact() == Some(0) {
            std::future::poll_fn(|cx| body.next(cx)).await?;
            return Ok(ByteStream::from_static(&[]));
        }

        Ok(ByteStream::from_body_1_x(body))
    }
}

struct Source {
    // Smithy requires Sync. Only exclusive Body polls touch the source.
    upload: Mutex<Option<Upload>>,
    failure: Arc<OnceLock<OperationFailure>>,
}

impl Source {
    fn next(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Bytes>, OperationError>> {
        let state = self
            .upload
            .get_mut()
            .map_err(|_| OperationError::new(OperationFailure::IoError))?;

        let Some(upload) = state.as_mut() else {
            return Poll::Ready(Ok(None));
        };

        if upload.remaining > 0 {
            let limit = CHUNK_BYTES.min(usize::try_from(upload.remaining).unwrap_or(usize::MAX));
            upload.buffer.resize(limit, 0);
            let mut buffer = ReadBuf::new(&mut upload.buffer);

            ready!(upload.reader.as_mut().poll_read(cx, &mut buffer))
                .map_err(|error| OperationError::caused(OperationFailure::BodyReadFailed, error))?;

            let length = buffer.filled().len();

            if length == 0 {
                return Poll::Ready(Err(OperationError::new(OperationFailure::IncompleteBody)));
            }

            upload.verifier.update(buffer.filled())?;
            upload.buffer.truncate(length);
            upload.remaining -= u64::try_from(length).map_err(io::Error::other)?;

            if upload.remaining > 0 {
                return Poll::Ready(Ok(Some(Bytes::from(std::mem::take(&mut upload.buffer)))));
            }
        }

        let mut last = [0];
        let mut probe = ReadBuf::new(&mut last);

        ready!(upload.reader.as_mut().poll_read(cx, &mut probe))
            .map_err(|error| OperationError::caused(OperationFailure::BodyReadFailed, error))?;

        if !probe.filled().is_empty() {
            return Poll::Ready(Err(OperationError::new(OperationFailure::IncompleteBody)));
        }

        let upload = state
            .take()
            .ok_or_else(|| OperationError::new(OperationFailure::IoError))?;

        let trailers = (upload.terminal)()
            .map_err(|error| OperationError::caused(OperationFailure::BodyReadFailed, error))?;

        upload.verifier.finish(trailers)?;
        Poll::Ready(Ok(Some(Bytes::from(upload.buffer))))
    }
}

impl Body for Source {
    type Data = Bytes;
    type Error = OperationError;

    fn size_hint(&self) -> SizeHint {
        let Ok(state) = self.upload.lock() else {
            return SizeHint::default();
        };

        SizeHint::with_exact(state.as_ref().map_or(0, |upload| {
            // The final frame is withheld while checking EOF and trailers.
            if upload.remaining == 0 {
                u64::try_from(upload.buffer.len()).unwrap_or(u64::MAX)
            } else {
                upload.remaining
            }
        }))
    }

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, OperationError>>> {
        match ready!(self.next(cx)) {
            Ok(bytes) => Poll::Ready(bytes.map(|bytes| Ok(Frame::data(bytes)))),
            Err(error) => {
                let _recorded = self.failure.set(error.failure());
                Poll::Ready(Some(Err(error)))
            }
        }
    }
}
