//! Exercise real routing, authentication, dispatch and worker results.

use serde_json::json;

use super::*;
use crate::testing::{Controller, Delivery, Effect, Error, Filter, Outcome, Rule};

fn observe(fixture: &mut Fixture<'_>) -> std::io::Result<Controller> {
    let controller = Controller::default();

    let mut service = Service::new(
        fixture.connection.clone(),
        Some(Arc::clone(&fixture.bootstrap)),
    )?;

    service.controller = Some(controller.clone());
    fixture.service = Arc::new(service);
    Ok(controller)
}

fn owner(method: &str, path: &str, body: &str, headers: &[(&str, &str)]) -> Vec<u8> {
    signed_request(method, path, body, headers, "header", "probe-bootstrap")
}

fn lose_put(controller: &Controller, key: &str) {
    let rule = Rule::from_value(&json!({
        "id":"first",
        "match":{"operation":"PutObject", "bucket":"photos", "key":key},
        "action":{"type":"loseResponse"}
    }))
    .unwrap();

    controller.arm(rule).unwrap();
}

#[test]
fn only_valid_bootstrap_dispatch_claims_the_exact_decoded_key() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;
        let key = "hidden+//%2F";
        let path = "/photos/hidden+//%252F";

        lose_put(&controller, key);

        let bad = signed(
            "PUT",
            path,
            "header",
            "probe-bootstrap",
            "wrong",
            "us-east-1",
            "s3",
            "",
        );

        status(&fixture.exchange(&bad)?, 403);

        let expired = signed_request("PUT", path, "", &[], "expired", "probe-bootstrap");
        status(&fixture.exchange(&expired)?, 403);
        let app = fixture.exchange(&request("PUT", path, "app", &[]))?;
        status(&app, 200);

        let invalid = owner("PUT", path, "invalid", &[("if-none-match", "wrong")]);
        status(&fixture.exchange(&invalid)?, 400);
        assert_eq!(controller.verify().unwrap().rules[0].claimed, 0);

        let put = owner(
            "PUT",
            &format!("{path}?x-id=PutObject"),
            "body-sentinel",
            &[("x-amz-meta-private", "metadata-sentinel")],
        );

        let (response, transport) = fixture.exchange_outcome(&put)?;
        assert_eq!(response, "");
        assert_eq!(transport.unwrap_err().to_string(), "HTTP connection failed");

        let conflict = fixture.exchange(&owner(
            "PUT",
            path,
            "replacement",
            &[("if-none-match", "*")],
        ))?;

        status(&conflict, 412);
        assert_eq!(bytes(fixture, key), b"body-sentinel");

        let filter = Filter {
            operation: Some("PutObject".into()),
            bucket: Some("photos".into()),
            key: Some(key.into()),
            ..Filter::default()
        };

        let page = controller.events(&filter).unwrap();
        assert_eq!(page.items.len(), 4);
        assert_eq!(page.items[0].outcome, Some(Outcome::Committed));

        assert_eq!(
            page.items[0].request_id.as_deref(),
            Some(response_request_id(&app))
        );

        assert_eq!(page.items[1].outcome, Some(Outcome::NotCommitted));

        let committed = &page.items[2];
        assert_eq!(committed.request_id.as_ref().unwrap().len(), 32);
        assert_ne!(committed.request_id, page.items[0].request_id);
        assert_eq!(committed.rule_id.as_deref(), Some("first"));
        assert_eq!(committed.status, Some(200));
        assert_eq!(committed.delivery, Delivery::Suppressed);
        assert_eq!(committed.effect, Some(Effect::Applied));
        assert_eq!(committed.outcome, Some(Outcome::Committed));

        let rejected = &page.items[3];
        assert_eq!(rejected.status, Some(412));
        assert_eq!(rejected.error_code.as_deref(), Some("PreconditionFailed"));
        assert_eq!(rejected.outcome, Some(Outcome::NotCommitted));
        assert!(rejected.rule_id.is_none());

        let all = controller.events(&Filter::default()).unwrap();
        assert_eq!(all.items.len(), 6);

        assert_eq!(
            all.items[0].error_code.as_deref(),
            Some("SignatureDoesNotMatch")
        );

        assert_eq!(all.items[0].operation, "Unknown");
        let snapshot = controller.verify().unwrap();
        assert_eq!(snapshot.error, None);
        assert_eq!(snapshot.rules[0].missed, 0);

        let debug = format!("{all:?}");

        for sentinel in [
            "hidden",
            "metadata-sentinel",
            "body-sentinel",
            "probe-bootstrap",
            SECRET,
            "Signature=",
        ] {
            assert!(!debug.contains(sentinel));
        }

        Ok(())
    })
}

