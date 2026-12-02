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
}

pub fn page_context(
    _fresh: &[(String, String)],
    _pending: Option<Vec<ContextPiece>>,
    _limit: usize,
    _effect: impl FnMut(ContextEffect),
) -> Result<String, ContextError> {
    Ok(String::new())
}
