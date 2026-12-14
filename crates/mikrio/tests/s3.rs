#![cfg(feature = "s3")]

use mikrio::{EnqueueObjectInput, ErrorCode, OpenOptions, S3OpenOptions, S3Store, Store};

#[path = "../../mikrio-core/tests/support/directory.rs"]
mod test_directory;

use test_directory::TestDirectory;

type TestResult = Result<(), Box<dyn std::error::Error>>;

const BUCKET: &str = "field-photos";

fn options(directory: &TestDirectory) -> S3OpenOptions {
    S3OpenOptions::new(directory.path().join("cache"))
        .bucket(BUCKET)
        .region("us-east-1")
        .expected_bucket_owner("012345678901")
}

#[test]
fn enqueue_reserves_one_metadata_header_for_the_delivery_token() -> TestResult {
    let input = |metadata| {
        EnqueueObjectInput::builder(BUCKET, "photo", "job", vec![])
            .content_length(0)
            .metadata(metadata)
            .build()
    };

    // A 32-byte token occupies 43 unpadded base64 characters.
    let available =
        2048 - "x-amz-meta-mikrio-delivery-token".len() - 43 - "x-amz-meta-camera".len();
    input(vec![("camera".into(), "x".repeat(available))])?;
    assert!(input(vec![("camera".into(), "x".repeat(available + 1))]).is_err());

    let mut fields: Vec<_> = (0..63)
        .map(|i| (format!("key-{i}"), String::new()))
        .collect();
    input(fields.clone())?;
    fields.push(("extra".into(), String::new()));
    assert!(input(fields).is_err());
    Ok(())
}

#[test]
fn opening_is_local_and_binding_and_limits_survive_reopen() -> TestResult {
    let directory = TestDirectory::new()?;
    let path = directory.path().join("cache");

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()?;

    runtime.block_on(async {
        assert!(S3OpenOptions::new(&path).validate().is_err());
        assert!(options(&directory).capacity_bytes(0).validate().is_err());

        assert!(
            S3Store::open(options(&directory).create_if_missing(false))
                .await
                .is_err()
        );

        assert!(!path.exists());

        let store = S3Store::open(options(&directory).min_free_bytes(0)).await?;
        let info = store.info().clone();
        assert_eq!(info.capacity_bytes(), 1 << 30);
        assert_eq!(info.min_free_bytes(), 0);
        assert_eq!(store.get_cache_stats().await?.remote_requests(), 0);
        assert_eq!(info.expected_bucket_owner(), "012345678901");

        let other = S3Store::open(options(&directory)).await?;

        let busy = S3Store::open(options(&directory).capacity_bytes(1024))
            .await
            .err()
            .ok_or("changed capacity while another connection was open")?;

        assert_eq!(busy.code(), ErrorCode::StoreBusy);
        store.close().await?;
        assert_eq!(store.info(), &info);
        assert_eq!(other.info(), &info);
        other.close().await?;

        let before = std::fs::read(path.join("store.json"))?;

        let wrong = Store::open(OpenOptions::new(&path))
            .await
            .err()
            .ok_or("wrong kind")?;

        assert_eq!(wrong.code(), ErrorCode::InvalidStoreDirectory);

        for wrong in [
            options(&directory).bucket("other-photos"),
            options(&directory).expected_bucket_owner("999999999999"),
        ] {
            let mismatch = S3Store::open(wrong)
                .await
                .err()
                .ok_or("wrong destination")?;

            assert_eq!(mismatch.code(), ErrorCode::StoreMismatch);
        }

        let region = S3Store::open(options(&directory).region("eu-west-1"))
            .await
            .err()
            .ok_or("wrong region")?;

        assert_eq!(region.code(), ErrorCode::RegionMismatch);
        assert_eq!(std::fs::read(path.join("store.json"))?, before);

        let resized = S3Store::open(options(&directory).capacity_bytes(1024)).await?;
        assert_eq!(resized.info().capacity_bytes(), 1024);
        assert_eq!(resized.info().min_free_bytes(), 0);
        resized.close().await?;
        Ok(())
    })
}

#[cfg(feature = "testing")]
#[path = "s3/origin.rs"]
mod origin;
