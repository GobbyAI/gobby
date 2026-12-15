use serde_json::json;
use serde_json::{Map, Value};

use super::cell_shell_reach::{may_reach_shell, may_type_input, sole_typed_session};
use super::exec_results::{
    cell_terminal, decoded_results, direct_running, direct_terminal, output_texts,
    result_session_id, terminal_result, yielded_cell,
};
use super::pending_execution::{ExecutionResolution, ExecutionState, PendingExecution};
use super::runner_summary::runner_summary_result;
use super::shell_call_evidence::{
    command, contains_exec_call, functions_command, functions_session, functions_typed,
    functions_workdir, object_arguments, prints_whole_tool_results, session_id, typed, workdir,
};
use super::typed_latch::{TypedLatch, failed_typed_write};
use super::{DIRECT_EXEC_NAMES, FUNCTIONS_EXEC_NAMES};

pub(crate) use super::exec_results::explicit_result_command;

#[derive(Debug, PartialEq, Eq)]
pub struct CodexNestedExecOutcome {
    pub identity: String,
    pub timestamp: String,
    pub command: String,
    pub result: Map<String, Value>,
}

const MAX_PENDING: usize = 64;

type PendingMap = Vec<(String, PendingExecution)>;

#[derive(Default)]
pub struct ExecutionChainCorrelator {
    calls: PendingMap,
    cells: PendingMap,
    sessions: PendingMap,
    ambiguous_cells: Vec<String>,
    ambiguous_sessions: Vec<String>,
    sticky_unattributed: Vec<String>,
    typed_latches: Vec<(String, TypedLatch)>,
    overflowed: bool,
    pending_overflowed: bool,
}

impl ExecutionChainCorrelator {
    pub fn register_call(&mut self, call_id: &str, name: &str, arguments: &Value) -> bool {
        self.register(call_id, name, arguments, false)
    }

    pub(crate) fn register_unattributed_call(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &Value,
    ) -> bool {
        self.register(call_id, name, arguments, true)
    }

    fn register(
        &mut self,
        call_id: &str,
        name: &str,
        arguments: &Value,
        allow_unattributed: bool,
    ) -> bool {
        if call_id.is_empty() {
            return false;
        }
        let functions_exec = FUNCTIONS_EXEC_NAMES.contains(&name);
        let execution = if DIRECT_EXEC_NAMES.contains(&name) {
            object_arguments(arguments).and_then(|input| {
                let mut execution = PendingExecution::new(call_id);
                execution.literal_command = Some(command(&input)?.into());
                execution.workdir = workdir(&input);
                execution.direct = true;
                Some(execution)
            })
        } else if functions_exec {
            self.register_cell(call_id, arguments, allow_unattributed)
        } else {
            match name {
                "write_stdin" | "functions.write_stdin" => self.register_stdin(call_id, arguments),
                "wait" | "functions.wait" => object_arguments(arguments).and_then(|input| {
                    let cell = session_id(input.get("cell_id")?)?;
                    get(&self.cells, &cell).cloned()
                }),
                _ => None,
            }
        };
        let Some(mut execution) = execution else {
            return false;
        };
        execution.code_mode_call = functions_exec || matches!(name, "wait" | "functions.wait");
        if bounded_insert(&mut self.calls, call_id, execution).is_some() {
            self.overflowed = true;
            self.pending_overflowed = true;
        }
        true
    }

