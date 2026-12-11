use gobby_workflows::normalize::python_source::ast::{self, Expr, Stmt};
use gobby_workflows::normalize::python_source::{
    ExpressionAst, ModuleAst, PythonSourceError, parse_expression, parse_expression_with_parser,
    parse_module, parse_module_with_parser,
};
use ruff_python_parser::{Mode, ParseOptions, Parsed, parse_unchecked};
use serde_json::{Value, json};

use super::rule_n2_support::{Handler, require_handler};

pub(super) const HANDLERS: &[(&str, Handler)] = &[
    ("python_source.parse_module", parse_module_view),
    ("python_source.parse_expression", parse_expression_view),
    ("python_source.injected_rejection", injected_rejection),
    ("python_source.injected_acceptance", injected_acceptance),
];
const NATIVE_DEPTH_BOUND: usize = 6000;

// D18 entries pair each measured CPython-accepted mismatch with its native error.
const MEASURED_MISMATCHES: &[(&str, &str)] = &[];

fn oracle_rows(data: &str, version: &str) -> Vec<Value> {
    let mut fixture: Value = serde_json::from_str(data).expect("valid recorded Python fixture");
    assert_eq!(fixture["cpython_version"], version);
    let Value::Array(rows) = std::mem::take(&mut fixture["rows"]) else {
        panic!("expected recorded Python rows");
    };
    assert!(!rows.is_empty(), "missing recorded Python rows");
    rows
}

fn cpython_314_rows() -> Vec<Value> {
    oracle_rows(
        include_str!("../fixtures/rule_n2/python_source_3_14.json"),
        "3.14.3",
    )
}

fn oracle_case<'a>(rows: &'a [Value], id: &str) -> &'a Value {
    rows.iter()
        .find(|row| row["id"] == id)
        .unwrap_or_else(|| panic!("missing recorded Python case {id}"))
}

fn source(row: &Value) -> String {
    if let Some(source) = row["source"].as_str() {
        return source.to_owned();
    }
    let builder = &row["builder"];
    let count = builder["count"].as_u64().expect("recorded builder count");
    let count = usize::try_from(count).expect("builder count fits usize");
    match builder["kind"].as_str() {
        Some("unary_prefix") => "-".repeat(count) + "1",
        Some("wide_flat") => "value\n".repeat(count),
        Some("binary_chain") => format!("1{}", "+1".repeat(count)),
        Some("postfix_call_chain") => format!("f{}", "()".repeat(count)),
        Some("attribute_chain") => format!("a{}", ".b".repeat(count)),
        other => panic!("unexpected Python source builder {other:?}"),
    }
}

fn run_case(row: &Value, view: &str, module: Handler, expression: Handler) -> Value {
    let handle = match row["mode"].as_str() {
        Some("exec") => module,
        Some("eval") => expression,
        other => panic!("invalid recorded Python mode {other:?}"),
    };
    handle(&json!({"source": source(row), "view": view}))
}

fn assert_accepted_categories(row: &Value, output: Value) {
    assert_eq!(row["result"], "accepted", "{}", row["id"]);
    let expected = match MEASURED_MISMATCHES.iter().find(|(id, _)| row["id"] == *id) {
        Some((_, reason)) => json!({"err": reason}),
        None => json!({"ok": {"categories": row["categories"]}}),
    };
    assert_eq!(output, expected, "{}", row["id"]);
}

