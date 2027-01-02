use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt::Write as _;

use chrono::{DateTime, SecondsFormat, Utc};
use gobby_core::postgres_pool::TransactionError;
use serde::{Deserialize, Serialize, Serializer};
use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory};
use uuid::Uuid;

use super::layout::Layout;
use crate::repository::RepositoryError;

// Match the quote selection and Python printability rules in gruntime/src/pystr.rs.
pub(super) fn python_repr(value: &str) -> String {
    let quote = if value.contains('\'') && !value.contains('"') {
        '"'
    } else {
        '\''
    };
    let mut output = String::with_capacity(value.len() + 2);
    output.push(quote);
    for character in value.chars() {
        match character {
            '\\' => output.push_str("\\\\"),
            '\t' => output.push_str("\\t"),
            '\n' => output.push_str("\\n"),
            '\r' => output.push_str("\\r"),
            other if other == quote => {
                output.push('\\');
                output.push(other);
            }
            other
                if other == ' '
                    || !matches!(
                        other.general_category_group(),
                        GeneralCategoryGroup::Other | GeneralCategoryGroup::Separator
                    ) =>
            {
                output.push(other)
            }
            other => {
                let code = u32::from(other);
                // Writing to a String cannot fail.
                let _ = match code {
                    0..=0xff => write!(output, "\\x{code:02x}"),
                    0x100..=0xffff => write!(output, "\\u{code:04x}"),
                    _ => write!(output, "\\U{code:08x}"),
                };
            }
        }
    }
    output.push(quote);
    output
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error("{0}")]
    NotFound(Cow<'static, str>),
    #[error("{0}")]
    InvalidRef(Cow<'static, str>),
    #[error("{0}")]
    InvalidOp(Cow<'static, str>),
    #[error("{0}")]
    Busy(Cow<'static, str>),
    // Native serde conversion has no Python storage-error equivalent.
    #[error("Workspace row encoding failed")]
    Encoding(#[from] serde_json::Error),
    // Keep the original SQL error internal under S4.
    #[error("Workspace database operation failed")]
    Database(#[source] Box<TransactionError>),
}

impl From<TransactionError> for Error {
    fn from(error: TransactionError) -> Self {
        if matches!(&error, TransactionError::Server(source)
            if source.code().is_some_and(|code| code.code() == "23503"))
        {
            // workspace_contract.py:123–127 maps foreign keys to not_found. S4
            // substitutes a fixed reason for the server's SQL diagnostics.
            return Self::NotFound("A referenced workspace row does not exist".into());
        }
        Self::Database(Box::new(error))
    }
}

impl From<RepositoryError> for Error {
    fn from(error: RepositoryError) -> Self {
        match error {
            RepositoryError::Database(error) => error.into(),
            RepositoryError::Encoding(error) => error.into(),
        }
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
    pub(super) node: Node,
}

pub(super) struct Node {
    pub(super) id: Uuid,
    pub(super) reference: Option<i32>,
    pub(super) hostname: Option<String>,
}

impl Target {
    pub(crate) fn require_local(self, local_machine: Uuid) -> Result<Self, Error> {
        if self.node.id != local_machine {
            let name = self.node.reference.map_or_else(
                || self.node.id.to_string(),
                |reference| reference.to_string(),
            );
            let hostname = self
                .node
                .hostname
                .as_deref()
                .filter(|name| !name.is_empty());
            let hostname = hostname.unwrap_or("unnamed");
            // workspace_contract.py:157–164
            return Err(Error::InvalidOp(
                format!("Workspace ops on node {name} ({hostname}) run on that node").into(),
            ));
        }
        Ok(self)
    }

    pub(crate) fn into_workspace(self, reference: &str) -> Result<Workspace, Error> {
        if self.tab.is_some() {
            // workspace_contract.py:139–142
            return Err(Error::InvalidRef(
                format!("{} does not name a workspace", python_repr(reference)).into(),
            ));
        }
        Ok(self.workspace)
    }

    pub(crate) fn into_tab(self, reference: &str) -> Result<Tab, Error> {
        match self {
            // workspace_contract.py:145–148
            Self {
                tab: Some(tab),
                pane: None,
                ..
            } => Ok(tab),
            _ => Err(Error::InvalidRef(
                format!("{} does not name a tab", python_repr(reference)).into(),
            )),
        }
    }

    pub(crate) fn into_pane(self, reference: &str) -> Result<Pane, Error> {
        // workspace_contract.py:151–154
        self.pane.ok_or_else(|| {
            Error::InvalidRef(format!("{} does not name a pane", python_repr(reference)).into())
        })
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
