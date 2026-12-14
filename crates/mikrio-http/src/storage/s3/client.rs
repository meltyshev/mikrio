//! In-process SDK transport. Object responses keep their original read cursor.

use std::io;
use std::sync::{Arc, Mutex};

use mikrio_core::access::Bootstrap;
use mikrio_core::body::ReadBody;
use mikrio_core::s3::S3Connection;
use tracing::instrument::WithSubscriber;

use super::Backend;

/// A single client-local signing authority. No socket is created.
pub struct Client {
    offline: bool,
    endpoint: String,
    bootstrap: Arc<Bootstrap>,
    service: s3s::service::S3Service,
}

/// A wire envelope with either bounded protocol bytes or an owned object cursor.
pub struct Response {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub bytes: Vec<u8>,
    pub body: Option<(ReadBody, u64)>,
}

// Response extensions can be cloned, but only one receiver can take the cursor.
pub(super) type Cursor = Arc<Mutex<Option<(ReadBody, u64)>>>;

impl Client {
    /// # Errors
    /// Reports entropy failure or an invalid signing region.
    pub fn new(connection: S3Connection) -> io::Result<Self> {
        let bootstrap = Arc::new(
            Bootstrap::generate().map_err(|_| io::Error::other("signing identity unavailable"))?,
        );

        let host = format!(
            "{}.invalid",
            bootstrap
                .access_key_id()
                .replace('_', "-")
                .to_ascii_lowercase()
        );

        let offline = connection.offline();

        let service = Backend {
            connection,
            embedded: true,
        }
        .service(Arc::clone(&bootstrap), host.clone())?;

        Ok(Self {
            offline,
            endpoint: format!("https://{host}"),
            bootstrap,
            service,
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[must_use]
    pub fn access_key_id(&self) -> &str {
        self.bootstrap.access_key_id()
    }

    #[must_use]
    pub fn secret_access_key(&self) -> &str {
        self.bootstrap.secret().expose()
    }

    /// Send a signed SDK request through the in-process service.
    ///
    /// # Errors
    /// Rejects invalid destinations, unsupported envelopes or source failures.
    pub async fn send(
        &self,
        method: &str,
        url: &str,
        headers: Vec<(String, String)>,
        body: impl tokio::io::AsyncRead + Send + Unpin + 'static,
    ) -> io::Result<Response> {
        let body = s3s::Body::http_body_unsync(RequestBody(body));

        self.request(method, url, headers, body)
            .with_subscriber(tracing::subscriber::NoSubscriber::default())
            .await
    }

    async fn request(
        &self,
        method: &str,
        url: &str,
        headers: Vec<(String, String)>,
        body: s3s::Body,
    ) -> io::Result<Response> {
        let invalid = || io::Error::new(io::ErrorKind::InvalidInput, "invalid embedded S3 request");
        let failed = || io::Error::other("embedded S3 request failed");

        if headers.len() > 100
            || url.len() > 8192
            || !matches!(method, "GET" | "HEAD" | "PUT" | "POST" | "DELETE")
        {
            return Err(invalid());
        }

        let path = url
            .strip_prefix(&self.endpoint)
            .filter(|path| path.starts_with('/'))
            .ok_or_else(invalid)?;

        let mut builder = http::Request::builder().method(method).uri(path);
        let mut remaining = 8192_usize;

        for (name, value) in headers {
            remaining = remaining
                .checked_sub(name.len() + value.len())
                .ok_or_else(invalid)?;

            builder = builder.header(name, value);
        }

        let mut request = builder.body(body).map_err(|_| invalid())?;
        let host = self.endpoint.trim_start_matches("https://");

        if !request.headers().contains_key("host") {
            request
                .headers_mut()
                .insert("host", host.parse().map_err(|_| invalid())?);
        }

        let request_id = crate::identify(&mut request).map_err(|_| failed())?;

        let mut response = match crate::ambiguous(&request, request_id) {
            Some(response) => response,
            None => crate::dispatch(&self.service, request)
                .await
                .map_err(|_| failed())?,
        };

        crate::set_offline_header(&mut response, self.offline);

        let body = response
            .extensions_mut()
            .remove::<Cursor>()
            .map(|cursor| {
                cursor
                    .lock()
                    .map_err(|_| failed())?
                    .take()
                    .ok_or_else(failed)
            })
            .transpose()?;

        let bytes = if method == "HEAD" || body.is_some() {
            Vec::new()
        } else {
            response
                .body_mut()
                .store_all_limited(8 << 20)
                .await
                .map_err(|_| failed())?
                .to_vec()
        };

        let headers = response
            .headers()
            .iter()
            .map(|(name, value)| {
                Ok((
                    name.to_string(),
                    std::str::from_utf8(value.as_bytes())
                        .map_err(|_| failed())?
                        .to_owned(),
                ))
            })
            .collect::<io::Result<_>>()?;

        Ok(Response {
            status: response.status().as_u16(),
            headers,
            bytes,
            body,
        })
    }
}

struct RequestBody<R>(R);

impl<R: tokio::io::AsyncRead + Unpin> hyper::body::Body for RequestBody<R> {
    type Data = hyper::body::Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<io::Result<hyper::body::Frame<Self::Data>>>> {
        let mut bytes = vec![0; 64 * 1024];
        let mut buffer = tokio::io::ReadBuf::new(&mut bytes);
        std::task::ready!(std::pin::Pin::new(&mut self.0).poll_read(cx, &mut buffer))?;
        let length = buffer.filled().len();
        bytes.truncate(length);

        std::task::Poll::Ready((length > 0).then(|| Ok(hyper::body::Frame::data(bytes.into()))))
    }
}