#[test]
fn rejected_and_unrelated_requests_leave_the_next_presigned_put_eligible() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;
        lose_put(&controller, "object");
        let path = "/photos/object";
        let anonymous = b"PUT /photos/object HTTP/1.1\r\nhost: localhost\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";

        status(&fixture.exchange(anonymous)?, 403);

        status(
            &fixture.exchange(&owner("PUT", "/photos/other", "abc", &[]))?,
            200,
        );

        for (name, value, expected) in [
            ("x-amz-copy-source", "/photos/other", 200),
            ("x-amz-storage-class", "GLACIER", 501),
            ("content-md5", "invalid", 400),
        ] {
            let request = owner("PUT", path, "", &[(name, value)]);
            status(&fixture.exchange(&request)?, expected);
        }

        let acl = owner("PUT", "/photos/object?acl", "", &[]);
        status(&fixture.exchange(&acl)?, 501);
        assert_eq!(controller.verify().unwrap().rules[0].claimed, 0);

        let put = signed_request("PUT", path, "", &[], "query", "probe-bootstrap");
        let (response, transport) = fixture.exchange_outcome(&put)?;
        assert_eq!(response, "");
        assert!(transport.is_err());
        assert_eq!(bytes(fixture, "object"), b"");
        assert_eq!(controller.verify().unwrap().error, None);
        Ok(())
    })
}

#[test]
fn committed_put_settles_on_peer_close_late_error_or_suppression() -> TestResult {
    with_fixture(|fixture| {
        for mode in ["disconnect", "late-error", "suppress"] {
            report_case(format_args!("mode={mode}"));
            let controller = observe(fixture)?;
            lose_put(&controller, mode);
            let (arrived, mut release) = controller.pause_put_output();
            let raw = owner("PUT", &format!("/photos/{mode}"), "published", &[]);

            fixture.runtime.block_on(async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                let mut client = tokio::net::TcpStream::connect(listener.local_addr()?).await?;
                let (server, _) = listener.accept().await?;
                client.write_all(&raw).await?;

                let peer = async {
                    arrived.await.unwrap();
                    let busy = controller.verify().unwrap();
                    assert_eq!(busy.error, Some(Error::Busy(1)));
                    assert_eq!(busy.rules[0].claimed, 1);
                    assert_eq!(busy.rules[0].applied, 0);
                    assert_eq!(busy.rules[0].missed, 0);
                    assert_eq!(controller.events(&Filter::default()).unwrap().through, 0);

                    if mode == "disconnect" {
                        drop(client);

                        // Wait for Hyper to drop the service future while the
                        // reply is still held at the publication checkpoint.
                        release.closed().await;
                        return;
                    }

                    let result = if mode == "late-error" {
                        Err(s3s::s3_error!(InternalError))
                    } else {
                        Ok(())
                    };

                    release.send(result).unwrap();
                    let mut response = String::new();
                    client.read_to_string(&mut response).await.unwrap();

                    if mode == "late-error" {
                        status(&response, 500);
                        assert!(response.contains("<Code>InternalError</Code>"));
                    } else {
                        assert_eq!(response, "");
                    }
                };

                let ((), transport) = tokio::time::timeout(
                    Duration::from_secs(10),
                    futures_util::future::join(peer, fixture.service.serve(server)),
                )
                .await?;

                assert_eq!(transport.is_ok(), mode == "late-error");
                Ok::<_, Box<dyn std::error::Error>>(())
            })?;

            assert_eq!(bytes(fixture, mode), b"published");
            let page = controller.events(&Filter::default()).unwrap();
            assert_eq!(page.in_flight, 0);
            assert_eq!(page.items.len(), 1);
            let event = &page.items[0];
            assert_eq!(event.outcome, Some(Outcome::Committed));
            let snapshot = controller.verify().unwrap();
            let counts = &snapshot.rules[0];
            assert_eq!(counts.claimed, 1);

            if mode == "suppress" {
                assert_eq!(event.status, Some(200));
                assert_eq!(event.delivery, Delivery::Suppressed);
                assert_eq!(event.effect, Some(Effect::Applied));
                assert_eq!((counts.applied, counts.missed), (1, 0));
                assert_eq!(snapshot.error, None);
            } else {
                assert_eq!(event.effect, Some(Effect::Missed));
                assert_eq!((counts.applied, counts.missed), (0, 1));
                assert_eq!(snapshot.error, Some(Error::UnmetRules));

                if mode == "late-error" {
                    assert_eq!(event.status, Some(500));
                    assert_eq!(event.error_code.as_deref(), Some("InternalError"));
                    assert_eq!(event.delivery, Delivery::Response);
                } else {
                    assert_eq!(event.status, None);
                    assert_eq!(event.delivery, Delivery::Aborted);
                }
            }
        }

        Ok(())
    })
}

