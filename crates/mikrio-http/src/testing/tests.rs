use std::pin::Pin;
use std::sync::Barrier;
use std::task::{Context, Poll, Waker};

use futures_util::FutureExt;
use hyper::body::{Body, Bytes, Frame, SizeHint};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::*;

const LOST: &[u8] = include_bytes!("../../../../examples/scenarios/lost-write.json");
const RETRY: &[u8] = include_bytes!("../../../../examples/scenarios/retry.json");
const MULTIPART: &[u8] = include_bytes!("../../../../examples/scenarios/multipart.json");

#[test]
fn shared_scenarios_validate_and_arm_all_rules() {
    for (bytes, count) in [(LOST, 1), (RETRY, 1), (MULTIPART, 3)] {
        let value: Value = serde_json::from_slice(bytes).unwrap();
        let parsed = Scenario::from_value(&value).unwrap();
        let scenario = Scenario::parse(bytes).unwrap();
        assert_eq!(parsed.rules.len(), count);
        assert_eq!(scenario.rules.len(), count);
        let controller = Controller::default();

        for rule in scenario.rules {
            controller.arm(rule).unwrap();
        }

        assert_eq!(controller.verify().unwrap().rules.len(), count);
    }

    let rules = Scenario::parse(MULTIPART).unwrap().rules;
    assert_eq!(rules[0].action, Action::Delay(250));
    assert_eq!(rules[0].part_number, Some(1));
    assert_eq!(rules[1].action, Action::Fail(Failure::SlowDown));
    assert_eq!(rules[1].times, 2);
    assert_eq!(rules[2].action, Action::LoseResponse);
    assert_eq!(rules[2].times, 1);
}

