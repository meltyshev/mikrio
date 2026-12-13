//! Exercise argv, standard streams, cancellation and ownership in real children.

use std::path::Path;
use std::process::{Command, Stdio};

use super::*;

const RETRY: &[u8] = include_bytes!("../../../../examples/scenarios/retry.json");

fn runner(root: &Path) -> Command {
    let mut child = command(root, &["test", "run"]);
    let fixtures = root.join("fixtures");

    child
        .env("TMPDIR", &fixtures)
        .env("TEMP", &fixtures)
        .env("TMP", &fixtures)
        .env("AWS_PROFILE", "profile-sentinel")
        .env("AWS_SECRET_ACCESS_KEY", "credential-sentinel")
        .env("AWS_ENDPOINT_URL", "url-sentinel")
        .env("AWS_EC2_METADATA_DISABLED", "false")
        .env("mikrio_region", "INVALID");

    child
}

fn program(root: &Path, options: &[&str], script: &str) -> Command {
    let mut child = runner(root);

    child
        .args(options)
        .arg("--")
        .arg(python::command().get_program())
        .args(["-I", "-c", script]);

    child
}

#[test]
fn child_receives_literal_arguments_private_settings_and_standard_streams() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    fs::create_dir(root.join("fixtures"))?;

    let script = r#"
import os
import sys

env = os.environ
aws = {key: value for key, value in env.items() if key.startswith("AWS_")}
assert aws == {"AWS_EC2_METADATA_DISABLED": "true"}
assert env["MIKRIO_S3_ENDPOINT"].startswith("http://127.0.0.1:")
assert env["MIKRIO_S3_REGION"] == "us-east-1"
assert env["MIKRIO_S3_PATH_STYLE"] == "true"
assert env["MIKRIO_S3_ACCESS_KEY_ID"] and env["MIKRIO_S3_SECRET_ACCESS_KEY"]
assert sys.argv[1:7] == ["--json", "--help", "--version", "a b", "$HOME", "--"]

if os.name == "posix":
    assert os.fsencode(sys.argv[7]) == b"\xff"

assert sys.stdin.buffer.read() == b"input"
sys.stdout.buffer.write(b"output")
sys.stderr.buffer.write(b"diagnostic")
"#;

    for options in [&[][..], &["--bucket", "photos", "--bucket", "reports"]] {
        let mut child = program(root, options, script);

        child
            .stdin(Stdio::piped())
            .args(["--json", "--help", "--version", "a b", "$HOME", "--"]);

        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;

            child.arg(std::ffi::OsStr::from_bytes(b"\xff"));
        }

        let mut child = Process::spawn(child)?;
        child.input(b"input")?;
        let output = child.finish()?;
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(output.stdout, b"output");
        assert_eq!(output.stderr, b"diagnostic");
        assert_eq!(fs::read_dir(root.join("fixtures"))?.count(), 0);
    }

    directory.finish()?;
    Ok(())
}

#[test]
fn invalid_setup_never_starts_the_program_and_the_file_size_limit_is_inclusive() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    let path = root.join("path-sentinel");
    fs::create_dir(root.join("fixtures"))?;
    let scenario = ["--scenario", "path-sentinel"];
    let script = "open('started', 'w').close()";

    for options in [
        &["--bucket", "INVALID"][..],
        &["--bucket", "photos", "--bucket", "photos"],
        &["--bucket", "photos", "--scenario", "path-sentinel"],
        &["--unknown"],
        &["--json"],
        &scenario,
    ] {
        let output = Process::spawn(program(root, options, script))?.finish()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty(), "unexpected runner output");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("sentinel"));
    }

    let mut bytes = br#"{"schemaVersion":1.0}"#.to_vec();
    bytes.resize(256 * 1024, b' ');
    bytes.push(b' ');

    for invalid in [
        bytes.as_slice(),
        br#"{"schemaVersion":1,"\u0073chemaVersion":1}"#,
        br#"{"schemaVersion":1,"private":"scenario-sentinel"}"#,
    ] {
        fs::write(&path, invalid)?;
        let output = Process::spawn(program(root, &scenario, script))?.finish()?;
        assert_eq!(output.status.code(), Some(2));
        assert!(!String::from_utf8_lossy(&output.stderr).contains("sentinel"));
    }

    assert!(!root.join("started").exists());
    bytes.pop();
    fs::write(path, bytes)?;
    let output = Process::spawn(program(root, &scenario, script))?.finish()?;
    assert_eq!(output.status.code(), Some(0));
    assert!(root.join("started").is_file());
    assert_eq!(fs::read_dir(root.join("fixtures"))?.count(), 0);
    directory.finish()?;
    Ok(())
}

