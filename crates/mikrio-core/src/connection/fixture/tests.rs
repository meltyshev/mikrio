use super::*;
use crate::connection::context;
use std::task::Poll;
use tokio::sync::oneshot;

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[test]
fn failed_open_waits_for_the_worker_before_removal() -> TestResult {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .max_blocking_threads(1)
        .build()?;

    runtime.block_on(async {
        let mut fixture = FixtureDirectory::create().await?;
        let directory = fixture.root.as_ref().ok_or("missing fixture root")?;
        let owner = Arc::downgrade(directory);
        let root = directory.path.clone();
        let store = directory.create_store()?;
        let path = store.path.clone();
        let worker = context(runtime.handle().id(), store.identity, &path)?;
        fixture.store = Some(Arc::new(store));
        let (arrived, paused) = oneshot::channel();
        let (release, resume) = oneshot::channel();
        let sentinel = root.join("unrelated");
        std::fs::write(&sentinel, b"preserve")?;

        *worker
            .test_hooks
            .failed_open
            .lock()
            .map_err(|_| "failed open hook")? = Some((arrived, resume));

        let result = Connection::open_inner(
            path.clone(),
            Some("us-east-1".into()),
            crate::OpenMode::CreateIfMissing,
            crate::initialize::Target::Local(&crate::metadata::migration::LOCAL_REGISTRY),
            Some(&mut fixture),
        )
        .await;

        assert!(matches!(result, Err(ConnectionError::Open(_))));
        paused.await?;
        drop(worker);

        // Cancel a waiter after the failed reply while SQLite is still live.
        {
            let mut removal = std::pin::pin!(fixture.remove());

            std::future::poll_fn(|cx| {
                assert!(removal.as_mut().poll(cx).is_pending());
                Poll::Ready(())
            })
            .await;
        }

        // Drain any work already queued on the single blocking thread. A
        // pending future alone would also pass if removal had been dispatched.
        let intact = tokio::task::spawn_blocking(move || path.join("store.json").is_file()).await?;
        assert!(intact);
        release.send(()).map_err(|()| "worker disappeared")?;
        assert!(fixture.remove().await.is_err());
        assert!(!root.join("store").try_exists()?);
        assert_eq!(std::fs::read(&sentinel)?, b"preserve");
        std::fs::remove_file(sentinel)?;
        fixture.remove().await?;
        assert!(owner.upgrade().is_none());
        assert!(!root.try_exists()?);

        fixture.remove().await?;

        assert!(matches!(
            fixture.open().await,
            Err(ConnectionError::StoreClosed)
        ));

        Ok(())
    })
}

#[test]
fn refuses_relative_temporary_roots() {
    assert!(Root::create(Path::new(".")).is_err());
}

#[cfg(unix)]
#[test]
fn rejects_unprotected_roots_and_substituted_entries() -> TestResult {
    use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};

    let root = Root::create(&std::env::temp_dir())?;
    assert_eq!(root.directory.metadata()?.mode() & 0o777, 0o700);

    root.directory
        .set_permissions(std::fs::Permissions::from_mode(0o777))?;

    assert!(Root::create(&root.path).is_err());

    root.directory
        .set_permissions(std::fs::Permissions::from_mode(0o700))?;

    let store = root.create_store()?;
    let original = root.path.join("original");
    std::fs::rename(&store.path, &original)?;
    std::fs::create_dir(&store.path)?;
    assert!(store.remove().is_err());

    let sentinel = store.path.join("sentinel");
    std::fs::write(&sentinel, b"unrelated")?;
    assert!(store.check().is_err());
    assert_eq!(std::fs::read(&sentinel)?, b"unrelated");
    std::fs::remove_file(sentinel)?;
    std::fs::remove_dir(&store.path)?;
    symlink(&original, &store.path)?;
    assert!(store.remove().is_err());
    std::fs::remove_file(&store.path)?;
    std::fs::rename(original, &store.path)?;
    symlink(&root.path, store.path.join("link"))?;
    assert!(store.clear().is_err());
    std::fs::remove_file(store.path.join("link"))?;
    store.clear()?;
    store.remove()?;
    root.remove()?;
    Ok(())
}
