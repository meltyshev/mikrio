//! Public multipart operations share the core upload state machine.

use crate::{ObjectRef, StorageError};

mod completion;
mod copy;
mod create;
mod listing;
mod part;

pub use completion::*;
pub use copy::*;
pub use create::*;
pub use listing::*;
pub use part::*;

#[derive(Debug, Clone)]
struct Upload {
    object: ObjectRef,
    token: String,
    expected_owner: Option<String>,
}

impl Upload {
    fn new(
        bucket: &str,
        key: &str,
        token: String,
        expected_owner: Option<String>,
    ) -> Result<Self, StorageError> {
        let object = ObjectRef::new(bucket, key)?;

        // S3 upload IDs are opaque. Decode local IDs when building the core request.
        #[cfg(feature = "s3")]
        mikrio_core::s3::validate_upload_id(&token).map_err(StorageError::from_operation)?;

        #[cfg(not(feature = "s3"))]
        mikrio_core::UploadId::decode(&token).map_err(StorageError::from_value)?;

        crate::bucket::validate_owner(expected_owner.as_deref())?;

        Ok(Self {
            object,
            token,
            expected_owner,
        })
    }

    fn into_core(self) -> Result<mikrio_core::multipart::UploadRequest, StorageError> {
        let (bucket, key) = self.object.into_core();

        Ok(mikrio_core::multipart::UploadRequest {
            bucket,
            key,
            upload_id: mikrio_core::UploadId::decode(&self.token)
                .map_err(StorageError::from_value)?,
            expected_owner: self.expected_owner,
        })
    }

    #[cfg(feature = "s3")]
    fn into_origin(self) -> mikrio_core::multipart::UploadRequest<String> {
        let (bucket, key) = self.object.into_core();

        mikrio_core::multipart::UploadRequest {
            bucket,
            key,
            upload_id: self.token,
            expected_owner: self.expected_owner,
        }
    }
}
