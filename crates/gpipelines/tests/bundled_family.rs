//! Every bundled pipeline runs with fake steps on both engines, with equal results.
//!
//! Bundled definitions are example content that changes often, so this file names none of them
//! and stores no recording. The inputs and the fake replies come from each definition itself:
//! one reply per pass carries every field its expressions read. The truthy pass gives each
//! field the value that an expression compares it with, the falsy pass another one.
//! Synthetic definitions exercise branches that need different replies in the same pass.
//!
//! Both engines write to one isolated database and the same reader compares their rows.

mod executor_support;

use std::io::Write as _;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::{fs, iter};

use gobby_pipelines::dry_run::{StepOutcome, trace_pipeline};
use gobby_pipelines::executions::ExecutionStatus;
use gobby_pipelines::executor::{
    BoxFuture, ExecuteRequest, ToolCall, ToolCallFailure, ToolHost, ToolReply, WaitFailure,
    WaitHost, WaitRequest, step_invocation_id,
};
use gobby_pipelines::render::Context;
use gobby_templates::decode_definition_yaml;
use gobby_templates::sync::pipelines::is_bundled_pipeline_path;
use serde_json::{Map, Value, json};
use tempfile::TempDir;
use uuid::Uuid;

use executor_support::{
    CALLER, CHILD, Fixture, Gate, PROJECT, Project, Runner, Sessions, TODAY, object, pipeline,
};

/// The one completion that exists, on both engines.
const COMPLETION: &str = "773100ab-00cd-4e00-8000-0000000000aa";

const PYTHON: &str = r#"
import asyncio, copy, json, os, sys

from gobby.events.completion_registry import CompletionEventRegistry
from gobby.storage.hub.postgres import PostgresHubDatabase
from gobby.storage.pipelines import LocalPipelineExecutionManager
from gobby.storage.sessions import SessionManager
from gobby.utils.project_context import set_project_context
from gobby.workflows.pipeline import renderer
from gobby.workflows.pipeline_executor import PipelineExecutor
from gobby.workflows.pipeline_models import PipelineDefinition
from gobby.workflows.templates import TemplateEngine

work = json.load(sys.stdin)
renderer.host_local_today = lambda: work["today"]


class Tools:
    def __init__(self, reply, script):
        self.reply, self.script, self.calls = reply, script, []

    async def call_tool(self, server, tool, arguments, **_options):
        call = [server, tool, copy.deepcopy(arguments)]
        self.calls.append(call)
        for key, reply in self.script:
            if call == key:
                return copy.deepcopy(reply)
        return copy.deepcopy(self.reply)


class Sessions(SessionManager):
    """Every run gets the same stored child session, which stays open for the next one."""

    def register(self, **_options):
        return self.get(work["child"])

    def update_status(self, *_arguments, **_options):
        return None


async def run(db, case):
    set_project_context({"id": work["project"], "project_path": case["project_path"]})
    registry = CompletionEventRegistry()
    registry.register(work["completion"], subscribers=[])
    await registry.notify(work["completion"], copy.deepcopy(case["reply"]))
    tools = Tools(case["reply"], case.get("script", []))
    store = LocalPipelineExecutionManager(db, project_id=work["project"])
    executor = PipelineExecutor(
        db,
        store,
        None,
        TemplateEngine(),
        tool_proxy_getter=lambda: tools,
        session_manager=Sessions(db),
        completion_registry=registry,
    )
    definition = PipelineDefinition.model_validate(case["definition"])
    pending = store.create_execution(
        definition.name, definition_json=definition.model_dump_json()
    )
    try:
        await executor.execute(
            definition,
            case["inputs"],
            work["project"],
            execution_id=pending.id,
            session_id=work["caller"],
        )
    except Exception as error:
        print(f"{type(error).__name__}: {error}", file=sys.stderr)
    return {"id": pending.id, "calls": tools.calls}


async def main():
    db = PostgresHubDatabase(os.environ["DATABASE_URL"])
    try:
        return [await run(db, case) for case in work["cases"]]
    finally:
        db.close()


print(json.dumps(asyncio.run(main())))
"#;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Pass {
    Truthy,
    Falsy,
}

