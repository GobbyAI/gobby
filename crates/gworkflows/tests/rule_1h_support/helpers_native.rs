//! Binds the helper cases to the production exports. Scripted seam replies stand in for the
//! owners' reads; every answer comes from the production helpers.

use std::collections::BTreeSet;
use std::future::ready;
use std::ops::Range;
use std::sync::Arc;

use gobby_core::hook_ledger::EpochScope;
use gobby_workflows::condition::helpers::credential_file::{
    self, CredentialCause, SourceRefusal, fold_inline_source,
};
use gobby_workflows::condition::helpers::definition_pins::projection::{
    ProjectionFailure, bounded_source,
};
use gobby_workflows::condition::helpers::definition_pins::{
    PinRefusal, definition_pins_with, load_yaml,
};
use gobby_workflows::condition::helpers::read_path_patterns::HostEnvironment;
use gobby_workflows::condition::helpers::sessions::{
    LaunchError, NamedDefinition, Reads, session_declares_capability, spawn_authority_session,
};
use gobby_workflows::condition::helpers::{self, INVENTORY};
use gobby_workflows::condition::regex_specs::{
    MatchMode, PatternCompiler, RegexAdmissionError, RegexRefusal, RegexSpec,
    admit_definition_regexes, fullmatches_any,
};
use gobby_workflows::condition::rule_queries::{
    AgentDefinitions, AgentRunRecord, DefinitionRecord, MessageRecord, QueryFuture, SessionQueries,
    SessionRecord, SessionRole,
};
use gobby_workflows::condition::value::Value as Native;
use gobby_workflows::condition::{
    Args, Condition, HelperError, HelperFuture, ParseCause, Parser, Scope,
};
use gobby_workflows::normalize::python_source::{
    DepthLimit, ExpressionAst, PythonSourceError, parse_expression, parse_module,
};
use gobby_workflows::seams::{CheckoutReads, LocalCheckout};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{DescriptionSite, Failure, HelperCase, Invocation, Outcome, Seam};

#[path = "paths_native.rs"]
mod paths;

/// `write_paths_within` over a checkout query; the case scripts the delivery's first read.
fn write_scope(input: &Value, seam: Seam<'_>) -> Outcome {
    let query = input["query"].clone();
    let case = json!({
        "project": query["checkout"], "tool_input": query["tool_input"], "dirs": input["dirs"],
    });
    let first: paths::FirstRead<'_> = Box::new(move |_requested: &[String]| {
        let reply = seam(Invocation::CheckoutPaths(query.clone())).map_err(|_| ())?;
        Ok(reply
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect())
    });
    paths::run("write_paths_within", &case, Some(first))
        .expect("write_paths_within is bound")
        .map_err(failure)
}

/// The production answer for a bound case, or `None` for a case no green has bound yet.
pub fn bound(case: HelperCase, input: &Value, seam: Seam<'_>) -> Option<Outcome> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("current-thread runtime");
    match case {
        HelperCase::PrepareAndMatch => return Some(prepare_and_match(input, seam)),
        HelperCase::AdmitRegexes => return Some(admit_regexes(input, seam)),
        HelperCase::AssistantResponse => return Some(assistant_response(input)),
        HelperCase::SyncDescription(site) => return Some(sync_description(site, input, seam)),
        HelperCase::WriteScope => return Some(write_scope(input, seam)),
        HelperCase::CredentialPaths => return Some(credential_paths(input, seam)),
        HelperCase::PosixCommand => return Some(posix_command(input)),
        HelperCase::DefinitionPins => return Some(definition_pins(input)),
        HelperCase::ReadDefinition => return Some(read_definition(input, seam)),
        HelperCase::RemoteFetch => return Some(runtime.block_on(remote_fetch(input))),
        _ => {}
    }
    let bound = matches!(
        case,
        HelperCase::Inventory
            | HelperCase::SessionScope
            | HelperCase::Capabilities
            | HelperCase::DeclaredPaths
            | HelperCase::LaunchAuthority
            | HelperCase::DeliveryTool
            | HelperCase::PendingMessages
    );
    if !bound {
        return None;
    }
    let mut queries = Scripted { seam };
    let mut reads = Reads::new(&mut queries);
    Some(runtime.block_on(answer(case, input, &mut reads)))
}

