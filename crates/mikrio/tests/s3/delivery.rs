use super::*;
use mikrio::{
    DeleteObjectInput, DeliveryState, DiscardDeliveryInput, EnqueueObjectInput,
    FlushDeliveriesInput, GetDeliveryBodyInput, GetDeliveryInput, ListDeliveriesInput,
    MutationOutcome,
};

pub(super) fn submit(
    id: &str,
    key: &str,
    bytes: Vec<u8>,
) -> Result<EnqueueObjectInput, mikrio::StorageError> {
    let length = u64::try_from(bytes.len()).unwrap_or(u64::MAX);

    EnqueueObjectInput::builder(BUCKET, key, id, bytes)
        .content_length(length)
        .content_type("image/jpeg")
        .metadata(vec![("Camera".to_owned(), "north".to_owned())])
        .build()
}

#[test]
fn full_directory_replays_and_protects_until_explicit_discard() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?
        .block_on(async {
            let store =
                S3Store::open(options(&directory).min_free_bytes(0).capacity_bytes(4)).await?;

            let original = || submit("job", KEY, vec![1; 4]);
            let receipt = store.enqueue_object(original()?).await?;
            assert_eq!(receipt.state(), DeliveryState::Pending);
            assert_eq!(receipt.attempts(), 0);

            assert_eq!(
                receipt.sha256(),
                "27ecd0a598e76f8a2fd264d427df0a119903e8eae384e478902541756f089dd1"
            );

            store.close().await?;

            let store = S3Store::open(options(&directory)).await?;
            let replay = store.enqueue_object(original()?).await?;
            assert_eq!(receipt.accepted_at(), replay.accepted_at());

            for input in [
                submit("job", KEY, vec![2; 4])?,
                submit("job", "other", vec![1; 4])?,
                submit("another", KEY, vec![1; 4])?,
                EnqueueObjectInput::builder(BUCKET, KEY, "job", vec![1; 4])
                    .content_length(4)
                    .build()?,
            ] {
                let error = store.enqueue_object(input).await.unwrap_err();
                assert_eq!(error.code(), ErrorCode::DeliveryConflict);

                assert_eq!(
                    error.mutation_outcome(),
                    Some(&MutationOutcome::NotCommitted)
                );
            }

            let error = store
                .enqueue_object(submit("extra", "next", vec![1])?)
                .await
                .unwrap_err();

            assert_eq!(error.code(), ErrorCode::CapacityExceeded);

            let error = store
                .delete_object(DeleteObjectInput::builder(BUCKET, KEY).build()?)
                .await
                .unwrap_err();

            assert_eq!(error.code(), ErrorCode::DeliveryConflict);
            assert_eq!(store.clear_cache().await?.entries_skipped(), 1);
            let stats = store.get_cache_stats().await?;
            assert_eq!(stats.remote_requests(), 0);
            assert_eq!(stats.delivery_bytes(), 4);
            assert_eq!(stats.evictable_bytes(), 0);

            let summary = store
                .flush_deliveries(FlushDeliveriesInput::builder(10).build()?)
                .await?;

            assert_eq!(summary.total(), 1);
            assert!(summary.timed_out());

            let mut body = store
                .get_delivery_body(GetDeliveryBodyInput::builder("job").build()?)
                .await?;

            let discard = || DiscardDeliveryInput::builder("job", receipt.sha256()).build();
            let wrong = DiscardDeliveryInput::builder("job", "0".repeat(64)).build()?;
            assert!(store.discard_delivery(wrong).await.is_err());

            for _ in 0..2 {
                assert_eq!(
                    store.discard_delivery(discard()?).await?.state(),
                    DeliveryState::Discarded
                );
            }

            assert_eq!(body.read_all(4).await?, [1; 4]);
            assert!(store.enqueue_object(original()?).await.is_err());

            let summary = store
                .flush_deliveries(FlushDeliveriesInput::builder(10).build()?)
                .await?;

            assert_eq!(summary.total(), 0);
            assert!(summary.complete());
            store.close().await?;
            Ok(())
        })
}

