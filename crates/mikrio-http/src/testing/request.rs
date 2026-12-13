//! One service guard owns settlement. Extensions carry only the shared facts.

use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures_util::future::select;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use mikrio_core::object::{BucketName, DeleteObjectResult, DeleteObjectsError, ObjectKey};
use mikrio_core::{MutationOutcome, OperationError};
use s3s::{S3Error, S3ErrorCode};

use super::response::{self, Success};
use super::{Action, CAPACITY, Controller, Delivery, Effect, Entry, Event, Failure, Outcome, Rule};

pub(crate) struct Guard {
    record: Record,
    started: Instant,
    delivery: Delivery,
}

#[derive(Clone)]
pub(crate) struct Record {
    controller: Controller,
    facts: Arc<Mutex<Facts>>,
}

#[derive(Default)]
struct Facts {
    request_id: Option<String>,
    operation: String,
    bucket: Option<BucketName>,
    key: Option<ObjectKey>,
    part_number: Option<u32>,
    eligible: bool,
    attempt: Option<u64>,
    claim: Option<(usize, Action)>,
    effect: Option<Effect>,
    status: Option<u16>,
    error_code: Option<String>,
    outcome: Option<Outcome>,
    success: Option<Success>,
    delay_started: Option<Instant>,
    delay_ms: Option<u64>,
    close_connection: bool,
}

impl Facts {
    fn lose_response(&self) -> bool {
        matches!(self.claim, Some((_, Action::LoseResponse)))
    }

    fn finish_delay(&mut self) {
        if let Some(started) = self.delay_started.take() {
            self.delay_ms = Some(elapsed_ms(started));
        }
    }
}

fn elapsed_ms(started: Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}

impl Rule {
    fn matches(&self, facts: &Facts) -> bool {
        let (Some(bucket), Some(key)) = (&facts.bucket, &facts.key) else {
            return false;
        };

        let key = key.as_str();

        self.operation == facts.operation
            && self.bucket == bucket.as_str()
            && self.key.as_deref().is_none_or(|exact| exact == key)
            && self
                .prefix
                .as_deref()
                .is_none_or(|prefix| key.starts_with(prefix))
            && self
                .part_number
                .is_none_or(|part| Some(u32::from(part)) == facts.part_number)
    }
}