#[test]
fn raw_documents_require_unique_decoded_names_one_root_and_bounded_containers() {
    for bytes in [
        br#"{"schemaVersion":1,"schema\u0056ersion":1}"#.as_slice(),
        br#"{"schemaVersion":1, "rules":[{
            "id":"a", "\u0069d":"b",
            "match":{"operation":"PutObject", "bucket":"photos"},
            "action":{"type":"loseResponse"}
        }]}"#,
        br#"{"schemaVersion":1}{}"#,
        br#"{"schemaVersion":1.00000000000000001}"#,
        br#"{"schemaVersion":0.99999999999999999}"#,
        br#"{"schemaVersion":1e2147483647}"#,
        br#"{"schemaVersion":"1"}"#,
        b"[]",
        b"\xff",
    ] {
        assert_eq!(Scenario::parse(bytes).err(), Some(Error::InvalidScenario));
    }

    for number in ["1.0", "0.001e3", "1000e-3", "1.00E+0"] {
        let document = format!(r#"{{"schemaVersion":{number}}}"#);
        assert!(Scenario::parse(document.as_bytes()).is_ok(), "{number}");
    }

    let mut bytes = br#"{"schemaVersion":1.0}"#.to_vec();
    bytes.resize(256 * 1024, b' ');
    assert!(Scenario::parse(&bytes).is_ok());
    bytes.push(b' ');
    assert_eq!(Scenario::parse(&bytes).err(), Some(Error::InvalidScenario));

    for depth in [16, 17] {
        let nested = format!(r#"{}"value"{}"#, "[".repeat(depth), "]".repeat(depth));
        assert_eq!(json::parse(nested.as_bytes()).is_ok(), depth == 16);
    }
}

#[test]
fn semantic_rejections_are_identical_for_documents_and_parsed_values() {
    let source: Value = serde_json::from_slice(LOST).unwrap();
    let rule = &source["rules"][0];

    for (path, replacement) in [
        ("/schemaVersion", json!(true)),
        ("/schemaVersion", json!(2)),
        ("/buckets", json!(["reports", "reports"])),
        ("/buckets/0", json!("xn--photos")),
        ("/rules/0/id", json!("a".repeat(49))),
        ("/rules/0/id", json!("1id")),
        ("/rules/0/id", json!("é")),
        ("/rules/0/match/key", json!("../42")),
        ("/rules/0/match/key", json!("é".repeat(513))),
        ("/rules/0/match/key", Value::Null),
        ("/rules/0/match/operation", json!("GetObject")),
        ("/rules/0/match/operation", json!("CopyObject")),
        ("/rules/0/action", json!({"type":"loseResponse", "ms":1})),
        (
            "/rules/0/action",
            json!({"type":"fail", "code":"AccessDenied"}),
        ),
        ("/rules/0/action", json!({"type":"delay", "ms":0})),
        ("/rules/0/action", json!({"type":"delay", "ms":5001})),
        ("/rules/0/action", json!({"type":"delay", "ms":1.5})),
        ("/rules/0/action", json!({"type":"delay", "ms":true})),
        ("/rules/0/action", json!({"type":"fail"})),
        ("/rules/0/action", json!({"type":"unknown"})),
    ] {
        let mut value = source.clone();
        *value.pointer_mut(path).unwrap() = replacement;
        assert_invalid(&value, Error::InvalidScenario);
    }

    for (name, value) in [
        ("times", json!(0)),
        ("times", json!(1001)),
        ("extra", json!(1)),
    ] {
        let mut changed = source.clone();
        changed["rules"][0][name] = value;
        assert_invalid(&changed, Error::InvalidScenario);
    }

    for (name, value) in [("prefix", json!("x")), ("partNumber", json!(1))] {
        let mut changed = source.clone();
        changed["rules"][0]["match"][name] = value;
        assert_invalid(&changed, Error::InvalidScenario);
    }

    assert_invalid(
        &json!({"schemaVersion":1, "rules":[rule, rule]}),
        Error::DuplicateRule,
    );
}

fn assert_invalid(value: &Value, expected: Error) {
    assert_eq!(Scenario::from_value(value).err(), Some(expected));

    assert_eq!(
        Scenario::parse(&serde_json::to_vec(value).unwrap()).err(),
        Some(expected)
    );
}

#[test]
fn failed_registration_preserves_existing_rules_at_the_limit() {
    let mut rule = json!({
        "id":"a".repeat(48),
        "match":{"operation":"UploadPart", "bucket":"photos", "prefix":"../", "partNumber":10000.0},
        "action":{"type":"delay", "ms":5000.0},
        "times":1000.0
    });

    assert!(Rule::from_value(&rule).is_ok());
    rule["match"]["prefix"] = json!("é".repeat(512));
    assert!(Rule::from_value(&rule).is_ok());
    rule["match"]["prefix"] = json!("é".repeat(513));
    assert!(Rule::from_value(&rule).is_err());
    rule["match"].as_object_mut().unwrap().remove("prefix");

    for number in [0, 10001] {
        rule["match"]["partNumber"] = json!(number);
        assert!(Rule::from_value(&rule).is_err());
    }

    rule["match"]["partNumber"] = json!(1);
    let mut scenario = Scenario::default();
    let controller = Controller::default();

    for index in 0..128 {
        rule["id"] = json!(format!("rule-{index}"));
        let next = Rule::from_value(&rule).unwrap();
        controller.state().register(next.clone()).unwrap();
        scenario.rules.push(next);
    }

    assert!(scenario.validate().is_ok());

    assert_eq!(
        controller.state().register(scenario.rules[0].clone()),
        Err(Error::DuplicateRule)
    );

    rule["id"] = json!("last");
    let last = Rule::from_value(&rule).unwrap();

    assert_eq!(
        controller.state().register(last.clone()),
        Err(Error::InvalidScenario)
    );

    scenario.rules.push(last);
    assert_eq!(scenario.validate(), Err(Error::InvalidScenario));
    assert_eq!(controller.verify().unwrap().rules.len(), 128);
}

fn start(controller: &Controller, operation: &str, key: &str) -> (Guard, Record) {
    let mut request = http::Request::new(());
    let guard = Guard::enter(controller, &mut request);
    let record = request.extensions().get::<Record>().unwrap().clone();
    record.route(operation, Some("photos"), Some(key));
    record.mark_eligible();
    (guard, record)
}

fn loss_rule() -> Rule {
    let mut rule = Scenario::parse(LOST).unwrap().rules.remove(0);
    rule.bucket = "photos".into();
    rule
}

fn put_response(guard: &Guard) -> s3s::HttpResponse {
    let id = s3s::service::RequestId(42);
    guard.identify(id);
    let mut response = http::Response::new(s3s::Body::empty());
    response.headers_mut().insert("x-amz-request-id", id.into());
    response
}

#[test]
fn concurrent_admission_reserves_exactly_three_claims() {
    let controller = Controller::default();
    let mut rule = loss_rule();
    rule.times = 3;
    controller.arm(rule).unwrap();
    assert_eq!(controller.verify().unwrap().error, Some(Error::UnmetRules));
    let barrier = Barrier::new(32);

    std::thread::scope(|scope| {
        let mut requests = Vec::new();

        for _ in 0..32 {
            requests.push(scope.spawn(|| {
                let (guard, record) = start(&controller, "PutObject", "42");
                let mut response = put_response(&guard);
                barrier.wait();
                record.dispatch().now_or_never().unwrap().unwrap();
                record.result(&Ok(()));
                record.upload_succeeded();

                guard
                    .respond(&mut response)
                    .now_or_never()
                    .unwrap()
                    .is_err()
            }));
        }

        let withheld = requests.into_iter().map(|request| request.join().unwrap());
        assert_eq!(withheld.filter(|lost| *lost).count(), 3);
    });

    let page = controller.events(&Filter::default()).unwrap();
    assert_eq!(page.items.len(), 32);

    for event in page.items {
        assert_eq!(event.rule_id.is_some(), event.attempt <= 3);
        assert_eq!(event.delivery == Delivery::Suppressed, event.attempt <= 3);
    }

    let snapshot = controller.verify().unwrap();
    assert_eq!(snapshot.error, None);
    assert_eq!(snapshot.rules[0].claimed, 3);
    assert_eq!(snapshot.rules[0].applied, 3);

    for _ in 0..1025 {
        drop(start(&controller, "HeadObject", "other"));
    }

    let mut filter = Filter {
        rule_id: Some("unused".into()),
        ..Filter::default()
    };

    assert_eq!(controller.events(&filter).unwrap_err(), Error::TraceGap(34));
    filter.after = 33;
    let page = controller.events(&filter).unwrap();
    assert_eq!((page.dropped, page.next, page.through), (33, 1057, 1057));
    assert!(page.items.is_empty());
    assert_eq!(controller.verify().unwrap().rules, snapshot.rules);
}

#[test]
fn overlapping_rules_keep_admission_order_and_missed_claims_are_permanent() {
    let controller = Controller::default();
    let mut rule = loss_rule();
    rule.key = None;
    rule.prefix = Some("photos/".into());
    controller.arm(rule.clone()).unwrap();

    let (other, record) = start(&controller, "PutObject", "photos2/item");
    record.dispatch().now_or_never().unwrap().unwrap();
    drop(other);

    let (first, record) = start(&controller, "PutObject", "photos/item");
    record.dispatch().now_or_never().unwrap().unwrap();
    rule.id = "second".into();
    controller.arm(rule).unwrap();

    let (second, record) = start(&controller, "PutObject", "photos/item");
    let mut response = put_response(&second);
    record.dispatch().now_or_never().unwrap().unwrap();
    record.result(&Ok(()));
    record.upload_succeeded();

    assert!(
        second
            .respond(&mut response)
            .now_or_never()
            .unwrap()
            .is_err()
    );

    assert_eq!(controller.verify().unwrap().error, Some(Error::Busy(1)));
    drop(first);

    let (retry, record) = start(&controller, "PutObject", "photos/item");
    record.dispatch().now_or_never().unwrap().unwrap();
    drop(retry);

    let mut filter = Filter {
        bucket: Some("photos".into()),
        key: Some("photos/item".into()),
        limit: Some(1),
        ..Filter::default()
    };

    let page = controller.events(&filter).unwrap();
    assert_eq!((page.next, page.through, page.in_flight), (2, 4, 0));
    assert_eq!(page.items[0].attempt, 3);
    assert_eq!(page.items[0].rule_id.as_deref(), Some("second"));
    assert_eq!(page.items[0].effect, Some(Effect::Applied));

    filter.after = page.next;
    filter.limit = Some(128);
    let page = controller.events(&filter).unwrap();
    assert_eq!(page.items[0].attempt, 2);
    assert_eq!(page.items[0].effect, Some(Effect::Missed));
    assert!(page.items[1].rule_id.is_none());

    filter.after = page.next;
    assert_eq!(controller.events(&filter).unwrap().next, 4);

    let snapshot = controller.verify().unwrap();
    assert_eq!(snapshot.error, Some(Error::UnmetRules));
    assert_eq!(snapshot.rules[0].missed, 1);
    assert_eq!(snapshot.rules[1].applied, 1);

    controller.state().failed = true;

    assert_eq!(
        controller.verify().unwrap().error,
        Some(Error::ObservationFailed)
    );
}

#[test]
fn invalid_filters_and_future_cursors_are_rejected() {
    let controller = Controller::default();

    for filter in [
        Filter {
            after: u64::MAX,
            ..Filter::default()
        },
        Filter {
            limit: Some(0),
            ..Filter::default()
        },
        Filter {
            limit: Some(129),
            ..Filter::default()
        },
        Filter {
            operation: Some("putObject".into()),
            ..Filter::default()
        },
        Filter {
            key: Some("key".into()),
            ..Filter::default()
        },
        Filter {
            bucket: Some("INVALID".into()),
            ..Filter::default()
        },
        Filter {
            rule_id: Some("-".into()),
            ..Filter::default()
        },
    ] {
        assert_eq!(
            controller.events(&filter).unwrap_err(),
            Error::InvalidRequest
        );
    }

    for operation in ["Options", "Unknown"] {
        let filter = Filter {
            operation: Some(operation.into()),
            ..Filter::default()
        };

        assert_eq!(controller.events(&filter).unwrap().next, 0);
    }
}

struct HeldBody(mpsc::Receiver<Result<Frame<Bytes>, std::io::Error>>);

impl Body for HeldBody {
    type Data = Bytes;
    type Error = std::io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Self::Error>>> {
        self.0.poll_recv(cx)
    }

    fn is_end_stream(&self) -> bool {
        self.0.is_closed() && self.0.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::with_exact(3)
    }
}

#[test]
fn held_body_settles_once_on_last_data_error_trailers_or_drop() {
    for mode in ["last", "short", "long", "error", "trailers", "drop"] {
        let controller = Controller::default();
        let (sender, receiver) = mpsc::channel(1);
        let (guard, record) = start(&controller, "GetObject", "hidden");
        record.dispatch().now_or_never().unwrap().unwrap();

        let mut response = http::Response::new(s3s::Body::http_body(HeldBody(receiver)));

        if mode != "trailers" {
            response
                .headers_mut()
                .insert(http::header::CONTENT_LENGTH, "3".parse().unwrap());
        }

        guard
            .respond(&mut response)
            .now_or_never()
            .unwrap()
            .unwrap();

        let mut body = response.into_body();
        let mut cx = Context::from_waker(Waker::noop());
        assert_eq!(body.size_hint().exact(), Some(3));
        assert!(Pin::new(&mut body).poll_frame(&mut cx).is_pending());
        assert_eq!(controller.verify().unwrap().error, Some(Error::Busy(1)));
        assert_eq!(controller.events(&Filter::default()).unwrap().through, 0);

        if mode == "error" {
            sender
                .try_send(Err(std::io::Error::other("body-sentinel")))
                .unwrap();

            assert!(matches!(
                Pin::new(&mut body).poll_frame(&mut cx),
                Poll::Ready(Some(Err(_)))
            ));
        } else if matches!(mode, "short" | "long") {
            let data = if mode == "short" { "a" } else { "abcd" };
            sender.try_send(Ok(Frame::data(Bytes::from(data)))).unwrap();
            drop(sender);

            assert!(matches!(
                Pin::new(&mut body).poll_frame(&mut cx),
                Poll::Ready(Some(Ok(_)))
            ));

            assert!(body.is_end_stream());
            assert_eq!(controller.verify().unwrap().error, None);
        } else if mode != "drop" {
            sender
                .try_send(Ok(Frame::data(Bytes::from("abc"))))
                .unwrap();

            assert!(matches!(
                Pin::new(&mut body).poll_frame(&mut cx),
                Poll::Ready(Some(Ok(_)))
            ));

            if mode == "trailers" {
                assert_eq!(controller.verify().unwrap().error, Some(Error::Busy(1)));

                sender
                    .try_send(Ok(Frame::trailers(http::HeaderMap::new())))
                    .unwrap();

                assert!(
                    matches!(Pin::new(&mut body).poll_frame(&mut cx), Poll::Ready(Some(Ok(frame))) if frame.is_trailers())
                );
            }

            assert_eq!(controller.verify().unwrap().error, None);
        }

        drop(body);
        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.in_flight, 0);
        assert_eq!(page.items.len(), 1);

        let expected = if matches!(mode, "last" | "trailers") {
            Delivery::Response
        } else {
            Delivery::Aborted
        };

        assert_eq!(page.items[0].delivery, expected, "{mode}");
        assert!(!format!("{page:?}").contains("sentinel"));
    }
}

