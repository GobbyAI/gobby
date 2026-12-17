//! Typed public CLI errors for grant-gated dispatch.

use std::fmt;

use gobby_core::grant::GrantError;
use serde_json::json;

const BINARY_SET_RECOVERY: &str =
    "install a coherent ~/.gobby/bin binary set and restart the Gobby daemon";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliError {
    pub code: &'static str,
    pub message: String,
    pub recovery: Option<String>,
    pub exit_status: u8,
}

impl CliError {
    pub fn grant(error: GrantError) -> Self {
        Self {
            code: error.cli_code(),
            message: error.to_string(),
            recovery: grant_recovery(&error).map(str::to_string),
            exit_status: error.exit_status() as u8,
        }
    }

    pub fn project_required() -> Self {
        Self {
            code: "project_required",
            message: "project required".to_string(),
            recovery: None,
            exit_status: 2,
        }
    }

    pub const CHECKOUT_REQUIRED: &str = "checkout_required";
    pub const CHECKOUT_MISMATCH: &str = "checkout_mismatch";
    pub const PARENT_INDEX_REQUIRED: &str = "parent_index_required";

    /// `root` has no checkout registered on this machine, so gcode cannot
    /// write a primary index for it. `message` states why: no identity file,
    /// a retired standalone identity, or a project this machine never
    /// registered.
    pub fn checkout_required(
        root: &std::path::Path,
        project_id: Option<&str>,
        message: String,
    ) -> Self {
        let root = root.display();
        let project = project_id.unwrap_or("<project>");
        Self {
            code: Self::CHECKOUT_REQUIRED,
            message,
            recovery: Some(format!(
                "run `gobby init` in {root} to register this checkout on this machine, \
                 or `gobby projects rebind {project} {root}` for a project Gobby already knows"
            )),
            exit_status: 2,
        }
    }

    /// `overlay_root` cannot be indexed because its parent has no index on
    /// this machine and the caller's credential cannot write the parent's
    /// rows. The recovery names the parent checkout to index first.
    pub fn parent_index_required(
        parent_root: &std::path::Path,
        parent_project_id: &str,
        overlay_root: &std::path::Path,
    ) -> Self {
        let parent = parent_root.display();
        Self {
            code: Self::PARENT_INDEX_REQUIRED,
            message: format!(
                "overlay {} needs its parent {parent} ({parent_project_id}) indexed on this \
                 machine, and this credential cannot write the parent index",
                overlay_root.display()
            ),
            recovery: Some(format!(
                "run `gcode index` in the parent checkout {parent} with a credential that can \
                 write it, then retry the overlay index"
            )),
            exit_status: 2,
        }
    }

    /// This machine registers `project_id` under other root(s) than the one
    /// gcode computed; the primary index refuses to write until they agree.
    pub fn checkout_mismatch(
        project_id: &str,
        root: &std::path::Path,
        registered: &[String],
    ) -> Self {
        let root = root.display();
        Self {
            code: Self::CHECKOUT_MISMATCH,
            message: format!(
                "primary index root {root} is not the checkout registered for project \
                 {project_id} on this machine (registered: {})",
                registered.join(", ")
            ),
            recovery: Some(format!(
                "run `gobby projects rebind {project_id} {root}` to move this machine's \
                 checkout to the root gcode computed"
            )),
            exit_status: 2,
        }
    }

    pub const MANAGED_READ_UNANCHORED: &str = "managed_read_unanchored";

    /// A tool-chat read that cannot be served through the checkout directory it holds.
    pub fn managed_read_unanchored(reason: &str) -> Self {
        Self {
            code: Self::MANAGED_READ_UNANCHORED,
            message: format!("tool-chat read refused: {reason}"),
            recovery: Some(
                "run the read from the held checkout root, naming paths below it".to_string(),
            ),
            exit_status: 2,
        }
    }

    pub fn capability_unavailable(capability: &str) -> Self {
        Self {
            code: "capability_unavailable",
            message: format!("{capability} capability is unavailable"),
            recovery: None,
            exit_status: 2,
        }
    }

    pub fn invalid_path_scope(input: &str, project_root: Option<&std::path::Path>) -> Self {
        Self {
            code: "invalid_path_scope",
            message: format!("path `{input}` resolves outside the current project scope"),
            recovery: project_root.map(|root| {
                format!(
                    "rerun with `--project {}` to select that project",
                    root.display()
                )
            }),
            exit_status: 2,
        }
    }

    pub fn path_not_found(input: &str) -> Self {
        Self {
            code: "path_not_found",
            message: format!("path `{input}` does not exist in the current project checkout"),
            recovery: Some(
                "correct the path (bare paths start at the project root); list files with `gcode tree`"
                    .to_string(),
            ),
            exit_status: 2,
        }
    }

