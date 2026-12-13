//! One signed request per connection. Only the caller repeats a write.

use mikrio::MutationOutcome;
use mikrio::testing::{
    Action, Delivery, Effect, EventFilter, Rule, S3Connection, S3Test, S3TestErrorCode, Scenario,
};

use super::*;

const LOST: &[u8] = include_bytes!("../../../../examples/scenarios/lost-write.json");

fn run(test: impl Future<Output = TestResult>) -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(60), test).await? })
}

fn request(
    connection: &S3Connection,
    method: &str,
    target: &str,
    body: &str,
    headers: &[(&str, &str)],
) -> Vec<u8> {
    let credentials = connection.credentials();

    signed_options(
        method,
        target,
        credentials.access_key_id(),
        credentials.secret_access_key(),
        body,
        connection.region(),
        headers,
    )
}

#[test]
fn readback_after_a_lost_reply_and_conditional_retry_identifies_the_writer() -> TestResult {
    run(conditional_retry("/reports/42", "A", "first writer"))
}

#[test]
fn signed_put_with_x_id_loses_its_success_reply() -> TestResult {
    run(conditional_retry(
        "/reports/42?x-id=PutObject",
        "A",
        "first writer",
    ))
}

#[test]
fn readback_after_a_conditional_conflict_identifies_the_competing_writer() -> TestResult {
    run(conditional_retry("/reports/42", "B", "competing writer"))
}

async fn conditional_retry(target: &str, writer: &str, expected: &str) -> TestResult {
    let builder = if writer == "A" {
        S3Test::builder().scenario(Scenario::from_json(LOST)?)
    } else {
        S3Test::builder().bucket("reports")
    };

    let fixture = builder.start().await?;
    let connection = fixture.connection();
    let endpoint = connection.endpoint();

    let write = |id: &str, body: &str| {
        request(
            &connection,
            "PUT",
            target,
            body,
            &[("if-none-match", "*"), ("x-amz-meta-write-id", id)],
        )
    };

    let original = write("A", "first writer");

    if writer == "A" {
        assert_eq!(
            fixture.verify().err().map(|error| error.code()),
            Some(S3TestErrorCode::UnmetRules)
        );

        assert_eq!(exchange_endpoint(endpoint, &original).await?, "");
    } else {
        status(
            &exchange_endpoint(endpoint, &write("B", expected)).await?,
            200,
        );
    }

    let retry = exchange_endpoint(endpoint, &original).await?;
    status(&retry, 412);
    assert!(retry.contains("<Code>PreconditionFailed</Code>"));

    for method in ["HEAD", "GET"] {
        let read = request(&connection, method, "/reports/42", "", &[]);
        let response = exchange_endpoint(endpoint, &read).await?;
        status(&response, 200);

        let (headers, body) = response
            .split_once("\r\n\r\n")
            .ok_or("missing response header boundary")?;

        let metadata = format!("x-amz-meta-write-id: {writer}");
        assert!(headers.lines().any(|line| line == metadata));
        assert_eq!(body, if method == "GET" { expected } else { "" });
    }

    let page = fixture.events(&EventFilter::default().operation("PutObject"))?;
    assert_eq!(page.in_flight(), 0);
    assert_eq!(page.items().len(), 2);

    let first = &page.items()[0];
    let second = &page.items()[1];
    assert_eq!((first.attempt(), second.attempt()), (1, 2));
    assert_eq!(first.status(), Some(200));
    assert_eq!(first.outcome(), Some(MutationOutcome::Committed));
    assert_eq!(first.error_code(), None);
    assert_eq!(first.request_id().map(str::len), Some(32));
    assert_ne!(first.request_id(), second.request_id());

    assert_eq!(second.status(), Some(412));
    assert_eq!(second.error_code(), Some("PreconditionFailed"));
    assert_eq!(second.outcome(), Some(MutationOutcome::NotCommitted));
    assert_eq!(second.delivery(), Delivery::Response);
    assert_eq!(second.effect(), None);
    assert_eq!(second.rule_id(), None);
    let request_id = second.request_id().ok_or("missing retry request ID")?;
    assert!(retry.contains(&format!("x-amz-request-id: {request_id}")));

    let verification = fixture.verify()?;

    if writer == "A" {
        assert_eq!(first.delivery(), Delivery::Suppressed);
        assert_eq!(first.effect(), Some(Effect::Applied));
        assert_eq!(first.rule_id(), Some("lost"));
        assert_eq!(verification.rules().len(), 1);
        let counts = &verification.rules()[0];
        assert_eq!(counts.id(), "lost");
        assert_eq!((counts.times(), counts.claimed()), (1, 1));
        assert_eq!((counts.applied(), counts.missed()), (1, 0));
    } else {
        assert_eq!(first.delivery(), Delivery::Response);
        assert_eq!(first.effect(), None);
        assert_eq!(first.rule_id(), None);
        assert_eq!(verification.rules().len(), 0);
    }

    assert_eq!(fixture.close().await?, verification);
    assert_eq!(fixture.close().await?, verification);

    Ok(())
}

