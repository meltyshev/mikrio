//! A single owned loopback peer controls the exact origin response.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::PathBuf;
use std::time::Duration;

use super::*;
use crate::diagnostics::Work;
use crate::multipart::{CompleteRequest, CompletionParts, PartNumber, SelectedPart, UploadRequest};
use crate::object::{BucketName, ObjectKey, WriteConditions};
use crate::test_directory::TestDirectory;

mod crash;
mod recovery;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn options(directory: &TestDirectory) -> Options {
    settings(directory.path().join("cache"))
}

fn settings(directory: PathBuf) -> Options {
    Options {
        directory,
        bucket: "field-photos".into(),
        region: "eu-west-1".into(),
        expected_bucket_owner: "012345678901".into(),
        capacity_bytes: Some(4096),
        min_free_bytes: Some(0),
        create_if_missing: Some(true),
        offline: false,
        write_mode: WriteMode::WriteThrough,
        profile: None,
        freshness: Some(Freshness::Immutable),
        ttl_seconds: None,
    }
}

fn xml(status: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nConnection: close\r\nContent-Type: application/xml\r\n\
         {headers}Content-Length: {}\r\n\r\n{body}",
        body.len()
    )
}

fn respond(listener: &TcpListener, response: &str) -> std::io::Result<String> {
    listener.set_nonblocking(true)?;
    let start = std::time::Instant::now();

    let mut socket = loop {
        match listener.accept() {
            Ok((socket, _)) => break socket,
            Err(error)
                if error.kind() == std::io::ErrorKind::WouldBlock
                    && start.elapsed() < Duration::from_secs(10) =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(error) => return Err(error),
        }
    };

    socket.set_nonblocking(false)?;
    socket.set_read_timeout(Some(Duration::from_secs(5)))?;
    let mut reader = BufReader::new(&socket);
    let mut request = String::new();
    reader.read_line(&mut request)?;
    let mut length = 0;

    for line in reader.by_ref().lines() {
        let line = line?;

        if line.is_empty() {
            break;
        }

        request.push_str(&line);
        request.push('\n');

        if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length: ") {
            length = size.parse::<u64>().map_err(std::io::Error::other)?;
        }
    }

    std::io::copy(&mut reader.take(length), &mut std::io::sink())?;
    socket.write_all(response.as_bytes())?;
    Ok(request)
}

#[test]
fn upload_list_uses_truncation_and_accepts_missing_checksums() -> TestResult {
    use crate::integrity::ChecksumAlgorithm;
    use crate::multipart::{ListUploadsRequest, UploadPageSize};

    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut store = S3Connection::open(options(&directory)).await?;
        store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;
        let bucket = BucketName::parse("field-photos")?;

        let list = || {
            store.list_multipart_uploads(ListUploadsRequest {
                bucket: bucket.clone(),
                expected_owner: None,
                prefix: None,
                delimiter: Some("/".into()),
                key_marker: None,
                upload_id_marker: None,
                max_uploads: UploadPageSize::default(),
            })
        };

        let origin = tokio::task::spawn_blocking(move || {
            let empty = "<NextKeyMarker/><NextUploadIdMarker/>";
            let markers = "<NextKeyMarker>a%20b</NextKeyMarker>\
                           <NextUploadIdMarker>one</NextUploadIdMarker>";
            let prefix = "<CommonPrefixes><Prefix>photos%2F</Prefix></CommonPrefixes>";

            let upload = |fields: &str| {
                format!(
                    "<Upload><Key>a%20b</Key><UploadId>one</UploadId>\
                     <Initiated>2026-01-01T00:00:00.000Z</Initiated>{fields}</Upload>"
                )
            };

            for (truncated, next, items) in [
                (false, empty, prefix),
                (false, markers, &upload("")),
                (true, markers, &upload("<ChecksumAlgorithm>SHA256</ChecksumAlgorithm>")),
                (false, empty, &upload("<ChecksumType>COMPOSITE</ChecksumType>")),
                (true, empty, prefix),
            ] {
                let body = format!(
                    "<ListMultipartUploadsResult><EncodingType>url</EncodingType>\
                     <IsTruncated>{truncated}</IsTruncated>{next}{items}</ListMultipartUploadsResult>"
                );

                let request = respond(&listener, &xml("200 OK", "", &body))?;
                assert!(request.starts_with("GET ") && request.contains("uploads"));
            }

            std::io::Result::Ok(())
        });

        let page = list().await?;
        assert_eq!(page.common_prefixes, ["photos/"]);
        assert!(page.next_marker.is_none());

        let page = list().await?;
        assert_eq!(page.uploads[0].key, "a b");
        assert_eq!(page.uploads[0].checksum_algorithm, None);
        assert_eq!(page.uploads[0].checksum_type, None);
        assert!(page.next_marker.is_none());

        let page = list().await?;
        assert_eq!(page.uploads[0].checksum_algorithm, Some(ChecksumAlgorithm::Sha256));
        assert_eq!(page.uploads[0].checksum_type, None);

        let marker = page.next_marker.ok_or("missing upload marker")?;
        assert_eq!(marker.key, "a b");
        assert_eq!(marker.upload_id.as_deref(), Some("one"));

        let page = list().await?;
        assert_eq!(page.uploads[0].checksum_algorithm, None);
        assert_eq!(page.uploads[0].checksum_type, Some(ChecksumType::Composite));

        assert!(matches!(list().await, Err(Error::InvalidResponse)));
        origin.await??;
        store.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}