/// What a definition's expressions do with one field of a step's output.
#[derive(Clone, Debug, PartialEq)]
enum Field {
    Text,
    Number,
    List,
    /// A completion to wait for.
    Completion,
    /// Compared with this literal.
    Literal(Value),
}

impl Field {
    /// A value for this use, with `item` as the only entry of a list.
    fn value(&self, pass: Pass, item: &Value) -> Value {
        let truthy = pass == Pass::Truthy;
        match self {
            Self::Completion => json!(COMPLETION),
            Self::Text if truthy => json!("synthetic"),
            Self::Text => json!(""),
            Self::Number => json!(i64::from(truthy)),
            Self::List if truthy => json!([item]),
            Self::List => json!([]),
            Self::Literal(literal) if truthy => literal.clone(),
            Self::Literal(Value::Number(_)) => json!(-1),
            Self::Literal(_) => json!("synthetic-other"),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Token {
    Name(String),
    Text(String),
    Number(i64),
    Symbol(String),
}

impl Token {
    fn name(&self) -> Option<&str> {
        match self {
            Self::Name(name) => Some(name),
            _ => None,
        }
    }
}

/// One `${{ }}` expression: its tokens, each with the byte offset behind it.
struct Expression<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    ends: Vec<usize>,
}

/// Lex `source` up to the brace that closes its expression.
fn expression(source: &str) -> Expression<'_> {
    let (mut tokens, mut ends) = (Vec::new(), Vec::new());
    let (mut at, mut depth) = (0, 0);
    while let Some(first) = source[at..].chars().next() {
        let rest = &source[at..];
        let run = |keep: fn(char) -> bool| rest.find(|c| !keep(c)).unwrap_or(rest.len());
        let (token, length) = if first.is_whitespace() {
            at += first.len_utf8();
            continue;
        } else if first.is_alphabetic() || first == '_' {
            let length = run(|c| c.is_alphanumeric() || c == '_');
            (Token::Name(rest[..length].to_owned()), length)
        } else if first.is_ascii_digit() {
            let length = run(|c| c.is_ascii_digit());
            let number = rest[..length].parse().expect("a small number");
            (Token::Number(number), length)
        } else if first == '\'' || first == '"' {
            let length = rest[1..].find(first).expect("a closed string");
            (Token::Text(rest[1..=length].to_owned()), length + 2)
        } else if rest.starts_with("==") || rest.starts_with("!=") {
            (Token::Symbol(rest[..2].to_owned()), 2)
        } else {
            match first {
                '{' => depth += 1,
                '}' if depth == 0 => break,
                '}' => depth -= 1,
                _ => {}
            }
            (Token::Symbol(first.to_string()), first.len_utf8())
        };
        at += length;
        tokens.push(token);
        ends.push(at);
    }
    Expression {
        source,
        tokens,
        ends,
    }
}

/// Call `visit` with every expression in the strings of `value`.
fn expressions(value: &Value, visit: &mut impl FnMut(&Expression<'_>)) {
    match value {
        Value::String(text) => {
            for (at, open) in text.match_indices("${{") {
                visit(&expression(&text[at + open.len()..]));
            }
        }
        Value::Array(items) => items.iter().for_each(|item| expressions(item, visit)),
        Value::Object(fields) => fields.values().for_each(|field| expressions(field, visit)),
        _ => {}
    }
}

/// A path of field names and what the expression does with the last one.
type Read = (Vec<String>, Field);

impl Expression<'_> {
    fn is(&self, at: usize, symbol: &str) -> bool {
        matches!(self.tokens.get(at), Some(Token::Symbol(own)) if own == symbol)
    }

    fn literal(&self, at: usize) -> Option<Value> {
        match self.tokens.get(at)? {
            Token::Text(text) => Some(json!(text)),
            Token::Number(number) => Some(json!(number)),
            _ => None,
        }
    }

    /// The names that `for <name> in` binds.
    fn loop_names(&self) -> Vec<&str> {
        self.tokens
            .windows(2)
            .filter(|pair| pair[0].name() == Some("for"))
            .filter_map(|pair| pair[1].name())
            .collect()
    }

    /// Whether the access chain that contains token `at` follows `in`.
    fn iterated(&self, mut at: usize) -> bool {
        while at > 1 && self.is(at - 1, ".") {
            at -= 2;
            if self.is(at, "]") {
                at = at.saturating_sub(3);
            }
        }
        at > 0 && self.tokens[at - 1].name() == Some("in")
    }

    /// The dot that follows token `at`, also behind the end of `(... or {})`.
    fn dot(&self, at: usize) -> Option<usize> {
        let defaulted = self.tokens.get(at).and_then(Token::name) == Some("or")
            && self.is(at + 1, "{")
            && self.is(at + 2, "}")
            && self.is(at + 3, ")");
        let at = if defaulted { at + 4 } else { at };
        self.is(at, ".").then_some(at)
    }

    /// The field path read from the value that ends at token `at`, and how it is used.
    fn read(&self, at: usize) -> Option<Read> {
        let (mut path, mut next, mut field) = (Vec::new(), at + 1, Field::Text);
        while let Some(dot) = self.dot(next) {
            next = dot;
            let name = self.tokens.get(next + 1)?.name()?;
            if !self.is(next + 2, "(") {
                path.push(name.to_owned());
                next += 2;
                continue;
            }
            let Some(Token::Text(key)) = self.tokens.get(next + 3) else {
                break;
            };
            if name != "get" {
                break;
            }
            path.push(key.clone());
            field = Field::Text;
            if self.is(next + 4, ",") {
                if self.is(next + 5, "[") {
                    field = Field::List;
                } else if let Some(Token::Number(_)) = self.tokens.get(next + 5) {
                    field = Field::Number;
                }
            }
            next += 4;
            while next < self.tokens.len() && !self.is(next, ")") {
                next += 1;
            }
            next += 1;
        }
        if path.is_empty() {
            return None;
        }
        if self.is(next, "==") || self.is(next, "!=") {
            field = self.literal(next + 1).map_or(field, Field::Literal);
        } else if self.iterated(at) {
            field = Field::List;
        }
        Some((path, field))
    }

    /// Every field this expression reads from a step's output, then from a loop's items.
    fn reads(&self) -> (Vec<Read>, Vec<Read>) {
        let names = self.loop_names();
        let (mut outputs, mut items) = (Vec::new(), Vec::new());
        for (at, token) in self.tokens.iter().enumerate() {
            let member = at > 0 && self.is(at - 1, ".");
            let bound = !member && token.name().is_some_and(|name| names.contains(&name));
            let picked =
                self.is(at, "]") && self.tokens.get(at + 2).and_then(Token::name) != Some("output");
            if member && token.name() == Some("output") {
                outputs.extend(self.read(at));
            } else if bound || picked {
                items.extend(self.read(at));
            }
        }
        (outputs, items)
    }
}

/// Add `read`; a use that says more than [`Field::Text`] replaces it.
fn add(reads: &mut Vec<Read>, read: Read) {
    match reads.iter_mut().find(|(path, _)| *path == read.0) {
        Some((_, field)) if *field == Field::Text => *field = read.1,
        Some(_) => {}
        None => reads.push(read),
    }
}

/// One object that answers every read.
fn answer(reads: &[Read], pass: Pass, item: &Value) -> Value {
    let mut answer = json!({});
    for (path, field) in reads {
        let (last, parents) = path.split_last().expect("a field path");
        let mut target = &mut answer;
        for parent in parents {
            if !target[parent].is_object() {
                target[parent] = json!({});
            }
            target = &mut target[parent];
        }
        if !target[last].is_object() {
            target[last] = field.value(pass, item);
        }
    }
    answer
}

/// The fake reply to every step of `definition` in `pass`.
fn reply(definition: &Value, pass: Pass) -> Value {
    let (mut outputs, mut items) = (Vec::new(), Vec::new());
    for step in definition["steps"].as_array().into_iter().flatten() {
        expressions(&step["wait"]["completion_id"], &mut |expression| {
            for (path, _) in expression.reads().0 {
                add(&mut outputs, (path, Field::Completion));
            }
        });
    }
    expressions(definition, &mut |expression| {
        let (read, looped) = expression.reads();
        read.into_iter().for_each(|read| add(&mut outputs, read));
        looped.into_iter().for_each(|read| add(&mut items, read));
    });
    // A loop can run over the outputs themselves, so an output carries the item fields too.
    let item = answer(&items, pass, &json!({}));
    items.into_iter().for_each(|read| add(&mut outputs, read));
    let mut reply = answer(&outputs, pass, &item);
    // The engine reads these two itself, and an error would fail every step.
    reply["success"] = json!(true);
    reply["error"] = Value::Null;
    reply
}

/// A value for each declared input that has no default.
fn inputs(definition: &Value) -> Value {
    let declared = definition["inputs"].as_object().into_iter().flatten();
    declared
        .filter(|(_, input)| input.is_object() && input.get("default").is_none())
        .map(|(name, input)| {
            let value = match input["type"].as_str() {
                Some("integer" | "number") => json!(1),
                Some("boolean") => json!(true),
                Some("array") => json!(["synthetic"]),
                Some("object") => json!({}),
                _ => json!("synthetic"),
            };
            (name.clone(), value)
        })
        .collect::<Map<_, _>>()
        .into()
}

/// The project files whose existence `definition` asks about.
fn project_files(definition: &Value) -> Vec<String> {
    let mut files = Vec::new();
    expressions(definition, &mut |expression| {
        for (at, token) in expression.tokens.iter().enumerate() {
            if token.name() != Some("project_file_exists") {
                continue;
            }
            let mut depth = 0;
            let close = (at + 1..expression.tokens.len())
                .find(|&next| {
                    depth += i32::from(expression.is(next, "("));
                    depth -= i32::from(expression.is(next, ")"));
                    depth == 0
                })
                .expect("a closed call");
            let argument = &expression.source[expression.ends[at + 1]..expression.ends[close] - 1];
            files.push(rendered(argument));
        }
    });
    files
}

/// `expression` as the native renderer writes it.
fn rendered(expression: &str) -> String {
    let probe = json!({
        "name": "synthetic-probe",
        "type": "pipeline",
        "steps": [{"id": "probe", "exec": format!("${{{{ {expression} }}}}")}],
    });
    let trace = trace_pipeline(probe, &Context::new(), &Context::new(), TODAY).expect("a probe");
    let StepOutcome::Rendered(step) = &trace[0].outcome else {
        panic!("the expression {expression:?} does not render");
    };
    step["exec"].as_str().expect("rendered text").to_owned()
}

/// Answers waits with the pass reply and can override tool replies by rendered call.
struct Fake {
    reply: Value,
    script: Vec<Value>,
    calls: Mutex<Vec<Value>>,
}

impl ToolHost for Fake {
    fn call(&self, call: ToolCall) -> BoxFuture<'_, Result<ToolReply, ToolCallFailure>> {
        let seen = json!([call.server, call.tool, call.arguments]);
        let reply = self
            .script
            .iter()
            .find(|entry| entry[0] == seen)
            .map_or(&self.reply, |entry| &entry[1]);
        self.calls.lock().unwrap().push(seen);
        Box::pin(async move { Ok(ToolReply::Value(reply.clone())) })
    }
}

