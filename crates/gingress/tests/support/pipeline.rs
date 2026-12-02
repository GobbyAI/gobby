use gobby_ingress::seams::{Collaborator, Operation};
use serde_json::Value;

#[path = "../../src/seams/scripted.rs"]
pub(crate) mod scripted;

use scripted::Call;

#[derive(Debug, PartialEq)]
pub enum Delivery<'a> {
    Native {
        source: &'a Value,
        hook_type: &'a Value,
        payload: &'a Value,
    },
    Direct {
        event: &'a Value,
        reason: &'a Value,
    },
}

impl<'a> Delivery<'a> {
    pub fn project(row: &'a Value) -> Option<Self> {
        match (row.get("payload"), row.get("event")) {
            (None, Some(event)) => Some(Self::Direct {
                event,
                reason: row.get("reason")?,
            }),
            (Some(payload), None) => Some(Self::Native {
                source: row.get("source")?,
                hook_type: row.get("hook_type")?,
                payload,
            }),
            _ => None,
        }
    }
}

pub struct Case<'a> {
    pub setup: Vec<Delivery<'a>>,
    pub delivery: Delivery<'a>,
    pub script: &'a Value,
    pub event_type: &'a Value,
    pub response: &'a Value,
    pub native_output: &'a Value,
    pub trace: &'a Value,
    pub raised: Option<&'a Value>,
}

pub fn project_case(row: &Value) -> Option<Case<'_>> {
    let expect = row.get("expect")?;
    Some(Case {
        setup: row
            .get("setup")?
            .as_array()?
            .iter()
            .map(Delivery::project)
            .collect::<Option<Vec<_>>>()?,
        delivery: Delivery::project(row)?,
        script: row.get("collaborator_script")?,
        event_type: expect.get("event_type")?,
        response: expect.get("response")?,
        native_output: expect.get("native_output")?,
        trace: expect.get("collaborator_calls")?,
        raised: expect.get("raised"),
    })
}

pub fn rust_known_bad_expectation(row: &Value) -> Option<&Value> {
    row.get("correct")
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum TraceOutcome {
    Ok,
    Failed,
}

/// Project observations only. A status in the recording is not a returned value.
pub(crate) fn recorded_step(row: &Value) -> Option<(Call, TraceOutcome)> {
    let collaborator = Collaborator::from_recorded_name(row.get("collaborator")?.as_str()?)?;
    let operation = Operation::from_recorded_call(collaborator, row.get("method")?.as_str()?)?;
    let outcome = match row.get("outcome")?.as_str()? {
        "ok" => TraceOutcome::Ok,
        "failed" => TraceOutcome::Failed,
        _ => return None,
    };
    Some((
        Call {
            operation,
            args: row.get("args").cloned(),
        },
        outcome,
    ))
}
