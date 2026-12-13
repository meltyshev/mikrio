use super::*;
use std::path::PathBuf;
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

type TestResult<T = ()> = Result<T, Box<dyn std::error::Error>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Startup {
    Seeded,
    Bound,
}

pub(super) struct Checkpoint {
    stage: Startup,
    arrived: mpsc::Sender<PathBuf>,
    release: oneshot::Receiver<Result<(), S3TestError>>,
}

impl Checkpoint {
    pub(super) async fn arrive(
        &mut self,
        store: &Store,
        stage: Startup,
    ) -> Result<(), S3TestError> {
        if self.stage != stage {
            return Ok(());
        }

        self.arrived
            .send(store.info().directory().to_owned())
            .await
            .map_err(|_| S3TestError::open("startup observer disappeared"))?;

        (&mut self.release)
            .await
            .map_err(|_| S3TestError::open("startup checkpoint canceled"))?
    }
}

struct Paused {
    waiter: JoinHandle<Result<S3Test, S3TestError>>,
    root: PathBuf,
    arrived: mpsc::Receiver<PathBuf>,
    release: oneshot::Sender<Result<(), S3TestError>>,
}

async fn pause(stage: Startup) -> TestResult<Paused> {
    pause_start(S3Test::builder().bucket("photos"), stage).await
}

async fn pause_start(mut builder: S3TestBuilder, stage: Startup) -> TestResult<Paused> {
    let (arrived, mut receiver) = mpsc::channel(1);
    let (release, resume) = oneshot::channel();

    builder.checkpoint = Some(Checkpoint {
        stage,
        arrived,
        release: resume,
    });

    let waiter = tokio::spawn(builder.start());
    let store = receiver.recv().await.ok_or("startup skipped checkpoint")?;
    let root = store.parent().ok_or("missing fixture parent")?.to_owned();
    assert!(store.is_dir(), "missing store at {stage:?}");

    Ok(Paused {
        waiter,
        root,
        arrived: receiver,
        release,
    })
}

fn run(test: impl Future<Output = TestResult>) -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async { tokio::time::timeout(Duration::from_secs(90), test).await? })
}

#[test]
fn abandoned_start_cleans_up_every_acquired_resource() -> TestResult {
    run(async {
        for stage in [Startup::Seeded, Startup::Bound] {
            let mut paused = pause(stage).await?;
            paused.waiter.abort();
            assert!(paused.waiter.await.is_err_and(|error| error.is_cancelled()));
            assert!(paused.root.is_dir());
            paused.release.send(Ok(())).map_err(|_| "startup stopped")?;

            // The resources own the only sender through fallback shutdown.
            assert!(paused.arrived.recv().await.is_none());
            assert!(!paused.root.try_exists()?, "leaked fixture at {stage:?}");
        }

        Ok(())
    })
}

#[test]
fn failed_start_confirms_rollback_before_returning() -> TestResult {
    run(async {
        for stage in [Startup::Seeded, Startup::Bound] {
            let rule =
                Rule::builder("unused", "PutObject", "photos", Action::LoseResponse).build()?;

            let builder = S3Test::builder().bucket("photos").rules([rule]);
            let paused = pause_start(builder, stage).await?;

            paused
                .release
                .send(Err(S3TestError::open("injected startup failure")))
                .map_err(|_| "startup stopped")?;

            let error = paused.waiter.await?.err().ok_or("startup succeeded")?;
            assert_eq!(error.code(), S3TestErrorCode::OpenFailed);
            assert!(error.closed());
            assert!(error.cleanup().is_none());
            assert!(error.verification_error().is_none());
            assert!(!paused.root.try_exists()?, "leaked fixture at {stage:?}");
        }

        Ok(())
    })
}

#[test]
fn listener_failure_rolls_back_the_seeded_store() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;

    runtime.block_on(async {
        let paused = pause(Startup::Seeded).await?;
        paused.release.send(Ok(())).map_err(|_| "startup stopped")?;

        let error = paused
            .waiter
            .await?
            .err()
            .ok_or("listener started without I/O")?;

        assert_eq!(error.code(), S3TestErrorCode::OpenFailed);
        assert!(error.closed());
        assert!(!paused.root.try_exists()?);
        Ok(())
    })
}

