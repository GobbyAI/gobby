use std::task::{Context, Poll, Waker};

use gobby_core::route_family::BoxFut;

mod compaction;
mod health;
mod ordering;
mod project;
mod receipt;
mod rules;

fn ready<T>(mut future: BoxFut<'_, T>) -> T {
    match future
        .as_mut()
        .poll(&mut Context::from_waker(Waker::noop()))
    {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted dispatch unexpectedly pending"),
    }
}

fn manager_cases() -> serde_json::Value {
    serde_json::from_str(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/contracts/pipeline/hook1_manager_cases.json"
    )))
    .expect("shared Python manager witness")
}
