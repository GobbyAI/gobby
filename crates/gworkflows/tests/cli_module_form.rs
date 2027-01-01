//! `python -m gobby.cli …` runs the same CLI as `gobby …`, so a pattern that names `gobby`
//! selects both.

use gobby_workflows::matching::patterns::compile;
use gobby_workflows::matching::{CommandPatterns, CommandSelection, command_patterns_match};

#[test]
fn a_pattern_anchored_on_gobby_selects_the_module_form() {
    let pattern = compile(r"^gobby\s+sample\s+write\b").expect("fixture pattern compiles");
    let patterns = CommandPatterns {
        pattern: Some(&pattern),
        not_pattern: None,
        mask_quoted: true,
        resolve_uv_run: true,
    };
    for (command, expected) in [
        (
            "python -m gobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            "python3.13 -B -m gobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            ".venv/bin/python -mgobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            "uv run python -m gobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            "uv run -m gobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            "uv run --module gobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            "cd /repo && uv run --no-sync python -m gobby.cli sample write 1",
            CommandSelection::Selected,
        ),
        (
            "bash -c 'uv run python -m gobby.cli sample write 1'",
            CommandSelection::Selected,
        ),
        (
            "uv run python -m gobby.cli sample read 1",
            CommandSelection::Unmatched,
        ),
        (
            "python -m other.cli sample write 1",
            CommandSelection::Unmatched,
        ),
        (
            "echo 'python -m gobby.cli sample write 1'",
            CommandSelection::Unmatched,
        ),
    ] {
        let selected = command_patterns_match(command, &patterns).expect("fixture search");
        assert_eq!(selected, expected, "{command}");
    }
}
