//! Shared degradation vocabulary boundary.
//!
//! Degradation types describe partial availability without forcing every
//! command to treat configured-service outages or explicitly degraded paths as
//! fatal. Detailed contracts live here so lightweight consumers can share the
//! same vocabulary.

use serde::{Deserialize, Serialize};

/// Service availability state, returned alongside results from adapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceState {
    /// Service is connected and responding.
    Available,
    /// Service is not configured because no config was found from any source.
    NotConfigured,
    /// Service is configured but could not be reached.
    Unreachable {
        /// Adapter-provided diagnostic message for the failed connection.
        message: String,
    },
}

impl ServiceState {
    /// Returns true when the backing service is connected and responding.
    pub fn is_available(&self) -> bool {
        matches!(self, Self::Available)
    }
}

/// Setup validation issue with actionable guidance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SetupIssue {
    /// Name of the missing, invalid, or degraded resource.
    pub object_name: String,
    /// Store or service that owns the resource.
    pub store: String,
    /// Structured remediation guidance for callers to render.
    pub guidance: Guidance,
}

/// Structured guidance text for setup issues.
///
/// Callers render these fields; `gobby-core` does not format CLI output.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Guidance {
    /// What is missing or wrong.
    pub problem: String,
    /// What the user should do.
    pub action: String,
    /// Optional command suggestion.
    pub command_hint: Option<String>,
}

/// Fatal errors that prevent a command from completing.
#[derive(Debug, Serialize, Deserialize, thiserror::Error)]
pub enum CoreError {
    /// Configuration was present but invalid for the requested operation.
    #[error("invalid configuration: {0}")]
    InvalidConfig(String),
    /// Two reachable hub DSNs point at different PostgreSQL clusters or databases.
    #[error(
        "conflicting Gobby PostgreSQL hubs: existing recorded hub identifies {existing_identity}; daemon hub identifies {daemon_identity}"
    )]
    HubConflict {
        /// DSN from the existing standalone/subset configuration.
        #[serde(serialize_with = "serialize_redacted_database_url")]
        existing_database_url: String,
        /// Cluster/database identity observed for the existing DSN.
        existing_identity: String,
        /// DSN reported by the daemon bootstrap/broker.
        #[serde(serialize_with = "serialize_redacted_database_url")]
        daemon_database_url: String,
        /// Cluster/database identity observed for the daemon DSN.
        daemon_identity: String,
    },
    /// A service required by this command could not be used.
    #[error("required service unavailable: {service} — {message}")]
    RequiredServiceUnavailable {
        /// Required service name.
        service: String,
        /// Diagnostic message explaining the unavailability.
        message: String,
    },
    /// A write operation failed after validation began.
    #[error("write failed: {0}")]
    WriteFailed(String),
    /// Input could not be parsed or failed integrity checks.
    #[error("corrupted input: {0}")]
    CorruptedInput(String),
}

fn serialize_redacted_database_url<S>(database_url: &str, serializer: S) -> Result<S::Ok, S::Error>
where
    S: serde::Serializer,
{
    serializer.serialize_str(&redact_database_url(database_url))
}

const REDACTED_DATABASE_URL: &str = "<redacted database url>";

/// Prints a `postgres`/`postgresql` URI as scheme, host part and path; anything else (keyword
/// DSNs, whitespace, an `@` past the authority, a host part not `host[:port]`) is the marker.
pub fn redact_database_url(database_url: &str) -> String {
    printable_postgres_uri(database_url.trim()).unwrap_or_else(|| REDACTED_DATABASE_URL.into())
}

