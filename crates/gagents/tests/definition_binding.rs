mod support;

use std::future::Future;
use std::pin::pin;
use std::task::{Context, Poll, Waker};
use std::time::{SystemTime, UNIX_EPOCH};

use gobby_agents::CHECKOUTS;
use gobby_agents::workspaces::definition_binding::{
    DefinitionBindingRequest, DefinitionWorkspaceBinding, WorkspaceUnavailable,
};
use gobby_core::bootstrap::RouteBackend;
use gobby_core::route_family::RouteFamily;
use gobby_templates::{AgentDefinitionIdentity, AgentDefinitionPin, AgentRegistryRevision};
use support::definition_binding::{BindingCall, FixtureDefinitionWorkspaceBinding};

fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(value) => value,
        Poll::Pending => panic!("scripted binding must resolve immediately"),
    }
}

#[test]
fn dormant_definition_binding_has_no_effect() {
    let root = std::env::temp_dir().join(format!(
        "gobby-dormant-binding-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let workspace = root.join("synthetic-definition");
    assert!(!root.exists());
    let refusal = WorkspaceUnavailable {
        reason: "Agent workspace paths must not be symbolic links".into(),
    };
    let binding =
        FixtureDefinitionWorkspaceBinding::new([Ok(workspace.clone()), Err(refusal.clone())]);
    let request = DefinitionBindingRequest {
        session_id: "synthetic-session".into(),
        project_id: "synthetic-project".into(),
        definition: Some(AgentDefinitionPin {
            identity: AgentDefinitionIdentity {
                id: "synthetic-definition-id".into(),
                name: "synthetic-definition".into(),
                project_id: Some("synthetic-project".into()),
                step_workflow_id: None,
            },
            revision: AgentRegistryRevision {
                agents: 1,
                agent_step_workflows: 2,
            },
            definition_hash: "synthetic-hash".into(),
        }),
        persistent: true,
    };
    let receipt = ready(binding.rebind(&request)).unwrap();
    assert_eq!(receipt, workspace);
    ready(binding.rollback(receipt)).unwrap();

    let unresolved = DefinitionBindingRequest {
        definition: None,
        persistent: false,
        ..request.clone()
    };
    assert_eq!(ready(binding.rebind(&unresolved)), Err(refusal));
    assert_eq!(
        binding.take_calls(),
        vec![
            BindingCall::Rebind(request),
            BindingCall::Rollback(workspace),
            BindingCall::Rebind(unresolved),
        ]
    );

    assert!(RouteFamily::<()>::prefixes(&CHECKOUTS).is_empty());
    assert!(RouteFamily::<()>::route_claims(&CHECKOUTS).is_empty());
    assert_eq!(
        RouteFamily::<()>::default_backend(&CHECKOUTS),
        RouteBackend::Proxy
    );
    assert!(!root.exists());
}