impl WaitHost for Fake {
    fn wait(&self, request: WaitRequest) -> BoxFuture<'_, Result<Value, WaitFailure>> {
        Box::pin(async move {
            if request.completion_id.to_string() == COMPLETION {
                Ok(self.reply.clone())
            } else {
                Err(WaitFailure::NotRegistered)
            }
        })
    }
}

/// Write `file` inside `project`; a path that could leave it fails the test first.
fn write_project_file(project: &Path, file: &str) {
    let file = Path::new(file);
    let inside = file
        .components()
        .all(|part| matches!(part, Component::Normal(_)));
    assert!(
        inside && file.file_name().is_some(),
        "{} is not a plain relative path",
        file.display()
    );
    let file = project.join(file);
    fs::create_dir_all(file.parent().unwrap()).unwrap();
    fs::write(file, "synthetic\n").unwrap();
}

/// Fail unless a fake answers every step on both engines.
fn assert_only_fakes(path: &str, definition: &Value) {
    for step in definition["steps"].as_array().expect("a list of steps") {
        let has = |kind: &str| !step[kind].is_null();
        assert!(
            (has("mcp") || has("wait"))
                && !["exec", "prompt", "invoke_pipeline"].into_iter().any(has),
            "{path}: step {} needs a fake on both engines",
            step["id"]
        );
    }
}