/// Remove the configured database URL and its encoded and decoded password from diagnostics.
pub fn redact_database_diagnostic(text: &str, database_url: &str) -> String {
    if database_url.is_empty() {
        return text.to_owned();
    }
    let mut safe = text.replace(database_url, REDACTED_DATABASE_URL);
    let Ok(url) = url::Url::parse(database_url) else {
        return safe;
    };
    let Some(encoded) = url.password().filter(|password| !password.is_empty()) else {
        return safe;
    };
    let decoded = percent_encoding::percent_decode_str(encoded).decode_utf8_lossy();
    let mut passwords = [encoded, decoded.as_ref()];
    passwords.sort_by_key(|password| std::cmp::Reverse(password.len()));
    safe = safe.replace(passwords[0], "<redacted credential>");
    if passwords[0] != passwords[1] && !passwords[1].is_empty() {
        safe = safe.replace(passwords[1], "<redacted credential>");
    }
    safe
}

/// Two token forms that only this side redacts, then the secret patterns of
/// `src/gobby/utils/terminal_output.py` in Python's order: specific secrets first, then
/// generic key/value assignments. The home rewrite runs after them.
static TERMINAL_SECRET_PATTERNS: std::sync::LazyLock<Vec<(regex::Regex, &'static str)>> =
    std::sync::LazyLock::new(|| {
        [
            // JWTs and Google OAuth access tokens. First, because a later pattern can match
            // inside one and break it up, which would leave the rest readable. The shortest
            // JWT header, `{"alg":"none"}`, has 16 characters after `eyJ`. A signed token has three
            // parts and an encrypted one five; any part after the header can be empty. A token
            // directly after a letter, digit or underscore is not recognised, for example after a
            // colour code.
            (
                r"\beyJ[A-Za-z0-9_-]{16,}(?:\.[A-Za-z0-9_-]*){2,4}",
                "eyJ<redacted>",
            ),
            (r"\bya29\.[A-Za-z0-9._-]{16,}", "ya29.<redacted>"),
            // OpenAI / Anthropic style keys: sk-..., sk-proj-..., sk-ant-...
            (r"sk-[A-Za-z0-9][A-Za-z0-9_-]{15,}", "sk-<redacted>"),
            // GitHub tokens: ghp_, gho_, ghu_, ghs_, ghr_, github_pat_
            (
                r"\b(?:gh[pousr]_[A-Za-z0-9]{16,}|github_pat_[A-Za-z0-9_]{22,})",
                "gh<redacted-token>",
            ),
            // AWS access key IDs
            (r"\bAKIA[0-9A-Z]{16}\b", "AKIA<redacted>"),
            // Bearer / Authorization tokens
            (r"(?i)\b(bearer)\s+[A-Za-z0-9._\-]{16,}", "${1} <redacted>"),
            // Credentials embedded in URLs, such as postgresql://user:pass@host
            (
                r"(?i)\b([a-z][a-z0-9+.-]*://[^:/\s@]+:)[^@\s]+(@)",
                "${1}<redacted>${2}",
            ),
            // Secret-bearing key/value assignments, quoted JSON keys and prefixed keys
            // included. A quoted value is replaced whole (escaped quotes included, an
            // unterminated one runs to the end of the line); a bare value runs to
            // whitespace or a quote.
            (
                concat!(
                    r"(?i)\b([a-z0-9_-]*(?:api[_-]?key|secret|token|password|passwd))",
                    r#"(["']?\s*[:=]\s*)"#,
                    r#"("(?:[^"\\\n]|\\.)*"?|'(?:[^'\\\n]|\\.)*'?|[^\s"']+)"#,
                ),
                "${1}${2}<redacted>",
            ),
        ]
        .into_iter()
        .map(|(pattern, replacement)| {
            let compiled = regex::Regex::new(pattern)
                .unwrap_or_else(|error| panic!("terminal secret pattern {pattern}: {error}"));
            (compiled, replacement)
        })
        .collect()
    });

/// Scrubs secrets and the operator home path from captured terminal output
/// (`src/gobby/utils/terminal_output.py::redact_terminal_output`, D124).
pub fn redact_terminal_output(text: &str) -> String {
    redact_terminal_output_with_home(text, dirs::home_dir().as_deref())
}

/// [`redact_terminal_output`] with the home directory supplied by the caller. A missing or
/// root home skips the home rewrite, as Python's guard does.
pub fn redact_terminal_output_with_home(text: &str, home: Option<&std::path::Path>) -> String {
    let mut redacted = text.to_owned();
    for (pattern, replacement) in TERMINAL_SECRET_PATTERNS.iter() {
        if let std::borrow::Cow::Owned(replaced) = pattern.replace_all(&redacted, *replacement) {
            redacted = replaced;
        }
    }
    let home = home.and_then(std::path::Path::to_str).unwrap_or_default();
    if !home.is_empty() && home != "/" && redacted.contains(home) {
        redacted = redacted.replace(home, "~");
    }
    redacted
}

fn printable_postgres_uri(uri: &str) -> Option<String> {
    let (scheme, rest) = uri.split_once("://")?;
    let postgres = ["postgres", "postgresql"].contains(&scheme.to_ascii_lowercase().as_str());
    let (authority, tail) = rest.split_at(rest.find(['/', '?', '#']).unwrap_or(rest.len()));
    let host_part = authority.rsplit('@').next().unwrap_or_default();
    let path = tail.split(['?', '#']).next().unwrap_or_default();
    let clean = !uri.contains(char::is_whitespace) && !tail.contains('@');
    let printable = postgres && clean && is_host_port(host_part);
    printable.then(|| format!("{scheme}://{host_part}{path}"))
}

/// `host` or `host:digits`, where `host` is a name run or a bracketed IPv6 literal.
fn is_host_port(host_part: &str) -> bool {
    let host_end = host_part.find(':').unwrap_or(host_part.len());
    let (host_ok, port) = match host_part.strip_prefix('[').and_then(|b| b.split_once(']')) {
        Some((ip6, port)) => (is_run(ip6, char::is_ascii_hexdigit, ":."), port),
        None => {
            let (host, port) = host_part.split_at(host_end);
            (is_run(host, char::is_ascii_alphanumeric, "-._%"), port)
        }
    };
    let is_port = |digits: &str| is_run(digits, char::is_ascii_digit, "");
    host_ok && (port.is_empty() || port.strip_prefix(':').is_some_and(is_port))
}

/// Non-empty, with every char matching `base` or listed in `extra`.
fn is_run(text: &str, base: fn(&char) -> bool, extra: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| base(&c) || extra.contains(c))
}

