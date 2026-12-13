//! Structural and semantic validation shared by fixture entry points.

use mikrio_core::object::{BucketName, ObjectKey};
use serde_json::{Map, Value};

use super::Error::InvalidScenario;
use super::{Error, json};

const MAX_BUCKETS: usize = 64;
pub(super) const MAX_RULES: usize = 128;

/// An expected service action.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Reject with the specified S3 code.
    Fail(Failure),
    /// Wait the specified number of milliseconds before dispatch.
    Delay(u16),
    /// Withhold a confirmed successful write or multipart response.
    LoseResponse,
}

/// Service codes allowed in a rejection rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// HTTP 503.
    SlowDown,
    /// HTTP 500.
    InternalError,
}

#[derive(Clone)]
pub struct Rule {
    pub id: String,
    pub operation: String,
    pub bucket: String,
    pub key: Option<String>,
    pub prefix: Option<String>,
    pub part_number: Option<u16>,
    pub action: Action,
    pub times: u16,
}

#[derive(Clone, Default)]
pub struct Scenario {
    pub buckets: Vec<String>,
    pub rules: Vec<Rule>,
}

impl Scenario {
    /// # Errors
    /// Rejects invalid, oversized or ambiguous scenario documents.
    pub fn parse(bytes: &[u8]) -> Result<Self, Error> {
        Self::from_value(&json::parse(bytes)?)
    }

    /// # Errors
    /// Rejects malformed or inconsistent scenario fields.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let root = object(value, &["schemaVersion", "buckets", "rules"])?;

        if integer(&value["schemaVersion"])? != 1 {
            return Err(InvalidScenario);
        }

        let buckets = array(root, "buckets", MAX_BUCKETS)?
            .iter()
            .map(string)
            .collect::<Result<_, _>>()?;

        let rules = array(root, "rules", MAX_RULES)?
            .iter()
            .map(Rule::parse_fields)
            .collect::<Result<_, _>>()?;

        let scenario = Self { buckets, rules };
        scenario.validate()?;
        Ok(scenario)
    }

    /// # Errors
    /// Rejects invalid buckets and rules before allocating fixture resources.
    pub fn validate(&self) -> Result<(), Error> {
        if self.buckets.len() > MAX_BUCKETS || self.rules.len() > MAX_RULES {
            return Err(InvalidScenario);
        }

        for (index, bucket) in self.buckets.iter().enumerate() {
            if self.buckets[..index].contains(bucket) || BucketName::parse(bucket).is_err() {
                return Err(InvalidScenario);
            }
        }

        for (index, rule) in self.rules.iter().enumerate() {
            rule.validate()?;

            if self.rules[..index].iter().any(|other| other.id == rule.id) {
                return Err(Error::DuplicateRule);
            }
        }

        Ok(())
    }
}

impl Rule {
    /// # Errors
    /// Rejects malformed selectors, actions and repetition counts.
    pub fn from_value(value: &Value) -> Result<Self, Error> {
        let rule = Self::parse_fields(value)?;
        rule.validate()?;
        Ok(rule)
    }

    fn parse_fields(value: &Value) -> Result<Self, Error> {
        let fields = object(value, &["id", "match", "action", "times"])?;
        let target = &value["match"];

        let selectors = object(
            target,
            &["operation", "bucket", "key", "prefix", "partNumber"],
        )?;

        let action = &value["action"];

        let action = match action["type"].as_str() {
            Some("loseResponse") => {
                object(action, &["type"])?;
                Action::LoseResponse
            }
            Some("delay") => {
                object(action, &["type", "ms"])?;
                Action::Delay(integer(&action["ms"])?)
            }
            Some("fail") => {
                object(action, &["type", "code"])?;

                Action::Fail(match action["code"].as_str() {
                    Some("SlowDown") => Failure::SlowDown,
                    Some("InternalError") => Failure::InternalError,
                    _ => return Err(InvalidScenario),
                })
            }
            _ => return Err(InvalidScenario),
        };

        Ok(Self {
            id: string(&value["id"])?,
            operation: string(&target["operation"])?,
            bucket: string(&target["bucket"])?,
            key: selectors.get("key").map(string).transpose()?,
            prefix: selectors.get("prefix").map(string).transpose()?,
            part_number: selectors.get("partNumber").map(integer).transpose()?,
            action,
            times: fields.get("times").map_or(Ok(1), integer)?,
        })
    }

    /// # Errors
    /// Applies the same operation matrix and value limits to typed rules.
    pub fn validate(&self) -> Result<(), Error> {
        if !valid_id(&self.id) || !(1..=1000).contains(&self.times) {
            return Err(InvalidScenario);
        }

        BucketName::parse(&self.bucket).map_err(|_| InvalidScenario)?;

        if let Some(key) = &self.key {
            ObjectKey::parse(key).map_err(|_| InvalidScenario)?;
        }

        if let Some(prefix) = &self.prefix
            && (self.key.is_some() || !(1..=1024).contains(&prefix.len()))
        {
            return Err(InvalidScenario);
        }

        if let Some(part) = self.part_number
            && (self.operation != "UploadPart" || !(1..=10_000).contains(&part))
        {
            return Err(InvalidScenario);
        }

        if let Action::Delay(ms) = self.action
            && !(1..=5000).contains(&ms)
        {
            return Err(InvalidScenario);
        }

        match self.operation.as_str() {
            "PutObject" | "CreateMultipartUpload" | "UploadPart" | "CompleteMultipartUpload" => {
                Ok(())
            }
            "GetObject" | "HeadObject" | "DeleteObject" | "AbortMultipartUpload"
                if self.action != Action::LoseResponse =>
            {
                Ok(())
            }
            _ => Err(InvalidScenario),
        }
    }
}

pub(super) fn valid_id(id: &str) -> bool {
    id.len() <= 48
        && id.as_bytes().first().is_some_and(u8::is_ascii_alphabetic)
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn object<'a>(value: &'a Value, names: &[&str]) -> Result<&'a Map<String, Value>, Error> {
    let fields = value.as_object().ok_or(InvalidScenario)?;

    if fields.keys().any(|name| !names.contains(&name.as_str())) {
        return Err(InvalidScenario);
    }

    Ok(fields)
}

fn array<'a>(fields: &'a Map<String, Value>, name: &str, max: usize) -> Result<&'a [Value], Error> {
    match fields.get(name) {
        None => Ok(&[]),
        Some(Value::Array(values)) if values.len() <= max => Ok(values),
        _ => Err(InvalidScenario),
    }
}

fn string(value: &Value) -> Result<String, Error> {
    value.as_str().map(str::to_owned).ok_or(InvalidScenario)
}

fn integer(value: &Value) -> Result<u16, Error> {
    let number = value.as_number().ok_or(InvalidScenario)?;

    if let Some(value) = number.as_u64() {
        return u16::try_from(value).map_err(|_| InvalidScenario);
    }

    json::integer(&number.to_string()).ok_or(InvalidScenario)
}