/// Every bundled pipeline definition with its path.
fn bundled() -> Vec<(String, Value)> {
    let shared = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../src/gobby/install/shared");
    let mut found = Vec::new();
    for directory in ["workflows", "workflows/pipelines"] {
        for entry in fs::read_dir(shared.join(directory)).unwrap() {
            let path = entry.unwrap().path();
            let relative = path.strip_prefix(&shared).unwrap();
            if !path.is_file() || !is_bundled_pipeline_path(relative) {
                continue;
            }
            let shown = relative.display().to_string();
            let definition = decode_definition_yaml(&fs::read_to_string(&path).unwrap())
                .unwrap_or_else(|error| panic!("invalid YAML in {shown}: {error}"));
            if definition["type"] == "pipeline" {
                found.push((shown, definition));
            }
        }
    }
    found.sort_by(|left, right| left.0.cmp(&right.0));
    assert!(!found.is_empty(), "no bundled pipeline was found");
    found
}

/// What one run left behind: the calls, and the rows without ids and times.
///
/// A reserved run id comes from the run's own id and a step, so it differs between two runs.
/// The step it belongs to replaces it; an id of no step of this run stays as it is.
fn result(fx: &Fixture, id: Uuid, mut calls: Value) -> Value {
    let run = fx.execution(id).expect("the run's row");
    let rows = fx.steps(id);
    for call in calls.as_array_mut().expect("a list of calls") {
        let Some(reserved) = call[2].get_mut("reserved_run_id") else {
            continue;
        };
        let owner = rows
            .iter()
            .find(|step| *reserved == step_invocation_id(id, &step.step_id).to_string());
        if let Some(step) = owner {
            *reserved = json!(format!("<invocation of step {}>", step.step_id));
        }
    }
    let steps: Vec<Value> = rows
        .iter()
        .map(|step| {
            json!([
                step.step_id,
                step.status.as_str(),
                step.output_json,
                step.error
            ])
        })
        .collect();
    json!({
        "status": run.status.as_str(),
        "outputs": run.outputs_json,
        "steps": steps,
        "calls": calls,
    })
}

