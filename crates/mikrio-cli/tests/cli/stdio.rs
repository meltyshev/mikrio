//! Exercise the private controller through the installed command grammar.

use std::path::Path;
use std::process::{Command, Stdio};

use super::*;

const LIMIT: usize = 512 * 1024;
const LOST: &str = include_str!("../../../../examples/scenarios/lost-write.json");

fn controller(root: &Path) -> Command {
    let mut child = command(root, &["test", "stdio"]);

    child
        .stdin(Stdio::piped())
        .env("TMPDIR", root)
        .env("TEMP", root)
        .env("TMP", root)
        .env("mikrio_region", "INVALID")
        .env("mikrio_host", "INVALID")
        .env("mikrio_secret_access_key", "configuration-sentinel");

    child
}

fn exchange(child: &mut Process, request: &Value) -> TestResult<Value> {
    child.send(format!("{request}\n").as_bytes())?;
    let reply = child.line()?;
    assert_eq!(reply["schemaVersion"], 1);
    assert_eq!(reply["id"], request["id"]);
    assert_ne!(reply.get("result").is_some(), reply.get("error").is_some());
    Ok(reply)
}

fn request(id: u32, op: &str, args: Value) -> Value {
    let mut request = json!({"schemaVersion": 1, "id": id, "op": op});
    request["args"] = args;
    request
}

fn open(id: u32, scenario: &Value) -> Value {
    request(id, "open", json!({"scenario": scenario}))
}

fn start(root: &Path, scenario: &Value) -> TestResult<(Process, Value)> {
    let mut child = Process::spawn(controller(root))?;
    let reply = exchange(&mut child, &open(1, scenario))?;
    let settings = &reply["result"];

    assert_eq!(
        settings["capabilities"],
        json!(["events", "fail", "delay", "loseResponse"])
    );

    assert_eq!(settings["region"], "us-east-1");
    assert_eq!(settings["pathStyle"], true);
    assert!(field(settings, "endpoint")?.starts_with("http://127.0.0.1:"));
    assert!(!settings.to_string().contains("sentinel"));
    Ok((child, settings.clone()))
}

fn check_exit(child: Process, root: &Path, status: i32) -> TestResult {
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(status));
    assert!(output.stderr.is_empty(), "unexpected diagnostic");
    assert_eq!(fs::read_dir(root)?.count(), 0);
    Ok(())
}

