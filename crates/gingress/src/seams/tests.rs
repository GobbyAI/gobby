use serde_json::json;

use super::scripted::{Call, Script, ScriptError};
use super::{Operation, SessionsOperation, WebhooksOperation};

#[test]
fn scripted_seams_enforce_the_script() {
    let lookup = Call {
        operation: Operation::Sessions(SessionsOperation::Get),
        args: Some(json!({"session_id": "synthetic-1", "project_id": "synthetic-project"})),
    };
    let read_config = Call {
        operation: Operation::Webhooks(WebhooksOperation::ReadConfig),
        args: Some(json!({})),
    };
    let lookup_result = Ok(json!({"session_id": "synthetic-1"}));
    let config_result = Err("synthetic webhook outage");
    let steps = vec![
        (lookup.clone(), lookup_result.clone()),
        (read_config.clone(), config_result.clone()),
    ];
    let mut script = Script::new(steps.clone());

    assert_eq!(
        script.call(&lookup),
        Ok(lookup_result.clone()),
        "the first exact call must return its scripted value"
    );
    assert_eq!(script.call(&lookup), Err(ScriptError::MismatchedCall));
    assert_eq!(script.call(&read_config), Ok(config_result.clone()));
    assert_eq!(script.call(&read_config), Err(ScriptError::UnexpectedCall));
    assert_eq!(script.finish(), Ok(()));

    let mut script = Script::new(steps.clone());
    assert_eq!(script.call(&read_config), Err(ScriptError::MismatchedCall));
    let wrong_project = Call {
        args: Some(json!({"session_id": "synthetic-1", "project_id": "another-project"})),
        ..lookup.clone()
    };
    assert_eq!(
        script.call(&wrong_project),
        Err(ScriptError::MismatchedCall)
    );
    assert_eq!(script.call(&lookup), Ok(lookup_result));
    assert_eq!(script.finish(), Err(ScriptError::UnconsumedCalls));
    assert_eq!(
        Script::new(steps).finish(),
        Err(ScriptError::UnconsumedCalls)
    );
}
