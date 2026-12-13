//! S3 fixture translation. Only acquisition and disposal require the NAPI runtime.

use mikrio::testing::{
    Effect, Event, EventFilter, Rule, RuleCounts, S3Test, S3TestCleanup, S3TestError,
    S3TestErrorCode as Code, Scenario, Verification,
};
use mikrio_embed::contain;
use napi::bindgen_prelude::{JsObjectValue, PromiseRaw};
use napi::{Env, Error, JsError, JsValue, Result};
use napi_derive::napi;
use serde_json::Value;

use crate::PENDING;

#[napi]
pub struct NativeS3Test(S3Test);

#[napi]
pub struct NativeRollback {
    cleanup: S3TestCleanup,
    setup: Code,
}

#[napi(object, object_from_js = false)]
pub struct NativeS3Connection {
    pub fixture_id: String,
    pub endpoint: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub path_style: bool,
}

#[napi(object, object_from_js = false)]
pub struct NativeRuleCounts {
    pub id: String,
    pub times: u16,
    pub claimed: u16,
    pub applied: u16,
    pub missed: u16,
}

#[napi(object, object_from_js = false)]
pub struct NativeVerification {
    pub rules: Vec<NativeRuleCounts>,
    pub closed: bool,
}

#[napi(object, object_from_js = false)]
pub struct NativeEvent {
    pub seq: i64,
    pub attempt: i64,
    pub request_id: Option<String>,
    pub operation: String,
    pub part_number: Option<u32>,
    pub status: Option<u16>,
    pub error_code: Option<String>,
    pub outcome: Option<&'static str>,
    pub delivery: &'static str,
    pub rule_id: Option<String>,
    pub effect: Option<&'static str>,
    pub duration_ms: i64,
    pub delay_ms: Option<i64>,
}

#[napi(object, object_from_js = false)]
pub struct NativeEventPage {
    pub items: Vec<NativeEvent>,
    pub next: i64,
    pub through: i64,
    pub dropped: i64,
    pub in_flight: i64,
}

/// Start a validated fixture using one ordinary host admission slot.
///
/// # Errors
/// Reports invalid scenarios, exhausted capacity, and startup failures.
#[napi(catch_unwind)]
pub fn start_s3_test(env: &Env, input: String) -> Result<PromiseRaw<'_, NativeS3Test>> {
    let value = serde_json::from_slice(&input.into_bytes())
        .map_err(|_| failure(*env, Code::InvalidScenario, true))?;

    let scenario =
        Scenario::from_value(&value).map_err(|error| fixture_error(*env, &error, true))?;

    let permit = PENDING
        .try_acquire()
        .map_err(|_| failure(*env, Code::OpenFailed, true))?;

    env.spawn_future_with_callback(
        async move {
            let _permit = permit;
            Ok(contain(S3Test::builder().scenario(scenario).start()).await)
        },
        |env, result| {
            result
                .map_err(|_| failure(*env, Code::OpenFailed, true))?
                .map(NativeS3Test)
                .map_err(|error| fixture_error(*env, &error, error.closed()))
        },
    )
}

#[napi]
impl NativeS3Test {
    /// Detached settings for the owning application.
    #[napi(getter, catch_unwind)]
    pub fn info(&self) -> NativeS3Connection {
        let connection = self.0.connection();

        NativeS3Connection {
            fixture_id: self.0.fixture_id().to_owned(),
            endpoint: connection.endpoint().to_owned(),
            region: connection.region().to_owned(),
            access_key_id: connection.credentials().access_key_id().to_owned(),
            secret_access_key: connection.credentials().secret_access_key().to_owned(),
            path_style: connection.path_style(),
        }
    }

    /// # Errors
    /// Rejects invalid, duplicate or excess rules and registration after close.
    #[napi(catch_unwind)]
    pub fn arm(&self, env: Env, input: String) -> Result<()> {
        let value = serde_json::from_slice(&input.into_bytes())
            .map_err(|_| failure(env, Code::InvalidScenario, false))?;

        let rule = Rule::from_value(&value).map_err(|error| fixture_error(env, &error, false))?;

        self.0
            .arm(rule)
            .map_err(|error| fixture_error(env, &error, error.closed()))
    }

    /// # Errors
    /// Reports invalid filters, stale cursors and closed fixtures.
    #[napi(catch_unwind)]
    pub fn events(&self, env: Env, input: String) -> Result<NativeEventPage> {
        let filter = filter(input).ok_or_else(|| failure(env, Code::InvalidRequest, false))?;

        let page = self
            .0
            .events(&filter)
            .map_err(|error| fixture_error(env, &error, error.closed()))?;

        Ok(NativeEventPage {
            items: page.items().iter().map(event).collect::<Result<_>>()?,
            next: number(page.next())?,
            through: number(page.through())?,
            dropped: number(page.dropped())?,
            in_flight: number(page.in_flight())?,
        })
    }

    /// # Errors
    /// Reports verification failures without closing.
    #[napi(catch_unwind)]
    pub fn verify(&self, env: Env) -> Result<NativeVerification> {
        verification(env, self.0.verify(), false)
    }

