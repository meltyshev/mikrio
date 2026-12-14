//! Exercise S3 metadata using the same schema and binding as a normal open.

use super::*;
use crate::metadata::cache::{Admission, Claim, Selection};
use crate::metadata::migration::S3_REGISTRY;
use crate::{BlobId, MutationOutcome};

type TestResult = Result<(), Box<dyn std::error::Error>>;

#[cfg(feature = "testing")]
impl MetadataDatabase {
    pub(crate) fn fail_cache_commit(&mut self) {
        self.transaction_fault = Some(crate::metadata::transaction::Fault::BeforeCommit);
    }
}

fn initialize(directory: &TestDirectory) -> Result<MetadataDatabase, Box<dyn std::error::Error>> {
    let path = directory.path().join("metadata.sqlite3");
    std::fs::File::create_new(&path)?;
    let mut database =
        MetadataDatabase::open_registered(&path, MetadataOpen::Initialize, &S3_REGISTRY)?;
    let mut marker = IdentityMarker::initializing(StoreId::from_bytes([31; 16]));

    marker.binding = Some(crate::s3::Binding {
        write_mode: crate::s3::WriteMode::WriteThrough,
        partition: "aws".into(),
        region: "eu-west-1".into(),
        authority: "s3.eu-west-1.amazonaws.com".into(),
        bucket: "field-photos".into(),
        expected_bucket_owner: "012345678901".into(),
        capacity_bytes: Some(4096),
        min_free_bytes: Some(0),
    });

    let values = BootstrapValues::for_registry(
        &marker,
        "eu-west-1".into(),
        EpochMillis::new(1)?,
        &S3_REGISTRY,
    )?;

    database.initialize(&values)?;

    Ok(database)
}

#[test]
fn s3_refuses_schema_drift_and_unsupported_versions() -> TestResult {
    let directory = TestDirectory::new()?;
    let database = initialize(&directory)?;
    let path = directory.path().join("metadata.sqlite3");
    assert_eq!(database.read_store()?.format_version, 1);
    database
        .connection
        .execute_batch("DROP TRIGGER blobs_transfer")?;
    close(database)?;

    let open = || MetadataDatabase::open_registered(&path, MetadataOpen::Existing, &S3_REGISTRY);
    let database = open()?;
    assert!(matches!(
        database.read_store(),
        Err(MetadataError::Corrupt(_))
    ));
    database
        .connection
        .execute("UPDATE store_metadata SET format_version = 2", [])?;
    close(database)?;
    assert!(matches!(open(), Err(MetadataError::UnsupportedVersion(2))));
    directory.finish()?;
    Ok(())
}

#[test]
fn mutation_fences_survive_reopen_and_clear() -> TestResult {
    let directory = TestDirectory::new()?;
    let mut database = initialize(&directory)?;
    let path = directory.path().join("metadata.sqlite3");
    let open = || MetadataDatabase::open_registered(&path, MetadataOpen::Existing, &S3_REGISTRY);

    database.connection.execute_batch(
        "INSERT INTO blobs (blob_id, shard, write_kind, target_key, selector, state,
             byte_length, created_at_ms, gc_pending, gc_attempt_count)
         VALUES (zeroblob(16), 0, 'cache_fill', x'61', '', 'reserved', 4, 1, 1, 0);
         UPDATE blobs SET state = 'ready', block_digests = zeroblob(32), gc_pending = 0;
         INSERT INTO cache_entries (key, selector, blob_id, total_length, first_byte,
             end_byte, etag, checksums_json, validated_epoch, last_used)
         VALUES (x'61', '', zeroblob(16), 4, 0, 4, 'etag', '{}', 0, 1);",
    )?;

    assert_eq!(database.cache_stats()?.resident_bytes, 4);

    let selection = Selection {
        key: "a".into(),
        selector: String::new(),
    };

    let (_, entry) = database
        .cache_entry(&selection, false)?
        .ok_or("missing epoch")?;
    assert!(entry.ok_or("missing cache entry")?.response.is_none());
    database.begin_mutation("a", [1; 16])?;
    assert!(database.begin_mutation("a", [2; 16]).is_err());
    close(database)?;

    let mut database = open()?;
    assert!(database.cache_entry(&selection, false)?.is_none());
    database.finish_mutation("a", [1; 16], MutationOutcome::Unknown)?;
    assert_eq!(database.cache_stats()?.retired_bytes, 4);
    close(database)?;

    let mut database = open()?;
    assert!(database.cache_entry(&selection, false)?.is_none());
    database.begin_removal(None)?;
    assert!(database.cache_entry(&selection, false)?.is_none());
    close(database)?;
    directory.finish()?;
    Ok(())
}

