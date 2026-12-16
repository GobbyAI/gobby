use std::collections::{HashMap, HashSet};
use std::future::{Future, ready};
use std::task::{Context, Poll, Waker};

use chrono::{DateTime, Local, NaiveDate, NaiveDateTime, TimeZone};
use serde_json::Value as Json;

use crate::condition::helpers::posix_glob::full_match;
use crate::condition::value::{Value, ValueError, truthy};
use crate::condition::{
    Args, Condition, ConditionError, FunctionSet, HelperError, HelperFuture, Scope,
};

pub(super) struct ClosureScope {
    roots: HashMap<String, Value>,
    active: Vec<Json>,
    missing_key: Option<String>,
}

fn helper(name: &str) -> bool {
    matches!(
        name,
        "latest_attestation"
            | "any"
            | "all"
            | "len"
            | "str"
            | "int"
            | "bool"
            | "paths_match"
            | "holds_capability"
            | "timestamp"
    )
}

impl ClosureScope {
    pub(super) fn from_snapshot(mut snapshot: Json, records: &[Json]) -> Result<Self, ValueError> {
        let superseded: HashSet<_> = records
            .iter()
            .filter_map(|row| row["supersedes_id"].as_str())
            .collect();
        let mut active: Vec<_> = records
            .iter()
            .filter(|row| row["id"].as_str().is_none_or(|id| !superseded.contains(id)))
            .cloned()
            .collect();
        active.sort_by_key(|row| row["sequence"].as_i64());
        snapshot["all_attestations"] = Json::Array(records.to_vec());
        snapshot["attestations"] = Json::Array(active.clone());
        let roots = snapshot
            .as_object()
            .into_iter()
            .flatten()
            .map(|(key, value)| Ok((key.clone(), Value::from_json(value)?)))
            .collect::<Result<_, ValueError>>()?;
        Ok(Self {
            roots,
            active,
            missing_key: None,
        })
    }

    pub(super) fn matches(&mut self, expression: Option<&str>) -> Result<bool, String> {
        let Some(source) = expression else {
            return Ok(true);
        };
        self.missing_key = None;
        let condition = Condition::prepare(source, &FunctionSet::exact(helper)).map_err(
            |error| match error {
                ConditionError::Deterministic(error) => {
                    format!("Invalid expression: {}", error.reason)
                }
                _ => "Invalid expression: closure evaluation unavailable".into(),
            },
        )?;
        let result = {
            // This scope supplies only in-memory helpers. A pending evaluation is a policy error.
            let mut evaluation = std::pin::pin!(condition.evaluate(self));
            evaluation
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
        };
        match result {
            Poll::Ready(Ok(value)) => Ok(truthy(&value)),
            Poll::Ready(Err(ConditionError::Deterministic(error))) => {
                Err(match self.missing_key.take() {
                    Some(key) => format!("Invalid expression: Subscript access failed: {key}"),
                    None => format!("Invalid expression: {}", error.reason),
                })
            }
            Poll::Pending | Poll::Ready(Err(_)) => {
                Err("Invalid expression: closure evaluation unavailable".into())
            }
        }
    }

    fn call_helper(&self, name: &str, args: Args) -> Result<Value, HelperError> {
        match name {
            "latest_attestation" => {
                let [kind] = bind(args, ["kind"])?;
                let kind = text(&kind)?;
                let record = self.active.iter().rev().find(|row| row["kind"] == kind);
                Value::from_json(record.unwrap_or(&Json::Object(Default::default())))
                    .map_err(|_| HelperError::Exception)
            }
            "paths_match" => {
                let [paths, patterns] = bind(args, ["paths", "patterns"])?;
                let paths = strings(&paths)?;
                let patterns = strings(&patterns)?;
                Ok(Value::Bool(paths.iter().any(|&path| {
                    patterns.iter().any(|&pattern| {
                        let prefix = pattern.trim_end_matches('/');
                        path == prefix
                            || path
                                .strip_prefix(prefix)
                                .is_some_and(|rest| rest.starts_with('/'))
                            || full_match(path, pattern)
                    })
                })))
            }
            "holds_capability" => {
                let [held, required] = bind(args, ["capabilities", "capability"])?;
                let held = strings(&held)?
                    .into_iter()
                    .map(str::to_owned)
                    .collect::<Vec<_>>();
                Ok(Value::Bool(gobby_core::capabilities::holds_capability(
                    &held,
                    text(&required)?,
                )))
            }
            "timestamp" => {
                let [value] = bind(args, ["value"])?;
                timestamp(text(&value)?)
                    .map(Value::Float)
                    .ok_or(HelperError::Exception)
            }
            _ => Err(HelperError::Exception),
        }
    }
}

impl Scope for ClosureScope {
    fn variable(&self, name: &str) -> Option<Value> {
        self.roots.get(name).cloned()
    }

    fn has_function(&self, name: &str) -> bool {
        helper(name)
    }

    fn call<'a>(&'a mut self, name: &'a str, args: Args) -> HelperFuture<'a> {
        Box::pin(ready(self.call_helper(name, args)))
    }

    fn missing_subscript_key(&mut self, key: &Value) {
        self.missing_key = Some(match key {
            Value::Str(key) => gobby_runtime::pystr::repr(key),
            key => key.to_json().to_string(),
        });
    }
}

fn bind<const N: usize>(args: Args, params: [&str; N]) -> Result<[Value; N], HelperError> {
    let mut values: [Option<Value>; N] = std::array::from_fn(|_| None);
    if args.positional.len() > N {
        return Err(HelperError::Exception);
    }
    for (slot, arg) in values.iter_mut().zip(args.positional) {
        *slot = Some(arg);
    }
    for (key, value) in args.keywords {
        let index = params
            .iter()
            .position(|name| *name == key.as_ref())
            .ok_or(HelperError::Exception)?;
        if values[index].replace(value).is_some() {
            return Err(HelperError::Exception);
        }
    }
    values
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .and_then(|values| values.try_into().ok())
        .ok_or(HelperError::Exception)
}

fn text(value: &Value) -> Result<&str, HelperError> {
    match value {
        Value::Str(text) => Ok(text),
        _ => Err(HelperError::Exception),
    }
}

fn strings(value: &Value) -> Result<Vec<&str>, HelperError> {
    match value {
        Value::List(items) | Value::Tuple(items) => items.iter().map(text).collect(),
        _ => Err(HelperError::Exception),
    }
}

fn timestamp(text: &str) -> Option<f64> {
    let date = DateTime::parse_from_rfc3339(text)
        .map(|date| date.to_utc())
        .ok()
        .or_else(|| {
            let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
                .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
                .ok()
                .or_else(|| {
                    NaiveDate::parse_from_str(text, "%Y-%m-%d")
                        .ok()?
                        .and_hms_opt(0, 0, 0)
                })?;
            // Python's datetime.timestamp interprets a timezone-free ISO input locally.
            Local
                .from_local_datetime(&naive)
                .earliest()
                .map(|date| date.to_utc())
        })?;
    Some(date.timestamp() as f64 + f64::from(date.timestamp_subsec_micros()) / 1_000_000.0)
}