struct RemoteFetchScope(Native);

impl Scope for RemoteFetchScope {
    fn variable(&self, name: &str) -> Option<Native> {
        (name == "command").then(|| self.0.clone())
    }

    fn has_function(&self, name: &str) -> bool {
        name == "remote_fetch_execution"
    }

    fn call<'a>(&'a mut self, _name: &'a str, _args: Args) -> HelperFuture<'a> {
        Box::pin(ready(Err(HelperError::UnavailableReader)))
    }
}

async fn remote_fetch(input: &Value) -> Outcome {
    let vocabulary = |name: &str| name == "remote_fetch_execution";
    let condition = Condition::prepare("remote_fetch_execution(command)", &vocabulary)
        .expect("remote fetch condition is valid");
    let command = Native::from_json(&input["command"]).expect("remote fetch input is shallow");
    condition
        .evaluate(&mut RemoteFetchScope(command))
        .await
        .map(|value| value.to_json())
        .map_err(|_| Failure::Unavailable)
}

async fn answer(case: HelperCase, input: &Value, reads: &mut Reads<'_, Scripted<'_>>) -> Outcome {
    match case {
        HelperCase::Inventory => Ok(json!(INVENTORY)),
        HelperCase::SessionScope => {
            call(
                &mut *reads,
                "send_keys_target_in_scope",
                [&input["caller"], &input["target"]],
            )
            .await
        }
        HelperCase::Capabilities => {
            let session = text(&input["session"]);
            let capability = text(&input["capability"]);
            let holds = call(
                &mut *reads,
                "session_has_capability",
                [&input["session"], &input["capability"]],
            )
            .await?;
            let declares = session_declares_capability(&mut *reads, &session, &capability)
                .await
                .map_err(failure)?;
            Ok(json!({"holds": holds, "declares": declares}))
        }
        HelperCase::DeclaredPaths => {
            call(
                &mut *reads,
                "session_declared_paths_cover",
                [&input["session"], &input["paths"]],
            )
            .await
        }
        HelperCase::LaunchAuthority => {
            spawn_authority_session(&mut *reads, input["caller"].as_str())
                .await
                .map(Value::String)
                .map_err(|error| match error {
                    LaunchError::Depth => Failure::LaunchDepth,
                    LaunchError::Read(error) => failure(error),
                    _ => Failure::Unavailable,
                })
        }
        HelperCase::DeliveryTool => call(&mut *reads, "is_message_delivery_tool", [input]).await,
        HelperCase::PendingMessages => {
            let session = &input["session"];
            let query = input["query"].as_str().unwrap_or_default();
            let has = matches!(query, "has" | "both");
            let count = matches!(query, "count" | "both");
            let has = if has {
                Some(call(&mut *reads, "has_pending_messages", [session]).await?)
            } else {
                None
            };
            let count = if count {
                Some(call(&mut *reads, "pending_message_count", [session]).await?)
            } else {
                None
            };
            Ok(match (has, count) {
                (Some(has), Some(count)) => json!([has, count]),
                (Some(only), None) | (None, Some(only)) => only,
                (None, None) => Value::Null,
            })
        }
        _ => Err(Failure::Unavailable),
    }
}

async fn call<const N: usize>(
    reads: &mut Reads<'_, Scripted<'_>>,
    name: &str,
    args: [&Value; N],
) -> Outcome {
    let args = Args {
        positional: args.iter().map(|arg| native(arg)).collect(),
        keywords: Vec::new(),
    };
    match helpers::call_session_helper(reads, name, &args).await {
        Some(Ok(value)) => Ok(value.to_json()),
        Some(Err(error)) => Err(failure(error)),
        None => Err(Failure::Unavailable),
    }
}

