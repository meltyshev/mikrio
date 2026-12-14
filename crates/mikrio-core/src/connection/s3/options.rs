//! Connection settings and the destination persisted in the directory.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::object::BucketName;
use crate::{OpenError, OpenFailure, OpenMode, OpenedStore};

const DEFAULT_CAPACITY: u64 = 1 << 30;

/// Trust policy for previously validated response bytes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Freshness {
    /// Validate every independent read at the origin.
    #[default]
    Strict,
    /// Reuse for the configured number of seconds on this open.
    Ttl,
    /// Trust that keys never change or get reused.
    Immutable,
}

impl Freshness {
    /// Stable spelling for the language bindings.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Strict => "Strict",
            Self::Ttl => "Ttl",
            Self::Immutable => "Immutable",
        }
    }
}

/// A directory's immutable acknowledgment contract.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
pub enum WriteMode {
    /// Ordinary writes require acknowledgment from S3.
    #[default]
    WriteThrough,
    /// PUT and multipart completion accept immutable submissions on this disk.
    WriteBack,
}

impl WriteMode {
    /// Stable spelling for the language bindings.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WriteThrough => "WriteThrough",
            Self::WriteBack => "WriteBack",
        }
    }
}

/// Caller settings. Profile selection never participates in directory identity.
#[derive(Debug, Clone)]
pub struct Options {
    pub directory: PathBuf,
    pub bucket: String,
    pub region: String,
    pub expected_bucket_owner: String,
    pub capacity_bytes: Option<u64>,
    pub min_free_bytes: Option<u64>,
    pub create_if_missing: Option<bool>,
    pub write_mode: WriteMode,
    pub offline: bool,
    pub profile: Option<String>,
    pub freshness: Option<Freshness>,
    pub ttl_seconds: Option<u64>,
}

impl Options {
    /// Recover only the destination for local administration. The normal open
    /// checks the marker and database again while holding the store guard.
    ///
    /// # Errors
    /// Requires a recognized, existing S3 directory.
    pub fn existing(directory: &Path) -> Result<Self, OpenError> {
        let directory = OpenedStore::prepare_with_mode(directory, None, OpenMode::ExistingOnly)?;

        let marker = crate::initialize::read_marker(&directory.join("store.json"))?;

        let binding = marker
            .binding
            .ok_or_else(|| OpenError::new(OpenFailure::InvalidStoreDirectory))?;

        Ok(Self {
            directory,
            bucket: binding.bucket,
            region: binding.region,
            expected_bucket_owner: binding.expected_bucket_owner,
            capacity_bytes: None,
            min_free_bytes: None,
            create_if_missing: Some(false),
            write_mode: binding.write_mode,
            offline: false,
            profile: None,
            freshness: None,
            ttl_seconds: None,
        })
    }

    /// Check all settings before creating or reading the directory.
    ///
    /// # Errors
    /// Rejects malformed paths, identities, profiles and byte limits.
    pub fn validate(&self) -> Result<(), OpenError> {
        self.binding().map(|_| ())
    }

    pub(super) fn binding(&self) -> Result<Binding, OpenError> {
        OpenedStore::validate(&self.directory, Some(&self.region))?;

        if self.profile.as_ref().is_some_and(|profile| {
            profile.trim().is_empty() || profile.chars().any(char::is_control)
        }) {
            return Err(OpenError::new(OpenFailure::InvalidArgument));
        }

        if self.offline
            && (self.create_if_missing == Some(true)
                || self.profile.is_some()
                || self.freshness.is_some())
        {
            return Err(OpenError::new(OpenFailure::InvalidArgument));
        }

        match (self.freshness.unwrap_or_default(), self.ttl_seconds) {
            (Freshness::Strict | Freshness::Immutable, None) => {}
            (Freshness::Ttl, Some(seconds))
                if seconds > 0
                    && std::time::Instant::now()
                        .checked_add(std::time::Duration::from_secs(seconds))
                        .is_some() => {}
            _ => return Err(OpenError::new(OpenFailure::InvalidArgument)),
        }

        let (partition, authority) = endpoint(&self.region);

        let binding = Binding {
            bucket: self.bucket.clone(),
            region: self.region.clone(),
            partition,
            authority,
            write_mode: self.write_mode,
            expected_bucket_owner: self.expected_bucket_owner.clone(),
            capacity_bytes: self.capacity_bytes,
            min_free_bytes: self.min_free_bytes,
        };

        binding.validate()?;
        Ok(binding)
    }
}

fn endpoint(region: &str) -> (String, String) {
    let (partition, suffix) = if region.starts_with("cn-") {
        ("aws-cn", "amazonaws.com.cn")
    } else if region.starts_with("us-gov-") {
        ("aws-us-gov", "amazonaws.com")
    } else {
        ("aws", "amazonaws.com")
    };

    (partition.to_owned(), format!("s3.{region}.{suffix}"))
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Binding {
    pub(crate) write_mode: WriteMode,
    pub(crate) bucket: String,
    pub(crate) region: String,
    pub(crate) partition: String,
    pub(crate) authority: String,
    pub(crate) expected_bucket_owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) capacity_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) min_free_bytes: Option<u64>,
}

impl Binding {
    pub(crate) fn validate(&self) -> Result<(), OpenError> {
        let (partition, authority) = endpoint(&self.region);
        let invalid = || OpenError::new(OpenFailure::InvalidArgument);
        BucketName::parse(&self.bucket).map_err(|_| invalid())?;
        crate::access::validate_account_id(&self.expected_bucket_owner).map_err(|_| invalid())?;

        let regional = self
            .region
            .rsplit_once('-')
            .is_some_and(|(prefix, number)| {
                prefix.contains('-') && number.parse::<u16>().is_ok_and(|value| value > 0)
            });

        if !regional || !crate::metadata::valid_region(&self.region) {
            return Err(invalid());
        }

        if self.partition != partition || self.authority != authority {
            return Err(invalid());
        }

        if self.capacity_bytes == Some(0) {
            return Err(invalid());
        }

        for limit in [self.capacity_bytes, self.min_free_bytes]
            .into_iter()
            .flatten()
        {
            i64::try_from(limit).map_err(|_| invalid())?;
        }

        Ok(())
    }

    pub(crate) fn resolve(&self, directory: &Path) -> Result<Self, OpenError> {
        let mut binding = self.clone();
        binding.capacity_bytes.get_or_insert(DEFAULT_CAPACITY);

        if binding.min_free_bytes.is_none() {
            let (total, _) = crate::filesystem::volume(directory)?;
            binding.min_free_bytes = Some(total.div_ceil(20).min(DEFAULT_CAPACITY));
        }

        Ok(binding)
    }

    pub(crate) fn destination(&self) -> Self {
        Self {
            capacity_bytes: None,
            min_free_bytes: None,
            ..self.clone()
        }
    }

    pub(crate) fn check_destination(&self, stored: &Self) -> Result<(), OpenError> {
        if self.region != stored.region {
            return Err(OpenError::new(OpenFailure::RegionMismatch));
        }

        if self.destination() != stored.destination() {
            return Err(OpenError::new(OpenFailure::StoreMismatch));
        }

        Ok(())
    }

    pub(crate) fn changes_limits(&self, stored: &Self) -> bool {
        (self.capacity_bytes.is_some() && self.capacity_bytes != stored.capacity_bytes)
            || (self.min_free_bytes.is_some() && self.min_free_bytes != stored.min_free_bytes)
    }
}