#[test]
fn presigned_reads_head_failures_and_quiet_batches_keep_native_facts() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;

        arm(
            &controller,
            "read",
            "GetObject",
            &json!({"type": "delay", "ms": 1}),
        );

        status(
            &fixture.exchange(&owner("HEAD", "/photos/missing", "", &[]))?,
            404,
        );

        status(
            &fixture.exchange(&owner("PUT", "/photos/data", "abc", &[]))?,
            200,
        );

        status(
            &fixture.exchange(&owner("PUT", "/photos/empty", "", &[]))?,
            200,
        );

        for key in ["data", "empty"] {
            let get = signed_request(
                "GET",
                &format!("/photos/{key}"),
                "",
                &[],
                "query",
                "probe-bootstrap",
            );

            status(&fixture.exchange(&get)?, 200);
        }

        let copy = owner(
            "PUT",
            "/photos/copy",
            "",
            &[("x-amz-copy-source", "/photos/data")],
        );

        status(&fixture.exchange(&copy)?, 200);

        let batch = deletion::batch_request(
            concat!(
                "<Delete><Quiet>true</Quiet><Object><Key>data</Key></Object>",
                "<Object><Key>copy</Key><ETag>wrong</ETag></Object></Delete>"
            ),
            "crc32",
            &[],
        );

        let response = fixture.exchange(&batch)?;
        status(&response, 200);
        assert!(!response.contains("<Deleted>"));
        assert!(response.contains("<Error>"));

        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.in_flight, 0);
        assert_eq!(page.items.len(), 7);
        assert_eq!(page.items[0].error_code.as_deref(), Some("NoSuchKey"));
        assert_eq!(page.items[0].outcome, None);
        assert_eq!(page.items[3].rule_id.as_deref(), Some("read"));

        for event in &page.items[3..5] {
            assert_eq!(event.delivery, Delivery::Response);
            assert_eq!(event.outcome, None);
        }

        assert_eq!(page.items[5].operation, "CopyObject");
        assert_eq!(page.items[5].outcome, Some(Outcome::Committed));
        assert_eq!(page.items[6].outcome, Some(Outcome::Partial));
        assert_eq!(page.items[6].error_code, None);
        Ok(())
    })
}

