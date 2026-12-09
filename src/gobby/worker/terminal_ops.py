"""Operations served by the Python terminal owner during the native port."""

from gobby.terminals import composer_ledger
from gobby.worker.gate import current_owner


def release_composer(*, session_id: str, caller_session_id: str | None) -> str | dict[str, str]:
    """Release the target through the current worker's terminal manager."""
    try:
        return composer_ledger.release_composer(
            current_owner().terminal_manager,
            session_id,
            caller_session_id=caller_session_id,
        )
    except composer_ledger.ComposerReleaseError as exc:
        return {"error_code": exc.code, "error": str(exc)}
