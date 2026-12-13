//! The shell commands an inline Python script's process calls run, for the provider
//! launch guard (`_analyze_python_launch` and `_python_skeleton`).
//!
//! Only process-call operands are read, never arbitrary string literals. Literal command
//! text is kept and every unknown value becomes `__gobby_dynamic__`, so an unknown value
//! never earns a help exemption.

use std::collections::HashMap;

use ruff_python_ast::{
    Expr, ExprCall, FStringPartRef, Int, InterpolatedStringElement, Number, Operator,
};

use super::python_ast::{Node, literal_string, walk};
use super::python_mutation::{Bindings, PROCESS_CALLS, call_name, imported_bindings};
use crate::normalize::python_source::ModuleAst;
use crate::normalize::words::shlex_join;

const DYNAMIC: &str = "__gobby_dynamic__";

/// The command each process call runs, in CPython's walk order, or `None` when one import
/// name has two identities and no call can be named.
pub(in crate::normalize) fn process_commands(module: &ModuleAst) -> Option<Vec<String>> {
    let walked = walk(Node::Module(module.body()));
    let bindings = imported_bindings(&walked)?;
    let mut commands = Vec::new();
    for entry in &walked {
        let Node::Expr(Expr::Call(call)) = entry.node else {
            continue;
        };
        let Some(name) = call_name(call, &bindings) else {
            continue;
        };
        if !PROCESS_CALLS.contains(&name.as_str()) {
            continue;
        }
        if let Some(command) = process_command(call, &name, &bindings) {
            commands.push(command);
        }
    }
    Some(commands)
}

fn process_command(call: &ExprCall, name: &str, bindings: &Bindings) -> Option<String> {
    // A repeated keyword is a syntax error, so the last one is the only one.
    let keywords: HashMap<Option<&str>, &Expr> = call
        .arguments
        .keywords
        .iter()
        .map(|keyword| (keyword.arg.as_ref().map(|arg| arg.as_str()), &keyword.value))
        .collect();
    let operand = call.arguments.args.first().or_else(|| {
        keywords
            .get(&Some("args"))
            .or_else(|| keywords.get(&Some("cmd")))
            .copied()
    });
    let shell = matches!(name, "os.system" | "asyncio.create_subprocess_shell")
        || keywords
            .get(&Some("shell"))
            .is_some_and(|value| !falsy_constant(value));
    let elements = match operand {
        Some(Expr::List(list)) => Some(&*list.elts),
        Some(Expr::Tuple(tuple)) => Some(&*tuple.elts),
        _ => None,
    };
    let exec = name == "asyncio.create_subprocess_exec";
    let (argv, command) = match (exec, elements) {
        (false, None) => {
            let value = skeleton(operand, bindings);
            let command = if shell {
                value.clone()
            } else {
                shlex_join(&[&value])
            };
            (vec![value], command)
        }
        (exec, elements) => {
            let operands = if exec {
                &*call.arguments.args
            } else {
                elements.unwrap_or(&[])
            };
            let argv: Vec<String> = operands
                .iter()
                .map(|arg| skeleton(Some(arg), bindings))
                .collect();
            let first = argv.first()?.clone();
            let command = if shell { first } else { shlex_join(&argv) };
            (argv, command)
        }
    };
    let executable = keywords
        .get(&Some("executable"))
        .and_then(|value| literal_string(value));
    Some(if shell {
        shlex_join(&[executable.unwrap_or("/bin/sh"), "-c", command.as_str()])
    } else if let Some(executable) = executable {
        // `shlex.split(command)[1:]`: the join above splits back into `argv`.
        let mut words = vec![executable.to_owned()];
        words.extend(argv.into_iter().skip(1));
        shlex_join(&words)
    } else {
        command
    })
}

