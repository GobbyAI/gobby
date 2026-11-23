"""Tests for gobby.agents.idle_detector module."""

from __future__ import annotations

import time

import pytest

from gobby.agents.idle_detector import ComposerRead, IdleDetector, composer_text, plain_text

from .detection_test_support import BundledDetectionRegistry


def make_detector() -> IdleDetector:
    return IdleDetector(BundledDetectionRegistry(), "claude")


pytestmark = pytest.mark.unit


class TestDetect:
    """Tests for IdleDetector.detect()."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_empty_output_is_active(self) -> None:
        assert self.detector.detect("") == "active"
        assert self.detector.detect("   \n  \n") == "active"

    def test_claude_idle_prompt(self) -> None:
        output = "some output\nmore output\n❯\n"
        assert self.detector.detect(output) == "idle"

    def test_shell_prompt(self) -> None:
        output = "exited\n$\n"
        assert self.detector.detect(output) == "idle"

    def test_greater_than_prompt(self) -> None:
        output = "done\n>\n"
        assert self.detector.detect(output) == "idle"

    def test_active_output(self) -> None:
        output = "Running tests...\n  PASS test_foo.py\n  3 passed in 2.1s\n"
        assert self.detector.detect(output) == "active"

    def test_context_full_detection(self) -> None:
        output = "The context window is full. Would you like to start a new conversation?\n❯\n"
        assert self.detector.detect(output) == "context_full"

    def test_context_full_run_out(self) -> None:
        output = "I've run out of context space.\n"
        assert self.detector.detect(output) == "context_full"

    def test_context_full_conversation_too_long(self) -> None:
        output = "This conversation is too long to continue.\n"
        assert self.detector.detect(output) == "context_full"

    def test_context_full_exact_message_takes_priority_over_idle(self) -> None:
        output = "The context window is full. Would you like to start a new conversation?\n❯\n"
        assert self.detector.detect(output) == "context_full"

    def test_quoted_continue_prompt_is_not_context_full(self) -> None:
        output = 'Review says: "Would you like to continue?"\nStill analyzing the transcript.\n'
        assert self.detector.detect(output) == "active"

    def test_generic_conversation_too_long_quote_is_not_context_full(self) -> None:
        output = 'Log excerpt: "conversation is too long"\nStill analyzing the transcript.\n'
        assert self.detector.detect(output) == "active"

    def test_context_full_message_above_bottom_lines_is_not_context_full(self) -> None:
        output = (
            "The context window is full. Would you like to start a new conversation?\n"
            "line 1\n"
            "line 2\n"
            "line 3\n"
            "line 4\n"
        )
        assert self.detector.detect(output) == "active"

    def test_idle_prompt_with_whitespace(self) -> None:
        output = "done\n  ❯  \n"
        assert self.detector.detect(output) == "idle"

    def test_non_idle_last_line(self) -> None:
        output = "Processing file 3 of 10...\n"
        assert self.detector.detect(output) == "active"

    def test_claude_running_with_queued_continuation_is_active(self) -> None:
        output = (
            "✽ Running… (7m 54s · ↓ 38.4k tokens)\n\n"
            "  ❯ Continue working on your task. Your active Gobby step workflow is not complete.\n"
            "    Workflow: planner-steps. Current step: plan.\n"
            "────────────────────────────────────────────────────────────────\n"
            "❯ Press up to edit queued messages\n"
            "🤖 Opus 4.8 💰 $2.16 █░░░░░░░░░15%\n"
            "⏵⏵ bypass permissions on\n"
        )
        assert self.detector.detect(output) == "active"

    def test_running_tests_with_queued_continuation_is_active(self) -> None:
        output = (
            "Running tests...\n"
            "  ❯ Continue working on your task.\n"
            "❯ Press up to edit queued messages\n"
        )
        assert self.detector.detect(output) == "active"

    def test_bare_running_word_with_queued_continuation_is_idle(self) -> None:
        output = "Running\n  ❯ Continue working on your task.\n❯ Press up to edit queued messages\n"
        assert self.detector.detect(output) == "idle"

    def test_claude_bunning_typo_with_queued_continuation_is_idle(self) -> None:
        output = (
            "✽ Bunning… (7m 54s · ↓ 38.4k tokens)\n\n"
            "  ❯ Continue working on your task. Your active Gobby step workflow is not complete.\n"
            "    Workflow: planner-steps. Current step: plan.\n"
            "────────────────────────────────────────────────────────────────\n"
            "❯ Press up to edit queued messages\n"
        )
        assert self.detector.detect(output) == "idle"

    def test_queued_continuation_without_active_work_is_idle(self) -> None:
        output = (
            "  ❯ Continue working on your task. Your active Gobby step workflow is not complete.\n"
            "    Workflow: planner-steps. Current step: plan.\n"
            "❯ Press up to edit queued messages\n"
        )
        assert self.detector.detect(output) == "idle"


class TestShouldReprompt:
    """Tests for reprompt timing logic."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_first_idle_records_time_no_reprompt(self) -> None:
        """First idle detection should not trigger reprompt."""
        assert not self.detector.should_reprompt("run-1", 60, 3)
        state = self.detector.get_state("run-1")
        assert state.first_idle_at is not None

    def test_reprompt_after_timeout(self) -> None:
        """Should reprompt after idle timeout elapsed."""
        state = self.detector.get_state("run-1")
        state.first_idle_at = time.monotonic() - 120  # 2 minutes ago
        assert self.detector.should_reprompt("run-1", 60, 3)

    def test_no_reprompt_before_timeout(self) -> None:
        """Should not reprompt before timeout."""
        state = self.detector.get_state("run-1")
        state.first_idle_at = time.monotonic() - 10  # 10 seconds ago
        assert not self.detector.should_reprompt("run-1", 60, 3)

    def test_no_reprompt_after_max_attempts(self) -> None:
        """Should not reprompt after max attempts reached."""
        state = self.detector.get_state("run-1")
        state.first_idle_at = time.monotonic() - 120
        state.reprompt_count = 3
        assert not self.detector.should_reprompt("run-1", 60, 3)


