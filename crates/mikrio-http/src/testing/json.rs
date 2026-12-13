//! Check decoded member names and exact integers before validating fixture input.

use std::fmt;

use serde::Deserializer;
use serde::de::{Error, MapAccess, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

use super::Error as ScenarioError;

const MAX_DEPTH: usize = 16;
const INPUT_DEPTH: usize = 127;

pub(super) fn parse(bytes: &[u8]) -> Result<Value, ScenarioError> {
    if bytes.len() > 256 * 1024 {
        return Err(ScenarioError::InvalidScenario);
    }

    decode(bytes, MAX_DEPTH, true).map_err(|_| ScenarioError::InvalidScenario)
}

/// Decode a bounded fixture input containing a scenario or rule. The caller owns
/// framing and validates the envelope separately from scenario fields.
///
/// # Errors
/// Rejects invalid JSON and duplicate decoded names, including in unused fields.
#[doc(hidden)]
pub fn parse_input(bytes: &[u8]) -> serde_json::Result<Value> {
    decode(bytes, INPUT_DEPTH, false)
}

fn decode(bytes: &[u8], remaining: usize, scenario: bool) -> serde_json::Result<Value> {
    let raw = serde_json::from_slice::<&RawValue>(bytes)?;

    Node {
        remaining,
        scenario,
    }
    .decode(raw)
}

struct Node {
    remaining: usize,
    scenario: bool,
}

impl Node {
    fn decode(self, raw: &RawValue) -> serde_json::Result<Value> {
        let text = raw.get();

        match text.as_bytes().first() {
            Some(b'{' | b'[') => {
                if self.remaining == 0 {
                    return Err(serde_json::Error::custom("fixture nesting limit"));
                }

                serde_json::Deserializer::from_str(text).deserialize_any(self)
            }
            Some(b'-' | b'0'..=b'9') => {
                // RawValue has checked the syntax. Out-of-range numbers are
                // invalid fields, even when they would overflow a JSON float.
                let number = if self.scenario {
                    integer(text).map(u64::from)
                } else {
                    text.parse::<u64>().ok()
                };

                Ok(number.map_or(Value::Null, Value::from))
            }
            _ => serde_json::from_str(text),
        }
    }
}

impl<'de> Visitor<'de> for Node {
    type Value = Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("a fixture object or array")
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut sequence: A) -> Result<Value, A::Error> {
        let mut values = Vec::new();

        while let Some(raw) = sequence.next_element::<&RawValue>()? {
            let item = Node {
                remaining: self.remaining - 1,
                scenario: self.scenario,
            };

            values.push(item.decode(raw).map_err(A::Error::custom)?);
        }

        Ok(Value::Array(values))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Value, A::Error> {
        let mut values = Map::new();

        while let Some(key) = map.next_key::<String>()? {
            if values.contains_key(&key) {
                return Err(A::Error::custom("duplicate fixture member"));
            }

            let field = Node {
                remaining: self.remaining - 1,
                scenario: self.scenario || matches!(key.as_str(), "scenario" | "rule"),
            };

            let raw = map.next_value::<&RawValue>()?;
            values.insert(key, field.decode(raw).map_err(A::Error::custom)?);
        }

        Ok(Value::Object(values))
    }
}

// JSON has already checked the syntax. Preserve draft-07 integral decimals
// and exponents without rounding a nearby fraction through binary floats.
pub(super) fn integer(number: &str) -> Option<u16> {
    let (mantissa, exponent) = match number.split_once(['e', 'E']) {
        Some((mantissa, exponent)) => (mantissa, exponent.parse::<i32>().ok()?),
        None => (number, 0),
    };

    let (whole, fraction) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    let digits = format!("{whole}{fraction}");
    let significant = digits.trim_end_matches('0');
    let zeros = i32::try_from(digits.len() - significant.len()).ok()?;

    let scale = exponent
        .checked_sub(i32::try_from(fraction.len()).ok()?)?
        .checked_add(zeros)?;

    let factor = 10_u16.checked_pow(u32::try_from(scale).ok()?)?;
    significant.parse::<u16>().ok()?.checked_mul(factor)
}
