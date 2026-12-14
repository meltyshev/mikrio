//! Kill an isolated producer or worker at the same native and SQL barriers
//! used by the local publication tests.

use std::path::Path;

use super::*;
use crate::test_process::{Probe, process_scenario, read_exit};

const CHILD: &str = "connection::s3::tests::crash::delivery_child";

fn checkpoint(point: &str) -> std::io::Result<()> {
    if std::env::var("mikrio_probe_mode").as_deref() == Ok(point) {
        let mut output = std::io::stdout().lock();
        writeln!(output, "PROBE {point}")?;
        output.flush()?;
        read_exit()?;
    }

    Ok(())
}

#[test]
#[ignore = "Owned delivery producer or worker terminated by the parent"]
fn delivery_child() -> TestResult {
    let path = std::env::var_os("mikrio_probe_directory").ok_or("missing directory")?;
    let mode = std::env::var("mikrio_probe_mode")?;
    let is_worker = mode.starts_with("delivery.claim") || mode.starts_with("delivery.dispatch");
    let options = if is_worker {
        Options::existing(Path::new(&path))?
    } else {
        settings(path.into())
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let mut store = S3Connection::open(options).await?;
            crate::protocol_fault::install(checkpoint)?;

            if mode.starts_with("s3.mutation") {
                let listener = TcpListener::bind("127.0.0.1:0")?;
                store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;
                store
                    .put_object(submission("photo")?, &b"a"[..], || {
                        Ok(crate::integrity::ExpectedDigests::default())
                    })
                    .await?;
            } else if is_worker {
                let listener = TcpListener::bind("127.0.0.1:0")?;
                store.use_fixture(listener.local_addr()?.port(), "temporary", "fixture")?;
                let worker = store.start_delivery().await?;
                worker.wait().await?;
            } else {
                store
                    .enqueue_object("job".into(), submission("photo")?, &b"a"[..])
                    .await?;
            }

            Err("missed delivery checkpoint".into())
        })
}

#[test]
fn only_an_abandoned_write_can_be_replaced_and_reuse_stays_fenced() -> TestResult {
    let _scenario = process_scenario()?;
    let directory = TestDirectory::new()?;
    let options = options(&directory);
    let point = "s3.mutation.commit.after";
    let mut child = Probe::start(&options.directory, point, CHILD)?;
    assert_eq!(child.observation()?, point);

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0")?;
            let port = listener.local_addr()?.port();
            let request = submission("photo")?;
            let target = ReadRequest::new(request.bucket, request.key, None);
            let mut store = S3Connection::open(options.clone()).await?;
            store.use_fixture(port, "temporary", "fixture")?;

            assert!(matches!(
                store.delete_object(target.clone(), None).await,
                Err(Error::Local(error)) if error.failure() == OperationFailure::StoreBusy
            ));

            assert_eq!(store.get_cache_stats().await?.remote_requests, 0);
            store.close().await?;
            child.kill_and_wait()?;

            let mut store = S3Connection::open(options.clone()).await?;
            store.use_fixture(port, "temporary", "fixture")?;
            assert_eq!(store.get_cache_stats().await?.remote_requests, 0);

            let origin = tokio::task::spawn_blocking(move || {
                respond(
                    &listener,
                    "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n",
                )
            });

            store.delete_object(target.clone(), None).await?;
            assert!(origin.await??.starts_with("DELETE /field-photos/photo"));
            store.close().await?;

            let store = S3Connection::open(options).await?;
            let operation = Arc::new(store.local.admit()?);
            let selection = Selection::from(&target);

            assert!(
                operation
                    .cache(move |db| db.cache_entry(&selection, false))
                    .await?
                    .is_none()
            );

            drop(operation);
            store.close().await?;
            TestResult::Ok(())
        })?;

    directory.finish()?;
    Ok(())
}