fn native(fx: &Fixture, case: &Value) -> Value {
    let fake = Arc::new(Fake {
        reply: case["reply"].clone(),
        script: case["script"].as_array().cloned().unwrap_or_default(),
        calls: Mutex::new(Vec::new()),
    });
    let executor = fx
        .executor(Runner::new(), Gate::open())
        .with_project_context(Arc::new(Project {
            path: case["project_path"].as_str().map(str::to_owned),
            branch: None,
            branch_queries: Mutex::new(Vec::new()),
        }))
        .with_sessions(Sessions::new())
        .with_tool_host(fake.clone())
        .with_wait_host(fake.clone());
    let mut request = ExecuteRequest::new(
        pipeline(case["definition"].clone()),
        object(case["inputs"].clone()),
        PROJECT,
        gobby_core::mcp::LauncherScope::unbound(),
    );
    request.session_id = Some(CALLER);
    let before: Vec<Uuid> = fx.executions().iter().map(|run| run.id).collect();
    // A failed run is a result as well; its row says so.
    let _ = fx.run(executor.execute(request));
    let runs = fx.executions();
    let mut new = runs.iter().filter(|run| !before.contains(&run.id));
    let run = new.next().expect("the native run's row");
    assert!(new.next().is_none(), "one run writes one row");
    let calls = Value::Array(fake.calls.lock().unwrap().clone());
    result(fx, run.id, calls)
}

