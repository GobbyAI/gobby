//! Native CLI transports. Only Gobby's managed executor sees the checkout.

mod process;

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io;

use gobby_core::ai::generation::StopReason;
use gobby_core::route_family::BoxFut;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use super::claude::{
    ClaudeToolChatAnswer, ClaudeToolChatCompletion, ClaudeToolChatRequest, ClaudeToolChatSession,
    run_claude_tool_chat,
};
use super::codex::{CodexToolChatRequest, run_codex_tool_chat};
use super::droid::{
    DroidToolChatRequest, DroidToolChatStream, FACTORY_API_VERSION, FACTORY_PROTOCOL_VERSION,
    protocol_supported, run_initialized_stream,
};
use super::mcp_server::ToolRuntimeMcpServer;
use crate::llm::chat::{ChatBinding, ChatCompletion, ManagedChatRun};
use crate::llm::generation::{CapabilityUnavailable, GenerationError};

use process::{Launch, Rpc, finish, invalid};

/// Run the selected provider in a neutral directory with a run-local tool channel.
pub fn dispatch(
    run: &ManagedChatRun,
    selected: ChatBinding,
) -> BoxFut<'_, Result<ChatCompletion, GenerationError>> {
    Box::pin(async move {
        let launch = Launch::prepare(&selected.binding.provider)
            .await
            .map_err(|error| provider_error(&selected, &error))?;
        let result = match selected.binding.provider.as_str() {
            "claude" => claude(run, &selected, &launch).await,
            "codex" => codex(run, &selected, &launch).await,
            "droid" => droid(run, &selected, &launch).await,
            "grok" => grok(run, &selected, &launch).await,
            _ => Err(io::Error::new(
                io::ErrorKind::NotFound,
                "CLI chat transport unavailable",
            )),
        };
        result.map_err(|error| provider_error(&selected, &error))
    })
}

fn provider_error(selected: &ChatBinding, error: &io::Error) -> GenerationError {
    // CLI or RPC output can contain provider credentials and MCP authorization.
    if error.kind() == io::ErrorKind::NotFound {
        GenerationError::Unavailable(CapabilityUnavailable {
            provider: Some(selected.binding.provider.clone()),
            model: explicit_model(selected),
            reason: Some("CLI chat transport unavailable".into()),
        })
    } else {
        GenerationError::Failed("CLI tool chat exchange failed".into())
    }
}

fn completion(
    selected: &ChatBinding,
    text: String,
    turns: usize,
    calls: usize,
    reason: StopReason,
) -> ChatCompletion {
    ChatCompletion {
        text: if reason.is_completed() {
            text
        } else {
            String::new()
        },
        model: selected.model.clone(),
        tool_use_count: calls,
        turns,
        tools: BTreeMap::new(),
        adapter_style: selected.binding.adapter_style.value().into(),
        stop_reason: Some(reason.as_str().into()),
        usage: None,
        applied_reasoning_effort: selected.reasoning_effort.clone(),
    }
}

fn args(values: &[&str]) -> Vec<OsString> {
    values.iter().map(OsString::from).collect()
}

async fn codex(
    run: &ManagedChatRun,
    selected: &ChatBinding,
    launch: &Launch,
) -> io::Result<ChatCompletion> {
    let mut child = launch
        .spawn(args(&[
            "-c",
            "features.shell_tool=false",
            "-c",
            "features.unified_exec=false",
            "-c",
            "features.shell_snapshot=false",
            "-c",
            "features.multi_agent=false",
            "-c",
            "features.hooks=false",
            "-c",
            "features.apps=false",
            "-c",
            "features.goals=false",
            "-c",
            "web_search=\"disabled\"",
            "app-server",
        ]))
        .await?;
    let result = async {
        let mut rpc = Rpc::new(&mut child)?;
        rpc.request(&json!({
            "jsonrpc":"2.0", "id":0, "method":"initialize", "params":{
                "clientInfo":{"name":"gobby-daemon","title":"Gobby Daemon","version":env!("CARGO_PKG_VERSION")},
                "capabilities":{"experimentalApi":true}
            }
        })).await?;
        rpc.send(&json!({"jsonrpc":"2.0", "method":"initialized", "params":{}})).await?;
        let (outbound, outgoing) = mpsc::channel(8);
        let (incoming, inbound) = mpsc::channel(8);
        let request = CodexToolChatRequest {
            prompt: run.request.prompt.clone(),
            system_prompt: run.request.system_prompt.clone(),
            project_path: None,
            model: explicit_model(selected),
            reasoning_effort: selected.reasoning_effort.clone(),
            limits: run.limits,
        };
        let outcome = tokio::select! {
            biased;
            outcome = run_codex_tool_chat(run.executor.clone(), request, outbound, inbound) => outcome?,
            result = rpc.bridge(outgoing, incoming, Ok, Ok) => {
                result?;
                return Err(invalid("Codex exchange closed before completion"));
            }
        };
        Ok(completion(selected, outcome.text, outcome.turns, outcome.calls_used, outcome.stop_reason))
    }.await;
    finish(child, result).await
}

