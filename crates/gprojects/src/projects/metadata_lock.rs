//! Project policy writes share the metadata guard used by the other marker writers.

use std::fs::File;
use std::io;
use std::path::PathBuf;

use axum::http::StatusCode;
use gobby_core::project_metadata::{Metadata, MetadataGuard, MetadataRefusal};
use serde_json::Value;

use super::initialize::checkout_is_current;
use crate::user_document::Refused;

pub(super) struct LockedMetadata {
    root: PathBuf,
    directory: File,
    guard: MetadataGuard,
}

impl LockedMetadata {
    pub(super) fn new(
        root: PathBuf,
        directory: File,
        guard: MetadataGuard,
    ) -> Result<Self, Refused> {
        let locked = Self {
            root,
            directory,
            guard,
        };
        locked.require_current()?;
        Ok(locked)
    }

    pub(super) fn read_policy(&self) -> Result<Option<Metadata>, Refused> {
        self.require_current()?;
        match self.guard.read() {
            Err(MetadataRefusal::Malformed | MetadataRefusal::NotObject) => Ok(None),
            result => result.map_err(metadata_refusal),
        }
    }

    pub(super) fn write(
        &self,
        approval_rules: Option<&[String]>,
        validation_detection: Option<&Value>,
    ) -> Result<(), Refused> {
        self.require_current()?;
        let current = self.guard.read().map_err(metadata_refusal)?;
        let exists = current.is_some();
        let mut marker = current.unwrap_or_default();
        if let Some(rules) = approval_rules {
            set_approval_rules(&mut marker, rules);
        }
        if let Some(config) = validation_detection {
            marker.insert("validation_detection".into(), config.clone());
        }
        self.require_current()?;
        store(&self.guard, &mut marker, exists)
    }

    pub(super) fn require_current(&self) -> Result<(), Refused> {
        if checkout_is_current(&self.root, &self.directory).map_err(|_| unavailable())?
            && self
                .guard
                .is_current_in(&self.directory)
                .map_err(|_| unavailable())?
        {
            Ok(())
        } else {
            Err(unavailable())
        }
    }
}

fn set_approval_rules(marker: &mut Metadata, rules: &[String]) {
    let old = marker.remove("tool_approvals");
    let mut policy = match old {
        Some(Value::Object(policy)) => policy,
        _ => Metadata::new(),
    };
    if rules.is_empty() {
        policy.remove("allow");
    } else {
        policy.insert("allow".into(), Value::from(rules));
    }
    if !policy.is_empty() {
        marker.insert("tool_approvals".into(), Value::Object(policy));
    }
}

fn store(guard: &MetadataGuard, marker: &mut Metadata, exists: bool) -> Result<(), Refused> {
    marker.sort_keys();
    marker.values_mut().for_each(Value::sort_all_objects);
    if exists {
        guard.replace(marker).map_err(publish_error)
    } else if guard.publish(marker).map_err(publish_error)? {
        Ok(())
    } else {
        Err(unavailable())
    }
}

fn metadata_refusal(error: MetadataRefusal) -> Refused {
    match error {
        MetadataRefusal::Malformed | MetadataRefusal::NotObject => Refused::detail(
            StatusCode::UNPROCESSABLE_ENTITY,
            "Project metadata is invalid",
        ),
        _ => unavailable(),
    }
}

pub(super) fn unavailable() -> Refused {
    Refused::detail(
        StatusCode::SERVICE_UNAVAILABLE,
        "Project metadata is unavailable",
    )
}

fn publish_error(error: io::Error) -> Refused {
    Refused::Internal(format!("publish project metadata: {error}"))
}
