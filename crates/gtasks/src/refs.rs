//! Task lookup interfaces and a scope-aware candidate classifier.

use tokio_postgres::{Client, Error};

#[derive(Debug, PartialEq, Eq)]
pub enum ScopedRefResolution<T> {
    Found(T),
    NotFound,
    OutsideProject,
    Ambiguous(Vec<T>),
}

pub fn resolve_scoped_ref<T>(
    _candidates: impl IntoIterator<Item = T>,
    _project: Option<&str>,
    _project_of: impl Fn(&T) -> &str,
) -> ScopedRefResolution<T> {
    ScopedRefResolution::NotFound
}

pub async fn resolve_task_reference(
    _client: &Client,
    _reference: &str,
    _project: &str,
) -> Result<ScopedRefResolution<String>, Error> {
    Ok(ScopedRefResolution::NotFound)
}