    pub(crate) fn json_payload(&self) -> serde_json::Value {
        match &self.recovery {
            Some(recovery) => json!({
                "error": self.code,
                "message": self.message,
                "recovery": recovery,
            }),
            None => json!({
                "error": self.code,
                "message": self.message,
            }),
        }
    }

    pub fn print(&self) -> anyhow::Result<()> {
        eprintln!("{}", serde_json::to_string(&self.json_payload())?);
        Ok(())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for CliError {}

impl From<GrantError> for CliError {
    fn from(error: GrantError) -> Self {
        Self::grant(error)
    }
}

fn grant_recovery(error: &GrantError) -> Option<&'static str> {
    match error {
        GrantError::PayloadSkew { .. } | GrantError::ApiContractMismatch { .. } => Some(
            "rebuild and reinstall the ~/.gobby/bin binaries (`gobby install`), or restart the Gobby daemon that matches them",
        ),
        GrantError::DaemonRequired => Some("start the Gobby daemon (`gobby start`)"),
        GrantError::Expired | GrantError::Revoked => Some(
            "re-run the command after the daemon reissues the grant; if it persists, restart the session",
        ),
        GrantError::ManagedCapabilityMissing => Some(
            "run gcode from the managed session that launched it; that session provides the token in its private GOBBY_MANAGED_EXECUTION_BOOTSTRAP envelope",
        ),
        GrantError::Unauthorized(code) => unauthorized_recovery(code),
        GrantError::SessionCredentialRefused(_) => Some(
            "run the command from the session that holds this grant; only that session's CLI holds its credential",
        ),
        GrantError::SchemaMismatch { .. } => Some(BINARY_SET_RECOVERY),
        GrantError::DeploymentMismatch | GrantError::ConfigRevisionMismatch => {
            Some("restart the Gobby daemon so grants match the installed schema and config")
        }
        GrantError::Timeout
        | GrantError::BootstrapConfig(_)
        | GrantError::Malformed(_)
        | GrantError::Io(_)
        | GrantError::RemoteEndpoint => None,
    }
}

fn unauthorized_recovery(code: &str) -> Option<&'static str> {
    match code {
        "missing_auth" | "invalid_token" | "session_invalid" => {
            Some("refresh the bootstrap API key with `gobby auth login`")
        }
        "key_resolver_unavailable" => Some(
            "the front door cannot validate API keys; check the hub connection and run `gobby auth login`",
        ),
        "capability_invalid" => Some(
            "the capability was signed with a rotated local API token; restart the session to receive a fresh one",
        ),
        "run_inactive" => {
            Some("the agent run that owns this capability is no longer live; start a new run")
        }
        "identity_mismatch" => Some(
            "run gcode with the session, project, and run identity its capability was issued for",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::CliError;
    use gobby_core::grant::GrantError;

    const SKEW_RECOVERY: &str = "rebuild and reinstall the ~/.gobby/bin binaries (`gobby install`), or restart the Gobby daemon that matches them";
    const DAEMON_RECOVERY: &str = "start the Gobby daemon (`gobby start`)";

    #[test]
    fn schema_mismatch_names_runtime_authorities_without_checkout() {
        let rendered = CliError::grant(GrantError::SchemaMismatch {
            grant_version: 436,
            binary_version: 437,
        });
        assert_eq!(
            rendered.message,
            "daemon-issued grant schema identity v436 does not match binary-embedded schema identity v437"
        );
        assert_eq!(
            rendered.recovery.as_deref(),
            Some("install a coherent ~/.gobby/bin binary set and restart the Gobby daemon")
        );
        assert!(!rendered.json_payload().to_string().contains("checkout"));
    }

    #[test]
    fn payload_skew_grant_error_includes_reinstall_recovery() {
        let rendered = CliError::grant(GrantError::PayloadSkew {
            detail: "unknown field `credential_generation`".to_string(),
        });
        assert_eq!(rendered.code, "payload_skew");
        assert_eq!(rendered.exit_status, 2);
        assert_eq!(rendered.recovery.as_deref(), Some(SKEW_RECOVERY));
        let value = rendered.json_payload();
        assert_eq!(value["error"], "payload_skew");
        assert_eq!(
            value["message"],
            "grant payload skew: unknown field `credential_generation`"
        );
        assert_eq!(value["recovery"], SKEW_RECOVERY);
    }

    #[test]
    fn daemon_required_grant_error_includes_start_daemon_recovery() {
        let rendered = CliError::grant(GrantError::DaemonRequired);
        assert_eq!(rendered.code, "daemon_required");
        assert_eq!(rendered.exit_status, 2);
        assert_eq!(rendered.recovery.as_deref(), Some(DAEMON_RECOVERY));
        let value = rendered.json_payload();
        assert_eq!(value["error"], "daemon_required");
        assert_eq!(value["message"], "daemon required");
        assert_eq!(value["recovery"], DAEMON_RECOVERY);
    }

    #[test]
    fn invalid_path_scope_serializes_dynamic_recovery() {
        let rendered = CliError::invalid_path_scope(
            "../other/src/lib.rs",
            Some(std::path::Path::new("/workspace/other")),
        );

        assert_eq!(rendered.code, "invalid_path_scope");
        assert_eq!(rendered.exit_status, 2);
        assert_eq!(
            rendered.recovery.as_deref(),
            Some("rerun with `--project /workspace/other` to select that project")
        );
        let value = rendered.json_payload();
        assert_eq!(value["error"], "invalid_path_scope");
        assert_eq!(
            value["message"],
            "path `../other/src/lib.rs` resolves outside the current project scope"
        );
        assert_eq!(
            value["recovery"],
            "rerun with `--project /workspace/other` to select that project"
        );
    }

    #[test]
    fn path_not_found_serializes_typed_recovery() {
        let rendered = CliError::path_not_found("web/src/missing.tsx");

        assert_eq!(rendered.exit_status, 2);
        let value = rendered.json_payload();
        assert_eq!(value["error"], "path_not_found");
        assert_eq!(
            value["message"],
            "path `web/src/missing.tsx` does not exist in the current project checkout"
        );
        assert_eq!(
            value["recovery"],
            "correct the path (bare paths start at the project root); list files with `gcode tree`"
        );
    }

    #[test]
    fn checkout_required_names_root_and_points_at_gobby_init() {
        let rendered = CliError::checkout_required(
            std::path::Path::new("/repo/main"),
            None,
            "no Gobby project is registered at /repo/main".to_string(),
        );

        assert_eq!(rendered.code, "checkout_required");
        assert_eq!(rendered.exit_status, 2);
        let payload = rendered.json_payload();
        assert_eq!(payload["error"], "checkout_required");
        assert_eq!(
            payload["message"],
            "no Gobby project is registered at /repo/main"
        );
        let recovery = payload["recovery"].as_str().expect("recovery string");
        assert!(
            recovery.contains("`gobby init` in /repo/main"),
            "{recovery}"
        );
        assert!(
            recovery.contains("gobby projects rebind <project> /repo/main"),
            "{recovery}"
        );
        assert!(!recovery.contains("gcode init"), "{recovery}");
    }

    #[test]
    fn checkout_mismatch_lists_registered_roots_and_rebind_command() {
        let rendered = CliError::checkout_mismatch(
            "0f1f5df6-7f37-4a7f-9115-5b473f22934e",
            std::path::Path::new("/repo/moved"),
            &["/repo/main".to_string()],
        );

        assert_eq!(rendered.code, "checkout_mismatch");
        assert!(
            rendered.message.contains("primary index root /repo/moved"),
            "{}",
            rendered.message
        );
        assert!(
            rendered.message.contains("(registered: /repo/main)"),
            "{}",
            rendered.message
        );
        assert_eq!(
            rendered.recovery.as_deref(),
            Some(
                "run `gobby projects rebind 0f1f5df6-7f37-4a7f-9115-5b473f22934e /repo/moved` \
                 to move this machine's checkout to the root gcode computed"
            )
        );
    }

    #[test]
    fn malformed_grant_error_omits_recovery_key() {
        let rendered = CliError::grant(GrantError::Malformed("bad json".to_string()));
        assert_eq!(rendered.code, "malformed");
        assert_eq!(rendered.recovery, None);
        let value = rendered.json_payload();
        assert_eq!(value["error"], "malformed");
        assert_eq!(value["message"], "malformed grant: bad json");
        assert!(
            value.get("recovery").is_none(),
            "recovery must be omitted when no directive exists: {value}"
        );
    }

    #[test]
    fn unauthorized_grant_error_names_daemon_code_and_recovery() {
        let rendered = CliError::grant(GrantError::Unauthorized("run_inactive".to_string()));
        assert_eq!(rendered.code, "unauthorized");
        assert_eq!(rendered.exit_status, 2);
        let value = rendered.json_payload();
        assert_eq!(
            value["message"],
            "daemon rejected the credential: run_inactive"
        );
        assert_eq!(
            value["recovery"],
            "the agent run that owns this capability is no longer live; start a new run"
        );

        let unmapped = CliError::grant(GrantError::Unauthorized("route_not_permitted".into()));
        assert_eq!(unmapped.recovery, None);
    }

    #[test]
    fn managed_capability_missing_points_at_the_launching_session() {
        let rendered = CliError::grant(GrantError::ManagedCapabilityMissing);
        assert_eq!(rendered.code, "managed_capability_missing");
        assert_eq!(rendered.exit_status, 2);
        assert_eq!(
            rendered.recovery.as_deref(),
            Some(
                "run gcode from the managed session that launched it; that session provides the token in its private GOBBY_MANAGED_EXECUTION_BOOTSTRAP envelope"
            )
        );
    }
}
