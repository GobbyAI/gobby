"""Fixture-driven tests for compiled detection manifests."""

from __future__ import annotations

from pathlib import Path

import pytest

from gobby.agents.detection import matcher
from gobby.agents.detection.matcher import CompiledManifest, compile_manifest

pytestmark = pytest.mark.unit

FIXTURES = Path(__file__).parents[1] / "fixtures"


def test_priority_and_regions() -> None:
    content = (FIXTURES / "detection_manifest.toml").read_text(encoding="utf-8")
    pane = (FIXTURES / "pane_approval.txt").read_text(encoding="utf-8")
    compiled = compile_manifest(content)

    prompt_box = compiled.match(pane)
    assert prompt_box.match is not None
    assert prompt_box.match.rule_id == "trust_prompt"
    assert prompt_box.match.state == "blocked"

    without_box = compiled.match(pane.split("╭", maxsplit=1)[0])
    assert without_box.match is not None
    assert without_box.match.rule_id == "approval_prompt"

    excluded = compiled.match(
        "historical approval marker\nDo you want to proceed?\n❯ 1. Yes\nesc to interrupt\n"
    )
    assert excluded.match is not None
    assert excluded.match.rule_id == "historical_stall"


def test_latest_open_prompt_box_does_not_reuse_completed_box() -> None:
    content = (FIXTURES / "detection_manifest.toml").read_text(encoding="utf-8")
    pane = "\n".join(
        (
            "╭ completed",
            "│ Do you trust the files in this folder?",
            "│ 1. Trust Folder",
            "╰",
            "╭ current",
        )
    )

    evaluation = compile_manifest(content).match(pane)

    assert evaluation.match is None


def test_compile_cache_uses_content_fingerprint() -> None:
    content = (FIXTURES / "detection_manifest.toml").read_text(encoding="utf-8")

    first = compile_manifest(content)
    cached = compile_manifest(content)
    edited = compile_manifest(content.replace("priority = 900", "priority = 901"))

    assert cached is first
    assert edited is not first
    assert edited.fingerprint != first.fingerprint
    assert edited.manifest.version == first.manifest.version


