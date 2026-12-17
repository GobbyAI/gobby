"""Worker operations used by native hook handlers during the port."""


async def finalize_resume_handoff(
    *, original_run_id: str, successor_run_id: str, child_session_id: str
) -> None:
    """Finalize the resolved run handoff using the worker's database and registry."""
    from gobby.agents.resume_finalization import finalize_resume_handoff_async
    from gobby.worker.gate import current_owner

    runner = current_owner()
    await finalize_resume_handoff_async(
        runner.database,
        original_run_id=original_run_id,
        successor_run_id=successor_run_id,
        child_session_id=child_session_id,
        completion_registry=runner.completion_registry,
    )


async def consume_and_schedule_handoff_compact_continuation(
    *, session_id: str, machine_id: str, project_id: str, source: str, external_id: str
) -> dict[str, bool]:
    """Delegate a confirmed compact on a settled local terminal row to Python."""
    from gobby.runner_lifecycle_agents import _run_db
    from gobby.sessions import compact_continuation
    from gobby.terminal_ownership import TERMINAL_OWNER_STATUSES
    from gobby.utils.machine_id import get_machine_id
    from gobby.worker.gate import current_owner

    runner = current_owner()

    def schedule() -> bool:
        if not machine_id or machine_id != get_machine_id():
            raise ValueError("compact continuation requires the local machine")
        session = runner.session_manager.get(session_id)
        if (
            session is None
            or session.machine_id != machine_id
            or session.project_id != project_id
            or session.source != source
            or not external_id
            or session.external_id != external_id
            or session.session_type != "terminal"
            or session.status not in TERMINAL_OWNER_STATUSES
        ):
            raise ValueError("compact continuation requires a matching live terminal session")
        return compact_continuation.consume_and_schedule_handoff_compact_continuation(
            runner.database,
            pending_session_id=session_id,
            target_session=session,
            loop=runner.main_loop,
            terminal_manager=runner.terminal_manager,
            terminal_runtime_registry=runner.terminal_runtime_registry,
        )

    return {"scheduled": await _run_db(runner, schedule)}
