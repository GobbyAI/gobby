use super::{runner_reported_failures, runner_reported_success};
use crate::execution_chain::pending_execution::PendingExecution;
use crate::execution_chain::runner_summary::runner_summary_result;

#[test]
fn runner_output_matches_the_python_oracle() {
    let cases = [
        (
            "failure_count",
            Some("2٣ FaILuReS\n"),
            true,
            false,
            Some(false),
        ),
        (
            "failure_heading",
            Some("output\n  FAILED λ\n"),
            true,
            false,
            Some(false),
        ),
        (
            "failure_heading_line_break",
            Some("FAILED\nλ\n"),
            true,
            false,
            Some(false),
        ),
        (
            "failure_budget",
            Some("Failing new errors >= λ: 2٣\n"),
            true,
            false,
            Some(false),
        ),
        (
            "failure_count_python_boundary",
            Some("\u{301}2 failed\n"),
            true,
            false,
            Some(false),
        ),
        ("zero_failures", Some("0 failures\n"), false, false, None),
        (
            "cargo",
            Some("test result: ok. 2٣ passed; 0 failed;\n"),
            false,
            true,
            Some(true),
        ),
        (
            "nextest",
            Some("Summary [λ] ٣ tests run: 3 passed, 0 failed\r\n"),
            false,
            true,
            Some(true),
        ),
        (
            "pytest",
            Some("=== 2٣ passed in ٣.٢s ===\n"),
            false,
            true,
            Some(true),
        ),
        (
            "rtk_pytest",
            Some("Pytest: 2٣ passed, 0 failed\n"),
            false,
            true,
            Some(true),
        ),
        (
            "mixed",
            Some("FAILED λ\n=== 2 passed in 3s ===\n"),
            true,
            true,
            Some(false),
        ),
        ("empty", Some(""), false, false, None),
        ("none", None, false, false, None),
        (
            "cargo_no_terminator",
            Some("test result: ok. 2٣ passed; 0 failed;"),
            false,
            false,
            None,
        ),
        (
            "nextest_no_terminator",
            Some("Summary [λ] ٣ tests run: 3 passed, 0 failed"),
            false,
            false,
            None,
        ),
        (
            "pytest_no_terminator",
            Some("=== 2٣ passed in ٣.٢s ==="),
            false,
            false,
            None,
        ),
        (
            "rtk_pytest_no_terminator",
            Some("Pytest: 2٣ passed, 0 failed"),
            false,
            false,
            None,
        ),
    ];
    let mut execution = PendingExecution::new("oracle");
    execution.literal_command = Some("uv run rtk pytest".into());
    for (name, output, failure, success, decision) in cases {
        assert_eq!(runner_reported_failures(output), failure, "{name}: failure");
        assert_eq!(runner_reported_success(output), success, "{name}: success");
        let actual = output
            .and_then(|output| runner_summary_result(&execution, output))
            .and_then(|result| result["success"].as_bool());
        assert_eq!(actual, decision, "{name}: decision");
    }
}