#[test]
fn failed_removal_preserves_unrelated_files_and_resumes_only_the_unfinished_step() -> TestResult {
    run(async {
        for setup in [Ok(()), Err(S3TestError::open("injected startup failure"))] {
            let paused = pause(Startup::Bound).await?;
            let sentinel = paused.root.join("unrelated");
            std::fs::write(&sentinel, b"preserve")?;
            let rollback = setup.is_err();
            paused.release.send(setup).map_err(|_| "startup stopped")?;

            let cleanup = if rollback {
                let error = paused.waiter.await?.err().ok_or("startup succeeded")?;
                assert_eq!(error.code(), S3TestErrorCode::CleanupFailed);
                assert!(!error.closed());
                assert_eq!(error.open_error(), Some(S3TestErrorCode::OpenFailed));

                let setup = std::error::Error::source(&error)
                    .and_then(|cause| cause.downcast_ref::<S3TestError>())
                    .ok_or("lost startup failure")?;

                assert_eq!(setup.code(), S3TestErrorCode::OpenFailed);
                error.cleanup().ok_or("missing rollback handle")?.clone()
            } else {
                let fixture = paused.waiter.await??;
                let error = fixture.close().await.err().ok_or("cleanup succeeded")?;
                assert_eq!(error.code(), S3TestErrorCode::CleanupFailed);
                assert!(!error.closed());
                fixture.cleanup
            };

            assert!(!paused.root.join("store").try_exists()?);
            assert_eq!(std::fs::read(&sentinel)?, b"preserve");
            std::fs::remove_file(sentinel)?;
            cleanup.close().await?;
            cleanup.close().await?;
            assert!(!paused.root.try_exists()?);
        }

        Ok(())
    })
}

#[test]
fn snapshots_do_not_retain_the_owner() -> TestResult {
    run(async {
        let mut paused = pause(Startup::Bound).await?;
        paused.release.send(Ok(())).map_err(|_| "startup stopped")?;
        let fixture = paused.waiter.await??;
        let mut snapshot = fixture.connection();
        let endpoint = std::mem::take(&mut snapshot.endpoint);
        assert_eq!(fixture.connection().endpoint(), endpoint);

        drop(fixture);
        assert!(paused.arrived.recv().await.is_none());
        assert!(!paused.root.try_exists()?);
        assert_eq!(snapshot.region(), "us-east-1");
        Ok(())
    })
}

#[test]
fn failed_verification_survives_removal_failure_and_retry() -> TestResult {
    run(async {
        let paused = pause(Startup::Bound).await?;
        let sentinel = paused.root.join("preserve");
        std::fs::write(&sentinel, b"preserve")?;
        paused.release.send(Ok(())).map_err(|_| "startup stopped")?;
        let fixture = paused.waiter.await??;

        let rule = Rule::builder("unused", "PutObject", "photos", Action::LoseResponse)
            .key("key-sentinel")
            .build()?;

        fixture.arm(rule)?;
        let unused = fixture.verify().unwrap_err();
        assert_eq!(unused.code(), S3TestErrorCode::UnmetRules);

        let error = fixture.close().await.unwrap_err();
        assert_eq!(error.code(), S3TestErrorCode::CleanupFailed);

        assert_eq!(
            error.verification_error(),
            Some(S3TestErrorCode::UnmetRules)
        );

        assert!(!error.closed());
        assert_eq!(error.rules(), unused.rules());
        assert_eq!(error.rules().unwrap()[0].id(), "unused");
        let debug = format!("{error} {error:?} {:?}", error.rules());
        assert!(!debug.contains("key-sentinel"));
        assert!(!debug.contains(paused.root.to_str().unwrap()));

        assert_eq!(
            fixture.verify().unwrap_err().code(),
            S3TestErrorCode::InvalidState
        );

        std::fs::remove_file(sentinel)?;

        for _ in 0..2 {
            let final_error = fixture.close().await.unwrap_err();
            assert!(final_error.closed());
            assert_eq!(final_error.code(), S3TestErrorCode::UnmetRules);
            assert_eq!(final_error.rules(), error.rules());
            assert!(!paused.root.try_exists()?);
        }

        Ok(())
    })
}