#[test]
fn buffered_get_requires_the_declared_length_but_head_has_no_payload() {
    for (operation, body, expected) in [
        ("GetObject", "", Delivery::Aborted),
        ("GetObject", "ab", Delivery::Aborted),
        ("GetObject", "abc", Delivery::Response),
        ("GetObject", "abcd", Delivery::Aborted),
        ("HeadObject", "", Delivery::Response),
    ] {
        let controller = Controller::default();
        let (guard, record) = start(&controller, operation, "hidden");
        record.dispatch().now_or_never().unwrap().unwrap();

        let mut response = http::Response::builder()
            .header(http::header::CONTENT_LENGTH, "3")
            .body(s3s::Body::from(body.to_owned()))
            .unwrap();

        guard
            .respond(&mut response)
            .now_or_never()
            .unwrap()
            .unwrap();

        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.items[0].delivery, expected, "{operation} {body}");
    }
}

#[test]
fn incomplete_or_contradictory_put_success_aborts_and_fails_observation() {
    for mode in [
        "worker",
        "output",
        "response",
        "status",
        "code",
        "id",
        "duplicate-id",
        "length",
        "body",
        "stream",
    ] {
        crate::tests::report_case(format_args!("mode={mode}"));
        let controller = Controller::default();
        controller.arm(loss_rule()).unwrap();
        let (guard, record) = start(&controller, "PutObject", "42");
        let mut response = put_response(&guard);
        record.dispatch().now_or_never().unwrap().unwrap();

        if mode != "worker" {
            record.result(&Ok(()));
        }

        if mode != "output" {
            record.upload_succeeded();
        }

        match mode {
            "status" => *response.status_mut() = http::StatusCode::NO_CONTENT,
            "code" => record.error(&s3s::s3_error!(InternalError)),
            "id" => {
                response.headers_mut().remove("x-amz-request-id");
            }
            "duplicate-id" => {
                response
                    .headers_mut()
                    .append("x-amz-request-id", s3s::service::RequestId(43).into());
            }
            "length" => {
                response
                    .headers_mut()
                    .insert(http::header::CONTENT_LENGTH, "1".parse().unwrap());
            }
            "body" => *response.body_mut() = s3s::Body::from(Bytes::from_static(b"<Error/>")),
            "stream" => {
                let (_sender, receiver) = mpsc::channel(1);
                *response.body_mut() = s3s::Body::http_body(HeldBody(receiver));

                response
                    .headers_mut()
                    .insert(http::header::CONTENT_LENGTH, "0".parse().unwrap());
            }
            _ => {}
        }

        if mode == "response" {
            guard.missing_response();
            drop(guard);
        } else {
            assert!(
                guard
                    .respond(&mut response)
                    .now_or_never()
                    .unwrap()
                    .is_err(),
                "{mode}"
            );
        }

        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.in_flight, 0);
        assert_eq!(page.items.len(), 1);
        let event = &page.items[0];
        assert_eq!(event.delivery, Delivery::Aborted);
        assert_eq!(event.effect, Some(Effect::Missed));

        let expected = if mode == "worker" {
            Outcome::Unknown
        } else {
            Outcome::Committed
        };

        assert_eq!(event.outcome, Some(expected), "{mode}");
        let snapshot = controller.verify().unwrap();
        assert_eq!(snapshot.error, Some(Error::ObservationFailed), "{mode}");
        assert_eq!(snapshot.rules[0].applied, 0);
        assert_eq!(snapshot.rules[0].missed, 1);
    }
}

