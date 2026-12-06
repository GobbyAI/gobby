//! Transparent command prefixes: env, utilities and assignments (`_normalization_env.py`).

pub(crate) const UNRESOLVED_DIRECTORY: &str = "$GOBBY_UNRESOLVED_DIRECTORY";

/// Unwrap `env`; the last chdir wins within one invocation.
pub(crate) fn env_command(_parts: &[String]) -> (Vec<String>, Vec<String>) {
    (Vec::new(), Vec::new())
}

/// Unwrap utility commands using their option and operand boundaries.
pub(crate) fn utility_command(_parts: &[String]) -> Vec<String> {
    Vec::new()
}

/// One transparent prefix: an assignment, a keyword, `command`/`builtin`, env or a utility.
pub(crate) fn prefix(_parts: &[String]) -> (Vec<String>, Vec<String>) {
    (Vec::new(), Vec::new())
}

pub(crate) fn strip_shell_wrappers(_parts: &[String]) -> Vec<String> {
    Vec::new()
}

/// Collect env cwd operands through every supported transparent prefix.
pub(crate) fn env_directory_operands(_parts: &[String]) -> Vec<String> {
    Vec::new()
}