#[test]
fn conflicting_checksum_fences_immutable_reads_even_when_the_get_fails() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let mut options = options(&directory);
        let bucket = BucketName::parse(&options.bucket)?;
        let key = ObjectKey::parse("a")?;
        let request = ReadRequest::new(bucket, key, None);
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let mut immutable = S3Connection::open(options.clone()).await?;
        immutable.use_fixture(port, "temporary", "fixture")?;
        options.freshness = Some(Freshness::Strict);
        let mut strict = S3Connection::open(options).await?;
        strict.use_fixture(port, "temporary", "fixture")?;

        let origin = tokio::task::spawn_blocking(move || {
            let headers = concat!(
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n",
                "Last-Modified: Sun, 06 Nov 1994 08:49:37 GMT\r\n",
                "ETag: \"0cc175b9c0f1b6a831c399e269772661\"\r\n",
                "x-amz-checksum-sha256: ",
            );

            let first = format!("{headers}ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs=\r\n\r\na");
            let changed = format!("{headers}PiPoFgA5WUoziU9lZOGxNIu9egCI1CxKy3PurtWcAJ0=\r\n\r\n");
            let unavailable = "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n";
            assert!(respond(&listener, &first)?.starts_with("GET "));
            assert!(respond(&listener, &changed)?.starts_with("HEAD "));
            assert!(respond(&listener, unavailable)?.starts_with("GET "));
            std::io::Result::Ok(())
        });

        let (_, mut body) = immutable.get_object(request.clone(), true).await?;
        assert_eq!(body.read_chunk(1).await?, Some(vec![b'a']));
        assert!(body.read_chunk(1).await?.is_none());
        assert_eq!(immutable.get_cache_stats().await?.resident_bytes, 1);
        assert!(strict.get_object(request, true).await.is_err());
        origin.await??;
        assert_eq!(immutable.get_cache_stats().await?.resident_bytes, 0);
        strict.close().await?;
        immutable.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}