fn native(value: &Value) -> Native {
    Native::from_json(value).expect("fixture JSON is shallow")
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

/// `definition_pins(source, names)`. `parse_fixture` injects a parser refusal and `yaml_fixture`
/// a YAML loader refusal; neither builds a deep or multiplying source.
fn definition_pins(input: &Value) -> Outcome {
    let names: BTreeSet<String> = input["names"]
        .as_array()
        .expect("synthetic names")
        .iter()
        .map(|name| name.as_str().expect("synthetic name").to_owned())
        .collect();
    let parse_fixture = input["parse_fixture"].as_str();
    let yaml_refusal = input["yaml_fixture"].as_str().map(|fixture| match fixture {
        "depth" => PinRefusal::Depth,
        "resource" => PinRefusal::Resource,
        other => panic!("unknown YAML fixture {other}"),
    });
    let parse = |source: &str| match parse_fixture {
        Some("depth") => Err(PythonSourceError::Depth {
            limit: DepthLimit::Brackets,
        }),
        Some("resource") => Err(PythonSourceError::Resource),
        Some("opaque") => Err(PythonSourceError::OpaqueParserFailure),
        Some(other) => panic!("unknown parse fixture {other}"),
        None => parse_module(source),
    };
    let yaml = |source: &str| match yaml_refusal {
        Some(refusal) => Err(refusal),
        None => load_yaml(source),
    };
    let source = input["source"].as_str().expect("synthetic source");
    definition_pins_with(source, &names, &parse, &yaml)
        .map(|pins| json!(pins))
        .map_err(|refusal| match refusal {
            PinRefusal::Depth => Failure::Depth,
            PinRefusal::Resource => Failure::Resource,
            PinRefusal::Opaque => Failure::Opaque,
            PinRefusal::Unsupported => Failure::Syntax,
        })
}

/// `_read` after the stat: the bounded read of `path`, answering the decoded length.
fn read_definition(input: &Value, seam: Seam<'_>) -> Outcome {
    let size = input["stat_bytes"].as_u64().expect("synthetic size");
    let read = |limit: usize| {
        let reply = seam(Invocation::Read(
            json!({"path": input["path"], "limit": limit}),
        ))
        .map_err(|_| ProjectionFailure::Unavailable)?;
        Ok(reply.as_str().expect("scripted source").as_bytes().to_vec())
    };
    match bounded_source(size, read) {
        Ok(text) => Ok(json!(text.len())),
        Err(ProjectionFailure::TooLarge) => Err(Failure::Resource),
        Err(_) => Err(Failure::Unavailable),
    }
}

/// `credential_file_access` over one synthetic operand. `parse_fixture` and `fold_fixture`
/// inject the inline fold's typed refusal (coordinator b8db7954); a `kind: read` case scripts
/// the delivery's first read.
fn credential_paths(input: &Value, seam: Seam<'_>) -> Outcome {
    let injected = match (
        input["parse_fixture"].as_str(),
        input["fold_fixture"].as_str(),
    ) {
        (Some("unsupported"), _) => Some(CredentialCause::Unsupported),
        (Some("decode"), _) => Some(CredentialCause::Decode),
        (Some("value"), _) => Some(CredentialCause::Value),
        (Some("resource"), _) => Some(CredentialCause::Resource),
        (Some("opaque"), _) => Some(CredentialCause::Opaque),
        (None, Some("limit")) => Some(CredentialCause::Fold),
        (None, None) => None,
        fixture => panic!("unknown credential fixture {fixture:?}"),
    };
    let inline = move |source: &str, environment: &HostEnvironment| match injected {
        Some(cause) => Err(SourceRefusal::Protected(cause)),
        None => fold_inline_source(source, environment),
    };
    let first = (input["kind"] == "read").then(|| {
        let query = json!({"path": input["path"], "checkout": input["checkout"]});
        let first: paths::FirstRead<'_> = Box::new(move |_requested: &[String]| {
            let reply = seam(Invocation::CheckoutPaths(query.clone())).map_err(|_| ())?;
            Ok(reply.as_str().map(str::to_owned).into_iter().collect())
        });
        first
    });
    // A `kind: read` case reads its `path` from its `checkout`; any other runs its `command`.
    let (cwd, event, tool) = match input["kind"].as_str() {
        Some("read") => {
            let checkout = input["checkout"].as_str().expect("synthetic checkout");
            let event = json!({"tool_name": "Read", "cwd": checkout});
            (checkout, event, json!({"file_path": input["path"]}))
        }
        _ => {
            let event = json!({"tool_name": "Bash", "cwd": paths::NODE_CWD});
            (paths::NODE_CWD, event, json!({"command": input["command"]}))
        }
    };
    let local = LocalCheckout::default();
    let mut node = paths::LexicalNode { first };
    let machine = EpochScope::Remote(Uuid::from_u128(0x5b));
    let mut reads = CheckoutReads::new(machine, cwd, &local, &mut node);
    let host = paths::credential_host(input);
    let verdict = credential_file::credential_verdict(
        &mut reads,
        &host,
        &inline,
        &native(&event),
        &native(&tool),
    )
    .map_err(failure)?;
    Ok(match verdict.cause {
        Some(cause) => json!({"protected": verdict.protected, "cause": cause.as_str()}),
        None => json!({"protected": verdict.protected}),
    })
}