#[test]
fn cancellation_and_late_errors_preserve_only_observed_native_evidence() {
    let controller = Controller::default();
    drop(start(&controller, "PutObject", "key"));

    controller.arm(loss_rule()).unwrap();
    let (guard, record) = start(&controller, "PutObject", "42");
    record.dispatch().now_or_never().unwrap().unwrap();
    drop(guard);
    record.result(&Ok(()));
    record.upload_succeeded();

    let (guard, record) = start(&controller, "CompleteMultipartUpload", "key");
    record.dispatch().now_or_never().unwrap().unwrap();
    record.result(&Ok(()));
    record.error(&s3s::s3_error!(InternalError));

    guard
        .respond(&mut http::Response::new(s3s::Body::empty()))
        .now_or_never()
        .unwrap()
        .unwrap();

    let page = controller.events(&Filter::default()).unwrap();
    assert_eq!(page.items[0].outcome, Some(Outcome::NotCommitted));
    assert_eq!(page.items[1].delivery, Delivery::Aborted);
    assert_eq!(page.items[1].effect, Some(Effect::Missed));
    assert_eq!(page.items[1].outcome, Some(Outcome::Unknown));
    assert_eq!(controller.verify().unwrap().error, Some(Error::UnmetRules));
    assert_eq!(page.items[2].status, Some(200));
    assert_eq!(page.items[2].error_code.as_deref(), Some("InternalError"));
    assert_eq!(page.items[2].outcome, Some(Outcome::Committed));
}