/// The Python executor's run of each case, in the same database.
fn python(fx: &Fixture, home: &Path, cases: &[Value]) -> Vec<Value> {
    let work = json!({
        "cases": cases, "today": TODAY, "project": PROJECT, "completion": COMPLETION,
        "caller": CALLER, "child": CHILD,
    });
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut child = Command::new(root.join(".venv/bin/python"))
        .current_dir(&root)
        .env_clear()
        .env("DATABASE_URL", fx.url())
        .env("GOBBY_TEST_PROTECT", "1")
        .env("GOBBY_HOME", home)
        .env("HOME", home)
        .args(["-c", PYTHON])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("start the checkout's Python");
    let mut stdin = child.stdin.take().expect("a piped stdin");
    stdin
        .write_all(work.to_string().as_bytes())
        .expect("send the cases");
    drop(stdin);
    let done = child.wait_with_output().expect("the Python executor ends");
    let log = String::from_utf8_lossy(&done.stderr).replace(fx.url(), "<database>");
    assert!(done.status.success(), "the Python executor failed: {log}");
    let runs: Vec<Value> = serde_json::from_slice(&done.stdout).expect("the Python runs");
    assert_eq!(runs.len(), cases.len());
    runs.into_iter()
        .map(|run| {
            let id = run["id"].as_str().unwrap().parse().expect("a run id");
            result(fx, id, run["calls"].clone())
        })
        .collect()
}

fn scenario_step(id: &str, arguments: Value, condition: Option<&str>) -> Value {
    let mut step = json!({
        "id": id,
        "mcp": {"server": "fixture", "tool": "dispatch", "arguments": arguments},
    });
    if let Some(condition) = condition {
        step["condition"] = json!(condition);
    }
    step
}

fn scenario_reply(arguments: Value, output: Value) -> Value {
    json!([["fixture", "dispatch", arguments], output])
}

fn scenarios() -> [Value; 3] {
    [
        json!({
            "definition": {
                "name": "fixture-allocation", "type": "pipeline", "version": "1.0.0",
                "inputs": {"roles": {"type": "string", "default": "operator, builder"}},
                "steps": [
                    scenario_step("lookup", json!({"operation": "lookup"}), None),
                    scenario_step("allocate", json!({"operation": "allocate"}), Some(
                        "${{ not steps.lookup.output.tree and any(r.strip() == 'builder' for r in inputs.roles.split(',')) }}"
                    )),
                    scenario_step("reuse", json!({"operation": "reuse"}), Some(
                        "${{ steps.lookup.output.tree }}"
                    )),
                ],
            },
            "script": [scenario_reply(json!({"operation": "lookup"}), json!({"tree": null}))],
            "reached": "allocate",
            "skipped": "reuse",
        }),
        json!({
            "definition": {
                "name": "fixture-verification", "type": "pipeline", "version": "1.0.0",
                "steps": [
                    scenario_step("begin", json!({"operation": "submit"}), None),
                    {"id": "finish", "wait": {"completion_id": "${{ steps.begin.output.event }}", "timeout": 5}},
                    scenario_step("verify", json!({"operation": "verify", "event": "${{ steps.begin.output.event }}"}), Some(
                        "${{ steps.finish.output.status == 'completed' }}"
                    )),
                    scenario_step("reject", json!({"operation": "reject"}), Some(
                        "${{ not steps.verify.output.proposed.valid or (steps.verify.output.stored and not steps.verify.output.stored.valid) }}"
                    )),
                    scenario_step("accept", json!({"operation": "accept"}), Some(
                        "${{ steps.verify.output.proposed.valid and steps.verify.output.stored.valid }}"
                    )),
                ],
            },
            "script": [
                scenario_reply(json!({"operation": "submit"}), json!({"event": COMPLETION})),
                scenario_reply(json!({"operation": "verify", "event": COMPLETION}), json!({
                    "proposed": {"valid": true}, "stored": {"valid": false},
                })),
            ],
            "reply": {"status": "completed"},
            "reached": "reject",
            "skipped": "accept",
        }),
        json!({
            "definition": {
                "name": "fixture-single-recipient", "type": "pipeline", "version": "1.0.0",
                "steps": [
                    scenario_step("busy", json!({"state": "busy"}), None),
                    scenario_step("parked", json!({"state": "parked"}), None),
                    scenario_step("ready", json!({"state": "ready"}), None),
                    scenario_step("signal", json!({
                        "recipient": "${{ [s for r in [steps.parked.output, steps.ready.output] for s in r.entries][0].id }}",
                    }), Some(concat!(
                        "${{ steps.busy.output.total == 0 ",
                        "and len([r for r in [steps.busy.output, steps.parked.output, steps.ready.output] if r.count == r.total]) == 3 ",
                        "and len([s for r in [steps.parked.output, steps.ready.output] for s in r.entries]) == 1 }}",
                    ))),
                    scenario_step("defer", json!({"operation": "defer"}), Some(
                        "${{ steps.busy.output.total > 0 }}"
                    )),
                ],
            },
            "script": [
                scenario_reply(json!({"state": "busy"}), json!({"count": 0, "total": 0, "entries": []})),
                scenario_reply(json!({"state": "parked"}), json!({"count": 1, "total": 1, "entries": [{"id": "recipient-1"}]})),
                scenario_reply(json!({"state": "ready"}), json!({"count": 0, "total": 0, "entries": []})),
            ],
            "reached": "signal",
            "skipped": "defer",
            "expected_call": ["fixture", "dispatch", {"recipient": "recipient-1"}],
        }),
    ]
}

