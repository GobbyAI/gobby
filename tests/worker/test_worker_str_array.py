"""The string-array spec: a JSON array of strings decodes to a tuple of strings."""

from __future__ import annotations

import pytest

from gobby.worker.decode import DecodeError, StrArray

pytestmark = pytest.mark.unit


def test_str_array_decodes_a_list_of_strings_to_a_tuple() -> None:
    decoded = StrArray().decode(["run-a", "run-b"])

    assert decoded == ("run-a", "run-b")
    assert StrArray().decode([]) == ()


@pytest.mark.parametrize("value", [[1], ["run-a", None], ["run-a", ["run-b"]], [True]])
def test_str_array_refuses_a_non_string_item(value: list[object]) -> None:
    with pytest.raises(DecodeError):
        StrArray().decode(value)


@pytest.mark.parametrize("value", ["run-a", None, {"run-a": 1}, ("run-a",), 3])
def test_str_array_refuses_a_non_list(value: object) -> None:
    with pytest.raises(DecodeError):
        StrArray().decode(value)
