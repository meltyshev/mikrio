//! Public fixture behavior and the private subprocess entry for `tools.test_sdk`.
#![cfg(feature = "testing")]

use std::io::Write as _;
use std::task::Poll;
use std::time::Duration;

use mikrio::MutationOutcome;
use mikrio::testing::{Action, Delivery, EventFilter, Rule, S3Test, S3TestErrorCode, Scenario};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

#[path = "../../mikrio-core/tests/support/directory.rs"]
mod test_directory;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn run(test: impl Future<Output = TestResult>) -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(30), test).await? })
}

#[test]
fn bucket_validation_precedes_startup() -> TestResult {
    run(async {
        let mut full = S3Test::builder();

        for index in 0..64 {
            full = full.bucket(format!("photos-{index}"));
        }

        let fixture = full.start().await?;
        fixture.close().await?;

        let mut oversized = S3Test::builder();

        for index in 0..65 {
            oversized = oversized.bucket(format!("photos-{index}"));
        }

        for builder in [
            S3Test::builder().bucket("photos").bucket("INVALID"),
            S3Test::builder().bucket("photos").bucket("photos"),
            oversized,
        ] {
            let error = builder
                .start()
                .await
                .err()
                .ok_or("invalid setup accepted")?;

            assert_eq!(error.code(), S3TestErrorCode::InvalidScenario);
            assert!(error.closed());
            assert!(error.cleanup().is_none());
        }

        Ok(())
    })
}

#[test]
fn snapshots_are_detached_and_fixtures_are_independent() -> TestResult {
    run(async {
        let starting = tokio::spawn(S3Test::builder().start());
        let second = S3Test::builder().bucket("photos").start().await?;
        let first = starting.await??;
        assert_ne!(first.fixture_id(), second.fixture_id());
        let snapshot = first.connection();
        let other = second.connection();
        assert_ne!(snapshot.endpoint(), other.endpoint());
        assert!(snapshot.endpoint().starts_with("http://127.0.0.1:"));
        assert!(!snapshot.endpoint().ends_with('/'));
        assert!(snapshot.path_style());
        assert_eq!(snapshot.region(), "us-east-1");

        let credentials = snapshot.credentials();

        assert!(
            credentials.access_key_id() != other.credentials().access_key_id()
                && credentials.secret_access_key() != other.credentials().secret_access_key()
        );

        let debug = format!("{snapshot:?}");
        assert!(!debug.contains(snapshot.endpoint()));
        assert!(!debug.contains(credentials.access_key_id()));
        assert!(!debug.contains(credentials.secret_access_key()));

        let again = first.connection();
        assert_eq!(again.endpoint(), snapshot.endpoint());

        assert!(
            again.credentials().access_key_id() == credentials.access_key_id()
                && again.credentials().secret_access_key() == credentials.secret_access_key()
        );

        first.close().await?;
        assert_eq!(first.connection().endpoint(), snapshot.endpoint());

        let stream =
            tokio::net::TcpStream::connect(other.endpoint().trim_start_matches("http://")).await?;

        drop(stream);
        second.close().await?;
        Ok(())
    })
}