#[test]
fn replay_verifies_every_retained_block_before_acknowledging_custody() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?
        .block_on(async {
            let settings = options(&directory).min_free_bytes(0);
            let store = S3Store::open(settings.clone()).await?;
            let large = || submit("damaged", "large", vec![1; (1 << 20) + 1]);
            let small = || submit("missing", "small", vec![2]);
            store.enqueue_object(large()?).await?;
            store.enqueue_object(small()?).await?;
            store.close().await?;

            for shard in std::fs::read_dir(directory.path().join("cache/objects"))? {
                for entry in std::fs::read_dir(shard?.path())? {
                    let file = entry?;

                    if file.metadata()?.len() == 1 {
                        std::fs::remove_file(file.path())?;
                    } else {
                        let mut bytes = std::fs::read(file.path())?;
                        bytes[1 << 20] = 3;
                        std::fs::write(file.path(), bytes)?;
                    }
                }
            }

            let store = S3Store::open(settings).await?;

            for (id, input) in [("missing", small()?), ("damaged", large()?)] {
                let error = store.enqueue_object(input).await.unwrap_err();
                assert_eq!(error.code(), ErrorCode::StoreCorrupt);

                let receipt = store
                    .get_delivery(GetDeliveryInput::builder(id).build()?)
                    .await?;

                assert!(!receipt.local_available());
                assert_eq!(receipt.state(), DeliveryState::Pending);
            }

            let stats = store.get_cache_stats().await?;
            assert_eq!(stats.remote_requests(), 0);
            assert_eq!(stats.delivery_bytes(), (1 << 20) + 2);
            store.close().await?;
            Ok(())
        })
}