#[test]
fn embedded_error_and_lost_acknowledgment_never_report_success_or_retry() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let options = options(&directory);
        let bucket = BucketName::parse(&options.bucket)?;
        let key = ObjectKey::parse("a")?;
        let mut store = S3Connection::open(options.clone()).await?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;
        let diagnostics = store.local.diagnostic_receiver();
        let first = listener.try_clone()?;

        let response = tokio::task::spawn_blocking(move || {
            let body = "<Error><Code>InvalidPart</Code><Message>invalid part</Message></Error>";
            let headers = "HTTP/1.1 200 OK\r\nContent-Type: application/xml\r\nConnection: close";
            let response = format!("{headers}\r\nContent-Length: {}\r\n\r\n{body}", body.len());
            respond(&first, &response)
        });

        let request = CompleteRequest {
            upload: UploadRequest {
                bucket: bucket.clone(),
                key: key.clone(),
                expected_owner: None,
                upload_id: "opaque/+id".to_owned(),
            },
            parts: CompletionParts::from_origin([SelectedPart {
                part_number: PartNumber::new(1)?,
                etag: "\"opaque-origin-validator\"".to_owned(),
                checksum: None,
            }])?,
            conditions: WriteConditions::default(),
            content_length: None,
            checksum: None,
            checksum_type: None,
        };

        let result = store.complete_multipart_upload(request).await;
        assert!(response.await??.starts_with("POST /field-photos/a?"));

        assert!(matches!(
            result,
            Err(Error::Service { status: 200, code: Some(ref code), .. }) if code == "InvalidPart"
        ));

        assert_eq!(store.get_cache_stats().await?.remote_requests, 1);

        let response = tokio::task::spawn_blocking(move || respond(&listener, ""));

        let result = store
            .delete_object(ReadRequest::new(bucket, key, None), None)
            .await;

        assert!(response.await??.starts_with("DELETE /field-photos/a"));
        assert!(matches!(result, Err(Error::Unavailable)));
        assert_eq!(store.get_cache_stats().await?.remote_requests, 2);
        let (failure, _) = diagnostics.take().ok_or("missing uncertain outcome")?;
        assert_eq!(failure.work(), Work::DeleteObject);
        assert_eq!(failure.failure(), Some("unknown_outcome"));
        store.close().await?;

        let reopened = S3Connection::open(options).await?;
        let operation = Arc::new(reopened.local.admit()?);

        let selection = Selection {
            key: "a".into(),
            selector: String::new(),
        };

        assert!(
            operation
                .cache(move |db| db.cache_entry(&selection, false))
                .await?
                .is_none()
        );

        drop(operation);
        reopened.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}

#[test]
fn fencing_must_commit_before_dispatch_but_cannot_reverse_a_proven_success() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let options = options(&directory);
        let bucket = BucketName::parse(&options.bucket)?;
        let key = ObjectKey::parse("a")?;
        let mut store = S3Connection::open(options).await?;
        let listener = TcpListener::bind("127.0.0.1:0")?;
        store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;
        let diagnostics = store.local.diagnostic_receiver();
        let operation = Arc::new(store.local.admit()?);

        operation
            .cache(|db| {
                db.fail_cache_commit();
                Ok(())
            })
            .await?;

        let failed = store
            .delete_object(ReadRequest::new(bucket, key, None), None)
            .await
            .unwrap_err();

        assert_eq!(
            failed.mutation_outcome(),
            crate::MutationOutcome::NotCommitted
        );

        assert_eq!(store.get_cache_stats().await?.remote_requests, 0);

        let response = tokio::task::spawn_blocking(move || {
            respond(
                &listener,
                concat!(
                    "HTTP/1.1 204 No Content\r\n",
                    "x-amz-version-id: v2\r\n",
                    "x-amz-delete-marker: true\r\n",
                    "Connection: close\r\n\r\n",
                ),
            )
        });

        let owner = Arc::clone(&operation);

        let result = store
            .mutate(
                Work::DeleteObject,
                Some("a".to_owned()),
                move |origin, attempt| async move {
                    let result = origin.delete("a".to_owned(), None, attempt).await?;

                    owner
                        .cache(|db| {
                            db.fail_cache_commit();
                            Ok(())
                        })
                        .await?;

                    Ok(result)
                },
            )
            .await?;

        assert!(response.await??.starts_with("DELETE /field-photos/a"));
        assert_eq!(result.version_id.as_deref(), Some("v2"));
        assert_eq!(result.delete_marker, Some(true));
        let (failure, _) = diagnostics.take().ok_or("missing settlement failure")?;
        assert_eq!(failure.work(), Work::Metadata);
        assert_eq!(failure.failure(), Some("io"));
        assert_eq!(store.get_cache_stats().await?.remote_requests, 1);

        let selection = Selection {
            key: "a".into(),
            selector: String::new(),
        };

        assert!(
            operation
                .cache(move |db| db.cache_entry(&selection, false))
                .await?
                .is_none()
        );

        drop(operation);
        store.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}