#[test]
fn interrupted_batch_progress_dominates_the_projected_failure() {
    use mikrio_core::MutationOutcome::{Committed, NotCommitted, Unknown};
    use mikrio_core::object::{DeleteObjectProgress, DeleteObjectsError};

    for (outcomes, expected) in [
        ([Committed, Unknown, NotCommitted], Outcome::Unknown),
        ([Committed, Committed, NotCommitted], Outcome::Partial),
        ([Committed; 3], Outcome::Committed),
        ([NotCommitted; 3], Outcome::NotCommitted),
    ] {
        let controller = Controller::default();
        let (guard, record) = start(&controller, "DeleteObjects", "key");
        record.dispatch().now_or_never().unwrap().unwrap();

        let items = outcomes
            .into_iter()
            .map(|outcome| DeleteObjectProgress {
                key: ObjectKey::parse("hidden").unwrap(),
                outcome,
                failure: None,
            })
            .collect();

        record.batch(&Err(DeleteObjectsError {
            error: std::io::Error::other("interrupted").into(),
            items: Some(items),
        }));

        drop(guard);
        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.items[0].outcome, Some(expected));
    }
}

#[test]
fn closing_stops_new_dispatch_and_freezes_unmet_rules() {
    let controller = Controller::default();
    controller.arm(loss_rule()).unwrap();
    let (guard, record) = start(&controller, "PutObject", "42");
    controller.begin_close();

    assert_eq!(
        record
            .dispatch()
            .now_or_never()
            .unwrap()
            .unwrap_err()
            .code()
            .as_str(),
        "ServiceUnavailable"
    );

    assert_eq!(controller.verify().unwrap_err(), Error::InvalidState);
    drop(guard);
    let snapshot = controller.finish();
    assert_eq!(snapshot.error, Some(Error::UnmetRules));
    assert_eq!(snapshot.rules[0].claimed, 0);
}

