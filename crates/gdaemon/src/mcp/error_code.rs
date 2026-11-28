//! Python's error-code classifier for a tool call that raised
//! (src/gobby/mcp_proxy/services/argument_validation.py:202-248).

/// Whether `message` reads as an argument error, by Python's keyword list
/// (argument_validation.py:202-222).
pub(super) fn is_argument_error(message: &str) -> bool {
    const INDICATORS: [&str; 15] = [
        "parameter",
        "argument",
        "required",
        "missing",
        "invalid",
        "unknown",
        "expected",
        "type error",
        "validation",
        "schema",
        "property",
        "field",
        "400",
        "422",
        "-32602",
    ];
    let lower = message.to_lowercase();
    INDICATORS.iter().any(|indicator| lower.contains(indicator))
}

/// The error code Python's `classify_error` gives `message`, checked in its order
/// (argument_validation.py:225-248). Its `TimeoutError` branch has no counterpart here:
/// the caller answers a timeout on its own path.
pub(super) fn classify(message: &str) -> &'static str {
    let lower = message.to_lowercase();
    if lower.contains("server") {
        if lower.contains("not found") {
            return "SERVER_NOT_FOUND";
        }
        if lower.contains("not configured") {
            return "SERVER_NOT_CONFIGURED";
        }
    }
    if lower.contains("tool") && lower.contains("not found") {
        return "TOOL_NOT_FOUND";
    }
    if is_argument_error(message) {
        return "INVALID_ARGUMENTS";
    }
    const CONNECTION: [&str; 5] = ["connection", "timeout", "refused", "unreachable", "circuit"];
    if CONNECTION.iter().any(|indicator| lower.contains(indicator)) {
        return "CONNECTION_ERROR";
    }
    "EXECUTION_ERROR"
}

#[cfg(test)]
mod tests {
    use super::classify;

    #[test]
    fn each_python_keyword_gives_its_code() {
        // One row per keyword in argument_validation.py:202-248, upper-cased where
        // Python's lower() would matter, plus the order between branches.
        let rows = [
            ("a PARAMETER", "INVALID_ARGUMENTS"),
            ("an argument", "INVALID_ARGUMENTS"),
            ("is required", "INVALID_ARGUMENTS"),
            ("missing", "INVALID_ARGUMENTS"),
            ("invalid", "INVALID_ARGUMENTS"),
            ("unknown", "INVALID_ARGUMENTS"),
            ("expected", "INVALID_ARGUMENTS"),
            ("a Type Error", "INVALID_ARGUMENTS"),
            ("validation", "INVALID_ARGUMENTS"),
            ("schema", "INVALID_ARGUMENTS"),
            ("property", "INVALID_ARGUMENTS"),
            ("field", "INVALID_ARGUMENTS"),
            ("HTTP 400", "INVALID_ARGUMENTS"),
            ("HTTP 422", "INVALID_ARGUMENTS"),
            ("code -32602", "INVALID_ARGUMENTS"),
            ("Connection lost", "CONNECTION_ERROR"),
            ("TIMEOUT", "CONNECTION_ERROR"),
            ("refused", "CONNECTION_ERROR"),
            ("unreachable", "CONNECTION_ERROR"),
            ("circuit open", "CONNECTION_ERROR"),
            ("Server Not Found", "SERVER_NOT_FOUND"),
            ("server not configured", "SERVER_NOT_CONFIGURED"),
            ("server missing", "INVALID_ARGUMENTS"),
            ("Tool not found", "TOOL_NOT_FOUND"),
            ("server tool not found", "SERVER_NOT_FOUND"),
            ("tool missing", "INVALID_ARGUMENTS"),
            ("not found", "EXECUTION_ERROR"),
            ("type mismatch", "EXECUTION_ERROR"),
            ("", "EXECUTION_ERROR"),
        ];
        let observed: Vec<_> = rows
            .iter()
            .map(|(message, _)| (*message, classify(message)))
            .collect();
        assert_eq!(observed, rows);
    }
}
