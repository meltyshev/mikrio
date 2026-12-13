//! Only the private open result carries signing material.

use std::process::ExitCode;

use mikrio::testing::{
    Effect, Event, EventPage, RuleCounts, S3Test, S3TestError, S3TestErrorCode, Verification,
};
use serde_json::{Value, json};

pub(super) struct Reply {
    body: Result<Value, Value>,
    pub(super) exit: Option<ExitCode>,
}

impl Reply {
    fn result(value: Value) -> Self {
        Self {
            body: Ok(value),
            exit: None,
        }
    }

    pub(super) fn invalid() -> Self {
        Self::error(S3TestErrorCode::InvalidRequest.as_str())
    }

    pub(super) fn invalid_state() -> Self {
        Self::error(S3TestErrorCode::InvalidState.as_str())
    }

    pub(super) fn error(code: &'static str) -> Self {
        Self {
            body: Err(json!({"code": code})),
            exit: None,
        }
    }

    pub(super) fn connection(fixture: &S3Test) -> Self {
        let connection = fixture.connection();
        let credentials = connection.credentials();

        Self::result(json!({
            "fixtureId": fixture.fixture_id(),
            "endpoint": connection.endpoint(),
            "region": connection.region(),
            "pathStyle": connection.path_style(),
            "credentials": {
                "accessKeyId": credentials.access_key_id(),
                "secretAccessKey": credentials.secret_access_key(),
            },
            "capabilities": ["events", "fail", "delay", "loseResponse"],
        }))
    }

    pub(super) fn armed(id: &str) -> Self {
        Self::result(json!({"ruleId": id}))
    }

    pub(super) fn events(page: &EventPage) -> Self {
        Self::result(json!({
            "items": page.items().iter().map(event).collect::<Vec<_>>(),
            "next": page.next(),
            "through": page.through(),
            "dropped": page.dropped(),
            "inFlight": page.in_flight(),
        }))
    }

    pub(super) fn verification(result: Result<Verification, S3TestError>, closing: bool) -> Self {
        let verification = match result {
            Ok(verification) => verification,
            Err(error) => return Self::failure(&error, None),
        };

        let mut result = json!({"rules": rules(verification.rules())});

        if closing {
            result["closed"] = true.into();
        }

        Self {
            body: Ok(result),
            exit: closing.then_some(ExitCode::SUCCESS),
        }
    }

    pub(super) fn setup_failed(code: S3TestErrorCode) -> Self {
        Self {
            body: Err(json!({"code": code.as_str(), "closed": true})),
            exit: Some(ExitCode::FAILURE),
        }
    }

    pub(super) fn failure(error: &S3TestError, setup: Option<S3TestErrorCode>) -> Self {
        let code = error.code();

        if code == S3TestErrorCode::OpenFailed {
            return Self::setup_failed(code);
        }

        let mut value = json!({"code": code.as_str()});

        if let Some(oldest) = error.oldest() {
            value["oldest"] = oldest.into();
        }

        if let Some(count) = error.in_flight() {
            value["inFlight"] = count.into();
        }

        if let Some(counts) = error.rules() {
            value["rules"] = rules(counts);
        }

        if let Some(setup) = setup {
            value["openError"] = setup.as_str().into();
        }

        if code == S3TestErrorCode::CleanupFailed {
            value["closed"] = false.into();

            if let Some(verification) = error.verification_error() {
                value["verificationError"] = verification.as_str().into();
            }
        }

        let final_error = error.closed() && error.verification_error().is_some();

        if final_error || code == S3TestErrorCode::ObservationFailed {
            value["closed"] = error.closed().into();
        }

        Self {
            body: Err(value),
            exit: final_error.then_some(ExitCode::FAILURE),
        }
    }

    pub(super) fn bytes(&self, id: u64) -> Vec<u8> {
        let mut envelope = json!({"schemaVersion": 1, "id": id});

        match &self.body {
            Ok(value) => envelope["result"] = value.clone(),
            Err(error) => envelope["error"] = error.clone(),
        }

        let mut bytes = envelope.to_string().into_bytes();
        bytes.push(b'\n');
        bytes
    }

    pub(super) fn report_failure(&self) {
        if let Err(error) = &self.body {
            for field in ["code", "openError", "verificationError"] {
                if let Some(code) = error[field].as_str() {
                    super::diagnostic(&format!("S3 test failed: {code}"));
                }
            }
        }
    }
}

fn rules(counts: &[RuleCounts]) -> Value {
    counts
        .iter()
        .map(|rule| {
            json!({
                "id": rule.id(),
                "times": rule.times(),
                "claimed": rule.claimed(),
                "applied": rule.applied(),
                "missed": rule.missed(),
            })
        })
        .collect()
}

fn event(item: &Event) -> Value {
    let mut value = json!({
        "seq": item.seq(),
        "attempt": item.attempt(),
        "requestId": item.request_id(),
        "operation": item.operation(),
        "partNumber": item.part_number(),
        "status": item.status(),
        "errorCode": item.error_code(),
        "outcome": item.outcome().map(mikrio::MutationOutcome::as_str),
        "delivery": item.delivery().as_str(),
        "ruleId": item.rule_id(),
        "effect": item.effect().map(Effect::as_str),
        "durationMs": item.duration_ms(),
        "delayMs": item.delay_ms(),
    });

    if let Value::Object(fields) = &mut value {
        fields.retain(|_, value| !value.is_null());
    }

    value
}
