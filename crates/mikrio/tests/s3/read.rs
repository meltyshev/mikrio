use super::*;

#[test]
fn bypasses_and_retired_readers_keep_the_budget_bounded() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 8).await?;
        let store = open_s3_fixture(settings.clone(), &server).await?;

        for (key, bytes) in [
            ("one", vec![1; 4]),
            ("two", vec![2; 4]),
            ("three", vec![3; 8]),
            ("large", vec![4; 9]),
            ("empty", vec![]),
        ] {
            origin
                .put_object(PutObjectInput::builder(BUCKET, key, bytes).build()?)
                .await?;
        }

        origin
            .put_object(
                PutObjectInput::builder(BUCKET, "private", vec![5; 4])
                    .cache_control("no-store")
                    .build()?,
            )
            .await?;

        assert_eq!(read(&store, "one").await?, [1; 4]);
        assert_eq!(read(&store, "two").await?, [2; 4]);
        assert_eq!(read(&store, "large").await?, [4; 9]);
        assert_eq!(read(&store, "private").await?, [5; 4]);
        let stats = store.get_cache_stats().await?;
        assert_eq!(stats.bypasses(), 2);
        assert_eq!(stats.evictions(), 0);
        assert_eq!(stats.resident_bytes(), 8);

        let mut first = store
            .get_object(GetObjectInput::builder(BUCKET, "one").build()?)
            .await?
            .into_body();

        assert_eq!(read(&store, "two").await?, [2; 4]);
        assert_eq!(read(&store, "three").await?, [3; 8]);
        let stats = store.get_cache_stats().await?;
        // The held payload alone prevents an eight-byte reservation.
        // Retiring another entry would not make the response fit.
        assert_eq!(stats.evictions(), 1);
        assert_eq!(stats.bypasses(), 3);
        assert_eq!(stats.retired_bytes(), 4);
        assert_eq!(stats.resident_bytes(), 4);
        assert_eq!(stats.reserved_bytes(), 0);
        assert_eq!(first.read_all(4).await?, [1; 4]);
        first.close().await?;

        assert_eq!(read(&store, "empty").await?, Vec::<u8>::new());
        assert_eq!(read(&store, "empty").await?, Vec::<u8>::new());
        assert_eq!(store.get_cache_stats().await?.validation_requests(), 3);
        store.close().await?;

        let rejected = S3Store::open(settings.capacity_bytes(3))
            .await
            .err()
            .ok_or("shrink below resident bytes")?;

        assert_eq!(rejected.code(), ErrorCode::CapacityExceeded);
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[cfg(unix)]
#[test]
fn lost_staging_file_does_not_interrupt_the_origin_body() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 1024).await?;
        let store = open_s3_fixture(settings, &server).await?;
        let put = PutObjectInput::builder(BUCKET, KEY, vec![1; 32]).build()?;
        origin.put_object(put).await?;
        let input = GetObjectInput::builder(BUCKET, KEY).build()?;
        let mut body = store.get_object(input).await?.into_body();
        assert_eq!(store.get_cache_stats().await?.reserved_bytes(), 32);

        // Unlink only this fixture's open staging file. Writes can finish
        // on the descriptor but publishing the name must fail.
        for shard in std::fs::read_dir(directory.path().join("cache/staging"))? {
            for file in std::fs::read_dir(shard?.path())? {
                std::fs::remove_file(file?.path())?;
            }
        }

        assert_eq!(body.read_all(32).await?, [1; 32]);
        let stats = store.get_cache_stats().await?;
        assert_eq!(stats.bypasses(), 1);
        assert_eq!(stats.resident_bytes(), 0);
        assert_eq!(stats.reserved_bytes(), 0);
        assert_eq!(read(&store, KEY).await?, [1; 32]);
        assert_eq!(store.get_cache_stats().await?.resident_bytes(), 32);
        store.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn canceled_fills_conditions_and_conflicting_publication() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 4 << 20).await?;
        let store = open_s3_fixture(settings.clone(), &server).await?;
        let second = open_s3_fixture(settings, &server).await?;
        let bytes = vec![6; 128 << 10];
        let put = PutObjectInput::builder(BUCKET, KEY, bytes.clone()).build()?;
        let etag = origin.put_object(put).await?.etag().to_owned();
        let input = GetObjectInput::builder(BUCKET, KEY).build()?;
        let mut canceled = store.get_object(input.clone()).await?.into_body();
        assert_eq!(canceled.read_chunk(1).await?, Some(vec![6]));
        canceled.close().await?;
        let stats = store.get_cache_stats().await?;
        assert_eq!(stats.resident_bytes(), 0);
        assert_eq!(stats.reserved_bytes(), 0);

        let mut selected = store.get_object(input.clone()).await?.into_body();

        origin
            .put_object(PutObjectInput::builder(BUCKET, KEY, vec![7; 15]).build()?)
            .await?;

        assert_eq!(read(&second, KEY).await?, [7; 15]);
        assert_eq!(selected.read_all(bytes.len()).await?, bytes);
        assert_eq!(read(&store, KEY).await?, [7; 15]);
        let stats = store.get_cache_stats().await?;
        assert_eq!(stats.local_read_bytes(), 15);
        assert_eq!(stats.resident_bytes(), 15);
        assert_eq!(stats.reserved_bytes(), 0);
        assert_eq!(stats.bypasses(), 1);

        let stale = GetObjectInput::builder(BUCKET, KEY)
            .if_match(etag)
            .build()?;

        let error = store.get_object(stale).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::PreconditionFailed);
        assert_eq!(error.remote_status(), Some(412));
        assert_eq!(error.mutation_outcome(), None);

        let invalid = GetObjectInput::builder(BUCKET, KEY)
            .range("bytes=99-")
            .build()?;

        assert_eq!(
            store.get_object(invalid).await.unwrap_err().code(),
            ErrorCode::InvalidRange
        );

        let before = store.get_cache_stats().await?.remote_requests();

        let modified = GetObjectInput::builder(BUCKET, KEY)
            .response_content_type("text/plain")
            .build()?;

        assert_eq!(
            store.get_object(modified).await.unwrap_err().code(),
            ErrorCode::UnsupportedOperation
        );

        let wrong = GetObjectInput::builder(BUCKET, KEY)
            .expected_bucket_owner("999999999999")
            .build()?;

        assert_eq!(
            store.get_object(wrong).await.unwrap_err().code(),
            ErrorCode::AccessDenied
        );

        assert_eq!(store.get_cache_stats().await?.remote_requests(), before);

        let mut held = store.get_object(input).await?.into_body();
        store.close().await?;
        assert!(held.read_chunk(1).await.is_err());
        assert_eq!(read(&second, KEY).await?, [7; 15]);
        server.close().await?;

        assert_eq!(
            read(&second, KEY).await.unwrap_err().code(),
            ErrorCode::RemoteUnavailable
        );

        second.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn healthy_followers_validate_independently_and_damage_never_mixes_sources() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 8 << 20).await?;
        let store = open_s3_fixture(settings.clone(), &server).await?;
        let bytes = vec![8; (1 << 20) + 1];

        origin
            .put_object(PutObjectInput::builder(BUCKET, KEY, bytes.clone()).build()?)
            .await?;

        let mut readers = tokio::task::JoinSet::new();

        for _ in 0..32 {
            let reader = store.clone();
            readers.spawn(async move { read(&reader, KEY).await });
        }

        while let Some(joined) = readers.join_next().await {
            assert_eq!(joined??, bytes);
        }

        let stats = store.get_cache_stats().await?;
        assert_eq!(stats.remote_read_bytes(), 1_048_577);
        assert_eq!(stats.validation_requests(), 31);
        assert_eq!(stats.remote_requests(), 32);
        store.close().await?;

        let objects = directory.path().join("cache").join("objects");
        let mut payload = None;

        for shard in std::fs::read_dir(objects)? {
            for file in std::fs::read_dir(shard?.path())? {
                let file = file?;

                if file.metadata()?.len() == 1_048_577 {
                    payload = Some(file.path());
                }
            }
        }

        let path = payload.ok_or("missing published blob")?;
        let mut damaged = bytes.clone();
        damaged[1 << 20] = 9;
        std::fs::write(&path, damaged)?;

        let reader = open_s3_fixture(settings, &server).await?;
        let input = GetObjectInput::builder(BUCKET, KEY).build()?;
        let mut body = reader.get_object(input).await?.into_body();
        assert_eq!(body.read_chunk(1).await?, Some(vec![8]));
        assert!(body.read_all(bytes.len()).await.is_err());
        assert_eq!(reader.get_cache_stats().await?.remote_read_bytes(), 0);
        assert_eq!(read(&reader, KEY).await?, bytes);

        assert_eq!(
            reader.get_cache_stats().await?.remote_read_bytes(),
            1_048_577
        );

        reader.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn exact_responses_validate_after_restart_and_never_assemble_ranges() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 24 << 20).await?;
        let bytes: Vec<u8> = (0..=255).cycle().take(LENGTH).collect();
        let hash = Sha256::digest(&bytes);

        let put = |bytes, label: &str| {
            PutObjectInput::builder(BUCKET, KEY, bytes)
                .metadata(vec![("source".into(), label.into())])
                .build()
        };

        origin.put_object(put(bytes.clone(), "original")?).await?;

        for warm in [false, true] {
            let reader = open_s3_fixture(settings.clone(), &server).await?;

            let head = reader
                .head_object(HeadObjectInput::builder(BUCKET, KEY).build()?)
                .await?;

            let mut digest = Sha256::new();

            for range in ["bytes=0-8388607", "bytes=8388608-"] {
                let request = GetObjectInput::builder(BUCKET, KEY)
                    .checksum_mode(ChecksumMode::Enabled)
                    .range(range)
                    .if_match(head.etag())
                    .build()?;

                let mut result = reader.get_object(request).await?;
                assert!(result.content_range().is_some());
                assert!(result.checksum_crc64_nvme().is_none());
                digest.update(result.body_mut().read_all(LENGTH).await?);
            }

            assert_eq!(digest.finalize(), hash);
            let stats = reader.get_cache_stats().await?;
            assert_eq!(stats.remote_requests(), 3);
            assert_eq!(stats.validation_requests(), if warm { 2 } else { 0 });
            assert_eq!(stats.resident_bytes(), 9 << 20);
            assert_eq!(stats.remote_read_bytes(), if warm { 0 } else { 9 << 20 });
            assert_eq!(stats.local_read_bytes(), if warm { 9 << 20 } else { 0 });
            reader.close().await?;
        }

        let reader = open_s3_fixture(settings.clone(), &server).await?;

        let full = GetObjectInput::builder(BUCKET, KEY)
            .checksum_mode(ChecksumMode::Enabled)
            .build()?;

        let mut result = reader.get_object(full.clone()).await?;
        assert_eq!(result.tag_count(), None);
        assert!(result.checksum_crc64_nvme().is_some());
        assert_eq!(result.body_mut().read_all(LENGTH).await?, bytes);
        assert_eq!(reader.get_cache_stats().await?.remote_read_bytes(), 9 << 20);
        reader.close().await?;

        origin.put_object(put(bytes, "updated")?).await?;
        let reader = open_s3_fixture(settings, &server).await?;
        let mut result = reader.get_object(full.clone()).await?;
        assert_eq!(result.metadata()["source"], "updated");

        assert_eq!(
            Sha256::digest(result.body_mut().read_all(LENGTH).await?),
            hash
        );

        assert_eq!(reader.get_cache_stats().await?.remote_read_bytes(), 0);

        origin.put_object(put(vec![42], "new")?).await?;
        let mut result = reader.get_object(full).await?;
        assert_eq!(result.body_mut().read_all(1).await?, [42]);

        let bucket = reader
            .head_bucket(HeadBucketInput::builder(BUCKET).build()?)
            .await?;

        assert_eq!(bucket.bucket_region(), "us-east-1");

        let page = reader
            .list_objects_v2(ListObjectsV2Input::builder(BUCKET).build()?)
            .await?;

        assert_eq!(page.contents()[0].key(), KEY);

        let wrong = GetObjectInput::builder("other-photos", KEY).build()?;
        let count = reader.get_cache_stats().await?.remote_requests();

        assert_eq!(
            reader.get_object(wrong).await.unwrap_err().code(),
            ErrorCode::AccessDenied
        );

        assert_eq!(reader.get_cache_stats().await?.remote_requests(), count);

        reader.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}
