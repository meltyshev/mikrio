//! Multipart recovery after lost replies and expired uploads.

use std::io;

use sha2::{Digest, Sha256};

use super::*;
use crate::integrity::{ChecksumAlgorithm, ExpectedDigests, PayloadVerifier};
use crate::metadata::cache::delivery::Submission;
use crate::s3::delivery::{acceptance::Source, encode_fields};

const FIRST: usize = 5 << 20;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Failure {
    LostPart,
    LostCreateAndCompletion,
    ExpiredUpload,
    CompletionConflict,
}

fn reconcile(listener: &TcpListener, token: &str) -> io::Result<()> {
    let response = format!(
        "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\
         Last-Modified: Sun, 06 Nov 1994 08:49:37 GMT\r\nETag: \"complete\"\r\n\
         x-amz-version-id: v2\r\n{token}\r\n\r\n{}b",
        FIRST + 1,
        "a".repeat(FIRST)
    );

    let request = respond(listener, &response)?;
    assert!(request.starts_with("GET /field-photos/photo"));
    assert!(!request.contains("uploadId="));

    let denial = xml(
        "403 Forbidden",
        "",
        "<Error><Code>AccessDenied</Code></Error>",
    );

    let request = respond(listener, &denial)?;
    assert!(request.starts_with("DELETE ") && request.contains("uploadId=owned"));
    Ok(())
}

fn respond_to_upload(listener: &TcpListener, failure: Failure) -> io::Result<()> {
    let first = Sha256::digest(vec![b'a'; FIRST]);
    let second = Sha256::digest(b"b");

    let composite = Sha256::new()
        .chain_update(first)
        .chain_update(second)
        .finalize();

    let encode = |bytes: &[u8]| base64_simd::STANDARD.encode_to_string(bytes);

    let create = |id: &str| {
        let body = format!(
            "<InitiateMultipartUploadResult><UploadId>{id}</UploadId></InitiateMultipartUploadResult>"
        );
        let headers = "x-amz-checksum-algorithm: SHA256\r\nx-amz-checksum-type: COMPOSITE\r\n";
        let request = respond(listener, &xml("200 OK", headers, &body))?;
        assert!(request.starts_with("POST /field-photos/photo?uploads"));
        io::Result::Ok(request)
    };

    let part = |id: &str, number: u32, digest: &[u8]| {
        let checksum = encode(digest);
        let headers = format!("ETag: \"{number}\"\r\nx-amz-checksum-sha256: {checksum}\r\n");
        let request = respond(listener, &xml("200 OK", &headers, ""))?;
        assert!(request.starts_with("PUT ") && request.contains(&format!("partNumber={number}")));
        assert!(request.contains(&format!("uploadId={id}")));
        assert!(request.contains(&checksum));
        io::Result::Ok(())
    };

    let missing = xml(
        "404 Not Found",
        "",
        "<Error><Code>NoSuchUpload</Code></Error>",
    );

    let cleanup = |id: &str| {
        for method in ["DELETE ", "GET "] {
            let request = respond(listener, &missing)?;
            assert!(request.starts_with(method) && request.contains(&format!("uploadId={id}")));
        }

        io::Result::Ok(())
    };

    let lose_replies = failure == Failure::LostCreateAndCompletion;

    if lose_replies {
        let request = respond(listener, "")?;
        assert!(request.starts_with("POST /field-photos/photo?uploads"));
    } else if failure == Failure::ExpiredUpload {
        create("expired")?;
        part("expired", 1, &first)?;
        part("expired", 2, &second)?;
        let request = respond(listener, &missing)?;
        assert!(request.starts_with("POST ") && request.contains("uploadId=expired"));
        assert!(request.contains("if-none-match: *"));
        cleanup("expired")?;
    }

    let request = create("owned")?;
    let token = request
        .lines()
        .find(|line| line.starts_with("x-amz-meta-mikrio-delivery-token: "))
        .ok_or_else(|| io::Error::other("missing delivery token"))?;

    if matches!(
        failure,
        Failure::ExpiredUpload | Failure::CompletionConflict
    ) {
        part("owned", 1, &first)?;
    } else {
        let request = respond(listener, "")?;
        assert!(request.starts_with("PUT ") && request.contains("partNumber=1"));
        assert!(request.contains("uploadId=owned"));
        assert!(request.contains(&encode(&first)));

        let marker = if failure == Failure::LostPart {
            "<NextPartNumberMarker>1</NextPartNumberMarker>"
        } else {
            ""
        };

        let list = format!(
            "<ListPartsResult><IsTruncated>false</IsTruncated>{marker}\
             <ChecksumAlgorithm>SHA256</ChecksumAlgorithm><ChecksumType>COMPOSITE</ChecksumType>\
             <Part><PartNumber>1</PartNumber><ETag>\"one\"</ETag><Size>{FIRST}</Size>\
             <LastModified>2026-01-01T00:00:00.000Z</LastModified>\
             <ChecksumSHA256>{}</ChecksumSHA256></Part></ListPartsResult>",
            encode(&first)
        );

        let request = respond(listener, &xml("200 OK", "", &list))?;
        assert!(request.starts_with("GET ") && request.contains("uploadId=owned"));
    }

    part("owned", 2, &second)?;

    let complete = format!(
        "<CompleteMultipartUploadResult><ETag>\"complete\"</ETag>\
         <ChecksumSHA256>{}-2</ChecksumSHA256><ChecksumType>COMPOSITE</ChecksumType>\
         </CompleteMultipartUploadResult>",
        encode(&composite)
    );

    let response = match failure {
        Failure::LostCreateAndCompletion => String::new(),
        Failure::CompletionConflict => xml(
            "409 Conflict",
            "Retry-After: 600\r\n",
            "<Error><Code>ConditionalRequestConflict</Code></Error>",
        ),
        Failure::LostPart | Failure::ExpiredUpload => {
            xml("200 OK", "x-amz-version-id: v2\r\n", &complete)
        }
    };

    let request = respond(listener, &response)?;
    assert!(request.starts_with("POST ") && request.contains("uploadId=owned"));
    assert!(request.contains("if-none-match: *"));

    if lose_replies {
        return reconcile(listener, token);
    }

    cleanup("owned")
}

