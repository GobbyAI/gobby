use std::future::Future;

use super::GenerationError;

fn is_transient_error(_error: &GenerationError) -> bool {
    false
}

async fn retry<T, A, AF, B, BF>(mut attempt: A, _backoff: B) -> Result<T, GenerationError>
where
    A: FnMut() -> AF,
    AF: Future<Output = Result<T, GenerationError>>,
    B: FnMut(usize) -> BF,
    BF: Future<Output = ()>,
{
    attempt().await
}

#[cfg(test)]
mod tests;
