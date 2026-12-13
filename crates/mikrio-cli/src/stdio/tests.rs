//! Exercise a real failed bind and incomplete rollback without installing
//! process-wide configuration or failure switches in the CLI.

use std::fs;
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use super::Session;

#[path = "../../../mikrio-core/tests/support/directory.rs"]
mod test_directory;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn failed_open_retains_the_original_error_until_removal_is_confirmed() -> TestResult {
    let directory = test_directory::TestDirectory::new()?;
    let root = directory.path().join("fixtures");
    fs::create_dir(&root)?;

    let mut child = Command::new(std::env::current_exe()?)
        .args(["--ignored", "--exact", "stdio::tests::rollback_child"])
        .current_dir(&root)
        .env("TMPDIR", &root)
        .env("TEMP", &root)
        .env("TMP", &root)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;

    let deadline = Instant::now() + Duration::from_secs(30);

    while child.try_wait()?.is_none() {
        if Instant::now() >= deadline {
            child.kill()?;
            child.wait()?;
            return Err("rollback child timed out".into());
        }

        std::thread::sleep(Duration::from_millis(5));
    }

    assert!(child.wait()?.success());
    // An unmatched libtest filter also exits successfully.
    fs::remove_file(root.join("rollback-confirmed"))?;
    assert_eq!(fs::read_dir(root)?.count(), 0);
    directory.finish()?;
    Ok(())
}

#[test]
#[ignore = "owned child with an isolated temporary root"]
fn rollback_child() -> TestResult {
    let root = std::env::temp_dir().canonicalize()?;
    assert_eq!(root, std::env::current_dir()?.canonicalize()?);
    assert_eq!(fs::read_dir(&root)?.count(), 0);

    // Time alone allows storage to start but the listener requires I/O.
    // The single driver cannot progress from directory creation to bind
    // while we place an unrelated file outside the managed store.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;

    let mut session = Session::default();

    let open =
        json!({"schemaVersion": 1, "op": "open", "args": {"scenario": {"schemaVersion": 1}}});

    let close = json!({"schemaVersion": 1, "op": "close"});

    runtime.block_on(async {
        let acquire = session.execute(1, &open);
        tokio::pin!(acquire);

        let sentinel = loop {
            tokio::select! {
                _ = &mut acquire => return Err("setup stopped before directory creation".into()),
                () = tokio::task::yield_now() => {}
            }

            if let Some(entry) = fs::read_dir(&root)?.next() {
                break entry?.path().join("unrelated");
            }
        };

        fs::write(&sentinel, b"preserve")?;
        let reply = acquire.await;
        assert!(reply.exit.is_none());
        let reply: Value = serde_json::from_slice(&reply.bytes(1))?;

        assert_eq!(
            reply["error"],
            json!({
                "code": "CleanupFailed", "closed": false, "openError": "OpenFailed"
            })
        );

        assert_eq!(fs::read(&sentinel)?, b"preserve");
        fs::remove_file(sentinel)?;
        Ok::<_, Box<dyn std::error::Error>>(())
    })?;

    let rejected = runtime.block_on(session.execute(2, &open));
    let rejected: Value = serde_json::from_slice(&rejected.bytes(2))?;
    assert_eq!(rejected["error"]["code"], "InvalidState");
    let reply = runtime.block_on(session.execute(3, &close));
    assert_eq!(reply.exit, Some(ExitCode::FAILURE));
    let reply: Value = serde_json::from_slice(&reply.bytes(3))?;

    assert_eq!(
        reply["error"],
        json!({"code": "OpenFailed", "closed": true})
    );

    fs::write(root.join("rollback-confirmed"), b"")?;
    Ok(())
}
