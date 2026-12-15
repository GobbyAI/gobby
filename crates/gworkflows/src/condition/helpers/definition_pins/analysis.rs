//! The parsed-source half of `definition_pins` (`condition_helpers_definition_pins.py:74-191,
//! 211-337`): bindings, prompt prose, then the pins of every node `ast.walk` reaches.
//!
//! Every trace through a binding or a nested expression counts toward a depth and a step budget,
//! and every text a trace folds counts toward a byte budget before it is built. CPython raises
//! `RecursionError` past about 1,000 frames and has no step or byte bound; here any limit refuses
//! the source, and a refusal keeps the guard.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;

use super::walk::{Node, children, walk};
use super::yaml::{self, YamlLoader};
use super::{PinRefusal, SELECTION_FIELDS, TEMPLATE_TREE, template_parts};
use crate::normalize::python_source::ModuleAst;
use crate::normalize::python_source::ast::{self, Expr, Operator, Stmt};
use crate::seams::MAX_SOURCE_BYTES;

/// Nested traces one pin check follows before it refuses, as CPython's recursion limit does.
pub(super) const TRACE_DEPTH: usize = 1_000;
/// Trace steps one source spends before it refuses: aliases may fan out exponentially.
pub(super) const TRACE_STEPS: usize = 1_000_000;
/// Bytes of folded text one source builds before it refuses: a binding used twice doubles them.
pub(super) const TRACE_BYTES: usize = 4 * MAX_SOURCE_BYTES;

const RED_ZONE: usize = 128 * 1024;
const SEGMENT: usize = 1024 * 1024;

static DEFINITION_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)agent|definition|pipeline|workflow|rule|\b(?:defs|registry|loader)\b")
        .expect("definition context pattern")
});
static LOOKUP: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(?:load|resolve|lookup|select|get|find|run)(?:$|_(?:by_name|agent|definition|pipeline|workflow|step_workflow|rule)(?:_|$))",
    )
    .expect("lookup callee pattern")
});
static CREATOR_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)definition|pipeline|workflow|rule").expect("creator context pattern")
});
static READER_CONTEXT: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)load|read|open|parse|source_texts").expect("reader context pattern")
});
static SESSION_FOLDER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^session-\d+$").expect("session folder pattern"));

type Traced<T> = Result<T, PinRefusal>;

/// What a name is bound to: an expression, or an import alias's `ast.Name(id=alias.name)`.
#[derive(Clone, Copy)]
enum Bound<'a> {
    Expr(&'a Expr),
    Name(&'a str),
}

struct Trace<'a, 'n> {
    names: &'n BTreeSet<String>,
    yaml: YamlLoader<'n>,
    bindings: HashMap<&'a str, Bound<'a>>,
    seen: Vec<&'a str>,
    depth: usize,
    steps: usize,
    bytes: usize,
}

/// `definition_pins` after `ast.parse` succeeded; `pins` holds the mentions already found.
pub(super) fn module_pins(
    module: &ModuleAst,
    names: &BTreeSet<String>,
    yaml: YamlLoader<'_>,
    mut pins: Vec<String>,
) -> Traced<Vec<String>> {
    let order = walk(module.body().iter().map(Node::Stmt));
    let mut trace = Trace {
        names,
        yaml,
        bindings: HashMap::new(),
        seen: Vec::new(),
        depth: 0,
        steps: 0,
        bytes: 0,
    };
    for node in &order {
        trace.bind(node);
    }
    let prose = trace.prose(&order)?;
    for node in &order {
        let skipped = match node {
            Node::Expr(expr) => prose.contains(&address(expr)),
            Node::Text(_, owner) => prose.contains(&address(owner)),
            _ => false,
        };
        if !skipped {
            trace.node_pins(node, &mut pins)?;
        }
    }
    Ok(pins)
}

fn address(expr: &Expr) -> usize {
    std::ptr::from_ref(expr) as usize
}

fn name_id(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::Name(name) => Some(name.id.as_str()),
        _ => None,
    }
}

fn string_constant(expr: &Expr) -> Option<&str> {
    match expr {
        Expr::StringLiteral(literal) => Some(literal.value.to_str()),
        _ => None,
    }
}

/// The length `parts.join(separator)` builds.
fn joined_len(parts: &[String], separator: &str) -> usize {
    let text: usize = parts.iter().map(String::len).sum();
    text + separator.len() * parts.len().saturating_sub(1)
}

