//! Policy boundary for an inspected native Telegram callback scope.

use gobby_core::route_family::BoxFut;
use uuid::Uuid;

/// The verified source and registered scope, without a token or selected value.
pub struct CallbackCandidate {
    pub channel_id: Uuid,
    pub sender_id: String,
    pub chat_id: String,
    pub message_id: String,
    pub topic_id: Option<u64>,
    pub session_id: Option<Uuid>,
    pub action: Option<String>,
    pub source_id: Option<Uuid>,
    pub keyboard_generation: u64,
}

/// Marks the policy generation that admitted an inspected scope.
pub struct CallbackGrant(pub u64);

/// Authorizes a registered scope before the adapter can consume its callback.
pub trait CallbackAdmission: Send + Sync {
    fn admit<'a>(&'a self, candidate: &'a CallbackCandidate) -> BoxFut<'a, Option<CallbackGrant>>;

    fn is_current(&self, grant: &CallbackGrant) -> bool;
}