#[test]
fn operation_and_action_pairs_follow_the_checked_in_schema() {
    let schema: Value = serde_json::from_slice(include_bytes!(
        "../../../../examples/scenarios/scenario.schema.json"
    ))
    .unwrap();

    let operations = schema["definitions"]["match"]["properties"]["operation"]["enum"]
        .as_array()
        .unwrap();

    let loss = schema
        .pointer("/definitions/rule/then/properties/match/properties/operation/enum")
        .unwrap()
        .as_array()
        .unwrap();

    for operation in operations {
        for action in [
            json!({"type":"delay", "ms":1}),
            json!({"type":"fail", "code":"InternalError"}),
            json!({"type":"loseResponse"}),
        ] {
            let rule = json!({
                "id":"a", "match":{"operation":operation, "bucket":"photos"}, "action":action
            });

            let expected = action["type"] != "loseResponse" || loss.contains(operation);

            let parsed = Rule::from_value(&rule);
            assert_eq!(parsed.is_ok(), expected, "{operation} {action}");

            if let Ok(rule) = parsed {
                assert_eq!(
                    Controller::default().arm(rule),
                    Ok(()),
                    "{operation} {action}"
                );
            }
        }
    }
}

#[test]
fn incomplete_oversized_and_contradictory_completion_evidence_never_suppresses() {
    use s3s::xml::Serialize;

    let output = s3s::dto::CompleteMultipartUploadOutput {
        bucket: Some("photos".into()),
        key: Some("42".into()),
        e_tag: Some("\"etag\"".parse().unwrap()),
        ..Default::default()
    };

    let mut xml = Vec::new();

    output
        .serialize(&mut s3s::xml::Serializer::new(&mut xml))
        .unwrap();

    for mode in [
        "short",
        "oversize",
        "oversized trailers",
        "trailing length",
        "trailing request id",
        "trailing",
        "mismatch",
        "missing",
        "disconnect",
    ] {
        let controller = Controller::default();
        let mut rule = loss_rule();
        rule.operation = "CompleteMultipartUpload".into();
        controller.arm(rule).unwrap();
        let (guard, record) = start(&controller, "CompleteMultipartUpload", "42");
        record.dispatch().now_or_never().unwrap().unwrap();
        record.result(&Ok(()));

        if mode != "missing" {
            record.xml_succeeded(&output);
        }

        let mut response = put_response(&guard);
        let mut bytes = xml.clone();
        let mut trailers = http::HeaderMap::new();

        match mode {
            "short" => {
                bytes.pop();
            }
            "oversize" => {
                bytes = [vec![b' '; super::response::LIMIT + 1 - xml.len()], bytes].concat();
            }
            "oversized trailers" => {
                let value = "x".repeat(super::response::LIMIT - xml.len());
                trailers.insert("x-check", value.parse().unwrap());
            }
            "trailing length" => {
                trailers.insert(http::header::CONTENT_LENGTH, "0".parse().unwrap());
            }
            "trailing request id" => {
                trailers.insert("x-amz-request-id", "other".parse().unwrap());
            }
            "trailing" => bytes.extend_from_slice(b"<Error/>"),
            "mismatch" => {
                bytes = String::from_utf8(bytes)
                    .unwrap()
                    .replace("etag", "other")
                    .into_bytes();
            }
            _ => {}
        }

        let (sender, receiver) = mpsc::channel(2);

        sender
            .try_send(Ok(Frame::data(Bytes::from(bytes))))
            .unwrap();

        if !trailers.is_empty() {
            sender.try_send(Ok(Frame::trailers(trailers))).unwrap();
        }

        *response.body_mut() = s3s::Body::http_body(HeldBody(receiver));

        if mode == "disconnect" {
            // Dropping the service future while EOF is held precedes the decision.
            assert!(guard.respond(&mut response).now_or_never().is_none());
        } else {
            drop(sender);

            assert!(
                guard
                    .respond(&mut response)
                    .now_or_never()
                    .unwrap()
                    .is_err()
            );
        }

        let page = controller.events(&Filter::default()).unwrap();
        assert_eq!(page.in_flight, 0);
        let event = &page.items[0];
        assert_eq!(event.outcome, Some(Outcome::Committed));
        assert_eq!(event.effect, Some(Effect::Missed), "{mode}");
        assert_eq!(event.delivery, Delivery::Aborted);

        let expected = if mode == "disconnect" {
            Error::UnmetRules
        } else {
            Error::ObservationFailed
        };

        assert_eq!(controller.verify().unwrap().error, Some(expected), "{mode}");
    }
}