fn submission(key: &str) -> Result<crate::object::PutRequest, Box<dyn std::error::Error>> {
    use crate::integrity::{PutIntegrity, PutIntegrityInput};
    use crate::object::PutRequest;

    Ok(PutRequest {
        bucket: BucketName::parse("field-photos")?,
        key: ObjectKey::parse(key)?,
        expected_owner: None,
        content_length: Some(ByteLength::new(1)?),
        representation: Representation::default(),
        metadata: UserMetadata::default(),
        tags: None,
        integrity: PutIntegrity::new(PutIntegrityInput::default())?,
        conditions: WriteConditions::default(),
    })
}

#[test]
fn lost_delivery_reply_requires_fresh_proof_after_restart() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let options = options(&directory);
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        let mut store = S3Connection::open(options.clone()).await?;
        store.use_fixture(port, "temporary", "fixture")?;

        let mut request = submission("original")?;
        request.metadata = UserMetadata::new([("site".into(), " station 7 ".into())])?;

        let receipt = store
            .enqueue_object("job".into(), request, &b"a"[..])
            .await?;

        let first = listener.try_clone()?;

        let origin = tokio::task::spawn_blocking(move || {
            let request = respond(&first, "")?;
            assert!(request.starts_with("PUT /field-photos/original"));
            assert!(request.contains("if-none-match: *"));
            assert!(request.contains("x-amz-meta-site: station 7\n"));

            let token = request
                .lines()
                .find(|line| line.starts_with("x-amz-meta-mikrio-delivery-token: "))
                .ok_or_else(|| std::io::Error::other("missing delivery token"))?;

            let denial = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";
            assert!(respond(&first, denial)?.starts_with("GET "));
            std::io::Result::Ok(token.to_owned())
        });

        let worker = store.start_delivery().await?;
        let summary = store.flush_deliveries(10_000).await?;
        let token = origin.await??;
        assert_eq!(summary.uncertain, 1);
        assert!(!summary.complete && !summary.timed_out);

        assert!(
            store
                .discard_delivery("job".into(), receipt.sha256)
                .await
                .is_err()
        );

        assert_eq!(store.get_cache_stats().await?.delivery_bytes, 1);
        worker.close().await?;
        store.close().await?;

        let mut store = S3Connection::open(options).await?;
        store.use_fixture(port, "replacement", "fixture")?;
        let receipt = store.get_delivery("job".into()).await?;
        assert_eq!(receipt.state, DeliveryState::Uncertain);
        assert_eq!(receipt.attempts, 1);
        assert_eq!(store.get_cache_stats().await?.remote_requests, 0);

        let origin = tokio::task::spawn_blocking(move || {
            // The first PUT can finish between a missing-key read and its retry.
            let missing = xml("404 Not Found", "", "<Error><Code>NoSuchKey</Code></Error>");
            assert!(respond(&listener, &missing)?.starts_with("GET /field-photos/original"));

            let rejected = xml(
                "412 Precondition Failed",
                "",
                "<Error><Code>PreconditionFailed</Code></Error>",
            );
            let retry = respond(&listener, &rejected)?;
            assert!(retry.starts_with("PUT /field-photos/original"));
            assert!(retry.contains("if-none-match: *"));
            assert!(retry.contains(&token));

            let headers = concat!(
                "HTTP/1.1 200 OK\r\nContent-Length: 1\r\nConnection: close\r\n",
                "Last-Modified: Sun, 06 Nov 1994 08:49:37 GMT\r\n",
                "ETag: \"opaque\"\r\nx-amz-version-id: v1\r\n",
            );

            let token = format!("{token}\r\n");
            let metadata = "x-amz-meta-site: station 7\r\n";

            for (marker, fields, byte) in [
                ("", "", "a"),
                ("", metadata, "a"),
                (&token, "x-amz-meta-site: other\r\n", "a"),
                (&token, metadata, "b"),
                (&token, metadata, "a"),
            ] {
                let response = format!("{headers}{marker}{fields}\r\n{byte}");
                assert!(respond(&listener, &response)?.starts_with("GET /field-photos/original"));
            }

            std::io::Result::Ok(())
        });

        let worker = store.start_delivery().await?;

        for code in [
            "MissingProof",
            "MissingProof",
            "IntegrityMismatch",
            "IntegrityMismatch",
        ] {
            store.retry_delivery("job".into()).await?;
            assert_eq!(store.flush_deliveries(10_000).await?.uncertain, 1);
            let receipt = store.get_delivery("job".into()).await?;
            assert_eq!(receipt.last_error_code.as_deref(), Some(code));
            assert!(receipt.local_available);
        }

        let (mut body, length) = store.get_delivery_body("job".into()).await?;
        assert_eq!(length, 1);
        store.retry_delivery("job".into()).await?;
        assert!(store.flush_deliveries(10_000).await?.complete);
        origin.await??;
        worker.close().await?;
        let receipt = store.get_delivery("job".into()).await?;
        assert_eq!(receipt.state, DeliveryState::Confirmed);
        assert_eq!(receipt.version_id.as_deref(), Some("v1"));
        assert_eq!(receipt.attempts, 2);
        assert_eq!(store.get_cache_stats().await?.remote_requests, 7);
        assert_eq!(body.read_chunk(1).await?, Some(vec![b'a']));
        assert!(body.read_chunk(1).await?.is_none());
        store.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}