#[test]
fn rejected_commands_consume_fresh_ids_without_changing_the_fixture() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path().join("private-sentinel");
    fs::create_dir(&root)?;
    let mut child = Process::spawn(controller(&root))?;
    let empty = json!({"schemaVersion": 1});
    let mut duplicate: Value = serde_json::from_str(LOST)?;
    let rule = duplicate["rules"][0].clone();
    duplicate["rules"] = json!([rule, rule]);
    let mut multipart: Value = serde_json::from_str(LOST)?;
    multipart["rules"][0]["match"]["operation"] = json!("UploadPartCopy");

    for (input, code) in [
        (request(1, "close", json!({})), "InvalidState"),
        (request(2, "events", json!({})), "InvalidState"),
        (
            json!({"id": 3, "schemaVersion": 0, "op": "open"}),
            "UnsupportedVersion",
        ),
        (
            json!({"id": 5, "schemaVersion": 2, "op": "open"}),
            "UnsupportedVersion",
        ),
        (open(5, &empty), "InvalidRequest"),
        (open(3, &empty), "InvalidRequest"),
        (open(4, &empty), "InvalidRequest"),
        (json!({"id": 6, "op": "open"}), "InvalidRequest"),
        (
            json!({"id": 7, "schemaVersion": 1, "op": "open", "extra": "private-sentinel"}),
            "InvalidRequest",
        ),
        (request(8, "open", json!({})), "InvalidRequest"),
        (request(9, "open", Value::Null), "InvalidRequest"),
        (open(10, &json!({"schemaVersion": 2})), "InvalidScenario"),
        (open(11, &duplicate), "DuplicateRule"),
        (request(12, "arm", json!({"rule": rule})), "InvalidState"),
        (
            request(13, "arm", json!({"rule": rule, "other": 1})),
            "InvalidRequest",
        ),
    ] {
        let reply = exchange(&mut child, &input)?;
        assert_eq!(reply["error"], json!({"code": code}));
    }

    child.send(br#"{"id":14,"schemaVersion":1,"op":"open","args":{"scenario":"#)?;
    child.send(br#"{"schemaVersion":1.00000000000000001}}}"#)?;
    child.send(b"\n")?;

    assert_eq!(child.line()?["error"]["code"], "InvalidScenario");
    assert_eq!(fs::read_dir(&root)?.count(), 0);
    let rejected = exchange(&mut child, &open(15, &multipart))?;
    assert_eq!(rejected["error"]["code"], "InvalidScenario");
    assert!(exchange(&mut child, &open(16, &empty))?["result"].is_object());

    for (input, code) in [
        (open(17, &empty), "InvalidState"),
        (request(18, "arm", json!({})), "InvalidRequest"),
        (
            request(19, "events", json!({"key": "private-sentinel"})),
            "InvalidRequest",
        ),
        (request(20, "events", json!({"after": 1})), "InvalidRequest"),
        (
            request(21, "events", json!({"limit": 129})),
            "InvalidRequest",
        ),
        (
            request(22, "events", json!({"extra": null})),
            "InvalidRequest",
        ),
        (request(23, "verify", json!({"extra": 0})), "InvalidRequest"),
        (request(24, "close", json!({"extra": 0})), "InvalidRequest"),
        (request(25, "unknown", json!({})), "InvalidRequest"),
    ] {
        let reply = exchange(&mut child, &input)?;
        assert_eq!(reply["error"], json!({"code": code}));
    }

    // This is a valid JSON number outside the protocol's integer range.
    child.send(br#"{"id":26,"schemaVersion":1,"op":"events","args":{"limit":1e9999}}"#)?;
    child.send(b"\n")?;
    let reply = child.line()?;
    assert_eq!(reply["id"], 26);
    assert_eq!(reply["error"]["code"], "InvalidRequest");
    let reused = exchange(&mut child, &request(26, "events", json!({})))?;
    assert_eq!(reused["error"]["code"], "InvalidRequest");
    let page = exchange(&mut child, &request(27, "events", json!({})))?;

    assert_eq!(
        page["result"],
        json!({
            "items": [], "through": 0, "next": 0, "inFlight": 0, "dropped": 0,
        })
    );

    let close = json!({"schemaVersion": 1, "op": "close", "id": 2_147_483_647});
    let reply = exchange(&mut child, &close)?;
    assert_eq!(reply["result"], json!({"closed": true, "rules": []}));
    check_exit(child, &root, 0)?;
    directory.finish()?;
    Ok(())
}

#[test]
fn invalid_frames_are_fatal_even_inside_ignored_fields() -> TestResult {
    let directory = TestDirectory::new()?;

    for bytes in [
        br#"{"id":1,"\u0069d":2}"#.as_slice(),
        br#"{"id":1,"x":[{"k":1,"\u006b":2}]}"#,
        br#"{"id":1,"schemaVersion":{"a":1,"a":2}}"#,
        br#"{"id":1,"op":"open","args":{"scenario":{"rules":[{"id":"a","id":"b"}]}}}"#,
        br#"{"id":1,"op":"arm","args":{"rule":{"action":{"ms":1,"m\u0073":1}}}}"#,
        br#"{"id":1}{}"#,
        br#"{"id":1,"private-sentinel":"#,
        b"\xff",
        b"",
        b"{}",
        br#"{"id":0}"#,
        br#"{"id":-1}"#,
        br#"{"id":1.0}"#,
        br#"{"id":true}"#,
        br#"{"id":"1"}"#,
        br#"{"id":2147483648}"#,
    ] {
        let mut child = Process::spawn(controller(directory.path()))?;
        child.input(&[bytes, b"\n"].concat())?;
        let output = child.finish()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty(), "unexpected reply");
        assert_eq!(output.stderr, b"Invalid S3 test frame\n");
    }

    directory.finish()?;
    Ok(())
}

#[test]
fn frame_limit_includes_lf_and_does_not_apply_the_scenario_file_cap() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    let mut frame =
        br#"{"schemaVersion":1,"id":1,"op":"open","args":{"scenario":{"schemaVersion":1.0"#
            .to_vec();

    frame.resize(LIMIT - 4, b' ');
    frame.extend_from_slice(b"}}}\n");
    let mut child = Process::spawn(controller(&root))?;
    child.send(&frame)?;
    assert!(child.line()?["result"].is_object());
    child.send(b" ")?;
    child.input(&frame)?;
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(output.stderr, b"Invalid S3 test frame\n");
    assert_eq!(fs::read_dir(&root)?.count(), 0);

    let mut child = Process::spawn(controller(&root))?;
    child.send(&vec![b' '; LIMIT])?;
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(2));
    assert!(output.stdout.is_empty(), "unexpected reply");
    directory.finish()?;
    Ok(())
}

