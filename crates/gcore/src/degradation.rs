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

/// The one output for any database URL that is not a cleanly splittable PostgreSQL URI.
const REDACTED_DATABASE_URL: &str = "<redacted database url>";

/// Renders a database URL for display without credentials or connection options.
///
/// Only a `postgres://` or `postgresql://` URI (scheme compared case-insensitively)
/// prints, and then only as its scheme, host part and path; the userinfo, query and
/// fragment are always dropped. Every other input, keyword DSNs included, gives the
/// fixed marker, as does a URI that holds whitespace, has an `@` after its authority
/// (a raw `/`, `?` or `#` in the password ended the authority early) or whose host
/// part is not `host` or `host:port`.
pub fn redact_database_url(database_url: &str) -> String {
    redacted_postgres_uri(database_url.trim()).unwrap_or_else(|| REDACTED_DATABASE_URL.to_string())
}

fn redacted_postgres_uri(database_url: &str) -> Option<String> {
    if database_url.chars().any(char::is_whitespace) {
        return None;
    }
    let (scheme, rest) = database_url.split_once("://")?;
    if !scheme.eq_ignore_ascii_case("postgres") && !scheme.eq_ignore_ascii_case("postgresql") {
        return None;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let (authority, after_authority) = rest.split_at(authority_end);
    if after_authority.contains('@') {
        return None;
    }
    let host_part = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_part)| host_part);
    if !is_host_or_host_port(host_part) {
        return None;
    }
    let path_end = after_authority
        .find(['?', '#'])
        .unwrap_or(after_authority.len());
    let path = &after_authority[..path_end];
    Some(format!("{scheme}://{host_part}{path}"))
}

/// True for `host` or `host:port`, where `host` is a name or address run, or a
/// bracketed IPv6 literal, and `port` is one or more ASCII digits.
fn is_host_or_host_port(host_part: &str) -> bool {
    let (host_ok, after_host) = match host_part.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((literal, after)) => (
                is_non_empty_run(literal, |c| c.is_ascii_hexdigit() || matches!(c, ':' | '.')),
                after,
            ),
            None => (false, ""),
        },
        None => {
            let host_end = host_part.find(':').unwrap_or(host_part.len());
            let (host, after) = host_part.split_at(host_end);
            let host_ok = is_non_empty_run(host, |c| {
                c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '%')
            });
            (host_ok, after)
        }
    };
    host_ok
        && (after_host.is_empty()
            || after_host
                .strip_prefix(':')
                .is_some_and(|port| is_non_empty_run(port, |c| c.is_ascii_digit())))
}

fn is_non_empty_run(text: &str, allowed: impl Fn(char) -> bool) -> bool {
    !text.is_empty() && text.chars().all(allowed)
}

/// Why a modality capability (transcription, translation, vision, or a daemon
/// capability probe) degraded.
///
/// The serialized snake_case names double as the marker strings written into
/// vault frontmatter (`transcription_degradation`, `vision_degradation`,
/// `media_degradation`) and daemon capability reports, so variants must keep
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
    /// Translation support is not compiled in or configured.
    TranslationUnavailable,
    /// Vision extraction was attempted and failed.
    VisionError,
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
            Self::VisionError => "vision_error",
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
            ModalityDegradationReason::VisionError,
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