#[test]
fn throttled_and_blocked_deliveries_leave_the_next_key_runnable() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut store = S3Connection::open(options(&directory)).await?;
        store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;

        for key in ["slow", "contended", "timeout", "denied", "healthy"] {
            store
                .enqueue_object(key.into(), submission(key)?, &b"a"[..])
                .await?;
        }

        let origin = tokio::task::spawn_blocking(move || {
            let slow = xml(
                "503 Service Unavailable",
                "Retry-After: 600\r\n",
                "<Error><Code>SlowDown</Code></Error>",
            );
            let contended = xml(
                "409 Conflict",
                "Retry-After: 600\r\n",
                "<Error><Code>ConditionalRequestConflict</Code></Error>",
            );
            let timeout = xml(
                "400 Bad Request",
                "Retry-After: 600\r\n",
                "<Error><Code>RequestTimeout</Code></Error>",
            );

            let denial = "HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n";

            let success = concat!(
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\nETag: \"ok\"\r\n",
                "x-amz-checksum-sha256: ypeBEsobvcr6wjGzmiPcTaeG7/gUfE5yuYB3ha/uSLs=\r\n\r\n"
            );

            let responses = [
                ("slow", slow.as_str()),
                ("contended", contended.as_str()),
                ("timeout", timeout.as_str()),
                ("denied", denial),
                ("healthy", success),
            ];

            for (key, reply) in responses {
                let request = respond(&listener, reply)?;
                assert!(request.starts_with(&format!("PUT /field-photos/{key}")));
            }

            std::io::Result::Ok(())
        });

        let worker = store.start_delivery().await?;
        origin.await??;

        tokio::time::timeout(Duration::from_secs(5), async {
            while store.get_delivery("healthy".into()).await?.state == DeliveryState::Uploading {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }

            TestResult::Ok(())
        })
        .await??;

        worker.close().await?;
        let healthy = store.get_delivery("healthy".into()).await?;
        let slow = store.get_delivery("slow".into()).await?;
        let contended = store.get_delivery("contended".into()).await?;
        let timeout = store.get_delivery("timeout".into()).await?;
        let denied = store.get_delivery("denied".into()).await?;
        assert_eq!(healthy.state, DeliveryState::Confirmed);
        assert_eq!(slow.state, DeliveryState::RetryScheduled);
        assert_eq!(contended.state, DeliveryState::RetryScheduled);
        assert_eq!(timeout.state, DeliveryState::Uncertain);

        for receipt in [slow, contended, timeout] {
            let next = receipt.next_attempt_at.ok_or("no retry")?;
            assert_eq!(next.get() - receipt.updated_at.get(), 600_000);
        }

        assert_eq!(denied.state, DeliveryState::Blocked);
        assert_eq!(denied.last_error_code.as_deref(), Some("AccessDenied"));
        assert_eq!(store.get_cache_stats().await?.delivery_bytes, 4);
        assert_eq!(store.get_cache_stats().await?.remote_requests, 5);

        for id in ["slow", "contended", "denied"] {
            let receipt = store.retry_delivery(id.into()).await?;
            assert_eq!(receipt.state, DeliveryState::Pending);
            assert_eq!(receipt.attempts, 1);
        }

        store.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}
