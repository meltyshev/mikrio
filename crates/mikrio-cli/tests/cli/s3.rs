//! Exercise the production launcher without configuring an upstream identity.

use super::*;

const BINDING: &[&str] = &[
    "photos",
    "--bucket",
    "field-photos",
    "--region",
    "eu-west-1",
    "--expected-bucket-owner",
    "012345678901",
];

#[test]
fn launcher_isolates_the_child_and_administers_only_existing_storage() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    let stats = ["cache", "stats", "photos", "--json"];
    error(&run(root, &stats)?, 1, "open", "InvalidStoreDirectory")?;

    let key = "--json";

    for action in ["pin", "unpin", "evict"] {
        let args = ["cache", action, "photos", "--key", key, "--json"];
        error(&run(root, &args)?, 1, "open", "InvalidStoreDirectory")?;
    }

    assert!(!root.join("photos").exists());

    let script = r#"
import os
import sys
import urllib.error
import urllib.request

env = os.environ
assert sys.argv[1:] == ["--json", "a b", "$HOME"]
assert env["AWS_ACCESS_KEY_ID"] and env["AWS_SECRET_ACCESS_KEY"] != "sentinel"
assert env["AWS_REGION"] == env["AWS_DEFAULT_REGION"] == "eu-west-1"
assert env["AWS_EC2_METADATA_DISABLED"] == "true"
assert env["AWS_MAX_ATTEMPTS"] == "1"
assert "127.0.0.1" in env["NO_PROXY"].split(",")
assert not {"AWS_PROFILE", "AWS_SESSION_TOKEN", "AWS_ENDPOINT_URL"}.intersection(env)
endpoint = env["AWS_ENDPOINT_URL_S3"]
assert endpoint.startswith("http://127.0.0.1:")
try:
    urllib.request.urlopen(endpoint + "/field-photos/test", timeout=5)
except urllib.error.HTTPError as error:
    assert error.code == 403
else:
    raise AssertionError("unsigned request succeeded")
print("child")
sys.exit(17)
"#;

    let mut child = command(root, &["s3", "run"]);

    child
        .args(BINDING)
        .args([
            "--capacity-bytes",
            "2MiB",
            "--min-free-bytes",
            "0",
            "--freshness",
            "ttl",
            "--ttl-seconds",
            "30",
            "--",
        ])
        .arg(python::command().get_program())
        .args(["-I", "-c", script, "--json", "a b", "$HOME"])
        .env("NO_PROXY", "")
        .env("no_proxy", "")
        .env("HTTP_PROXY", "http://127.0.0.1:1")
        .env("AWS_SECRET_ACCESS_KEY", "sentinel")
        .env("AWS_SESSION_TOKEN", "sentinel")
        .env("AWS_ENDPOINT_URL", "https://example.invalid")
        .env("AWS_PROFILE", "sentinel");

    let output = Process::spawn(child)?.finish()?;

    assert_eq!(
        output.status.code(),
        Some(17),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    assert_eq!(String::from_utf8(output.stdout)?.trim(), "child");
    assert_eq!(output.stderr, Vec::<u8>::new());
    let result = success(&run(root, &stats)?)?;
    assert_eq!(result["capacityBytes"], 2 << 20);
    assert_eq!(result["pinnedBytes"], 0);
    assert_eq!(result["remoteRequests"], 0);
    let clear = success(&run(root, &["cache", "clear", "photos", "--json"])?)?;

    assert_eq!(
        clear,
        json!({"entriesRemoved": 0, "bytesRetired": 0, "entriesSkipped": 0})
    );

    directory.finish()?;
    Ok(())
}

#[test]
fn launcher_rejects_conflicts_before_initialization() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();

    for flags in [
        vec!["--", "worker", "--endpoint-url=private-value"],
        vec!["--", "worker", "--profile", "private-value"],
        vec!["--json", "--", "worker"],
        vec!["--freshness", "ttl", "--", "worker"],
        vec!["--offline", "--profile", "private-value", "--", "worker"],
        vec!["--offline", "--freshness", "strict", "--", "worker"],
        vec!["--no-worker", "--", "worker"],
        vec!["--ttl-seconds", "1", "--", "worker"],
        vec!["--capacity-bytes", "16777216TiB", "--", "worker"],
    ] {
        let arguments = [&["s3", "run"][..], BINDING, &flags].concat();
        let output = run(root, &arguments)?;
        assert_eq!(output.status.code(), Some(2));
        assert!(!String::from_utf8(output.stderr)?.contains("private-value"));
        assert!(!root.join("photos").exists());
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn foreground_listener_issues_fresh_credentials_and_settles_before_reopen() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    let mut previous = Value::Null;

    for signal in ["-INT", "-TERM"] {
        let mut invocation = command(root, &["s3", "serve"]);

        invocation
            .args(BINDING)
            .args(["--port", "0", "--json"])
            .env("mikrio_host", "0.0.0.0")
            .env("mikrio_secret_access_key", "sentinel");

        let child = Process::spawn(invocation)?;
        let ready = child.ready()?;
        let endpoint = field(&ready, "endpoint")?;
        assert!(endpoint.starts_with("http://127.0.0.1:"));
        assert_eq!(ready["region"], "eu-west-1");
        assert_ne!(ready["credentials"], previous);
        assert_ne!(field(&ready["credentials"], "secretAccessKey")?, "sentinel");
        previous = ready["credentials"].clone();
        child.signal(signal)?;
        let output = child.finish()?;
        assert!(output.status.success());
        assert_eq!(output.stderr, Vec::<u8>::new());
        assert!(std::net::TcpStream::connect(endpoint.trim_start_matches("http://")).is_err());
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn launcher_forwards_termination_and_reaps_the_child_before_exit() -> TestResult {
    use rustix::process::{Pid, test_kill_process};

    let directory = TestDirectory::new()?;
    let root = directory.path();
    let mut invocation = command(root, &["s3", "run"]);

    let script = r#"
import json
import os
import signal

signal.alarm(20)
print(json.dumps([os.getpid(), os.environ["AWS_ENDPOINT_URL_S3"]]), flush=True)
signal.pause()
"#;

    invocation
        .args(BINDING)
        .arg("--")
        .arg(python::command().get_program())
        .args(["-I", "-c", script]);

    let child = Process::spawn(invocation)?;
    let (pid, endpoint): (i32, String) = serde_json::from_value(child.line()?)?;
    let pid = Pid::from_raw(pid).ok_or("invalid child pid")?;
    child.signal("-TERM")?;
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(143));
    assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
    assert!(std::net::TcpStream::connect(endpoint.trim_start_matches("http://")).is_err());
    success(&run(root, &["cache", "stats", "photos", "--json"])?)?;
    directory.finish()?;
    Ok(())
}

#[test]
fn failed_spawn_leaves_the_store_available() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    let mut invocation = command(root, &["s3", "run"]);

    invocation
        .args(BINDING)
        .arg("--")
        .arg(root.join("absent-program"));

    let output = Process::spawn(invocation)?.finish()?;
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(output.stdout, Vec::<u8>::new());
    assert!(!String::from_utf8(output.stderr)?.contains("absent-program"));
    success(&run(root, &["cache", "stats", "photos", "--json"])?)?;
    directory.finish()?;
    Ok(())
}

