"""The corpus README names every pilot family, recipe, seed kind, group and normalizer.

Each list is read from the module or data file the loader accepts, never typed out here. The
README must write each name as an exact code span (a backticked token), so prose that happens to
contain a word such as ``project`` does not satisfy the test. The send inventory and the family
policy directory are named by their constants in ``pilot_policy``, and the record command for a
family is the recorder's own ``--family`` invocation (plan 7.1, commit 12; ruling D4).
"""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

import pytest

from tests.contracts import pilot_policy, recorder_v3_credentials, recorder_v3_seeds
from tests.contracts.normalizers_v3 import FIELD_NORMALIZERS, PATTERN, UNORDERED
from tests.contracts.v3_pins.landed import LANDED

pytestmark = pytest.mark.unit

CONTRACTS = Path(__file__).resolve().parent
V3_DIR = CONTRACTS / "v3"
README = V3_DIR / "README.md"
INVALID_PREFIX = "invalid:"
RECORD_COMMAND = "python -m tests.contracts.recorder_v3 --family {family}"
RERECORDING_STEPS = ("--reverse", "--pins", "diff -r")
OWN_DAEMON_RULE = '"daemon": "own"'
GROUP_KEY = '"group": "'


def _manifest() -> dict[str, Any]:
    manifest: dict[str, Any] = json.loads((V3_DIR / "manifest.json").read_text(encoding="utf-8"))
    return manifest


def _readme() -> str:
    return README.read_text(encoding="utf-8")


def _spans(text: str) -> set[str]:
    """Every exact code span of the README, without its backticks."""
    return set(re.findall(r"`([^`\n]+)`", text))


def _command_lines(text: str, command: str) -> bool:
    """Whether the README writes the command whole, so ``closure`` never matches ``closure_x``."""
    return re.search(rf"(?<![\w-]){re.escape(command)}(?![\w-])", text) is not None


def pilot_families() -> list[str]:
    """Manifest families that no landed case file belongs to, in manifest order."""
    landed = {json.loads((V3_DIR / name).read_text(encoding="utf-8"))["family"] for name in LANDED}
    return [family for family in _manifest()["families"] if family not in landed]


def recipe_kinds() -> list[str]:
    return sorted(
        recorder_v3_credentials.BARE_CREDENTIALS | recorder_v3_credentials.CREDENTIAL_KINDS
    )


def invalid_forms() -> list[str]:
    """Bare form names from every invalid-form list, whichever spelling the list uses."""
    forms = set(recorder_v3_credentials.INVALID_FORMS)
    forms |= {form.removeprefix(INVALID_PREFIX) for form in pilot_policy.INVALID_GRANT_FORMS}
    return sorted(forms)


def manifest_groups() -> list[str]:
    """Every daemon group name the manifest declares, under any family."""
    groups = _manifest()["groups"]
    return sorted({name for family_groups in groups.values() for name in family_groups})


def normalizer_names() -> list[str]:
    return sorted(FIELD_NORMALIZERS | {UNORDERED, PATTERN})


def test_readme_names_every_pilot_family() -> None:
    spans = _spans(_readme())
    families = pilot_families()
    assert families, "the manifest yields no pilot family to check"
    missing = [family for family in families if family not in spans]
    assert not missing, f"the corpus README does not name these pilot families: {missing}"


def test_readme_names_every_recipe_kind_and_form() -> None:
    spans = _spans(_readme())
    missing = [kind for kind in recipe_kinds() if kind not in spans]
    missing += [
        form
        for form in invalid_forms()
        if form not in spans and f"{INVALID_PREFIX}{form}" not in spans
    ]
    assert not missing, f"the corpus README does not name these recipe kinds or forms: {missing}"


def test_readme_names_every_seed_kind() -> None:
    spans = _spans(_readme())
    kinds = sorted(recorder_v3_seeds.SEED_KINDS)
    missing = [kind for kind in kinds if kind not in spans]
    assert not missing, f"the corpus README does not name these seed kinds: {missing}"


def test_readme_names_every_group_and_own_daemon_rule() -> None:
    text = _readme()
    spans = _spans(text)
    groups = manifest_groups()
    assert groups, "the manifest declares no daemon group to check"
    missing = [group for group in groups if group not in spans]
    assert not missing, f"the corpus README does not name these daemon groups: {missing}"
    assert OWN_DAEMON_RULE in text, f"the corpus README does not state the {OWN_DAEMON_RULE} rule"
    assert GROUP_KEY in text, 'the corpus README does not state the "group": "<name>" rule'


def test_readme_names_every_pilot_normalizer() -> None:
    spans = _spans(_readme())
    missing = [name for name in normalizer_names() if name not in spans]
    assert not missing, f"the corpus README does not name these normalizers: {missing}"


def test_readme_names_send_policy_and_inventory_file() -> None:
    text = _readme()
    spans = _spans(text)
    assert "send policy" in text.lower(), "the corpus README does not describe the send policy"
    inventory = pilot_policy.POLICY_PATH.name
    assert inventory in spans, f"the corpus README does not name the inventory file {inventory}"
    directory = pilot_policy.FAMILY_POLICY_DIR.name
    assert any(directory in span for span in spans), (
        f"the corpus README does not name the family policy directory {directory}"
    )


def test_readme_gives_record_command_per_family_and_rerecording_steps() -> None:
    text = _readme()
    families = pilot_families()
    missing = [
        family
        for family in families
        if not _command_lines(text, RECORD_COMMAND.format(family=family))
    ]
    assert not missing, f"the corpus README gives no record command for these families: {missing}"
    absent = [step for step in RERECORDING_STEPS if step not in text]
    assert not absent, f"the corpus README does not give these re-recording steps: {absent}"
