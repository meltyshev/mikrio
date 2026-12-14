use super::*;
use mikrio::{
    AbortMultipartUploadInput, CompleteMultipartUploadInput, CompletedPart,
    CreateMultipartUploadInput, DeleteBucketPolicyInput, DeleteObjectInput, DeliveryState,
    DiscardDeliveryInput, EvictObjectInput, FlushDeliveriesInput, Freshness, GetDeliveryBodyInput,
    GetDeliveryInput, ListDeliveriesInput, ListMultipartUploadsInput, ListPartsInput,
    PinObjectInput, PutBucketPolicyInput, UploadPartInput, WriteMode,
};

#[test]
fn offline_requires_an_existing_matching_binding_and_never_uses_an_origin() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?
        .block_on(async {
            let settings = options(&directory).min_free_bytes(0);
            let offline = settings.clone().offline(true);

            for invalid in [
                offline.clone().profile("unused"),
                offline.clone().create_if_missing(true),
                offline.clone().freshness(Freshness::Strict),
                offline.clone().ttl_seconds(30),
            ] {
                assert_eq!(
                    invalid.validate().unwrap_err().code(),
                    ErrorCode::InvalidArgument
                );
            }

            let error = S3Store::open(offline.clone())
                .await
                .err()
                .ok_or("created offline")?;

            assert_eq!(error.code(), ErrorCode::InvalidStoreDirectory);
            assert!(!directory.path().join("cache").exists());

            S3Store::open(settings.clone()).await?.close().await?;
            let wrong = settings.write_mode(WriteMode::WriteBack);

            let error = S3Store::open(wrong)
                .await
                .err()
                .ok_or("changed write mode")?;

            assert_eq!(error.code(), ErrorCode::StoreMismatch);

            let error = S3Store::open(offline.clone().capacity_bytes(8))
                .await
                .err()
                .ok_or("resized offline")?;

            assert_eq!(error.code(), ErrorCode::InvalidArgument);

            let store = S3Store::open(offline).await?;
            assert!(store.info().offline());
            assert_eq!(store.info().format_version(), 1);
            assert_eq!(store.info().write_mode(), WriteMode::WriteThrough);

            let put = PutObjectInput::builder(BUCKET, KEY, vec![1]).build()?;

            assert_eq!(
                store.put_object(put).await.unwrap_err().code(),
                ErrorCode::UnsupportedOperation
            );

            let error = store
                .start_delivery()
                .await
                .err()
                .ok_or("started offline")?;

            assert_eq!(error.code(), ErrorCode::UnsupportedOperation);

            let head = HeadBucketInput::builder(BUCKET).build()?;

            assert_eq!(
                store.head_bucket(head).await.unwrap_err().code(),
                ErrorCode::UnsupportedOperation
            );

            let receipt = store
                .enqueue_object(super::delivery::submit("local", KEY, vec![1])?)
                .await?;

            assert_eq!(receipt.state(), DeliveryState::Pending);

            assert_eq!(
                read(&store, KEY).await.unwrap_err().code(),
                ErrorCode::OfflineMiss
            );

            let page = store
                .list_objects_v2(ListObjectsV2Input::builder(BUCKET).build()?)
                .await?;

            assert_eq!(page.contents(), []);
            assert_eq!(store.get_cache_stats().await?.remote_requests(), 0);
            store.close().await?;
            Ok(())
        })
}