#[test]
fn a_selected_precondition_failure_is_delivered_and_permanently_misses() -> TestResult {
    run(async {
        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();
        let endpoint = connection.endpoint();

        let put = |headers: &[(&str, &str)]| {
            request(&connection, "PUT", "/photos/key", "content", headers)
        };

        let ordinary = put(&[]);
        status(&exchange_endpoint(endpoint, &ordinary).await?, 200);

        let rule = Rule::builder("lost", "PutObject", "photos", Action::LoseResponse).build()?;
        fixture.arm(rule.clone())?;

        assert_eq!(
            fixture.arm(rule).unwrap_err().code(),
            S3TestErrorCode::DuplicateRule
        );

        let conditional = put(&[("if-none-match", "*")]);
        let response = exchange_endpoint(endpoint, &conditional).await?;
        status(&response, 412);
        assert!(response.contains("<Code>PreconditionFailed</Code>"));
        status(&exchange_endpoint(endpoint, &ordinary).await?, 200);

        let page = fixture.events(&EventFilter::default().rule_id("lost"))?;
        assert_eq!(page.items().len(), 1);
        let missed = &page.items()[0];
        assert_eq!(missed.attempt(), 2);
        assert_eq!(missed.status(), Some(412));
        assert_eq!(missed.error_code(), Some("PreconditionFailed"));
        assert_eq!(missed.delivery(), Delivery::Response);
        assert_eq!(missed.effect(), Some(Effect::Missed));
        assert_eq!(missed.outcome(), Some(MutationOutcome::NotCommitted));

        let error = fixture.verify().unwrap_err();
        assert_eq!(error.code(), S3TestErrorCode::UnmetRules);
        let counts = &error.rules().unwrap()[0];
        assert_eq!(counts.claimed(), 1);
        assert_eq!((counts.applied(), counts.missed()), (0, 1));

        for _ in 0..2 {
            let closed = fixture.close().await.unwrap_err();
            assert!(closed.closed());
            assert_eq!(closed.code(), error.code());
            assert_eq!(closed.rules(), error.rules());
        }

        Ok(())
    })
}

#[test]
fn concurrent_writes_lose_only_the_first_three_replies() -> TestResult {
    run(async {
        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();

        let rule = Rule::builder("lost", "PutObject", "photos", Action::LoseResponse)
            .times(3)
            .build()?;

        fixture.arm(rule)?;

        let put = request(&connection, "PUT", "/photos/object", "content", &[]);
        let start = Arc::new(tokio::sync::Barrier::new(32));
        let mut requests = tokio::task::JoinSet::new();

        for _ in 0..32 {
            let start = Arc::clone(&start);
            let endpoint = connection.endpoint().to_owned();
            let put = put.clone();

            requests.spawn(async move {
                start.wait().await;
                exchange_endpoint(&endpoint, &put).await.unwrap()
            });
        }

        let mut suppressed = 0;

        while let Some(result) = requests.join_next().await {
            let response = result?;

            if response.is_empty() {
                suppressed += 1;
            } else {
                status(&response, 200);
            }
        }

        assert_eq!(suppressed, 3);
        let page = fixture.events(&EventFilter::default())?;
        assert_eq!(page.items().len(), 32);
        assert_eq!(page.in_flight(), 0);

        for event in page.items() {
            assert_eq!(event.outcome(), Some(MutationOutcome::Committed));

            assert_eq!(
                event.delivery() == Delivery::Suppressed,
                event.attempt() <= 3
            );
        }

        let verification = fixture.close().await?;
        let counts = &verification.rules()[0];

        assert_eq!(
            (counts.claimed(), counts.applied(), counts.missed()),
            (3, 3, 0)
        );

        Ok(())
    })
}

