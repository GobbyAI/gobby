use std::{
    future::Future,
    pin::Pin,
    task::{Context, Poll, Waker},
};

use gobby_core::route_family::BoxFut;
use gobby_workflows::event::{HookEvent, HookEventType, SessionSource};
use time::OffsetDateTime;

use super::lookup::BindingRow;

pub(super) const HUB: &str = "40000000-0000-4000-8000-000000000001";
pub(super) const OTHER: &str = "40000000-0000-4000-8000-000000000002";
pub(super) const SESSION: &str = "40000000-0000-4000-8000-000000000003";
pub(super) const PROJECT: &str = "40000000-0000-4000-8000-000000000004";
pub(super) const EXTERNAL: &str = "cli-thread";

pub(super) fn event(event_type: HookEventType, source: SessionSource) -> HookEvent {
    HookEvent {
        event_type,
        source,
        session_id: EXTERNAL.into(),
        timestamp: OffsetDateTime::UNIX_EPOCH,
        data: Default::default(),
        machine_id: Some(OTHER.into()),
        cwd: None,
        user_id: None,
        project_id: None,
        task_id: None,
        workflow_id: None,
        metadata: Default::default(),
        lifecycle: Default::default(),
    }
}

pub(super) fn row(machine: &str) -> BindingRow {
    BindingRow {
        id: SESSION.into(),
        machine_id: Some(machine.into()),
        project_id: PROJECT.into(),
        source: "codex".into(),
        external_id: EXTERNAL.into(),
        session_type: "terminal".into(),
        terminal_context: None,
    }
}

pub(super) fn poll_once<F: Future + ?Sized>(future: Pin<&mut F>) -> Poll<F::Output> {
    future.poll(&mut Context::from_waker(Waker::noop()))
}

pub(super) fn ready<T>(mut future: BoxFut<'_, T>) -> T {
    match poll_once(future.as_mut()) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted owner call unexpectedly pending"),
    }
}
