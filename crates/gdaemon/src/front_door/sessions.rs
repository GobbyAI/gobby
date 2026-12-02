//! Shared Sessions service binding for the daemon's transport adapters.

use gobby_sessions::{SESSIONS, SessionServices};

pub fn services() -> Option<&'static SessionServices> {
    SESSIONS.services()
}
