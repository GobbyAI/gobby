//! An operator calls a tool for a session, and a before-tool rule makes its own inline call.
//! Python runs that call with the operator's user and the decided session and project
//! (src/gobby/worker/mcp_policy.py:197-251, src/gobby/hooks/factory.py:451-474). The operator
//! never becomes the session: its agent identity is neither minted nor used.

use anyhow::{Result, anyhow};
use axum::http::Request;
use gobby_core::admission::{Admission, Caller, Confinement};
use gobby_core::mcp::ToolCaller;
use gobby_daemon::front_door::auth::KeyIdentity;
use gobby_daemon::front_door::internal_call::VerifiedCredential;
use gobby_daemon::mcp::authority::{AuthorityError, EffectAuthority};
use gobby_daemon::mcp::dispatch::{CallContext, CanonicalCall, PolicyOutcome};
use serde_json::{Map, json};

use super::{NATIVE_TOOL, RAN, SUCCEEDED, SeenLog, calling_rule, claude_hub, recorded_passes};
use crate::hook_execution::{HUB, OWNER, PROJECT, SESSION};
use crate::hooks_policy::{GATEWAY_TOOL, MCP_SERVER, session_variables};

/// Makes one gateway call for `SESSION` as `admitted`. With an `expected` caller the rule's
/// inline call must reach the tool as that caller; without one, `admitted` must yield no
/// authority and the rule's call must fail and block.
fn operator_inline_call(
    admitted: Caller,
    credential: VerifiedCredential,
    expected: Option<ToolCaller>,
) -> Result<()> {
    let hub = claude_hub()?;
    calling_rule(&hub, NATIVE_TOOL, json!({"note": "operator rule"}), true)?;
    let log = SeenLog::default();
    let (passes, _tools) = recorded_passes(&hub, &log)?;
    let mut parts = Request::new(()).into_parts().0;
    parts.extensions.insert(Admission::Admitted(admitted));
    parts.extensions.insert(credential);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    let authority = runtime.block_on(EffectAuthority::from_verified(&parts, &hub.pool));
    let mut caller = CallContext::new(SESSION, Some(PROJECT.to_owned()));
    if expected.is_some() {
        caller.effect_authority =
            Some(authority.map_err(|error| anyhow!("fixture authority: {error:?}"))?);
    } else {
        assert!(
            matches!(authority, Err(AuthorityError::NoOutboundForm)),
            "{authority:?}"
        );
    }
    let call = CanonicalCall {
        server: MCP_SERVER.to_owned(),
        tool: GATEWAY_TOOL.to_owned(),
        arguments: Map::new(),
    };

    let decided = runtime.block_on(passes.gateway.before(&caller, &call));

    let calls = log
        .lock()
        .map_err(|_| anyhow!("the call log is poisoned"))?
        .clone();
    let variables = session_variables(&hub)?;
    assert_eq!(variables.get(RAN), Some(&json!(true)), "the rule ran");
    let Some(expected) = expected else {
        assert!(matches!(decided, Ok(PolicyOutcome::Deny(_))), "{decided:?}");
        assert!(calls.is_empty(), "{calls:?}");
        assert_eq!(variables.get(SUCCEEDED), None);
        return Ok(());
    };
    assert!(matches!(decided, Ok(PolicyOutcome::Allow)), "{decided:?}");
    let [call] = calls.as_slice() else {
        return Err(anyhow!("one inline call, got {calls:?}"));
    };
    assert_eq!(call.tool, NATIVE_TOOL);
    assert_eq!(call.context.caller, Some(expected));
    assert_eq!(call.context.session_id.as_deref(), Some(SESSION));
    assert_eq!(call.context.project_id.as_deref(), Some(PROJECT));
    assert_eq!(
        call.arguments,
        json!({"note": "operator rule", "session_id": SESSION})
    );
    assert_eq!(variables.get(SUCCEEDED), Some(&json!(true)));
    Ok(())
}

/// FAIL at RED: the port names a caller only for the session's own agent.
#[test]
fn an_api_keys_inline_rule_call_keeps_its_user_authority() -> Result<()> {
    operator_inline_call(
        Caller::ApiKey {
            user_id: OWNER.to_owned(),
            machine_id: HUB.to_owned(),
            key_id: "fixture-key".to_owned(),
        },
        VerifiedCredential::ApiKey(KeyIdentity {
            user_id: OWNER.to_owned(),
            machine_id: HUB.to_owned(),
            key_id: "fixture-key".to_owned(),
        }),
        Some(ToolCaller::ApiKey {
            user_id: OWNER.to_owned(),
        }),
    )
}

/// FAIL at RED, as above.
#[test]
fn a_full_browsers_inline_rule_call_keeps_its_user_authority() -> Result<()> {
    operator_inline_call(
        Caller::Browser {
            user_id: OWNER.to_owned(),
        },
        VerifiedCredential::BrowserCookie("fixture-cookie".to_owned()),
        Some(ToolCaller::Browser {
            user_id: OWNER.to_owned(),
        }),
    )
}

/// PASS at RED: a guard for GREEN. A confined browser yields no authority, so nothing speaks
/// for its rule's call.
#[test]
fn a_confined_browser_has_no_operator_inline_authority() -> Result<()> {
    operator_inline_call(
        Caller::BrowserConfined(Confinement {
            user_id: OWNER.to_owned(),
            project_id: PROJECT.to_owned(),
            session_id: Some(SESSION.to_owned()),
            run_id: None,
            expires_at: i64::MAX,
        }),
        VerifiedCredential::BrowserConfinedCookie("fixture-confined-cookie".to_owned()),
        None,
    )
}