#[test]
fn every_bundled_pipeline_runs_the_same_on_both_engines() {
    let Some(fx) = Fixture::new() else { return };
    // Private to this user and removed at the end, also of a failed test.
    let scratch = TempDir::new_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let home = scratch.path().join("home");
    fs::create_dir(&home).unwrap();
    let (mut shown, mut cases) = (Vec::new(), Vec::new());
    for (index, (path, definition)) in bundled().into_iter().enumerate() {
        assert_only_fakes(&path, &definition);
        for pass in [Pass::Truthy, Pass::Falsy] {
            let project = scratch.path().join(format!("{index}-{pass:?}"));
            fs::create_dir_all(&project).unwrap();
            let files = if pass == Pass::Truthy {
                project_files(&definition)
            } else {
                Vec::new()
            };
            for file in files {
                write_project_file(&project, &file);
            }
            shown.push(format!("{path}, {pass:?} replies"));
            cases.push(json!({
                "definition": definition,
                "inputs": inputs(&definition),
                "reply": reply(&definition, pass),
                "project_path": project,
            }));
        }
    }
    let bundled_runs = cases.len();
    for mut case in scenarios() {
        let name = case["definition"]["name"].as_str().unwrap().to_owned();
        assert_only_fakes(&name, &case["definition"]);
        let project = scratch.path().join(&name);
        fs::create_dir(&project).unwrap();
        case["project_path"] = json!(project);
        case["inputs"] = json!({});
        if case["reply"].is_null() {
            case["reply"] = json!({"success": true});
        }
        shown.push(name);
        cases.push(case);
    }

    let native: Vec<Value> = cases.iter().map(|case| native(&fx, case)).collect();
    let python = python(&fx, &home, &cases);

    let different: Vec<String> = iter::zip(&shown, iter::zip(&native, &python))
        .filter(|(_, (native, python))| native != python)
        .map(|(case, (native, python))| format!("{case}\n native {native}\n python {python}"))
        .collect();
    assert!(different.is_empty(), "{}", different.join("\n"));
    println!("{bundled_runs} runs of bundled pipelines on each engine, two per pipeline");
    println!(
        "{} synthetic runs on each engine",
        cases.len() - bundled_runs
    );
    for (case, run) in iter::zip(&shown[..bundled_runs], &native).step_by(2) {
        let status = ExecutionStatus::Completed.as_str();
        assert_eq!(run["status"], status, "{case}: {run}");
        assert_ne!(run["calls"], json!([]), "{case}: no step ran");
    }
    for (case, run) in iter::zip(&cases, &native).skip(bundled_runs) {
        let name = &case["definition"]["name"];
        assert_eq!(
            run["status"],
            ExecutionStatus::Completed.as_str(),
            "{name}: {run}"
        );
        let steps = run["steps"].as_array().unwrap();
        for (expected, status) in [("reached", "completed"), ("skipped", "skipped")] {
            assert!(
                steps
                    .iter()
                    .any(|step| step[0] == case[expected] && step[1] == status),
                "{name}: expected {} to be {status}, saw {steps:?}",
                case[expected],
            );
        }
        if let Some(call) = case.get("expected_call") {
            assert!(
                run["calls"].as_array().unwrap().contains(call),
                "{name}: {run}"
            );
        }
    }
}