#[test]
fn child_failures_take_precedence_over_verification_and_cleanup_diagnostics() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    let fixtures = root.join("fixtures");
    fs::create_dir(&fixtures)?;
    fs::write(root.join("retry.json"), RETRY)?;
    let scenario = ["--scenario", "retry.json"];
    let mut missing = runner(root);
    missing.args(scenario).args(["--", "./absent-sentinel"]);
    let output = Process::spawn(missing)?.finish()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "unexpected runner output");
    let diagnostic = String::from_utf8(output.stderr)?;
    assert!(diagnostic.contains("UnmetRules"));
    assert!(diagnostic.contains("runner failed"));
    assert!(!diagnostic.contains("sentinel"));

    for (status, expected, obstruct) in [(0, 1, false), (0, 1, true), (7, 7, true)] {
        let script = r#"
import os
import sys
from pathlib import Path

if sys.argv[1] == "true":
    fixture = next(Path(os.environ["TMPDIR"]).iterdir())
    (fixture / "path-sentinel").touch()

sys.exit(int(sys.argv[2]))
"#;

        let mut child = program(root, &scenario, script);

        child.args([
            &obstruct.to_string(),
            &status.to_string(),
            "argument-sentinel",
        ]);

        let output = Process::spawn(child)?.finish()?;
        assert_eq!(output.status.code(), Some(expected));
        assert!(output.stdout.is_empty(), "unexpected runner output");
        let diagnostic = String::from_utf8(output.stderr)?;
        assert!(diagnostic.contains("UnmetRules"));
        assert_eq!(diagnostic.contains("CleanupFailed"), obstruct);
        assert!(!diagnostic.contains("sentinel"));

        if obstruct {
            let fixture = fs::read_dir(&fixtures)?.next().ok_or("no fixture")??.path();
            fs::remove_file(fixture.join("path-sentinel"))?;
            fs::remove_dir(fixture)?;
        }

        assert_eq!(fs::read_dir(&fixtures)?.count(), 0);
    }

    directory.finish()?;
    Ok(())
}

#[test]
fn a_clean_fixture_preserves_the_native_child_status() -> TestResult {
    let directory = TestDirectory::new()?;
    let root = directory.path();
    fs::create_dir(root.join("fixtures"))?;

    for (script, expected) in [
        ("import sys; sys.exit(7)", 7),
        #[cfg(unix)]
        (
            "import os, signal; os.kill(os.getpid(), signal.SIGTERM)",
            143,
        ),
        #[cfg(windows)]
        ("import sys; sys.exit(513)", 513),
    ] {
        let output = Process::spawn(program(root, &[], script))?.finish()?;
        assert_eq!(output.status.code(), Some(expected));
        assert!(output.stdout.is_empty() && output.stderr.is_empty());
        assert_eq!(fs::read_dir(root.join("fixtures"))?.count(), 0);
    }

    directory.finish()?;
    Ok(())
}

#[cfg(unix)]
#[test]
fn cancellation_awaits_acquisition_and_forwards_the_signal_to_the_owned_child() -> TestResult {
    use std::time::{Duration, Instant};

    use rustix::process::{Pid, test_kill_process};

    let directory = TestDirectory::new()?;
    let root = directory.path();
    let fixtures = root.join("fixtures");
    fs::create_dir(&fixtures)?;
    let child = Process::spawn(program(root, &["--bucket", "photos"], "print('started')"))?;
    let deadline = Instant::now() + Duration::from_secs(20);

    while fs::read_dir(&fixtures)?.next().is_none() {
        if Instant::now() >= deadline {
            return Err("fixture acquisition did not begin".into());
        }

        std::thread::yield_now();
    }

    child.signal("-TERM")?;
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty(), "unexpected runner output");
    assert_eq!(fs::read_dir(&fixtures)?.count(), 0);

    let script = r"
import os
import signal

signal.alarm(20)
print(os.getpid(), flush=True)
signal.pause()
";

    let child = Process::spawn(program(root, &[], script))?;
    let pid = child.line()?.as_i64().ok_or("missing pid")?;
    let pid = Pid::from_raw(i32::try_from(pid)?).ok_or("invalid pid")?;
    child.signal("-TERM")?;
    let output = child.finish()?;
    assert_eq!(output.status.code(), Some(143));
    assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
    assert_eq!(fs::read_dir(&fixtures)?.count(), 0);
    directory.finish()?;
    Ok(())
}