#[test]
fn parser_expression_and_module_modes() {
    let module = require_handler("python_source.parse_module");
    let expression = require_handler("python_source.parse_expression");

    let corpus: Value = serde_json::from_str(include_str!(
        "../../../../tests/contracts/rules/normalize_vectors.json"
    ))
    .expect("valid normalizer corpus");
    let vectors = corpus["vectors"].as_array().expect("normalizer vectors");
    let parser_vectors: Vec<_> = vectors
        .iter()
        .filter(|row| row["entry"] == "gobby.utils.python_source.parse_agent_source")
        .collect();
    for id in [
        "required-gobby.utils.python_source.parse_agent_source",
        "realistic-utils.python_source.parse_agent_source",
    ] {
        let row = parser_vectors
            .iter()
            .find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("missing parser vector {id}"));
        let input = json!({"source": row["input"]["args"][0], "view": "dump"});
        assert_eq!(module(&input), json!({"ok": row["expect"]}), "{id}");
    }

    let rows = cpython_314_rows();
    for id in ["ordinary-module", "ordinary-expression"] {
        let row = oracle_case(&rows, id);
        assert_accepted_categories(row, run_case(row, "categories", module, expression));
    }

    let invalid_module = oracle_case(&rows, "invalid-module");
    assert_eq!(invalid_module["result"], "SyntaxError");
    assert_eq!(
        run_case(invalid_module, "categories", module, expression),
        json!({"err": "Syntax"})
    );
    let eval_statement = oracle_case(&rows, "eval-statement");
    assert_eq!(eval_statement["result"], "SyntaxError");
    let output = run_case(eval_statement, "categories", module, expression);
    assert!(
        matches!(output["err"].as_str(), Some("Syntax" | "UnsupportedSyntax")),
        "eval must refuse a statement, got {output}"
    );

    let invalid_expression = oracle_case(&rows, "invalid-expression");
    assert_eq!(invalid_expression["result"], "SyntaxError");
    let output = run_case(invalid_expression, "categories", module, expression);
    assert!(
        output["ok"].is_object()
            || matches!(output["err"].as_str(), Some("Syntax" | "UnsupportedSyntax")),
        "CPython syntax rejection must produce syntax disposition or an analyzed tree, got {output}"
    );
}

#[test]
fn cpython_314_module_and_expression_acceptance() {
    let module = require_handler("python_source.parse_module");
    let expression = require_handler("python_source.parse_expression");
    let rows_314 = cpython_314_rows();
    let rows_313 = oracle_rows(
        include_str!("../fixtures/rule_n2/python_source_3_13.json"),
        "3.13.12",
    );

    for id in [
        "unparenthesized-except",
        "t-string-module",
        "t-string-expression",
    ] {
        let old = oracle_case(&rows_313, id);
        let row = oracle_case(&rows_314, id);
        assert_eq!(old["mode"], row["mode"], "{id}");
        assert_eq!(old["source"], row["source"], "{id}");
        assert_eq!(old["result"], "SyntaxError", "{id}");
        assert_accepted_categories(row, run_case(row, "categories", module, expression));
    }
}

#[test]
fn ruff_only_rejections_are_restrictive() {
    let reject = require_handler("python_source.injected_rejection");
    let rows = cpython_314_rows();
    let row = oracle_case(&rows, "source-free-rejection");
    assert_eq!(row["result"], "accepted");
    let marker = row["source"].as_str().expect("recorded source");
    let output = reject(&json!({
        "source": marker,
        "mode": row["mode"],
        "parser_fixture": "opaque_failure",
        "evidence": "injected-fixture",
    }));
    assert_eq!(output["err"], "OpaqueParserFailure");
    assert!(output.get("ok").is_none(), "parser returned a tree");
    assert!(
        !output.to_string().contains(marker),
        "error leaked its input"
    );
}

#[test]
fn cpython_rejection_ruff_acceptance_uses_tree() {
    let accept = require_handler("python_source.injected_acceptance");
    let rows = cpython_314_rows();
    let row = oracle_case(&rows, "eval-statement");
    assert_eq!(row["result"], "SyntaxError");
    let output = accept(&json!({
        "source": row["source"],
        "mode": row["mode"],
        "parser_fixture": "parsed_name_expression",
        "evidence": "injected-fixture",
    }));
    assert_eq!(output, json!({"ok": {"categories": ["Name"]}}));
}

#[test]
fn python_depth_last_accepted_is_analyzed() {
    let module = require_handler("python_source.parse_module");
    let expression = require_handler("python_source.parse_expression");
    let rows = cpython_314_rows();

    for (mode, category) in [("exec", "Expr"), ("eval", "UnaryOp")] {
        let id = format!("unary-{mode}-{NATIVE_DEPTH_BOUND}");
        let row = oracle_case(&rows, &id);
        assert_eq!(row["mode"], mode, "{id}");
        assert_eq!(row["builder"]["count"], NATIVE_DEPTH_BOUND, "{id}");
        assert_eq!(
            run_case(row, "unary_prefix", module, expression),
            json!({"ok": {"categories": [category], "prefix_count": NATIVE_DEPTH_BOUND}}),
            "{id}: CPython result {}",
            row["result"]
        );
    }

    let row = oracle_case(&rows, "wide-flat-module");
    assert_eq!(row["result"], "accepted");
    assert_eq!(row["builder"]["count"], 50_000);
    assert_eq!(row["category_runs"], json!([["Expr", 50_000]]));
    assert_eq!(
        run_case(row, "category_runs", module, expression),
        json!({"ok": {"category_runs": row["category_runs"]}})
    );
}

