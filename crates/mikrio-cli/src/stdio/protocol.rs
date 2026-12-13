//! Reserve the request ID before validating a command. The fixture owns all
//! scenario semantics, verification and resumable cleanup.

use mikrio::testing::{EventFilter, Rule, S3Test, S3TestCleanup, S3TestErrorCode, Scenario};
use serde_json::{Map, Value};

use super::reply::Reply;

#[derive(Default)]
pub(super) struct Session {
    last_id: u64,
    owner: Owner,
}

#[derive(Default)]
enum Owner {
    #[default]
    New,
    Fixture(S3Test),
    Rollback(S3TestCleanup, S3TestErrorCode),
}

impl Session {
    pub(super) async fn execute(&mut self, id: u64, request: &Value) -> Reply {
        if id <= self.last_id {
            return Reply::invalid();
        }

        self.last_id = id;

        match request["schemaVersion"].as_u64() {
            Some(1) => {}
            Some(_) => return Reply::error("UnsupportedVersion"),
            None => return Reply::invalid(),
        }

        let Some(fields) = request.as_object() else {
            return Reply::invalid();
        };

        if fields
            .keys()
            .any(|key| !matches!(key.as_str(), "schemaVersion" | "id" | "op" | "args"))
        {
            return Reply::invalid();
        }

        let empty = Map::new();

        let args = match request.get("args") {
            Some(Value::Object(args)) => args,
            None => &empty,
            _ => return Reply::invalid(),
        };

        match request["op"].as_str() {
            Some("open") if args.len() == 1 && args.contains_key("scenario") => {
                if !matches!(self.owner, Owner::New) {
                    return Reply::invalid_state();
                }

                self.open(&args["scenario"]).await
            }
            Some("arm") if args.len() == 1 && args.contains_key("rule") => {
                let Owner::Fixture(fixture) = &self.owner else {
                    return Reply::invalid_state();
                };

                let rule = match Rule::from_value(&args["rule"]) {
                    Ok(rule) => rule,
                    Err(error) => return Reply::failure(&error, None),
                };

                let id = rule.id().to_owned();

                match fixture.arm(rule) {
                    Ok(()) => Reply::armed(&id),
                    Err(error) => Reply::failure(&error, None),
                }
            }
            Some("close") if args.is_empty() => self.close().await,
            Some("events") => {
                let Some(filter) = filter(args) else {
                    return Reply::invalid();
                };

                let Owner::Fixture(fixture) = &self.owner else {
                    return Reply::invalid_state();
                };

                match fixture.events(&filter) {
                    Ok(page) => Reply::events(&page),
                    Err(error) => Reply::failure(&error, None),
                }
            }
            Some("verify") if args.is_empty() => {
                let Owner::Fixture(fixture) = &self.owner else {
                    return Reply::invalid_state();
                };

                Reply::verification(fixture.verify(), false)
            }
            _ => Reply::invalid(),
        }
    }

    async fn open(&mut self, value: &Value) -> Reply {
        let scenario = match Scenario::from_value(value) {
            Ok(scenario) => scenario,
            Err(error) => return Reply::failure(&error, None),
        };

        match S3Test::builder().scenario(scenario).start().await {
            Ok(fixture) => {
                let reply = Reply::connection(&fixture);
                self.owner = Owner::Fixture(fixture);
                reply
            }
            Err(error) => {
                let Some((cleanup, setup)) = error.cleanup().zip(error.open_error()) else {
                    return Reply::failure(&error, None);
                };

                self.owner = Owner::Rollback(cleanup.clone(), setup);
                Reply::failure(&error, Some(setup))
            }
        }
    }

    async fn close(&self) -> Reply {
        match &self.owner {
            Owner::New => Reply::invalid_state(),
            Owner::Fixture(fixture) => Reply::verification(fixture.close().await, true),
            Owner::Rollback(cleanup, setup) => match cleanup.close().await {
                Ok(()) => Reply::setup_failed(*setup),
                Err(error) => Reply::failure(&error, Some(*setup)),
            },
        }
    }

    pub(super) async fn shutdown(&self) {
        if !matches!(self.owner, Owner::New) {
            self.close().await.report_failure();
        }
    }
}

fn filter(args: &Map<String, Value>) -> Option<EventFilter> {
    let mut filter = EventFilter::default();

    for (name, value) in args {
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
