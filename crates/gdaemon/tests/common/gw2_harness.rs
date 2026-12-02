use serde_json::Value;

#[derive(Default)]
pub struct HarnessOptions {}

pub struct GatewayHarness;

impl GatewayHarness {
    pub async fn start(_options: HarnessOptions) -> Self {
        Self
    }

    pub async fn get(&self, _path: &str) -> (u16, Value) {
        (0, Value::Null)
    }
}
