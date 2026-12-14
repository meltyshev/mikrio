use super::*;
use mikrio::{
    ChecksumMode, CreateBucketInput, GetObjectInput, HeadBucketInput, HeadObjectInput,
    ListObjectsV2Input, ListenOptions, PutObjectInput, embedding::open_s3_fixture,
};
use sha2::{Digest, Sha256};

mod delivery;
mod local;
mod read;
mod write;

const KEY: &str = "originals/4217.jpg";
const LENGTH: usize = 9 << 20;

async fn start(
    directory: &TestDirectory,
    capacity: u64,
) -> Result<(Store, mikrio::Server, S3OpenOptions), Box<dyn std::error::Error>> {
    let origin = Store::open(OpenOptions::new(directory.path().join("origin"))).await?;

    origin
        .create_bucket(CreateBucketInput::builder(BUCKET).build()?)
        .await?;

    let owner = origin.get_owner_info().await?;
    let server = origin.listen(ListenOptions::default()).await?;

    let settings = options(directory)
        .expected_bucket_owner(owner.account_id())
        .min_free_bytes(0)
        .capacity_bytes(capacity);

    Ok((origin, server, settings))
}

async fn read(store: &S3Store, key: &str) -> Result<Vec<u8>, mikrio::StorageError> {
    let input = GetObjectInput::builder(BUCKET, key).build()?;

    store
        .get_object(input)
        .await?
        .body_mut()
        .read_all(LENGTH)
        .await
}