impl Record {
    fn facts(&self) -> MutexGuard<'_, Facts> {
        self.facts.lock().unwrap_or_else(|error| {
            self.controller.state().failed = true;
            error.into_inner()
        })
    }

    pub(crate) fn route(&self, operation: &str, bucket: Option<&str>, key: Option<&str>) {
        let mut facts = self.facts();
        operation.clone_into(&mut facts.operation);
        facts.bucket = bucket.and_then(|name| BucketName::parse(name).ok());
        facts.key = key.and_then(|value| ObjectKey::parse(value).ok());

        if crate::access::mutation(operation) {
            facts.outcome = Some(Outcome::NotCommitted);
        }
    }

    pub(crate) fn mark_eligible(&self) {
        self.facts().eligible = true;
    }

    pub(crate) fn part(
        extensions: &http::Extensions,
        number: Option<mikrio_core::multipart::PartNumber>,
    ) {
        if let Some(record) = extensions.get::<Self>() {
            record.facts().part_number = number.map(mikrio_core::multipart::PartNumber::get);
        }
    }

    fn admit(&self) -> s3s::S3Result<Option<Action>> {
        let mut facts = self.facts();
        let mut state = self.controller.state();

        if state.closing {
            return Err(s3s::s3_error!(ServiceUnavailable));
        }

        state.attempts += 1;
        facts.attempt = Some(state.attempts);

        if facts.eligible
            && let Some((index, registered)) =
                state.rules.iter_mut().enumerate().find(|(_, registered)| {
                    registered.counts.claimed < registered.counts.times
                        && registered.rule.matches(&facts)
                })
        {
            registered.counts.claimed += 1;
            facts.claim = Some((index, registered.rule.action));
        }

        Ok(facts.claim.map(|(_, action)| action))
    }

    pub(crate) async fn dispatch(&self) -> s3s::S3Result<()> {
        // Register for close before admission so a wakeup cannot be lost.
        let closing = self.controller.closing.notified();

        match self.admit()? {
            Some(Action::Fail(failure)) => {
                let error = match failure {
                    Failure::SlowDown => s3s::s3_error!(SlowDown),
                    Failure::InternalError => s3s::s3_error!(InternalError),
                };

                let mut facts = self.facts();
                facts.effect = Some(Effect::Applied);
                facts.error_code = controlled(error.code());
                return Err(error);
            }
            Some(Action::Delay(ms)) => {
                {
                    let mut facts = self.facts();
                    facts.delay_started = Some(Instant::now());
                    facts.effect = Some(Effect::Applied);
                }

                let timer = tokio::time::sleep(Duration::from_millis(u64::from(ms)));
                select(std::pin::pin!(closing), std::pin::pin!(timer)).await;
                self.facts().finish_delay();
            }
            Some(Action::LoseResponse) | None => {}
        }

        let mut facts = self.facts();
        let state = self.controller.state();

        if state.closing {
            return Err(s3s::s3_error!(ServiceUnavailable));
        }

        // Cancellation after dispatch may lose the worker's reply.
        if facts.outcome.is_some() {
            facts.outcome = Some(Outcome::Unknown);
        }

        Ok(())
    }

    pub(crate) fn result<T>(&self, result: &Result<T, OperationError>) {
        let mut facts = self.facts();

        if facts.outcome.is_some() {
            facts.outcome = Some(match result {
                Ok(_) => Outcome::Committed,
                Err(error) => outcome(error),
            });
        }
    }

    pub(crate) fn close_connection(&self) {
        self.facts().close_connection = true;
    }

    pub(crate) fn upload_succeeded(&self) {
        self.facts().success = Some(Success::Empty);
    }

    pub(crate) fn xml_succeeded(&self, output: &impl s3s::xml::Serialize) {
        if self.facts().lose_response() {
            let success = Success::xml(output);
            self.facts().success = success;
        }
    }

    #[cfg(test)]
    pub(crate) async fn before_put_output(&self) -> s3s::S3Result<()> {
        let checkpoint = self.controller.state().put_output.take();

        if let Some(checkpoint) = checkpoint {
            checkpoint.arrived.send(()).unwrap();
            checkpoint.release.await.unwrap()?;
        }

        Ok(())
    }

    pub(crate) fn batch(&self, result: &Result<Vec<DeleteObjectResult>, DeleteObjectsError>) {
        let outcome = match result {
            Ok(items) => aggregate(items.iter().map(|item| {
                if item.failure.is_some() {
                    MutationOutcome::NotCommitted
                } else {
                    MutationOutcome::Committed
                }
            })),
            Err(failure) => match &failure.items {
                Some(items) => aggregate(items.iter().map(|item| item.outcome)),
                None => outcome(&failure.error),
            },
        };

        self.facts().outcome = Some(outcome);
    }

    pub(crate) fn error(&self, error: &S3Error) {
        self.facts().error_code = controlled(error.code());
    }
}

fn outcome(error: &OperationError) -> Outcome {
    match error.outcome() {
        Some(MutationOutcome::Committed) => Outcome::Committed,
        Some(MutationOutcome::NotCommitted) => Outcome::NotCommitted,
        Some(MutationOutcome::Unknown) | None => Outcome::Unknown,
    }
}

fn aggregate(items: impl Iterator<Item = MutationOutcome>) -> Outcome {
    let mut committed = false;
    let mut rejected = false;

    for item in items {
        match item {
            MutationOutcome::Unknown => return Outcome::Unknown,
            MutationOutcome::Committed => committed = true,
            MutationOutcome::NotCommitted => rejected = true,
        }
    }

    match (committed, rejected) {
        (true, true) => Outcome::Partial,
        (true, false) => Outcome::Committed,
        (false, _) => Outcome::NotCommitted,
    }
}

