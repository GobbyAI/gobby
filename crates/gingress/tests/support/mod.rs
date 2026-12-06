use serde_json::Value;

pub fn fixture() -> Value {
    serde_json::from_str(include_str!("../fixtures/context_delivery.json"))
        .expect("Python adapter fixture is valid JSON")
}