#[test]
fn offline_prefers_the_pin_excludes_partial_fills_and_fences_immutable_reuse() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let store = open_s3_fixture(settings.clone(), &server).await?;

            for key in ["pinned", "clean", "partial", "denied"] {
                origin
                    .put_object(PutObjectInput::builder(BUCKET, key, vec![1; 8]).build()?)
                    .await?;
            }

            store
                .pin_object(PinObjectInput::builder(BUCKET, "pinned").build()?)
                .await?;

            origin
                .put_object(PutObjectInput::builder(BUCKET, "pinned", vec![2; 8]).build()?)
                .await?;

            assert_eq!(read(&store, "pinned").await?, [2; 8]);
            assert_eq!(read(&store, "clean").await?, [1; 8]);

            for range in ["bytes=0-3", "bytes=4-7"] {
                let input = GetObjectInput::builder(BUCKET, "partial")
                    .range(range)
                    .build()?;

                assert_eq!(
                    store
                        .get_object(input)
                        .await?
                        .body_mut()
                        .read_all(4)
                        .await?,
                    [1; 4]
                );
            }

            assert_eq!(read(&store, "denied").await?, [1; 8]);

            let policy = r#"{"Version":"2012-10-17","Statement":{"Effect":"Deny","Principal":"*",
                "Action":"s3:GetObject","Resource":["arn:aws:s3:::field-photos/denied",
                "arn:aws:s3:::field-photos/pinned"]}}"#;

            origin
                .put_bucket_policy(PutBucketPolicyInput::builder(BUCKET, policy).build()?)
                .await?;

            for key in ["denied", "pinned"] {
                assert_eq!(
                    read(&store, key).await.unwrap_err().remote_status(),
                    Some(403)
                );
            }

            store.close().await?;
            let offline = S3Store::open(settings.clone().offline(true)).await?;

            assert_eq!(
                read(&offline, "denied").await.unwrap_err().code(),
                ErrorCode::OfflineMiss
            );

            assert_eq!(read(&offline, "pinned").await?, [1; 8]);
            assert_eq!(read(&offline, "clean").await?, [1; 8]);

            assert_eq!(
                read(&offline, "partial").await.unwrap_err().code(),
                ErrorCode::OfflineMiss
            );

            let page = offline
                .list_objects_v2(ListObjectsV2Input::builder(BUCKET).build()?)
                .await?;

            assert_eq!(
                page.contents()
                    .iter()
                    .map(mikrio::ObjectSummary::key)
                    .collect::<Vec<_>>(),
                ["clean", "pinned"]
            );

            assert_eq!(offline.get_cache_stats().await?.remote_requests(), 0);
            offline.close().await?;

            origin
                .put_object(PutObjectInput::builder(BUCKET, "clean", vec![3; 8]).build()?)
                .await?;

            let store = open_s3_fixture(settings.freshness(Freshness::Immutable), &server).await?;
            assert_eq!(read(&store, "clean").await?, [3; 8]);
            assert_eq!(store.get_cache_stats().await?.validation_requests(), 1);
            store.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn conditional_reads_protect_known_keys_from_write_back() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let settings = settings.write_mode(WriteMode::WriteBack);
            let store = open_s3_fixture(settings.clone(), &server).await?;

            let cases = [
                ("head-match", "get-match", 304),
                ("head-mismatch", "get-mismatch", 412),
                ("head-range", "get-range", 416),
            ];

            for (head, get, status) in cases {
                for key in [head, get] {
                    let put = PutObjectInput::builder(BUCKET, key, vec![1]).build()?;
                    origin.put_object(put).await?;
                }

                let head = HeadObjectInput::builder(BUCKET, head);
                let get = GetObjectInput::builder(BUCKET, get);
                let (head, get) = match status {
                    304 => (head.if_none_match("*"), get.if_none_match("*")),
                    412 => (head.if_match("\"wrong\""), get.if_match("\"wrong\"")),
                    _ => (head.range("bytes=1-"), get.range("bytes=1-")),
                };

                let error = store.head_object(head.build()?).await.unwrap_err();
                assert_eq!(error.remote_status(), Some(status));
                let error = store.get_object(get.build()?).await.unwrap_err();
                assert_eq!(error.remote_status(), Some(status));
            }

            store.close().await?;
            let offline = S3Store::open(settings.offline(true)).await?;

            for key in cases.into_iter().flat_map(|(head, get, _)| [head, get]) {
                let put = PutObjectInput::builder(BUCKET, key, vec![2]).build()?;
                let error = offline.put_object(put).await.unwrap_err();
                assert_eq!(error.code(), ErrorCode::DeliveryConflict);
            }

            assert_eq!(offline.get_cache_stats().await?.delivery_bytes(), 0);
            offline.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn acceptance_is_visible_across_opens_and_replays_after_confirmation() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 1 << 22).await?;
            let settings = settings.write_mode(WriteMode::WriteBack);
            let online = open_s3_fixture(settings.clone(), &server).await?;
            let offline = S3Store::open(settings.clone().offline(true)).await?;
            let bytes = (0..=255).cycle().take((1 << 20) + 32).collect::<Vec<u8>>();

            let put = |content_type: &str, site: &str| {
                PutObjectInput::builder(BUCKET, KEY, bytes.clone())
                    .content_type(content_type)
                    .metadata(vec![("site".into(), site.into())])
                    .build()
            };

            let accepted = offline
                .put_object(put(" image/jpeg ", " station 7 ")?)
                .await?;
            let id = accepted.delivery_id().ok_or("missing receipt")?;
            assert_eq!(accepted.delivery_state(), Some(DeliveryState::Pending));
            assert!(accepted.version_id().is_none());
            assert_eq!(
                online.put_object(put("image/jpeg", "station 7")?).await?,
                accepted
            );

            let changed = PutObjectInput::builder(BUCKET, KEY, vec![9; bytes.len()])
                .content_type("image/jpeg")
                .metadata(vec![("site".into(), "station 7".into())])
                .build()?;

            assert_eq!(
                online.put_object(changed).await.unwrap_err().code(),
                ErrorCode::DeliveryConflict
            );

            let conditional = PutObjectInput::builder(BUCKET, KEY, vec![1])
                .if_none_match("*")
                .build()?;

            assert_eq!(
                offline.put_object(conditional).await.unwrap_err().code(),
                ErrorCode::UnsupportedOperation
            );

            let deletion = DeleteObjectInput::builder(BUCKET, KEY).build()?;

            assert_eq!(
                online.delete_object(deletion).await.unwrap_err().code(),
                ErrorCode::UnsupportedOperation
            );

            let head = HeadObjectInput::builder(BUCKET, KEY).build()?;

            let pending = online.head_object(head.clone()).await?;
            assert_eq!(pending.etag(), accepted.etag());
            assert_eq!(pending.content_type(), Some("image/jpeg"));
            assert_eq!(pending.metadata()["site"], "station 7");

            assert_eq!(
                origin.head_object(head).await.unwrap_err().code(),
                ErrorCode::NoSuchKey
            );

            let conditional = HeadObjectInput::builder(BUCKET, KEY)
                .if_none_match(accepted.etag())
                .build()?;

            assert_eq!(
                offline.head_object(conditional).await.unwrap_err().code(),
                ErrorCode::NotModified
            );

            let range = GetObjectInput::builder(BUCKET, KEY)
                .if_match(accepted.etag())
                .range("bytes=1048570-1048580")
                .build()?;

            let mut selected = online.get_object(range).await?;

            assert_eq!(
                selected.content_range(),
                Some("bytes 1048570-1048580/1048608")
            );

            assert_eq!(
                selected.body_mut().read_all(11).await?,
                bytes[1_048_570..=1_048_580]
            );

            let mut reader = offline
                .get_object(GetObjectInput::builder(BUCKET, KEY).build()?)
                .await?
                .into_body();

            assert_eq!(online.get_cache_stats().await?.remote_requests(), 0);
            let worker = online.start_delivery().await?;

            let summary = online
                .flush_deliveries(FlushDeliveriesInput::builder(15_000).build()?)
                .await?;

            assert!(summary.complete());
            worker.close().await?;

            let head = HeadObjectInput::builder(BUCKET, KEY).build()?;
            let published = origin.head_object(head).await?;
            assert_eq!(published.content_type(), pending.content_type());
            assert_eq!(published.metadata()["site"], pending.metadata()["site"]);
            assert_eq!(reader.read_all(bytes.len()).await?, bytes);

            assert_eq!(
                read(&offline, KEY).await.unwrap_err().code(),
                ErrorCode::OfflineMiss
            );

            assert_eq!(read(&online, KEY).await?, bytes);

            let replay = offline.put_object(put("image/jpeg", "station 7")?).await?;
            assert_eq!(replay.delivery_id(), Some(id));
            assert_eq!(replay.delivery_state(), Some(DeliveryState::Confirmed));
            assert_eq!(replay.etag(), accepted.etag());

            online
                .evict_object(EvictObjectInput::builder(BUCKET, KEY).build()?)
                .await?;

            assert_eq!(
                read(&offline, KEY).await.unwrap_err().code(),
                ErrorCode::OfflineMiss
            );

            offline.close().await?;
            online.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn an_oversized_delivery_preserves_the_offline_cache() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 10).await?;
            let settings = settings.write_mode(WriteMode::WriteBack);
            let store = open_s3_fixture(settings.clone(), &server).await?;
            let offline = S3Store::open(settings.offline(true)).await?;

            let cached = PutObjectInput::builder(BUCKET, KEY, vec![1; 3]).build()?;
            origin.put_object(cached).await?;
            assert_eq!(read(&store, KEY).await?, [1; 3]);

            let pending = PutObjectInput::builder(BUCKET, "pending", vec![2; 7]).build()?;
            store.put_object(pending).await?;

            let put = |length| PutObjectInput::builder(BUCKET, "next", vec![3; length]).build();
            let error = store.put_object(put(4)?).await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::CapacityExceeded);

            let stats = store.get_cache_stats().await?;
            assert_eq!(stats.evictions(), 0);
            assert_eq!(stats.delivery_bytes(), 7);
            assert_eq!(stats.evictable_bytes(), 3);
            assert_eq!(read(&offline, KEY).await?, [1; 3]);

            store.put_object(put(3)?).await?;
            assert_eq!(store.get_cache_stats().await?.evictions(), 1);
            assert_eq!(read(&offline, "next").await?, [3; 3]);

            offline.close().await?;
            store.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn an_unmarked_incumbent_cannot_be_pinned_while_delivery_is_pending() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let settings = settings.write_mode(WriteMode::WriteBack);
            let store = open_s3_fixture(settings, &server).await?;

            for (key, original) in [
                ("length", vec![1]),
                ("digest", vec![1; 2]),
                ("type", vec![2; 2]),
                ("metadata", vec![2; 2]),
                ("local-metadata", vec![2; 2]),
                ("identical", vec![2; 2]),
            ] {
                let mut put = PutObjectInput::builder(BUCKET, key, original.clone());
                let mut pending = PutObjectInput::builder(BUCKET, key, vec![2; 2]);

                if key == "type" {
                    put = put.content_type("text/plain");
                    pending = pending.content_type("application/json");
                }

                if key == "metadata" {
                    put = put.metadata(vec![("source".into(), "origin".into())]);
                }

                if matches!(key, "metadata" | "local-metadata") {
                    pending = pending.metadata(vec![("source".into(), "local".into())]);
                }

                origin.put_object(put.build()?).await?;
                let receipt = store.put_object(pending.build()?).await?;
                let id = receipt.delivery_id().ok_or("missing receipt")?;
                assert_eq!(read(&store, key).await?, [2; 2]);

                let before = store.get_cache_stats().await?.remote_requests();
                let pin = PinObjectInput::builder(BUCKET, key).build()?;
                let error = store.pin_object(pin).await.unwrap_err();
                assert_eq!(error.code(), ErrorCode::DeliveryConflict);
                let stats = store.get_cache_stats().await?;
                assert_eq!(stats.remote_requests(), before);
                assert_eq!(stats.pinned_bytes(), 0);

                let worker = store.start_delivery().await?;
                let summary = store
                    .flush_deliveries(FlushDeliveriesInput::builder(15_000).build()?)
                    .await?;

                worker.close().await?;
                assert_eq!(summary.conflicts(), 1);
                assert_eq!(summary.uncertain(), 0);
                assert_eq!(store.get_cache_stats().await?.remote_requests(), before + 1);
                assert_eq!(read(&store, key).await?, original);

                let head = HeadObjectInput::builder(BUCKET, key).build()?;
                let visible = store.head_object(head.clone()).await?;
                let remote = origin.head_object(head).await?;
                assert_eq!(visible.content_type(), remote.content_type());
                assert_eq!(visible.metadata(), remote.metadata());

                let input = GetDeliveryInput::builder(id).build()?;
                let conflict = store.get_delivery(input).await?;
                let discard = DiscardDeliveryInput::builder(id, conflict.sha256()).build()?;
                store.discard_delivery(discard).await?;
            }

            store.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn merged_pages_resume_at_the_last_key_and_conflicts_stop_shadowing() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let settings = settings.write_mode(WriteMode::WriteBack);
            let store = open_s3_fixture(settings.clone(), &server).await?;

            for key in ["a", "c/remote", "d", "f"] {
                let put = PutObjectInput::builder(BUCKET, key, vec![1])
                    .metadata(vec![("mikrio-delivery-token".into(), "other".into())])
                    .build()?;

                origin.put_object(put).await?;
            }

            for key in ["b", "c/local", "d", "e"] {
                store
                    .put_object(PutObjectInput::builder(BUCKET, key, vec![2; 2]).build()?)
                    .await?;
            }

            let mut token = None;
            let offline = S3Store::open(settings.offline(true)).await?;

            for expected in ["a", "b", "c/", "d", "e", "f"] {
                let mut input = ListObjectsV2Input::builder(BUCKET)
                    .delimiter("/")
                    .max_keys(1);

                if let Some(cursor) = token.take() {
                    input = input.continuation_token(cursor);
                }

                let input = input.build()?;
                let page = store.list_objects_v2(input.clone()).await?;
                token = page.next_continuation_token().map(str::to_owned);

                if expected == "c/" {
                    assert_eq!(page.common_prefixes()[0].prefix(), expected);
                } else {
                    assert_eq!(page.contents()[0].key(), expected);
                }

                if expected == "d" {
                    assert_eq!(page.contents()[0].size(), 2);
                    assert!(offline.list_objects_v2(input).await.is_err());
                }
            }

            assert!(token.is_none());

            let known = PutObjectInput::builder(BUCKET, "a", vec![3]).build()?;

            assert_eq!(
                store.put_object(known).await.unwrap_err().code(),
                ErrorCode::DeliveryConflict
            );

            let first = store
                .list_objects_v2(ListObjectsV2Input::builder(BUCKET).max_keys(1).build()?)
                .await?;

            let next = ListObjectsV2Input::builder(BUCKET)
                .continuation_token(first.next_continuation_token().ok_or("missing next page")?)
                .max_keys(1)
                .build()?;

            let policy = r#"{"Version":"2012-10-17","Statement":{"Effect":"Deny","Principal":"*",
                "Action":"s3:ListBucket","Resource":"arn:aws:s3:::field-photos"}}"#;

            origin
                .put_bucket_policy(PutBucketPolicyInput::builder(BUCKET, policy).build()?)
                .await?;

            let error = store.list_objects_v2(next.clone()).await.unwrap_err();
            assert_eq!(error.remote_status(), Some(403));

            origin
                .delete_bucket_policy(DeleteBucketPolicyInput::builder(BUCKET).build()?)
                .await?;

            let mut held = store
                .get_object(GetObjectInput::builder(BUCKET, "d").build()?)
                .await?
                .into_body();

            let worker = store.start_delivery().await?;

            let summary = store
                .flush_deliveries(FlushDeliveriesInput::builder(15_000).build()?)
                .await?;

            worker.close().await?;

            let receipt = store
                .list_deliveries(ListDeliveriesInput::builder().key("d").build()?)
                .await?;

            assert_eq!(summary.conflicts(), 1, "{summary:?} {receipt:?}");

            let page = store.list_objects_v2(next).await?;
            assert_eq!(page.contents()[0].key(), "b");
            assert_eq!(held.read_all(2).await?, [2; 2]);
            assert_eq!(read(&store, "d").await?, [1]);

            let id = receipt.items()[0].delivery_id();

            let mut body = store
                .get_delivery_body(GetDeliveryBodyInput::builder(id).build()?)
                .await?;

            assert_eq!(body.read_all(2).await?, [2; 2]);
            offline.close().await?;
            store.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn damaged_pending_bytes_stay_protected_and_never_reveal_the_origin() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let settings = settings.write_mode(WriteMode::WriteBack);
            let store = open_s3_fixture(settings.clone(), &server).await?;
            let submission = || super::delivery::submit("local", KEY, vec![1; 16]);
            store.enqueue_object(submission()?).await?;
            assert_eq!(read(&store, KEY).await?, [1; 16]);
            store.close().await?;

            origin
                .put_object(PutObjectInput::builder(BUCKET, KEY, vec![2]).build()?)
                .await?;

            for shard in std::fs::read_dir(directory.path().join("cache/objects"))? {
                for file in std::fs::read_dir(shard?.path())? {
                    std::fs::write(file?.path(), [3; 16])?;
                }
            }

            let store = open_s3_fixture(settings.clone(), &server).await?;

            assert_eq!(
                read(&store, KEY).await.unwrap_err().code(),
                ErrorCode::StoreCorrupt
            );

            assert_eq!(store.get_cache_stats().await?.remote_requests(), 0);

            let receipts = store
                .list_deliveries(ListDeliveriesInput::builder().build()?)
                .await?;

            assert!(!receipts.items()[0].local_available());

            let error = store.enqueue_object(submission()?).await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::StoreCorrupt);

            // A damaged key in the lookahead must not spoil an earlier page.
            origin
                .put_object(PutObjectInput::builder(BUCKET, "first", vec![3]).build()?)
                .await?;

            let input = ListObjectsV2Input::builder(BUCKET).max_keys(1).build()?;
            let first = store.list_objects_v2(input).await?;
            assert_eq!(first.contents()[0].key(), "first");

            let next = ListObjectsV2Input::builder(BUCKET)
                .continuation_token(first.next_continuation_token().ok_or("missing next page")?)
                .build()?;

            let error = store.list_objects_v2(next).await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::StoreCorrupt);
            store.close().await?;

            let offline = S3Store::open(settings.offline(true)).await?;
            let input = ListObjectsV2Input::builder(BUCKET).build()?;
            assert_eq!(offline.list_objects_v2(input).await?.contents(), []);
            assert_eq!(offline.get_cache_stats().await?.delivery_bytes(), 16);

            assert_eq!(
                read(&offline, KEY).await.unwrap_err().code(),
                ErrorCode::StoreCorrupt
            );

            offline.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn multipart_preserves_parts_across_restart_and_binds_the_completion_manifest() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?
        .block_on(async {
            let settings = options(&directory)
                .write_mode(WriteMode::WriteBack)
                .min_free_bytes(0);

            let store = S3Store::open(settings.clone().capacity_bytes(7)).await?;

            let upload = store
                .create_multipart_upload(CreateMultipartUploadInput::builder(BUCKET, KEY).build()?)
                .await?;

            let id = upload.upload_id();

            let part = store
                .upload_part(UploadPartInput::builder(BUCKET, KEY, id, 1, vec![7; 4]).build()?)
                .await?;

            let stats = store.get_cache_stats().await?;
            assert_eq!(stats.delivery_bytes(), 4);
            assert_eq!(stats.evictable_bytes(), 0);

            let complete = |etag: &str| {
                let part = CompletedPart::builder(1, etag).build()?;
                CompleteMultipartUploadInput::builder(BUCKET, KEY, id, vec![part]).build()
            };

            let error = store
                .complete_multipart_upload(complete(part.etag())?)
                .await
                .unwrap_err();

            assert_eq!(error.code(), ErrorCode::CapacityExceeded);
            store.close().await?;

            S3Store::open(settings.clone().capacity_bytes(32))
                .await?
                .close()
                .await?;

            let store = S3Store::open(settings.clone().offline(true)).await?;

            let listing = store
                .list_multipart_uploads(ListMultipartUploadsInput::builder(BUCKET).build()?)
                .await?;

            assert_eq!(listing.uploads()[0].upload_id(), id);

            let error = store
                .complete_multipart_upload(complete("\"wrong\"")?)
                .await
                .unwrap_err();

            assert_eq!(error.code(), ErrorCode::InvalidPart);

            let page = store
                .list_parts(ListPartsInput::builder(BUCKET, KEY, id).build()?)
                .await?;

            assert_eq!(page.parts()[0].etag(), part.etag());

            assert_eq!(
                read(&store, KEY).await.unwrap_err().code(),
                ErrorCode::OfflineMiss
            );

            let result = store
                .complete_multipart_upload(complete(part.etag())?)
                .await?;

            assert_eq!(result.delivery_state(), Some(DeliveryState::Pending));
            store.close().await?;

            let store = S3Store::open(settings.offline(true)).await?;
            assert_eq!(read(&store, KEY).await?, [7; 4]);

            assert_eq!(
                store
                    .complete_multipart_upload(complete(part.etag())?)
                    .await?,
                result
            );

            let error = store
                .complete_multipart_upload(complete("\"wrong\"")?)
                .await
                .unwrap_err();

            assert_eq!(error.code(), ErrorCode::DeliveryConflict);

            let abort = AbortMultipartUploadInput::builder(BUCKET, KEY, id).build()?;

            assert_eq!(
                store
                    .abort_multipart_upload(abort)
                    .await
                    .unwrap_err()
                    .code(),
                ErrorCode::NoSuchUpload
            );

            let page = store
                .list_deliveries(ListDeliveriesInput::builder().build()?)
                .await?;

            assert_eq!(page.items().len(), 1);
            store.close().await?;
            Ok(())
        })
}