#[test]
fn crash_recovery_distinguishes_staging_custody_and_possible_dispatch() -> TestResult {
    let _scenario = process_scenario()?;
    let directory = TestDirectory::new()?;
    let options = options(&directory);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    let store = runtime.block_on(S3Connection::open(options.clone()))?;
    runtime.block_on(store.close())?;

    for point in [
        "delivery.reserve.commit.after",
        "staging.create.after",
        "delivery.part.commit.after",
        "fs.FileSync.After",
        #[cfg(target_os = "macos")]
        "fs.DeviceSync.After",
        "fs.Rename.After",
        "fs.DestinationSync.After",
        "fs.SourceSync.After",
        "delivery.accept.commit.before",
        "delivery.accept.commit.after",
        "delivery.claim.commit.after",
        "delivery.dispatch.commit.after",
    ] {
        let mut child = Probe::start(&options.directory, point, CHILD)?;
        assert_eq!(child.observation()?, point);
        child.kill_and_wait()?;

        runtime.block_on(async {
            let store = S3Connection::open(options.clone()).await?;

            let expected = match point {
                "delivery.accept.commit.after" | "delivery.claim.commit.after" => {
                    Some(DeliveryState::Pending)
                }
                "delivery.dispatch.commit.after" => Some(DeliveryState::Uncertain),
                _ => None,
            };

            if let Some(state) = expected {
                let replay = store
                    .enqueue_object("job".into(), submission("photo")?, &b"a"[..])
                    .await?;
                assert_eq!(replay.state, state, "{point}");
                let receipt = store.get_delivery("job".into()).await?;
                assert_eq!(receipt.state, state, "{point}");
                assert!(receipt.local_available);
                let (mut body, length) = store.get_delivery_body("job".into()).await?;
                assert_eq!(length, 1);
                assert_eq!(body.read_all(1).await?, b"a");
                assert_eq!(store.get_cache_stats().await?.delivery_bytes, 1);
            } else {
                assert!(matches!(
                    store.get_delivery("job".into()).await,
                    Err(Error::Local(error)) if error.failure() == OperationFailure::NoSuchDelivery
                ));

                tokio::time::timeout(Duration::from_secs(10), async {
                    loop {
                        let stats = store.get_cache_stats().await?;
                        assert_eq!(stats.resident_bytes, 0);

                        if stats.retired_bytes + stats.reserved_bytes == 0 {
                            return TestResult::Ok(());
                        }

                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                })
                .await??;
            }

            assert_eq!(store.get_cache_stats().await?.remote_requests, 0);
            store.close().await?;
            TestResult::Ok(())
        })?;
    }

    directory.finish()?;
    Ok(())
}

#[test]
fn local_reads_recover_only_abandoned_uploads() -> TestResult {
    let _scenario = process_scenario()?;
    let directory = TestDirectory::new()?;
    let mut options = options(&directory);
    options.write_mode = WriteMode::WriteBack;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let store = S3Connection::open(options.clone()).await?;
            store
                .enqueue_object("job".into(), submission("photo")?, &b"a"[..])
                .await?;
            store.close().await?;

            let point = "delivery.dispatch.commit.after";
            let mut child = Probe::start(&options.directory, point, CHILD)?;
            assert_eq!(child.observation()?, point);

            options.offline = true;
            options.freshness = None;
            options.create_if_missing = None;
            let store = S3Connection::open(options).await?;
            let request = submission("photo")?;
            let target = ReadRequest::new(request.bucket, request.key, None);
            let head = store.head_object(target.clone(), false).await?;
            assert_eq!(head.headers["x-mikrio-delivery-state"], "Uploading");
            child.kill_and_wait()?;

            let head = store.head_object(target, false).await?;
            assert_eq!(head.headers["x-mikrio-delivery-state"], "Uncertain");
            assert_eq!(store.get_cache_stats().await?.remote_requests, 0);
            store.close().await?;
            TestResult::Ok(())
        })?;

    directory.finish()?;
    Ok(())
}

fn completion(
    id: String,
    etag: String,
) -> Result<CompleteRequest<String>, Box<dyn std::error::Error>> {
    let request = submission("photo")?;

    Ok(CompleteRequest {
        upload: UploadRequest {
            bucket: request.bucket,
            key: request.key,
            expected_owner: None,
            upload_id: id,
        },
        parts: CompletionParts::from_origin([SelectedPart {
            part_number: PartNumber::new(1)?,
            etag,
            checksum: None,
        }])?,
        conditions: WriteConditions::default(),
        content_length: None,
        checksum: None,
        checksum_type: None,
    })
}

