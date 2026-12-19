//! `gobby_core::tool_outcomes` replays Python's `src/gobby/hooks/tool_outcomes.py`.
//!
//! These sources pin the port:
//! - the vectors in `tests/contracts/rules/normalize_vectors.json` whose entry is a
//!   function of the module (this test reads the file and never writes it);
//! - [`PARITY_CASES`]: every case of `tests/hooks/test_tool_outcomes.py` plus the
//!   running-status and explicit-success pins and the module branches the Python tests
//!   leave out. Each expectation, and each `writes` block (the fields Python's call
//!   wrote into its event), is the answer of the Python module itself, imported by path
//!   under `python3 -I -B` and called with the case's `args` and `kwargs`;
//! - [`DEBT_CASES`] and the deep-JSON test: the native answers where Python crashes or
//!   answers differently (deep JSON in a raw result, a null camelCase `isError`,
//!   Python's whitespace set, exit codes outside i64, and a mapping or list canonical
//!   provenance);
//! - [`PARSE_CASES`] and the nesting-depth tests: JSON text Python's `json.loads` reads
//!   and `serde_json` refuses. Bare `NaN`, `Infinity` and `-Infinity` and lone surrogate
//!   escapes classify as Python does, a bare non-finite token in a wrapper's error field
//!   is a present error, look-alikes inside string literals stay intact, and
//!   bracket-leading text `serde_json` refuses for its nesting depth takes Python's answer
//!   in a raw result and in an event's output field alike up to 10,000 levels and fails
//!   closed past them, where Python may still answer, whatever integer it holds; the
//!   depths around `serde_json`'s limit are pinned on both paths, and so is the edge at
//!   10,000 and 10,001 levels;
//! - the beyond-`f64` integer tests: integer text beyond `f64` in JSON text reads as
//!   Python's big int on both paths, in any value position;
//! - [`SPELLING_CASES`]: Python's answers where its reading of a number or its `str()`
//!   spelling decides the outcome. A float literal in JSON text is no exit code, also
//!   beyond `f64`; a number in object-key position is not JSON; and a truthy scalar
//!   canonical provenance is spelled as Python's `str()` spells it, integer text beyond
//!   `u64` or below `i64` included.
//!
//! A case is `{name, fn, args, kwargs, expect}`, with `args` and `kwargs` in Python's
//! call shape and `expect` in the `dataclasses.asdict` form of `ToolOutcome`.

use gobby_core::tool_outcomes::{
    ToolOutcome, ToolOutcomeStatus, classify_raw_tool_result, hook_event_tool_outcome,
    normalize_tool_outcome, tool_outcome_from_data,
};
use serde_json::{Map, Value, json};

const VECTORS: &str = include_str!("../../../tests/contracts/rules/normalize_vectors.json");
const MODULE_ENTRY: &str = "gobby.hooks.tool_outcomes.";