fn run(failure: Failure) -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let mut settings = options(&directory);
        settings.capacity_bytes = Some(6 << 20);
        let mut store = S3Connection::open(settings.clone()).await?;
        store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;
        let mut bytes = vec![b'a'; FIRST];
        bytes.push(b'b');
        let length = u64::try_from(bytes.len())?;

        let input = Arc::new(Submission {
            completion: None,
            delivery_id: "job".into(),
            key: "photo".into(),
            length,
            representation: encode_fields(&Representation::default(), &UserMetadata::default())?,
            part_bytes: u64::try_from(FIRST)?,
        });

        let operation = Arc::new(store.local.admit()?);
        let source = Source::Stream(Box::pin(io::Cursor::new(bytes)));
        let verifier = PayloadVerifier::new(
            Some(length),
            DELIVERY_MAX_BYTES,
            ChecksumAlgorithm::Sha256,
            ExpectedDigests::default(),
        )?;

        store
            .accept(&operation, input, verifier, source, || {
                Ok(ExpectedDigests::default())
            })
            .await?;
        drop(operation);

        let origin = tokio::task::spawn_blocking(move || respond_to_upload(&listener, failure));
        let lose_replies = failure == Failure::LostCreateAndCompletion;

        let worker = store.start_delivery().await?;

        if failure == Failure::CompletionConflict {
            origin.await??;
            worker.close().await?;
            let receipt = store.get_delivery("job".into()).await?;
            let next = receipt.next_attempt_at.ok_or("no retry")?;
            assert_eq!(receipt.state, DeliveryState::RetryScheduled);
            assert_eq!(receipt.attempts, 1);
            assert!(receipt.local_available);
            assert_eq!(next.get() - receipt.updated_at.get(), 600_000);
            store.close().await?;
            return TestResult::Ok(());
        }

        let summary = store.flush_deliveries(25_000).await?;
        let receipt = store.get_delivery("job".into()).await?;
        assert!(summary.complete, "{:?}", receipt.last_error_code);
        origin.await??;
        assert_eq!(receipt.version_id.as_deref(), Some("v2"));
        assert_eq!(receipt.attempts, if lose_replies { 3 } else { 2 });
        assert!(!receipt.local_available);

        if !lose_replies {
            tokio::time::timeout(std::time::Duration::from_secs(5), async {
                while store.get_delivery("job".into()).await?.cleanup_pending {
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }

                TestResult::Ok(())
            })
            .await??;
        }

        worker.close().await?;
        store.close().await?;

        let store = S3Connection::open(settings).await?;
        let receipt = store.get_delivery("job".into()).await?;
        assert_eq!(receipt.state, crate::s3::DeliveryState::Confirmed);
        assert_eq!(receipt.orphan_risk, lose_replies);
        assert_eq!(receipt.cleanup_pending, lose_replies);
        assert_eq!(store.get_cache_stats().await?.delivery_bytes, 0);
        store.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}

#[test]
fn lost_part_resumes_only_the_owned_manifest_and_verifies_cleanup() -> TestResult {
    run(Failure::LostPart)
}

#[test]
fn lost_create_and_completion_keep_orphan_and_cleanup_evidence_after_object_proof() -> TestResult {
    run(Failure::LostCreateAndCompletion)
}

#[test]
fn missing_upload_at_first_completion_restarts_without_an_object_read() -> TestResult {
    run(Failure::ExpiredUpload)
}

#[test]
fn completion_conflict_honors_retry_after_when_restarting_the_upload() -> TestResult {
    run(Failure::CompletionConflict)
}
