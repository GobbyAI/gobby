use serde_json::Value;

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
        if let Some(event) = row.get("event") {
            return Some(Self::Direct {
                event,
                reason: row.get("reason")?,
            });
        }
        let payload = row.get("payload")?;
        Some(Self::Native {
            source: row.get("source")?,
            hook_type: row.get("hook_type")?,
            payload,
        })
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
        setup: Vec::new(),
        delivery: Delivery::project(row)?,
        script: row.get("collaborator_script")?,
        event_type: expect.get("event_type")?,
        response: expect.get("response")?,
        native_output: expect.get("native_output")?,
        trace: expect.get("collaborator_calls")?,
        raised: expect.get("raised"),
    })
}

pub fn rust_known_bad_expectation(_row: &Value) -> Option<&Value> {
    None
}
