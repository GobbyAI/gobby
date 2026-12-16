//! Pinned artifact identities for the local Whisper engine.

/// The Whisper artifact to resolve.
pub enum ArtifactRequest<'a> {
    /// Resolve an exact model name from `voice.whisper_model_size`.
    Model(&'a str),
    /// Resolve the fixed voice activity detection model.
    Vad,
}

/// Immutable upstream identity of a Whisper artifact.
#[derive(Debug, PartialEq, Eq)]
pub struct PinnedArtifact {
    /// Upstream repository on the approved model host.
    pub repository: &'static str,
    /// Exact upstream revision.
    pub revision: &'static str,
    /// Exact upstream and cache filename.
    pub filename: &'static str,
    /// Lowercase hexadecimal SHA-256 of the artifact bytes.
    pub sha256: &'static str,
}

/// Resolve an approved identity without accessing the network or filesystem.
pub fn lookup(_request: ArtifactRequest<'_>) -> Option<PinnedArtifact> {
    None
}
