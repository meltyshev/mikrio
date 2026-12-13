//! Side-effect-free scenario and rule construction.

use mikrio_http::testing as http;
use serde_json::Value;

use super::{Action, S3TestError};

/// A validated set of initial buckets and expectations.
#[derive(Clone)]
pub struct Scenario(pub(super) http::Scenario);

impl Scenario {
    /// Parse one UTF-8 scenario file (at most 256 KiB) without performing I/O.
    ///
    /// # Errors
    /// Rejects duplicate properties, trailing data and invalid scenario values.
    pub fn from_json(bytes: &[u8]) -> Result<Self, S3TestError> {
        http::Scenario::parse(bytes)
            .map(Self)
            .map_err(S3TestError::invalid)
    }

    /// Validate an already parsed scenario. Duplicate properties discarded by
    /// the caller's parser cannot be detected here.
    ///
    /// # Errors
    /// Rejects invalid fields and duplicate rule IDs.
    pub fn from_value(value: &Value) -> Result<Self, S3TestError> {
        http::Scenario::from_value(value)
            .map(Self)
            .map_err(S3TestError::invalid)
    }
}

/// A validated expectation. Use a synthetic identifier safe for test output.
#[derive(Clone)]
pub struct Rule(pub(super) http::Rule);

impl Rule {
    /// Match one operation in one bucket. The default claim count is one.
    #[must_use]
    pub fn builder(
        id: impl Into<String>,
        operation: impl Into<String>,
        bucket: impl Into<String>,
        action: Action,
    ) -> RuleBuilder {
        RuleBuilder(http::Rule {
            id: id.into(),
            operation: operation.into(),
            bucket: bucket.into(),
            key: None,
            prefix: None,
            part_number: None,
            action,
            times: 1,
        })
    }

    /// # Errors
    /// Rejects invalid rule fields or unsupported operation and action pairs.
    pub fn from_value(value: &Value) -> Result<Self, S3TestError> {
        http::Rule::from_value(value)
            .map(Self)
            .map_err(S3TestError::invalid)
    }

    /// Synthetic identifier used for filtering and verification.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.0.id
    }
}

/// Optional matching criteria and claim count for a rule.
pub struct RuleBuilder(http::Rule);

impl RuleBuilder {
    /// Match an exact decoded object key.
    #[must_use]
    pub fn key(mut self, key: impl Into<String>) -> Self {
        self.0.key = Some(key.into());
        self
    }

    /// Match a byte prefix instead of an exact key.
    #[must_use]
    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.0.prefix = Some(prefix.into());
        self
    }

    /// Select a part of an `UploadPart` request.
    #[must_use]
    pub fn part_number(mut self, number: u16) -> Self {
        self.0.part_number = Some(number);
        self
    }

    /// Require between 1 and 1000 applications.
    #[must_use]
    pub fn times(mut self, times: u16) -> Self {
        self.0.times = times;
        self
    }

    /// # Errors
    /// Rejects invalid values and incompatible selectors or actions.
    pub fn build(self) -> Result<Rule, S3TestError> {
        self.0.validate().map_err(S3TestError::invalid)?;
        Ok(Rule(self.0))
    }
}
