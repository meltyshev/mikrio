//! Evidence for a selected write. Only multipart control documents can stream.

use std::future::poll_fn;
use std::pin::Pin;
use std::task::{Context, Poll};

use http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};
use hyper::body::{Body, Bytes, Frame};

pub(super) const LIMIT: usize = 64 * 1024;

pub(super) enum Success {
    Empty,
    Xml(Vec<u8>),
}

impl Success {
    // The codec adds a declaration and possibly progress whitespace. Keep
    // the exact document for comparison, including the generated upload ID
    // or final checksum, without exposing those values in the journal.
    pub(super) fn xml(output: &impl s3s::xml::Serialize) -> Option<Self> {
        let mut bytes = vec![0; LIMIT];
        let mut remaining = bytes.as_mut_slice();

        output
            .serialize(&mut s3s::xml::Serializer::new(&mut remaining))
            .ok()?;

        let written = LIMIT - remaining.len();
        bytes.truncate(written);
        Some(Self::Xml(bytes))
    }
}

pub(super) struct Control {
    pub(super) bytes: Bytes,
    trailers: Option<http::HeaderMap>,
}

impl Control {
    pub(super) async fn read(body: &mut s3s::Body, xml: bool) -> Option<Self> {
        if let Some(bytes) = body.bytes() {
            return (bytes.len() <= LIMIT).then_some(Self {
                bytes,
                trailers: None,
            });
        }

        // PUT and UploadPart must already have a buffered, empty body.
        if !xml {
            return None;
        }

        let mut bytes = Vec::new();
        let mut trailers = None;
        let mut remaining = LIMIT;

        while let Some(frame) = poll_fn(|cx| Pin::new(&mut *body).poll_frame(cx)).await {
            if trailers.is_some() {
                return None;
            }

            let frame = frame.ok()?;

            if let Some(data) = frame.data_ref() {
                remaining = remaining.checked_sub(data.len())?;
                bytes.extend_from_slice(data);
            } else {
                let headers = frame.into_trailers().ok()?;

                for (name, value) in &headers {
                    remaining = remaining.checked_sub(name.as_str().len())?;
                    remaining = remaining.checked_sub(value.len())?;
                }

                trailers = Some(headers);
            }
        }

        Some(Self {
            bytes: bytes.into(),
            trailers,
        })
    }

    pub(super) fn confirms(
        &self,
        response: &s3s::HttpResponse,
        id: &str,
        success: &Success,
        root: Option<&str>,
    ) -> bool {
        let headers = response.headers();
        let mut lengths = headers.get_all(CONTENT_LENGTH).iter();
        let mut encodings = headers.get_all(TRANSFER_ENCODING).iter();

        if response.status() != http::StatusCode::OK
            || !headers.get_all("x-amz-request-id").iter().eq([id])
        {
            return false;
        }

        // The final headers of a deferred result cannot redefine the
        // framing or request identity already supplied by the service.
        if let Some(trailers) = &self.trailers
            && (trailers.contains_key(CONTENT_LENGTH)
                || trailers.contains_key(TRANSFER_ENCODING)
                || trailers.contains_key("x-amz-request-id"))
        {
            return false;
        }

        if let Some(length) = lengths.next()
            && (length != self.bytes.len().to_string().as_str()
                || lengths.next().is_some()
                || headers.contains_key(TRANSFER_ENCODING))
        {
            return false;
        }

        match (success, root) {
            (Success::Empty, None) => self.bytes.is_empty() && encodings.next().is_none(),
            (Success::Xml(expected), Some(root)) => {
                if let Some(encoding) = encodings.next()
                    && (encoding != "chunked" || encodings.next().is_some())
                {
                    return false;
                }

                self.bytes.ends_with(expected) && self.complete_xml(root)
            }
            _ => false,
        }
    }

    fn complete_xml(&self, root: &str) -> bool {
        let mut decoder = s3s::xml::Deserializer::new_strict(&self.bytes);

        let document = decoder.named_element(root, |decoder| {
            decoder.for_each_element(|decoder, _| decoder.text(|_| Ok(())))
        });

        document.is_ok() && decoder.expect_eof().is_ok()
    }
}

impl Body for Control {
    type Data = Bytes;
    type Error = std::convert::Infallible;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        _: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        if !self.bytes.is_empty() {
            return Poll::Ready(Some(Ok(Frame::data(std::mem::take(&mut self.bytes)))));
        }

        Poll::Ready(
            self.trailers
                .take()
                .map(|headers| Ok(Frame::trailers(headers))),
        )
    }
}