#[test]
fn delivery_commands_recover_after_the_producer_exits() -> TestResult {
    use mikrio::{EnqueueObjectInput, S3OpenOptions, S3Store};

    // Both values are also tokens in the CLI grammar.
    const KEY: &str = "--";
    const ID: &str = "--json";

    let directory = TestDirectory::new()?;
    let root = directory.path();

    let options = S3OpenOptions::new(root.join("photos"))
        .bucket("field-photos")
        .region("eu-west-1")
        .expected_bucket_owner("012345678901")
        .min_free_bytes(0);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let store = S3Store::open(options).await?;

            let input = EnqueueObjectInput::builder("field-photos", KEY, ID, vec![1])
                .content_length(1)
                .build()?;

            store.enqueue_object(input).await?;
            store.close().await?;
            TestResult::Ok(())
        })?;

    let get = ["delivery", "get", "photos", "--delivery-id", ID, "--json"];
    let receipt = success(&run(root, &get)?)?;
    assert_eq!(receipt["deliveryId"], ID);
    assert_eq!(receipt["key"], KEY);
    assert_eq!(receipt["state"], "Pending");
    assert_eq!(receipt["localAvailable"], true);

    let list = [
        "delivery", "list", "photos", "--state", "pending", "--key", KEY, "--json",
    ];

    assert_eq!(success(&run(root, &list)?)?["items"][0], receipt);

    let flush = ["delivery", "flush", "photos", "--timeout-ms", "1", "--json"];
    let output = run(root, &flush)?;
    assert_eq!(output.status.code(), Some(1));
    let summary: Value = serde_json::from_slice(&output.stdout)?;
    assert_eq!(summary["result"]["timedOut"], true);
    assert_eq!(summary["result"]["pending"], 1);

    let discard = [
        "delivery",
        "discard",
        "photos",
        "--delivery-id",
        ID,
        "--sha256",
        field(&receipt, "sha256")?,
        "--json",
    ];

    assert_eq!(success(&run(root, &discard)?)?["state"], "Discarded");
    assert_eq!(success(&run(root, &flush)?)?["complete"], true);

    #[cfg(unix)]
    {
        let run_worker = ["delivery", "run", "photos", "--json"];
        let worker = Process::spawn(command(root, &run_worker))?;
        assert_eq!(worker.ready()?["command"], "delivery run");
        error(&run(root, &run_worker)?, 1, "operation", "StoreBusy")?;
        worker.signal("-KILL")?;
        assert!(!worker.finish()?.status.success());

        let worker = Process::spawn(command(root, &run_worker))?;
        assert_eq!(worker.ready()?["command"], "delivery run");
        worker.signal("-TERM")?;
        assert!(worker.finish()?.status.success());
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn write_back_readiness_matches_exclusive_worker_ownership() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    let worker = ["delivery", "run", "photos", "--json"];

    for flag in [None, Some("--no-worker"), Some("--offline")] {
        let mut invocation = command(root, &["s3", "serve"]);

        invocation
            .args(BINDING)
            .args(["--write-mode", "write-back", "--json"])
            .args(flag);

        let listener = Process::spawn(invocation)?;
        let ready = listener.ready()?;
        assert_eq!(ready["writeMode"], "WriteBack");
        assert_eq!(ready["offline"], flag == Some("--offline"));
        assert_eq!(ready["worker"], flag.is_none());

        if flag.is_none() {
            error(&run(root, &worker)?, 1, "operation", "StoreBusy")?;
        } else {
            let other = Process::spawn(command(root, &worker))?;
            assert_eq!(other.ready()?["command"], "delivery run");
            other.signal("-TERM")?;
            assert!(other.finish()?.status.success());
        }

        listener.signal("-TERM")?;
        assert!(listener.finish()?.status.success());
    }

    directory.finish()?;
    Ok(())
}