#[test]
fn damage_after_dispatch_blocks_an_incomplete_put_and_allows_discard() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 2 << 20).await?;
            let producer = open_s3_fixture(settings.clone(), &server).await?;
            let mut bytes = vec![1; (1 << 20) + 1];
            let receipt = producer
                .enqueue_object(submit("job", KEY, bytes.clone())?)
                .await?;
            producer.close().await?;

            // The first verified block starts the PUT before the second fails.
            bytes[1 << 20] = 2;
            for shard in std::fs::read_dir(directory.path().join("cache/objects"))? {
                for entry in std::fs::read_dir(shard?.path())? {
                    std::fs::write(entry?.path(), &bytes)?;
                }
            }

            let store = open_s3_fixture(settings, &server).await?;
            let worker = store.start_delivery().await?;
            let result = store
                .flush_deliveries(FlushDeliveriesInput::builder(8000).build()?)
                .await?;
            worker.close().await?;
            assert_eq!(result.blocked(), 1);
            assert_eq!(store.get_cache_stats().await?.remote_requests(), 1);

            let job = store
                .get_delivery(GetDeliveryInput::builder("job").build()?)
                .await?;
            assert_eq!(job.state(), DeliveryState::Blocked);
            assert_eq!(job.last_error_code(), Some("LocalIntegrity"));
            assert!(!job.local_available());
            let head = HeadObjectInput::builder(BUCKET, KEY).build()?;
            assert_eq!(
                origin.head_object(head).await.unwrap_err().code(),
                ErrorCode::NoSuchKey
            );

            let discard = DiscardDeliveryInput::builder("job", receipt.sha256()).build()?;
            assert_eq!(
                store.discard_delivery(discard).await?.state(),
                DeliveryState::Discarded
            );
            assert_eq!(store.get_cache_stats().await?.delivery_bytes(), 0);
            store.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn another_connection_publishes_and_preserves_a_competing_writer() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let producer = open_s3_fixture(settings.clone(), &server).await?;
            let other = open_s3_fixture(settings, &server).await?;

            origin
                .put_object(
                    PutObjectInput::builder(BUCKET, "taken", vec![1; 4])
                        .metadata(vec![("mikrio-delivery-token".into(), "different".into())])
                        .build()?,
                )
                .await?;

            producer
                .enqueue_object(submit("one", KEY, vec![2; 4])?)
                .await?;

            producer
                .enqueue_object(submit("two", "taken", vec![1; 4])?)
                .await?;

            assert_eq!(
                read(&producer, KEY).await.unwrap_err().code(),
                ErrorCode::NoSuchKey
            );

            let page = producer
                .list_deliveries(ListDeliveriesInput::builder().max_results(1).build()?)
                .await?;

            assert_eq!(page.items()[0].delivery_id(), "one");
            let token = page.next_continuation_token().ok_or("missing cursor")?;

            let second = ListDeliveriesInput::builder()
                .continuation_token(token)
                .build()?;

            assert_eq!(
                other.list_deliveries(second).await?.items()[0].delivery_id(),
                "two"
            );

            let wrong = ListDeliveriesInput::builder()
                .continuation_token(token)
                .key(KEY)
                .build()?;

            assert!(other.list_deliveries(wrong).await.is_err());
            producer.close().await?;

            let mut held = other
                .get_delivery_body(GetDeliveryBodyInput::builder("one").build()?)
                .await?;

            let worker = other.start_delivery().await?;
            let error = other.start_delivery().await.err().ok_or("two workers")?;
            assert_eq!(error.code(), ErrorCode::StoreBusy);

            let result = other
                .flush_deliveries(FlushDeliveriesInput::builder(8000).build()?)
                .await?;

            worker.close().await?;

            let one = other
                .get_delivery(GetDeliveryInput::builder("one").build()?)
                .await?;

            let two = other
                .get_delivery(GetDeliveryInput::builder("two").build()?)
                .await?;

            assert_eq!(one.state(), DeliveryState::Confirmed, "{one:?}");
            assert_eq!(two.state(), DeliveryState::Conflict, "{two:?}");
            assert_eq!(result.conflicts(), 1);
            assert!(!result.complete());
            assert_eq!(held.read_all(4).await?, [2; 4]);
            assert_eq!(read(&other, KEY).await?, [2; 4]);
            assert_eq!(read(&other, "taken").await?, [1; 4]);
            assert_eq!(other.get_cache_stats().await?.delivery_bytes(), 4);

            other.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn rejected_inputs_never_publish_and_list_cursors_bind_the_original_filter() -> TestResult {
    let directory = TestDirectory::new()?;

    for id in ["", "mikrio-private", "two/parts"] {
        assert!(submit(id, KEY, vec![]).is_err());
    }

    let builder = || EnqueueObjectInput::builder(BUCKET, KEY, "job", vec![1]);

    assert!(builder().build().is_err());
    assert!(builder().content_length((5 << 40) + 1).build().is_err());

    for (name, value) in [
        ("Mikrio-Delivery-Token", "reserved".into()),
        ("camera", "a".repeat(2000)),
    ] {
        assert!(
            builder()
                .content_length(1)
                .metadata(vec![(name.into(), value)])
                .build()
                .is_err()
        );
    }

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;

    runtime.block_on(async {
        let store = S3Store::open(options(&directory).min_free_bytes(0)).await?;

        for input in [
            builder().content_length(0).build()?,
            builder().content_length(2).build()?,
            builder()
                .content_length(1)
                .checksum_crc32("AAAAAA==")
                .build()?,
            builder()
                .content_length(1)
                .checksum_sha256("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=")
                .build()?,
        ] {
            let error = store.enqueue_object(input).await.unwrap_err();

            assert_eq!(
                error.mutation_outcome(),
                Some(&MutationOutcome::NotCommitted)
            );

            let stats = store.get_cache_stats().await?;
            assert_eq!(stats.delivery_bytes(), 0);
            assert_eq!(stats.remote_requests(), 0);
            assert_eq!(stats.reserved_bytes(), 0);
        }

        let missing = store
            .get_delivery(GetDeliveryInput::builder("job").build()?)
            .await
            .unwrap_err();

        assert_eq!(missing.code(), ErrorCode::NoSuchDelivery);

        for id in ["first", "second", "third"] {
            store.enqueue_object(submit(id, id, vec![])?).await?;
        }

        let page = store
            .list_deliveries(
                ListDeliveriesInput::builder()
                    .state(DeliveryState::Pending)
                    .max_results(1)
                    .build()?,
            )
            .await?;

        assert_eq!(page.items()[0].delivery_id(), "first");
        let token = page.next_continuation_token().ok_or("missing cursor")?;

        for input in [
            ListDeliveriesInput::builder()
                .continuation_token(token)
                .build()?,
            ListDeliveriesInput::builder()
                .state(DeliveryState::Pending)
                .key("second")
                .continuation_token(token)
                .build()?,
        ] {
            assert!(store.list_deliveries(input).await.is_err());
        }

        let page = store
            .list_deliveries(
                ListDeliveriesInput::builder()
                    .state(DeliveryState::Pending)
                    .continuation_token(token)
                    .build()?,
            )
            .await?;

        assert_eq!(page.items().len(), 2);
        assert_eq!(page.items()[0].delivery_id(), "second");
        assert_eq!(page.items()[1].delivery_id(), "third");
        assert!(page.next_continuation_token().is_none());

        let checked = builder()
            .content_length(1)
            .checksum_crc32("pQXfGw==")
            .build()?;

        let receipt = store.enqueue_object(checked).await?;

        assert_eq!(
            receipt.sha256(),
            "4bf5122f344554c53bde2ebb8cd2b7e3d1600ad631c385a5d7cce23c7785459a"
        );

        let changed = builder()
            .content_length(1)
            .checksum_sha256("S/USLzRFVMU73i67jNK349FgCtYxw4Wl18ziPHeFRZo=")
            .build()?;

        let error = store.enqueue_object(changed).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::DeliveryConflict);

        store.close().await?;
        TestResult::Ok(())
    })?;

    directory.finish()?;
    Ok(())
}