/// Python's answers, case by case, for `tests/hooks/test_tool_outcomes.py` and the module
/// branches beyond it. `writes` lists the fields a `normalize_tool_outcome` call wrote.
const PARITY_CASES: &str = r#"[
{"name": "structured_exit_code_aliases_are_normalized[exitCode]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"exitCode": 0}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exitCode"}, "writes": {"tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exitCode"}}},
{"name": "structured_exit_code_aliases_are_normalized[exit_code]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"exit_code": 0}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exit_code"}, "writes": {"tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exit_code"}}},
{"name": "structured_exit_code_aliases_are_normalized[returncode]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"returncode": 0}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.returncode"}, "writes": {"tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.returncode"}}},
{"name": "json_content_block_exposes_nested_exit_code", "fn": "normalize_tool_outcome", "args": [{"tool_name": "functions.exec", "tool_output": {"status": "completed", "content": [{"type": "inputText", "text": "{\"exit_code\": 9, \"output\": \"failed\"}"}]}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 9, "provenance": "tool_output.content[0].text.json.exit_code"}, "writes": {"tool_outcome": {"status": "failed", "exit_code": 9, "provenance": "tool_output.content[0].text.json.exit_code"}}},
{"name": "terminal_or_progress_status_without_result_is_unknown[complete]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"status": "complete"}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "tool_output.status:complete"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "tool_output.status:complete"}}},
{"name": "terminal_or_progress_status_without_result_is_unknown[completed]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"status": "completed"}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "tool_output.status:completed"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "tool_output.status:completed"}}},
{"name": "terminal_or_progress_status_without_result_is_unknown[inProgress]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"status": "inProgress"}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "tool_output.status:inprogress"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "tool_output.status:inprogress"}}},
{"name": "terminal_or_progress_status_without_result_is_unknown[running]", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"status": "running"}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "tool_output.status:running"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "tool_output.status:running"}}},
{"name": "human_readable_exit_code_summary_is_ignored", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": "Process failed with exit code 7"}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}, "writes": {"tool_outcome": {"status": "unknown"}}},
{"name": "functions_wrapper_ignores_outer_success_without_nested_result", "fn": "normalize_tool_outcome", "args": [{"_original_tool_name": "functions.exec", "tool_name": "Bash", "success": true, "status": "completed", "tool_output": "Script running with cell ID cell-7"}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "event.status:completed"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "event.status:completed"}}},
{"name": "functions_wrapper_preserves_definitive_outer_failure", "fn": "normalize_tool_outcome", "args": [{"tool_name": "functions.exec", "success": false, "tool_output": "wrapper execution failed"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "event.success"}, "writes": {"tool_outcome": {"status": "failed", "provenance": "event.success"}}},
{"name": "explicit_provider_contract_wins_over_structured_signal", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"exitCode": 9}}], "kwargs": {"explicit_success": true, "provenance": "claude.hook:PostToolUse"}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "claude.hook:PostToolUse"}, "writes": {"_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "succeeded", "provenance": "claude.hook:PostToolUse"}}},
{"name": "structured_signal_conflict_is_unknown", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "status": "failed", "tool_output": {"success": true, "exitCode": 7}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "conflicting_outcomes:tool_output.exitCode|tool_output.success"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "conflicting_outcomes:tool_output.exitCode|tool_output.success"}}},
{"name": "direct_result_wins_over_nested_result", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"exitCode": 0, "content": {"isError": true}}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exitCode"}, "writes": {"tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exitCode"}}},
{"name": "equal_trust_direct_result_conflict_is_unknown", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"exitCode": 0, "success": false}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": "conflicting_outcomes:tool_output.success|tool_output.exitCode"}, "writes": {"tool_outcome": {"status": "unknown", "provenance": "conflicting_outcomes:tool_output.success|tool_output.exitCode"}}},
{"name": "canonical_tool_output_precedes_response_envelope_status", "fn": "normalize_tool_outcome", "args": [{"tool_name": "mcp__gobby__call_tool", "tool_output": {"success": false, "error": "Invalid arguments"}, "tool_response": {"structuredContent": {"success": false, "error": "Invalid arguments"}, "isError": false}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.success"}, "writes": {"tool_outcome": {"status": "failed", "provenance": "tool_output.success"}}},
{"name": "null_tool_output_does_not_mask_later_result_alias", "fn": "normalize_tool_outcome", "args": [{"tool_name": "mcp__gobby__call_tool", "tool_output": null, "tool_result": {"success": true}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_result.success"}, "writes": {"tool_outcome": {"status": "succeeded", "provenance": "tool_result.success"}}},
{"name": "present_error_value_fails_a_raw_result[0]", "fn": "classify_raw_tool_result", "args": [{"task_id": "t-1", "error": "Invalid or unresolved commit SHA"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.error"}},
{"name": "present_error_value_fails_a_raw_result[1]", "fn": "classify_raw_tool_result", "args": [{"task_id": "t-1", "error": {"code": "E1"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.error"}},
{"name": "absent_error_value_keeps_a_raw_result_successful[0]", "fn": "classify_raw_tool_result", "args": [{"task_id": "t-1", "error": null}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "absent_error_value_keeps_a_raw_result_successful[1]", "fn": "classify_raw_tool_result", "args": [{"task_id": "t-1", "error": ""}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "absent_error_value_keeps_a_raw_result_successful[2]", "fn": "classify_raw_tool_result", "args": [{"task_id": "t-1", "error": {}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "mcp_wrapped_wire_failure_is_failed[0]", "fn": "classify_raw_tool_result", "args": [{"success": false, "error": "Invalid or unresolved commit SHA"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.success"}},
{"name": "mcp_wrapped_wire_failure_is_failed[1]", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"error\": \"Invalid or unresolved commit SHA\"}"], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "mcp_wrapped_wire_failure_is_failed[2]", "fn": "classify_raw_tool_result", "args": [{"content": [{"type": "text", "text": "{\"success\": false, \"error\": \"Invalid or unresolved commit SHA\"}"}]}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.content[0].text.json.success"}},
{"name": "mcp_wrapped_wire_failure_is_failed[3]", "fn": "classify_raw_tool_result", "args": [{"structuredContent": {"success": false, "error": "Invalid or unresolved commit SHA"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "mcp_wrapped_wire_failure_is_failed[4]", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"success\": false, \"error\": \"Invalid or unresolved commit SHA\"}"}]}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "mcp_wrapped_wire_failure_is_failed[5]", "fn": "classify_raw_tool_result", "args": [{"isError": false, "structuredContent": {"error": "Invalid or unresolved commit SHA"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "mcp_wrapped_wire_failure_is_failed[6]", "fn": "classify_raw_tool_result", "args": [{"_meta": null, "content": [{"type": "text", "text": "{\"success\": false, \"error\": \"Invalid or unresolved commit SHA\"}", "annotations": null, "_meta": null}], "structuredContent": null, "isError": true, "resultType": "complete"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "mcp_success_wrapper_with_a_null_error_field_succeeds[content]", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"task_id\": \"t-1\", \"commits\": [\"abc1234\"], \"error\": null}"}]}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.isError"}},
{"name": "mcp_success_wrapper_with_a_null_error_field_succeeds[structuredContent]", "fn": "classify_raw_tool_result", "args": [{"isError": false, "structuredContent": {"task_id": "t-1", "commits": ["abc1234"], "error": null}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.isError"}},
{"name": "explicit_success_true_wins_a_raw_result[0]", "fn": "classify_raw_tool_result", "args": [{"success": true, "status": "error", "error": "provider exited 1", "result": {"summary": "handoff"}, "run_id": "run-1", "dirty_paths": []}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "explicit_success_true_wins_a_raw_result[1]", "fn": "classify_raw_tool_result", "args": [{"success": true, "status": "failed", "execution_id": "pe-1"}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "explicit_success_true_wins_a_raw_result[2]", "fn": "classify_raw_tool_result", "args": [{"isError": false, "structuredContent": {"success": true, "status": "error", "error": "provider exited 1", "result": {"summary": "handoff"}, "run_id": "run-1", "dirty_paths": []}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.isError"}},
{"name": "conflicting_signals_without_a_success_key_fail_a_raw_result", "fn": "classify_raw_tool_result", "args": [{"exit_code": 1, "status": "ok"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "conflicting_outcomes:tool_output.exit_code|tool_output.status"}},
{"name": "top_level_success_false_fails_a_raw_result[0]", "fn": "classify_raw_tool_result", "args": [{"success": false, "exit_code": 0, "stdout": "", "stderr": "", "error": "final verification failed: worktree is dirty", "dirty_files": [" M src/app.py"]}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.success"}},
{"name": "top_level_success_false_fails_a_raw_result[1]", "fn": "classify_raw_tool_result", "args": [{"success": false, "status": "ok"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.success"}},
{"name": "top_level_success_false_fails_a_raw_result[2]", "fn": "classify_raw_tool_result", "args": [{"success": false, "isError": false, "error": "boom"}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.success"}},
{"name": "hook_event_outcome_reads_read_only_rule_inputs[false]", "fn": "hook_event_tool_outcome", "args": [{"tool_name": "Bash", "tool_response": {"stdout": "ok", "stderr": ""}}, {"is_failure": false}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "hook_event.metadata.is_failure"}},
{"name": "hook_event_outcome_reads_read_only_rule_inputs[true]", "fn": "hook_event_tool_outcome", "args": [{"tool_name": "Bash", "tool_response": {"stdout": "ok", "stderr": ""}}, {"is_failure": true}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "hook_event.metadata.is_failure"}},
{"name": "raw_result_running_status_classifies_succeeded", "fn": "classify_raw_tool_result", "args": [{"status": "running"}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_explicit_success_is_not_a_signal", "fn": "classify_raw_tool_result", "args": [{"success": true, "exit_code": 1}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_missing", "fn": "classify_raw_tool_result", "args": [null], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.missing"}},
{"name": "raw_result_empty_string_default_success", "fn": "classify_raw_tool_result", "args": [""], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_json_string_success_false", "fn": "classify_raw_tool_result", "args": ["{\"success\": false}"], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "raw_result_top_is_error_true_text_block", "fn": "classify_raw_tool_result", "args": [{"isError": true, "content": [{"type": "text", "text": "boom"}]}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.isError"}},
{"name": "raw_result_error_zero_is_an_error", "fn": "classify_raw_tool_result", "args": [{"error": 0}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.error"}},
{"name": "raw_result_error_empty_list_is_an_error", "fn": "classify_raw_tool_result", "args": [{"error": []}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.error"}},
{"name": "raw_result_error_false_is_an_error", "fn": "classify_raw_tool_result", "args": [{"error": false}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.error"}},
{"name": "raw_result_explicit_success_beats_nested_failure", "fn": "classify_raw_tool_result", "args": [{"success": true, "result": {"success": false}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.success"}},
{"name": "raw_result_bool_exit_code_is_not_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": true}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_float_exit_code_is_not_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": 3.0}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_min_i64_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": -9223372036854775808}], "kwargs": {}, "expect": {"status": "failed", "exit_code": -9223372036854775808, "provenance": "tool_output.exit_code"}},
{"name": "raw_result_balanced_100_deep_json_has_no_signal", "fn": "classify_raw_tool_result", "args": ["[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[[]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]]"], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_depth_bound_skips_depth_ten", "fn": "classify_raw_tool_result", "args": [{"result": {"result": {"result": {"result": {"result": {"result": {"result": {"result": {"result": {"result": {"success": false}}}}}}}}}}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "raw_result_depth_nine_is_read", "fn": "classify_raw_tool_result", "args": [{"result": {"result": {"result": {"result": {"result": {"result": {"result": {"result": {"result": {"exit_code": 4}}}}}}}}}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 4, "provenance": "tool_output.result.result.result.result.result.result.result.result.result.exit_code"}},
{"name": "raw_result_wrapped_failure_from_single_text_block", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"isError\": true}"}]}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "normalize_canonical_status_with_exit_code", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"status": "Failed", "exit_code": 3, "provenance": "provider.final"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 3, "provenance": "provider.final"}, "writes": {"tool_outcome": {"status": "failed", "exit_code": 3, "provenance": "provider.final"}}},
{"name": "normalize_canonical_status_falsy_provenance_uses_path", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"status": "succeeded", "provenance": ""}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.status"}, "writes": {"tool_outcome": {"status": "succeeded", "provenance": "tool_output.status"}}},
{"name": "normalize_failure_prefers_signal_with_exit_code", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "success": false, "tool_output": {"returncode": 2}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 2, "provenance": "tool_output.returncode"}, "writes": {"tool_outcome": {"status": "failed", "exit_code": 2, "provenance": "tool_output.returncode"}}},
{"name": "normalize_is_error_snake_case_field_name", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "is_error": true}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "event.is_error"}, "writes": {"tool_outcome": {"status": "failed", "provenance": "event.is_error"}}},
{"name": "normalize_output_field_order_prefers_tool_output", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_response": {"success": false}, "tool_output": {"success": true}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.success"}, "writes": {"tool_outcome": {"status": "succeeded", "provenance": "tool_output.success"}}},
{"name": "normalize_content_items_output_field", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "contentItems": [{"type": "input_text", "text": "{\"exitCode\": 0}"}]}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "contentItems[0].text.json.exitCode"}, "writes": {"tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "contentItems[0].text.json.exitCode"}}},
{"name": "normalize_wrapper_output_is_nested_trust", "fn": "normalize_tool_outcome", "args": [{"tool_name": "wait", "tool_output": {"exit_code": 0}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exit_code"}, "writes": {"tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "tool_output.exit_code"}}},
{"name": "normalize_wrapper_event_failure_beats_nested_success", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Functions.Wait", "exit_code": 1, "tool_output": {"exit_code": 0}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 1, "provenance": "event.exit_code"}, "writes": {"tool_outcome": {"status": "failed", "exit_code": 1, "provenance": "event.exit_code"}}},
{"name": "normalize_original_tool_name_precedes_tool_name", "fn": "normalize_tool_outcome", "args": [{"original_tool_name": "exec", "tool_name": "Bash", "success": true}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}, "writes": {"tool_outcome": {"status": "unknown"}}},
{"name": "normalize_empty_original_tool_name_falls_through", "fn": "normalize_tool_outcome", "args": [{"_original_tool_name": "", "tool_name": "exec", "success": true}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}, "writes": {"tool_outcome": {"status": "unknown"}}},
{"name": "normalize_locked_outcome_is_returned_unchanged", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "exit_code": 1, "_tool_outcome_locked": true, "tool_outcome": {"status": "succeeded", "exit_code": 0, "provenance": "locked.source"}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "locked.source"}, "writes": {}},
{"name": "normalize_existing_outcome_is_a_direct_signal", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_outcome": {"status": "failed", "provenance": "earlier.pass"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "earlier.pass"}, "writes": {}},
{"name": "normalize_provider_trust_marker_is_sticky", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "exit_code": 0, "_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "failed", "provenance": "provider.hook"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "provider.hook"}, "writes": {}},
{"name": "normalize_explicit_failure_takes_matching_exit_code", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "exit_code": 5}], "kwargs": {"explicit_success": false}, "expect": {"status": "failed", "exit_code": 5, "provenance": "adapter.explicit_tool_outcome"}, "writes": {"_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "failed", "exit_code": 5, "provenance": "adapter.explicit_tool_outcome"}}},
{"name": "normalize_explicit_success_default_provenance", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash"}], "kwargs": {"explicit_success": true}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "adapter.explicit_tool_outcome"}, "writes": {"_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "succeeded", "provenance": "adapter.explicit_tool_outcome"}}},
{"name": "normalize_gobby_mcp_payload_failure_overrides_explicit_success", "fn": "normalize_tool_outcome", "args": [{"tool_name": "mcp__gobby__call_tool", "tool_output": {"success": false, "error": "x"}}], "kwargs": {"explicit_success": true, "provenance": "claude.hook:PostToolUse"}, "expect": {"status": "failed", "exit_code": null, "provenance": "claude.hook:PostToolUse.mcp_payload_failure"}, "writes": {"_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "failed", "provenance": "claude.hook:PostToolUse.mcp_payload_failure"}}},
{"name": "normalize_call_tool_payload_failure_default_provenance", "fn": "normalize_tool_outcome", "args": [{"tool_name": "call_tool", "tool_output": "{\"success\": false, \"error\": \"Invalid or unresolved commit SHA\"}"}], "kwargs": {"explicit_success": true}, "expect": {"status": "failed", "exit_code": null, "provenance": "adapter.explicit_tool_outcome.mcp_payload_failure"}, "writes": {"_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "failed", "provenance": "adapter.explicit_tool_outcome.mcp_payload_failure"}}},
{"name": "normalize_third_party_payload_failure_keeps_explicit_success", "fn": "normalize_tool_outcome", "args": [{"tool_name": "mcp__other__query", "tool_output": {"success": false}}], "kwargs": {"explicit_success": true}, "expect": {"status": "succeeded", "exit_code": null, "provenance": "adapter.explicit_tool_outcome"}, "writes": {"_tool_outcome_trust": "provider_contract", "tool_outcome": {"status": "succeeded", "provenance": "adapter.explicit_tool_outcome"}}},
{"name": "normalize_unicode_whitespace_strips_like_python", "fn": "normalize_tool_outcome", "args": [{"tool_name": "　exec\u0085", "success": true}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}, "writes": {"tool_outcome": {"status": "unknown"}}},
{"name": "from_data_reads_a_stored_outcome", "fn": "tool_outcome_from_data", "args": [{"tool_outcome": {"status": "failed", "exit_code": 2, "provenance": "p"}}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 2, "provenance": "p"}},
{"name": "from_data_non_mapping_is_unknown", "fn": "tool_outcome_from_data", "args": [["tool_outcome"]], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}},
{"name": "from_data_null_is_unknown", "fn": "tool_outcome_from_data", "args": [null], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}},
{"name": "from_data_status_is_case_sensitive", "fn": "tool_outcome_from_data", "args": [{"tool_outcome": {"status": "FAILED"}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}},
{"name": "from_data_non_string_status_is_unknown", "fn": "tool_outcome_from_data", "args": [{"tool_outcome": {"status": 1}}], "kwargs": {}, "expect": {"status": "unknown", "exit_code": null, "provenance": null}},
{"name": "from_data_bool_exit_code_and_non_string_provenance_drop", "fn": "tool_outcome_from_data", "args": [{"tool_outcome": {"status": "succeeded", "exit_code": false, "provenance": 7}}], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": null, "provenance": null}},
{"name": "hook_event_non_mapping_data_with_failure_flag", "fn": "hook_event_tool_outcome", "args": ["event", {"is_failure": true}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "hook_event.metadata.is_failure"}},
{"name": "hook_event_non_bool_failure_flag_is_no_flag", "fn": "hook_event_tool_outcome", "args": [{"tool_name": "Bash", "exit_code": 3}, {"is_failure": 1}], "kwargs": {}, "expect": {"status": "failed", "exit_code": 3, "provenance": "event.exit_code"}},
{"name": "hook_event_non_mapping_metadata", "fn": "hook_event_tool_outcome", "args": [{"tool_name": "Bash", "exit_code": 0}, null], "kwargs": {}, "expect": {"status": "succeeded", "exit_code": 0, "provenance": "event.exit_code"}},
{"name": "hook_event_gobby_payload_failure_overrides_success", "fn": "hook_event_tool_outcome", "args": [{"tool_name": "mcp__gobby__list_tools", "tool_output": {"success": false}}, {"is_failure": false}], "kwargs": {}, "expect": {"status": "failed", "exit_code": null, "provenance": "hook_event.metadata.is_failure.mcp_payload_failure"}}
]"#;

/// The native answers where Python's differ, grouped by `group`. The `strip` group equals
/// Python's answers (the risk is that Rust's `str::trim` keeps U+001C to U+001F). An
/// `exit_code_range` integer outside i64 still decides the outcome as Python's
/// `exit_code != 0` does (it is never 0), and only the exit code itself is dropped.
///
/// `serde_json` reads integer text beyond u64 and below i64 as an `f64`, so the rule is
/// on the `f64`: an integral `f64` of magnitude at least 2^63 is an out-of-range integer.
/// Integer text from -(2^63 + 1) down to -(2^63 + 1024) rounds to the `f64` -2^63 (the
/// tie at -(2^63 + 1024), -9223372036854776832, rounds to even) and counts as out of
/// range by that magnitude. -9223372036854776833 is the first integer below that rounding
/// band and rounds to -(2^63 + 2048). Both band edges are pinned. In an already parsed
/// value, a float of magnitude at least 2^63 (`1e21`, `9223372036854775808.0`,
/// `-9223372036854775808.0`), which Python reads as a float and so as no exit code, also
/// reads as an out-of-range exit code and fails, where Python succeeds: a parsed value
/// keeps no raw text, and `1e21` and `-9223372036854775808.0` parse to the same kind of
/// `f64` as integer text beyond u64 and in the rounding band. The same literals in JSON
/// text are [`SPELLING_CASES`]. A float of smaller magnitude stays no exit code, as in
/// Python.
///
/// An `exit_code_text_range` integer outside i64 held in JSON text fails on the same
/// path as in Python, and only the exit code (Python's exact integer) is dropped.
///
/// A `canonical_provenance` status whose `provenance` is a mapping or a list takes
/// `<path>.status`, where Python writes `str()` of the value ("{'a': 1}", "[1]").
///
/// A `parsed_big_integer_provenance` status holds an already parsed integer beyond `u64`,
/// which `serde_json` keeps as an `f64` with no digits left to spell, so its provenance is
/// Python's repr of that float, where Python spells the integer's digits
/// ("1180591620717411303424").
///
/// The `null_alias` group and those parsed float values differ from Python's outcome;
/// the out-of-range integers differ only in the exit code, and the `canonical_provenance`
/// and `parsed_big_integer_provenance` groups only in the provenance. Deep JSON needs
/// inputs too long for this table; its test builds them.
const DEBT_CASES: &str = r#"[
{"name": "null_camel_case_is_error_falls_through_in_a_raw_result", "fn": "classify_raw_tool_result", "args": [{"isError": null, "is_error": true, "content": [{"type": "text", "text": "x"}]}], "kwargs": {}, "group": "null_alias", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.is_error"}},
{"name": "null_camel_case_is_error_falls_through_in_a_wrapped_body", "fn": "classify_raw_tool_result", "args": [{"isError": false, "structuredContent": {"isError": null, "is_error": true}}], "kwargs": {}, "group": "null_alias", "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "null_camel_case_is_error_falls_through_on_an_event", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "isError": null, "is_error": true}], "kwargs": {}, "group": "null_alias", "expect": {"status": "failed", "exit_code": null, "provenance": "event.is_error"}, "writes": {"tool_outcome": {"status": "failed", "provenance": "event.is_error"}}},
{"name": "status_strip_removes_file_separator_controls", "fn": "classify_raw_tool_result", "args": [{"status": "\u001cfailed\u001f"}], "kwargs": {}, "group": "strip", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "json_container_strip_removes_file_separator_controls", "fn": "classify_raw_tool_result", "args": ["\u001d{\"success\": false}\u001e"], "kwargs": {}, "group": "strip", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "tool_name_strip_removes_file_separator_controls", "fn": "normalize_tool_outcome", "args": [{"tool_name": "\u001dfunctions.exec\u001e", "success": true}], "kwargs": {}, "group": "strip", "expect": {"status": "unknown", "exit_code": null, "provenance": null}, "writes": {"tool_outcome": {"status": "unknown"}}},
{"name": "exit_code_beyond_u64_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": 1180591620717411303424}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "exit_code_above_i64_max_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": 9223372036854775808}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "exit_code_in_the_rounding_band_below_i64_min_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": -9223372036854775809}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "exit_code_at_the_rounding_band_tie_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": -9223372036854776832}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "exit_code_first_below_the_rounding_band_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": [{"exit_code": -9223372036854776833}],"kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "integral_float_beyond_i64_reads_as_an_out_of_range_integer", "fn": "classify_raw_tool_result", "args": [{"exit_code": 1e21}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "float_literal_two_to_the_63_reads_as_an_out_of_range_integer", "fn": "classify_raw_tool_result", "args": [{"exit_code": 9223372036854775808.0}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "float_literal_minus_two_to_the_63_reads_as_an_out_of_range_integer", "fn": "classify_raw_tool_result", "args": [{"exit_code": -9223372036854775808.0}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exit_code"}},
{"name": "canonical_status_drops_an_out_of_range_exit_code", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "exit_code": 9223372036854775808}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "out_of_range_first_exit_code_alias_still_decides", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": {"exitCode": 1180591620717411303424, "exit_code": 0}}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.exitCode"}, "writes": {"tool_outcome": {"status": "failed", "provenance": "tool_output.exitCode"}}},
{"name": "stored_out_of_range_exit_code_reads_as_none", "fn": "tool_outcome_from_data", "args": [{"tool_outcome": {"status": "failed", "exit_code": 9223372036854775808, "provenance": "p"}}], "kwargs": {}, "group": "exit_code_range", "expect": {"status": "failed", "exit_code": null, "provenance": "p"}},
{"name": "exit_code_text_above_i64_max_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 9223372036854775808}"], "kwargs": {}, "group": "exit_code_text_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.exit_code"}},
{"name": "exit_code_text_below_i64_min_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": -9223372036854775809}"], "kwargs": {}, "group": "exit_code_text_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.exit_code"}},
{"name": "exit_code_text_beyond_u64_fails_without_an_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 1180591620717411303424}"], "kwargs": {}, "group": "exit_code_text_range", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.exit_code"}},
{"name": "canonical_status_with_a_mapping_provenance_takes_the_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": {"a": 1}}], "kwargs": {}, "group": "canonical_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "parsed_integer_provenance_beyond_u64_is_spelled_as_its_float", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 1180591620717411303424}], "kwargs": {}, "group": "parsed_big_integer_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1.1805916207174113e+21"}},
{"name": "canonical_status_with_a_list_provenance_takes_the_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": [1]}], "kwargs": {}, "group": "canonical_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}}
]"#;

/// JSON text Python's `json.loads` reads and `serde_json` refuses, grouped by `group`.
/// Every `expect` in the `non_finite`, `non_finite_error`, `string_literal` and
/// `lone_surrogate` groups is Python's answer, except that a lone surrogate Python keeps
/// in a `str` surfaces natively as U+FFFD. A `non_finite_error` case holds a bare token as
/// the `error` of a wrapper's single text block: Python's float is a present error there,
/// so the wrapper fails as `raw_result.wrapped_failure`, though the token parses as null.
/// A `string_literal` or `lone_surrogate` case observes the parsed string through a
/// canonical status's `provenance`, so a rewrite inside a string literal shows, and each
/// holds a bare token or a lone surrogate elsewhere, so the text needs the rewrite to
/// parse at all. `-NaN` is not JSON to Python either and stays a plain string.
const PARSE_CASES: &str = r#"[
{"name": "nan_beside_success_false_fails", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"x\": NaN}"], "kwargs": {}, "group": "non_finite", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "infinity_beside_success_false_fails", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"x\": Infinity}"], "kwargs": {}, "group": "non_finite", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "negative_infinity_beside_an_exit_code_fails_with_it", "fn": "classify_raw_tool_result", "args": ["[{\"exit_code\": 1}, -Infinity]"], "kwargs": {}, "group": "non_finite", "expect": {"status": "failed", "exit_code": 1, "provenance": "tool_output.json[0].exit_code"}},
{"name": "nan_beside_success_true_succeeds_on_the_flag", "fn": "classify_raw_tool_result", "args": ["{\"success\": true, \"value\": NaN}"], "kwargs": {}, "group": "non_finite", "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "tokens_without_spaces_between_them", "fn": "classify_raw_tool_result", "args": ["[NaN,Infinity,-Infinity,{\"success\":false}]"], "kwargs": {}, "group": "non_finite", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json[3].success"}},
{"name": "nan_in_a_wrapped_text_block_fails_the_wrapper", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"success\": false, \"x\": NaN}"}]}], "kwargs": {}, "group": "non_finite", "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "nan_in_event_output_text_keeps_its_exit_code", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": "{\"exit_code\": 2, \"t\": NaN}"}], "kwargs": {}, "group": "non_finite", "expect": {"status": "failed", "exit_code": 2, "provenance": "tool_output.json.exit_code"}},
{"name": "negative_nan_is_not_json_and_stays_a_plain_string", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"x\": -NaN}"], "kwargs": {}, "group": "non_finite", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "nan_error_in_a_wrapped_text_block_fails_the_wrapper", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"error\": NaN}"}]}], "kwargs": {}, "group": "non_finite_error", "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "infinity_error_in_a_wrapped_text_block_fails_the_wrapper", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"error\": Infinity}"}]}], "kwargs": {}, "group": "non_finite_error", "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "negative_infinity_error_in_a_wrapped_text_block_fails_the_wrapper", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"error\": -Infinity}"}]}], "kwargs": {}, "group": "non_finite_error", "expect": {"status": "failed", "exit_code": null, "provenance": "raw_result.wrapped_failure"}},
{"name": "token_words_inside_a_string_stay_intact", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"NaN Infinity -Infinity\", \"x\": NaN}"], "kwargs": {}, "group": "string_literal", "expect": {"status": "failed", "exit_code": null, "provenance": "NaN Infinity -Infinity"}},
{"name": "escaped_quotes_and_a_trailing_backslash_keep_the_string_open", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"a\\\"NaN\\\"b\\\\\", \"x\": Infinity}"], "kwargs": {}, "group": "string_literal", "expect": {"status": "failed", "exit_code": null, "provenance": "a\"NaN\"b\\"}},
{"name": "a_surrogate_pair_is_left_intact", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"\\ud83d\\ude00\", \"x\": \"\\ud800\"}"], "kwargs": {}, "group": "string_literal", "expect": {"status": "failed", "exit_code": null, "provenance": "\ud83d\ude00"}},
{"name": "an_escaped_backslash_before_u_is_text", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"\\\\ud800\", \"x\": \"\\udc00\"}"], "kwargs": {}, "group": "string_literal", "expect": {"status": "failed", "exit_code": null, "provenance": "\\ud800"}},
{"name": "lone_high_surrogate_beside_success_false_fails", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"x\": \"\\ud800\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "lone_low_surrogate_in_upper_hex_beside_success_false_fails", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"x\": \"\\uDC00\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "lone_surrogate_mid_string_reads_as_the_replacement_character", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"a\\ud800b\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "a\ufffdb"}},
{"name": "high_surrogate_before_a_non_surrogate_escape", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"\\ud800\\u0041\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "\ufffdA"}},
{"name": "lone_low_surrogate_alone", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"\\uDC00\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "\ufffd"}},
{"name": "high_surrogate_before_a_surrogate_pair", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"\\ud800\\ud83d\\ude00\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "\ufffd\ud83d\ude00"}},
{"name": "escaped_backslash_then_a_lone_surrogate", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": \"\\\\\\ud800\"}"], "kwargs": {}, "group": "lone_surrogate", "expect": {"status": "failed", "exit_code": null, "provenance": "\\\ufffd"}}
]"#;

/// Python's answers where its reading of a number or its `str()` spelling decides the
/// outcome, grouped by `group`; every `expect` is Python's.
///
/// A `float_exit_code` case holds its exit code as JSON text. Python's `json.loads` reads
/// a number token with `.`, `e` or `E` as a float, and a float is no exit code however
/// large, so the text below fails only on a flag beside it. The token's raw text is what
/// tells such a float from integer text beyond i64, which still fails.
///
/// A `scalar_provenance` case is a canonical status whose `provenance` is a truthy
/// integer, bool or float, which Python writes as `str()` of the value: decimal for an
/// integer, `True` for a bool, and Python's float repr (shortest round trip, `1.0`,
/// `1e+16`, `1e-05`). A float provenance in JSON text keeps its own value, so `1e21` and
/// `9223372036854775808.0` spell as Python spells those floats.
///
/// A `beyond_f64` case holds a float literal beyond `f64`'s range in JSON text, which
/// Python reads as `inf` or `-inf`: no exit code, a flag beside it still read, and a
/// provenance spelled `inf` or `-inf`.
///
/// A `key_position` case holds a number where an object key belongs. Python refuses that
/// text, so it is a plain string: default success for a raw result, no signal for an
/// event.
///
/// A `big_integer_provenance` case holds integer text beyond `u64` or below `i64` as a
/// canonical provenance, which Python spells as its exact decimal digits.
///
/// The `python_guard` group holds answers the port already gives as Python does, kept
/// beside the cases above: falsy provenances (`false`, `null`, `0`, `0.0`, `""`) take the
/// status path, a plain string provenance is kept, a text `2.0` exit code is no exit code,
/// and a wrapper's text block holding a float exit-code literal leaves the wrapper's own
/// flag to decide.
const SPELLING_CASES: &str = r#"[
{"name": "float_literal_1e21_in_text_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 1e21}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "upper_case_exponent_literal_in_text_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 1E21}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_two_to_the_63_in_text_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 9223372036854775808.0}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_minus_two_to_the_63_in_text_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": -9223372036854775808.0}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_under_the_camel_case_alias_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exitCode\": -9223372036854775808.0}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_under_returncode_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"returncode\": 1e21}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_under_an_escaped_key_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit\\u005fcode\": 1e21}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_in_a_nested_mapping_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"result\": {\"exit_code\": 1e21}}"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_in_a_list_item_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["[{\"exit_code\": 1e21}]"], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_in_event_output_text_is_no_signal", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": "{\"exit_code\": 9223372036854775808.0}"}], "kwargs": {}, "group": "float_exit_code", "expect": {"status": "unknown", "exit_code": null, "provenance": null}},
{"name": "integer_provenance_takes_its_decimal_spelling", "fn": "classify_raw_tool_result", "args": [{"status": "succeeded", "provenance": 7}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "succeeded", "exit_code": null, "provenance": "7"}},
{"name": "negative_integer_provenance_keeps_its_sign", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": -3}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "-3"}},
{"name": "true_provenance_is_spelled_true", "fn": "classify_raw_tool_result", "args": [{"status": "succeeded", "provenance": true}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "succeeded", "exit_code": null, "provenance": "True"}},
{"name": "integral_float_provenance_keeps_its_point_zero", "fn": "classify_raw_tool_result", "args": [{"status": "succeeded", "provenance": 1.0}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "succeeded", "exit_code": null, "provenance": "1.0"}},
{"name": "fractional_float_provenance", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 1.5}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1.5"}},
{"name": "shortest_round_trip_float_provenance", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 0.1}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "0.1"}},
{"name": "float_provenance_below_1e16_stays_positional", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 1e15}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1000000000000000.0"}},
{"name": "float_provenance_from_1e16_takes_an_exponent", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 1e16}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1e+16"}},
{"name": "float_provenance_of_1e21_takes_an_exponent", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 1e21}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1e+21"}},
{"name": "float_provenance_of_0_0001_stays_positional", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 0.0001}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "0.0001"}},
{"name": "float_provenance_below_0_0001_takes_a_two_digit_exponent", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 1e-05}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1e-05"}},
{"name": "negative_float_provenance_with_a_fractional_mantissa", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": -2.5e-20}], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "-2.5e-20"}},
{"name": "float_provenance_in_text_takes_an_exponent", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": 1e16}"], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1e+16"}},
{"name": "float_literal_1e21_provenance_in_text_keeps_its_value", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": 1e21}"], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1e+21"}},
{"name": "float_literal_two_to_the_63_provenance_in_text_keeps_its_value", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": 9223372036854775808.0}"], "kwargs": {}, "group": "scalar_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "9.223372036854776e+18"}},
{"name": "float_literal_beyond_f64_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 1e400}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "negative_float_literal_beyond_f64_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": -1e400}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_literal_beyond_f64_passes_to_the_next_exit_code_alias", "fn": "classify_raw_tool_result", "args": ["{\"exitCode\": 1e400, \"exit_code\": 2}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "failed", "exit_code": 2, "provenance": "tool_output.json.exit_code"}},
{"name": "float_beyond_f64_beside_success_false_fails_on_the_flag", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, \"x\": 1e400}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "float_beyond_f64_beside_success_true_succeeds_on_the_flag", "fn": "classify_raw_tool_result", "args": ["{\"success\": true, \"x\": 1e400}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.json.success"}},
{"name": "float_beyond_f64_provenance_is_spelled_inf", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": 1e400}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "failed", "exit_code": null, "provenance": "inf"}},
{"name": "negative_float_beyond_f64_provenance_is_spelled_minus_inf", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": -1e400}"], "kwargs": {}, "group": "beyond_f64", "expect": {"status": "failed", "exit_code": null, "provenance": "-inf"}},
{"name": "float_key_two_to_the_63_is_not_json", "fn": "classify_raw_tool_result", "args": ["{9223372036854775808.0: 1, \"success\": false}"], "kwargs": {}, "group": "key_position", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "exponent_key_before_a_flag_is_not_json", "fn": "classify_raw_tool_result", "args": ["{1e21: \"x\", \"success\": false}"], "kwargs": {}, "group": "key_position", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "exponent_key_after_a_flag_is_not_json", "fn": "classify_raw_tool_result", "args": ["{\"success\": false, 1e21: 1}"], "kwargs": {}, "group": "key_position", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_key_in_event_output_text_is_no_signal", "fn": "normalize_tool_outcome", "args": [{"tool_name": "Bash", "tool_output": "{9223372036854775808.0: 1, \"success\": false}"}], "kwargs": {}, "group": "key_position", "expect": {"status": "unknown", "exit_code": null, "provenance": null}},
{"name": "integer_provenance_beyond_u64_keeps_its_digits", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": 1180591620717411303424}"], "kwargs": {}, "group": "big_integer_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "1180591620717411303424"}},
{"name": "integer_provenance_at_two_to_the_64_keeps_its_digits", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": 18446744073709551616}"], "kwargs": {}, "group": "big_integer_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "18446744073709551616"}},
{"name": "integer_provenance_just_below_i64_min_keeps_its_digits", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": -9223372036854775809}"], "kwargs": {}, "group": "big_integer_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "-9223372036854775809"}},
{"name": "integer_provenance_below_the_rounding_band_keeps_its_digits", "fn": "classify_raw_tool_result", "args": ["{\"status\": \"failed\", \"provenance\": -9223372036854776833}"], "kwargs": {}, "group": "big_integer_provenance", "expect": {"status": "failed", "exit_code": null, "provenance": "-9223372036854776833"}},
{"name": "false_provenance_takes_the_status_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": false}], "kwargs": {}, "group": "python_guard", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "null_provenance_takes_the_status_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": null}], "kwargs": {}, "group": "python_guard", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "zero_provenance_takes_the_status_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 0}], "kwargs": {}, "group": "python_guard", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "zero_float_provenance_takes_the_status_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": 0.0}], "kwargs": {}, "group": "python_guard", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "empty_string_provenance_takes_the_status_path", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": ""}], "kwargs": {}, "group": "python_guard", "expect": {"status": "failed", "exit_code": null, "provenance": "tool_output.status"}},
{"name": "plain_string_provenance_is_kept", "fn": "classify_raw_tool_result", "args": [{"status": "failed", "provenance": "provider.final"}], "kwargs": {}, "group": "python_guard", "expect": {"status": "failed", "exit_code": null, "provenance": "provider.final"}},
{"name": "text_two_point_zero_exit_code_is_no_exit_code", "fn": "classify_raw_tool_result", "args": ["{\"exit_code\": 2.0}"], "kwargs": {}, "group": "python_guard", "expect": {"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"}},
{"name": "float_exit_code_literal_in_a_wrapped_text_block_leaves_the_wrapper_flag", "fn": "classify_raw_tool_result", "args": [{"isError": false, "content": [{"type": "text", "text": "{\"exit_code\": 1e21}"}]}], "kwargs": {}, "group": "python_guard", "expect": {"status": "succeeded", "exit_code": null, "provenance": "tool_output.isError"}}
]"#;

fn cases(table: &str) -> Vec<Value> {
    serde_json::from_str(table).expect("case table is JSON")
}

fn object(value: &Value) -> &Map<String, Value> {
    value.as_object().expect("argument is a JSON object")
}

fn text<'a>(case: &'a Value, key: &str) -> &'a str {
    case[key].as_str().expect("case field is a string")
}