#[test]
fn multipart_claims_follow_part_and_envelope_validation() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;

        for (id, target) in [
            (
                "part",
                json!({"operation": "UploadPart", "bucket": "photos", "partNumber": 2}),
            ),
            (
                "complete",
                json!({"operation": "CompleteMultipartUpload", "bucket": "photos"}),
            ),
        ] {
            let rule = Rule::from_value(&json!({
                "id": id,
                "match": target,
                "action": {"type": "loseResponse"},
            }))
            .unwrap();

            controller.arm(rule).unwrap();
        }

        let created = fixture.exchange(&owner("POST", "/photos/key?uploads", "", &[]))?;
        status(&created, 200);

        let upload = upload_id(&created);
        let path = format!("/photos/key?uploadId={upload}");
        let part = format!("{path}&partNumber=2");

        status(
            &fixture.exchange(&owner(
                "PUT",
                "/photos/key?uploadId=bad&partNumber=2",
                "",
                &[],
            ))?,
            404,
        );

        status(
            &fixture.exchange(&owner("PUT", &format!("{path}&partNumber=1"), "abc", &[]))?,
            200,
        );

        status(
            &fixture.exchange(&owner(
                "PUT",
                &part,
                "",
                &[("x-amz-copy-source", "/photos/missing")],
            ))?,
            404,
        );

        status(
            &fixture.exchange(&owner("POST", &path, "<CompleteMultipartUpload/>", &[]))?,
            400,
        );

        assert!(
            controller
                .verify()
                .unwrap()
                .rules
                .iter()
                .all(|rule| rule.claimed == 0)
        );

        let (reply, result) = fixture.exchange_outcome(&owner("PUT", &part, "abc", &[]))?;
        assert!(reply.is_empty(), "received a suppressed response");
        assert!(result.is_err());

        for (number, expected) in [(3, 400), (1, 200)] {
            let body = format!(
                "<CompleteMultipartUpload><Part><PartNumber>{number}</PartNumber>\
                 <ETag>\"900150983cd24fb0d6963f7d28e17f72\"</ETag></Part></CompleteMultipartUpload>"
            );

            status(
                &fixture.exchange(&owner("POST", &path, &body, &[]))?,
                expected,
            );
        }

        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.items.len(), 8);
        assert_eq!(page.items[2].part_number, Some(1));
        assert_eq!(page.items[3].operation, "UploadPartCopy");
        assert_eq!(page.items[3].part_number, Some(2));
        assert_eq!(page.items[5].rule_id.as_deref(), Some("part"));
        assert_eq!(page.items[6].rule_id.as_deref(), Some("complete"));
        assert_eq!(page.items[6].effect, Some(Effect::Missed));
        assert_eq!(page.items[6].error_code.as_deref(), Some("InvalidPart"));
        assert_eq!(page.items[6].outcome, Some(Outcome::NotCommitted));
        assert!(page.items[7].rule_id.is_none());
        assert_eq!(page.items[7].outcome, Some(Outcome::Committed));
        assert!(!format!("{page:?}").contains(upload));

        let snapshot = controller.verify().unwrap();
        assert_eq!(snapshot.error, Some(crate::testing::Error::UnmetRules));
        assert_eq!(snapshot.rules[1].missed, 1);

        controller.begin_close();
        let frozen = controller.finish();
        assert_eq!(frozen.error, snapshot.error);
        assert_eq!(frozen.rules, snapshot.rules);
        Ok(())
    })
}

#[test]
fn form_tags_and_bucket_configuration_report_mutations_without_matching() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;

        let rule = Rule::from_value(&json!({
            "id":"write",
            "match":{"operation":"PutObject", "bucket":"photos"},
            "action":{"type":"loseResponse"}
        }))
        .unwrap();

        controller.arm(rule).unwrap();

        status(&fixture.exchange(&form("valid"))?, 204);

        let tags =
            "<Tagging><TagSet><Tag><Key>hidden</Key><Value>secret</Value></Tag></TagSet></Tagging>";

        let path = "/photos/album/a.txt?tagging";
        status(&fixture.exchange(&owner("PUT", path, tags, &[]))?, 200);
        status(&fixture.exchange(&owner("DELETE", path, "", &[]))?, 204);

        let block = "<PublicAccessBlockConfiguration><BlockPublicPolicy>false</BlockPublicPolicy></PublicAccessBlockConfiguration>";
        let path = "/photos?publicAccessBlock";
        status(&fixture.exchange(&owner("PUT", path, block, &[]))?, 200);
        status(&fixture.exchange(&owner("DELETE", path, "", &[]))?, 204);

        let page = controller.events(&Filter::default()).unwrap();

        let operations = [
            "PostObject",
            "PutObjectTagging",
            "DeleteObjectTagging",
            "PutPublicAccessBlock",
            "DeletePublicAccessBlock",
        ];

        assert_eq!(page.items.len(), operations.len());

        for (event, name) in page.items.iter().zip(operations) {
            assert_eq!(event.operation, name);
            assert_eq!(event.outcome, Some(Outcome::Committed));
            assert!(event.rule_id.is_none());
        }

        let filter = Filter {
            key: Some("album/a.txt".into()),
            bucket: Some("photos".into()),
            ..Filter::default()
        };

        assert_eq!(controller.events(&filter).unwrap().items.len(), 3);
        assert_eq!(controller.verify().unwrap().rules[0].claimed, 0);
        assert!(!format!("{page:?}").contains("hidden"));
        Ok(())
    })
}

