use std::sync::Mutex;

use super::*;
use crate::sessions::cli_claim::{ClaimRefusal, StartupPin};

const THREAD: &str = "fixture-thread";

#[derive(Default)]
struct Port {
    observed: Mutex<Vec<(u32, Option<StartupPin>, bool)>>,
}

impl CredentialSettlement for Port {
    fn settle_worker<'a>(
        &'a self,
        external_id: &'a str,
        _owner: &'a VerifiedSocketPeer,
    ) -> BoxFut<'a, anyhow::Result<Option<SessionCredential>>> {
        Box::pin(async move {
            assert_eq!(external_id, THREAD);
            Ok(Some(SessionCredential {
                token: "fixture-token".into(),
                session_id: "fixture-session".into(),
                project_id: "fixture-project".into(),
                provider_session_id: external_id.into(),
            }))
        })
    }

    fn settle_cli<'a>(
        &'a self,
        source: &'a str,
        external_id: &'a str,
        owner: &'a ProvenCli,
        start: bool,
    ) -> BoxFut<'a, anyhow::Result<Option<SessionCredential>>> {
        Box::pin(async move {
            assert_eq!(source, "codex");
            assert_eq!(external_id, THREAD);
            self.observed.lock().expect("fixture lock").push((
                owner.cli_pid(),
                owner.displaced(),
                start,
            ));
            Ok(Some(SessionCredential {
                token: "fixture-token".into(),
                session_id: "fixture-session".into(),
                project_id: "fixture-project".into(),
                provider_session_id: external_id.into(),
            }))
        })
    }
}

#[test]
fn credential_hook_classification_uses_provider_registry() {
    assert!(is_session_start_hook("claude", "session-start"));
    assert!(is_session_start_hook("codex", "SessionStart"));
    assert!(is_session_end_hook("codex", "SessionEnd"));
    assert!(!is_session_end_hook("codex", "Stop"));
    assert!(!is_session_start_hook("unknown", "SessionStart"));
}

#[test]
fn credential_settlement_passes_only_proven_cli_to_the_owner() -> anyhow::Result<()> {
    let port = Port::default();
    let displaced = StartupPin {
        cli_pid: 41,
        cli_create_time: 1.5,
    };
    let proven = ClaimDecision::Proven(ProvenCli::for_test(42, 2.5, Some(displaced)));
    tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(async {
            for claim in [
                ClaimDecision::Unproven,
                ClaimDecision::Refused(ClaimRefusal::ClaimantMismatch),
            ] {
                assert!(
                    settle_claim(&port, "codex", "SessionStart", THREAD, &claim)
                        .await?
                        .is_none()
                );
            }
            let start = settle_claim(&port, "codex", "SessionStart", THREAD, &proven).await?;
            assert!(start.is_some(), "a proven start is settled by the owner");
            assert!(
                settle_claim(&port, "codex", "PreToolUse", THREAD, &proven)
                    .await?
                    .is_some()
            );
            assert_eq!(
                *port.observed.lock().expect("fixture lock"),
                vec![(42, Some(displaced), true), (42, Some(displaced), false),]
            );
            Ok(())
        })
}

#[test]
fn credential_settlement_passes_only_shared_worker_to_worker_owner() -> anyhow::Result<()> {
    use gobby_core::admission::{PeerClaimant, ProcessStart};

    let port = Port::default();
    let start = ProcessStart::from_unix_micros(1_000_000);
    let unclaimed = VerifiedSocketPeer::new(42, start, None);
    let worker = VerifiedSocketPeer::new(
        42,
        start,
        Some(PeerClaimant::SharedHost {
            parent_pid: 41,
            start,
        }),
    );
    tokio::runtime::Builder::new_current_thread()
        .build()?
        .block_on(async {
            assert!(
                settle_shared_host(&port, THREAD, &unclaimed)
                    .await?
                    .is_none()
            );
            assert!(
                settle_shared_host(&port, THREAD, &worker).await?.is_some(),
                "a proven worker reaches the worker owner"
            );
            Ok(())
        })
}