#[test]
fn python_depth_next_is_restrictive() {
    let module = require_handler("python_source.parse_module");
    let expression = require_handler("python_source.parse_expression");
    let rows = cpython_314_rows();

    for mode in ["exec", "eval"] {
        let count = NATIVE_DEPTH_BOUND + 1;
        let id = format!("unary-{mode}-{count}");
        let row = oracle_case(&rows, &id);
        assert_eq!(row["mode"], mode, "{id}");
        assert_eq!(row["builder"]["count"], count, "{id}");
        assert_eq!(
            run_case(row, "unary_prefix", module, expression),
            json!({"err": "Depth"}),
            "{id}: CPython result {}",
            row["result"]
        );
    }
}

#[test]
fn python_depth_bounds_left_deep_operator_and_postfix_chains() {
    let module = require_handler("python_source.parse_module");
    let expression = require_handler("python_source.parse_expression");
    let rows = cpython_314_rows();

    for (kind, expression_category) in [
        ("binary_chain", "BinOp"),
        ("postfix_call_chain", "Call"),
        ("attribute_chain", "Attribute"),
    ] {
        for (mode, category) in [("exec", "Expr"), ("eval", expression_category)] {
            for count in [NATIVE_DEPTH_BOUND, NATIVE_DEPTH_BOUND + 1, 100_000] {
                let id = format!("left-deep-{kind}-{mode}-{count}");
                let row = oracle_case(&rows, &id);
                assert_eq!(row["mode"], mode, "{id}");
                assert_eq!(
                    row["builder"],
                    json!({"kind": kind, "count": count}),
                    "{id}"
                );
                let expected = if count == NATIVE_DEPTH_BOUND {
                    json!({"ok": {"categories": [category]}})
                } else {
                    json!({"err": "Depth"})
                };
                assert_eq!(
                    run_case(row, "categories", module, expression),
                    expected,
                    "{id}: CPython result {}",
                    row["result"]
                );
            }
        }
    }
}

fn text<'a>(input: &'a Value, field: &str) -> &'a str {
    input[field]
        .as_str()
        .unwrap_or_else(|| panic!("missing {field} input"))
}

fn refusal(error: PythonSourceError) -> Value {
    let name = match error {
        PythonSourceError::Syntax { .. } => "Syntax",
        PythonSourceError::UnsupportedSyntax { .. } => "UnsupportedSyntax",
        PythonSourceError::OpaqueParserFailure => "OpaqueParserFailure",
        PythonSourceError::Depth { .. } => "Depth",
        PythonSourceError::Resource => "Resource",
    };
    json!({"err": name})
}

fn parse_module_view(input: &Value) -> Value {
    match parse_module(text(input, "source")) {
        Ok(module) => json!({"ok": module_view(&module, text(input, "view"))}),
        Err(error) => refusal(error),
    }
}

fn parse_expression_view(input: &Value) -> Value {
    match parse_expression(text(input, "source")) {
        Ok(expression) => json!({"ok": expression_view(&expression, text(input, "view"))}),
        Err(error) => refusal(error),
    }
}

// The injected parsers replace only the Ruff call; preflight and mapping run for real.
fn name_module(_: &str, _: Mode) -> Parsed<ast::Mod> {
    parse_unchecked("name", ParseOptions::from(Mode::Module))
}

fn name_expression(_: &str, _: Mode) -> Parsed<ast::Mod> {
    parse_unchecked("name", ParseOptions::from(Mode::Expression))
}

fn injected_rejection(input: &Value) -> Value {
    assert_eq!(input["parser_fixture"], "opaque_failure");
    assert_eq!(input["evidence"], "injected-fixture");
    let source = text(input, "source");
    // The fixture parser returns the other mode's tree, an adapter-contract failure.
    let result = match text(input, "mode") {
        "exec" => parse_module_with_parser(source, name_expression).map(drop),
        "eval" => parse_expression_with_parser(source, name_module).map(drop),
        other => panic!("invalid mode {other}"),
    };
    match result {
        Ok(()) => json!({"ok": "unexpected tree"}),
        Err(error) => refusal(error),
    }
}