fn arm(controller: &Controller, id: &str, operation: &str, action: &serde_json::Value) {
    let rule = Rule::from_value(&json!({
        "id": id,
        "match": {"operation": operation, "bucket": "photos"},
        "action": action,
    }))
    .unwrap();

    controller.arm(rule).unwrap();
}

fn upload_id(response: &str) -> &str {
    response
        .split_once("<UploadId>")
        .unwrap()
        .1
        .split_once("</UploadId>")
        .unwrap()
        .0
}

const COMPLETE: &str = concat!(
    "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber>",
    "<ETag>\"900150983cd24fb0d6963f7d28e17f72\"</ETag></Part></CompleteMultipartUpload>"
);

#[test]
fn rejection_precedes_reservation_and_delay_preserves_each_operation() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;

        let cors = concat!(
            "<CORSConfiguration><CORSRule><AllowedOrigin>https://app.example</AllowedOrigin>",
            "<AllowedMethod>HEAD</AllowedMethod><AllowedMethod>PUT</AllowedMethod>",
            "<AllowedMethod>POST</AllowedMethod><AllowedMethod>GET</AllowedMethod>",
            "<AllowedMethod>DELETE</AllowedMethod></CORSRule></CORSConfiguration>"
        );

        status(
            &fixture.exchange(&owner("PUT", "/photos?cors", cors, &[]))?,
            200,
        );

        let created = fixture.exchange(&owner("POST", "/photos/abort?uploads", "", &[]))?;
        let abort = format!("/photos/abort?uploadId={}", upload_id(&created));
        let created = fixture.exchange(&owner("POST", "/photos/key?uploads", "", &[]))?;
        let complete = format!("/photos/key?uploadId={}", upload_id(&created));
        let part = format!("{complete}&partNumber=1");
        let target = "/photos/object";

        let reservations = || {
            fixture.database.query_row(
                "SELECT coalesce(max(seq), 0) FROM sqlite_sequence WHERE name = 'blobs'",
                [],
                |row| row.get::<_, i64>(0),
            )
        };

        for (operation, method, path, body, expected) in [
            ("PutObject", "PUT", target, "data", 200),
            ("GetObject", "GET", target, "", 200),
            ("HeadObject", "HEAD", target, "", 200),
            ("DeleteObject", "DELETE", target, "", 204),
            (
                "CreateMultipartUpload",
                "POST",
                "/photos/new?uploads",
                "",
                200,
            ),
            ("UploadPart", "PUT", &part, "abc", 200),
            ("CompleteMultipartUpload", "POST", &complete, COMPLETE, 200),
            ("AbortMultipartUpload", "DELETE", &abort, "", 204),
        ] {
            report_case(format_args!("operation={operation}"));
            let reject = format!("reject-{operation}");
            let delay = format!("delay-{operation}");
            let fail = json!({"type": "fail", "code": "SlowDown"});
            arm(&controller, &reject, operation, &fail);

            arm(
                &controller,
                &delay,
                operation,
                &json!({"type": "delay", "ms": 5}),
            );

            let before = reservations()?;
            let raw = owner(method, path, body, &[("origin", "https://app.example")]);
            let response = fixture.exchange(&raw)?;
            status(&response, 503);
            assert!(response.contains("access-control-allow-origin: https://app.example"));
            assert_eq!(reservations()?, before);

            if method == "HEAD" {
                assert!(response.ends_with("\r\n\r\n"));
            } else {
                assert!(response.contains("<Code>SlowDown</Code>"));
            }

            status(&fixture.exchange(&raw)?, expected);

            let page = controller
                .events(&Filter {
                    operation: Some(operation.into()),
                    ..Filter::default()
                })
                .unwrap();

            let [failed, waited] = page.items.last_chunk::<2>().unwrap();

            assert_eq!(
                failed.request_id.as_deref(),
                Some(response_request_id(&response))
            );

            assert_eq!(failed.rule_id.as_deref(), Some(reject.as_str()));
            assert_eq!(failed.status, Some(503));
            assert_eq!(failed.error_code.as_deref(), Some("SlowDown"));
            assert_eq!(failed.delay_ms, None);
            assert_eq!(waited.rule_id.as_deref(), Some(delay.as_str()));
            assert_eq!(waited.status, Some(expected));
            assert!((5..=waited.duration_ms).contains(&waited.delay_ms.unwrap()));

            for item in [failed, waited] {
                assert_eq!(item.effect, Some(Effect::Applied));
                assert_eq!(item.delivery, Delivery::Response);
            }

            let mutation = !matches!(method, "GET" | "HEAD");
            assert_eq!(failed.outcome, mutation.then_some(Outcome::NotCommitted));
            assert_eq!(waited.outcome, mutation.then_some(Outcome::Committed));
        }

        assert_eq!(bytes(fixture, "key"), b"abc");

        arm(
            &controller,
            "conditional",
            "PutObject",
            &json!({"type": "delay", "ms": 1}),
        );

        let conditional = owner("PUT", "/photos/key", "other", &[("if-none-match", "*")]);
        status(&fixture.exchange(&conditional)?, 412);
        assert_eq!(bytes(fixture, "key"), b"abc");
        assert_eq!(controller.verify().unwrap().error, None);
        Ok(())
    })
}

