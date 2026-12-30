use super::{api_key_format, verified_body};
use serde_json::json;
use uuid::Uuid;

#[test]
fn enroll_refuses_unverified_reply() {
    let key_id = Uuid::new_v4();
    let machine = Uuid::new_v4();
    let key = api_key_format::generate();
    let body = json!({
        "key_id": key_id, "user_id": Uuid::new_v4(), "machine_id": machine,
        "key": key, "hint": api_key_format::hint(&key),
    });
    assert!(verified_body(&body, machine, None).is_ok());
    let Err(stale) = verified_body(&body, machine, Some(key_id)) else {
        panic!("accepted the prior key id");
    };
    assert!(stale.to_string().contains(&key_id.to_string()));
    for (field, wrong) in [
        ("key", json!("invalid")),
        ("user_id", json!("invalid")),
        ("machine_id", json!(Uuid::new_v4())),
        ("hint", json!("bad")),
    ] {
        let mut changed = body.clone();
        changed[field] = wrong;
        let Err(error) = verified_body(&changed, machine, None) else {
            panic!("accepted an invalid {field}");
        };
        assert!(error.to_string().contains(&key_id.to_string()), "{field}");
    }
}
