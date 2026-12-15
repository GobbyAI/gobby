import re
from typing import cast

import pytest

from gobby.workflows.assistant_response_matching import (
    ASSISTANT_RESPONSE_CONTRASTIVE_PATTERNS,
    first_response_match,
)
from tests.contracts.prepared_regex_work import (
    FrozenRegex,
    comparison_rows,
    frozen_inventory_issues,
)
from tests.contracts.regex_audit_tool import FoundRegex


def test_frozen_inventory_matches_classifier() -> None:
    issues = frozen_inventory_issues()

    assert not issues, "\n".join(issues)


def test_changed_allowlist_member_is_not_matched() -> None:
    text = "not syn, but synq"
    member = next(
        pattern
        for pattern in ASSISTANT_RESPONSE_CONTRASTIVE_PATTERNS
        if re.search(pattern, text, re.IGNORECASE)
    )
    equivalent = member + "(?:)"
    assert equivalent not in ASSISTANT_RESPONSE_CONTRASTIVE_PATTERNS
    member_match = re.search(member, text, re.IGNORECASE)
    equivalent_match = re.search(equivalent, text, re.IGNORECASE)
    assert member_match is not None
    assert equivalent_match is not None
    assert equivalent_match.span() == member_match.span()
    assert first_response_match(text, [member], regex=True) == member_match.group()
    assert first_response_match(text, [equivalent], regex=True) is None


def test_wrong_compiling_rewrite_preserves_original_expectation() -> None:
    original = FrozenRegex("synthetic.yaml", "condition", "alpha", "BOOL", "rewrite")
    replacement = FoundRegex("synthetic.yaml", "condition", "zzz", "BOOL", "key")

    (row,) = comparison_rows([replacement], [original], {"alpha"})
    probes = cast(list[str], row["probes"])
    expected = cast(list[bool], row["expected"])
    text = cast(str, row["text"])
    compiled = re.compile(text)

    assert text == "zzz"
    assert expected[probes.index("alpha")] is True
    assert compiled.search("alpha") is None


@pytest.mark.parametrize("separator", ["\x1c", "\x1d", "\x1e", "\x1f"])
def test_information_separators_are_python_whitespace(separator: str) -> None:
    """Rust's engines refuse these; the Rust half is in crates/gworkflows/tests/prepared_regex.rs."""
    assert re.search(r"q\s", f"q{separator}") is not None
    assert re.search(r"q(?=\s)", f"q{separator}") is not None
