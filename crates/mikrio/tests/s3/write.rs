use super::*;
use mikrio::{
    DeleteObjectInput, EvictObjectInput, Freshness, MutationOutcome, PinObjectInput,
    UnpinObjectInput,
};

#[test]
fn mutations_fence_other_handles_and_preserve_pins() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 8).await?;
        let writer = open_s3_fixture(settings.clone(), &server).await?;

        let reader =
            open_s3_fixture(settings.clone().freshness(Freshness::Immutable), &server).await?;

        let put = |bytes| PutObjectInput::builder(BUCKET, KEY, bytes);
        let pin = || PinObjectInput::builder(BUCKET, KEY).build();

        let first = writer
            .put_object(put(vec![1; 4]).if_none_match("*").build()?)
            .await?;

        assert_eq!(read(&reader, KEY).await?, [1; 4]);
        assert_eq!(read(&reader, KEY).await?, [1; 4]);
        assert_eq!(reader.get_cache_stats().await?.remote_requests(), 1);
        reader.pin_object(pin()?).await?;
        assert_eq!(writer.get_cache_stats().await?.pinned_bytes(), 4);

        let error = writer
            .put_object(put(vec![3]).if_none_match("*").build()?)
            .await
            .unwrap_err();

        assert_eq!(error.code(), ErrorCode::PreconditionFailed);

        assert_eq!(
            error.mutation_outcome(),
            Some(&MutationOutcome::NotCommitted)
        );

        assert_eq!(read(&reader, KEY).await?, [1; 4]);

        writer
            .put_object(put(vec![2; 5]).if_match(first.etag()).build()?)
            .await?;

        assert_eq!(read(&reader, KEY).await?, [2; 5]);

        assert_eq!(
            reader.pin_object(pin()?).await.unwrap_err().code(),
            ErrorCode::CapacityExceeded
        );

        assert_eq!(writer.clear_cache().await?.entries_skipped(), 1);
        assert_eq!(writer.get_cache_stats().await?.pinned_bytes(), 4);

        writer.put_object(put(vec![3; 3]).build()?).await?;
        reader.pin_object(pin()?).await?;
        reader.close().await?;
        let reader = open_s3_fixture(settings, &server).await?;
        assert_eq!(reader.get_cache_stats().await?.pinned_bytes(), 3);

        writer
            .delete_object(DeleteObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        assert_eq!(
            read(&reader, KEY).await.unwrap_err().code(),
            ErrorCode::NoSuchKey
        );

        let removed = reader
            .evict_object(EvictObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        assert_eq!(removed.entries_skipped(), 1);

        reader
            .unpin_object(UnpinObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        assert_eq!(writer.get_cache_stats().await?.pinned_bytes(), 0);
        reader.close().await?;
        writer.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn unsupported_puts_and_incomplete_streams_preserve_the_origin() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 8).await?;
        let store = open_s3_fixture(settings, &server).await?;
        let put = || PutObjectInput::builder(BUCKET, KEY, vec![1; 128 << 10]);

        origin
            .put_object(PutObjectInput::builder(BUCKET, KEY, vec![9]).build()?)
            .await?;

        let reader = mikrio::BodySource::from_reader(tokio::io::empty());

        for input in [
            PutObjectInput::builder(BUCKET, KEY, reader).build()?,
            put().tags(Vec::new()).build()?,
        ] {
            let error = store.put_object(input).await.unwrap_err();
            assert_eq!(error.code(), ErrorCode::UnsupportedOperation);

            assert_eq!(
                error.mutation_outcome(),
                Some(&MutationOutcome::NotCommitted)
            );
        }

        assert_eq!(store.get_cache_stats().await?.remote_requests(), 0);

        for (request, code) in [
            (
                put().content_length(128 * 1024 + 1),
                ErrorCode::IncompleteBody,
            ),
            (
                put().content_length(128 * 1024 - 1),
                ErrorCode::IncompleteBody,
            ),
            (
                put().content_md5("1B2M2Y8AsgTpgAmY7PhCfg=="),
                ErrorCode::BadDigest,
            ),
        ] {
            let error = store.put_object(request.build()?).await.unwrap_err();
            assert_eq!(error.code(), code);

            assert_eq!(
                error.mutation_outcome(),
                Some(&MutationOutcome::NotCommitted)
            );
        }

        let request = DeleteObjectInput::builder(BUCKET, KEY)
            .if_match("\"wrong\"")
            .build()?;

        let error = store.delete_object(request).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::PreconditionFailed);

        assert_eq!(
            error.mutation_outcome(),
            Some(&MutationOutcome::NotCommitted)
        );

        assert_eq!(store.get_cache_stats().await?.remote_requests(), 4);
        assert_eq!(read(&store, KEY).await?, [9]);
        store.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn strict_observations_revoke_immutable_reuse_without_releasing_a_pin() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 8).await?;
        let strict = open_s3_fixture(settings.clone(), &server).await?;
        let reader = open_s3_fixture(settings.freshness(Freshness::Immutable), &server).await?;
        let put = |bytes| PutObjectInput::builder(BUCKET, KEY, bytes);
        let pin = || PinObjectInput::builder(BUCKET, KEY).build();
        let head = || HeadObjectInput::builder(BUCKET, KEY).build();
        origin.put_object(put(vec![1; 4]).build()?).await?;
        reader.pin_object(pin()?).await?;
        reader.pin_object(pin()?).await?;
        assert_eq!(reader.get_cache_stats().await?.resident_bytes(), 4);

        origin
            .put_object(put(vec![1; 4]).cache_control("no-cache").build()?)
            .await?;

        assert_eq!(
            strict.head_object(head()?).await?.cache_control(),
            Some("no-cache")
        );
        let get = GetObjectInput::builder(BUCKET, KEY).build()?;
        let mut current = reader.get_object(get).await?;
        assert_eq!(current.cache_control(), Some("no-cache"));
        assert_eq!(current.body_mut().read_all(4).await?, [1; 4]);

        origin
            .put_object(put(vec![2]).cache_control("no-store").build()?)
            .await?;

        strict.head_object(head()?).await?;
        assert_eq!(read(&reader, KEY).await?, [2]);
        let error = reader.pin_object(pin()?).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::UnsupportedOperation);

        assert_eq!(
            error.mutation_outcome(),
            Some(&MutationOutcome::NotCommitted)
        );

        assert_eq!(reader.get_cache_stats().await?.pinned_bytes(), 4);

        origin.put_object(put(vec![3]).build()?).await?;
        assert_eq!(read(&reader, KEY).await?, [3]);
        let previous = strict.head_object(head()?).await?;
        origin.put_object(put(vec![4]).build()?).await?;

        let conditional = GetObjectInput::builder(BUCKET, KEY)
            .if_match(previous.etag())
            .build()?;

        let error = strict.get_object(conditional).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::PreconditionFailed);
        assert_eq!(read(&reader, KEY).await?, [4]);

        origin
            .delete_object(DeleteObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        assert!(strict.head_object(head()?).await.is_err());

        assert_eq!(
            read(&reader, KEY).await.unwrap_err().code(),
            ErrorCode::NoSuchKey
        );

        assert_eq!(reader.get_cache_stats().await?.pinned_bytes(), 4);
        server.close().await?;
        let error = reader.pin_object(pin()?).await.unwrap_err();
        assert_eq!(error.code(), ErrorCode::RemoteUnavailable);

        assert_eq!(
            error.mutation_outcome(),
            Some(&MutationOutcome::NotCommitted)
        );

        assert_eq!(reader.get_cache_stats().await?.pinned_bytes(), 4);
        reader.close().await?;
        strict.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn a_stricter_cache_policy_applies_to_every_selection_with_the_same_etag() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let strict = open_s3_fixture(settings.clone(), &server).await?;
            let ttl = settings.freshness(Freshness::Ttl).ttl_seconds(300);
            let reader = open_s3_fixture(ttl, &server).await?;

            for key in ["conditional", "range", "full"] {
                let put = || PutObjectInput::builder(BUCKET, key, vec![1; 6]);
                let original = origin.put_object(put().build()?).await?;
                let full = GetObjectInput::builder(BUCKET, key).build()?;
                let range = GetObjectInput::builder(BUCKET, key)
                    .range("bytes=0-1")
                    .build()?;

                for input in [&full, &range] {
                    let mut response = reader.get_object(input.clone()).await?;
                    assert_eq!(response.cache_control(), None);
                    response.body_mut().read_all(6).await?;
                }

                let changed = origin
                    .put_object(put().cache_control("no-cache").build()?)
                    .await?;
                assert_eq!(changed.etag(), original.etag());

                if key == "conditional" {
                    let head = HeadObjectInput::builder(BUCKET, key)
                        .if_none_match(original.etag())
                        .build()?;
                    let error = strict.head_object(head).await.unwrap_err();
                    assert_eq!(error.remote_status(), Some(304));
                } else {
                    let input = if key == "range" { &range } else { &full };
                    let mut response = strict.get_object(input.clone()).await?;
                    assert_eq!(response.cache_control(), Some("no-cache"));
                    response.body_mut().read_all(6).await?;
                }

                let input = if key == "full" { range } else { full };
                let mut response = reader.get_object(input).await?;
                assert_eq!(response.cache_control(), Some("no-cache"), "{key}");
                response.body_mut().read_all(6).await?;
            }

            reader.close().await?;
            strict.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn conditional_and_range_responses_retire_contradicted_snapshots() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let strict = open_s3_fixture(settings.clone(), &server).await?;
            let ttl = settings.clone().freshness(Freshness::Ttl).ttl_seconds(300);
            let reader = open_s3_fixture(ttl, &server).await?;

            let keys = ["etag", "wildcard", "range", "conditional-range"];

            for key in keys {
                let put = |bytes| PutObjectInput::builder(BUCKET, key, bytes).build();
                let original = origin.put_object(put(vec![1; 8])?).await?;
                assert_eq!(read(&reader, key).await?, [1; 8]);

                let conditional = GetObjectInput::builder(BUCKET, key)
                    .if_none_match(original.etag())
                    .build()?;
                let error = strict.get_object(conditional).await.unwrap_err();
                assert_eq!(error.remote_status(), Some(304));

                let mut invalid = HeadObjectInput::builder(BUCKET, key).range("bytes=8-");
                if key == "conditional-range" {
                    invalid = invalid.if_match(original.etag());
                }

                let error = strict.head_object(invalid.build()?).await.unwrap_err();
                assert_eq!(error.remote_status(), Some(416));
                let before = reader.get_cache_stats().await?.remote_requests();
                assert_eq!(read(&reader, key).await?, [1; 8]);
                assert_eq!(reader.get_cache_stats().await?.remote_requests(), before);

                let changed = origin.put_object(put(vec![2; 3])?).await?;
                let get = GetObjectInput::builder(BUCKET, key);
                let (input, status) = match key {
                    "etag" => (get.if_none_match(changed.etag()), 304),
                    "wildcard" => (get.if_none_match("*"), 304),
                    "range" => (get.range("bytes=5-"), 416),
                    _ => (get.if_match(changed.etag()).range("bytes=8-"), 416),
                };

                let error = strict.get_object(input.build()?).await.unwrap_err();
                assert_eq!(error.remote_status(), Some(status));
                assert_eq!(read(&reader, key).await?, [2; 3], "{key}");
            }

            let offline = S3Store::open(settings.offline(true)).await?;
            for key in keys {
                assert_eq!(read(&offline, key).await?, [2; 3]);
            }

            offline.close().await?;
            reader.close().await?;
            strict.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn late_download_cannot_restore_an_object_superseded_by_head_or_range() -> TestResult {
    let directory = TestDirectory::new()?;

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(async {
            let (origin, server, settings) = start(&directory, 4096).await?;
            let observer = open_s3_fixture(settings.clone(), &server).await?;
            let ttl = settings.clone().freshness(Freshness::Ttl).ttl_seconds(300);
            let reader = open_s3_fixture(ttl, &server).await?;

            for key in ["head", "range", "pending", "canceled"] {
                let put = |bytes| PutObjectInput::builder(BUCKET, key, bytes).build();
                origin.put_object(put(vec![1; 6])?).await?;
                let input = GetObjectInput::builder(BUCKET, key).build()?;
                let mut download = reader.get_object(input).await?.into_body();
                origin.put_object(put(vec![2; 3])?).await?;

                if key == "head" {
                    let head = HeadObjectInput::builder(BUCKET, key).build()?;
                    assert_eq!(observer.head_object(head).await?.content_length(), 3);
                } else {
                    let range = GetObjectInput::builder(BUCKET, key)
                        .range("bytes=0-1")
                        .build()?;
                    let mut preview = observer.get_object(range).await?.into_body();
                    match key {
                        "pending" => {
                            assert_eq!(download.read_all(6).await?, [1; 6]);
                            assert_eq!(preview.read_all(2).await?, [2; 2]);
                            continue;
                        }
                        "canceled" => preview.close().await?,
                        _ => assert_eq!(preview.read_all(2).await?, [2; 2]),
                    }
                }

                assert_eq!(download.read_all(6).await?, [1; 6]);
            }

            assert_eq!(reader.get_cache_stats().await?.resident_bytes(), 4);
            assert_eq!(read(&reader, "range").await?, [2; 3]);
            reader.close().await?;
            observer.close().await?;
            let offline = S3Store::open(settings.offline(true)).await?;
            for key in ["head", "pending", "canceled"] {
                assert_eq!(
                    read(&offline, key).await.unwrap_err().code(),
                    ErrorCode::OfflineMiss
                );
            }
            assert_eq!(read(&offline, "range").await?, [2; 3]);
            offline.close().await?;
            server.close().await?;
            origin.close().await?;
            Ok(())
        })
}

#[test]
fn clear_and_put_fence_a_download_before_its_first_publication() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 1 << 20).await?;
        let writer = open_s3_fixture(settings.clone(), &server).await?;
        let ttl = settings.freshness(Freshness::Ttl).ttl_seconds(60);
        let reader = open_s3_fixture(ttl.clone(), &server).await?;
        let bytes = vec![6; 128 << 10];

        writer
            .put_object(PutObjectInput::builder(BUCKET, KEY, bytes.clone()).build()?)
            .await?;

        for clear in [true, false] {
            let input = GetObjectInput::builder(BUCKET, KEY).build()?;
            let mut download = reader.get_object(input).await?.into_body();

            if clear {
                writer.clear_cache().await?;
            } else {
                writer
                    .put_object(PutObjectInput::builder(BUCKET, KEY, vec![7]).build()?)
                    .await?;
            }

            assert_eq!(download.read_all(bytes.len()).await?, bytes);
            assert_eq!(reader.get_cache_stats().await?.resident_bytes(), 0);
        }

        assert_eq!(read(&reader, KEY).await?, [7]);
        assert_eq!(read(&reader, KEY).await?, [7]);
        assert_eq!(reader.get_cache_stats().await?.remote_requests(), 3);
        reader.close().await?;
        let reopened = open_s3_fixture(ttl, &server).await?;
        assert_eq!(read(&reopened, KEY).await?, [7]);
        assert_eq!(reopened.get_cache_stats().await?.validation_requests(), 1);
        reopened.close().await?;
        writer.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn clearing_multiple_pages_charges_each_range_once_and_preserves_a_shared_pin() -> TestResult {
    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 258).await?;
        let store = open_s3_fixture(settings.freshness(Freshness::Immutable), &server).await?;
        let bytes = (0..129_u8).collect::<Vec<_>>();

        origin
            .put_object(PutObjectInput::builder(BUCKET, KEY, bytes.clone()).build()?)
            .await?;

        store
            .pin_object(PinObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        // One more entry than a removal page, all belonging to the same key.
        for index in 0..129_u8 {
            let input = GetObjectInput::builder(BUCKET, KEY)
                .range(format!("bytes={index}-{index}"))
                .build()?;

            let mut response = store.get_object(input).await?;
            assert_eq!(response.body_mut().read_all(1).await?, [index]);
        }

        let before = store.get_cache_stats().await?;
        assert_eq!(before.resident_bytes(), 258);
        assert_eq!(before.pinned_bytes(), 129);
        assert_eq!(before.evictable_bytes(), 129);
        let cleared = store.clear_cache().await?;
        assert_eq!(cleared.entries_removed(), 129);
        assert_eq!(cleared.bytes_retired(), 129);
        assert_eq!(cleared.entries_skipped(), 1);
        assert_eq!(read(&store, KEY).await?, bytes);

        store
            .unpin_object(UnpinObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        let evicted = store
            .evict_object(EvictObjectInput::builder(BUCKET, KEY).build()?)
            .await?;

        assert_eq!(evicted.entries_removed(), 1);
        assert_eq!(evicted.bytes_retired(), 129);
        assert_eq!(evicted.entries_skipped(), 0);
        let after = store.get_cache_stats().await?;
        assert_eq!(after.resident_bytes(), 0);
        assert_eq!(after.remote_requests(), before.remote_requests());
        assert_eq!(read(&store, KEY).await?, bytes);
        store.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn multipart_uploads_remain_remote_until_completion() -> TestResult {
    use mikrio::{
        AbortMultipartUploadInput, ChecksumAlgorithm, CompleteMultipartUploadInput, CompletedPart,
        CreateMultipartUploadInput, ListMultipartUploadsInput, ListPartsInput, UploadPartInput,
    };

    let directory = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 8).await?;
        let store = open_s3_fixture(settings, &server).await?;
        let key = "upload//+ %2f";

        for (algorithm, abort) in [(Some(ChecksumAlgorithm::Sha256), true), (None, false)] {
            let mut create = CreateMultipartUploadInput::builder(BUCKET, key);

            if let Some(algorithm) = algorithm {
                create = create.checksum_algorithm(algorithm);
            }

            let upload = store.create_multipart_upload(create.build()?).await?;
            let expected = algorithm.unwrap_or(ChecksumAlgorithm::Crc64Nvme);
            assert_eq!(upload.checksum_algorithm(), expected);
            let id = upload.upload_id();

            let page = store
                .list_multipart_uploads(ListMultipartUploadsInput::builder(BUCKET).build()?)
                .await?;

            assert_eq!(page.uploads()[0].key(), key);
            assert_eq!(page.uploads()[0].upload_id(), id);
            assert_eq!(page.uploads()[0].checksum_algorithm(), Some(expected));
            assert_eq!(
                page.uploads()[0].checksum_type(),
                Some(upload.checksum_type())
            );

            for value in [1, 2] {
                let part = store
                    .upload_part(
                        UploadPartInput::builder(BUCKET, key, id, 1, vec![value; 12]).build()?,
                    )
                    .await?;

                assert_eq!(
                    part.checksum_sha256().is_some(),
                    expected == ChecksumAlgorithm::Sha256
                );

                assert_eq!(
                    part.checksum_crc64_nvme().is_some(),
                    expected == ChecksumAlgorithm::Crc64Nvme
                );
            }

            let page = store
                .list_parts(ListPartsInput::builder(BUCKET, key, id).build()?)
                .await?;

            assert_eq!(page.parts().len(), 1);

            assert_eq!(
                read(&store, key).await.unwrap_err().code(),
                ErrorCode::NoSuchKey
            );

            if abort {
                store
                    .abort_multipart_upload(
                        AbortMultipartUploadInput::builder(BUCKET, key, id).build()?,
                    )
                    .await?;

                continue;
            }

            let part = CompletedPart::builder(1, page.parts()[0].etag()).build()?;

            let complete =
                CompleteMultipartUploadInput::builder(BUCKET, key, id, vec![part]).build()?;

            let output = store.complete_multipart_upload(complete).await?;
            assert!(output.etag().ends_with("-1\""));
            assert_eq!(read(&store, key).await?, [2; 12]);
        }

        store.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}

#[test]
fn loopback_uses_the_same_signed_write_and_read_path() -> TestResult {
    let directory = TestDirectory::new()?;
    let other = TestDirectory::new()?;

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;

    runtime.block_on(async {
        let (origin, server, settings) = start(&directory, 1 << 20).await?;
        let store = open_s3_fixture(settings, &server).await?;

        assert!(
            store
                .listen(ListenOptions::default().host("0.0.0.0"))
                .await
                .is_err()
        );

        let proxy = store.listen(ListenOptions::default()).await?;

        let client = open_s3_fixture(
            options(&other).expected_bucket_owner(store.info().expected_bucket_owner()),
            &proxy,
        )
        .await?;

        let bytes = vec![123; 128 << 10];
        let key = "via-listener/space + percent%";

        client
            .put_object(PutObjectInput::builder(BUCKET, key, bytes.clone()).build()?)
            .await?;

        assert_eq!(read(&client, key).await?, bytes);

        client
            .delete_object(DeleteObjectInput::builder(BUCKET, key).build()?)
            .await?;

        assert_eq!(
            read(&store, key).await.unwrap_err().code(),
            ErrorCode::NoSuchKey
        );

        client.close().await?;
        proxy.close().await?;
        store.close().await?;
        server.close().await?;
        origin.close().await?;
        Ok(())
    })
}