#[test]
fn failed_verification_and_removal_retain_frozen_counts_until_retry() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    for action in [
        None,
        Some(json!({"type": "loseResponse"})),
        Some(json!({"type": "fail", "code": "SlowDown"})),
        Some(json!({"type": "delay", "ms": 1})),
    ] {
        let unused = action.is_some();
        let mut scenario: Value = serde_json::from_str(LOST)?;

        if let Some(action) = action {
            scenario["rules"][0]["action"] = action;
        } else {
            scenario["rules"] = json!([]);
        }

        let (mut child, _) = start(&root, &scenario)?;
        let fixture = fs::read_dir(&root)?.next().ok_or("no fixture")??.path();
        let sentinel = fixture.join("private-sentinel");
        fs::write(&sentinel, b"preserve")?;
        let verification = exchange(&mut child, &request(2, "verify", json!({})))?;
        let failed = exchange(&mut child, &request(3, "close", json!({})))?;
        assert_eq!(failed["error"]["code"], "CleanupFailed");
        assert_eq!(failed["error"]["closed"], false);
        assert_eq!(fs::read(&sentinel)?, b"preserve");
        let counts = &failed["error"]["rules"];

        if unused {
            assert_eq!(verification["error"]["code"], "UnmetRules");
            assert_eq!(*counts, verification["error"]["rules"]);
            assert_eq!(failed["error"]["verificationError"], "UnmetRules");

            assert_eq!(
                *counts,
                json!([{
                    "id": "lost", "times": 1, "claimed": 0, "applied": 0, "missed": 0
                }])
            );
        } else {
            assert_eq!(verification["result"]["rules"], json!([]));
            assert_eq!(*counts, json!([]));
            assert!(failed["error"].get("verificationError").is_none());
        }

        let rejected = exchange(&mut child, &request(4, "verify", json!({})))?;
        assert_eq!(rejected["error"]["code"], "InvalidState");
        let initial: Value = serde_json::from_str(LOST)?;
        let arm = request(5, "arm", json!({"rule": initial["rules"][0]}));
        assert_eq!(exchange(&mut child, &arm)?["error"]["code"], "InvalidState");
        fs::remove_file(sentinel)?;
        let reply = exchange(&mut child, &request(6, "close", json!({})))?;
        let final_result = &reply[if unused { "error" } else { "result" }];
        assert_eq!(final_result["closed"], true);
        assert_eq!(final_result["rules"], *counts);

        if unused {
            assert_eq!(final_result["code"], "UnmetRules");
        }

        check_exit(child, &root, i32::from(unused))?;
    }

    directory.finish()?;
    Ok(())
}

#[test]
fn setup_failure_confirms_rollback_and_exits_after_one_reply() -> TestResult {
    let directory = TestDirectory::new()?;
    let mut command = controller(directory.path());
    let missing = directory.path().join("missing-sentinel");

    command
        .env("TMPDIR", &missing)
        .env("TEMP", &missing)
        .env("TMP", &missing);

    let mut child = Process::spawn(command)?;
    let reply = exchange(&mut child, &open(1, &json!({"schemaVersion": 1})))?;

    assert_eq!(
        reply["error"],
        json!({"code": "OpenFailed", "closed": true})
    );

    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stderr.is_empty(), "unexpected diagnostic");
    assert!(!missing.exists());
    directory.finish()?;
    Ok(())
}