/// The `dataclasses.asdict` form of an outcome, as the vectors and case tables write it.
fn replay_form(outcome: &ToolOutcome) -> Value {
    let status = match outcome.status {
        ToolOutcomeStatus::Succeeded => "succeeded",
        ToolOutcomeStatus::Failed => "failed",
        ToolOutcomeStatus::Unknown => "unknown",
    };
    json!({
        "status": status,
        "exit_code": outcome.exit_code,
        "provenance": outcome.provenance,
    })
}

/// A call in Python's shape, through the port. A normalize call also returns the event
/// as Python's mutating call would have left it, with the port's writes applied to a copy.
fn call(
    function: &str,
    args: &[Value],
    kwargs: &Map<String, Value>,
) -> (ToolOutcome, Option<Value>) {
    let explicit_success = kwargs.get("explicit_success").and_then(Value::as_bool);
    let provenance = kwargs.get("provenance").and_then(Value::as_str);
    let known = kwargs
        .keys()
        .all(|key| key == "explicit_success" || key == "provenance");
    assert!(known, "unexpected kwargs for {function}: {kwargs:?}");
    if function != "normalize_tool_outcome" {
        assert!(kwargs.is_empty(), "{function} takes no kwargs: {kwargs:?}");
    }
    match function {
        "classify_raw_tool_result" => (classify_raw_tool_result(&args[0]), None),
        "tool_outcome_from_data" => (tool_outcome_from_data(&args[0]), None),
        "hook_event_tool_outcome" => (hook_event_tool_outcome(&args[0], &args[1]), None),
        "normalize_tool_outcome" => {
            let data = object(&args[0]);
            let normalized = normalize_tool_outcome(data, explicit_success, provenance);
            let mut written = data.clone();
            normalized.writes.apply(&mut written);
            (normalized.outcome, Some(Value::Object(written)))
        }
        other => panic!("not a tool_outcomes function: {other}"),
    }
}

