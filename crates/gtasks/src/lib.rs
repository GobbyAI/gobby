//! Read-side contracts for the daemon's Tasks family.

use serde_json::Value;
use tokio_postgres::{Client, Error, Row};

pub mod refs;

pub fn task_projections(_row: &Row) -> Result<(Value, Value), Error> {
    Ok((Value::Null, Value::Null))
}

#[derive(Clone, Copy)]
pub enum TaskQueue {
    Ready,
    Blocked,
}

#[derive(Clone, Copy)]
pub enum DependencyDirection {
    Blockers,
    Blocking,
    Both,
}

pub async fn list_task_ids(
    _client: &Client,
    _project: &str,
    _parent: Option<&str>,
    _limit: usize,
    _offset: usize,
) -> Result<Vec<String>, Error> {
    Ok(Vec::new())
}

pub async fn queue_task_ids(
    _client: &Client,
    _project: &str,
    _queue: TaskQueue,
    _limit: usize,
    _offset: usize,
) -> Result<Vec<String>, Error> {
    Ok(Vec::new())
}

pub async fn dependency_tree(
    _client: &Client,
    _task_id: &str,
    _direction: DependencyDirection,
    _depth: usize,
) -> Result<Value, Error> {
    Ok(Value::Null)
}

pub async fn dependency_cycles(_client: &Client) -> Result<Vec<Vec<String>>, Error> {
    Ok(Vec::new())
}

pub async fn search_tasks(
    _client: &Client,
    _project: &str,
    _query: &str,
    _limit: usize,
    _min_score: f64,
) -> Result<Vec<(String, f64)>, Error> {
    Ok(Vec::new())
}

pub async fn list_cross_project_tasks(_client: &Client, _limit: i64) -> Value {
    Value::Null
}
