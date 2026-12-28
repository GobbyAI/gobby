use gobby_core::domain_error::{DomainError, DomainErrorClass};
use gobby_core::postgres_pool::{Transaction, TransactionError};
use uuid::Uuid;

use super::{
    AttentionEpisodeResult, AttentionState, AttentionStore, EpisodeMutation, lock_attention_row,
};

/// The session or run an attention entry id names.
#[derive(Clone, Copy)]
pub enum AttentionSubject {
    Session(Uuid),
    Run(Uuid),
}

impl AttentionSubject {
    pub fn parse(entry_id: &str) -> Option<Self> {
        let (kind, raw_id) = entry_id.split_once(':')?;
        let id = Uuid::parse_str(raw_id).ok()?;
        if raw_id != id.to_string() {
            return None;
        }
        match kind {
            "session" => Some(Self::Session(id)),
            "run" => Some(Self::Run(id)),
            _ => None,
        }
    }

    /// Keep subject resolution in the mutation's transaction. The entry ID picks the
    /// subject. Legacy optional episode references can never redirect it elsewhere.
    pub(super) async fn lock(
        self,
        tx: &Transaction<'_>,
        episode: &AttentionState,
    ) -> Result<bool, TransactionError> {
        match self {
            Self::Session(id) => {
                let consistent = episode.run_id.is_none()
                    && reference_matches(episode.session_id.as_deref(), Some(id));
                Ok(consistent
                    && tx
                        .query_opt(
                            "SELECT id FROM sessions WHERE id = $1 FOR KEY SHARE",
                            &[&id],
                        )
                        .await?
                        .is_some())
            }
            Self::Run(id) => {
                let Some(run) = tx
                    .query_opt(
                        "SELECT child_session_id FROM agent_runs WHERE id = $1 FOR SHARE",
                        &[&id],
                    )
                    .await?
                else {
                    return Ok(false);
                };
                let child: Option<Uuid> = run.try_get("child_session_id")?;
                Ok(reference_matches(episode.run_id.as_deref(), Some(id))
                    && reference_matches(episode.session_id.as_deref(), child))
            }
        }
    }
}

fn reference_matches(stored: Option<&str>, expected: Option<Uuid>) -> bool {
    stored.is_none_or(|stored| Uuid::parse_str(stored).is_ok_and(|id| Some(id) == expected))
}

impl AttentionStore {
    pub(crate) async fn mark_seen_for_subject(
        &self,
        entry_id: &str,
        subject: AttentionSubject,
        attention_id: &str,
    ) -> Result<AttentionEpisodeResult, DomainError> {
        self.mutate_episode(entry_id, attention_id, EpisodeMutation::Seen, Some(subject))
            .await
    }

    pub(crate) async fn response_episode(
        &self,
        entry_id: &str,
        subject: AttentionSubject,
    ) -> Result<Option<AttentionState>, DomainError> {
        self.inner
            .pool
            .transaction::<_, TransactionError, _>(None, async |tx| {
                let Some(current) = lock_attention_row(tx, entry_id).await? else {
                    return Ok(None);
                };
                Ok(subject.lock(tx, &current).await?.then_some(current))
            })
            .await
            .map_err(DomainError::internal)
    }

    pub(crate) async fn clear_response_episode(
        &self,
        subject: AttentionSubject,
        expected: &AttentionState,
    ) -> Result<AttentionEpisodeResult, DomainError> {
        let fingerprint = expected.fingerprint.clone().ok_or_else(|| {
            DomainError::new(
                DomainErrorClass::Validation,
                "response requires a fingerprint",
            )
        })?;
        self.mutate_episode(
            &expected.entry_id,
            &expected.attention_id,
            EpisodeMutation::Clear {
                fingerprint,
                expected: Some(Box::new(expected.clone())),
            },
            Some(subject),
        )
        .await
    }
}

impl AttentionState {
    pub(crate) fn same_response(&self, expected: &Self) -> bool {
        self.attention_id == expected.attention_id
            && self.fingerprint == expected.fingerprint
            && self.state == expected.state
            && self.reason == expected.reason
            && self.kind == expected.kind
            && self.run_id == expected.run_id
            && self.session_id == expected.session_id
            && self.payload == expected.payload
    }
}