    /// Join shutdown independently of ordinary host admission.
    ///
    /// # Errors
    /// Preserves the final verification even when cleanup fails.
    #[napi(catch_unwind)]
    pub fn close<'env>(&self, env: &'env Env) -> Result<PromiseRaw<'env, NativeVerification>> {
        let fixture = self.0.clone();

        env.spawn_future_with_callback(
            async move { Ok(contain(async move { fixture.close().await }).await) },
            |env, result| {
                let result = result.map_err(|_| failure(*env, Code::CleanupFailed, false))?;
                verification(*env, result, true)
            },
        )
    }
}

#[napi]
impl NativeRollback {
    /// # Errors
    /// Report the original setup failure once rollback is confirmed.
    #[napi(catch_unwind)]
    pub fn close<'env>(&self, env: &'env Env) -> Result<PromiseRaw<'env, ()>> {
        let cleanup = self.cleanup.clone();
        let setup = self.setup;

        env.spawn_future_with_callback(
            async move { Ok(contain(async move { cleanup.close().await }).await) },
            move |env, result| match result {
                Ok(Ok(())) => Err(failure(*env, setup, true)),
                _ => Err(failure(*env, Code::CleanupFailed, false)),
            },
        )
    }
}

fn filter(input: String) -> Option<EventFilter> {
    let fields = serde_json::from_slice::<Value>(&input.into_bytes()).ok()?;
    let mut filter = EventFilter::default();

    for (name, value) in fields.as_object()? {
        filter = match name.as_str() {
            "operation" => filter.operation(value.as_str()?),
            "bucket" => filter.bucket(value.as_str()?),
            "key" => filter.key(value.as_str()?),
            "ruleId" => filter.rule_id(value.as_str()?),
            "after" => filter.after(value.as_u64()?),
            "limit" => filter.limit(usize::try_from(value.as_u64()?).ok()?),
            _ => return None,
        };
    }

    Some(filter)
}

fn number(value: impl TryInto<i64>) -> Result<i64> {
    value
        .try_into()
        .ok()
        .filter(|value| (0..=9_007_199_254_740_991).contains(value))
        .ok_or_else(|| Error::from_reason("fixture count outside the safe integer range"))
}

fn event(item: &Event) -> Result<NativeEvent> {
    Ok(NativeEvent {
        seq: number(item.seq())?,
        attempt: number(item.attempt())?,
        request_id: item.request_id().map(str::to_owned),
        operation: item.operation().to_owned(),
        part_number: item.part_number(),
        status: item.status(),
        error_code: item.error_code().map(str::to_owned),
        outcome: item.outcome().map(mikrio::MutationOutcome::as_str),
        delivery: item.delivery().as_str(),
        rule_id: item.rule_id().map(str::to_owned),
        effect: item.effect().map(Effect::as_str),
        duration_ms: number(item.duration_ms())?,
        delay_ms: item.delay_ms().map(number).transpose()?,
    })
}

fn counts(rules: &[RuleCounts]) -> Vec<NativeRuleCounts> {
    rules
        .iter()
        .map(|rule| NativeRuleCounts {
            id: rule.id().to_owned(),
            times: rule.times(),
            claimed: rule.claimed(),
            applied: rule.applied(),
            missed: rule.missed(),
        })
        .collect()
}

fn verification(
    env: Env,
    result: std::result::Result<Verification, S3TestError>,
    closed: bool,
) -> Result<NativeVerification> {
    let result = result.map_err(|error| fixture_error(env, &error, error.closed()))?;

    Ok(NativeVerification {
        rules: counts(result.rules()),
        closed,
    })
}

fn failure(env: Env, code: Code, closed: bool) -> Error {
    project(env, code, closed, None).unwrap_or_else(|error| error)
}

fn fixture_error(env: Env, error: &S3TestError, closed: bool) -> Error {
    project(env, error.code(), closed, Some(error)).unwrap_or_else(|error| error)
}

fn project(env: Env, code: Code, closed: bool, cause: Option<&S3TestError>) -> Result<Error> {
    let value =
        JsError::from(Error::new(code.as_str(), code.as_str().to_owned())).into_unknown(env);

    let mut object = value.coerce_to_object()?;
    object.set_named_property("closed", closed)?;

    if let Some(error) = cause {
        if let Some(oldest) = error.oldest() {
            object.set_named_property("oldest", number(oldest)?)?;
        }

        if let Some(count) = error.in_flight() {
            object.set_named_property("inFlight", number(count)?)?;
        }

        if let Some(rules) = error.rules() {
            object.set_named_property("rules", counts(rules))?;
        }

        if let Some(code) = error.verification_error() {
            object.set_named_property("verificationError", code.as_str())?;
        }

        if let Some((cleanup, setup)) = error.cleanup().zip(error.open_error()) {
            object.set_named_property("openError", setup.as_str())?;

            object.set_named_property(
                "cleanup",
                NativeRollback {
                    cleanup: cleanup.clone(),
                    setup,
                },
            )?;
        }
    }

    Ok(Error::from_unknown_without_coercion(value))
}