fn args(call: &ast::ExprCall) -> &[Expr] {
    &call.arguments.args
}

impl<'a> Trace<'a, '_> {
    fn bind(&mut self, node: &Node<'a>) {
        match *node {
            Node::Stmt(Stmt::Assign(assign)) => {
                for target in &assign.targets {
                    if let Some(id) = name_id(target) {
                        self.bindings.insert(id, Bound::Expr(&assign.value));
                    }
                }
            }
            Node::Stmt(Stmt::AnnAssign(assign)) => {
                if let (Some(id), Some(value)) = (name_id(&assign.target), assign.value.as_deref())
                {
                    self.bindings.insert(id, Bound::Expr(value));
                }
            }
            Node::Arg(parameter) => {
                if let Some(annotation) = parameter.annotation.as_deref() {
                    self.bindings
                        .insert(parameter.name.as_str(), Bound::Expr(annotation));
                }
            }
            Node::Alias(alias) => {
                if let Some(asname) = &alias.asname {
                    self.bindings
                        .insert(asname.as_str(), Bound::Name(alias.name.as_str()));
                }
            }
            _ => {}
        }
    }

    /// One more nested trace, refused past the depth or step budget.
    fn enter(&mut self) -> Traced<()> {
        self.steps += 1;
        if self.steps > TRACE_STEPS {
            return Err(PinRefusal::Resource);
        }
        self.depth += 1;
        if self.depth > TRACE_DEPTH {
            self.depth -= 1;
            return Err(PinRefusal::Depth);
        }
        Ok(())
    }

    fn leave(&mut self) {
        self.depth -= 1;
    }

    /// Spends `len` bytes of folded text before it is built, refused past the byte budget.
    fn charge(&mut self, len: usize) -> Traced<()> {
        self.bytes = self.bytes.saturating_add(len);
        if self.bytes > TRACE_BYTES {
            return Err(PinRefusal::Resource);
        }
        Ok(())
    }

    /// The binding `id` resolves to on this trace, when it is bound and not already followed.
    fn follow(&self, id: &str) -> Option<(&'a str, Bound<'a>)> {
        let (&key, &bound) = self.bindings.get_key_value(id)?;
        (!self.seen.contains(&key)).then_some((key, bound))
    }

    fn through<T>(&mut self, key: &'a str, run: impl FnOnce(&mut Self) -> Traced<T>) -> Traced<T> {
        self.seen.push(key);
        let result = run(self);
        self.seen.pop();
        result
    }

    /// `_string`: the literal text an expression folds to, `""` when it does not.
    fn string(&mut self, bound: Bound<'a>) -> Traced<String> {
        self.enter()?;
        let result = stacker::maybe_grow(RED_ZONE, SEGMENT, || self.string_node(bound));
        self.leave();
        result
    }

    fn string_node(&mut self, bound: Bound<'a>) -> Traced<String> {
        let expr = match bound {
            Bound::Name(id) => return self.string_name(id),
            Bound::Expr(expr) => expr,
        };
        Ok(match expr {
            Expr::StringLiteral(literal) => {
                let value = literal.value.to_str();
                self.charge(value.len())?;
                value.to_owned()
            }
            Expr::Name(name) => return self.string_name(name.id.as_str()),
            Expr::BinOp(op) if matches!(op.op, Operator::Add | Operator::Div) => {
                let separator = if op.op == Operator::Div { "/" } else { "" };
                let left = self.string(Bound::Expr(&op.left))?;
                let right = self.string(Bound::Expr(&op.right))?;
                self.charge(left.len() + separator.len() + right.len())?;
                format!("{left}{separator}{right}")
            }
            Expr::Call(call) => match call.func.as_ref() {
                Expr::Name(name) if name.id.as_str() == "Path" => match args(call).first() {
                    Some(first) => self.string(Bound::Expr(first))?,
                    None => String::new(),
                },
                Expr::Attribute(attribute) if attribute.attr.as_str() == "joinpath" => {
                    let mut parts = vec![self.string(Bound::Expr(&attribute.value))?];
                    for arg in args(call) {
                        parts.push(self.string(Bound::Expr(arg))?);
                    }
                    self.charge(joined_len(&parts, "/"))?;
                    parts.join("/")
                }
                _ => String::new(),
            },
            _ => String::new(),
        })
    }

    fn string_name(&mut self, id: &str) -> Traced<String> {
        match self.follow(id) {
            Some((key, bound)) => self.through(key, |trace| trace.string(bound)),
            None => Ok(String::new()),
        }
    }

    /// `_context`: the names and attributes of `bound`'s subtree, aliases traced.
    fn context(&mut self, bound: Bound<'a>) -> Traced<String> {
        self.enter()?;
        let result = stacker::maybe_grow(RED_ZONE, SEGMENT, || self.context_node(bound));
        self.leave();
        result
    }

    fn context_node(&mut self, bound: Bound<'a>) -> Traced<String> {
        let mut parts: Vec<String> = Vec::new();
        let nodes = match bound {
            Bound::Name(id) => {
                parts.push(id.to_owned());
                if let Some((key, bound)) = self.follow(id) {
                    parts.push(self.through(key, |trace| trace.context(bound))?);
                }
                self.charge(joined_len(&parts, " "))?;
                return Ok(parts.join(" "));
            }
            Bound::Expr(expr) => walk([Node::Expr(expr)]),
        };
        for node in nodes {
            self.steps += 1;
            if self.steps > TRACE_STEPS {
                return Err(PinRefusal::Resource);
            }
            match node {
                Node::Expr(Expr::Name(name)) => {
                    parts.push(name.id.as_str().to_owned());
                    if let Some((key, bound)) = self.follow(name.id.as_str()) {
                        parts.push(self.through(key, |trace| trace.context(bound))?);
                    }
                }
                Node::Expr(Expr::Attribute(attribute)) => parts.push(attribute.attr.to_string()),
                _ => {}
            }
        }
        self.charge(joined_len(&parts, " "))?;
        Ok(parts.join(" "))
    }

    /// `_selection_values`: the catalog names `bound` selects.
    fn selection(&mut self, bound: Bound<'a>, selector: bool) -> Traced<Vec<String>> {
        self.enter()?;
        let result =
            stacker::maybe_grow(RED_ZONE, SEGMENT, || self.selection_node(bound, selector));
        self.leave();
        result
    }

    fn selection_node(&mut self, bound: Bound<'a>, selector: bool) -> Traced<Vec<String>> {
        let id = match bound {
            Bound::Name(id) => Some(id),
            Bound::Expr(expr) => name_id(expr),
        };
        if let Some((key, bound)) = id.and_then(|id| self.follow(id)) {
            return self.through(key, |trace| trace.selection(bound, selector));
        }
        let elements: Option<Vec<&'a Expr>> = match bound {
            Bound::Expr(Expr::List(list)) => Some(list.elts.iter().collect()),
            Bound::Expr(Expr::Tuple(tuple)) => Some(tuple.elts.iter().collect()),
            Bound::Expr(Expr::Set(set)) => Some(set.elts.iter().collect()),
            Bound::Expr(Expr::Dict(dict)) => Some(
                dict.items
                    .iter()
                    .filter_map(|item| item.key.as_ref())
                    .collect(),
            ),
            _ => None,
        };
        if let Some(elements) = elements {
            let mut pins = Vec::new();
            for element in elements {
                pins.extend(self.selection(Bound::Expr(element), selector)?);
            }
            return Ok(pins);
        }
        // `_string(node, bindings)` starts a trace of its own: the followed names do not carry.
        let followed = std::mem::take(&mut self.seen);
        let value = self.string(bound);
        self.seen = followed;
        let value = value?;
        if selector && !value.starts_with("name:") {
            return Ok(Vec::new());
        }
        let value = value.strip_prefix("name:").unwrap_or(&value);
        Ok(self.pin(value).into_iter().collect())
    }

    fn pin(&self, name: &str) -> Option<String> {
        self.names
            .contains(name)
            .then(|| format!("definition:{name}"))
    }

    /// `_definition_field`: whether an operand names a selection field.
    fn definition_field(&mut self, expr: &'a Expr) -> Traced<bool> {
        let field = match expr {
            Expr::Name(name) => name.id.as_str().to_owned(),
            Expr::Attribute(attribute) => attribute.attr.to_string(),
            Expr::Subscript(subscript) => self.string(Bound::Expr(&subscript.slice))?,
            Expr::Call(call) => match (call.func.as_ref(), args(call).first()) {
                (Expr::Attribute(attribute), Some(first)) if attribute.attr.as_str() == "get" => {
                    self.string(Bound::Expr(first))?
                }
                _ => return Ok(false),
            },
            _ => return Ok(false),
        };
        Ok(SELECTION_FIELDS.contains(&field.trim_start_matches('_')))
    }

    /// The prompt prose `definition_pins` skips: `AgentPromptBlocks(...)` calls with their
    /// arguments, `prompts=` keyword values and `"prompts"` dict values.
    fn prose(&mut self, order: &[Node<'a>]) -> Traced<HashSet<usize>> {
        let mut prose = HashSet::new();
        for node in order {
            match *node {
                Node::Expr(expr @ Expr::Call(call)) => {
                    let context = self.context(Bound::Expr(&call.func))?;
                    if context
                        .split_whitespace()
                        .any(|word| word == "AgentPromptBlocks")
                    {
                        prose.insert(address(expr));
                        for arg in args(call) {
                            prose_nodes(arg, &mut prose);
                        }
                        for keyword in &call.arguments.keywords {
                            prose_nodes(&keyword.value, &mut prose);
                        }
                    }
                }
                Node::Keyword(keyword)
                    if keyword
                        .arg
                        .as_ref()
                        .is_some_and(|arg| arg.as_str() == "prompts") =>
                {
                    prose_nodes(&keyword.value, &mut prose);
                }
                Node::Expr(Expr::Dict(dict)) => {
                    for item in &dict.items {
                        if item.key.as_ref().and_then(string_constant) == Some("prompts") {
                            prose_nodes(&item.value, &mut prose);
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(prose)
    }

    fn node_pins(&mut self, node: &Node<'a>, pins: &mut Vec<String>) -> Traced<()> {
        match *node {
            Node::Expr(Expr::Call(call)) => self.call_pins(call, pins)?,
            Node::Expr(Expr::Subscript(subscript)) => {
                let context = self.context(Bound::Expr(&subscript.value))?;
                let value = self.string(Bound::Expr(&subscript.slice))?;
                if DEFINITION_CONTEXT.is_match(&context) {
                    pins.extend(self.pin(&value));
                }
            }
            Node::Expr(Expr::Dict(dict)) => self.dict_pins(dict, pins)?,
            Node::Stmt(Stmt::Assign(assign)) => {
                if assign
                    .targets
                    .iter()
                    .filter_map(name_id)
                    .any(|id| SELECTION_FIELDS.contains(&id))
                {
                    pins.extend(self.selection(Bound::Expr(&assign.value), false)?);
                }
            }
            Node::Stmt(Stmt::AnnAssign(assign)) => {
                let field =
                    name_id(&assign.target).is_some_and(|id| SELECTION_FIELDS.contains(&id));
                if let (true, Some(value)) = (field, assign.value.as_deref()) {
                    pins.extend(self.selection(Bound::Expr(value), false)?);
                }
            }
            Node::Expr(Expr::Compare(compare)) => {
                let mut field = false;
                for operand in compare.operands.iter() {
                    if self.definition_field(operand)? {
                        field = true;
                        break;
                    }
                }
                if field {
                    for operand in compare.operands.iter() {
                        pins.extend(self.selection(Bound::Expr(operand), false)?);
                    }
                }
            }
            Node::Expr(Expr::StringLiteral(literal)) => {
                self.constant_pins(literal.value.to_str(), pins)?;
            }
            Node::Text(ref text, _) => self.constant_pins(text, pins)?,
            _ => {}
        }
        Ok(())
    }

    fn call_pins(&mut self, call: &'a ast::ExprCall, pins: &mut Vec<String>) -> Traced<()> {
        let call_context = self.context(Bound::Expr(&call.func))?;
        if let Expr::Attribute(attribute) = call.func.as_ref() {
            let path = self
                .string(Bound::Expr(&attribute.value))?
                .replace('\\', "/");
            let method = attribute.attr.as_str();
            if let Some(index) = path.find(TEMPLATE_TREE) {
                if matches!(method, "read_text" | "read_bytes" | "open") {
                    pins.push(format!("template:{}", &path[index..]));
                } else if matches!(method, "glob" | "rglob") {
                    let pattern = match args(call).first() {
                        Some(first) => self.string(Bound::Expr(first))?,
                        None => String::new(),
                    };
                    let named = template_parts(&pattern).any(|part| self.names.contains(part));
                    let wildcard = pattern.contains(['*', '?', '[']);
                    if !pattern.is_empty() && (named || !wildcard) {
                        pins.push(format!("template:{}/{pattern}", &path[index..]));
                    }
                }
            }
        }
        let selection = DEFINITION_CONTEXT.is_match(&call_context);
        let callee = match call.func.as_ref() {
            Expr::Attribute(attribute) => attribute.attr.as_str(),
            Expr::Name(name) => name.id.as_str(),
            _ => "",
        }
        .trim_start_matches('_');
        let lookup = LOOKUP.is_match(callee) || callee.to_lowercase().contains("definition");
        let creator = matches!(callee, "create" | "register" | "insert" | "upsert")
            && CREATOR_CONTEXT.is_match(&call_context);
        if selection && (lookup || creator) {
            for arg in args(call) {
                pins.extend(self.selection(Bound::Expr(arg), false)?);
            }
        }
        for keyword in &call.arguments.keywords {
            let Some(arg) = keyword.arg.as_ref().map(|arg| arg.as_str()) else {
                continue;
            };
            if SELECTION_FIELDS.contains(&arg) || (arg == "name" && selection) {
                pins.extend(self.selection(Bound::Expr(&keyword.value), false)?);
            } else if matches!(arg, "include" | "exclude") {
                pins.extend(self.selection(Bound::Expr(&keyword.value), true)?);
            }
        }
        if READER_CONTEXT.is_match(&call_context) {
            for arg in args(call) {
                let value = self.string(Bound::Expr(arg))?.replace('\\', "/");
                if let Some(index) = value.find(TEMPLATE_TREE) {
                    pins.push(format!("template:{}", &value[index..]));
                }
            }
        }
        Ok(())
    }

    fn dict_pins(&mut self, dict: &'a ast::ExprDict, pins: &mut Vec<String>) -> Traced<()> {
        let keys = || {
            dict.items
                .iter()
                .filter_map(|item| item.key.as_ref().and_then(string_constant))
        };
        let mut definition =
            keys().any(|key| matches!(key, "prompts" | "steps" | "effects" | "event"));
        for item in &dict.items {
            if item.key.as_ref().and_then(string_constant) == Some("type") {
                let kind = self.string(Bound::Expr(&item.value))?;
                definition |= matches!(kind.as_str(), "agent" | "rule" | "workflow" | "pipeline");
            }
        }
        for item in &dict.items {
            let field = match item.key.as_ref() {
                Some(Expr::StringLiteral(literal)) => literal.value.to_str(),
                Some(Expr::Name(name)) => name.id.as_str(),
                _ => continue,
            };
            if SELECTION_FIELDS.contains(&field) || (field == "name" && definition) {
                pins.extend(self.selection(Bound::Expr(&item.value), false)?);
            } else if matches!(field, "include" | "exclude") {
                pins.extend(self.selection(Bound::Expr(&item.value), true)?);
            }
        }
        Ok(())
    }

    /// A string `Constant`: session folders, template paths and embedded YAML.
    fn constant_pins(&mut self, raw: &str, pins: &mut Vec<String>) -> Traced<()> {
        let value = raw.replace('\\', "/");
        let parts: Vec<&str> = value.split('/').collect();
        for pair in parts.windows(2) {
            if self.names.contains(pair[0]) && SESSION_FOLDER.is_match(pair[1]) {
                pins.push(format!("definition:{}", pair[0]));
            }
        }
        if let Some(index) = value.find(TEMPLATE_TREE)
            && template_parts(&value).any(|part| self.names.contains(part))
        {
            pins.push(format!("template:{}", &value[index..]));
        }
        if raw.contains('\n') {
            pins.extend(yaml::pins(raw, &(self.yaml)(raw)?, self.names)?);
        }
        Ok(())
    }
}

/// `_prose_nodes`: `expr` and its descendants, stopping at calls, subscripts and comparisons.
fn prose_nodes(expr: &Expr, prose: &mut HashSet<usize>) {
    let mut stack = vec![Node::Expr(expr)];
    while let Some(node) = stack.pop() {
        if let Node::Expr(expr) = node {
            if matches!(expr, Expr::Call(_) | Expr::Subscript(_) | Expr::Compare(_)) {
                continue;
            }
            prose.insert(address(expr));
        }
        children(&node, &mut stack);
    }
}
