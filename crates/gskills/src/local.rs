//! The dormant boundary for effects on a selected project checkout.

use std::path::Path;

use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectTarget {
    Standalone,
    NodeLocal,
    UnavailableNode,
}

#[derive(Debug, PartialEq, Eq)]
pub enum LocalEffectError {
    ForeignProject,
    NodeUnavailable,
    UnsafePath,
    IdentityChanged,
}

impl std::fmt::Display for LocalEffectError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::ForeignProject => "Selected checkout belongs to another project",
            Self::NodeUnavailable => "Selected node is unavailable",
            Self::UnsafePath => "Path is outside the selected checkout",
            Self::IdentityChanged => "Selected file identity changed",
        })
    }
}

impl std::error::Error for LocalEffectError {}

#[derive(Debug)]
pub struct LocalRoot {
    _private: (),
}

#[derive(Debug)]
pub struct SelectedFile {
    _private: (),
}

impl LocalRoot {
    pub fn open(
        _caller_project: Uuid,
        _checkout_project: Uuid,
        _target: EffectTarget,
        _checkout: &Path,
    ) -> Result<Self, LocalEffectError> {
        Ok(Self { _private: () })
    }

    pub fn select_file(&self, _relative: &Path) -> Result<SelectedFile, LocalEffectError> {
        Ok(SelectedFile { _private: () })
    }

    pub fn read(&self, _file: &SelectedFile) -> Result<Vec<u8>, LocalEffectError> {
        Ok(Vec::new())
    }

    pub fn write(&self, _file: &SelectedFile, _data: &[u8]) -> Result<(), LocalEffectError> {
        Ok(())
    }
}