#[test]
fn closing_wakes_the_delayed_request_without_starting_native_work() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .unwrap();

    runtime.block_on(async {
        let controller = Controller::default();
        let mut rule = loss_rule();
        rule.action = Action::Delay(5000);
        controller.arm(rule).unwrap();
        let (guard, record) = start(&controller, "PutObject", "42");
        let mut pending = Box::pin(record.dispatch());
        assert!(pending.as_mut().now_or_never().is_none());
        let busy = controller.verify().unwrap();
        assert_eq!(busy.error, Some(Error::Busy(1)));
        assert_eq!(busy.rules[0].claimed, 1);
        assert_eq!(busy.rules[0].applied, 0);
        controller.begin_close();

        let result = tokio::time::timeout(std::time::Duration::from_secs(1), pending)
            .await
            .unwrap();

        assert_eq!(result.unwrap_err().code().as_str(), "ServiceUnavailable");
        drop(guard);

        {
            let state = controller.state();
            let item = &state.journal[0].event;
            assert_eq!(item.outcome, Some(Outcome::NotCommitted));
            assert_eq!(item.delivery, Delivery::Aborted);
            assert_eq!(item.effect, Some(Effect::Applied));
            assert!(item.delay_ms.unwrap() <= item.duration_ms);
        }

        assert_eq!(controller.finish().error, None);
    });
}