#[test]
#[ignore = "Owned local multipart producer controlled by the parent"]
fn assembly_child() -> TestResult {
    use crate::multipart::{CreateRequest, MultipartChecksum};

    let path = std::env::var_os("mikrio_probe_directory").ok_or("missing directory")?;
    let mut options = settings(path.into());
    options.write_mode = WriteMode::WriteBack;

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?
        .block_on(async {
            let store = S3Connection::open(options).await?;
            let input = submission("photo")?;

            let upload = store
                .create_multipart_upload(CreateRequest {
                    bucket: input.bucket.clone(),
                    key: input.key.clone(),
                    expected_owner: None,
                    representation: input.representation,
                    metadata: input.metadata,
                    tags: None,
                    checksum: MultipartChecksum::resolve(None, None)?,
                })
                .await?;

            let part = store
                .upload_part(
                    UploadRequest {
                        bucket: input.bucket,
                        key: input.key,
                        upload_id: upload.upload_id.clone(),
                        expected_owner: None,
                    },
                    PartNumber::new(1)?,
                    input.content_length,
                    input.integrity,
                    &b"a"[..],
                    || Ok(crate::integrity::ExpectedDigests::default()),
                )
                .await?;

            writeln!(
                std::io::stdout(),
                "PROBE {} {}",
                upload.upload_id,
                part.etag
            )?;

            std::io::stdout().flush()?;
            crate::protocol_fault::install(checkpoint)?;
            let request = completion(upload.upload_id, part.etag)?;

            // Only the abort winner releases this process to finish assembly.
            assert!(store.complete_multipart_upload(request).await.is_err());
            store.close().await?;
            Ok(())
        })
}

#[test]
fn assembly_survives_interruption_and_cannot_publish_after_abort() -> TestResult {
    const ASSEMBLY: &str = "connection::s3::tests::crash::assembly_child";
    let _scenario = process_scenario()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;

    for point in [
        "delivery.part.commit.after",
        "delivery.accept.commit.after",
        "fs.FileSync.After",
    ] {
        let directory = TestDirectory::new()?;
        let mut options = options(&directory);
        options.write_mode = WriteMode::WriteBack;
        let store = runtime.block_on(S3Connection::open(options.clone()))?;
        runtime.block_on(store.close())?;

        let mut child = Probe::start(&options.directory, point, ASSEMBLY)?;
        let manifest = child.observation()?;
        let (id, etag) = manifest.split_once(' ').ok_or("missing part")?;
        let request = completion(id.into(), etag.into())?;
        assert_eq!(child.observation()?, point);
        let abort = point == "fs.FileSync.After";

        if !abort {
            child.kill_and_wait()?;
        }

        runtime.block_on(async {
            options.offline = true;
            options.freshness = None;
            options.create_if_missing = None;
            let store = S3Connection::open(options).await?;

            let target = ReadRequest::new(
                request.upload.bucket.clone(),
                request.upload.key.clone(),
                None,
            );

            if abort {
                store.abort_multipart_upload(request.upload).await?;
                child.finish()?;

                assert!(matches!(
                    store.get_object(target, false).await,
                    Err(Error::OfflineMiss)
                ));

                assert_eq!(store.get_cache_stats().await?.delivery_bytes, 0);
            } else {
                if point == "delivery.part.commit.after" {
                    assert!(matches!(
                        store.get_object(target.clone(), false).await,
                        Err(Error::OfflineMiss)
                    ));
                }

                let result = store.complete_multipart_upload(request).await?;
                assert!(result.delivery.is_some());
                let (_, mut body) = store.get_object(target, false).await?;
                assert_eq!(body.read_all(1).await?, b"a");
                assert_eq!(store.get_cache_stats().await?.delivery_bytes, 1);
            }

            store.close().await?;
            Ok::<_, Box<dyn std::error::Error>>(())
        })?;

        directory.finish()?;
    }

    Ok(())
}