/// Each case whose outcome differs from its `expect`, as `name: got .. want ..`.
fn outcome_mismatches(table: &[Value]) -> Vec<String> {
    table
        .iter()
        .filter_map(|case| {
            let args = case["args"].as_array().expect("args is a list");
            let (outcome, _) = call(text(case, "fn"), args, object(&case["kwargs"]));
            let got = replay_form(&outcome);
            (got != case["expect"])
                .then(|| format!("{}: got {got} want {}", text(case, "name"), case["expect"]))
        })
        .collect()
}

fn debt_cases(group: &str) -> Vec<Value> {
    let found: Vec<Value> = cases(DEBT_CASES)
        .into_iter()
        .filter(|case| case["group"] == group)
        .collect();
    assert!(!found.is_empty(), "no debt cases in group {group}");
    found
}

#[test]
fn normalize_vectors_for_the_module_replay_through_the_port() {
    let file: Value = serde_json::from_str(VECTORS).expect("normalize_vectors.json is JSON");
    let vectors = file["vectors"].as_array().expect("vectors is a list");
    let module: Vec<&Value> = vectors
        .iter()
        .filter(|vector| text(vector, "entry").starts_with(MODULE_ENTRY))
        .collect();
    let mut mismatches = Vec::new();
    for vector in &module {
        let function = &text(vector, "entry")[MODULE_ENTRY.len()..];
        let args = vector["input"]["args"].as_array().expect("args is a list");
        let (outcome, written) = call(function, args, object(&vector["input"]["kwargs"]));
        let result = outcome.to_replay_value();
        let got = match written {
            Some(data) if data != args[0] => json!({"result": result, "mutated_args": {"0": data}}),
            _ => result,
        };
        if got != vector["expect"] {
            mismatches.push(format!(
                "{}: got {got} want {}",
                text(vector, "id"),
                vector["expect"]
            ));
        }
    }
    assert_eq!(
        (vectors.len(), module.len(), mismatches),
        (922, 8, Vec::<String>::new()),
        "922 vectors, 8 of them for tool_outcomes, each replayed equal"
    );
}