/// The inline interpreter paths of a command, lexed as POSIX on every platform.
fn posix_command(input: &Value) -> Outcome {
    credential_file::interpreter_paths(
        &text(&input["command"]),
        &fold_inline_source,
        &HostEnvironment::default(),
    )
    .map(|paths| json!(paths))
    .map_err(|_| Failure::Unavailable)
}

fn failure(error: HelperError) -> Failure {
    match error {
        HelperError::UnavailableReader => Failure::UnavailableReader,
        _ => Failure::Unavailable,
    }
}

fn helper_error(failure: Failure) -> HelperError {
    match failure {
        Failure::UnavailableReader => HelperError::UnavailableReader,
        _ => HelperError::Seam,
    }
}

struct Scripted<'s> {
    seam: Seam<'s>,
}

impl Scripted<'_> {
    fn ask<T: Send + 'static>(
        &mut self,
        call: Invocation,
        read: impl FnOnce(Value) -> T,
    ) -> QueryFuture<'static, T> {
        let answer = (self.seam)(call).map(read).map_err(helper_error);
        Box::pin(ready(answer))
    }
}

fn field(record: &Value, name: &str) -> Option<String> {
    record[name].as_str().map(str::to_owned)
}

impl SessionQueries for Scripted<'_> {
    fn session<'a>(
        &'a mut self,
        reference: &'a str,
        _project_id: Option<&'a str>,
    ) -> QueryFuture<'a, Option<SessionRecord>> {
        let reference = reference.to_owned();
        self.ask(Invocation::Session(json!(reference)), move |record| {
            (!record.is_null()).then(|| SessionRecord {
                id: field(&record, "id").unwrap_or(reference),
                project_id: field(&record, "project_id"),
                parent_id: field(&record, "parent_id"),
                source: field(&record, "source"),
                agent_run_id: field(&record, "agent_run_id"),
                agent_depth: record["agent_depth"].as_i64().unwrap_or(0),
            })
        })
    }

    fn has_pending_messages<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, bool> {
        self.ask(
            Invocation::HasPendingMessages(json!(session_id)),
            |answer| answer.as_bool().expect("scripted boolean"),
        )
    }

    fn has_pending_stop_signal<'a>(&'a mut self, _session_id: &'a str) -> QueryFuture<'a, bool> {
        unscripted()
    }

    fn pending_message_count<'a>(&'a mut self, session_id: &'a str) -> QueryFuture<'a, u64> {
        self.ask(
            Invocation::PendingMessageCount(json!(session_id)),
            |answer| answer.as_u64().expect("scripted count"),
        )
    }

    fn role<'a>(&'a mut self, _session_id: &'a str) -> QueryFuture<'a, SessionRole> {
        unscripted()
    }

    fn live_terminal<'a>(&'a mut self, _session_id: &'a str) -> QueryFuture<'a, Option<String>> {
        unscripted()
    }

    fn composer<'a>(&'a mut self, _terminal_id: &'a str) -> QueryFuture<'a, String> {
        unscripted()
    }

    fn agent_run<'a>(&'a mut self, _run_id: &'a str) -> QueryFuture<'a, Option<AgentRunRecord>> {
        unscripted()
    }

    fn message<'a>(&'a mut self, _message_id: &'a str) -> QueryFuture<'a, Option<MessageRecord>> {
        unscripted()
    }

    fn project_context<'a>(
        &'a mut self,
        _path: &'a str,
    ) -> QueryFuture<'a, Option<serde_json::Map<String, Value>>> {
        unscripted()
    }

    fn assigned_run_checkout<'a>(
        &'a mut self,
        _session: &'a str,
    ) -> QueryFuture<'a, Option<String>> {
        unscripted()
    }

    fn predecessor_folder_readable<'a>(
        &'a mut self,
        _session: &'a str,
        _folder: &'a str,
    ) -> QueryFuture<'a, bool> {
        unscripted()
    }
}

