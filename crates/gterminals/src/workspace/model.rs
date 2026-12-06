use std::collections::BTreeMap;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::TransactionError;
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

use super::layout::Layout;

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("{0}")]
    NotFound(&'static str),
    #[error("{0}")]
    InvalidRef(&'static str),
    #[error("{0}")]
    InvalidOp(&'static str),
    #[error("{0}; retry")]
    Busy(&'static str),
    #[error("Workspace row encoding failed")]
    Encoding(#[from] serde_json::Error),
    #[error("Workspace database operation failed")]
    Database(#[source] Box<TransactionError>),
}

impl From<TransactionError> for Error {
    fn from(error: TransactionError) -> Self {
        if matches!(&error, TransactionError::Server(source)
            if source.code().is_some_and(|code| code.code() == "23503"))
        {
            return Self::NotFound("A referenced workspace row does not exist");
        }
        Self::Database(Box::new(error))
    }
}

impl Error {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::NotFound(_) => "not_found",
            Self::InvalidRef(_) => "invalid_ref",
            Self::InvalidOp(_) => "invalid_op",
            Self::Busy(_) => "busy",
            Self::Encoding(_) | Self::Database(_) => "terminal_failed",
        }
    }
}

pub(crate) type ExpectedPanes = BTreeMap<Uuid, Option<Uuid>>;

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Workspace {
    pub(crate) id: Uuid,
    pub(crate) machine_id: Uuid,
    #[serde(rename = "ref")]
    pub(crate) reference: i32,
    pub(crate) name: String,
    pub(crate) focused_project_id: Option<Uuid>,
    pub(crate) focused_tab_id: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) default_project_id: Option<Uuid>,
    #[serde(serialize_with = "serialize_timestamp")]
    pub(crate) created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_timestamp")]
    pub(crate) updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Tab {
    pub(crate) id: Uuid,
    pub(crate) workspace_id: Uuid,
    #[serde(rename = "ref")]
    pub(crate) reference: i32,
    pub(crate) title: Option<String>,
    pub(crate) project_id: Uuid,
    pub(crate) worktree_id: Option<Uuid>,
    pub(crate) position: i32,
    pub(crate) focused_pane_id: Option<Uuid>,
    pub(crate) layout: Layout,
    #[serde(serialize_with = "serialize_timestamp")]
    pub(crate) created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_timestamp")]
    pub(crate) updated_at: DateTime<Utc>,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Pane {
    pub(crate) id: Uuid,
    pub(crate) tab_id: Uuid,
    #[serde(rename = "ref")]
    pub(crate) reference: i32,
    pub(crate) terminal_id: Option<Uuid>,
    pub(crate) owns_terminal: bool,
    pub(crate) label: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) role: Option<String>,
    #[serde(serialize_with = "serialize_timestamp")]
    pub(crate) created_at: DateTime<Utc>,
    #[serde(serialize_with = "serialize_timestamp")]
    pub(crate) updated_at: DateTime<Utc>,
}

pub(crate) struct Target {
    pub(crate) workspace: Workspace,
    pub(crate) tab: Option<Tab>,
    pub(crate) pane: Option<Pane>,
}

impl Target {
    pub(crate) fn require_local(self, local_machine: Uuid) -> Result<Self, Error> {
        if self.workspace.machine_id != local_machine {
            return Err(Error::InvalidOp(
                "Workspace operations run on their owning node",
            ));
        }
        Ok(self)
    }

    pub(crate) fn into_workspace(self) -> Result<Workspace, Error> {
        if self.tab.is_some() {
            return Err(Error::InvalidRef("Reference does not name a workspace"));
        }
        Ok(self.workspace)
    }

    pub(crate) fn into_pane(self) -> Result<Pane, Error> {
        self.pane
            .ok_or(Error::InvalidRef("Reference does not name a pane"))
    }
}

#[derive(Debug, Default, Serialize)]
pub(crate) struct LayoutChange {
    pub(crate) tabs: Vec<Tab>,
    pub(crate) panes: Vec<Pane>,
    pub(crate) removed_tabs: Vec<Tab>,
    pub(crate) removed_panes: Vec<Pane>,
}

fn serialize_timestamp<S: Serializer>(
    timestamp: &DateTime<Utc>,
    serializer: S,
) -> Result<S::Ok, S::Error> {
    let precision = if timestamp.timestamp_subsec_micros() == 0 {
        SecondsFormat::Secs
    } else {
        SecondsFormat::Micros
    };
    serializer.serialize_str(&timestamp.to_rfc3339_opts(precision, false))
}
