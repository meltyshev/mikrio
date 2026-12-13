use std::io;
use std::sync::atomic::Ordering;

use super::*;
use crate::connection::Connection;
use crate::diagnostics::Receiver;
use crate::integrity::{PutIntegrity, PutIntegrityInput};
use crate::object::{
    BucketName, ObjectKey, PutRequest, ReadRequest, Representation, UserMetadata, WriteConditions,
};
use crate::test_directory::TestDirectory;

mod admission;
mod diagnostics;
mod refusal;

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn runtime() -> io::Result<tokio::runtime::Runtime> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
}

fn put() -> PutRequest {
    PutRequest {
        bucket: BucketName::parse("attachments").unwrap(),
        key: ObjectKey::parse("selected").unwrap(),
        expected_owner: None,
        content_length: None,
        representation: Representation::default(),
        metadata: UserMetadata::default(),
        tags: None,
        integrity: PutIntegrity::new(PutIntegrityInput::default()).unwrap(),
        conditions: WriteConditions::new(None, None).unwrap(),
    }
}

fn read() -> ReadRequest {
    ReadRequest::new(
        BucketName::parse("attachments").unwrap(),
        ObjectKey::parse("selected").unwrap(),
        None,
    )
}

async fn run_until_failure(
    connection: &Connection,
    receiver: &Receiver,
    failure: &str,
) -> Result<Diagnostic, tokio::time::error::Elapsed> {
    let context = &connection.owner.state.context;

    context
        .test_hooks
        .pause_maintenance
        .store(false, Ordering::SeqCst);

    context.wake_maintenance.notify_one();

    let diagnostic = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some((diagnostic, _)) = receiver.take()
                && diagnostic.failure() == Some(failure)
            {
                return diagnostic;
            }

            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;

    connection.pause_maintenance();
    diagnostic
}
