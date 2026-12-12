"""Python verifies the Argon2id hash the native daemon mints.

The golden is written once by the gdaemon password tests
(``crates/gdaemon/src/auth_family/tests/password.rs``) with Python's parameters and a
fixed salt. These tests pin that ``verify_password_hash``
(``src/gobby/identity.py:94-123``) accepts it, so a hash either side mints verifies on the
other.
"""

from __future__ import annotations

import json
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path

import pytest

from gobby.identity import validate_password_hash, verify_password_hash

pytestmark = pytest.mark.unit

GOLDEN_PATH = (
    Path(__file__).resolve().parents[2] / "crates/gdaemon/tests/fixtures/argon2/native_hash.json"
)


@dataclass(frozen=True)
class NativeGolden:
    password: str
    stored_hash: str


def _load_golden() -> NativeGolden:
    assert GOLDEN_PATH.is_file(), (
        f"{GOLDEN_PATH} is missing: the gdaemon password tests write it once the native "
        "verifier accepts it"
    )
    document: object = json.loads(GOLDEN_PATH.read_text(encoding="utf-8"))
    assert isinstance(document, dict)
    password = document.get("password")
    stored_hash = document.get("hash")
    assert isinstance(password, str)
    assert isinstance(stored_hash, str)
    return NativeGolden(password=password, stored_hash=stored_hash)


def _replace_digest(stored_hash: str, digest: str) -> str:
    return "$".join([*stored_hash.split("$")[:5], digest])


def test_python_accepts_native_hash() -> None:
    golden = _load_golden()

    assert verify_password_hash(golden.password, golden.stored_hash) is True
    # The write side (identity.py:57-71) accepts it unchanged too.
    assert validate_password_hash(golden.stored_hash) == golden.stored_hash


def test_python_rejects_wrong_password() -> None:
    golden = _load_golden()

    assert verify_password_hash(golden.password + "x", golden.stored_hash) is False
    assert verify_password_hash(golden.password.upper(), golden.stored_hash) is False
    assert verify_password_hash("", golden.stored_hash) is False


MALFORMATIONS: dict[str, Callable[[str], str]] = {
    "argon2i_variant": lambda stored: stored.replace("$argon2id$", "$argon2i$", 1),
    "other_time_cost": lambda stored: stored.replace("t=3", "t=2", 1),
    "truncated_digest": lambda stored: _replace_digest(stored, stored.split("$")[5][:-1]),
    "urlsafe_digest": lambda stored: _replace_digest(
        stored, stored.split("$")[5].replace("+", "-").replace("/", "_") + "-"
    ),
    "extra_part": lambda stored: stored + "$",
    "leading_space": lambda stored: " " + stored,
}


@pytest.mark.parametrize("malformation", sorted(MALFORMATIONS))
def test_python_rejects_malformed(malformation: str) -> None:
    golden = _load_golden()
    malformed = MALFORMATIONS[malformation](golden.stored_hash)

    assert malformed != golden.stored_hash
    assert verify_password_hash(golden.password, malformed) is False
