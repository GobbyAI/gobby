//! Field declarations of `AgentDefinitionBody` and its nested models, in Python declaration
//! order (`workflows/agent_models.py:61-316`, `workflows/definitions.py:693-773`).

use super::rules::{Coerce, FieldCheck, ModelCheck, ModelPre};
use super::rules::{IMPLEMENTATION_DOMAINS, TASK_CATEGORIES};

/// A pydantic field type over JSON input.
pub(super) enum Ty {
    /// `str` or `StrictStr`; both refuse every non-string JSON value.
    Str,
    /// `StrictStr` with `min_length=1`.
    StrMin1,
    StrictBool,
    /// Lax `bool`.
    LaxBool,
    /// Lax `float`.
    LaxFloat,
    /// Lax `PositiveInt`.
    PositiveInt,
    Literal(&'static [&'static str]),
    List(&'static Ty),
    /// `list[...]` with `min_length=1`.
    ListMin1(&'static Ty),
    /// `dict[str, Any]`.
    Dict,
    /// `dict[str, Model]`.
    DictOf(&'static Ty),
    Optional(&'static Ty),
    Model(&'static Model),
    /// `list[str] | Literal["all"]`.
    ListOrAll,
}

/// The value pydantic uses for an absent field.
pub(super) enum Absent {
    Required,
    Null,
    Bool(bool),
    Str(&'static str),
    Float(f64),
    Strs(&'static [&'static str]),
    EmptyList,
    EmptyDict,
    /// The nested model built from no input.
    Empty(&'static Model),
}

pub(super) struct Field {
    pub(super) name: &'static str,
    pub(super) ty: Ty,
    pub(super) absent: Absent,
    pub(super) coerce: Option<Coerce>,
    pub(super) check: Option<FieldCheck>,
}

pub(super) struct Model {
    pub(super) name: &'static str,
    /// The model's own `extra="forbid"`; generic CRUD forbids extras on every model.
    pub(super) forbid: bool,
    pub(super) pre: Option<ModelPre>,
    pub(super) fields: &'static [Field],
    pub(super) checks: &'static [ModelCheck],
}

const fn field(name: &'static str, ty: Ty, absent: Absent) -> Field {
    Field {
        name,
        ty,
        absent,
        coerce: None,
        check: None,
    }
}

const fn coerced(name: &'static str, ty: Ty, absent: Absent, coerce: Coerce) -> Field {
    Field {
        name,
        ty,
        absent,
        coerce: Some(coerce),
        check: None,
    }
}

const fn checked(name: &'static str, ty: Ty, absent: Absent, check: FieldCheck) -> Field {
    Field {
        name,
        ty,
        absent,
        coerce: None,
        check: Some(check),
    }
}

static STR: Ty = Ty::Str;
static STR_MIN1: Ty = Ty::StrMin1;
static STRS: Ty = Ty::List(&STR);
static DICT: Ty = Ty::Dict;
static SURFACE: Ty = Ty::Literal(&["spawn", "persona"]);
static SEND_TARGET: Ty = Ty::Literal(&["global", "project", "parent", "session", "agent"]);
static CHECKOUT_MODE: Ty = Ty::Literal(&["none", "worktree", "clone", "inherit"]);
static MCP_ERROR_POLICY: Ty = Ty::Literal(&["stay"]);
static SELECTOR_TY: Ty = Ty::Model(&SELECTOR);
static STEP_TY: Ty = Ty::Model(&STEP);
static TRANSITION_TY: Ty = Ty::Model(&TRANSITION);
static FALLBACK_TY: Ty = Ty::Model(&FALLBACK);
static ATTESTATION_KIND_TY: Ty = Ty::Model(&ATTESTATION_KIND);
static STEP_WORKFLOW_TY: Ty = Ty::Model(&STEP_WORKFLOW);

static SELECTOR: Model = Model {
    name: "AgentSelector",
    forbid: false,
    pre: None,
    fields: &[
        field("include", Ty::List(&STR), Absent::Strs(&["*"])),
        field("exclude", Ty::List(&STR), Absent::EmptyList),
    ],
    checks: &[],
};

pub(super) static WORKFLOWS: Model = Model {
    name: "AgentWorkflows",
    forbid: false,
    pre: None,
    fields: &[
        field("pipeline", Ty::Optional(&STR), Absent::Null),
        field("rules", Ty::List(&STR), Absent::EmptyList),
        field("rule_selectors", Ty::Model(&SELECTOR), Absent::Required),
        field(
            "variable_selectors",
            Ty::Optional(&SELECTOR_TY),
            Absent::Null,
        ),
        field("skill_selectors", Ty::Optional(&SELECTOR_TY), Absent::Null),
        field("skill_format", Ty::Optional(&STR), Absent::Null),
        field("variables", Ty::Dict, Absent::EmptyDict),
    ],
    checks: &[],
};

pub(super) static STEP_WORKFLOW: Model = Model {
    name: "AgentStepWorkflowBody",
    forbid: false,
    pre: None,
    fields: &[
        field("variables", Ty::Dict, Absent::EmptyDict),
        field("exit_condition", Ty::Optional(&STR), Absent::Null),
        field("steps", Ty::ListMin1(&STEP_TY), Absent::Required),
    ],
    checks: &[],
};

static TRANSITION: Model = Model {
    name: "WorkflowTransition",
    forbid: false,
    pre: None,
    fields: &[
        field("to", Ty::Str, Absent::Required),
        field("when", Ty::Str, Absent::Required),
        field("on_transition", Ty::List(&DICT), Absent::EmptyList),
    ],
    checks: &[],
};

pub(super) static PROTOCOL: Model = Model {
    name: "SeatMessageProtocol",
    forbid: true,
    pre: None,
    fields: &[
        field("report_prefixes", Ty::Optional(&STRS), Absent::Null),
        field("report_step", Ty::Optional(&STR), Absent::Null),
        field("consensus_pattern", Ty::Optional(&STR), Absent::Null),
        field("consensus_step", Ty::Optional(&STR), Absent::Null),
        field("withdrawal_step", Ty::Optional(&STR), Absent::Null),
        field("consensus_event", Ty::Optional(&STR), Absent::Null),
        field("withdrawal_event", Ty::Optional(&STR), Absent::Null),
    ],
    checks: &[ModelCheck::Protocol],
};

static STEP: Model = Model {
    name: "WorkflowStep",
    forbid: false,
    pre: None,
    fields: &[
        field("name", Ty::Str, Absent::Required),
        field("description", Ty::Optional(&STR), Absent::Null),
        field("status_message", Ty::Optional(&STR), Absent::Null),
        field("idle", Ty::LaxBool, Absent::Bool(false)),
        field("on_enter", Ty::List(&DICT), Absent::EmptyList),
        field("allowed_tools", Ty::ListOrAll, Absent::Str("all")),
        field("blocked_tools", Ty::List(&STR), Absent::EmptyList),
        field("allowed_mcp_tools", Ty::ListOrAll, Absent::Str("all")),
        field("blocked_mcp_tools", Ty::List(&STR), Absent::EmptyList),
        field("transitions", Ty::List(&TRANSITION_TY), Absent::EmptyList),
        field("exit_when", Ty::Optional(&STR), Absent::Null),
        field("on_exit", Ty::List(&DICT), Absent::EmptyList),
        checked(
            "on_mcp_before",
            Ty::List(&DICT),
            Absent::EmptyList,
            FieldCheck::MessageProtocols,
        ),
        checked(
            "on_mcp_success",
            Ty::List(&DICT),
            Absent::EmptyList,
            FieldCheck::MessageProtocols,
        ),
        checked(
            "on_mcp_error",
            Ty::List(&DICT),
            Absent::EmptyList,
            FieldCheck::MessageProtocols,
        ),
        field(
            "mcp_error_policy",
            Ty::Optional(&MCP_ERROR_POLICY),
            Absent::Null,
        ),
    ],
    checks: &[],
};

static PROMPTS: Model = Model {
    name: "AgentPromptBlocks",
    forbid: true,
    pre: None,
    fields: &[
        checked(
            "persona",
            Ty::Optional(&STR),
            Absent::Null,
            FieldCheck::NonBlankPrompt,
        ),
        checked(
            "agent",
            Ty::Optional(&STR),
            Absent::Null,
            FieldCheck::NonBlankPrompt,
        ),
    ],
    checks: &[],
};

static ATTESTATION_KIND: Model = Model {
    name: "AttestationKind",
    forbid: true,
    pre: None,
    fields: &[
        field("allowed_results", Ty::ListMin1(&STR), Absent::Required),
        field("guidance", Ty::StrMin1, Absent::Required),
    ],
    checks: &[],
};

static FALLBACK: Model = Model {
    name: "AgentModelFallback",
    forbid: true,
    pre: None,
    fields: &[
        field("provider", Ty::StrMin1, Absent::Required),
        field("model", Ty::StrMin1, Absent::Required),
        field("reasoning_effort", Ty::Optional(&STR_MIN1), Absent::Null),
    ],
    checks: &[],
};

static TASK_SCOPE: Model = Model {
    name: "AgentTaskScope",
    forbid: true,
    pre: None,
    fields: &[
        field("task_types", Ty::Optional(&STRS), Absent::Null),
        field("categories", Ty::Optional(&STRS), Absent::Null),
        field("own_claim_only", Ty::StrictBool, Absent::Bool(false)),
        field("assigned_only", Ty::StrictBool, Absent::Bool(false)),
    ],
    checks: &[],
};

pub(super) static AGENT_BODY: Model = Model {
    name: "AgentDefinitionBody",
    forbid: false,
    pre: Some(ModelPre::AgentBody),
    fields: &[
        field("name", Ty::Str, Absent::Required),
        field("description", Ty::Optional(&STR), Absent::Null),
        field("version", Ty::Optional(&STR), Absent::Null),
        field("sources", Ty::Optional(&STRS), Absent::Null),
        coerced(
            "surfaces",
            Ty::List(&SURFACE),
            Absent::Strs(&["spawn"]),
            Coerce::Surfaces,
        ),
        field("prompts", Ty::Model(&PROMPTS), Absent::Empty(&PROMPTS)),
        field(
            "execution_mode",
            Ty::Literal(&["one_shot", "interactive"]),
            Absent::Str("one_shot"),
        ),
        field(
            "idle_ttl_seconds",
            Ty::Optional(&Ty::PositiveInt),
            Absent::Null,
        ),
        field("provider", Ty::Str, Absent::Str("inherit")),
        field("model", Ty::Optional(&STR), Absent::Null),
        coerced(
            "reasoning_effort",
            Ty::Optional(&STR),
            Absent::Null,
            Coerce::ReasoningEffort,
        ),
        field(
            "reasoning_required",
            Ty::Optional(&Ty::StrictBool),
            Absent::Null,
        ),
        field("fallback_agent", Ty::Optional(&STR), Absent::Null),
        field("fallbacks", Ty::List(&FALLBACK_TY), Absent::EmptyList),
        field("api_base", Ty::Optional(&STR), Absent::Null),
        field("api_token", Ty::Optional(&STR), Absent::Null),
        field(
            "network",
            Ty::Literal(&["none", "trusted"]),
            Absent::Str("none"),
        ),
        field(
            "prewarm_pre_commit_store",
            Ty::StrictBool,
            Absent::Bool(true),
        ),
        field(
            "checkout_mode",
            Ty::Optional(&CHECKOUT_MODE),
            Absent::Str("inherit"),
        ),
        field("base_branch", Ty::Str, Absent::Str("inherit")),
        field("timeout", Ty::LaxFloat, Absent::Float(0.0)),
        field("persistent_workspace", Ty::StrictBool, Absent::Bool(false)),
        field(
            "read_all_agent_workspaces",
            Ty::StrictBool,
            Absent::Bool(false),
        ),
        field("workflows", Ty::Model(&WORKFLOWS), Absent::Required),
        field("enabled", Ty::LaxBool, Absent::Bool(true)),
        checked(
            "spawnable_agents",
            Ty::List(&STR),
            Absent::EmptyList,
            FieldCheck::SpawnWildcard,
        ),
        field("resumable_team_agents", Ty::List(&STR), Absent::EmptyList),
        field("reviews", Ty::List(&STR), Absent::EmptyList),
        field("blocked_tools", Ty::List(&STR), Absent::EmptyList),
        field("blocked_mcp_tools", Ty::List(&STR), Absent::EmptyList),
        field(
            "send_message_targets",
            Ty::List(&SEND_TARGET),
            Absent::Strs(&["parent"]),
        ),
        field("operator_messaging", Ty::StrictBool, Absent::Bool(false)),
        field("communications_admin", Ty::StrictBool, Absent::Bool(false)),
        checked(
            "capabilities",
            Ty::List(&STR),
            Absent::EmptyList,
            FieldCheck::CapabilitiesWildcard,
        ),
        field(
            "direct_integration_commit_paths",
            Ty::List(&STR),
            Absent::EmptyList,
        ),
        checked(
            "task_categories",
            Ty::List(&STR),
            Absent::EmptyList,
            FieldCheck::Routing(TASK_CATEGORIES),
        ),
        checked(
            "implementation_domains",
            Ty::List(&STR),
            Absent::EmptyList,
            FieldCheck::Routing(IMPLEMENTATION_DOMAINS),
        ),
        field(
            "message_sender_capabilities",
            Ty::List(&STR),
            Absent::EmptyList,
        ),
        field("spawner_capabilities", Ty::List(&STR), Absent::EmptyList),
        field(
            "monitor_report_recipients",
            Ty::List(&STR),
            Absent::EmptyList,
        ),
        field("task_attestation_writes", Ty::List(&STR), Absent::EmptyList),
        field(
            "task_attestation_scope",
            Ty::Model(&TASK_SCOPE),
            Absent::Empty(&TASK_SCOPE),
        ),
        field(
            "task_attestation_kinds",
            Ty::DictOf(&ATTESTATION_KIND_TY),
            Absent::EmptyDict,
        ),
        field(
            "task_close_scope",
            Ty::Model(&TASK_SCOPE),
            Absent::Empty(&TASK_SCOPE),
        ),
        field(
            "task_land_scope",
            Ty::Model(&TASK_SCOPE),
            Absent::Empty(&TASK_SCOPE),
        ),
        field(
            "task_claim_scope",
            Ty::Model(&TASK_SCOPE),
            Absent::Empty(&TASK_SCOPE),
        ),
        field(
            "respect_task_protections",
            Ty::StrictBool,
            Absent::Bool(false),
        ),
        field("supplemental_review", Ty::StrictBool, Absent::Bool(false)),
        field(
            "step_workflow",
            Ty::Optional(&STEP_WORKFLOW_TY),
            Absent::Null,
        ),
    ],
    checks: &[ModelCheck::IdleTtl, ModelCheck::SurfacePrompts],
};
