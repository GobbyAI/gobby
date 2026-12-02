use serde_json::Value;

#[derive(Debug, Eq, PartialEq)]
pub struct ContextPiece {
    pub part: String,
    pub body: String,
    pub number: usize,
    pub total: usize,
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextEffect {
    Report(String),
    Stage(Vec<ContextPiece>),
}

#[derive(Debug, Eq, PartialEq)]
pub enum ContextError {
    QueueUnavailable(Vec<String>),
    Unpageable(String),
    InsufficientPageRoom(String),
    Stage(String),
}

pub fn page_context(
    _fresh: &[(String, String)],
    _pending: Option<Vec<ContextPiece>>,
    _limit: usize,
    _effect: impl FnMut(ContextEffect) -> Result<(), String>,
) -> Result<String, ContextError> {
    Ok(String::new())
}

pub struct PersistContext<'a, S> {
    pub session_id: Option<&'a str>,
    pub store: Option<S>,
}

pub struct HookManagerDatabases<D> {
    pub private: Option<D>,
    pub public: Option<D>,
    pub sessions: Option<D>,
}

pub fn persist_kwargs_from_hook_response<D, S>(
    _metadata: &Value,
    _databases: HookManagerDatabases<D>,
    _make_store: impl FnOnce(D) -> S,
) -> PersistContext<'_, S> {
    PersistContext {
        session_id: None,
        store: None,
    }
}

pub fn persist_kwargs_from_mapping<'a, S>(
    _response: &'a Value,
    _store: Option<S>,
    _session_id: Option<&'a str>,
) -> PersistContext<'a, S> {
    PersistContext {
        session_id: None,
        store: None,
    }
}

pub fn carried_context<D, E>(
    _database: Option<D>,
    _read_queue: impl FnOnce(D) -> Result<Value, E>,
) -> Option<Vec<ContextPiece>> {
    None
}