async fn claude(
    run: &ManagedChatRun,
    selected: &ChatBinding,
    launch: &Launch,
) -> io::Result<ChatCompletion> {
    let request = ClaudeToolChatRequest {
        prompt: run.request.prompt.clone(),
        system_prompt: run.request.system_prompt.clone(),
        model: explicit_model(selected),
        reasoning_effort: selected.reasoning_effort.clone(),
        limits: run.limits,
    };
    let outcome = run_claude_tool_chat(run.executor.clone(), request, |session| {
        claude_exchange(launch, session)
    })
    .await?;
    let mut result = completion(
        selected,
        outcome.answer.text,
        outcome.answer.turns.unwrap_or(0),
        outcome.calls_used,
        outcome.stop_reason,
    );
    if let Some(model) = outcome.answer.model {
        result.model = model;
    }
    result.usage = outcome
        .answer
        .usage
        .and_then(|usage| serde_json::to_value(usage).ok())
        .and_then(|value| value.as_object().cloned());
    Ok(result)
}

async fn claude_exchange(
    launch: &Launch,
    session: ClaudeToolChatSession,
) -> io::Result<ClaudeToolChatCompletion> {
    let config = json!({"mcpServers":{session.server_name:{
        "type":"http", "url":mcp_url(session.address),
        "headers":{"Authorization":session.authorization_header()},
    }}});
    let config = launch
        .write_private("mcp.json", serde_json::to_vec(&config)?)
        .await?;
    let mut command = args(&[
        "--print",
        "--output-format",
        "json",
        "--strict-mcp-config",
        "--mcp-config",
    ]);
    command.push(config.into_os_string());
    command.extend(args(&[
        "--setting-sources=",
        "--tools=",
        "--permission-mode",
        "dontAsk",
        "--no-session-persistence",
        "--allowedTools",
    ]));
    command.push(session.allowed_tools.join(",").into());
    let request = session.request;
    if let Some(model) = request.model.as_deref() {
        command.push(format!("--model={model}").into());
    }
    if let Some(effort) = request
        .reasoning_effort
        .as_deref()
        .filter(|effort| *effort != "auto")
    {
        command.push(format!("--effort={effort}").into());
    }
    if let Some(turns) = request.limits.max_turns {
        command.push(format!("--max-turns={turns}").into());
    }
    if let Some(system) = request
        .system_prompt
        .as_deref()
        .filter(|system| !system.is_empty())
    {
        let path = launch
            .write_private("system.txt", system.as_bytes().to_vec())
            .await?;
        command.push("--system-prompt-file".into());
        command.push(path.into_os_string());
    }
    let (exited, output) = launch.output(command, request.prompt.as_bytes()).await?;
    let result: Value = serde_json::from_slice(&output)?;
    if result["subtype"] == "error_max_turns" {
        return Ok(ClaudeToolChatCompletion::MaxTurns);
    }
    let text = result["result"]
        .as_str()
        .filter(|text| !text.trim().is_empty())
        .filter(|_| exited && result["subtype"] == "success" && result["is_error"] == false)
        .ok_or_else(|| invalid("Claude did not return an answer"))?;
    Ok(ClaudeToolChatCompletion::Answer(ClaudeToolChatAnswer {
        text: text.into(),
        model: result["model"].as_str().map(str::to_owned),
        turns: count(&result["num_turns"]),
        usage: result
            .get("usage")
            .cloned()
            .and_then(|value| serde_json::from_value(value).ok()),
        ..ClaudeToolChatAnswer::default()
    }))
}