/// Why a modality capability (transcription, translation, or a daemon
/// capability probe) degraded.
///
/// The serialized snake_case names double as the marker strings written into
/// vault frontmatter (`transcription_degradation`, `media_degradation`) and
/// daemon capability reports, so variants must keep
/// their names stable; use [`Self::as_str`] when embedding a marker in text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModalityDegradationReason {
    /// Routing turned the capability off.
    Disabled,
    /// No endpoint is configured for the capability.
    MissingEndpoint,
    /// The endpoint rejected the configured credentials.
    Unauthorized,
    /// The endpoint could not be reached.
    Unreachable,
    /// The endpoint answered with an unexpected HTTP status.
    UnexpectedStatus,
    /// The capability depends on something that was already degraded upstream.
    Unavailable,
    /// Transcription was attempted and failed.
    TranscriptionError,
    /// Translation was attempted and failed.
    TranslationError,
    /// Translation is not compiled in or configured.
    TranslationUnavailable,
}

impl ModalityDegradationReason {
    /// The stable marker string for this reason (matches the serde name).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Disabled => "disabled",
            Self::MissingEndpoint => "missing_endpoint",
            Self::Unauthorized => "unauthorized",
            Self::Unreachable => "unreachable",
            Self::UnexpectedStatus => "unexpected_status",
            Self::Unavailable => "unavailable",
            Self::TranscriptionError => "transcription_error",
            Self::TranslationError => "translation_error",
            Self::TranslationUnavailable => "translation_unavailable",
        }
    }
}