#[test]
fn clear_rejects_a_stale_reservation_even_when_capacity_is_available() -> TestResult {
    let directory = TestDirectory::new()?;
    let mut database = initialize(&directory)?;

    let selection = Selection {
        key: "b".into(),
        selector: String::new(),
    };

    let (epoch, entry) = database
        .cache_entry(&selection, false)?
        .ok_or("missing epoch")?;
    assert!(entry.is_none());

    let claim = Claim {
        epoch,
        predecessor: None,
    };

    let blob_id = BlobId::from_bytes([1; 16]);

    assert!(matches!(
        database.reserve_cache(&selection, claim, blob_id, 4097, 8192)?,
        Admission::Full
    ));

    database.begin_removal(None)?;

    assert!(matches!(
        database.reserve_cache(&selection, claim, blob_id, 1, 8192),
        Err(error) if error.failure() == OperationFailure::StoreBusy
    ));

    assert_eq!(database.cache_stats()?.reserved_bytes, 0);
    close(database)?;
    directory.finish()?;
    Ok(())
}

#[test]
fn takeover_fences_stale_settlement_and_flush_retains_its_original_membership() -> TestResult {
    use crate::metadata::cache::delivery::{Outcome, Part, Submission};
    use crate::s3::DeliveryState;

    let directory = TestDirectory::new()?;
    let mut database = initialize(&directory)?;

    let accept = |db: &mut MetadataDatabase, name: &str, value: u8| -> Result<_, OperationError> {
        let input = Submission {
            completion: None,
            delivery_id: name.into(),
            key: name.into(),
            length: 1,
            representation: vec![0],
            part_bytes: 5 << 20,
        };

        let part = Part {
            number: 1,
            offset: 0,
            length: 1,
            digest: [value; 32],
            etag: None,
            sent: false,
        };

        let blob = BlobId::from_bytes([value; 16]);
        db.reserve_delivery(&input, blob, 8192)?;
        db.stage_delivery_part(blob, &part, &[value; 32])?;
        db.accept_delivery(
            &input,
            blob,
            part.digest,
            [value; 32],
            crate::integrity::ObjectChecksum::full(crate::integrity::Checksum::Sha256(part.digest)),
        )
    };

    let first = accept(&mut database, "first", 1)?;
    close(database)?;

    let path = directory.path().join("metadata.sqlite3");
    let mut database =
        MetadataDatabase::open_registered(&path, MetadataOpen::Existing, &S3_REGISTRY)?;
    let receipt = database.delivery("first")?;
    assert_eq!(receipt.state, DeliveryState::Pending);
    assert_eq!(receipt.local_checksum, first.local_checksum);
    assert!(receipt.local_available);
    assert_eq!(database.cache_stats()?.delivery_bytes, 1);
    assert_eq!(database.local_blob("first", true)?, None);

    let epoch = database.recover_deliveries()?;
    let unsent = database.claim_delivery(epoch)?.ok_or("missing claim")?;
    let epoch = database.recover_deliveries()?;
    assert_eq!(database.delivery("first")?.state, DeliveryState::Pending);
    assert!(database.dispatch_delivery(unsent.claim, "Put").is_err());

    let sent = database.claim_delivery(epoch)?.ok_or("missing retry")?;
    database.dispatch_delivery(sent.claim, "Put")?;
    assert!(database.discard_delivery("first", [1; 32]).is_err());
    let epoch = database.recover_deliveries()?;
    let current = database.delivery("first")?;
    assert_eq!(current.state, DeliveryState::Uncertain);
    assert_eq!(current.attempts, 2);
    assert_eq!(current.sha256, first.sha256);
    let captured = database.delivery_sequence()?;
    let (summary, stopped) = database.delivery_summary(captured)?;
    assert!(!stopped);
    assert_eq!(summary.uncertain, 1);

    let proof = database.claim_delivery(epoch)?.ok_or("missing proof")?;
    assert!(proof.uncertain);

    assert!(
        database
            .settle_delivery(sent.claim, Outcome::Conflict)
            .is_err()
    );

    assert_eq!(database.delivery("first")?.state, DeliveryState::Uploading);
    database.settle_delivery(proof.claim, Outcome::Conflict)?;
    accept(&mut database, "later", 2)?;

    let mixed = database.delivery_sequence()?;
    let (summary, stopped) = database.delivery_summary(mixed)?;
    assert!(!stopped);
    assert_eq!(summary.conflicts, 1);
    assert_eq!(summary.pending, 1);

    database.discard_delivery("first", [1; 32])?;
    let (summary, stopped) = database.delivery_summary(captured)?;
    assert!(stopped && !summary.complete);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.discarded, 1);

    let (summary, stopped) = database.delivery_summary(mixed)?;
    assert!(!stopped);
    assert_eq!(summary.discarded, 1);
    assert_eq!(summary.pending, 1);

    let later = database.delivery_sequence()?;
    let (summary, stopped) = database.delivery_summary(later)?;
    assert!(!stopped);
    assert_eq!(summary.total, 1);
    assert_eq!(summary.pending, 1);
    close(database)?;
    directory.finish()?;
    Ok(())
}