async fn droid(
    run: &ManagedChatRun,
    selected: &ChatBinding,
    launch: &Launch,
) -> io::Result<ChatCompletion> {
    let server = ToolRuntimeMcpServer::start(run.executor.clone(), run.limits).await?;
    let mut child = launch
        .spawn(args(&[
            "exec",
            "--input-format",
            "stream-jsonrpc",
            "--output-format",
            "stream-jsonrpc",
        ]))
        .await?;
    let result = async {
        let mut rpc = Rpc::new(&mut child)?;
        initialize_droid(&mut rpc, launch, selected, &server).await?;
        let request = DroidToolChatRequest {
            prompt: run.request.prompt.clone(),
            system_prompt: run.request.system_prompt.clone(),
            limits: run.limits,
        };
        let (outbound, outgoing) = mpsc::channel::<String>(8);
        let (incoming, inbound) = mpsc::channel::<String>(8);
        let outcome = tokio::select! {
            biased;
            outcome = run_initialized_stream(server, request, DroidToolChatStream { outbound, inbound }) => outcome?,
            result = rpc.bridge(
                outgoing, incoming,
                |frame| serde_json::from_str(&frame).map_err(io::Error::other),
                |frame| serde_json::to_string(&frame).map_err(io::Error::other),
            ) => {
                result?;
                return Err(invalid("Droid exchange closed before completion"));
            }
        };
        Ok(completion(selected, outcome.text, outcome.turns, outcome.calls_used, outcome.stop_reason))
    }.await;
    finish(child, result).await
}

async fn initialize_droid(
    rpc: &mut Rpc,
    launch: &Launch,
    selected: &ChatBinding,
    server: &ToolRuntimeMcpServer,
) -> io::Result<()> {
    let mut params = json!({
        "machineId":"gobby-tool-chat",
        "cwd":launch.cwd(),
        "mcpServers":[{
            "type":"http", "name":"gobby-tool-loop", "url":mcp_url(server.address()),
            "headers":[{"name":"Authorization", "value":server.authorization_header()}],
        }],
        "skipPermissionsUnsafe":false,
    });
    if let Some(model) = explicit_model(selected) {
        params["modelId"] = json!(model);
    }
    if let Some(effort) = selected
        .reasoning_effort
        .as_deref()
        .filter(|effort| *effort != "auto")
    {
        params["reasoningEffort"] = json!(effort);
    }
    droid_request(rpc, "init", "droid.initialize_session", params).await?;
    let catalog = droid_request(rpc, "catalog", "droid.list_tools", json!({})).await?;
    let native_ids = catalog["tools"]
        .as_array()
        .ok_or_else(|| invalid("Droid omitted its tool catalog"))?
        .iter()
        .map(|tool| {
            tool["id"]
                .as_str()
                .ok_or_else(|| invalid("Droid omitted a tool identifier"))
        })
        .collect::<io::Result<Vec<_>>>()?;
    droid_request(
        rpc,
        "disable",
        "droid.update_session_settings",
        json!({"enabledToolIds":[], "disabledToolIds":native_ids}),
    )
    .await?;
    let catalog = droid_request(rpc, "verify", "droid.list_tools", json!({})).await?;
    if catalog["tools"]
        .as_array()
        .is_none_or(|tools| tools.iter().any(|tool| tool["currentlyAllowed"] != false))
    {
        return Err(invalid("Droid native tools could not be disabled"));
    }
    Ok(())
}

