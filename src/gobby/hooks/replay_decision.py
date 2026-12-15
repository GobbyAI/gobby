"""Hub-owned decisions shared by node replay and the local inbox drain."""

import logging
from dataclasses import dataclass
from pathlib import Path
from typing import Any, Literal
from uuid import uuid4

from gobby.hooks.grok_pending_context import decide_pending_inbox_envelope
from gobby.hooks.replay_fence import archive_superseded_hook
from gobby.hooks.runtime_compat import envelope_has_hook_response_capability
from gobby.storage.hook_receipts import HookReceipt, prepare_receipt
from gobby.storage.hub.protocol import HubDatabase


class ReceiptSessionsChanged(RuntimeError):
    """A receipt's effects named a session its acknowledgment lock did not cover."""


def acknowledge_and_apply_receipt(
    db: HubDatabase,
    *,
    receipt_id: str,
    delivery_generation: int,
    message_manager: Any,
    variable_manager: Any,
) -> HookReceipt | None:
    """Apply one-shot effects only for the winner of the receipt CAS.

    The CAS and the variable effects commit in one transaction. A failed variable write
    rolls the acknowledgment back, leaves the receipt prepared for redelivery, and raises.
    Message marks run after that commit and never raise.

    The effects can write a session other than the receipt's owner (the payload's session
    and its startup context), so one transfer lock covers every such row in sorted order;
    the per-row locks the writes take inside it are then no-ops.
    """
    from gobby.hooks.receipt_effects import (
        apply_acknowledged_marks,
        apply_acknowledged_variables,
        variable_effect_sessions,
    )
    from gobby.storage.hook_receipts import acknowledge_receipt
    from gobby.storage.hub.protocol import (
        LockTarget,
        SessionVariableMutation,
        SessionVariableTransfer,
    )

    pending = db.fetchone(
        "SELECT session_id, staged_payload FROM hook_receipt_effects WHERE receipt_id = %s",
        (receipt_id,),
    )
    if pending is None:
        return None
    owner = str(pending["session_id"])
    locked = variable_effect_sessions(owner, pending.get("staged_payload"))
    # A one-row receipt keeps the per-row lock, so a caller already holding it nests cleanly.
    lock: LockTarget = (
        SessionVariableMutation(session_id=next(iter(locked)))
        if len(locked) == 1
        else SessionVariableTransfer(tuple(locked))
    )
    with db.transaction_immediate(lock):
        committed = acknowledge_receipt(
            db, receipt_id=receipt_id, delivery_generation=delivery_generation
        )
        if committed is None:
            return None
        if not variable_effect_sessions(committed.session_id, committed.staged_payload) <= locked:
            # The payload was re-staged between the read and the CAS; roll the
            # acknowledgment back so redelivery locks the new session set.
            raise ReceiptSessionsChanged(receipt_id)
        if variable_manager is not None:
            apply_acknowledged_variables(committed, variable_manager=variable_manager)
    apply_acknowledged_marks(committed, message_manager=message_manager)
    return committed


def commit_staged_effects(
    db: HubDatabase,
    *,
    session_id: str,
    staged: dict[str, Any] | None,
    variable_manager: Any,
) -> None:
    """Persist a shipped output's staged effects as a receipt; apply them only on the CAS win."""
    if not staged:
        return
    receipt = prepare_receipt(
        db,
        session_id=session_id,
        envelope_id=f"chat-hook:{uuid4()}",
        staged_payload=staged,
    )
    acknowledge_and_apply_receipt(
        db,
        receipt_id=receipt.receipt_id,
        delivery_generation=receipt.delivery_generation,
        message_manager=None,
        variable_manager=variable_manager,
    )


logger = logging.getLogger(__name__)


@dataclass(frozen=True)
class ReplayDecision:
    disposition: Literal["retain", "requeued", "unlink", "archived", "below_floor", "execute"]
    detail: str = ""


def terminalize_below_floor_receipts(
    app: Any, envelope_id: str, *, machine_id: str | None = None
) -> None:
    """Best-effort retirement of delivery obligations from obsolete producers."""
    from gobby.storage.hook_receipts import terminalize_receipts_for_envelope

    state = getattr(app, "state", None)
    db = getattr(state, "database", None)
    if db is None:
        db = getattr(getattr(state, "hook_manager", None), "db", None)
    if db is not None:
        try:
            terminalize_receipts_for_envelope(db, envelope_id=envelope_id, machine_id=machine_id)
        except Exception:
            logger.warning(
                "Failed to terminalize below-floor receipts for %s", envelope_id, exc_info=True
            )


def decide_replay(
    app: Any,
    envelope_id: str | None,
    envelope: dict[str, Any],
    *,
    age_seconds: float,
    processed: bool,
    live: bool,
    machine_id: str | None = None,
) -> ReplayDecision:
    """Apply hub decisions in drain order; leave all filesystem effects to the caller."""
    # Running Codex processes can keep emitting these after their hooks file changes.
    # Transcripts own model and usage reporting, so there is no work to replay.
    if envelope.get("source") == "codex" and envelope.get("hook_type") in (
        "PreModelRequest",
        "PostModelRequest",
    ):
        return ReplayDecision("unlink", "transcript_owned")
    capable = envelope_has_hook_response_capability(envelope.get("response_capability"))
    manager = getattr(getattr(app, "state", None), "hook_manager", None)
    if capable and envelope_id and manager is not None:
        try:
            pending = decide_pending_inbox_envelope(
                manager, envelope_id, envelope, age_seconds=age_seconds, machine_id=machine_id
            )
        except Exception:
            logger.exception("Cannot establish pending hook delivery for %s", envelope_id)
            return ReplayDecision("retain", "pending_delivery_lookup_failed")
        if pending is not None:
            return ReplayDecision(pending, "grok_pending_delivery")
    if processed:
        return ReplayDecision("unlink")
    if capable and live:
        return ReplayDecision("retain", "live")
    fence_detail = ""

    def archive(path: Path, *, reason: str, detail: str) -> bool:
        nonlocal fence_detail
        fence_detail = detail
        return True

    archived = archive_superseded_hook(
        app, envelope, Path(envelope_id or "hook"), archive, machine_id=machine_id
    )
    if archived is not None:
        return ReplayDecision("archived" if archived else "retain", fence_detail)
    if not capable:
        if envelope_id:
            terminalize_below_floor_receipts(app, envelope_id, machine_id=machine_id)
        return ReplayDecision(
            "below_floor", "request-carried response_capability is below hook-response.v1"
        )
    # Once the host has stopped waiting, evaluating an authorization can produce only stale effects.
    from gobby.adapters.capabilities import is_tool_decision

    if is_tool_decision(envelope.get("source"), envelope.get("hook_type")):
        return ReplayDecision("unlink", "expired_tool_decision")
    return ReplayDecision("execute")