/// A read these cases never script: it fails as a seam fault.
fn unscripted<T: Send + 'static>() -> QueryFuture<'static, T> {
    Box::pin(ready(Err(HelperError::Seam)))
}

impl AgentDefinitions for Scripted<'_> {
    fn session_definition<'a>(
        &'a mut self,
        session_id: &'a str,
    ) -> QueryFuture<'a, Option<DefinitionRecord>> {
        self.ask(Invocation::Definition(json!(session_id)), |record| {
            let strings = |name: &str| -> Vec<String> {
                record[name]
                    .as_array()
                    .map(|items| {
                        items
                            .iter()
                            .filter_map(|item| item.as_str())
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default()
            };
            (!record.is_null()).then(|| DefinitionRecord {
                enabled: record["enabled"].as_bool().unwrap_or(false),
                capabilities: strings("capabilities"),
                direct_integration_commit_paths: strings("direct_integration_commit_paths"),
                ..DefinitionRecord::default()
            })
        })
    }

    fn named_definition<'a>(
        &'a mut self,
        _name: &'a str,
        _project_id: Option<&'a str>,
    ) -> QueryFuture<'a, NamedDefinition> {
        unscripted()
    }
}

/// The scripted compile and search seam behind the production admission and match.
struct ScriptedCompiler<'s> {
    seam: Seam<'s>,
}

impl PatternCompiler for ScriptedCompiler<'_> {
    type Prepared = Value;

    fn compile(&mut self, spec: &RegexSpec) -> Result<Value, RegexRefusal> {
        (self.seam)(Invocation::Compile(spec_json(spec))).map_err(refusal)
    }

    fn group0(
        &mut self,
        prepared: &Value,
        subject: &str,
    ) -> Result<Option<Range<usize>>, RegexRefusal> {
        let search = json!({"prepared": prepared, "subject": subject, "start": 0});
        let reply = (self.seam)(Invocation::Search(search)).map_err(refusal)?;
        let offset = |index: usize| {
            let offset = reply["group0"].get(index)?.as_u64()?;
            usize::try_from(offset).ok()
        };
        Ok(offset(0).zip(offset(1)).map(|(start, end)| start..end))
    }
}

fn refusal(failure: Failure) -> RegexRefusal {
    match failure {
        Failure::VerboseFlag => RegexRefusal::VerboseFlag,
        _ => RegexRefusal::Matcher,
    }
}

fn spec_json(spec: &RegexSpec) -> Value {
    let mode = match spec.mode {
        MatchMode::Search => "search",
        MatchMode::FullMatch => "fullmatch",
    };
    json!({"field": spec.field, "pattern": spec.pattern, "mode": mode, "ignore_case": spec.ignore_case})
}

