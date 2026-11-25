"""The checkout request placeholder: a case sends its seeded checkout's absolute root.

A checkout root lies under the run root, so it differs in every run and cannot be written into a
template. A template names it as ``CHECKOUT_PLACEHOLDER``; the send resolves it from what the
case's seeds produced, and the written case keeps the placeholder.
"""

from __future__ import annotations

from pathlib import Path

from tests.contracts import recorder_v3_seeds
from tests.contracts.recorder_v3_seeds import CHECKOUT_PLACEHOLDER, SeededCase, SeedError

CASE = "projects_placeholder_probe"


def test_checkout_placeholder_resolves_to_the_seeded_checkout(tmp_path: Path) -> None:
    checkout = tmp_path / "projects" / CASE
    seeded = SeededCase(project_id="p", checkout=checkout)
    body = {"root_path": CHECKOUT_PLACEHOLDER, "nested": [f"{CHECKOUT_PLACEHOLDER}/sub"]}
    resolved = recorder_v3_seeds.resolve_placeholders(body, seeded=seeded, case_name=CASE)
    assert resolved == {"root_path": str(checkout), "nested": [f"{checkout}/sub"]}, (
        f"the checkout placeholder resolves to {resolved}"
    )


def test_checkout_placeholder_without_a_seeded_checkout_is_refused() -> None:
    refusal: str | None = None
    try:
        recorder_v3_seeds.resolve_placeholders(
            {"root_path": CHECKOUT_PLACEHOLDER}, seeded=SeededCase(), case_name=CASE
        )
    except SeedError as error:
        refusal = str(error)
    assert refusal is not None and CASE in refusal, (
        f"a checkout placeholder with no seeded checkout is refused with {refusal!r}"
    )
