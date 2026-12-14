//! Bounded completion requests and exact immutable input identities.

use md5::Digest as _;

use super::{ListedPart, MultipartChecksum, PartNumber, UploadRequest};
use crate::integrity::{Checksum, ChecksumType, IntegrityError, MultipartLayout, ObjectChecksum};
use crate::object::{ByteLength, WriteConditions};
use crate::{BlobId, OperationError, OperationFailure};

/// One original part number and the facts acknowledged by its producer.
#[derive(Clone, Debug)]
pub struct SelectedPart {
    pub part_number: PartNumber,
    pub etag: String,
    pub checksum: Option<Checksum>,
}

impl SelectedPart {
    pub(crate) fn validate_position(
        &self,
        index: usize,
        checksum: MultipartChecksum,
    ) -> Result<(), OperationError> {
        if checksum.checksum_type() == ChecksumType::Composite
            && usize::try_from(self.part_number.get()).ok() != Some(index + 1)
        {
            return Err(OperationError::new(OperationFailure::InvalidPartOrder));
        }

        Ok(())
    }

    pub(crate) fn validate(
        &self,
        current: &ListedPart,
        checksum: MultipartChecksum,
        last: bool,
    ) -> Result<(), OperationError> {
        if self.etag != current.etag {
            return Err(OperationError::new(OperationFailure::InvalidPart));
        }

        if self.checksum.is_some_and(|value| value != current.checksum)
            || (checksum.checksum_type() == ChecksumType::Composite && self.checksum.is_none())
        {
            return Err(OperationError::new(OperationFailure::InvalidPart));
        }

        if !last && current.size.get() < 5 * 1024 * 1024 {
            return Err(OperationError::new(OperationFailure::EntityTooSmall));
        }

        Ok(())
    }
}

/// A nonempty, ascending selection of at most 10,000 original part numbers.
#[derive(Clone, Debug)]
pub struct CompletionParts(Box<[SelectedPart]>);

impl CompletionParts {
    /// Validate bounded request shape; stored facts and checksum-mode rules are
    /// checked in the authorized selection snapshot.
    ///
    /// # Errors
    /// Rejects empty/overlong selections, malformed `ETags` and repeated/reordered
    /// numbers. Consumes at most 10,001 iterator items.
    pub fn new(parts: impl IntoIterator<Item = SelectedPart>) -> Result<Self, OperationError> {
        Self::validate(parts, |etag| {
            etag.strip_prefix('"')
                .and_then(|value| value.strip_suffix('"'))
                .is_some_and(|value| crate::values::decode_hex::<16>(value.as_bytes()).is_ok())
        })
    }

    /// Keep a strong, quoted origin validator opaque through completion.
    ///
    /// # Errors
    /// Rejects unbounded, malformed or unordered selections.
    #[cfg(feature = "s3")]
    pub fn from_origin(
        parts: impl IntoIterator<Item = SelectedPart>,
    ) -> Result<Self, OperationError> {
        Self::validate(parts, |etag| {
            (3..=1024).contains(&etag.len())
                && crate::object::validate_entity_tag_condition(etag).is_ok()
        })
    }

    fn validate(
        parts: impl IntoIterator<Item = SelectedPart>,
        valid: impl Fn(&str) -> bool,
    ) -> Result<Self, OperationError> {
        let mut selected = Vec::new();
        let mut previous = 0;

        for part in parts {
            if selected.len() == 10_000 {
                return Err(OperationError::new(OperationFailure::InvalidArgument));
            }

            if part.part_number.get() <= previous {
                return Err(OperationError::new(OperationFailure::InvalidPartOrder));
            }

            if !valid(&part.etag) {
                return Err(OperationError::new(OperationFailure::InvalidPart));
            }

            previous = part.part_number.get();
            selected.push(part);
        }

        if selected.is_empty() {
            return Err(OperationError::new(OperationFailure::InvalidArgument));
        }

        Ok(Self(selected.into_boxed_slice()))
    }

    #[must_use]
    pub fn parts(&self) -> &[SelectedPart] {
        &self.0
    }
}

/// Completion assertions never replace initiation metadata or renegotiate integrity.
#[derive(Clone)]
pub struct CompleteRequest<Id = crate::UploadId> {
    pub upload: UploadRequest<Id>,
    pub parts: CompletionParts,
    pub conditions: WriteConditions,
    pub content_length: Option<ByteLength>,
    pub checksum: Option<ObjectChecksum>,
    pub checksum_type: Option<crate::integrity::ChecksumType>,
}

impl<Id> CompleteRequest<Id> {
    pub(crate) fn validate_checksum(
        &self,
        upload: MultipartChecksum,
    ) -> Result<(), OperationError> {
        if self
            .checksum_type
            .is_some_and(|mode| mode != upload.checksum_type())
        {
            return Err(IntegrityError::AlgorithmMismatch.into());
        }

        if self.checksum.is_some_and(|checksum| {
            checksum.digest().algorithm() != upload.algorithm()
                || checksum.checksum_type() != upload.checksum_type()
        }) {
            return Err(IntegrityError::AlgorithmMismatch.into());
        }

        Ok(())
    }
}

/// Detached confirmed publication facts; an upload ID is not an idempotency token.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CompletedUpload {
    pub length: ByteLength,
    pub etag: String,
    pub checksum: ObjectChecksum,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct InputPart {
    pub generation: [u8; 16],
    pub blob_id: BlobId,
    pub part_number: PartNumber,
    pub length: ByteLength,
    pub etag: String,
    pub md5: [u8; 16],
    pub checksum: Checksum,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct CompletionSelection {
    pub bucket_id: [u8; 16],
    pub checksum: MultipartChecksum,
    pub parts: Box<[InputPart]>,
    pub layout: MultipartLayout,
    pub fingerprint: [u8; 32],
}

impl CompletionSelection {
    pub(crate) fn etag(&self) -> String {
        let mut digest = md5::Md5::new();

        for part in &self.parts {
            digest.update(part.md5);
        }

        let digest: [u8; 16] = digest.finalize().into();

        format!(
            "\"{:032x}-{}\"",
            u128::from_be_bytes(digest),
            self.parts.len()
        )
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CompletionClaim {
    pub claim_id: [u8; 16],
    pub blob_id: BlobId,
}
