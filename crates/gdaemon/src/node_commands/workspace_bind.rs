//! Wire types for binding a session workspace on the node.

use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize, Serializer};
use uuid::Uuid;

use super::{CommandTag, positive_u64};
use crate::agent_workspaces::{valid_component, valid_project_name};

literal_string!(WorkspaceBindName, "workspace.bind");

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceBindCommand {
    #[serde(rename = "type")]
    pub frame_type: CommandTag,
    #[serde(deserialize_with = "positive_u64")]
    pub v: u64,
    pub request_id: Uuid,
    pub command: WorkspaceBindName,
    pub payload: WorkspaceBindPayload,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "WorkspaceBindFields")]
pub struct WorkspaceBindPayload {
    pub project_id: Uuid,
    pub project_name: String,
    pub definition: String,
    pub session_id: Uuid,
    pub session_seq: u64,
    pub persistent: bool,
    pub fence: Option<u64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct WorkspaceBindFields {
    project_id: Uuid,
    project_name: String,
    definition: String,
    session_id: Uuid,
    session_seq: u64,
    persistent: bool,
    #[serde(deserialize_with = "Option::deserialize")]
    fence: Option<u64>,
}

impl TryFrom<WorkspaceBindFields> for WorkspaceBindPayload {
    type Error = &'static str;

    fn try_from(fields: WorkspaceBindFields) -> Result<Self, Self::Error> {
        if !valid_project_name(&fields.project_name) {
            return Err("project_name must be a valid workspace component");
        }
        if !valid_component(&fields.definition, false) {
            return Err("definition must be a valid workspace component");
        }
        if fields.session_seq == 0 {
            return Err("session_seq must be positive");
        }
        match (fields.persistent, fields.fence) {
            (false, Some(_)) => return Err("fence must be null for a non-persistent workspace"),
            (true, None | Some(0)) => {
                return Err("fence must be positive for a persistent workspace");
            }
            _ => {}
        }
        if fields.persistent && fields.definition == "default" {
            return Err("the default definition cannot be persistent");
        }
        Ok(Self {
            project_id: fields.project_id,
            project_name: fields.project_name,
            definition: fields.definition,
            session_id: fields.session_id,
            session_seq: fields.session_seq,
            persistent: fields.persistent,
            fence: fields.fence,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkspaceBindResult {
    pub path: String,
}
