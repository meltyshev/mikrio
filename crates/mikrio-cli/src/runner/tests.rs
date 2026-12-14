use std::collections::BTreeMap;
use std::task::Poll;
use std::time::Duration;

use super::*;

#[path = "../../../mikrio-core/tests/support/python.rs"]
mod python;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn cancellation_during_disposal_joins_the_original_close() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let mut shutdown = Shutdown::register()?;
        let fixture = S3Test::builder().start().await?;
        let mut close = std::pin::pin!(fixture.close());

        // The one driver cannot run the disposal task during this poll.
        std::future::poll_fn(|cx| {
            assert!(close.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        shutdown.request();
        assert_eq!(finish(&fixture, &mut shutdown, Ok(0)).await?, 1);
        assert_eq!(finish(&fixture, &mut shutdown, Ok(7)).await?, 7);
        assert_eq!(close.await?.rules().len(), 0);
        Ok(())
    })
}

#[test]
fn cancellation_at_spawn_reaps_the_child_and_preserves_the_parent_environment() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let mut shutdown = Shutdown::register()?;
        let fixture = S3Test::builder().start().await?;
        let environment = || std::env::vars_os().collect::<BTreeMap<_, _>>();
        let before = environment();
        let mut command = Command::new(python::command().get_program());

        command
            .args(["-I", "-c", "import time; time.sleep(20)"])
            .kill_on_drop(true);

        configure(&mut command, &fixture.connection());
        shutdown.request();
        let work = child::run(command, &mut shutdown, std::future::pending());
        let result = tokio::time::timeout(Duration::from_secs(10), work).await;
        fixture.close().await?;
        assert_ne!(result??, 0);
        assert!(environment() == before, "runner changed its environment");
        Ok(())
    })
}