#[test]
fn closing_during_a_claimed_upload_cannot_apply_response_loss() -> TestResult {
    run(async {
        let fixture = S3Test::builder()
            .scenario(Scenario::from_json(LOST)?)
            .start()
            .await?;

        let connection = fixture.connection();

        let put = request(
            &connection,
            "PUT",
            "/reports/42",
            "x",
            &[("expect", "100-continue")],
        );

        let address = connection.endpoint().trim_start_matches("http://");
        let mut socket = tokio::net::TcpStream::connect(address).await?;
        socket.write_all(&put[..put.len() - 1]).await?;
        let mut interim = [0; 25];
        socket.read_exact(&mut interim).await?;
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");

        let busy = fixture.verify().unwrap_err();
        assert_eq!(busy.code(), S3TestErrorCode::Busy);
        assert_eq!(busy.in_flight(), Some(1));
        let pending = &busy.rules().unwrap()[0];

        assert_eq!(
            (pending.claimed(), pending.applied(), pending.missed()),
            (1, 0, 0)
        );

        let mut waiter = Box::pin(fixture.close());

        std::future::poll_fn(|cx| {
            assert!(waiter.as_mut().poll(cx).is_pending());
            std::task::Poll::Ready(())
        })
        .await;

        drop(waiter);
        let error = fixture.close().await.unwrap_err();
        assert_eq!(error.code(), S3TestErrorCode::UnmetRules);
        assert!(error.closed());
        let counts = &error.rules().unwrap()[0];

        assert_eq!(
            (counts.claimed(), counts.applied(), counts.missed()),
            (1, 0, 1)
        );

        assert_eq!(fixture.close().await.unwrap_err().rules(), error.rules());
        Ok(())
    })
}

#[test]
fn rejected_uploads_drain_the_body_before_returning_the_service_error() -> TestResult {
    run(async {
        use mikrio::testing::Failure;

        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();
        let endpoint = connection.endpoint();
        let create = request(&connection, "POST", "/photos/key?uploads", "", &[]);
        let response = exchange_endpoint(endpoint, &create).await?;
        status(&response, 200);

        let upload = response
            .split_once("<UploadId>")
            .and_then(|(_, rest)| rest.split_once("</UploadId>"))
            .ok_or("missing upload ID")?
            .0;

        let part = format!("/photos/key?partNumber=1&uploadId={upload}");
        let head = request(&connection, "HEAD", "/photos/key", "", &[]);
        let body = "x".repeat(8 * 1024 * 1024);

        for (operation, target) in [("PutObject", "/photos/key"), ("UploadPart", part.as_str())] {
            let rule = Rule::builder(
                operation,
                operation,
                "photos",
                Action::Fail(Failure::SlowDown),
            )
            .times(2)
            .build()?;

            fixture.arm(rule)?;

            for expect in [false, true] {
                let headers = [("expect", "100-continue")];

                let put = request(
                    &connection,
                    "PUT",
                    target,
                    &body,
                    if expect { &headers } else { &[] },
                );

                let address = endpoint.trim_start_matches("http://");
                let mut socket = tokio::net::TcpStream::connect(address).await?;
                let (headers, payload) = put.split_at(put.len() - body.len());
                let headers = std::str::from_utf8(headers)?.replace("connection: close\r\n", "");
                socket.write_all(headers.as_bytes()).await?;

                if expect {
                    let mut interim = [0; 25];
                    socket.read_exact(&mut interim).await?;
                    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
                }

                // Reuse the connection immediately. The next signed request
                // must start exactly after the rejected payload.
                socket.write_all(payload).await?;
                socket.write_all(&head).await?;
                let mut response = String::new();
                socket.read_to_string(&mut response).await?;
                status(&response, 503);
                assert!(response.contains("HTTP/1.1 404"));
                assert!(response.contains("<Code>SlowDown</Code>"));
            }
        }

        let target = format!("/photos/key?uploadId={upload}");
        let list = request(&connection, "GET", &target, "", &[]);
        let response = exchange_endpoint(endpoint, &list).await?;
        status(&response, 200);
        assert!(!response.contains("<Part>"));
        let abort = request(&connection, "DELETE", &target, "", &[]);
        status(&exchange_endpoint(endpoint, &abort).await?, 204);
        fixture.close().await?;
        Ok(())
    })
}

