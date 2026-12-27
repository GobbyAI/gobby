use std::sync::{Arc, Mutex};

use gobby_core::acp::SessionId;
use gobby_core::acp::codex::{CodexNotificationObserver, CodexSandboxAuthority};
use serde_json::Value;
use tokio::sync::watch;

/// The app-server reader updates this before delivering any later request.
pub(super) struct Authority {
    cwd: String,
    verified: Mutex<Verified>,
    revoked: watch::Sender<bool>,
}

struct Verified {
    thread: Option<SessionId>,
    sandbox: CodexSandboxAuthority,
}

impl Authority {
    pub(super) fn new(
        cwd: String,
        resume: Option<SessionId>,
        sandbox: CodexSandboxAuthority,
    ) -> Arc<Self> {
        Arc::new(Self {
            cwd,
            verified: Mutex::new(Verified {
                thread: resume,
                sandbox,
            }),
            revoked: watch::channel(false).0,
        })
    }

    pub(super) fn observer(self: &Arc<Self>) -> CodexNotificationObserver {
        let authority = self.clone();
        Arc::new(move |notice| authority.observe(notice))
    }

    pub(super) fn bind(&self, thread: SessionId, sandbox: CodexSandboxAuthority) -> bool {
        let mut verified = self.verified.lock().unwrap_or_else(|e| e.into_inner());
        verified.thread = Some(thread);
        // A settings notice can race the reply. Keep the stricter limits from both.
        verified.sandbox = verified.sandbox.intersection(sandbox);
        self.valid()
    }

    pub(super) fn valid(&self) -> bool {
        !*self.revoked.borrow()
    }

    pub(super) fn revocations(&self) -> watch::Receiver<bool> {
        self.revoked.subscribe()
    }

    fn observe(&self, params: &Value) {
        let thread = params["threadId"].as_str().filter(|id| !id.is_empty());
        let mut verified = self.verified.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(thread), Some(expected)) = (thread, &verified.thread)
            && thread != expected.0
        {
            return;
        }
        let settings = &params["threadSettings"];
        if thread.is_some()
            && settings["cwd"].as_str() == Some(self.cwd.as_str())
            && settings["approvalPolicy"].as_str() == Some("on-request")
            && settings["approvalsReviewer"].as_str() == Some("user")
            && let Some(sandbox) = CodexSandboxAuthority::from_policy(&settings["sandboxPolicy"])
            && sandbox.is_at_most(verified.sandbox)
        {
            verified.sandbox = sandbox;
        } else {
            self.revoked.send_replace(true);
        }
    }
}