#[test]
fn multipart_creation_part_and_completion_withhold_every_final_byte() -> TestResult {
    with_fixture(|fixture| {
        let controller = observe(fixture)?;

        for operation in [
            "CreateMultipartUpload",
            "UploadPart",
            "CompleteMultipartUpload",
        ] {
            arm(
                &controller,
                operation,
                operation,
                &json!({"type": "loseResponse"}),
            );
        }

        let create = owner("POST", "/photos/key?uploads", "", &[]);
        let (reply, result) = fixture.exchange_outcome(&create)?;
        assert!(reply.is_empty() && result.is_err());
        let uploads = fixture.exchange(&owner("GET", "/photos?uploads", "", &[]))?;
        let target = format!("/photos/key?uploadId={}", upload_id(&uploads));
        let part = owner("PUT", &format!("{target}&partNumber=1"), "abc", &[]);
        let (reply, result) = fixture.exchange_outcome(&part)?;
        assert!(reply.is_empty() && result.is_err());
        let parts = fixture.exchange(&owner("GET", &target, "", &[]))?;
        assert!(parts.contains("<PartNumber>1</PartNumber>"));
        let head = owner("HEAD", "/photos/key", "", &[]);
        status(&fixture.exchange(&head)?, 404);
        let complete = owner("POST", &target, COMPLETE, &[]);
        let (reply, result) = fixture.exchange_outcome(&complete)?;
        assert!(reply.is_empty() && result.is_err());
        assert_eq!(bytes(fixture, "key"), b"abc");
        status(&fixture.exchange(&complete)?, 404);

        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.items[2].part_number, Some(1));

        for index in [0, 2, 5] {
            let item = &page.items[index];
            assert_eq!(item.status, Some(200));
            assert_eq!(item.effect, Some(Effect::Applied));
            assert_eq!(item.delivery, Delivery::Suppressed);
            assert_eq!(item.outcome, Some(Outcome::Committed));
        }

        assert_eq!(controller.verify().unwrap().error, None);
        Ok(())
    })
}