fn injected_acceptance(input: &Value) -> Value {
    assert_eq!(input["parser_fixture"], "parsed_name_expression");
    assert_eq!(input["evidence"], "injected-fixture");
    let source = text(input, "source");
    match text(input, "mode") {
        "exec" => match parse_module_with_parser(source, name_module) {
            Ok(module) => json!({"ok": module_view(&module, "categories")}),
            Err(error) => refusal(error),
        },
        "eval" => match parse_expression_with_parser(source, name_expression) {
            Ok(expression) => json!({"ok": expression_view(&expression, "categories")}),
            Err(error) => refusal(error),
        },
        other => panic!("invalid mode {other}"),
    }
}

fn module_view(module: &ModuleAst, view: &str) -> Value {
    let categories: Vec<&str> = module.body().iter().map(statement_category).collect();
    match view {
        "dump" => Value::String(dump_module(module.body())),
        "categories" => json!({"categories": categories}),
        "unary_prefix" => {
            let [Stmt::Expr(statement)] = module.body() else {
                panic!("unary_prefix view needs one expression statement");
            };
            json!({"categories": categories, "prefix_count": prefix_count(&statement.value)})
        }
        "category_runs" => {
            let mut runs: Vec<(&str, u64)> = Vec::new();
            for category in categories {
                match runs.last_mut() {
                    Some((last, count)) if *last == category => *count += 1,
                    _ => runs.push((category, 1)),
                }
            }
            json!({"category_runs": runs})
        }
        other => panic!("unknown module view {other}"),
    }
}

fn expression_view(expression: &ExpressionAst, view: &str) -> Value {
    let expression = expression.expression();
    let categories = [expression_category(expression)];
    match view {
        "categories" => json!({"categories": categories}),
        "unary_prefix" => {
            json!({"categories": categories, "prefix_count": prefix_count(expression)})
        }
        other => panic!("unknown expression view {other}"),
    }
}

// Iterative: the chain can be 6000 levels deep.
fn prefix_count(mut expression: &Expr) -> usize {
    let mut count = 0;
    while let Expr::UnaryOp(unary) = expression {
        count += 1;
        expression = &unary.operand;
    }
    count
}

// CPython class names for the categories the fixtures record.
fn statement_category(statement: &Stmt) -> &'static str {
    match statement {
        Stmt::Expr(_) => "Expr",
        Stmt::Assign(_) => "Assign",
        Stmt::Try(_) => "Try",
        _ => panic!("categories view has no name for this statement kind"),
    }
}

fn expression_category(expression: &Expr) -> &'static str {
    match expression {
        Expr::Name(_) => "Name",
        Expr::BinOp(_) => "BinOp",
        Expr::UnaryOp(_) => "UnaryOp",
        Expr::Call(_) => "Call",
        Expr::Attribute(_) => "Attribute",
        Expr::TString(_) => "TemplateStr",
        _ => panic!("categories view has no name for this expression kind"),
    }
}

// `ast.dump` for the shallow corpus vectors only.
fn dump_module(body: &[Stmt]) -> String {
    if body.is_empty() {
        return "Module()".to_owned();
    }
    let statements: Vec<String> = body.iter().map(dump_statement).collect();
    format!("Module(body=[{}])", statements.join(", "))
}

fn dump_statement(statement: &Stmt) -> String {
    match statement {
        Stmt::Expr(statement) => format!("Expr(value={})", dump_expression(&statement.value)),
        _ => panic!("dump view has no mapping for this statement kind"),
    }
}

fn dump_expression(expression: &Expr) -> String {
    match expression {
        Expr::Name(name) => {
            assert_eq!(
                name.ctx,
                ast::ExprContext::Load,
                "dump view maps Load names only"
            );
            format!("Name(id='{}', ctx=Load())", name.id)
        }
        Expr::NumberLiteral(ast::ExprNumberLiteral {
            value: ast::Number::Int(value),
            ..
        }) => format!("Constant(value={value})"),
        Expr::Call(call) => {
            assert!(
                call.arguments.keywords.is_empty(),
                "dump view maps positional calls only"
            );
            let func = dump_expression(&call.func);
            if call.arguments.args.is_empty() {
                return format!("Call(func={func})");
            }
            let args: Vec<String> = call.arguments.args.iter().map(dump_expression).collect();
            format!("Call(func={func}, args=[{}])", args.join(", "))
        }
        _ => panic!("dump view has no mapping for this expression kind"),
    }
}