    fn register_cell(
        &mut self,
        call_id: &str,
        arguments: &Value,
        allow_unattributed: bool,
    ) -> Option<PendingExecution> {
        let session = functions_session(arguments);
        let mut owned = None;
        let execution = if let Some(command) = functions_command(arguments) {
            let mut execution = PendingExecution::new(call_id);
            execution.literal_command = Some(command);
            execution.expects_serialized_result = prints_whole_tool_results(arguments);
            execution.workdir = functions_workdir(arguments);
            Some(execution)
        } else if let Some(session) = session
            .as_deref()
            .filter(|_| !arguments.as_str().is_some_and(contains_exec_call))
        {
            get(&self.sessions, session).cloned().map(|mut execution| {
                owned = Some(session);
                execution.expects_serialized_result = prints_whole_tool_results(arguments);
                execution.type_input(functions_typed(arguments))
            })
        } else if allow_unattributed && may_reach_shell(arguments) {
            Some(PendingExecution::new(call_id))
        } else {
            None
        };
        let may_type = arguments.as_str().map_or_else(
            || execution.is_none() && stdin_sends_input(object_arguments(arguments).as_deref()),
            |source| may_type_input(source, owned),
        );
        if may_type {
            let proven_session = session.as_deref().filter(|session| {
                arguments
                    .as_str()
                    .is_none_or(|source| sole_typed_session(source, session, owned))
            });
            self.latch(call_id, proven_session);
        }
        execution
    }

    fn register_stdin(&mut self, call_id: &str, arguments: &Value) -> Option<PendingExecution> {
        let input = object_arguments(arguments);
        let session = input
            .as_ref()
            .and_then(|input| input.get("session_id"))
            .and_then(session_id);
        let execution = session
            .as_deref()
            .and_then(|session| get(&self.sessions, session))
            .cloned()
            .map(|execution| {
                execution.type_input(
                    input
                        .as_ref()
                        .and_then(|input| input.get("chars"))
                        .and_then(typed),
                )
            });
        if execution.is_none() && stdin_sends_input(input.as_deref()) {
            self.latch(call_id, session.as_deref());
        }
        execution
    }

    pub fn resolve_output(&mut self, call_id: &str, output: &Value) -> ExecutionResolution {
        if let Some(index) = self.typed_latches.iter().position(|(id, latch)| {
            id == call_id && failed_typed_write(output, latch.session_id.as_deref())
        }) {
            self.typed_latches.remove(index);
            self.refresh_sticky();
        }
        let Some(mut execution) = remove(&mut self.calls, call_id) else {
            return ExecutionResolution::default();
        };
        if execution.code_mode_call
            && let Some(cell) = yielded_cell(output)
        {
            execution.cell_id = Some(cell.clone());
            self.retire_cells(&execution.outer_call_id, Some(&cell));
            self.set_identity(false, &cell, execution.clone());
            return resolution(ExecutionState::Pending, execution, Vec::new());
        }
        if let Some(session) = direct_running(output) {
            return self.resolve_running(execution, session, decoded_results(output, false));
        }
        let results = if let Some(result) = direct_terminal(output) {
            vec![result]
        } else if execution.direct && !execution.code_mode_call {
            Vec::new()
        } else {
            decoded_results(output, execution.expects_serialized_result)
        };
        if results.iter().any(terminal_result) {
            self.clear_execution(&execution);
            return resolution(
                ExecutionState::Terminal,
                execution,
                results.into_iter().filter(terminal_result).collect(),
            );
        }
        if let [result] = results.as_slice()
            && let Some(session) = result_session_id(result)
        {
            return self.resolve_running(execution, session, results);
        }
        if let Some(active) = execution
            .session_id
            .as_deref()
            .and_then(|id| get(&self.sessions, id))
            && active.outer_call_id == execution.outer_call_id
        {
            let output = output_texts(output).join("\n");
            let start = output
                .char_indices()
                .rev()
                .nth(15_999)
                .map_or(0, |(index, _)| index);
            if let Some(summary) = runner_summary_result(&execution, &output[start..]) {
                return resolution(ExecutionState::Terminal, execution, vec![summary]);
            }
        }
        if !self.sticky_unattributed.contains(&execution.outer_call_id)
            || cell_terminal(output).is_some()
        {
            if execution.session_id.is_none() {
                self.clear_execution(&execution);
            } else if let Some(cell) = execution.cell_id.as_deref() {
                remove(&mut self.cells, cell);
            }
            self.refresh_sticky();
        }
        ExecutionResolution {
            reason: Some("terminal_result_missing_structured_outcome".into()),
            ..resolution(ExecutionState::Unknown, execution, Vec::new())
        }
    }

