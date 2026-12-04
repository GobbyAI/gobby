"""ChatConfig.default_mode refusals render their choices in a stable order."""

from __future__ import annotations

import pytest
from pydantic import ValidationError

from gobby.config.features import ChatConfig

pytestmark = pytest.mark.unit


def test_default_mode_error_lists_sorted_choices() -> None:
    # A set repr would change order with PYTHONHASHSEED; the native port matches this text.
    with pytest.raises(ValidationError) as caught:
        ChatConfig.model_validate({"default_mode": "x"})
    assert [error["msg"] for error in caught.value.errors()] == [
        "Value error, default_mode must be one of "
        "['accept_edits', 'bypass', 'normal', 'plan'], got 'x'"
    ]
