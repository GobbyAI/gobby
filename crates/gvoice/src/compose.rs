//! Voice-owned services for dormant daemon composition.

use std::path::{Path, PathBuf};

use crate::stt::whisper_engine;

/// The local STT readiness service shared through the family's service bag.
pub struct VoiceSttProbe {
    home: PathBuf,
    search_path: Vec<PathBuf>,
}

impl VoiceSttProbe {
    /// Capture the daemon home and startup search path without probing the runtime.
    pub fn new(home: &Path, search_path: &[PathBuf]) -> Self {
        Self {
            home: home.to_owned(),
            search_path: search_path.to_vec(),
        }
    }

    /// Check local runtime readiness without loading a model or starting a child.
    pub fn is_available(&self) -> bool {
        whisper_engine(&self.home, &self.search_path).is_ok_and(|engine| engine.is_available())
    }
}