class TestShouldFail:
    """Tests for failure detection."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_should_fail_at_max_attempts(self) -> None:
        state = self.detector.get_state("run-1")
        state.reprompt_count = 3
        assert self.detector.should_fail("run-1", 3)

    def test_should_not_fail_below_max(self) -> None:
        state = self.detector.get_state("run-1")
        state.reprompt_count = 2
        assert not self.detector.should_fail("run-1", 3)


class TestRecordReprompt:
    """Tests for reprompt recording."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_increments_count(self) -> None:
        self.detector.record_reprompt("run-1")
        state = self.detector.get_state("run-1")
        assert state.reprompt_count == 1
        assert state.last_reprompt_at is not None

    def test_resets_idle_timer(self) -> None:
        """Recording reprompt should reset the idle start time."""
        state = self.detector.get_state("run-1")
        state.first_idle_at = time.monotonic() - 300
        old_idle = state.first_idle_at
        self.detector.record_reprompt("run-1")
        assert state.first_idle_at > old_idle


class TestResetIdle:
    """Tests for idle state reset."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_clears_idle_start(self) -> None:
        state = self.detector.get_state("run-1")
        state.first_idle_at = time.monotonic()
        self.detector.reset_idle("run-1")
        assert state.first_idle_at is None

    def test_clears_reprompt_budget(self) -> None:
        """Activity reset should clear the accumulated reprompt budget."""
        state = self.detector.get_state("run-1")
        state.reprompt_count = 2
        state.last_reprompt_at = time.monotonic()
        state.first_idle_at = time.monotonic()
        self.detector.reset_idle("run-1")
        assert state.reprompt_count == 0
        assert state.last_reprompt_at is None


class TestClearState:
    """Tests for state cleanup."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_removes_state(self) -> None:
        self.detector.get_state("run-1")
        self.detector.clear_state("run-1")
        # Should create fresh state
        state = self.detector.get_state("run-1")
        assert state.first_idle_at is None
        assert state.reprompt_count == 0

    def test_clear_nonexistent_is_noop(self) -> None:
        self.detector.clear_state("no-such-run")
        assert "no-such-run" not in self.detector._states