async fn droid_request(rpc: &mut Rpc, id: &str, method: &str, params: Value) -> io::Result<Value> {
    rpc.send(&json!({
        "jsonrpc":"2.0", "type":"request", "id":id, "method":method, "params":params,
        "factoryApiVersion":FACTORY_API_VERSION, "factoryProtocolVersion":FACTORY_PROTOCOL_VERSION,
    }))
    .await?;
    loop {
        let frame = rpc.receive().await?;
        if !protocol_supported(&frame["factoryProtocolVersion"]) {
            return Err(invalid("Droid reported an incompatible protocol"));
        }
        if frame["type"] == "notification" && frame.get("id").is_none() {
            continue;
        }
        if frame["type"] != "response" || frame["id"] != id || !frame["error"].is_null() {
            return Err(invalid("Droid initialization refused"));
        }
        return frame
            .get("result")
            .cloned()
            .ok_or_else(|| invalid("Droid omitted an initialization result"));
    }
}

async fn grok(
    run: &ManagedChatRun,
    selected: &ChatBinding,
    launch: &Launch,
) -> io::Result<ChatCompletion> {
    let server = ToolRuntimeMcpServer::start(run.executor.clone(), run.limits).await?;
    let outcome =
        async {
            // Grok takes a config from its private home. JSON string serialization is
            // sufficient for these ASCII TOML strings and keeps headers out of argv.
            let url = serde_json::to_string(&mcp_url(server.address()))?;
            let header = serde_json::to_string(server.authorization_header())?;
            launch.write_private(
            ".grok/config.toml",
            format!("[mcp_servers.repo]\nurl = {url}\nheaders = {{ Authorization = {header} }}\n")
                .into_bytes(),
        ).await?;
            let prompt =
                contextual_prompt(run.request.system_prompt.as_deref(), &run.request.prompt);
            let prompt = launch
                .write_private("prompt.txt", prompt.into_bytes())
                .await?;
            let mut command = args(&["--prompt-file"]);
            command.push(prompt.into_os_string());
            command.extend(args(&[
                "--output-format",
                "json",
                "--tools",
                "list_mcp_resources,read_mcp_resource",
                "--disallowed-tools",
                "Agent,run_terminal_cmd",
                "--no-memory",
                "--no-subagents",
                "--disable-web-search",
                "--no-auto-update",
            ]));
            if let Some(model) = explicit_model(selected) {
                command.push(format!("--model={model}").into());
            }
            command.push(
                format!(
                    "--leader-socket={}",
                    launch.cwd().join("leader.sock").display()
                )
                .into(),
            );
            if let Some(effort) = selected
                .reasoning_effort
                .as_deref()
                .filter(|effort| *effort != "auto")
            {
                command.push(format!("--reasoning-effort={effort}").into());
            }
            if let Some(turns) = run.limits.max_turns {
                command.push(format!("--max-turns={turns}").into());
            }
            let (exited, output) = launch.output(command, b"").await?;
            if !exited {
                return Err(invalid("Grok exited unsuccessfully"));
            }
            let result = String::from_utf8(output).map_err(io::Error::other)?;
            super::grok::run_grok_tool_chat(run.request.tool_policy.clone(), |_| async move {
                Ok(super::grok::GrokToolChatOutput {
                    result,
                    session_log: None,
                })
            })
            .await
        };
    let outcome = tokio::select! {
        reason = server.wait_for_budget_refusal() => Ok((String::new(), 0, reason)),
        result = outcome => result.and_then(|outcome| {
            let reason = outcome.stop_reason.ok_or_else(|| invalid("Grok omitted a known stop reason"))?;
            Ok((outcome.text, outcome.turns.unwrap_or(0), reason))
        })
    };
    let calls = server.stop_and_count().await?;
    let (text, turns, reason) = outcome?;
    Ok(completion(selected, text, turns, calls, reason))
}

fn mcp_url(address: std::net::SocketAddr) -> String {
    format!("http://{address}/mcp")
}

fn contextual_prompt(system: Option<&str>, prompt: &str) -> String {
    match system.filter(|system| !system.is_empty()) {
        Some(system) => format!("{system}\n\n{prompt}"),
        None => prompt.into(),
    }
}

fn count(value: &Value) -> Option<usize> {
    value.as_u64().and_then(|count| usize::try_from(count).ok())
}

fn explicit_model(selected: &ChatBinding) -> Option<String> {
    (!selected.model.is_empty()).then(|| selected.model.clone())
}