#[test]
fn concurrent_and_canceled_close_waiters_share_one_shutdown() -> TestResult {
    run(async {
        let fixture = S3Test::builder().start().await?;
        let peer = fixture.clone();

        {
            let mut first = Box::pin(fixture.close());
            let mut second = std::pin::pin!(peer.close());

            std::future::poll_fn(|cx| {
                assert!(first.as_mut().poll(cx).is_pending());
                assert!(second.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;

            drop(first);
            second.await?;
        }

        fixture.close().await?;
        peer.close().await?;
        Ok(())
    })
}

fn signal(message: &str) -> std::io::Result<()> {
    let mut output = std::io::stdout().lock();
    writeln!(output, "{message}")?;
    output.flush()
}

async fn read_command() -> std::io::Result<String> {
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        Ok(line)
    })
    .await?
}

async fn probe(first: &S3Test, second: &S3Test) -> TestResult {
    let session = std::env::var_os("mikrio_fixture_session").ok_or("missing session path")?;

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .truncate(true)
        .open(session)?;

    // The runner owns this private file. Never send credentials over stdout.
    for fixture in [first, second] {
        let settings = fixture.connection();

        writeln!(
            file,
            "{}\n{}\n{}\n{}\n{}",
            settings.endpoint(),
            settings.region(),
            settings.path_style(),
            settings.credentials().access_key_id(),
            settings.credentials().secret_access_key(),
        )?;
    }

    file.flush()?;
    drop(file);
    signal("mikrio_ready testing")?;

    // EOF means the runner abandoned the probe. Return to the owner so both
    // fixtures still close and the exit status reports any cleanup failure.
    let command = read_command().await?;

    if command.is_empty() {
        return Ok(());
    }

    if command.trim_end() != "close-first" {
        return Err("invalid first close command".into());
    }

    for fixture in [first, second] {
        let page = fixture.events(&EventFilter::default())?;
        assert_eq!(page.in_flight(), 0);
        assert_eq!(page.items().len(), 3);
        assert_eq!(page.items()[0].operation(), "PutObject");
        assert_eq!(page.items()[0].outcome(), Some(MutationOutcome::Committed));
        assert_eq!(page.items()[1].operation(), "GetObject");
        assert_eq!(page.items()[1].delivery(), Delivery::Response);
        assert_eq!(page.items()[2].status(), Some(403));
        fixture.verify()?;
    }

    first.close().await?;
    signal("mikrio_closed first")?;

    let command = read_command().await?;

    if !command.is_empty() && command.trim_end() != "stop" {
        return Err("invalid stop command".into());
    }

    Ok(())
}

#[test]
#[ignore = "Owned subprocess entry; tools.test_sdk testing drives pinned boto3 clients"]
fn testing_fixture_child() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let starting = tokio::spawn(S3Test::builder().bucket("photos").start());
        let second = S3Test::builder().bucket("photos").start().await;
        let first = starting.await?;

        let result = match (&first, &second) {
            (Ok(first), Ok(second)) => probe(first, second).await,
            _ => Err("fixture startup failed".into()),
        };

        let first_closed = match first {
            Ok(fixture) => fixture.close().await,
            Err(error) => Err(error),
        };

        let second_closed = match second {
            Ok(fixture) => fixture.close().await,
            Err(error) => Err(error),
        };

        first_closed?;
        second_closed?;
        result
    })
}