fn controlled(code: &S3ErrorCode) -> Option<String> {
    if matches!(code, S3ErrorCode::Custom(_))
        && !matches!(
            code.as_str(),
            "InvalidPartNumber" | "NoSuchPublicAccessBlockConfiguration"
        )
    {
        return None;
    }

    Some(code.as_str().to_owned())
}

// The codec can serialize an error before returning control to the service.
// Inspect only its buffered error envelope, never a successful object body.
fn error_code(bytes: &[u8]) -> Option<String> {
    let mut decoder = s3s::xml::Deserializer::new_strict(bytes);
    let mut code = None;

    decoder
        .named_element("Error", |decoder| {
            decoder.for_each_element(|decoder, name| {
                decoder.text(|text| {
                    if name == b"Code" {
                        code = S3ErrorCode::from_bytes(text.as_bytes())
                            .as_ref()
                            .and_then(controlled);
                    }

                    Ok(())
                })
            })
        })
        .ok()?;

    decoder.expect_eof().ok()?;
    code
}

impl Guard {
    pub(crate) fn enter<T>(controller: &Controller, request: &mut http::Request<T>) -> Self {
        let started = Instant::now();
        controller.state().in_flight += 1;

        let operation = if request.method() == http::Method::OPTIONS {
            "Options"
        } else {
            "Unknown"
        };

        let record = Record {
            controller: controller.clone(),
            facts: Arc::new(Mutex::new(Facts {
                operation: operation.into(),
                ..Facts::default()
            })),
        };

        request.extensions_mut().insert(record.clone());

        Self {
            record,
            started,
            delivery: Delivery::Aborted,
        }
    }

    pub(crate) fn identify(&self, id: s3s::service::RequestId) {
        self.record.facts().request_id = Some(id.to_string());
    }

    pub(crate) fn missing_response(&self) {
        if self.record.facts().lose_response() {
            self.record.controller.state().failed = true;
        }
    }

    pub(crate) async fn respond(
        mut self,
        response: &mut s3s::HttpResponse,
    ) -> Result<(), s3s::HttpError> {
        let status = response.status();

        let selected = {
            let mut facts = self.record.facts();
            facts.status = Some(status.as_u16());

            if facts.close_connection {
                response.headers_mut().insert(
                    http::header::CONNECTION,
                    http::HeaderValue::from_static("close"),
                );
            }

            facts.lose_response()
        };

        if !status.is_success()
            && let Some(bytes) = response.body().bytes()
            && bytes.len() <= response::LIMIT
            && let Some(code) = error_code(&bytes)
        {
            self.record.facts().error_code = Some(code);
        }

        if selected && !status.is_client_error() && !status.is_server_error() {
            return self.withhold(response).await;
        }

        let remaining = response
            .headers()
            .get(http::header::CONTENT_LENGTH)
            .and_then(|value| value.to_str().ok()?.parse::<u64>().ok());

        let buffered = response.body().bytes();

        if buffered.is_some() || response.body().is_end_stream() {
            // HEAD can advertise the object's length without sending its bytes.
            let actual = buffered.as_ref().map_or(0, Bytes::len);

            if status.is_success()
                && remaining.is_some_and(|length| usize::try_from(length) != Ok(actual))
                && self.record.facts().operation == "GetObject"
            {
                return Ok(());
            }

            self.delivery = Delivery::Response;
            return Ok(());
        }

        if remaining == Some(0) {
            self.delivery = Delivery::Response;
            return Ok(());
        }

        let body = std::mem::take(response.body_mut());

        *response.body_mut() = s3s::Body::http_body(Stream {
            body,
            remaining,
            guard: Some(self),
        });

        Ok(())
    }