#[test]
fn a_deferred_error_replays_the_full_document_and_trailers() {
    let controller = Controller::default();
    let mut rule = loss_rule();
    rule.operation = "CompleteMultipartUpload".into();
    controller.arm(rule).unwrap();
    let (guard, record) = start(&controller, "CompleteMultipartUpload", "42");
    let mut response = put_response(&guard);
    record.dispatch().now_or_never().unwrap().unwrap();
    record.result(&Ok(()));
    record.error(&s3s::s3_error!(InternalError));
    let (sender, receiver) = mpsc::channel(3);
    let prefix = Bytes::from_static(b"<?xml version=\"1.0\"?>\n  ");
    let error = Bytes::from_static(b"<Error><Code>InternalError</Code></Error>");
    let mut trailers = http::HeaderMap::new();
    trailers.insert("x-check", "retained".parse().unwrap());
    sender.try_send(Ok(Frame::data(prefix.clone()))).unwrap();
    sender.try_send(Ok(Frame::data(error.clone()))).unwrap();

    sender
        .try_send(Ok(Frame::trailers(trailers.clone())))
        .unwrap();

    drop(sender);
    *response.body_mut() = s3s::Body::http_body(HeldBody(receiver));

    guard
        .respond(&mut response)
        .now_or_never()
        .unwrap()
        .unwrap();

    let mut body = response.into_body();

    let mut next = || {
        std::future::poll_fn(|cx| Pin::new(&mut body).poll_frame(cx))
            .now_or_never()
            .unwrap()
    };

    let data = next().unwrap().unwrap();
    assert_eq!(data.into_data().unwrap(), [prefix, error].concat());
    let frame = next().unwrap().unwrap();
    assert_eq!(frame.into_trailers().unwrap(), trailers);
    assert!(next().is_none());

    let page = controller.events(&Filter::default()).unwrap();
    let event = &page.items[0];
    assert_eq!(event.error_code.as_deref(), Some("InternalError"));
    assert_eq!(event.outcome, Some(Outcome::Committed));
    assert_eq!(event.effect, Some(Effect::Missed));
    assert_eq!(event.delivery, Delivery::Response);
    assert_eq!(controller.verify().unwrap().error, Some(Error::UnmetRules));
}
