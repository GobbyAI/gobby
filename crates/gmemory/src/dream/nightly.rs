#[derive(Debug, thiserror::Error)]
pub enum NightlyDreamError {
    #[error("nightly memory dream requires a bounded admission window")]
    Unbounded,
}