impl std::fmt::Display for ModalityDegradationReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Degradation states for partial results.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum DegradationKind {
    /// A configured service was unavailable during this operation.
    ServiceUnavailable {
        /// Optional service name.
        service: String,
        /// Availability state observed by the caller.
        state: ServiceState,
    },
    /// Search completed with fewer sources than requested.
    PartialSearch {
        /// Source names that contributed results.
        available: Vec<String>,
        /// Source names that could not contribute results.
        unavailable: Vec<String>,
    },
    /// Operation completed with capped or otherwise incomplete data.
    PartialData {
        /// Component whose data was incomplete.
        component: String,
        /// Human-readable detail about the partial data.
        message: String,
    },
    /// Index data may be stale because of content drift or age thresholds.
    StaleIndex {
        /// Paths whose indexed data may be stale.
        paths: Vec<String>,
    },
    /// Some artifacts were skipped during indexing.
    SkippedArtifacts {
        /// Number of skipped artifacts.
        count: usize,
        /// Human-readable reason the artifacts were skipped.
        reason: String,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modality_reason_markers_match_serde_names() {
        for reason in [
            ModalityDegradationReason::Disabled,
            ModalityDegradationReason::MissingEndpoint,
            ModalityDegradationReason::Unauthorized,
            ModalityDegradationReason::Unreachable,
            ModalityDegradationReason::UnexpectedStatus,
            ModalityDegradationReason::Unavailable,
            ModalityDegradationReason::TranscriptionError,
            ModalityDegradationReason::TranslationError,
            ModalityDegradationReason::TranslationUnavailable,
        ] {
            let serialized = serde_json::to_value(reason).expect("serialize reason");
            assert_eq!(
                serialized,
                serde_json::Value::String(reason.as_str().to_string()),
                "as_str and serde marker drifted for {reason:?}"
            );
            assert_eq!(reason.to_string(), reason.as_str());
        }
    }

    #[test]
    fn service_unavailable_degradation_is_not_fatal() {
        let unconfigured = ServiceState::NotConfigured;
        let unreachable = ServiceState::Unreachable {
            message: "connection refused".to_string(),
        };

        assert!(!unconfigured.is_available());
        assert!(!unreachable.is_available());

        let degradation = DegradationKind::ServiceUnavailable {
            service: "qdrant".to_string(),
            state: unconfigured,
        };
        let fatal = CoreError::RequiredServiceUnavailable {
            service: "postgres".to_string(),
            message: "hub is required for writes".to_string(),
        };

        assert!(matches!(
            degradation,
            DegradationKind::ServiceUnavailable {
                service,
                state: ServiceState::NotConfigured
            } if service == "qdrant"
        ));
        assert_eq!(
            fatal.to_string(),
            "required service unavailable: postgres — hub is required for writes"
        );
    }

    #[test]
    fn guidance_is_structured() {
        let guidance = Guidance {
            problem: "BM25 index missing".to_string(),
            action: "run attached setup validation".to_string(),
            command_hint: Some("gobby setup validate".to_string()),
        };

        assert_eq!(guidance.problem, "BM25 index missing");
        assert_eq!(guidance.action, "run attached setup validation");
        assert_eq!(
            guidance.command_hint.as_deref(),
            Some("gobby setup validate")
        );
    }

    #[test]
    fn core_error_serialization_roundtrip() {
        let invalid_config = CoreError::InvalidConfig("missing project id".to_string());
        let encoded = serde_json::to_string(&invalid_config).expect("serialize invalid config");
        let decoded: CoreError =
            serde_json::from_str(&encoded).expect("deserialize invalid config");
        assert!(matches!(
            decoded,
            CoreError::InvalidConfig(message) if message == "missing project id"
        ));

        let unavailable = CoreError::RequiredServiceUnavailable {
            service: "postgres".to_string(),
            message: "connection refused".to_string(),
        };
        let encoded = serde_json::to_string(&unavailable).expect("serialize unavailable");
        let decoded: CoreError = serde_json::from_str(&encoded).expect("deserialize unavailable");
        assert!(matches!(
            decoded,
            CoreError::RequiredServiceUnavailable { service, message }
                if service == "postgres" && message == "connection refused"
        ));

        let hub_conflict = CoreError::HubConflict {
            existing_database_url: "postgres://existing".to_string(),
            existing_identity: "existing-cluster/existing-db".to_string(),
            daemon_database_url: "postgres://daemon".to_string(),
            daemon_identity: "daemon-cluster/daemon-db".to_string(),
        };
        let encoded = serde_json::to_string(&hub_conflict).expect("serialize hub conflict");
        let decoded: CoreError = serde_json::from_str(&encoded).expect("deserialize hub conflict");
        assert!(matches!(
            decoded,
            CoreError::HubConflict {
                existing_database_url,
                existing_identity,
                daemon_database_url,
                daemon_identity,
            } if existing_database_url == "postgres://existing"
                && existing_identity == "existing-cluster/existing-db"
                && daemon_database_url == "postgres://daemon"
                && daemon_identity == "daemon-cluster/daemon-db"
        ));
    }

    #[test]
    fn hub_conflict_display_and_json_redact_database_urls() {
        let conflict = CoreError::HubConflict {
            existing_database_url: "postgresql://user:secret@standalone/gobby?sslmode=require#frag"
                .to_string(),
            existing_identity: "cluster-a/gobby".to_string(),
            daemon_database_url: "postgresql://daemon:secret@daemon/gobby?application_name=gobby"
                .to_string(),
            daemon_identity: "cluster-b/gobby".to_string(),
        };

        let message = conflict.to_string();
        assert!(message.contains("cluster-a/gobby"));
        assert!(message.contains("cluster-b/gobby"));
        assert!(!message.contains("postgresql://"));
        assert!(!message.contains("secret"));
        assert!(!message.contains("sslmode"));
        assert!(!message.contains("application_name"));

        let encoded = serde_json::to_string(&conflict).expect("serialize hub conflict");
        assert!(encoded.contains("postgresql://standalone/gobby"));
        assert!(encoded.contains("postgresql://daemon/gobby"));
        assert!(!encoded.contains("secret"));
        assert!(!encoded.contains("sslmode"));
        assert!(!encoded.contains("application_name"));
        assert!(!encoded.contains("frag"));
    }

    /// Each input that does not redact to exactly `marker`, or whose output holds a sentinel.
    fn marker_misses(inputs: &[&str], marker: &str, sentinels: &[&str]) -> Vec<String> {
        inputs
            .iter()
            .map(|input| (input, redact_database_url(input)))
            .filter(|(_, out)| out != marker || sentinels.iter().any(|s| out.contains(s)))
            .map(|(input, out)| format!("{input:?} gave {out:?}"))
            .collect()
    }

    /// Each `(input, expected)` pair that does not redact to exactly `expected`.
    fn print_misses(cases: &[(&str, &str)]) -> Vec<String> {
        cases
            .iter()
            .map(|(input, expected)| (input, expected, redact_database_url(input)))
            .filter(|(_, expected, out)| out != *expected)
            .map(|(input, _, out)| format!("{input:?} gave {out:?}"))
            .collect()
    }

    #[test]
    fn database_url_redaction_never_echoes_combined_sentinels() {
        let guards = [
            (
                "postgresql://gobby@db.internal:5432/gobby",
                "postgresql://db.internal:5432/gobby",
            ),
            ("POSTGRES://u:pw@db/gobby", "POSTGRES://db/gobby"),
        ];
        assert_eq!(print_misses(&guards), Vec::<String>::new());
        let inputs = [
            "postgresql://u:pw@db/gobby?sslpassword=left@right",
            "host=db password=left://right",
            "password = left=right",
        ];
        let misses = marker_misses(&inputs, "<redacted database url>", &["left", "right", "pw"]);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn database_url_with_an_at_after_the_authority_is_the_marker() {
        let inputs = [
            "postgresql://u:p@ss/word@h/db",
            "postgresql://u:p@a?b@h/db",
            "postgresql://h/db#frag@x",
        ];
        let misses = marker_misses(&inputs, "<redacted database url>", &["word", "ss", "frag"]);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn database_url_whose_host_is_not_host_or_host_port_is_the_marker() {
        let inputs = ["postgresql://gobby:secretpw/gobby", "postgresql://u:pa/ss"];
        let misses = marker_misses(&inputs, "<redacted database url>", &["secretpw", "pa"]);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn database_url_host_forms_that_print() {
        let cases = [
            ("postgres://u:p@ss@h/db", "postgres://h/db"),
            ("POSTGRESQL://u:pw@h", "POSTGRESQL://h"),
            ("postgresql://h:5432/db", "postgresql://h:5432/db"),
            (
                "postgresql://u:pw@[::1]:5432/db",
                "postgresql://[::1]:5432/db",
            ),
            ("  postgresql://u:pw@h/db", "postgresql://h/db"),
        ];
        assert_eq!(print_misses(&cases), Vec::<String>::new());
    }

    #[test]
    fn database_url_with_a_userinfo_that_does_not_split_cleanly_is_the_marker() {
        let inputs = [
            "postgresql://u:pa?ss@h/db",
            "postgresql://u:pa#ss@h/db",
            "postgresql://u:pa/ss@h/db",
        ];
        let misses = marker_misses(&inputs, "<redacted database url>", &["pa", "ss"]);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn database_url_of_another_shape_is_the_marker() {
        let inputs = [
            "mysql://u:pw@h/db",
            "postgresqlx://h/db",
            "postgresql:///gobby",
            "postgresql://u:pw@/gobby",
            "host=h dbname=gobby",
            "",
        ];
        let misses = marker_misses(&inputs, "<redacted database url>", &[]);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn database_url_with_whitespace_is_the_marker() {
        let inputs = [
            "postgresql://u:pw@h/db password=secret",
            "postgresql://h/db password='a b'",
            "postgresql://h/db sslpassword=topsecret",
        ];
        let sentinels = ["pw", "password", "secret"];
        let misses = marker_misses(&inputs, "<redacted database url>", &sentinels);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn keyword_database_url_is_the_marker() {
        let inputs =
            ["host=localhost user=app PASSWORD='secret value' dbname=gobby sslpassword=topsecret"];
        let sentinels = ["secret value", "topsecret"];
        let misses = marker_misses(&inputs, "<redacted database url>", &sentinels);
        assert_eq!(misses, Vec::<String>::new());
    }

    #[test]
    fn hub_conflict_json_redacts_keyword_database_urls() {
        let conflict = CoreError::HubConflict {
            existing_database_url: "host=standalone user=app password=secret dbname=gobby"
                .to_string(),
            existing_identity: "cluster-a/gobby".to_string(),
            daemon_database_url: "HOST=daemon USER=daemon PASSFILE='/tmp/pgpass' dbname=gobby"
                .to_string(),
            daemon_identity: "cluster-b/gobby".to_string(),
        };

        let encoded = serde_json::to_string(&conflict).expect("serialize hub conflict");
        let value: serde_json::Value = serde_json::from_str(&encoded).expect("parse hub conflict");

        let urls = &value["HubConflict"];
        assert_eq!(urls["existing_database_url"], "<redacted database url>");
        assert_eq!(urls["daemon_database_url"], "<redacted database url>");
        for sentinel in ["secret", "/tmp/pgpass", "standalone", "HOST=daemon"] {
            assert!(!encoded.contains(sentinel), "{encoded} leaked {sentinel:?}");
        }
    }
}