#[test]
fn delayed_writes_can_be_canceled_before_dispatch() -> TestResult {
    run(async {
        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();
        let endpoint = connection.endpoint();
        let put = request(&connection, "PUT", "/photos/key", "", &[]);
        let head = request(&connection, "HEAD", "/photos/key", "", &[]);

        let rule = Rule::builder("wait", "PutObject", "photos", Action::Delay(5000))
            .key("key")
            .times(2)
            .build()?;

        fixture.arm(rule)?;

        let other = request(&connection, "PUT", "/photos/other", "data", &[]);

        for claim in 1..=2 {
            let mut socket =
                tokio::net::TcpStream::connect(endpoint.trim_start_matches("http://")).await?;

            socket.write_all(&put).await?;

            loop {
                let error = fixture.verify().unwrap_err();

                if error.rules().unwrap()[0].claimed() == claim {
                    assert_eq!(error.code(), S3TestErrorCode::Busy);
                    assert_eq!(error.in_flight(), Some(1));
                    assert_eq!(error.rules().unwrap()[0].applied(), claim - 1);
                    break;
                }

                tokio::task::yield_now().await;
            }

            if claim == 2 {
                let closed =
                    tokio::time::timeout(Duration::from_secs(3), fixture.close()).await??;

                assert_eq!(closed.rules()[0].applied(), 2);
                break;
            }

            status(&exchange_endpoint(endpoint, &other).await?, 200);

            fixture
                .arm(Rule::builder("read", "HeadObject", "photos", Action::Delay(1)).build()?)?;

            status(&exchange_endpoint(endpoint, &head).await?, 404);
            drop(socket);

            let filter = EventFilter::default().rule_id("wait");

            while fixture.events(&filter)?.in_flight() != 0 {
                tokio::task::yield_now().await;
            }

            let page = fixture.events(&filter)?;
            let aborted = &page.items()[0];
            assert_eq!(aborted.delivery(), Delivery::Aborted);
            assert_eq!(aborted.effect(), Some(Effect::Applied));
            assert_eq!(aborted.outcome(), Some(MutationOutcome::NotCommitted));
            assert!(aborted.delay_ms().is_some_and(|ms| ms < 5000));
            status(&exchange_endpoint(endpoint, &head).await?, 404);
        }

        Ok(())
    })
}

#[test]
fn only_a_valid_presigned_request_can_start_the_delay() -> TestResult {
    run(async {
        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();
        let credentials = connection.credentials();
        fixture.arm(Rule::builder("wait", "GetObject", "photos", Action::Delay(25)).build()?)?;

        for (mode, secret, expected) in [
            ("expired", credentials.secret_access_key(), 403),
            ("query", "invalid-signature", 403),
            ("query", credentials.secret_access_key(), 404),
        ] {
            let get = signed_request(
                "GET",
                "/photos/key",
                (credentials.access_key_id(), secret),
                "",
                connection.region(),
                &[],
                mode,
            );

            status(
                &exchange_endpoint(connection.endpoint(), &get).await?,
                expected,
            );
        }

        let page = fixture.events(&EventFilter::default().rule_id("wait"))?;
        assert_eq!(page.items().len(), 1);
        let event = &page.items()[0];
        assert_eq!(event.status(), Some(404));

        assert!(
            event
                .delay_ms()
                .is_some_and(|ms| ms >= 25 && ms <= event.duration_ms())
        );

        fixture.close().await?;
        Ok(())
    })
}
