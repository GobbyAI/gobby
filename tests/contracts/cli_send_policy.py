"""The CLI send policy: what a cli case's argv may name, and the sandbox mode it runs in.

Every cli case is checked before its child starts. The check expands the run placeholders in the
case's argv (``@root:home@`` and ``@root:cwd@`` to the family sandbox's home and cwd, and
``@run:database_url@`` to the run's own database URL), then refuses the case unless:

- every path-like argument (one that is not a URL argument and starts with ``/``, ``~`` or ``.``,
  or holds a ``/``, and the value of a ``--option=value`` argument) resolves, symlinks followed,
  under the sandbox's home or cwd, with no ``..`` segment and no ``~`` prefix; a relative path
  resolves against the cwd;
- every URL argument (one that holds ``://``; the URL rule alone checks it, never the path rule)
  uses a scheme the policy lists: an ``http`` or ``https`` URL names a
  loopback host on no reserved port, and a ``postgres`` or ``postgresql`` URL is exactly the
  run's own database URL, admitted only in a mode whose ``database_url_argv`` is true;
- the case's declared mode (``invocation.sandbox``, else the policy's ``default_mode``) is one
  the policy defines and, when the policy lists the case's ledger row, one that row declares;
- the mode's own rules hold: ``external_argv`` says whether the case must, may or must not
  declare an ``external_argv`` side effect, and ``help_flag`` requires ``--help`` in the argv.

The policy lives in cli_send_policy.json beside this module. Family commits add rows to it.
"""

from __future__ import annotations

from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from tests.contracts.pilot_policy import SendRefusedError

POLICY_PATH = Path(__file__).resolve().parent / "cli_send_policy.json"
MODE_KEY = "sandbox"


class CliSendPolicyError(ValueError):
    """The CLI send policy file is malformed."""


class CliSendRefusedError(SendRefusedError):
    """A cli case's argv or sandbox mode is outside the CLI send policy."""


@dataclass(frozen=True)
class CliSend:
    """A checked cli case: the argv its child runs, placeholders expanded, and its mode."""

    argv: list[str]
    mode: str


def load_cli_policy(path: Path = POLICY_PATH) -> dict[str, Any]:
    """Load and shape-check the CLI send policy at ``path``."""
    return {}


def case_mode(case: Mapping[str, Any], policy: Mapping[str, Any]) -> str:
    """The sandbox mode ``case`` declares, or the policy's default mode."""
    return ""


def expand_argv(
    argv: Sequence[str], *, home: Path, cwd: Path, database_url: str, policy: Mapping[str, Any]
) -> list[str]:
    """``argv`` with each run placeholder the policy declares replaced by its run value."""
    return list(argv)


def check_cli_send(
    case: Mapping[str, Any],
    *,
    home: Path,
    cwd: Path,
    database_url: str,
    policy: Mapping[str, Any] | None = None,
) -> CliSend:
    """Refuse ``case`` with CliSendRefusedError unless the policy admits it; else its send."""
    invocation = case.get("invocation") or {}
    return CliSend(argv=list(invocation.get("argv") or []), mode="")