    async fn withhold(mut self, response: &mut s3s::HttpResponse) -> Result<(), s3s::HttpError> {
        let root = match self.record.facts().operation.as_str() {
            "CreateMultipartUpload" => Some("InitiateMultipartUploadResult"),
            "CompleteMultipartUpload" => Some("CompleteMultipartUploadResult"),
            _ => None,
        };

        // Polling the codec's frames also drives the monitored completion
        // future. Its worker and conversion evidence is available only at EOF.
        let control = response::Control::read(response.body_mut(), root.is_some()).await;

        if let Some(body) = control {
            if root.is_some()
                && let Some(code) = error_code(&body.bytes)
            {
                self.record.facts().error_code = Some(code);
                self.delivery = Delivery::Response;
                *response.body_mut() = s3s::Body::http_body(body);
                return Ok(());
            }

            if self.confirmed(&body, response, root) {
                self.record.facts().effect = Some(Effect::Applied);
                self.delivery = Delivery::Suppressed;
            }
        }

        if self.delivery != Delivery::Suppressed {
            self.record.controller.state().failed = true;
        }

        // Drop settles the guard before Hyper can write a final head.
        Err(s3s::HttpError::from_std_error(
            "S3 response withheld".into(),
        ))
    }

    fn confirmed(
        &self,
        body: &response::Control,
        response: &s3s::HttpResponse,
        root: Option<&str>,
    ) -> bool {
        let (success, request_id) = {
            let mut facts = self.record.facts();

            if facts.outcome != Some(Outcome::Committed) || facts.error_code.is_some() {
                return false;
            }

            (facts.success.take(), facts.request_id.clone())
        };

        match (success, request_id) {
            (Some(success), Some(id)) => body.confirms(response, &id, &success, root),
            _ => false,
        }
    }
}

impl Drop for Guard {
    fn drop(&mut self) {
        let mut facts = self.record.facts();
        let mut state = self.record.controller.state();

        let attempt = facts.attempt.unwrap_or_else(|| {
            state.attempts += 1;
            state.attempts
        });

        let rule_id = facts.claim.map(|(index, _)| {
            let counts = &mut state.rules[index].counts;

            match facts.effect.get_or_insert(Effect::Missed) {
                Effect::Applied => counts.applied += 1,
                Effect::Missed => counts.missed += 1,
            }

            counts.id.clone()
        });

        state.through += 1;
        state.in_flight -= 1;

        facts.finish_delay();

        let event = Event {
            seq: state.through,
            attempt,
            request_id: facts.request_id.take(),
            operation: std::mem::take(&mut facts.operation),
            part_number: facts.part_number,
            status: facts.status,
            error_code: facts.error_code.take(),
            outcome: facts.outcome,
            delivery: self.delivery,
            rule_id,
            effect: facts.effect,
            duration_ms: elapsed_ms(self.started),
            delay_ms: facts.delay_ms,
        };

        if state.journal.len() == CAPACITY {
            state.journal.pop_front();
        }

        state.journal.push_back(Entry {
            event,
            bucket: facts.bucket.take(),
            key: facts.key.take(),
        });
    }
}

struct Stream {
    body: s3s::Body,
    remaining: Option<u64>,
    guard: Option<Guard>,
}

impl Body for Stream {
    type Data = Bytes;
    type Error = s3s::StdError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        let frame = std::task::ready!(Pin::new(&mut self.body).poll_frame(cx));

        let finished = match &frame {
            None | Some(Err(_)) => true,
            Some(Ok(chunk)) => {
                if let (Some(bytes), Some(remaining)) = (chunk.data_ref(), &mut self.remaining) {
                    let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);

                    if length > *remaining {
                        self.guard.take();
                        return Poll::Ready(frame);
                    }

                    *remaining -= length;
                }

                self.remaining == Some(0) || self.body.is_end_stream() || chunk.is_trailers()
            }
        };

        if finished && let Some(mut guard) = self.guard.take() {
            // A final frame can signal EOF before the promised bytes arrive.
            if !matches!(frame, Some(Err(_))) && self.remaining.unwrap_or_default() == 0 {
                guard.delivery = Delivery::Response;
            }
        }

        Poll::Ready(frame)
    }

    fn is_end_stream(&self) -> bool {
        self.body.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.body.size_hint()
    }
}