def test_compile_manifest_passes_string_directly_to_compiler(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    content = (FIXTURES / "detection_manifest.toml").read_text(encoding="utf-8")
    original_compile = matcher._compile_fingerprint
    compiled_contents: list[str] = []

    def capture_content(fingerprint: str, text: str) -> CompiledManifest:
        compiled_contents.append(text)
        return original_compile(fingerprint, text)

    monkeypatch.setattr(matcher, "_compile_fingerprint", capture_content)

    matcher.compile_manifest(content)

    assert compiled_contents[0] is content


def test_invalid_pattern_flags_rule_and_falls_through() -> None:
    content = """
id = "claude"
version = "1"
engine = 1

[[rules]]
id = "broken"
state = "working"
priority = 100
region = "whole_recent"
line_regex = ["("]

[[rules]]
id = "fallback"
state = "idle"
priority = 1
region = "whole_recent"
contains = ["ready"]
"""

    compiled = compile_manifest(content)
    evaluation = compiled.match("ready")

    assert [issue.code for issue in compiled.issues] == ["invalid_pattern"]
    assert evaluation.match is not None
    assert evaluation.match.rule_id == "fallback"


def test_pattern_timeout_flags_rule_and_falls_through() -> None:
    content = """
id = "claude"
version = "1"
engine = 1

[[rules]]
id = "pathological"
state = "working"
priority = 100
region = "whole_recent"
line_regex = ["(a+)+$"]

[[rules]]
id = "fallback"
state = "idle"
priority = 1
region = "whole_recent"
contains = ["ready"]
"""

    evaluation = compile_manifest(content).match("a" * 100_000 + "! ready")

    assert evaluation.match is not None
    assert evaluation.match.rule_id == "fallback"
    assert [issue.code for issue in evaluation.issues] == ["pattern_timeout"]


_CLAUDE_FRAME = "\n".join(
    (
        "⏺ done",
        "> quoted line above the frame",
        "────────────────────",
        "❯ hello draft",
        "────────────────────",
        "   Fable 5.1  12%   ⎇ main",
    )
)


def test_composer_region_prefers_bottom_frame() -> None:
    assert matcher.composer_region(_CLAUDE_FRAME) == "❯ hello draft"


def test_composer_region_reads_a_frame_whose_top_rule_carries_a_name() -> None:
    """The regression that stranded two live pull prompts (gobby#22550).

    Claude Code draws the terminal's name into the composer's top rule. A rule the
    frame finder does not recognise leaves no region at all, so every probe reads
    ``unknown`` -- no draft is ever seen and no Enter is ever verified.
    """
    named = _CLAUDE_FRAME.replace(
        "────────────────────\n❯ hello draft",
        "──────────── epic-22508-feedback-triage ─\n❯ hello draft",
    )

    assert matcher.composer_region(named) == "❯ hello draft"


def test_composer_region_falls_back_to_the_last_prompt_box() -> None:
    pane = "╭──────╮\n│ >    │\n╰──────╯\n[⏱ 7m] MCP ✓"
    assert matcher.composer_region(pane) == "╭──────╮\n│ >    │\n╰──────╯"


def test_composer_region_is_empty_without_a_complete_frame() -> None:
    assert matcher.composer_region("❯ \n────────────────────\n status") == ""
    assert matcher.composer_region("") == ""


def test_codex_bare_composer_requires_current_footer() -> None:
    footer = "  GPT-6-Sol xhigh · ~/Projects/gobby · 0.5.0\n  ← for agents · ? for shortcuts"
    assert matcher.composer_region(f"done\n› \n\n{footer}") == "› "
    assert matcher.composer_region(f"done\n› draft\n\n{footer}") == "› draft"
    assert matcher.composer_region(f"› old prompt\nWorking...\n\n{footer}") == ""
    assert matcher.composer_region(f"{_CLAUDE_FRAME}\n› \n\n{footer}") == "› "


def test_codex_bare_composer_excludes_a_wrapped_status_area() -> None:
    """Codex wraps a long status row in a narrow pane; no status row joins the region (#26117)."""
    status = (
        "  GPT-6.2-Sol medium · 0.9.0 · Context 63% used · 475K window ·\n"
        "  weekly 97% left · Main [default]\n"
        "  ← for agents · ? for shortcuts"
    )
    assert matcher.composer_region(f"done\n› \n\n{status}") == "› "
    assert matcher.composer_region(f"done\n› draft\n  wrapped\n\n{status}") == (
        "› draft\n  wrapped"
    )
    assert matcher.composer_region(f"› old prompt\nWorking...\n\n{status}") == ""
    no_model = "  weekly 97% left\n  Main [default]\n  ? for shortcuts"
    assert matcher.composer_region(f"done\n› \n\n{no_model}") == ""


def test_codex_bare_composer_keeps_indented_draft_rows_above_the_status_area() -> None:
    """Only the model row and the wrapped status rows above it are status; the rest is draft."""
    footer = "  gpt-5 · ~/repo\n? for shortcuts"
    assert matcher.composer_region(f"done\n› \n\n  remaining draft\n{footer}") == (
        "› \n\n  remaining draft"
    )
    assert matcher.composer_region(f"done\n› fix it\n\n  and this too\n{footer}") == (
        "› fix it\n\n  and this too"
    )
    wrapped = (
        "  GPT-6.2-Sol medium · 0.9.0 · Context 63% used · 475K window ·\n"
        "  weekly 97% left\n"
        "  ← for agents · ? for shortcuts"
    )
    assert matcher.composer_region(f"done\n› \n\n  remaining draft\n\n{wrapped}") == (
        "› \n\n  remaining draft"
    )


def test_codex_bare_composer_without_a_blank_row_keeps_one_status_row() -> None:
    footer = "  gpt-5 · ~/repo\n? for shortcuts"
    assert matcher.composer_region(f"› fix the\n  failing test\n{footer}") == (
        "› fix the\n  failing test"
    )


@pytest.mark.parametrize(
    "footer_line",
    [
        "  ? for shortcuts",
        "  ? for shortcuts                                     ⚠ 2 warnings · f2 to view",
        "  ? for shortcuts                                      ⚠ 1 warning · f2 to view",
        "  ← for agents · ? for shortcuts        ⚠ 3 warnings · f2 to view",
    ],
    ids=["bare", "warnings", "one-warning", "agents-and-warnings"],
)
def test_codex_bare_composer_reads_current_footer_variants(footer_line: str) -> None:
    """Live Codex footers from the #23102 audit; the strict form stranded every seat."""
    model = "  GPT-6.1-Sol xhigh · ~/Projects/gobby · 0.5.0 · Context 25% used · 258K window"
    assert matcher.composer_region(f"done\n› \n\n{model}\n{footer_line}") == "› "


@pytest.mark.parametrize(
    "footer_line",
    [
        "  ? for shortcuts                  gemini-2.5-flash",
        "  ? for shortcuts   esc to interrupt",
        "  ? for shortcuts · ⚠ 2 warnings · f2 to view",
    ],
    ids=["agy-model-suffix", "unknown-status", "unspaced-warnings"],
)
def test_codex_bare_composer_rejects_other_footers(footer_line: str) -> None:
    model = "  GPT-6.1-Sol xhigh · ~/Projects/gobby · 0.5.0"
    assert matcher.composer_region(f"done\n› \n\n{model}\n{footer_line}") == ""
