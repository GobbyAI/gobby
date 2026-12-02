"""The one writer of every file the pilot recorder can commit.

``write_committed`` serializes a case, a template, a seed, a startup fixture, the manifest, a pin
module or a vector, and refuses to write, leaving no file behind, when the serialized text still
holds a registered or confined value in any of its forms or any shape the corpus scan refuses.
``TARGET_DIRS`` lists every directory the writer can target; the scan covers exactly that list.
A path outside that list is refused too, unless it lies outside the checkout and the caller
names a scratch root outside the checkout that holds it (a recording made only to be compared,
never committed). No scratch root admits a path inside the checkout.
"""

from __future__ import annotations

import json
import os
import tempfile
from pathlib import Path
from typing import Any

from tests.contracts import pilot_scan
from tests.contracts.recorder_v3_redact import SecretRegistry

CONTRACTS_DIR = Path(__file__).resolve().parent
TARGET_DIRS: tuple[Path, ...] = (
    CONTRACTS_DIR / "v3",
    CONTRACTS_DIR / "gateway",
    CONTRACTS_DIR / "comms" / "edge",
    CONTRACTS_DIR / "realdata",
    CONTRACTS_DIR / "v3_pins",
    CONTRACTS_DIR / "secret_dispositions.json",
    CONTRACTS_DIR / "pilot_policy.json",
    CONTRACTS_DIR / "pilot_normalizer_vectors.json",
    CONTRACTS_DIR / "catalog",
    CONTRACTS_DIR / "code_index" / "reconcile_vectors.json",
    CONTRACTS_DIR / "comms" / "retention_vectors.json",
)


class WriteRefusedError(ValueError):
    """The payload holds a secret or a refused shape; nothing was written."""


def serialize(payload: Any) -> str:
    """The committed text of a payload: JSON with a two-space indent, or text as given."""
    if isinstance(payload, str):
        return payload
    return json.dumps(payload, indent=2, ensure_ascii=False) + "\n"


def _relative(path: Path) -> str:
    resolved = Path(os.path.abspath(path))
    root = pilot_scan.REPO_ROOT
    return str(resolved.relative_to(root)) if resolved.is_relative_to(root) else path.name


def refusals(path: Path, payload: Any, *, registry: SecretRegistry) -> list[str]:
    """Why ``payload`` may not be written at ``path``: one line per hit, never the value."""
    text = serialize(payload)
    relative = _relative(path)
    lines = [
        f"{relative}: holds a registered {kind} value" for kind in registry.remaining_hits(text)
    ]
    lines.extend(f"{relative}: {shape}" for shape in pilot_scan.text_shapes(text))
    document = payload if not isinstance(payload, str) else text
    lines.extend(
        pilot_scan.proof_shape_hits(document, file=relative, allowed=pilot_scan.policy_exemptions())
    )
    return lines


def target_refusal(path: Path, *, scratch_root: Path | None = None) -> str | None:
    """Why ``path`` is no place the writer may write, or None when it is one.

    Paths are compared resolved, by components. ``path`` must lie under a ``TARGET_DIRS`` entry,
    or outside the checkout under ``scratch_root`` when that root lies outside the checkout too.
    """
    resolved = path.resolve()
    if any(resolved.is_relative_to(target.resolve()) for target in TARGET_DIRS):
        return None
    relative = _relative(path)
    if scratch_root is None:
        return f"{relative}: outside the writer's targets"
    checkout = pilot_scan.REPO_ROOT.resolve()
    if resolved.is_relative_to(checkout):
        return f"{relative}: inside the checkout and outside the writer's targets"
    root = scratch_root.resolve()
    if root.is_relative_to(checkout):
        return f"{relative}: the scratch root lies inside the checkout"
    if not resolved.is_relative_to(root):
        return f"{relative}: outside the writer's targets and the scratch root"
    return None


def write_committed(
    path: Path, payload: Any, *, registry: SecretRegistry, scratch_root: Path | None = None
) -> None:
    """Write ``payload`` at ``path``, or raise WriteRefusedError and write nothing.

    ``path`` must lie under a target, or under ``scratch_root`` outside the checkout.
    """
    misplaced = target_refusal(path, scratch_root=scratch_root)
    if misplaced is not None:
        raise WriteRefusedError(misplaced)
    found = refusals(path, payload, registry=registry)
    if found:
        raise WriteRefusedError("; ".join(found))
    text = serialize(payload)
    path.parent.mkdir(parents=True, exist_ok=True)
    descriptor, staging = tempfile.mkstemp(prefix=".writing-", dir=path.parent)
    try:
        with os.fdopen(descriptor, "w") as stream:
            stream.write(text)
        os.chmod(staging, 0o644)
        os.replace(staging, path)
    except BaseException:
        Path(staging).unlink(missing_ok=True)
        raise
