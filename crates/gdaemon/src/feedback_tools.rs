//! Dormant MCP family for the feedback review store.

use std::sync::Arc;

use gobby_core::mcp::{ToolCaller, ToolContext, ToolDefinition, ToolError, ToolFamily, ToolServer};
use gobby_obs::feedback::{
    FeedbackError, FeedbackReadScope, FeedbackReviewService, ReviewerIdentity,
};
use serde::Deserialize;
use serde_json::{Value, json};
use uuid::Uuid;

const ASSIGNED_REQUIRED: &str = "An assigned reviewer session is required";

pub struct FeedbackTools(Arc<FeedbackReviewService>);

impl FeedbackTools {
    pub fn new(service: FeedbackReviewService) -> Self {
        Self(Arc::new(service))
    }
}

#[derive(Deserialize)]
struct PageArgs {
    run_id: String,
    #[serde(default)]
    offset: usize,
    #[serde(default = "page_size")]
    limit: i64,
}

const fn page_size() -> i64 {
    50
}

#[derive(Deserialize)]
struct SubmitArgs {
    run_id: String,
    findings: Value,
    summary_md: String,
}

impl ToolFamily for FeedbackTools {
    fn server(&self) -> ToolServer {
        let submit = self.0.clone();
        ToolServer::new(
            "gobby-feedback",
            "Session feedback review tools",
            vec![
                self.page_tool(false),
                self.page_tool(true),
                ToolDefinition::from_input_schema(
                    "submit_review",
                    "Submit validated findings for task creation and save the Markdown review report.",
                    json!({"type":"object","properties":{
                        "run_id":{"type":"string"},
                        "findings":{"type":"object"},
                        "summary_md":{"type":"string"}
                    },"required":["run_id","findings","summary_md"]}),
                    move |context, input| {
                        let service = submit.clone();
                        async move { submit_review(&service, &context, input).await }
                    },
                ),
            ],
        )
    }
}

impl FeedbackTools {
    fn page_tool(&self, results: bool) -> ToolDefinition {
        let service = self.0.clone();
        let (name, description) = if results {
            (
                "get_review_results",
                "Read a page of feedback review results.",
            )
        } else {
            (
                "get_review_observations",
                "Read a page of frozen feedback observations.",
            )
        };
        ToolDefinition::from_input_schema(
            name,
            description,
            json!({"type":"object","properties":{
                "run_id":{"type":"string"},
                "offset":{"type":"integer","default":0},
                "limit":{"type":"integer","default":50}
            },"required":["run_id"]}),
            move |context, input| {
                let service = service.clone();
                async move { read_page(&service, &context, input, results).await }
            },
        )
        .read_only(true)
    }
}

fn reviewer(context: &ToolContext) -> Option<ReviewerIdentity> {
    let Some(ToolCaller::Agent {
        session_id,
        project_id,
        agent_run_id: Some(agent_run_id),
        ..
    }) = context.caller.as_ref()
    else {
        return None;
    };
    Some(ReviewerIdentity {
        session_id: session_id.parse().ok()?,
        agent_run_id: agent_run_id.parse().ok()?,
        project_id: project_id.parse().ok()?,
        machine_id: context.caller_machine.as_deref()?.parse().ok()?,
    })
}

async fn read_page(
    service: &FeedbackReviewService,
    context: &ToolContext,
    input: Value,
    results: bool,
) -> Result<Value, ToolError> {
    let scope = match context.caller {
        Some(ToolCaller::ApiKey { .. } | ToolCaller::Browser { .. }) => FeedbackReadScope::Operator,
        _ => FeedbackReadScope::Assigned(
            reviewer(context)
                .ok_or_else(|| ToolError::InvalidArguments(ASSIGNED_REQUIRED.into()))?,
        ),
    };
    let args: PageArgs = serde_json::from_value(input)
        .map_err(|_| ToolError::InvalidArguments("Invalid feedback page arguments".into()))?;
    let run_id = parse_run(&args.run_id)?;
    let result = if results {
        service
            .visible_results_page(scope, run_id, args.offset, args.limit)
            .await
    } else {
        service
            .visible_observations_page(scope, run_id, args.offset, args.limit)
            .await
    };
    let mut result = result.map_err(|error| match error {
        FeedbackError::Invalid(message) => ToolError::InvalidArguments(message),
        _ => ToolError::Failed {
            code: "FEEDBACK_UNAVAILABLE".into(),
            message: "Feedback review is unavailable".into(),
        },
    })?;
    // The REST MCP wrapper keeps a partial run's error and marks that reply unsuccessful.
    if !result["error"].is_null() {
        result["success"] = json!(false);
    }
    Ok(result)
}

async fn submit_review(
    service: &FeedbackReviewService,
    context: &ToolContext,
    input: Value,
) -> Result<Value, ToolError> {
    let Some(reviewer) = reviewer(context) else {
        return Ok(failure(ASSIGNED_REQUIRED));
    };
    let args: SubmitArgs = serde_json::from_value(input)
        .map_err(|_| ToolError::InvalidArguments("Invalid feedback submission arguments".into()))?;
    let id = parse_run(&args.run_id)?;
    if !args.findings.is_object() {
        return Ok(failure("Feedback findings must be an object"));
    }
    Ok(
        match service
            .submit_assigned_review(id, reviewer, args.findings, &args.summary_md)
            .await
        {
            Ok(result) => result,
            Err(FeedbackError::Invalid(message))
                if message == format!("Unknown feedback review run: {id}") =>
            {
                failure(&message)
            }
            Err(FeedbackError::Invalid(message))
                if message == "Feedback review was already submitted" =>
            {
                failure(&message)
            }
            Err(_) => failure("Feedback review submission was refused"),
        },
    )
}

fn parse_run(value: &str) -> Result<Uuid, ToolError> {
    value
        .parse()
        .map_err(|_| ToolError::InvalidArguments("Invalid feedback review run id".into()))
}

fn failure(error: &str) -> Value {
    json!({"success": false, "error": error})
}