#[test]
fn initial_and_appended_rules_share_validation_and_lifetime_ids() -> TestResult {
    run(async {
        let scenario = Scenario::from_json(br#"{"schemaVersion":1.0}"#)?;

        let rule = Rule::builder("example", "UploadPart", "photos", Action::LoseResponse)
            .key("key-sentinel")
            .build()?;

        let retry = Scenario::from_json(include_bytes!("../../../examples/scenarios/retry.json"))?;

        for (builder, code) in [
            (
                S3Test::builder().scenario(scenario.clone()).rules([]),
                S3TestErrorCode::InvalidScenario,
            ),
            (
                S3Test::builder()
                    .buckets(Vec::<String>::new())
                    .scenario(scenario.clone()),
                S3TestErrorCode::InvalidScenario,
            ),
            (
                S3Test::builder().rules([rule.clone(), rule.clone()]),
                S3TestErrorCode::DuplicateRule,
            ),
        ] {
            let error = builder
                .start()
                .await
                .err()
                .ok_or("invalid setup accepted")?;

            assert_eq!(error.code(), code);
            assert!(error.closed());
        }

        let fixture = S3Test::builder().scenario(retry).start().await?;
        fixture.arm(rule.clone())?;
        let error = fixture.arm(rule).unwrap_err();
        assert_eq!(error.code(), S3TestErrorCode::DuplicateRule);
        assert!(!error.closed());
        assert!(!format!("{error} {error:?}").contains("key-sentinel"));

        let verification = fixture.verify().unwrap_err();
        assert_eq!(verification.code(), S3TestErrorCode::UnmetRules);
        assert_eq!(verification.rules().unwrap().len(), 2);

        for _ in 0..2 {
            let closed = fixture.close().await.unwrap_err();
            assert!(closed.closed());
            assert_eq!(closed.rules(), verification.rules());
        }

        let error = fixture.verify().unwrap_err();
        assert_eq!(error.code(), S3TestErrorCode::InvalidState);
        assert!(error.closed());

        Ok(())
    })
}

async fn exchange(endpoint: &str, request: &[u8]) -> std::io::Result<String> {
    let mut socket = tokio::net::TcpStream::connect(endpoint.trim_start_matches("http://")).await?;
    socket.write_all(request).await?;
    let mut response = String::new();
    socket.read_to_string(&mut response).await?;
    Ok(response)
}

#[test]
fn ordinary_listener_and_tcp_connections_leave_the_fixture_journal_empty() -> TestResult {
    run(async {
        let directory = test_directory::TestDirectory::new()?;

        let store =
            mikrio::Store::open(mikrio::OpenOptions::new(directory.path().join("store"))).await?;

        let server = store.listen(mikrio::ListenOptions::default()).await?;

        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();
        let address = connection.endpoint().trim_start_matches("http://");
        drop(tokio::net::TcpStream::connect(address).await?);

        let options = b"OPTIONS /photos/key-sentinel HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\r\n";
        let ordinary = exchange(server.endpoint(), options).await?;
        assert!(ordinary.starts_with("HTTP/1.1 400"));
        assert_eq!(fixture.events(&EventFilter::default())?.through(), 0);

        let response = exchange(connection.endpoint(), options).await?;

        let duplicate = concat!(
            "GET /photos/key-sentinel HTTP/1.1\r\n",
            "host: localhost\r\n",
            "authorization: one\r\n",
            "authorization: two\r\n",
            "connection: close\r\n\r\n"
        );

        let rejected = exchange(connection.endpoint(), duplicate.as_bytes()).await?;
        let page = fixture.events(&EventFilter::default())?;
        assert_eq!(page.items().len(), 2);
        assert_eq!(page.items()[0].operation(), "Options");
        assert_eq!(page.items()[1].operation(), "Unknown");

        for (event, response) in page.items().iter().zip([response, rejected]) {
            assert_eq!(event.status(), Some(400));
            let id = event.request_id().ok_or("missing request ID")?;
            assert!(response.contains(&format!("x-amz-request-id: {id}")));
        }

        assert!(!format!("{page:?}").contains("key-sentinel"));
        fixture.close().await?;
        server.close().await?;
        store.close().await?;
        directory.finish()?;
        Ok(())
    })
}

#[test]
fn close_settles_a_request_held_before_dispatch() -> TestResult {
    run(async {
        let fixture = S3Test::builder().bucket("photos").start().await?;
        let connection = fixture.connection();
        let address = connection.endpoint().trim_start_matches("http://");
        let mut socket = tokio::net::TcpStream::connect(address).await?;

        // The interim response proves the service is polling the preflight
        // body. Hold its final byte until the owner closes the connection.
        let headers = concat!(
            "OPTIONS /photos/key HTTP/1.1\r\n",
            "host: localhost\r\n",
            "origin: http://localhost\r\n",
            "access-control-request-method: GET\r\n",
            "expect: 100-continue\r\n",
            "content-length: 1\r\n\r\n"
        );

        socket.write_all(headers.as_bytes()).await?;
        let mut interim = [0; 25];
        socket.read_exact(&mut interim).await?;
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");

        let page = fixture.events(&EventFilter::default())?;
        assert_eq!((page.through(), page.in_flight()), (0, 1));
        let busy = fixture.verify().unwrap_err();
        assert_eq!(busy.code(), S3TestErrorCode::Busy);
        assert_eq!(busy.in_flight(), Some(1));
        assert!(!busy.closed());

        let final_counts = fixture.close().await?;
        assert_eq!(final_counts.rules().len(), 0);
        Ok(())
    })
}