fn admission_failure(error: RegexAdmissionError) -> Failure {
    match error.refusal {
        RegexRefusal::Parse(ParseCause::Syntax | ParseCause::Unsupported) => Failure::Syntax,
        RegexRefusal::Parse(ParseCause::Opaque) | RegexRefusal::Surrogate => Failure::Opaque,
        RegexRefusal::Parse(ParseCause::Depth) => Failure::Depth,
        RegexRefusal::Parse(ParseCause::Resource) => Failure::Resource,
        RegexRefusal::Tokenization => Failure::Tokenization,
        RegexRefusal::Template(_) => Failure::Syntax,
        RegexRefusal::VerboseFlag => Failure::VerboseFlag,
        RegexRefusal::Matcher => Failure::Matcher,
    }
}

fn admit(
    definition: &Value,
    parser: Parser<'_>,
    compiler: &mut ScriptedCompiler<'_>,
) -> Result<Vec<(RegexSpec, Value)>, Failure> {
    admit_definition_regexes(definition, parser, compiler).map_err(admission_failure)
}

fn specs(admitted: &[(RegexSpec, Value)]) -> Value {
    Value::Array(admitted.iter().map(|(spec, _)| spec_json(spec)).collect())
}

fn prepare_and_match(input: &Value, seam: Seam<'_>) -> Outcome {
    let mut definition = serde_json::Map::new();
    definition.insert(text(&input["field"]), input["source"].clone());
    let mut compiler = ScriptedCompiler { seam };
    let admitted = admit(&Value::Object(definition), &parse_expression, &mut compiler)?;
    let paths: Vec<&str> = input["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let mut matched = false;
    for (spec, prepared) in &admitted {
        if spec.mode == MatchMode::FullMatch
            && fullmatches_any(&mut compiler, prepared, paths.iter().copied())
                .map_err(|_| Failure::Matcher)?
        {
            matched = true;
            break;
        }
    }
    Ok(json!({"specs": specs(&admitted), "matched": matched}))
}

fn admit_regexes(input: &Value, seam: Seam<'_>) -> Outcome {
    let mut definition = input.clone();
    let fixture = definition
        .as_object_mut()
        .and_then(|map| map.remove("parse_fixture"));
    let depth = |_: &str| -> Result<ExpressionAst, PythonSourceError> {
        Err(PythonSourceError::Depth {
            limit: DepthLimit::Brackets,
        })
    };
    let resource =
        |_: &str| -> Result<ExpressionAst, PythonSourceError> { Err(PythonSourceError::Resource) };
    let parser: Parser<'_> = match fixture.as_ref().and_then(Value::as_str) {
        Some("depth") => &depth,
        Some("resource") => &resource,
        _ => &parse_expression,
    };
    admit(&definition, parser, &mut ScriptedCompiler { seam }).map(|admitted| specs(&admitted))
}

fn assistant_response(input: &Value) -> Outcome {
    let args = Args {
        positional: vec![native(&input["patterns"])],
        keywords: vec![(Arc::from("regex"), native(&input["regex"]))],
    };
    helpers::assistant_response_matches_any(&text(&input["text"]), &args)
        .map(|value| value.to_json())
        .map_err(failure)
}

/// Python admits only the stored definition (`storage/definition_validation.py`); the
/// description is its own column at every `sync_rules.py` site, so it never reaches admission.
fn sync_description(site: DescriptionSite, input: &Value, seam: Seam<'_>) -> Outcome {
    let definition = match site {
        DescriptionSite::Input => {
            let mut body = input["rule_data"].clone();
            body.as_object_mut().map(|map| map.remove("description"));
            body
        }
        DescriptionSite::Normalized => input["body"].clone(),
        DescriptionSite::Restore | DescriptionSite::Update => {
            let update = &input["update_fields"]["definition_json"];
            if update.is_null() {
                input["existing"]["definition_json"].clone()
            } else {
                update.clone()
            }
        }
        DescriptionSite::Create => input["create_fields"]["definition_json"].clone(),
    };
    admit(
        &definition,
        &parse_expression,
        &mut ScriptedCompiler { seam },
    )
    .map(|admitted| specs(&admitted))
}