#[test]
fn eof_before_close_distinguishes_empty_and_truncated_frames() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    for bytes in [
        b"".as_slice(),
        br#"{"id":2,"op":"verify","schemaVersion":1}"#,
    ] {
        let (mut child, _) = start(&root, &json!({"schemaVersion": 1}))?;
        child.input(bytes)?;
        let output = child.finish()?;

        assert_eq!(
            output.status.code(),
            Some(if bytes.is_empty() { 1 } else { 2 })
        );

        assert_eq!(output.stderr.is_empty(), bytes.is_empty());
        assert_eq!(fs::read_dir(&root)?.count(), 0);
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
fn credentials(settings: &Value) -> TestResult<(&str, &str)> {
    let pair = &settings["credentials"];
    Ok((field(pair, "accessKeyId")?, field(pair, "secretAccessKey")?))
}

#[cfg(unix)]
#[test]
fn signed_requests_page_across_nonmatches_and_shutdown_settles_an_active_upload() -> TestResult {
    use std::io::{Read, Write};

    let directory = TestDirectory::new()?;
    let root = directory.path().join("path-sentinel");
    fs::create_dir(&root)?;
    let scenario = json!({"schemaVersion": 1, "buckets": ["bucket-sentinel"]});
    let (mut child, settings) = start(&root, &scenario)?;
    let endpoint = field(&settings, "endpoint")?;
    let pair = credentials(&settings)?;
    let path = "/bucket-sentinel/key-sentinel";

    for (method, body) in [("PUT", b"body-sentinel".as_slice()), ("HEAD", b"")] {
        let response = listener::request(endpoint, method, path, pair, body)?;
        assert!(response.starts_with(b"HTTP/1.1 200"));
    }

    let filter = json!({
        "operation": "PutObject",
        "bucket": "bucket-sentinel",
        "key": "key-sentinel",
        "limit": 1,
    });

    let page = exchange(&mut child, &request(2, "events", filter))?;
    let result = &page["result"];
    assert_eq!(result["next"], 1);
    assert_eq!(result["through"], 2);
    assert_eq!(result["items"][0]["outcome"], "Committed");

    for secret in [pair.0, pair.1, endpoint, "sentinel"] {
        assert!(!page.to_string().contains(secret));
    }

    let page = exchange(
        &mut child,
        &request(3, "events", json!({"after": 1, "ruleId": "unused"})),
    )?;

    assert_eq!(page["result"]["next"], 2);
    assert_eq!(page["result"]["items"], json!([]));
    let page = exchange(&mut child, &request(4, "events", json!({"after": 1})))?;
    let head = &page["result"]["items"][0];
    assert_eq!(head["operation"], "HeadObject");
    assert!(head.get("outcome").is_none());
    assert!(head.get("ruleId").is_none());
    let mut stream = listener::connect(endpoint)?;
    let headers = listener::headers(endpoint, "PUT", path, pair, b"hold", true)?;
    stream.write_all(headers.as_bytes())?;
    let mut interim = [0; 25];
    stream.read_exact(&mut interim)?;
    assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
    let busy = exchange(&mut child, &request(5, "verify", json!({})))?;

    assert_eq!(
        busy["error"],
        json!({"code": "Busy", "inFlight": 1, "rules": []})
    );

    // The first upload is past admission but still owes its payload. Only
    // the next attempt can claim a rule appended now.
    let rule = json!({
        "id": "next",
        "match": {"operation": "PutObject", "bucket": "bucket-sentinel"},
        "action": {"type": "fail", "code": "InternalError"},
    });

    let armed = exchange(&mut child, &request(6, "arm", json!({"rule": rule})))?;
    assert_eq!(armed["result"], json!({"ruleId": "next"}));
    let response = listener::request(endpoint, "PUT", path, pair, b"body-sentinel")?;
    assert!(response.starts_with(b"HTTP/1.1 500"));
    let after = exchange(&mut child, &request(7, "events", json!({"after": 2})))?;
    assert_eq!(after["result"]["inFlight"], 1);
    let rejected = &after["result"]["items"][0];
    assert_eq!(rejected["attempt"], 4);
    assert_eq!(rejected["ruleId"], "next");
    assert_eq!(rejected["errorCode"], "InternalError");
    assert_eq!(rejected["outcome"], "NotCommitted");
    assert!(!after.to_string().contains("sentinel"));

    child.send(br#"{"id":8,"op":"private-sentinel"#)?;
    child.signal("-TERM")?;
    check_exit(child, &root, 1)?;
    assert!(listener::connect(endpoint).is_err());
    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn broken_output_and_parent_eof_during_open_settle_the_owner() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    for broken in [false, true] {
        let command = controller(&root);

        let mut child = if broken {
            Process::broken_stdout(command)?
        } else {
            Process::spawn(command)?
        };

        let request = open(1, &json!({"schemaVersion": 1, "buckets": ["reports"]}));
        child.input(format!("{request}\n").as_bytes())?;
        let output = child.finish()?;
        assert_eq!(output.status.code(), Some(1));
        assert_eq!(output.stdout.is_empty(), broken);
        assert!(output.stderr.is_empty(), "unexpected diagnostic");
        assert_eq!(fs::read_dir(&root)?.count(), 0);
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
fn fill_output(mut writer: &std::os::unix::net::UnixStream) -> TestResult {
    use std::io::{self, Write};
    use std::time::Duration;

    // Fill the shared socket without setting NONBLOCK on the child's behalf.
    writer.set_write_timeout(Some(Duration::from_millis(100)))?;

    loop {
        match writer.write(&[0; 4096]) {
            Ok(0) => return Err("output closed".into()),
            Ok(_) => {}
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => break,
            Err(error) => return Err(error.into()),
        }
    }

    writer.set_write_timeout(None)?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn full_stderr_does_not_prevent_cleanup_after_a_fatal_frame() -> TestResult {
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;

    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;
    let (writer, _reader) = UnixStream::pair()?;
    fill_output(&writer)?;
    let stderr = Stdio::from(OwnedFd::from(writer));
    let mut child = Process::spawn_with_output(controller(&root), Stdio::piped(), stderr)?;
    let request = open(1, &json!({"schemaVersion": 1}));
    assert!(exchange(&mut child, &request)?["result"].is_object());
    child.input(b"invalid-sentinel\n")?;
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(2));
    assert_eq!(fs::read_dir(&root)?.count(), 0);
    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn full_output_pipe_does_not_block_the_listener_or_shutdown() -> TestResult {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::time::{Duration, Instant};

    use rustix::fs::{OFlags, fcntl_getfl};

    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    for (op, interrupt) in [("events", false), ("events", true), ("close", true)] {
        let (writer, reader) = UnixStream::pair()?;
        reader.set_read_timeout(Some(Duration::from_secs(20)))?;
        let stdout = Stdio::from(OwnedFd::from(writer.try_clone()?));
        let mut child = Process::spawn_with_output(controller(&root), stdout, Stdio::piped())?;
        let request = open(1, &json!({"schemaVersion": 1, "buckets": ["reports"]}));
        child.send(format!("{request}\n").as_bytes())?;
        let mut line = Vec::new();
        let mut reader = BufReader::new(reader);
        reader.read_until(b'\n', &mut line)?;
        let reply = support::one_line(&line)?;
        let endpoint = field(&reply["result"], "endpoint")?;
        let pair = credentials(&reply["result"])?;

        fill_output(&writer)?;
        let mut socket = listener::connect(endpoint)?;
        let headers = listener::headers(endpoint, "PUT", "/reports/pending", pair, b"hold", true)?;
        socket.write_all(headers.as_bytes())?;
        let mut interim = [0; 25];
        socket.read_exact(&mut interim)?;
        assert_eq!(&interim, b"HTTP/1.1 100 Continue\r\n\r\n");
        let command = json!({"schemaVersion": 1, "id": 2, "op": op});
        child.send(format!("{command}\n").as_bytes())?;

        if op == "events" {
            // The worker sets NONBLOCK only while sending the outstanding reply.
            let deadline = Instant::now() + Duration::from_secs(20);

            while !fcntl_getfl(&writer)?.contains(OFlags::NONBLOCK) {
                if Instant::now() >= deadline {
                    return Err("controller did not start writing".into());
                }

                std::thread::yield_now();
            }

            let response = listener::request(endpoint, "PUT", "/reports/42", pair, b"payload")?;
            assert!(response.starts_with(b"HTTP/1.1 200"));
        } else {
            // The listener has started shutdown once it drops the upload.
            let mut byte = [0];
            assert_eq!(socket.read(&mut byte)?, 0);
        }

        if interrupt {
            child.signal("-INT")?;
        } else {
            child.input(b"")?;
        }

        check_exit(child, &root, 1)?;
        assert!(!fcntl_getfl(&writer)?.contains(OFlags::NONBLOCK));
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn signals_during_acquisition_and_idle_input_wait_for_cleanup() -> TestResult {
    use std::time::{Duration, Instant};

    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    for idle in [false, true] {
        let mut child = Process::spawn(controller(&root))?;
        let request = open(1, &json!({"schemaVersion": 1, "buckets": ["reports"]}));
        child.send(format!("{request}\n").as_bytes())?;

        if idle {
            assert!(child.line()?["result"].is_object());
        } else {
            // The owned directory proves the signal handlers are installed
            // and the startup task has begun acquiring resources.
            let deadline = Instant::now() + Duration::from_secs(20);

            while fs::read_dir(&root)?.next().is_none() {
                if Instant::now() >= deadline {
                    return Err("fixture acquisition did not begin".into());
                }

                std::thread::yield_now();
            }
        }

        child.signal("-TERM")?;
        check_exit(child, &root, 1)?;
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn eviction_reports_the_oldest_sequence_before_filtering() -> TestResult {
    use std::io::{Read, Write};

    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;
    let (mut child, settings) = start(&root, &json!({"schemaVersion": 1}))?;
    let endpoint = field(&settings, "endpoint")?;

    for _ in 0..1025 {
        let mut socket = listener::connect(endpoint)?;
        socket.write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut status = [0; 9];
        socket.read_exact(&mut status)?;
        assert_eq!(&status, b"HTTP/1.1 ");
    }

    let gap = exchange(
        &mut child,
        &request(2, "events", json!({"ruleId": "unused"})),
    )?;

    assert_eq!(gap["error"], json!({"code": "TraceGap", "oldest": 2}));

    let page = exchange(
        &mut child,
        &request(3, "events", json!({"after": 1, "limit": 1})),
    )?;

    assert_eq!(page["result"]["dropped"], 1);
    assert_eq!(page["result"]["next"], 2);
    assert_eq!(page["result"]["through"], 1025);
    assert_eq!(page["result"]["items"][0]["seq"], 2);
    let close = exchange(&mut child, &request(4, "close", json!({})))?;
    assert_eq!(close["result"]["closed"], true);
    check_exit(child, &root, 0)?;
    directory.finish()?;
    Ok(())
}

#[test]
fn arm_uses_exact_scenario_numbers_and_shares_the_initial_rule_limit() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;
    let mut scenario: Value = serde_json::from_str(LOST)?;
    let mut rule = scenario["rules"][0].clone();

    for index in 1..127 {
        rule["id"] = json!(format!("initial-{index}"));
        scenario["rules"].as_array_mut().unwrap().push(rule.clone());
    }

    let (mut child, _) = start(&root, &scenario)?;
    let duplicate = request(2, "arm", json!({"rule": rule}));

    assert_eq!(
        exchange(&mut child, &duplicate)?["error"]["code"],
        "DuplicateRule"
    );

    rule["id"] = json!("last");
    rule["action"] = json!({"type": "delay", "ms": "number"});
    let malformed = request(3, "arm", json!({"rule": rule, "extra": null}));

    assert_eq!(
        exchange(&mut child, &malformed)?["error"]["code"],
        "InvalidRequest"
    );

    for (id, number) in [
        (4, "1.5"),
        (5, "1.00000000000000001"),
        (6, "1e9999"),
        (7, "25e1"),
    ] {
        let mut input = request(id, "arm", json!({"rule": rule}));
        input["args"]["rule"]["times"] = json!("count");

        let frame = input
            .to_string()
            .replace("\"rule\"", "\"r\\u0075le\"")
            .replace("\"count\"", "1.00")
            .replace("\"number\"", number);

        child.send(format!("{frame}\n").as_bytes())?;
        let reply = child.line()?;
        assert_eq!(reply["id"], id);

        if id == 7 {
            assert_eq!(reply["result"], json!({"ruleId": "last"}));
        } else {
            assert_eq!(reply["error"]["code"], "InvalidScenario");
            let reused = exchange(&mut child, &request(id, "events", json!({})))?;
            assert_eq!(reused["error"]["code"], "InvalidRequest");
        }
    }

    rule["id"] = json!("overflow");
    rule["action"] = json!({"type": "fail", "code": "InternalError"});
    let excess = exchange(&mut child, &request(8, "arm", json!({"rule": rule})))?;
    assert_eq!(excess["error"]["code"], "InvalidScenario");
    let reply = exchange(&mut child, &request(9, "close", json!({})))?;
    assert_eq!(reply["error"]["code"], "UnmetRules");
    let rules = reply["error"]["rules"].as_array().unwrap();
    assert_eq!(rules.len(), 128);
    assert_eq!(rules[0]["id"], "lost");
    assert_eq!(rules[126]["id"], "initial-126");
    assert_eq!(rules[127]["id"], "last");
    check_exit(child, &root, 1)?;
    directory.finish()?;
    Ok(())
}
