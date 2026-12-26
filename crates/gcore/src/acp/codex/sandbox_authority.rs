use serde_json::Value;

/// Effective app-server sandbox authority for a checked Codex thread.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CodexSandboxAuthority {
    ReadOnly,
    WorkspaceWrite {
        exclude_slash_tmp: bool,
        exclude_tmpdir_env_var: bool,
    },
    DangerFullAccess,
}

impl CodexSandboxAuthority {
    /// Parse the policy shape shared by thread replies and settings notifications.
    pub fn from_policy(policy: &Value) -> Option<Self> {
        Self::parse(policy).ok()
    }

    pub(super) fn parse(policy: &Value) -> Result<Self, &'static str> {
        let kind = policy["type"].as_str();
        if !matches!(
            kind,
            Some("readOnly" | "workspaceWrite" | "dangerFullAccess")
        ) {
            return Err("sandbox.type");
        }
        if policy
            .get("networkAccess")
            .is_some_and(|value| value.as_bool() != Some(false) || kind == Some("dangerFullAccess"))
        {
            return Err("sandbox.networkAccess");
        }
        if policy.get("writableRoots").is_some_and(|roots| {
            kind != Some("workspaceWrite") || !roots.as_array().is_some_and(Vec::is_empty)
        }) {
            return Err("sandbox.writableRoots");
        }
        let exclusion = |field| {
            policy.get(field).map_or(Ok(false), |flag| {
                flag.as_bool()
                    .filter(|_| kind == Some("workspaceWrite"))
                    .ok_or("sandbox")
            })
        };
        let exclude_slash_tmp = exclusion("excludeSlashTmp")?;
        let exclude_tmpdir_env_var = exclusion("excludeTmpdirEnvVar")?;
        match kind {
            Some("readOnly") => Ok(Self::ReadOnly),
            Some("workspaceWrite") => Ok(Self::WorkspaceWrite {
                exclude_slash_tmp,
                exclude_tmpdir_env_var,
            }),
            Some("dangerFullAccess") => Ok(Self::DangerFullAccess),
            _ => Err("sandbox.type"),
        }
    }

    /// Whether this policy adds no authority to a previously observed policy.
    pub fn is_at_most(self, previous: Self) -> bool {
        self == self.intersection(previous)
    }

    /// Authority common to both verified policy snapshots.
    pub fn intersection(self, other: Self) -> Self {
        match (self, other) {
            (Self::ReadOnly, _) | (_, Self::ReadOnly) => Self::ReadOnly,
            (Self::DangerFullAccess, sandbox) | (sandbox, Self::DangerFullAccess) => sandbox,
            (
                Self::WorkspaceWrite {
                    exclude_slash_tmp: left_slash,
                    exclude_tmpdir_env_var: left_env,
                },
                Self::WorkspaceWrite {
                    exclude_slash_tmp: right_slash,
                    exclude_tmpdir_env_var: right_env,
                },
            ) => Self::WorkspaceWrite {
                exclude_slash_tmp: left_slash || right_slash,
                exclude_tmpdir_env_var: left_env || right_env,
            },
        }
    }
}
