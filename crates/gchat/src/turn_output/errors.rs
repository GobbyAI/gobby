pub(crate) const STREAM_UNAVAILABLE: &str = "Chat provider unavailable";

/// The fixed text of the provider failure that an error frame's `code` names. It says only what
/// kind of failure it was, so any chat may read it.
pub fn provider_failure_text(code: &str) -> Option<&'static str> {
    use TurnStreamError::{Auth, Connection, RateLimited, Timeout};
    [RateLimited, Auth, Timeout, Connection]
        .into_iter()
        .map(TurnStreamError::client_error)
        .find_map(|(kind, text)| (kind == code).then_some(text))
}

/// A stream failure without provider text, credentials, or request data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TurnStreamError {
    RateLimited,
    Auth,
    Timeout,
    Connection,
    Internal,
    /// The turn output refused delivery.
    OutputClosed,
}

impl TurnStreamError {
    pub(crate) fn client_error(self) -> (&'static str, &'static str) {
        match self {
            Self::RateLimited => (
                "RATE_LIMITED",
                "Rate limited by Claude API. Please wait and try again.",
            ),
            Self::Auth => ("AUTH_ERROR", "Authentication error with Claude API."),
            Self::Timeout => ("TIMEOUT", "Request timed out. Please try again."),
            Self::Connection => (
                "CONNECTION_ERROR",
                "Connection to Claude API failed. Please try again.",
            ),
            Self::Internal | Self::OutputClosed => (
                "INTERNAL_ERROR",
                "An error occurred. Check daemon logs for details.",
            ),
        }
    }

    /// Classify the first structured provider status and known transport facts.
    pub fn classify(first_status: Option<u16>, timed_out: bool, connection_error: bool) -> Self {
        match first_status {
            Some(429) => Self::RateLimited,
            Some(401 | 403) => Self::Auth,
            _ if timed_out => Self::Timeout,
            _ if connection_error => Self::Connection,
            _ => Self::Internal,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TurnStreamError;

    #[test]
    fn structured_status_precedes_transport_facts() {
        use TurnStreamError::{Auth, Connection, Internal, RateLimited, Timeout};

        let cases = [
            (Some(429), true, true, RateLimited),
            (Some(401), true, false, Auth),
            (Some(403), false, true, Auth),
            (Some(500), true, false, Timeout),
            (Some(500), false, true, Connection),
            (Some(500), false, false, Internal),
            (None, true, true, Timeout),
            (None, false, true, Connection),
            (None, false, false, Internal),
        ];
        for (status, timeout, connection, expected) in cases {
            assert_eq!(
                TurnStreamError::classify(status, timeout, connection),
                expected,
                "status={status:?}, timeout={timeout}, connection={connection}"
            );
        }
    }
}