    fn resolve_running(
        &mut self,
        mut execution: PendingExecution,
        session: String,
        results: Vec<Map<String, Value>>,
    ) -> ExecutionResolution {
        self.retire_cells(&execution.outer_call_id, None);
        execution.session_id = Some(session.clone());
        self.set_identity(true, &session, execution.clone());
        if let [result] = results.as_slice()
            && get(&self.sessions, &session) == Some(&execution)
            && let Some(summary) = result
                .get("output")
                .and_then(Value::as_str)
                .and_then(|output| runner_summary_result(&execution, output))
        {
            return resolution(ExecutionState::Terminal, execution, vec![summary]);
        }
        resolution(ExecutionState::Pending, execution, Vec::new())
    }

    fn set_identity(&mut self, session: bool, id: &str, execution: PendingExecution) {
        let (pending, ambiguous) = if session {
            (&mut self.sessions, &mut self.ambiguous_sessions)
        } else {
            (&mut self.cells, &mut self.ambiguous_cells)
        };
        if let Some(existing) = get(pending, id)
            && (existing.outer_call_id != execution.outer_call_id
                || (!session && existing.literal_command != execution.literal_command))
        {
            if session
                && (existing.literal_command.is_none() || execution.literal_command.is_none())
            {
                self.pending_overflowed = true;
            }
            remove(pending, id);
            if ambiguous.len() >= MAX_PENDING {
                self.overflowed = true;
                self.pending_overflowed |= !session;
                ambiguous.remove(0);
            }
            ambiguous.push(id.into());
            return;
        }
        if ambiguous.iter().any(|key| key == id) {
            if session && execution.literal_command.is_none() {
                self.pending_overflowed = true;
            }
            return;
        }
        if let Some(evicted) = bounded_insert(pending, id, execution) {
            self.overflowed = true;
            self.pending_overflowed |= !session || evicted.literal_command.is_none();
        }
    }

    pub fn abandon_unresolved_calls(&mut self) {
        self.calls.clear();
    }

    fn latch(&mut self, id: &str, session: Option<&str>) {
        let mark = TypedLatch {
            session_id: session.map(str::to_owned),
            outer_call_ids: self
                .cells
                .iter()
                .map(|(_, cell)| cell.outer_call_id.clone())
                .collect(),
        };
        if let Some((_, previous)) = self.typed_latches.iter_mut().find(|(call, _)| call == id) {
            *previous = mark;
        } else {
            self.typed_latches.push((id.into(), mark));
        }
        self.refresh_sticky();
    }

    fn refresh_sticky(&mut self) {
        let pending = |outer: &str| {
            self.calls
                .iter()
                .chain(&self.cells)
                .any(|(_, execution)| execution.outer_call_id == outer)
        };
        self.typed_latches
            .retain(|(_, latch)| latch.outer_call_ids.iter().any(|outer| pending(outer)));
        self.sticky_unattributed.clear();
        for (_, latch) in &self.typed_latches {
            for outer in &latch.outer_call_ids {
                if pending(outer) && !self.sticky_unattributed.contains(outer) {
                    self.sticky_unattributed.push(outer.clone());
                }
            }
        }
    }

    fn retire_cells(&mut self, outer: &str, keep: Option<&str>) {
        self.cells
            .retain(|(id, pending)| pending.outer_call_id != outer || Some(id.as_str()) == keep);
    }

    fn clear_execution(&mut self, execution: &PendingExecution) {
        if let Some(cell) = execution.cell_id.as_deref() {
            remove(&mut self.cells, cell);
        }
        self.retire_cells(&execution.outer_call_id, None);
        if let Some(session) = execution.session_id.as_deref() {
            remove(&mut self.sessions, session);
        }
        self.refresh_sticky();
    }