/// `shell=False`, `None` or a zero constant, which Python compares equal to `False`.
fn falsy_constant(value: &Expr) -> bool {
    match value {
        Expr::BooleanLiteral(literal) => !literal.value,
        Expr::NoneLiteral(_) => true,
        Expr::NumberLiteral(literal) => match &literal.value {
            Number::Int(int) => *int == Int::ZERO,
            Number::Float(float) => *float == 0.0,
            Number::Complex { real, imag } => *real == 0.0 && *imag == 0.0,
        },
        _ => false,
    }
}

/// One step of the skeleton's explicit work stack.
enum Step<'a> {
    Read(Option<&'a Expr>),
    /// Concatenate the last `n` values.
    Concat(usize),
    /// `shlex.join` the last `n` values.
    ShlexJoin(usize),
    /// `separator.join` the last `n` values.
    Join(&'a str, usize),
}

/// `_python_skeleton`, iteratively: a deep tree cannot overflow the stack.
fn skeleton(node: Option<&Expr>, bindings: &Bindings) -> String {
    let mut steps = vec![Step::Read(node)];
    let mut values: Vec<String> = Vec::new();
    while let Some(step) = steps.pop() {
        match step {
            Step::Read(node) => read(node, bindings, &mut steps, &mut values),
            Step::Concat(count) => {
                let parts = values.split_off(values.len() - count);
                values.push(parts.concat());
            }
            Step::ShlexJoin(count) => {
                let parts = values.split_off(values.len() - count);
                values.push(shlex_join(&parts));
            }
            Step::Join(separator, count) => {
                let parts = values.split_off(values.len() - count);
                values.push(parts.join(separator));
            }
        }
    }
    values.pop().unwrap_or_else(|| DYNAMIC.to_owned())
}

fn read<'a>(
    node: Option<&'a Expr>,
    bindings: &Bindings,
    steps: &mut Vec<Step<'a>>,
    values: &mut Vec<String>,
) {
    let value = match node {
        Some(Expr::StringLiteral(literal)) => literal.value.to_str().to_owned(),
        Some(Expr::FString(fstring)) => fstring
            .value
            .iter()
            .flat_map(|part| match part {
                FStringPartRef::Literal(literal) => vec![literal.value.to_string()],
                FStringPartRef::FString(fstring) => fstring
                    .elements
                    .iter()
                    .map(|element| match element {
                        InterpolatedStringElement::Literal(literal) => literal.value.to_string(),
                        InterpolatedStringElement::Interpolation(_) => DYNAMIC.to_owned(),
                    })
                    .collect(),
            })
            .collect(),
        Some(Expr::BinOp(binop)) if binop.op == Operator::Add => {
            steps.extend([
                Step::Concat(2),
                Step::Read(Some(&binop.right)),
                Step::Read(Some(&binop.left)),
            ]);
            return;
        }
        Some(Expr::BinOp(binop)) if binop.op == Operator::Mod => {
            literal_string(&binop.left).map_or_else(|| DYNAMIC.to_owned(), str::to_owned)
        }
        Some(Expr::Call(call)) => {
            let Expr::Attribute(attribute) = &*call.func else {
                values.push(DYNAMIC.to_owned());
                return;
            };
            let receiver = literal_string(&attribute.value);
            if let (Some(receiver), "format") = (receiver, attribute.attr.as_str()) {
                receiver.to_owned()
            } else {
                let elements = match call.arguments.args.first() {
                    Some(Expr::List(list)) => &list.elts,
                    Some(Expr::Tuple(tuple)) => &tuple.elts,
                    _ => {
                        values.push(DYNAMIC.to_owned());
                        return;
                    }
                };
                let join = if call_name(call, bindings).as_deref() == Some("shlex.join") {
                    Step::ShlexJoin(elements.len())
                } else if let (Some(separator), "join") = (receiver, attribute.attr.as_str()) {
                    Step::Join(separator, elements.len())
                } else {
                    values.push(DYNAMIC.to_owned());
                    return;
                };
                steps.push(join);
                steps.extend(
                    elements
                        .iter()
                        .rev()
                        .map(|element| Step::Read(Some(element))),
                );
                return;
            }
        }
        _ => DYNAMIC.to_owned(),
    };
    values.push(value);
}
