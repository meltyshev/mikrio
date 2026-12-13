//! Parsed Python input and detached fixture observations.

use mikrio::testing::{self, Effect, EventFilter};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString};
use serde_json::{Map, Number, Value};

pub(super) fn input(value: &Bound<'_, PyAny>) -> Option<Value> {
    // Shared containers can expand exponentially even at a bounded depth.
    // A full scenario with 128 rules and 64 buckets has fewer than 1500 values.
    let mut remaining = 2048;
    json_value(value, 16, &mut remaining)
}

fn json_value(value: &Bound<'_, PyAny>, depth: usize, remaining: &mut usize) -> Option<Value> {
    *remaining = remaining.checked_sub(1)?;

    if value.is_none() {
        return Some(Value::Null);
    }

    if let Ok(value) = value.cast::<PyBool>() {
        return Some(value.is_true().into());
    }

    if value.is_instance_of::<PyInt>() {
        return value.extract::<i64>().ok().map(Value::from);
    }

    if let Ok(value) = value.cast::<PyFloat>() {
        return Number::from_f64(value.value()).map(Value::Number);
    }

    if let Ok(value) = value.cast::<PyString>() {
        return Some(value.to_str().ok()?.into());
    }

    // Count containers, including the root. Cycles also stop at this bound.
    let depth = depth.checked_sub(1)?;

    if let Ok(list) = value.cast::<PyList>() {
        return list
            .iter()
            .map(|item| json_value(&item, depth, remaining))
            .collect::<Option<Vec<_>>>()
            .map(Value::Array);
    }

    let mut fields = Map::new();

    for (name, field) in value.cast::<PyDict>().ok()? {
        let name = name.cast::<PyString>().ok()?.to_str().ok()?;

        // Distinct Python string subclasses can have the same JSON name.
        if fields.contains_key(name) {
            return None;
        }

        fields.insert(name.to_owned(), json_value(&field, depth, remaining)?);
    }

    Some(Value::Object(fields))
}

pub(super) fn filter(options: &Bound<'_, PyDict>) -> Option<EventFilter> {
    let mut filter = EventFilter::default();

    for (name, field) in options {
        let string = || field.cast::<PyString>().ok()?.to_str().ok();
        let number = || crate::values::integer(&field).ok();

        filter = match name.cast::<PyString>().ok()?.to_str().ok()? {
            "operation" => filter.operation(string()?),
            "bucket" => filter.bucket(string()?),
            "key" => filter.key(string()?),
            "rule_id" => filter.rule_id(string()?),
            "after" => filter.after(number()?),
            "limit" => filter.limit(usize::try_from(number()?).ok()?),
            _ => return None,
        };
    }

    Some(filter)
}

#[pyclass(frozen, module = "mikrio.testing", get_all)]
#[derive(Clone)]
pub(super) struct S3Credentials {
    access_key_id: String,
    secret_access_key: String,
}

#[pyclass(frozen, module = "mikrio.testing", get_all)]
pub(super) struct S3Connection {
    endpoint: String,
    region: String,
    credentials: S3Credentials,
    path_style: bool,
}

impl From<testing::S3Connection> for S3Connection {
    fn from(connection: testing::S3Connection) -> Self {
        let credentials = connection.credentials();

        Self {
            endpoint: connection.endpoint().to_owned(),
            region: connection.region().to_owned(),
            credentials: S3Credentials {
                access_key_id: credentials.access_key_id().to_owned(),
                secret_access_key: credentials.secret_access_key().to_owned(),
            },
            path_style: connection.path_style(),
        }
    }
}

#[pyclass(frozen, module = "mikrio.testing", get_all)]
#[derive(Clone)]
pub(super) struct Event {
    seq: u64,
    attempt: u64,
    request_id: Option<String>,
    operation: String,
    part_number: Option<u32>,
    status: Option<u16>,
    error_code: Option<String>,
    outcome: Option<&'static str>,
    delivery: &'static str,
    rule_id: Option<String>,
    effect: Option<&'static str>,
    duration_ms: u64,
    delay_ms: Option<u64>,
}

impl From<&testing::Event> for Event {
    fn from(item: &testing::Event) -> Self {
        Self {
            seq: item.seq(),
            attempt: item.attempt(),
            request_id: item.request_id().map(str::to_owned),
            operation: item.operation().to_owned(),
            part_number: item.part_number(),
            status: item.status(),
            error_code: item.error_code().map(str::to_owned),
            outcome: item.outcome().map(mikrio::MutationOutcome::as_str),
            delivery: item.delivery().as_str(),
            rule_id: item.rule_id().map(str::to_owned),
            effect: item.effect().map(Effect::as_str),
            duration_ms: item.duration_ms(),
            delay_ms: item.delay_ms(),
        }
    }
}

#[pyclass(frozen, module = "mikrio.testing", get_all)]
pub(super) struct EventPage {
    items: Vec<Event>,
    next: u64,
    through: u64,
    dropped: u64,
    in_flight: usize,
}

impl From<testing::EventPage> for EventPage {
    fn from(page: testing::EventPage) -> Self {
        Self {
            items: page.items().iter().map(Event::from).collect(),
            next: page.next(),
            through: page.through(),
            dropped: page.dropped(),
            in_flight: page.in_flight(),
        }
    }
}

#[pyclass(frozen, module = "mikrio.testing", get_all, eq)]
#[derive(Clone, PartialEq)]
pub(super) struct RuleCounts {
    id: String,
    times: u16,
    claimed: u16,
    applied: u16,
    missed: u16,
}

pub(super) fn counts(rules: &[testing::RuleCounts]) -> Vec<RuleCounts> {
    rules
        .iter()
        .map(|rule| RuleCounts {
            id: rule.id().to_owned(),
            times: rule.times(),
            claimed: rule.claimed(),
            applied: rule.applied(),
            missed: rule.missed(),
        })
        .collect()
}

#[pyclass(frozen, module = "mikrio.testing", get_all, eq)]
#[derive(PartialEq)]
pub(super) struct Verification {
    pub(super) rules: Vec<RuleCounts>,
    pub(super) closed: bool,
}

pub(super) fn register(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add_class::<S3Credentials>()?;
    module.add_class::<S3Connection>()?;
    module.add_class::<Event>()?;
    module.add_class::<EventPage>()?;
    module.add_class::<RuleCounts>()?;
    module.add_class::<Verification>()
}