#[test]
fn python_tool_outcomes_cases_replay_through_the_port() {
    let table = cases(PARITY_CASES);
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} Python cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

/// `{"success": <flag>, "x": <depth nested arrays>}` as JSON text.
fn nested_beside_success(success: bool, depth: usize) -> String {
    format!(
        r#"{{"success": {success}, "x": {}{}}}"#,
        "[".repeat(depth),
        "]".repeat(depth)
    )
}

fn unparsed_container() -> Value {
    json!({"status": "failed", "exit_code": null, "provenance": "raw_result.unparsed_container"})
}

/// Python raises `RecursionError` on 100,000-deep text. The port never crashes: a raw
/// result holding such text fails closed.
#[test]
fn deep_json_fails_closed_in_a_raw_result_and_never_crashes() {
    let depth = 100_000;
    let unterminated = Value::String("[".repeat(depth));
    let balanced_beside_failure = Value::String(nested_beside_success(false, depth));
    let got = [
        replay_form(&classify_raw_tool_result(&unterminated)),
        replay_form(&classify_raw_tool_result(&balanced_beside_failure)),
    ];
    assert_eq!(
        got,
        [unparsed_container(), unparsed_container()],
        "100,000-deep JSON text in a raw result fails closed"
    );
}

/// An event's output field holding container text `serde_json` refuses for its nesting
/// depth. `serde_json` refuses text nested 128 levels deep (the outer object and 127
/// arrays); Python parses it and reads the flag beside the arrays, so 130 arrays beside
/// `success: false` fail on `tool_output.json.success`, as in Python. At 100,000 deep
/// Python raises `RecursionError` and gives no answer, so the event fails closed as
/// `event.unparsed_container`, whatever the flag beside it and whether or not the text
/// is terminated.
#[test]
fn deep_container_text_in_an_event_output_field_fails() {
    let event = |text: String| json!({"tool_name": "Bash", "tool_output": text});
    let unparsed =
        json!({"status": "failed", "exit_code": null, "provenance": "event.unparsed_container"});
    let cases = [
        (
            "130 deep beside success false",
            event(nested_beside_success(false, 130)),
            json!({"status": "failed", "exit_code": null, "provenance": "tool_output.json.success"}),
        ),
        (
            "100,000 deep beside success false",
            event(nested_beside_success(false, 100_000)),
            unparsed.clone(),
        ),
        (
            "100,000 deep beside success true",
            event(nested_beside_success(true, 100_000)),
            unparsed.clone(),
        ),
        (
            "100,000 deep and unterminated",
            event("[".repeat(100_000)),
            unparsed,
        ),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(name, data, want)| {
            let got = replay_form(&normalize_tool_outcome(object(data), None, None).outcome);
            (got != *want).then(|| format!("{name}: got {got} want {want}"))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} of {} deep event cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// A value's JSON text cut to 160 characters, so a mismatch names a long provenance
/// without printing all of it.
fn short(value: &Value) -> String {
    value.to_string().chars().take(160).collect()
}

/// `1` and `digits - 1` zeros, after `sign`.
fn big_integer(sign: &str, digits: usize) -> String {
    format!("{sign}1{}", "0".repeat(digits - 1))
}

/// One event case: its name, the event, the explicit provider flag, the outcome wanted in
/// replay form, and whether the `provider_contract` trust is written.
type EventCase = (&'static str, Value, Option<bool>, Value, bool);

/// The event cases whose outcome or trust differs from the one wanted, one line each.
fn event_mismatches(cases: &[EventCase]) -> Vec<String> {
    cases
        .iter()
        .filter_map(|(name, data, explicit_success, want, trust)| {
            let normalized = normalize_tool_outcome(object(data), *explicit_success, None);
            let got = (
                replay_form(&normalized.outcome),
                normalized.writes.provider_contract_trust,
            );
            (got != (want.clone(), *trust)).then(|| {
                format!(
                    "{name}: got {} trust {} want {} trust {trust}",
                    short(&got.0),
                    got.1,
                    short(want)
                )
            })
        })
        .collect()
}

/// Event output text is read past `serde_json`'s depth limit up to 10,000 levels,
/// counting the outer container: an object holding 9,999 arrays is read as Python reads
/// it, so the flag beside the arrays decides, and an explicit provider flag decides and
/// writes its `provider_contract` trust. From 10,001 levels the event fails closed as
/// `event.unparsed_container`, with no trust written, whatever the flag beside the arrays
/// or the explicit flag says and whether or not the text is terminated. Python parses
/// such text up to its stack limit, which moves with the calling thread, so from 10,001
/// levels to that limit the port fails closed where Python answers.
#[test]
fn event_output_text_past_ten_thousand_levels_fails_closed_whatever_its_flag() {
    let event = |text: String| json!({"tool_name": "Bash", "tool_output": text});
    let outcome = |status: &str, provenance: Option<&str>| json!({"status": status, "exit_code": null, "provenance": provenance});
    let explicit = Some("adapter.explicit_tool_outcome");
    let json_success = Some("tool_output.json.success");
    let unparsed = outcome("failed", Some("event.unparsed_container"));
    let cases: [EventCase; 18] = [
        (
            "10,000 levels beside success false",
            event(nested_beside_success(false, 9_999)),
            None,
            outcome("failed", json_success),
            false,
        ),
        (
            "10,000 levels beside success false, explicit success",
            event(nested_beside_success(false, 9_999)),
            Some(true),
            outcome("succeeded", explicit),
            true,
        ),
        (
            "10,000 levels beside success true",
            event(nested_beside_success(true, 9_999)),
            None,
            outcome("succeeded", json_success),
            false,
        ),
        (
            "10,000 levels beside success true, explicit failure",
            event(nested_beside_success(true, 9_999)),
            Some(false),
            outcome("failed", explicit),
            true,
        ),
        (
            "10,000 levels unterminated",
            event("[".repeat(10_000)),
            None,
            outcome("unknown", None),
            false,
        ),
        (
            "10,001 levels beside success false",
            event(nested_beside_success(false, 10_000)),
            None,
            unparsed.clone(),
            false,
        ),
        (
            "10,001 levels beside success false, explicit success",
            event(nested_beside_success(false, 10_000)),
            Some(true),
            unparsed.clone(),
            false,
        ),
        (
            "10,001 levels beside success true",
            event(nested_beside_success(true, 10_000)),
            None,
            unparsed.clone(),
            false,
        ),
        (
            "10,001 levels beside success true, explicit failure",
            event(nested_beside_success(true, 10_000)),
            Some(false),
            unparsed.clone(),
            false,
        ),
        (
            "10,001 levels unterminated",
            event("[".repeat(10_001)),
            None,
            unparsed.clone(),
            false,
        ),
        (
            "60,000 arrays beside success false",
            event(nested_beside_success(false, 60_000)),
            None,
            unparsed.clone(),
            false,
        ),
        (
            "60,000 arrays beside success false, explicit success",
            event(nested_beside_success(false, 60_000)),
            Some(true),
            unparsed.clone(),
            false,
        ),
        (
            "60,000 arrays beside success true",
            event(nested_beside_success(true, 60_000)),
            None,
            unparsed.clone(),
            false,
        ),
        (
            "60,000 arrays beside success true, explicit failure",
            event(nested_beside_success(true, 60_000)),
            Some(false),
            unparsed.clone(),
            false,
        ),
        (
            "60,000 arrays unterminated",
            event("[".repeat(60_000)),
            None,
            unparsed.clone(),
            false,
        ),
        (
            "100,000 arrays beside success false, explicit success",
            event(nested_beside_success(false, 100_000)),
            Some(true),
            unparsed.clone(),
            false,
        ),
        (
            "100,000 arrays beside success true, explicit failure",
            event(nested_beside_success(true, 100_000)),
            Some(false),
            unparsed.clone(),
            false,
        ),
        (
            "100,000 arrays unterminated",
            event("[".repeat(100_000)),
            None,
            unparsed,
            false,
        ),
    ];
    let mismatches = event_mismatches(&cases);
    assert!(
        mismatches.is_empty(),
        "{} of {} event ceiling cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// An event's output field holding integer text beyond `f64` is read as Python reads it:
/// the event's own signals and an explicit provider flag decide as in Python, and the
/// explicit flag writes its `provider_contract` trust. Integer text of more than 4,300
/// digits is refused by Python's `int()`, so the text is not JSON and the event has no
/// signal; a float literal that long is read as a float. An integer exit code beyond
/// `f64` fails without its exit code, as an integer exit code beyond `i64` does.
#[test]
fn event_output_text_python_parses_is_read_as_python_reads_it() {
    let event = |text: String| json!({"tool_name": "Bash", "tool_output": text});
    let outcome = |status: &str, provenance: Option<&str>| json!({"status": status, "exit_code": null, "provenance": provenance});
    let explicit = Some("adapter.explicit_tool_outcome");
    let json_success = Some("tool_output.json.success");
    let beside_false = |digits: String| format!(r#"{{"success": false, "n": {digits}}}"#);
    let lone = |digits: String| format!(r#"{{"n": {digits}}}"#);
    let digits_4300 = big_integer("", 4_300);
    let cases = [
        (
            "401-digit integer",
            event(lone(big_integer("", 401))),
            None,
            outcome("unknown", None),
            false,
        ),
        (
            "401-digit integer, explicit success",
            event(lone(big_integer("", 401))),
            Some(true),
            outcome("succeeded", explicit),
            true,
        ),
        (
            "401-digit integer, explicit failure",
            event(lone(big_integer("", 401))),
            Some(false),
            outcome("failed", explicit),
            true,
        ),
        (
            "negative 401-digit integer",
            event(lone(big_integer("-", 401))),
            None,
            outcome("unknown", None),
            false,
        ),
        (
            "401-digit exit code",
            event(format!(r#"{{"exit_code": {}}}"#, big_integer("", 401))),
            None,
            outcome("failed", Some("tool_output.json.exit_code")),
            false,
        ),
        (
            "401-digit exit code in a list",
            event(format!(r#"[{{"exit_code": {}}}]"#, big_integer("", 401))),
            None,
            outcome("failed", Some("tool_output.json[0].exit_code")),
            false,
        ),
        (
            "401-digit exit code, explicit success",
            event(format!(r#"{{"exit_code": {}}}"#, big_integer("", 401))),
            Some(true),
            outcome("succeeded", explicit),
            true,
        ),
        (
            "4,300-digit integer beside success false",
            event(beside_false(digits_4300.clone())),
            None,
            outcome("failed", json_success),
            false,
        ),
        (
            "4,301-digit integer beside success false",
            event(beside_false(big_integer("", 4_301))),
            None,
            outcome("unknown", None),
            false,
        ),
        (
            "negative 4,301-digit integer beside success false",
            event(beside_false(big_integer("-", 4_301))),
            None,
            outcome("unknown", None),
            false,
        ),
        (
            "4,301-digit float literal beside success false",
            event(beside_false(format!("{}.5", big_integer("", 4_301)))),
            None,
            outcome("failed", json_success),
            false,
        ),
        (
            "4,300-digit provenance",
            event(format!(
                r#"{{"status": "failed", "provenance": {digits_4300}}}"#
            )),
            None,
            outcome("failed", Some(&digits_4300)),
            false,
        ),
        (
            "4,301-digit provenance",
            event(format!(
                r#"{{"status": "failed", "provenance": {}}}"#,
                big_integer("", 4_301)
            )),
            None,
            outcome("unknown", None),
            false,
        ),
    ];
    let mismatches = event_mismatches(&cases);
    assert!(
        mismatches.is_empty(),
        "{} of {} event cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// Python's `int()` refuses integer text of more than 4,300 digits, so `json.loads`
/// refuses the text holding it and a raw result keeps its default success, under any key.
#[test]
fn raw_text_holding_an_integer_python_refuses_keeps_the_default_success() {
    let default_success = json!({"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"});
    let digits = big_integer("", 4_301);
    let cases = [
        format!(r#"{{"success": false, "n": {digits}}}"#),
        format!(r#"{{"success": false, "n": -{digits}}}"#),
        format!(r#"{{"status": "failed", "provenance": {digits}}}"#),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|text| {
            let got = replay_form(&classify_raw_tool_result(&Value::String(text.clone())));
            (got != default_success).then(|| format!("{}: got {}", &text[..40], short(&got)))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "raw cases differ:\n{}",
        mismatches.join("\n")
    );
}

/// `{"success": <flag>, "x": <arrays nested arrays>, "n": <integer text>}` as JSON text,
/// so the integer comes after the deepest nesting.
fn integer_after_nesting(success: bool, arrays: usize, integer: &str) -> String {
    format!(
        r#"{{"success": {success}, "x": {}{}, "n": {integer}}}"#,
        "[".repeat(arrays),
        "]".repeat(arrays)
    )
}

/// `{"success": <flag>, "n": <integer text>, "x": <arrays nested arrays>}` as JSON text,
/// so the integer comes before any nesting.
fn integer_before_nesting(success: bool, arrays: usize, integer: &str) -> String {
    format!(
        r#"{{"success": {success}, "n": {integer}, "x": {}{}}}"#,
        "[".repeat(arrays),
        "]".repeat(arrays)
    )
}

/// One deep-text cell: its name, the text, the raw result's outcome wanted in replay
/// form, and the outcome wanted for an event whose output field holds the text, when the
/// cell pins the event path too.
type DeepTextCell = (String, String, Value, Option<Value>);

/// Text nested 10,000 levels deep or less, counting the outer object, keeps its answer
/// on both paths: integer text of more than 4,300 digits, which Python's `int()` refuses,
/// makes it plain text, so a raw result keeps its default success and the event has no
/// signal, whether the integer comes before or after the nesting; without such an integer
/// the flag beside the arrays decides a raw result, as in Python. From 10,001 levels the
/// text fails closed on both paths, as `raw_result.unparsed_container` and
/// `event.unparsed_container` with no trust written, whatever the flag beside the arrays
/// and whatever integer the text holds, before or after the nesting. Python parses such
/// text up to its stack limit, which moves with the calling thread and the host, and reads
/// it as plain text where its `int()` refuses the integer, so past 10,000 levels the port
/// fails closed where Python answers.
#[test]
fn raw_text_past_ten_thousand_levels_fails_closed_like_event_text_whatever_integer_it_holds() {
    let default_success = json!({"status": "succeeded", "exit_code": null, "provenance": "raw_result.default_success"});
    let no_signal = json!({"status": "unknown", "exit_code": null, "provenance": null});
    let event_unparsed =
        json!({"status": "failed", "exit_code": null, "provenance": "event.unparsed_container"});
    let digits = big_integer("", 4_301);
    let mut cells: Vec<DeepTextCell> = Vec::new();
    for (depth, arrays) in [
        ("10,000 levels", 9_999),
        ("10,001 levels", 10_000),
        ("60,000 arrays", 60_000),
        ("100,000 arrays", 100_000),
    ] {
        let (raw_want, event_want) = if arrays < 10_000 {
            (default_success.clone(), no_signal.clone())
        } else {
            (unparsed_container(), event_unparsed.clone())
        };
        for success in [false, true] {
            cells.push((
                format!("{depth} then the integer, beside success {success}"),
                integer_after_nesting(success, arrays, &digits),
                raw_want.clone(),
                Some(event_want.clone()),
            ));
            cells.push((
                format!("the integer then {depth}, beside success {success}"),
                integer_before_nesting(success, arrays, &digits),
                raw_want.clone(),
                Some(event_want.clone()),
            ));
        }
    }
    for (depth, arrays) in [("10,000 levels", 9_999), ("10,001 levels", 10_000)] {
        for success in [false, true] {
            cells.push((
                format!("{depth} with no integer, beside success {success}"),
                nested_beside_success(success, arrays),
                if arrays < 10_000 {
                    let status = if success { "succeeded" } else { "failed" };
                    json!({"status": status, "exit_code": null, "provenance": "tool_output.json.success"})
                } else {
                    unparsed_container()
                },
                None,
            ));
        }
    }
    let mut mismatches = Vec::new();
    for (name, text, raw_want, event_want) in &cells {
        let raw = replay_form(&classify_raw_tool_result(&Value::String(text.clone())));
        if raw != *raw_want {
            mismatches.push(format!(
                "raw {name}: got {} want {}",
                short(&raw),
                short(raw_want)
            ));
        }
        let Some(event_want) = event_want else {
            continue;
        };
        let data = json!({"tool_name": "Bash", "tool_output": text});
        let normalized = normalize_tool_outcome(object(&data), None, None);
        let event = replay_form(&normalized.outcome);
        let trust = normalized.writes.provider_contract_trust;
        if event != *event_want || trust {
            mismatches.push(format!(
                "event {name}: got {} trust {trust} want {}",
                short(&event),
                short(event_want)
            ));
        }
    }
    let checks = cells.len() + cells.iter().filter(|cell| cell.3.is_some()).count();
    assert!(
        mismatches.is_empty(),
        "{} of {checks} deep text checks differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// Bracket-leading text that `serde_json` refuses for its nesting depth is read as Python
/// reads it wherever a raw result holds it: as the whole result, under a nested field, or
/// as a wrapper's single text block, typed or not. Each expectation is Python's answer, so
/// a failure flag inside such text still fails the result, in a wrapper's block up to
/// 10,000 levels. An explicit top-level success flag stays authoritative beside such text.
/// Text that is not JSON to Python either, unterminated nesting included, stays a plain
/// string.
#[test]
fn raw_container_text_past_the_serde_json_depth_limit_takes_pythons_answer() {
    let outcome = |status: &str, provenance: &str| json!({"status": status, "exit_code": null, "provenance": provenance});
    let deep_failure = nested_beside_success(false, 130);
    let default_success = outcome("succeeded", "raw_result.default_success");
    let cases = [
        (
            "130 deep beside success false",
            Value::String(deep_failure.clone()),
            outcome("failed", "tool_output.json.success"),
        ),
        (
            "130 deep beside success true",
            Value::String(nested_beside_success(true, 130)),
            outcome("succeeded", "tool_output.json.success"),
        ),
        (
            "130 deep after leading whitespace",
            Value::String(format!(" \n{deep_failure}")),
            outcome("failed", "tool_output.json.success"),
        ),
        (
            "bracket-leading log line",
            json!("[INFO] build ok"),
            default_success.clone(),
        ),
        (
            "130 levels unterminated",
            Value::String("[".repeat(130)),
            default_success.clone(),
        ),
        (
            "10,000 levels unterminated",
            Value::String("[".repeat(10_000)),
            default_success.clone(),
        ),
        ("brace-leading text", json!("{not json"), default_success),
        (
            "10,000 levels beside success false in a wrapper's single text block",
            json!({"isError": false, "content": [{"type": "text", "text": nested_beside_success(false, 9_999)}]}),
            outcome("failed", "raw_result.wrapped_failure"),
        ),
        (
            "10,000 levels beside success false in a wrapper's untyped single block",
            json!({"isError": false, "content": [{"text": nested_beside_success(false, 9_999)}]}),
            outcome("failed", "raw_result.wrapped_failure"),
        ),
        (
            "130 deep under a nested field",
            json!({"result": deep_failure}),
            outcome("failed", "tool_output.result.json.success"),
        ),
        (
            "130 deep in a wrapper's single text block",
            json!({"isError": false, "content": [{"type": "text", "text": deep_failure}]}),
            outcome("failed", "raw_result.wrapped_failure"),
        ),
        (
            "130 deep in a wrapper's untyped single block",
            json!({"isError": false, "content": [{"text": deep_failure}]}),
            outcome("failed", "raw_result.wrapped_failure"),
        ),
        (
            "130 deep under a nested field beside an explicit success flag",
            json!({"success": true, "result": deep_failure}),
            outcome("succeeded", "tool_output.success"),
        ),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(name, input, want)| {
            let got = replay_form(&classify_raw_tool_result(input));
            (got != *want).then(|| format!("{name}: got {got} want {want}"))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "depth-refused container cases differ:\n{}",
        mismatches.join("\n")
    );
}

/// `levels` nested arrays as JSON text, so the text is `levels` levels deep.
fn arrays(levels: usize) -> String {
    format!("{}{}", "[".repeat(levels), "]".repeat(levels))
}

/// A raw object result holding `flag` at its top level and `text` where `place` says: as
/// its `result` or `content` field, as the text of its single text block, or under a field
/// no reading walks. With `flag_first` the flag's key comes before the text's key.
fn flag_beside_text(flag: (&str, &Value), place: &str, text: &str, flag_first: bool) -> Value {
    let field = match place {
        "result" | "content" => (place, json!(text)),
        "text block" => ("content", json!([{"type": "text", "text": text}])),
        "unwalked field" => ("x", json!(text)),
        other => panic!("not a place for the text: {other}"),
    };
    let (flag_key, flag_value) = flag;
    let mut result = Map::new();
    if flag_first {
        result.insert(flag_key.into(), flag_value.clone());
    }
    result.insert(field.0.into(), field.1);
    if !flag_first {
        result.insert(flag_key.into(), flag_value.clone());
    }
    Value::Object(result)
}

/// A raw object result with a top-level flag beside container text nested 10,000 levels,
/// 10,001 levels or 100,000 levels deep. Python returns on `success: false` or a present
/// `error` before it reads any nested text, and it never parses text under a field the
/// walk skips, so those cells give Python's answer at every depth. Any other flag
/// (`success: true`, `isError`, `exit_code`, a failing `status`) leaves Python walking the
/// `result` field, the `content` field and a single text block, so it parses the text:
/// up to 60,000 arrays it answers from the flag, and at 100,000 arrays it raises
/// `RecursionError`. In those places text past 10,000 levels fails closed as
/// `raw_result.unparsed_container` whatever the flag says, which is stricter than Python
/// from 10,001 levels up to its stack limit. At 10,000 levels the flag decides, as in
/// Python. The flag's key coming before or after the text's key changes nothing.
#[test]
fn raw_object_flag_beside_text_past_ten_thousand_levels_fails_closed_where_python_parses_the_text()
{
    fn outcome(status: &str, exit_code: Option<i64>, provenance: &str) -> Value {
        json!({"status": status, "exit_code": exit_code, "provenance": provenance})
    }
    // The flag, Python's answer, and whether Python parses the text beside it.
    let flags = [
        (
            ("success", json!(true)),
            outcome("succeeded", None, "tool_output.success"),
            true,
        ),
        (
            ("success", json!(false)),
            outcome("failed", None, "raw_result.success"),
            false,
        ),
        (
            ("error", json!("boom")),
            outcome("failed", None, "raw_result.error"),
            false,
        ),
        (
            ("isError", json!(true)),
            outcome("failed", None, "tool_output.isError"),
            true,
        ),
        (
            ("isError", json!(false)),
            outcome("succeeded", None, "tool_output.isError"),
            true,
        ),
        (
            ("exit_code", json!(1)),
            outcome("failed", Some(1), "tool_output.exit_code"),
            true,
        ),
        (
            ("exit_code", json!(0)),
            outcome("succeeded", Some(0), "tool_output.exit_code"),
            true,
        ),
        (
            ("status", json!("failed")),
            outcome("failed", None, "tool_output.status"),
            true,
        ),
    ];
    let depths = [
        ("10,000 levels", arrays(10_000)),
        ("10,001 levels", arrays(10_001)),
        ("100,000 arrays", arrays(100_000)),
    ];
    let unparsed = unparsed_container();
    let mut checks = 0;
    let mut mismatches = Vec::new();
    for ((key, value), python, parses_text) in &flags {
        for place in ["result", "content", "text block", "unwalked field"] {
            for flag_first in [true, false] {
                for (depth, text) in &depths {
                    let want =
                        if !parses_text || place == "unwalked field" || *depth == "10,000 levels" {
                            python
                        } else {
                            &unparsed
                        };
                    let result = flag_beside_text((key, value), place, text, flag_first);
                    let got = replay_form(&classify_raw_tool_result(&result));
                    checks += 1;
                    if got != *want {
                        let order = if flag_first { "first" } else { "last" };
                        mismatches.push(format!(
                            "{key} {value} in {place}, flag {order}, {depth}: got {} want {}",
                            short(&got),
                            short(want)
                        ));
                    }
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {checks} flag cells differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// A successful wrapper whose single text block holds nested arrays, at the 1,842 levels of
/// the recorded case `mux_gated_repair_loop_falls_open`, at 10,000 levels and one past them.
/// Python parses the text at each depth, finds no failure in it and succeeds on `isError`.
/// The port gives that answer up to 10,000 levels and fails closed past them.
#[test]
fn a_successful_wrapper_holding_deep_text_succeeds_up_to_ten_thousand_levels() {
    let succeeded =
        json!({"status": "succeeded", "exit_code": null, "provenance": "tool_output.isError"});
    for (levels, want) in [
        (1_842, &succeeded),
        (10_000, &succeeded),
        (10_001, &unparsed_container()),
    ] {
        let result = json!({
            "isError": false,
            "content": [{"type": "text", "text": arrays(levels)}],
        });
        let got = replay_form(&classify_raw_tool_result(&result));
        assert_eq!(
            got, *want,
            "a successful wrapper's text, {levels} levels deep"
        );
    }
}

/// A `success` or `error` flag beside an `isError`-marked wrapper whose single text block
/// holds nested arrays. Python returns on `success: false` or a present `error` before it
/// reads the wrapper's text, so those cells give Python's answer at every depth. Beside
/// `success: true` Python parses the text: at 10,000 levels it answers from `isError`
/// (`isError: false` succeeds on it, and `isError: true` conflicts with the success flag,
/// which outranks the conflict), and past 10,000 levels the port fails closed as
/// `raw_result.unparsed_container`, where Python answers as at 10,000 levels up to 60,000
/// arrays and raises `RecursionError` at 100,000 arrays.
#[test]
fn flag_beside_a_wrapper_text_block_past_ten_thousand_levels_fails_closed_where_python_parses_it() {
    let outcome = |status: &str, provenance: &str| json!({"status": status, "exit_code": null, "provenance": provenance});
    let unparsed = unparsed_container();
    let cells = [
        (
            ("success", json!(false)),
            false,
            outcome("failed", "raw_result.success"),
            None,
        ),
        (
            ("success", json!(false)),
            true,
            outcome("failed", "raw_result.success"),
            None,
        ),
        (
            ("error", json!("boom")),
            false,
            outcome("failed", "raw_result.error"),
            None,
        ),
        (
            ("error", json!("boom")),
            true,
            outcome("failed", "raw_result.error"),
            None,
        ),
        (
            ("success", json!(true)),
            false,
            outcome("succeeded", "tool_output.isError"),
            Some(&unparsed),
        ),
        (
            ("success", json!(true)),
            true,
            outcome("succeeded", "raw_result.default_success"),
            Some(&unparsed),
        ),
    ];
    let mut checks = 0;
    let mut mismatches = Vec::new();
    for ((key, value), is_error, at_ceiling, past_ceiling) in &cells {
        for levels in [10_000, 10_001, 100_000] {
            let result = json!({
                *key: value,
                "isError": is_error,
                "content": [{"type": "text", "text": arrays(levels)}],
            });
            let want = match past_ceiling {
                Some(past) if levels > 10_000 => *past,
                _ => at_ceiling,
            };
            let got = replay_form(&classify_raw_tool_result(&result));
            checks += 1;
            if got != *want {
                mismatches.push(format!(
                    "{key} {value} beside isError {is_error}, {levels} levels: got {} want {}",
                    short(&got),
                    short(want)
                ));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {checks} wrapper cells differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// A wrapper's body read before the walk, beside nested arrays. A `structuredContent`
/// body reporting failure fails the result as `raw_result.wrapped_failure` before Python
/// reads any text, so it keeps that answer at every depth. An `isError`-marked wrapper's
/// single block with no `type` holds text Python parses as the wrapper's body and the
/// walk then skips: past 10,000 levels the port fails closed as
/// `raw_result.unparsed_container` beside either `isError`, where Python answers from
/// `isError` up to 60,000 arrays and raises `RecursionError` at 100,000 arrays. At 10,000
/// levels `isError` decides, as in Python.
#[test]
fn wrapper_body_beside_text_past_ten_thousand_levels_fails_closed_unless_a_structured_body_fails() {
    let outcome = |status: &str, provenance: &str| json!({"status": status, "exit_code": null, "provenance": provenance});
    let unparsed = unparsed_container();
    let wrapped_failure = outcome("failed", "raw_result.wrapped_failure");
    // A result built around the text, then the answers wanted at 10,000 levels and past.
    type Cell<'a> = (&'a str, fn(String) -> Value, Value, &'a Value);
    let cells: [Cell<'_>; 4] = [
        (
            "failing structured body beside content text",
            |text| json!({"structuredContent": {"success": false}, "content": text}),
            wrapped_failure.clone(),
            &wrapped_failure,
        ),
        (
            "failing structured body beside a text block",
            |text| {
                json!({
                    "structuredContent": {"success": false},
                    "isError": false,
                    "content": [{"type": "text", "text": text}],
                })
            },
            wrapped_failure.clone(),
            &wrapped_failure,
        ),
        (
            "untyped block beside isError false",
            |text| json!({"isError": false, "content": [{"text": text}]}),
            outcome("succeeded", "tool_output.isError"),
            &unparsed,
        ),
        (
            "untyped block beside isError true",
            |text| json!({"isError": true, "content": [{"text": text}]}),
            outcome("failed", "tool_output.isError"),
            &unparsed,
        ),
    ];
    let mut checks = 0;
    let mut mismatches = Vec::new();
    for (name, build, at_ceiling, past_ceiling) in &cells {
        for levels in [10_000, 10_001, 100_000] {
            let want = if levels > 10_000 {
                *past_ceiling
            } else {
                at_ceiling
            };
            let got = replay_form(&classify_raw_tool_result(&build(arrays(levels))));
            checks += 1;
            if got != *want {
                mismatches.push(format!(
                    "{name}, {levels} levels: got {} want {}",
                    short(&got),
                    short(want)
                ));
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {checks} wrapper body cells differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

/// A Gobby call the provider reported successful is checked against its payload. The flag
/// in a payload of container text past `serde_json`'s depth limit decides that check, as in
/// Python: `success: true` keeps the provider's success and `success: false` fails the call.
#[test]
fn deep_payload_flag_decides_a_gobby_call_the_provider_reported_successful() {
    let outcome = |success: bool| {
        let event = json!({
            "tool_name": "call_tool",
            "tool_output": nested_beside_success(success, 130),
        });
        replay_form(&normalize_tool_outcome(object(&event), Some(true), None).outcome)
    };
    assert_eq!(
        outcome(false),
        json!({
            "status": "failed",
            "exit_code": null,
            "provenance": "adapter.explicit_tool_outcome.mcp_payload_failure",
        })
    );
    assert_eq!(
        outcome(true),
        json!({
            "status": "succeeded",
            "exit_code": null,
            "provenance": "adapter.explicit_tool_outcome",
        })
    );
}

/// `{"n": <text>}` as JSON text.
fn lone_number(text: &str) -> String {
    format!(r#"{{"n": {text}}}"#)
}

/// Integer text beyond `f64` in a raw result's JSON text is read as Python reads it, a
/// big int, in any value position: alone, in a list, nested, beside a flag, under a
/// nested field and in a wrapper's single text block. With no flag, exit code or
/// provenance it keeps the default success; beside a flag the flag decides; a wrapper's
/// text block holding it as its `error` fails the wrapper, as Python's truthy int does. As
/// an exit code it fails on that exit code's path, as in Python, without the exit code
/// itself, which Python keeps as its exact integer. A provenance beside it keeps Python's
/// digits.
#[test]
fn raw_text_holding_integer_text_beyond_f64_reads_as_python_reads_it() {
    let big = big_integer("", 401);
    let negative = big_integer("-", 401);
    let provenance = format!("7{}", "0".repeat(400));
    let outcome = |status: &str, provenance: &str| json!({"status": status, "exit_code": null, "provenance": provenance});
    let default_success = outcome("succeeded", "raw_result.default_success");
    let text_block =
        |body: String| json!({"isError": false, "content": [{"type": "text", "text": body}]});
    let cases = [
        ("alone", json!(lone_number(&big)), default_success.clone()),
        (
            "negative alone",
            json!(lone_number(&negative)),
            default_success.clone(),
        ),
        (
            "a list item",
            json!(format!("[{big}]")),
            default_success.clone(),
        ),
        (
            "in a nested list",
            json!(format!(r#"{{"n": {{"m": [{big}]}}}}"#)),
            default_success.clone(),
        ),
        (
            "beside success false",
            json!(format!(r#"{{"success": false, "x": {big}}}"#)),
            outcome("failed", "tool_output.json.success"),
        ),
        (
            "beside success true",
            json!(format!(r#"{{"success": true, "x": {big}}}"#)),
            outcome("succeeded", "tool_output.json.success"),
        ),
        (
            "a list item before success false",
            json!(format!(r#"[{big}, {{"success": false}}]"#)),
            outcome("failed", "tool_output.json[1].success"),
        ),
        (
            "an exit code",
            json!(format!(r#"{{"exit_code": {big}}}"#)),
            outcome("failed", "tool_output.json.exit_code"),
        ),
        (
            "a negative exit code",
            json!(format!(r#"{{"exit_code": {negative}}}"#)),
            outcome("failed", "tool_output.json.exit_code"),
        ),
        (
            "an exit code in a list",
            json!(format!(r#"[{{"exit_code": {big}}}]"#)),
            outcome("failed", "tool_output.json[0].exit_code"),
        ),
        (
            "beside an integer provenance beyond f64",
            json!(format!(
                r#"{{"status": "failed", "provenance": {provenance}, "n": {big}}}"#
            )),
            outcome("failed", &provenance),
        ),
        (
            "an integer provenance beyond f64 alone",
            json!(format!(
                r#"{{"status": "failed", "provenance": {provenance}}}"#
            )),
            outcome("failed", &provenance),
        ),
        (
            "under a nested field",
            json!({"result": lone_number(&big)}),
            default_success,
        ),
        (
            "in a wrapper's single text block",
            text_block(lone_number(&big)),
            outcome("succeeded", "tool_output.isError"),
        ),
        (
            "as the error of a wrapper's single text block",
            text_block(format!(r#"{{"error": {big}}}"#)),
            outcome("failed", "raw_result.wrapped_failure"),
        ),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(name, input, want)| {
            let got = replay_form(&classify_raw_tool_result(input));
            (got != *want).then(|| format!("{name}: got {} want {}", short(&got), short(want)))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} of {} raw beyond-f64 integer cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// Integer text beyond `f64` in an event's output text is read as Python reads it. A
/// Gobby call the provider reported successful keeps that success when its payload holds
/// such an integer and no failure, and fails on its payload check when the payload also
/// holds `success: false`; either way the explicit flag writes its `provider_contract`
/// trust. An event's own output text reads the integer beside a flag, in a list or beside
/// a provenance as Python does, and a negative exit code beyond `f64` fails on its path
/// without the exit code, which Python keeps.
#[test]
fn event_text_holding_integer_text_beyond_f64_reads_as_python_reads_it() {
    let big = big_integer("", 401);
    let provenance = format!("7{}", "0".repeat(400));
    let event = |tool: &str, output: Value| json!({"tool_name": tool, "tool_output": output});
    let outcome = |status: &str, provenance: &str| json!({"status": status, "exit_code": null, "provenance": provenance});
    let cases = [
        (
            "a Gobby call's payload, explicit success",
            event("call_tool", json!(lone_number(&big))),
            Some(true),
            outcome("succeeded", "adapter.explicit_tool_outcome"),
            true,
        ),
        (
            "a Gobby tool's wrapped text block, explicit success",
            event(
                "mcp__gobby__call_tool",
                json!({"isError": false, "content": [{"type": "text", "text": lone_number(&big)}]}),
            ),
            Some(true),
            outcome("succeeded", "adapter.explicit_tool_outcome"),
            true,
        ),
        (
            "a Gobby call's payload beside success false, explicit success",
            event(
                "call_tool",
                json!(format!(r#"{{"success": false, "n": {big}}}"#)),
            ),
            Some(true),
            outcome(
                "failed",
                "adapter.explicit_tool_outcome.mcp_payload_failure",
            ),
            true,
        ),
        (
            "beside success false",
            event(
                "Bash",
                json!(format!(r#"{{"success": false, "x": {big}}}"#)),
            ),
            None,
            outcome("failed", "tool_output.json.success"),
            false,
        ),
        (
            "a list item before success false",
            event("Bash", json!(format!(r#"[{big}, {{"success": false}}]"#))),
            None,
            outcome("failed", "tool_output.json[1].success"),
            false,
        ),
        (
            "beside an integer provenance beyond f64",
            event(
                "Bash",
                json!(format!(
                    r#"{{"status": "failed", "provenance": {provenance}, "n": {big}}}"#
                )),
            ),
            None,
            outcome("failed", &provenance),
            false,
        ),
        (
            "a negative exit code",
            event("Bash", json!(format!(r#"{{"exit_code": -{big}}}"#))),
            None,
            outcome("failed", "tool_output.json.exit_code"),
            false,
        ),
    ];
    let mismatches: Vec<String> = cases
        .iter()
        .filter_map(|(name, data, explicit_success, want, trust)| {
            let normalized = normalize_tool_outcome(object(data), *explicit_success, None);
            let got = (
                replay_form(&normalized.outcome),
                normalized.writes.provider_contract_trust,
            );
            (got != (want.clone(), *trust)).then(|| {
                format!(
                    "{name}: got {} trust {} want {} trust {trust}",
                    short(&got.0),
                    got.1,
                    short(want)
                )
            })
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} of {} event beyond-f64 integer cases differ:\n{}",
        mismatches.len(),
        cases.len(),
        mismatches.join("\n")
    );
}

/// An object holding 126, 127 and 128 nested arrays beside a flag, the depths around the
/// one where `serde_json` stops parsing: it parses the object and 126 arrays (127 levels)
/// and refuses the object and 127 arrays (128 levels). Python parses every one and reads
/// the flag, failing on `tool_output.json.success` beside `success: false` and
/// succeeding on it beside `success: true`. A raw result and an event's output text both
/// take Python's answer at each depth, read past `serde_json`'s limit.
#[test]
fn container_text_around_the_serde_json_depth_limit_is_pinned_on_both_paths() {
    let flag_outcome = |success: bool| {
        let status = if success { "succeeded" } else { "failed" };
        json!({"status": status, "exit_code": null, "provenance": "tool_output.json.success"})
    };
    let mut mismatches = Vec::new();
    let mut count = 0;
    for arrays in [126, 127, 128] {
        for success in [false, true] {
            let text = nested_beside_success(success, arrays);
            let raw_got = replay_form(&classify_raw_tool_result(&Value::String(text.clone())));
            let data = json!({"tool_name": "Bash", "tool_output": text});
            let event_got = replay_form(&normalize_tool_outcome(object(&data), None, None).outcome);
            let want = flag_outcome(success);
            for (path, got) in [("raw", raw_got), ("event", event_got)] {
                count += 1;
                if got != want {
                    mismatches.push(format!(
                        "{path}, {arrays} arrays beside success {success}: got {got} want {want}"
                    ));
                }
            }
        }
    }
    assert!(
        mismatches.is_empty(),
        "{} of {count} depth-limit cases differ:\n{}",
        mismatches.len(),
        mismatches.join("\n")
    );
}

#[test]
fn null_camel_case_is_error_falls_through_to_snake_case() {
    let mismatches = outcome_mismatches(&debt_cases("null_alias"));
    assert!(
        mismatches.is_empty(),
        "null camelCase isError cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn strip_keeps_pythons_whitespace_set() {
    let mismatches = outcome_mismatches(&debt_cases("strip"));
    assert!(
        mismatches.is_empty(),
        "whitespace strip cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn exit_code_outside_i64_fails_without_an_exit_code() {
    let mismatches = outcome_mismatches(&debt_cases("exit_code_range"));
    assert!(
        mismatches.is_empty(),
        "out-of-range exit code cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn integer_exit_code_text_beyond_i64_fails_without_an_exit_code() {
    let mismatches = outcome_mismatches(&debt_cases("exit_code_text_range"));
    assert!(
        mismatches.is_empty(),
        "out-of-range exit code text cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn mapping_or_list_canonical_provenance_takes_the_status_path() {
    let mismatches = outcome_mismatches(&debt_cases("canonical_provenance"));
    assert!(
        mismatches.is_empty(),
        "canonical provenance cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn parsed_integer_provenance_beyond_u64_is_spelled_as_its_float() {
    let mismatches = outcome_mismatches(&debt_cases("parsed_big_integer_provenance"));
    assert!(
        mismatches.is_empty(),
        "parsed big-integer provenance cases differ:\n{}",
        mismatches.join("\n")
    );
}

fn parse_cases(group: &str) -> Vec<Value> {
    let found: Vec<Value> = cases(PARSE_CASES)
        .into_iter()
        .filter(|case| case["group"] == group)
        .collect();
    assert!(!found.is_empty(), "no parse cases in group {group}");
    found
}

#[test]
fn bare_nan_and_infinity_outside_strings_classify_as_python_does() {
    let mismatches = outcome_mismatches(&parse_cases("non_finite"));
    assert!(
        mismatches.is_empty(),
        "non-finite JSON token cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn a_bare_non_finite_error_in_a_wrapped_text_block_fails_the_wrapper() {
    let table = parse_cases("non_finite_error");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} non-finite wrapper error cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

#[test]
fn look_alikes_inside_string_literals_stay_intact() {
    let mismatches = outcome_mismatches(&parse_cases("string_literal"));
    assert!(
        mismatches.is_empty(),
        "string literal look-alike cases differ:\n{}",
        mismatches.join("\n")
    );
}

#[test]
fn lone_surrogate_escapes_classify_as_python_does() {
    let mismatches = outcome_mismatches(&parse_cases("lone_surrogate"));
    assert!(
        mismatches.is_empty(),
        "lone surrogate escape cases differ:\n{}",
        mismatches.join("\n")
    );
}

fn spelling_cases(group: &str) -> Vec<Value> {
    let found: Vec<Value> = cases(SPELLING_CASES)
        .into_iter()
        .filter(|case| case["group"] == group)
        .collect();
    assert!(!found.is_empty(), "no spelling cases in group {group}");
    found
}

#[test]
fn float_exit_code_literals_in_json_text_read_as_no_exit_code() {
    let table = spelling_cases("float_exit_code");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} float exit-code literal cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

#[test]
fn scalar_canonical_provenance_takes_pythons_str_spelling() {
    let table = spelling_cases("scalar_provenance");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} scalar provenance cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

#[test]
fn float_literals_beyond_f64_in_json_text_read_as_pythons_infinity() {
    let table = spelling_cases("beyond_f64");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} beyond-f64 float literal cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

#[test]
fn a_number_in_object_key_position_is_not_json() {
    let table = spelling_cases("key_position");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} key-position number cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

#[test]
fn integer_provenance_text_beyond_i64_and_u64_keeps_pythons_digits() {
    let table = spelling_cases("big_integer_provenance");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} big-integer provenance cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

#[test]
fn falsy_string_and_float_guards_keep_pythons_answers() {
    let table = spelling_cases("python_guard");
    let mismatches = outcome_mismatches(&table);
    assert!(
        mismatches.is_empty(),
        "{} of {} guard cases differ:\n{}",
        mismatches.len(),
        table.len(),
        mismatches.join("\n")
    );
}

/// The port takes the event by reference and returns Python's writes. Applying them to a
/// copy must leave exactly the event Python's mutating call left.
#[test]
fn normalize_returns_pythons_writes_for_the_caller_to_apply() {
    let normalize_cases: Vec<Value> = cases(PARITY_CASES)
        .into_iter()
        .chain(cases(DEBT_CASES))
        .filter(|case| case["fn"] == "normalize_tool_outcome")
        .collect();
    let mismatches: Vec<String> = normalize_cases
        .iter()
        .filter_map(|case| {
            let args = case["args"].as_array().expect("args is a list");
            let (_, written) = call(text(case, "fn"), args, object(&case["kwargs"]));
            let mut want = object(&args[0]).clone();
            want.extend(object(&case["writes"]).clone());
            let want = Value::Object(want);
            (written.as_ref() != Some(&want))
                .then(|| format!("{}: left {written:?} want {want}", text(case, "name")))
        })
        .collect();
    assert!(
        mismatches.is_empty(),
        "{} of {} normalize cases write differently from Python:\n{}",
        mismatches.len(),
        normalize_cases.len(),
        mismatches.join("\n")
    );
}

/// The stored form omits absent fields (`to_dict`); the replay form keeps them null
/// (`dataclasses.asdict`). `succeeded` is the tri-state Python property.
#[test]
fn outcome_encodes_its_stored_and_replay_forms() {
    let failed = ToolOutcome {
        status: ToolOutcomeStatus::Failed,
        exit_code: Some(2),
        provenance: Some("tool_output.exit_code".to_string()),
    };
    let unknown = ToolOutcome {
        status: ToolOutcomeStatus::Unknown,
        exit_code: None,
        provenance: None,
    };
    let succeeded = ToolOutcome {
        status: ToolOutcomeStatus::Succeeded,
        exit_code: None,
        provenance: Some("event.success".to_string()),
    };
    let got = (
        [failed.to_value(), unknown.to_value(), succeeded.to_value()],
        [
            failed.to_replay_value(),
            unknown.to_replay_value(),
            succeeded.to_replay_value(),
        ],
        [
            failed.succeeded(),
            unknown.succeeded(),
            succeeded.succeeded(),
        ],
    );
    let want = (
        [
            json!({"status": "failed", "exit_code": 2, "provenance": "tool_output.exit_code"}),
            json!({"status": "unknown"}),
            json!({"status": "succeeded", "provenance": "event.success"}),
        ],
        [
            json!({"status": "failed", "exit_code": 2, "provenance": "tool_output.exit_code"}),
            json!({"status": "unknown", "exit_code": null, "provenance": null}),
            json!({"status": "succeeded", "exit_code": null, "provenance": "event.success"}),
        ],
        [Some(false), None, Some(true)],
    );
    assert_eq!(got, want);
}
