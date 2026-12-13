use crate::abi::*;

#[test]
#[expect(clippy::panic, reason = "exercise unwinding inside a foreign entry")]
fn unwinding_entry_initializes_outputs_and_preserves_an_unknown_mutation() {
    let mut failure = ptr::null_mut();
    let mut result = ptr::dangling_mut::<u8>();

    // SAFETY: these local disjoint slots are valid through entry and error reclamation.
    unsafe {
        let status = entry(
            &raw mut failure,
            Some(MutationOutcome::NotCommitted),
            || {
                let _result = output(&raw mut result)?;

                panic!("controlled entry unwind");
            },
        );

        assert!(!failure.is_null(), "entry must return an owned error");

        // Reclaim the matching allocation even if a later assertion fails.
        let failure = Box::from_raw(failure);

        assert_eq!(status, 1);
        assert!(result.is_null());
        assert_eq!(failure.outcome, Some(MutationOutcome::Unknown));
        assert_eq!(failure.message, "native entry panicked");
    }
}

#[test]
#[expect(clippy::panic, reason = "exercise containment during a native poll")]
fn native_future_panic_is_contained_before_foreign_delivery() {
    let runtime = HostRuntime::shared().expect("native runtime");
    let mut failure = ptr::null_mut();

    // SAFETY: exclusive local error slot and exactly one matching allocation reclamation.
    unsafe {
        let status = entry(&raw mut failure, Some(MutationOutcome::Unknown), || {
            let pending = runtime.submit(async { panic!("controlled poll unwind") })?;

            handles::wait::<()>(pending)
        });

        assert!(!failure.is_null(), "entry must return an owned error");

        // Reclaim the matching allocation even if a later assertion fails.
        let failure = Box::from_raw(failure);

        assert_eq!(status, 1);
        assert_eq!(failure.code, "IoError");
        assert_eq!(failure.outcome, Some(MutationOutcome::Unknown));
    }

    assert_eq!(
        handles::wait(runtime.submit(async { 7 }).unwrap()).unwrap(),
        7
    );
}

#[test]
#[expect(clippy::panic, reason = "lose delivery after a committed mutation")]
fn lost_mutation_delivery_preserves_unknown_after_durable_creation() -> Result<(), String> {
    crate::test_store::run("outcome", |owner| {
        let bucket = mikrio::CreateBucketInput::builder("attachments")
            .build()
            .unwrap();

        owner
            .mutate(|store| async move { store.create_bucket(bucket).await })
            .unwrap();

        let mut failure = ptr::null_mut();
        let mut result = ptr::dangling_mut::<mikrio::CreateMultipartUploadOutput>();

        // SAFETY: disjoint local slots stay live through entry and error reclamation.
        unsafe {
            let status = entry(
                &raw mut failure,
                Some(MutationOutcome::NotCommitted),
                || {
                    let result = output(&raw mut result)?;

                    let input =
                        mikrio::CreateMultipartUploadInput::builder("attachments", "pending")
                            .build()?;

                    let value = owner.mutate(|store| async move {
                        store.create_multipart_upload(input).await.unwrap();
                        panic!("controlled lost acknowledgment after durable creation");
                    })?;

                    *result = Box::into_raw(Box::new(value));
                    Ok(())
                },
            );

            assert!(!failure.is_null(), "entry must return an owned error");

            // Reclaim the matching allocation even if a later assertion fails.
            let failure = Box::from_raw(failure);

            assert_eq!(status, 1);
            assert!(result.is_null());
            assert_eq!(failure.code, "IoError");
            assert_eq!(failure.outcome, Some(MutationOutcome::Unknown));
        }

        let list = mikrio::ListMultipartUploadsInput::builder("attachments")
            .build()
            .unwrap();

        let uploads = owner
            .call(|store| async move { store.list_multipart_uploads(list).await })
            .unwrap();

        assert_eq!(uploads.uploads().len(), 1);
        assert_eq!(uploads.uploads()[0].key(), "pending");

        let input = mikrio::CreateMultipartUploadInput::builder("absent", "pending")
            .build()
            .unwrap();

        let rejected = owner
            .mutate(|store| async move { store.create_multipart_upload(input).await })
            .unwrap_err();

        assert_eq!(rejected.code, "NoSuchBucket");
        assert_eq!(rejected.outcome, Some(MutationOutcome::NotCommitted));
    })
}