    pub fn snapshot_state(&self) -> Value {
        json!({
            "calls": state_map(&self.calls),
            "cells": state_map(&self.cells),
            "sessions": state_map(&self.sessions),
            "ambiguous_cells": self.ambiguous_cells,
            "ambiguous_sessions": self.ambiguous_sessions,
            "sticky_unattributed": self.sticky_unattributed,
            "typed_latches": state_map(&self.typed_latches),
            "complete": !self.overflowed,
            "pending_complete": !self.pending_overflowed,
        })
    }

    pub(crate) fn hydrate_state(&mut self, state: &Value) {
        self.calls = read_pending(state.get("calls"));
        self.cells = read_pending(state.get("cells"));
        self.sessions = read_pending(state.get("sessions"));
        self.ambiguous_cells = read_ids(state.get("ambiguous_cells"));
        self.ambiguous_sessions = read_ids(state.get("ambiguous_sessions"));
        self.cells
            .retain(|(id, _)| !self.ambiguous_cells.contains(id));
        self.sessions
            .retain(|(id, _)| !self.ambiguous_sessions.contains(id));
        self.sticky_unattributed = read_ids(state.get("sticky_unattributed"));
        self.typed_latches = state
            .get("typed_latches")
            .and_then(Value::as_object)
            .into_iter()
            .flatten()
            .filter_map(|(id, value)| {
                Some((id.clone(), serde_json::from_value(value.clone()).ok()?))
            })
            .collect();
        self.overflowed = state.get("complete").and_then(Value::as_bool) == Some(false);
        self.pending_overflowed = state
            .get("pending_complete")
            .or_else(|| state.get("complete"))
            .and_then(Value::as_bool)
            == Some(false);
    }
}

fn get<'a>(pending: &'a PendingMap, id: &str) -> Option<&'a PendingExecution> {
    pending
        .iter()
        .find(|(key, _)| key == id)
        .map(|(_, execution)| execution)
}

fn remove(pending: &mut PendingMap, id: &str) -> Option<PendingExecution> {
    let index = pending.iter().position(|(key, _)| key == id)?;
    Some(pending.remove(index).1)
}

fn bounded_insert(
    pending: &mut PendingMap,
    id: &str,
    execution: PendingExecution,
) -> Option<PendingExecution> {
    if let Some((_, previous)) = pending.iter_mut().find(|(key, _)| key == id) {
        *previous = execution;
        return None;
    }
    let evicted = (pending.len() >= MAX_PENDING).then(|| pending.remove(0).1);
    pending.push((id.into(), execution));
    evicted
}

fn resolution(
    state: ExecutionState,
    execution: PendingExecution,
    results: Vec<Map<String, Value>>,
) -> ExecutionResolution {
    ExecutionResolution {
        state,
        execution: Some(execution),
        results,
        reason: None,
    }
}

fn stdin_sends_input(arguments: Option<&Map<String, Value>>) -> bool {
    arguments.is_none_or(|input| {
        input
            .get("chars")
            .is_some_and(|chars| !chars.is_null() && chars.as_str() != Some(""))
    })
}

fn state_map<T: serde::Serialize>(entries: &[(String, T)]) -> Map<String, Value> {
    entries
        .iter()
        .map(|(key, value)| (key.clone(), json!(value)))
        .collect()
}

fn read_pending(value: Option<&Value>) -> PendingMap {
    value
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, execution)| {
            let execution: PendingExecution = serde_json::from_value(execution.clone()).ok()?;
            (!key.is_empty() && !execution.outer_call_id.is_empty())
                .then(|| (key.clone(), execution))
        })
        .take(MAX_PENDING)
        .collect()
}

fn read_ids(value: Option<&Value>) -> Vec<String> {
    let mut ids = Vec::new();
    for id in value
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|id| !id.is_empty())
    {
        if !ids.iter().any(|previous| previous == id) {
            ids.push(id.into());
            if ids.len() == MAX_PENDING {
                break;
            }
        }
    }
    ids
}
