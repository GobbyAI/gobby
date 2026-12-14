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
