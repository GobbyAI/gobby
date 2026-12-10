use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Mutex;

use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceUnavailable,
};
use gobby_core::route_family::BoxFut;

#[derive(Debug, PartialEq, Eq)]
pub enum BindingCall {
    Rebind(DefinitionBindingRequest),
    Rollback(PathBuf),
}

pub struct FixtureDefinitionWorkspaceBinding {
    replies: Mutex<VecDeque<Result<PathBuf, WorkspaceUnavailable>>>,
    calls: Mutex<Vec<BindingCall>>,
}

impl FixtureDefinitionWorkspaceBinding {
    pub fn new(replies: impl IntoIterator<Item = Result<PathBuf, WorkspaceUnavailable>>) -> Self {
        Self {
            replies: Mutex::new(replies.into_iter().collect()),
            calls: Mutex::new(Vec::new()),
        }
    }

    pub fn take_calls(&self) -> Vec<BindingCall> {
        std::mem::take(&mut *self.calls.lock().unwrap())
    }
}

impl DefinitionWorkspaceBinding for FixtureDefinitionWorkspaceBinding {
    type Receipt = PathBuf;

    fn rebind<'a>(
        &'a self,
        request: &'a DefinitionBindingRequest,
    ) -> BoxFut<'a, Result<Self::Receipt, WorkspaceUnavailable>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(BindingCall::Rebind(request.clone()));
            self.replies
                .lock()
                .unwrap()
                .pop_front()
                .expect("scripted reply")
        })
    }

    fn rollback(&self, receipt: Self::Receipt) -> BoxFut<'_, Result<(), WorkspaceUnavailable>> {
        Box::pin(async move {
            self.calls
                .lock()
                .unwrap()
                .push(BindingCall::Rollback(receipt));
            Ok(())
        })
    }
}
