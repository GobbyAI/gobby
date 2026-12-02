use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Deserialize, Serialize)]
pub struct CronJob {}

impl CronJob {
    pub fn to_brief(&self) -> Value {
        Value::Null
    }
}

#[derive(Deserialize, Serialize)]
pub struct CronRun {}

impl CronRun {
    pub fn to_brief(&self) -> Value {
        Value::Null
    }
}