class TestStatusBarFiltering:
    """Tests for idle detection through Claude Code status bar."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_idle_prompt_above_status_bar(self) -> None:
        """The real-world case: ❯ prompt is above the status bar."""
        output = (
            "⏺ All 34 tests pass.\n"
            "\n"
            "❯ \n"
            "────────────────────\n"
            "   Opus 4.6  34.2%  3hr 22m \n"
            "   ⎇ epic-9915  𖠰 epic-9915  (+25,-26) \n"
            "   /private/tmp/gobby-worktrees/gobby/epic-9915 \n"
            "  ⏵⏵ bypass permissions on (shift+tab to cycle)\n"
        )
        assert self.detector.detect(output) == "idle"

    def test_active_output_above_status_bar(self) -> None:
        """Agent is working — last content line is not a prompt."""
        output = (
            "⏺ Bash(uv run pytest tests/ -v)\n"
            "────────────────────\n"
            "   Opus 4.6  34.2%  3hr \n"
            "   ⎇ epic-9915\n"
            "   /private/tmp/gobby-worktrees/gobby/epic-9915\n"
            "  ⏵⏵ bypass permissions on\n"
        )
        assert self.detector.detect(output) == "active"

    def test_status_bar_only_is_active(self) -> None:
        """If only status bar lines are captured, treat as active (can't tell)."""
        output = (
            "   Opus 4.6  34.2%  3hr \n"
            "   ⎇ epic-9915\n"
            "   /private/tmp/worktrees/epic\n"
            "  ⏵⏵ bypass permissions on\n"
        )
        assert self.detector.detect(output) == "active"


class TestAgyStatusBarFiltering:
    """AGY pane captures from record 1.1.17: prompt `>` and `? for shortcuts`."""

    # Named TDD criteria: idle vs working without Claude footer regex.

    def setup_method(self) -> None:
        self.detector = IdleDetector(BundledDetectionRegistry(), "agy")

    def test_idle_prompt_above_status_bar(self) -> None:
        output = (
            "Ready.\n────────\n>\n────────\n? for shortcuts                  gemini-2.5-flash\n"
        )
        assert self.detector.detect(output) == "idle"

    def test_working_spinner_is_active(self) -> None:
        output = (
            "✶ Running run_command\n"
            "  ls -la\n"
            "────────\n"
            "? for shortcuts                  gemini-2.5-flash\n"
        )
        assert self.detector.detect(output) == "active"

    def test_claude_footer_regex_is_removed(self) -> None:
        manifest = self.detector._manifest()
        assert manifest is not None
        assert manifest.match_rule("status_bar", "   Opus 4.6  34.2%").match is None
        assert manifest.match_rule("status_bar", "bypass permissions on").match is None
        assert (
            manifest.match_rule(
                "status_bar",
                "? for shortcuts                  gemini-2.5-flash",
            ).match
            is not None
        )

    def test_interrupted_prompt_is_idle(self) -> None:
        output = "Interrupted · What should Antigravity CLI do instead?\n>\n"
        assert self.detector.detect(output) == "idle"


class TestStalledBuffer:
    """Tests for detecting stalled buffer (unsubmitted text at prompt)."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_prompt_with_unsubmitted_text(self) -> None:
        """Prompt char followed by text that was never submitted."""
        output = "❯ some text\n"
        assert self.detector.detect(output) == "idle"
        assert self.detector.has_unsubmitted_input(output) is True

    def test_shell_prompt_with_command(self) -> None:
        """Shell prompt with a command typed but not submitted."""
        output = "$ git status\n"
        assert self.detector.detect(output) == "idle"
        assert self.detector.has_unsubmitted_input(output) is True

    def test_greater_than_with_text(self) -> None:
        """Greater-than prompt with trailing text."""
        output = "> some input\n"
        assert self.detector.detect(output) == "idle"
        assert self.detector.has_unsubmitted_input(output) is True

    def test_active_output_unchanged(self) -> None:
        """Normal processing output should still be active."""
        output = "Processing...\n"
        assert self.detector.detect(output) == "active"
        assert self.detector.has_unsubmitted_input(output) is False

    def test_bare_prompt_still_idle(self) -> None:
        """Bare prompt without text should still match idle prompt patterns."""
        assert self.detector.detect("❯\n") == "idle"
        assert self.detector.detect("$\n") == "idle"
        assert self.detector.has_unsubmitted_input("❯\n") is False
        assert self.detector.has_unsubmitted_input("$\n") is False

    @pytest.mark.parametrize("prompt", ["❯", "$", ">"])
    def test_fingerprints_supported_prompt_forms(self, prompt: str) -> None:
        fingerprint = self.detector.unsubmitted_input_fingerprint(f"{prompt} draft text\n")

        assert fingerprint is not None

    def test_fingerprint_normalizes_whitespace(self) -> None:
        compact = self.detector.unsubmitted_input_fingerprint("❯ draft text\n")
        spaced = self.detector.unsubmitted_input_fingerprint("  ❯   draft\t text  \n")

        assert compact == spaced

    def test_fingerprint_changes_with_draft_text(self) -> None:
        first = self.detector.unsubmitted_input_fingerprint("❯ first draft\n")
        second = self.detector.unsubmitted_input_fingerprint("❯ second draft\n")

        assert first is not None
        assert second is not None
        assert first != second

    @pytest.mark.parametrize("prompt", ["❯", "$", ">"])
    def test_bare_prompt_has_no_fingerprint(self, prompt: str) -> None:
        assert self.detector.unsubmitted_input_fingerprint(f"{prompt}\n") is None

    @pytest.mark.parametrize(
        "output",
        [
            "❯ queued draft\n❯ Press up to edit queued messages\n",
            "❯ Continue working on your task.\n❯ Press up to edit queued messages\n",
        ],
        ids=["queued-message", "queued-continuation"],
    )
    def test_queued_input_has_no_fingerprint(self, output: str) -> None:
        assert self.detector.unsubmitted_input_fingerprint(output) is None


class TestStopHookBlocked:
    """Tests for detecting agents blocked by stop hooks."""

    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_stop_hook_error_detected_as_idle(self) -> None:
        """Agent tried to stop but hook blocked it — treat as idle."""
        output = (
            "⏺ Ran 1 stop hook (ctrl+o to expand)\n"
            "  ⎿  Stop hook error: [ghook --gobby-owned --cli=claude --type=stop]:\n"
            "  Rule enforced by Gobby: [tool-failure-recovery]\n"
            "────────────────────\n"
            "   Opus 4.6  46.5%  4hr \n"
            "  ⏵⏵ bypass permissions on\n"
        )
        assert self.detector.detect(output) == "idle"

    def test_rule_enforced_detected_as_idle(self) -> None:
        """Rule enforcement message without stop hook prefix."""
        output = (
            "Rule enforced by Gobby: [require-memory-review]\n"
            "❯ \n"
            "────────────────────\n"
            "   Opus 4.6  30%  2hr \n"
        )
        assert self.detector.detect(output) == "idle"

    def test_stop_hook_error_takes_priority_over_active(self) -> None:
        """Stop hook error should be detected even if last line looks active."""
        output = (
            "⏺ Bash(uv run ruff check src/)\n"
            "  ⎿  Error: Exit code 1\n"
            "⏺ Ran 1 stop hook (ctrl+o to expand)\n"
            "  ⎿  Stop hook error: [ghook --gobby-owned --cli=claude --type=stop]\n"
        )
        assert self.detector.detect(output) == "idle"


def _framed(*rows: str) -> str:
    rule = "─" * 20
    return "\n".join(("⏺ done", rule, *rows, rule, "   Fable 5.1  12%   ⎇ main")) + "\n"


class TestComposerRead:
    def setup_method(self) -> None:
        self.detector = make_detector()

    def test_empty_frame(self) -> None:
        read = self.detector.composer_read(_framed("❯\xa0"))
        assert (read.state, read.line) == ("empty", None)

    def test_single_line_draft_carries_its_text(self) -> None:
        read = self.detector.composer_read(_framed("❯ hello draft"))
        assert (read.state, read.line) == ("draft", "hello draft")

    def test_multi_line_draft_reads_the_whole_composer(self) -> None:
        read = self.detector.composer_read(_framed("❯ first line", "  second line"))
        assert (read.state, read.line) == ("draft", "first line\nsecond line")

    def test_goal_footer_under_an_empty_frame_reads_empty(self) -> None:
        rule = "─" * 20
        output = (
            "\n".join(["⏺ done", rule, "❯\xa0", rule, "  /goal active · 2% until auto-compact"])
            + "\n"
        )

        read = self.detector.composer_read(output)

        assert (read.state, read.line) == ("empty", None)
        assert self.detector.detect(output) == "idle"

    def test_no_frame_is_unknown(self) -> None:
        assert self.detector.composer_read("❯ \n   Fable 5.1  12%\n").state == "unknown"
        assert self.detector.composer_read(None).state == "unknown"

    def test_droid_box_frame(self) -> None:
        droid = IdleDetector(BundledDetectionRegistry(), "droid")
        box = "╭──────────╮\n│ >        │\n╰──────────╯\n[⏱ 7m] MCP ✓"
        assert droid.composer_read(box).state == "empty"
        drafted = "╭──────────╮\n│ > fix it │\n╰──────────╯\n[⏱ 7m] MCP ✓"
        assert droid.composer_read(drafted) == ComposerRead("draft", "fix it")
        # Droid draws its steer/queue hint inside the box while a turn runs.
        busy = "╭──────────────────────────────────╮\n│ > Enter to steer · Ctrl+Enter to queue │\n╰──────────────────────────────────╯"
        assert droid.composer_read(busy).state == "unknown"
        assert droid.detect(busy) == "active"

    def test_faint_claude_suggestion_reads_empty(self) -> None:
        suggestion = "\x1b[39m❯\xa0\x1b[2mrun\x1b[0m \x1b[2mlightspeed and report\x1b[0m"
        assert self.detector.composer_read(_framed(suggestion)) == ComposerRead("empty")

    def test_ghostty_faint_suggestion_reads_empty(self) -> None:
        # Shape emitted by recent_unwrapped_ansi for an SGR 2 suggestion.
        suggestion = "❯\xa0\x1b[0m\x1b[2mrun\x1b[0m \x1b[0m\x1b[2mlightspeed and report\x1b[0m"
        assert self.detector.composer_read(_framed(suggestion)) == ComposerRead("empty")

    def test_ghostty_single_span_suggestion_reads_empty(self) -> None:
        suggestion = "❯\xa0\x1b[0m\x1b[2mcheck the lane status\x1b[0m"
        assert self.detector.composer_read(_framed(suggestion)) == ComposerRead("empty")

    def test_styled_typed_claude_draft_keeps_its_text(self) -> None:
        typed = "\x1b[39m❯\xa0hello draft text"
        assert self.detector.composer_read(_framed(typed)) == ComposerRead(
            "draft", "hello draft text"
        )

    def test_typed_prefix_before_a_faint_completion_reads_as_the_typed_draft(self) -> None:
        mixed = "\x1b[39m❯\xa0run the\x1b[2m tests again\x1b[0m"
        assert self.detector.composer_read(_framed(mixed)) == ComposerRead("draft", "run the")

    def test_droid_placeholder_under_its_cursor_cell_reads_empty(self) -> None:
        droid = IdleDetector(BundledDetectionRegistry(), "droid")
        border = "\x1b[38;2;135;135;135m"
        placeholder = (
            f"│\x1b[39m \x1b[38;2;215;95;0m> \x1b[7m\x1b[39mT\x1b[0;2m"
            f'ry "Search the documentation for this library"\x1b[0m   {border}│'
        )
        box = f"{border}╭────────────╮\n{placeholder}\n{border}╰────────────╯\x1b[0m\n"
        assert droid.composer_read(box) == ComposerRead("empty")

    @pytest.mark.parametrize(
        ("row", "text"),
        [
            (
                "│\x1b[39m \x1b[38;2;215;95;0m> \x1b[39mtyped droid draft\x1b[7m \x1b[0m │",
                "typed droid draft",
            ),
            ("│ > a\x1b[7mb\x1b[0m │", "ab"),
        ],
        ids=["cursor-after-text", "cursor-on-typed-character"],
    )
    def test_droid_typed_draft_survives_its_cursor_cell(self, row: str, text: str) -> None:
        droid = IdleDetector(BundledDetectionRegistry(), "droid")
        box = f"╭────────────╮\n{row}\n╰────────────╯\n"
        assert droid.composer_read(box) == ComposerRead("draft", text)

    @pytest.mark.parametrize(
        "colour",
        ["\x1b[38;2;2;2;2m", "\x1b[48;5;2m", "\x1b[38:2::2:2:2m"],
        ids=["truecolour-semicolons", "indexed-background", "truecolour-colons"],
    )
    def test_colour_arguments_equal_to_two_are_not_faint(self, colour: str) -> None:
        drafted = _framed(f"❯ {colour}fix it\x1b[0m")
        assert self.detector.composer_read(drafted) == ComposerRead("draft", "fix it")

    def test_framed_prompt_is_idle_under_an_unrecognised_status_bar(self) -> None:
        assert self.detector.detect(_framed("❯\xa0")) == "idle"
        assert self.detector.detect(_framed("❯ typed but unsent")) == "idle"

    def test_codex_bare_prompt_uses_faint_placeholder_and_preserves_draft(self) -> None:
        codex = IdleDetector(BundledDetectionRegistry(), "codex")
        footer = "  GPT-6-Sol xhigh · ~/Projects/gobby · 0.5.0\n  ← for agents · ? for shortcuts"
        placeholder = "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
        assert codex.composer_read(f"done\n{placeholder}\n\n{footer}") == ComposerRead("empty")
        assert codex.composer_read(f"done\n› drafted command\n\n{footer}") == ComposerRead(
            "draft", "drafted command"
        )
        assert codex.composer_read(f"› old prompt\nWorking...\n\n{footer}").state == "unknown"

    @pytest.mark.parametrize(
        "footer",
        [
            "? for shortcuts",
            "← for agents · ? for shortcuts",
            "? for shortcuts                                     ⚠ 2 warnings · f2 to view",
        ],
        ids=["bare", "agents", "warnings"],
    )
    def test_codex_ansi_pane_reads_empty_placeholder_and_typed_draft(self, footer: str) -> None:
        """ANSI shaped like a live Codex pane: blended-colour footer, faint placeholder (#23102)."""
        codex = IdleDetector(BundledDetectionRegistry(), "codex")
        secondary = "\x1b[38;2;150;150;150m"
        tail = (
            f"\n\n  {secondary}GPT-6.1-Sol xhigh · ~/Projects/gobby · 0.5.0\x1b[0m"
            f"\n  {secondary}{footer}\x1b[0m"
        )
        placeholder = "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
        assert codex.composer_read(f"done\n{placeholder}{tail}") == ComposerRead("empty")
        assert codex.composer_read(f"done\n\x1b[1m›\x1b[0m half-typed reply{tail}") == (
            ComposerRead("draft", "half-typed reply")
        )

    def test_codex_narrow_pane_reads_abbreviated_warnings_footer(self) -> None:
        """A 36-column Codex pane cuts its model row and abbreviates the warnings footer."""
        codex = IdleDetector(BundledDetectionRegistry(), "codex")
        secondary = "\x1b[38;2;150;150;150m"
        tail = (
            f"\n\n  {secondary}GPT-6.1-Sol medium · lane-2-23626 ·…\x1b[0m"
            f"\n  {secondary}? for shortcuts            ⚠ 1 · f2\x1b[0m"
        )
        placeholder = "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
        assert codex.composer_read(f"done\n{placeholder}{tail}") == ComposerRead("empty")
        assert codex.composer_read(f"done\n\x1b[1m›\x1b[0m half-typed reply{tail}") == (
            ComposerRead("draft", "half-typed reply")
        )

    @pytest.mark.parametrize(
        "status",
        [
            (
                "GPT-6.2-Sol medium · 0.9.0 · Context 63% used · 475K window ·",
                "weekly 97% left",
            ),
            (
                "GPT-6.2-Sol medium · 0.9.0 · Context 63% used · 475K window ·",
                "weekly 97% left · Main [default]",
            ),
            (
                "GPT-6.2-Sol medium · 0.9.0 · Context 0% used · weekly 97% left ·",
                "Main [default]",
            ),
        ],
        ids=["second-row-without-separator", "second-row-with-separator", "after-compaction"],
    )
    def test_codex_wrapped_status_area_stays_out_of_the_composer(
        self, status: tuple[str, str]
    ) -> None:
        """A half-width Codex pane wraps its status row onto two rows (#26117)."""
        codex = IdleDetector(BundledDetectionRegistry(), "codex")
        secondary = "\x1b[38;2;150;150;150m"
        tail = "".join(f"\n  {secondary}{row}\x1b[0m" for row in status)
        tail = f"\n{tail}\n  {secondary}← for agents · ? for shortcuts\x1b[0m"
        placeholder = "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"
        head = "  Worked for 13s • 2:40 AM\n\n\n"
        assert codex.composer_read(f"{head}{placeholder}{tail}") == ComposerRead("empty")
        assert codex.composer_read(f"{placeholder}{tail}") == ComposerRead("empty")
        assert codex.composer_read(f"{head}\x1b[1m›\x1b[0m half-typed reply{tail}") == (
            ComposerRead("draft", "half-typed reply")
        )
        wrapped = "\x1b[1m›\x1b[0m fix the failing test in the\n  matcher module"
        assert codex.composer_read(f"{head}{wrapped}{tail}") == (
            ComposerRead("draft", "fix the failing test in the\nmatcher module")
        )
        assert codex.composer_read(f"› old prompt\nWorking...{tail}").state == "unknown"

    @pytest.mark.parametrize(
        "pane",
        [
            "done\n› \n\n  remaining draft\n  gpt-5 · ~/repo\n? for shortcuts",
            "done\n\x1b[1m›\x1b[0m \n\n  second paragraph\n  gpt-5 · ~/repo\n? for shortcuts",
        ],
        ids=["plain", "ansi-prompt"],
    )
    def test_codex_indented_draft_row_above_a_one_row_status_is_a_draft(self, pane: str) -> None:
        """A non-model indented row above the status row is draft text, never status."""
        registry = BundledDetectionRegistry()
        codex = IdleDetector(registry, "codex")
        manifest = registry.for_provider("codex")
        assert manifest is not None

        assert codex.composer_read(pane) == ComposerRead("draft")
        # The empty prompt row also satisfies composer_empty; the reader checks the draft first.
        assert manifest.match_rule("composer_draft", composer_text(pane)).match is not None

    def test_codex_active_turn_marker_remains_visible(self) -> None:
        codex = IdleDetector(BundledDetectionRegistry(), "codex")
        footer = "  GPT-6-Sol xhigh · ~/Projects/gobby · 0.5.0\n  ← for agents · ? for shortcuts"
        active = f"• Working (4m 58s • esc to interrupt)\n› \n\n{footer}"
        assert codex.composer_read(active).state == "empty"
        assert codex.has_turn_in_flight(active)


class TestComposerText:
    _CODEX_PLACEHOLDER = "\x1b[1m›\x1b[0m \x1b[2mAsk Codex to do anything\x1b[0m"

    def test_faint_text_is_blanked_in_place(self) -> None:
        assert composer_text(self._CODEX_PLACEHOLDER) == "› " + " " * len(
            "Ask Codex to do anything"
        )

    def test_plain_text_keeps_faint_text(self) -> None:
        assert plain_text(self._CODEX_PLACEHOLDER) == "› Ask Codex to do anything"

    def test_normal_intensity_ends_faint_text(self) -> None:
        assert composer_text("\x1b[2mdim\x1b[22mlit") == "   lit"

    def test_faint_state_carries_across_lines(self) -> None:
        assert composer_text("\x1b[2mone\ntwo\x1b[0m three") == "   \n    three"

    def test_osc_title_is_dropped(self) -> None:
        assert composer_text("\x1b]0;title\x07❯ draft") == "❯ draft"

    def test_snapshot_without_escapes_is_unchanged(self) -> None:
        assert composer_text("❯ plain draft\n") == "❯ plain draft\n"
