"""The memory waiver map: each waiver-inventory behaviour and the case that records its baseline.

The memory plan's waiver inventory names 64 behaviours whose Python answer the native port
changes. Each one this corpus records maps to its ``memory`` case, and that case carries the tag
``debt:<inventory id>``, so the map and the corpus name each other and a test proves they agree.
A behaviour the operator CLI corpus records maps to that corpus's case. A behaviour no state
reaches maps to nothing here: its cannot-record row in ``family_policy/memory.json`` closes it.

The map is hand-written and lives outside ``v3_pins``, whose modules the recorder regenerates.
"""

from __future__ import annotations

CLI_RECORDER = {"recorded_by": "REC-CLI", "family": "cli_v4"}

WAIVER_BASELINES: dict[str, str | dict[str, str]] = {
    "memory.http-list.internal-error-redaction": "memory_list_internal_error",
    "memory.http-get.internal-error-redaction": "memory_get_internal_error",
    "memory.http-stats.internal-error-redaction": "memory_stats_internal_error",
    "memory.http-graph.internal-error-redaction": "memory_graph_internal_error",
    "memory.http-search.internal-error-redaction": "memory_search_internal_error",
    "memory.http-create.internal-error-redaction": "memory_create_internal_error",
    "memory.http-update.internal-error-redaction": "memory_update_internal_error",
    "memory.http-delete.internal-error-redaction": "memory_delete_internal_error",
    "memory.http-restore.internal-error-redaction": "memory_restore_internal_error",
    "memory.http-promote.internal-error-redaction": "memory_promote_internal_error",
    "memory.http-demote.internal-error-redaction": "memory_demote_internal_error",
    "memory.http-move.internal-error-redaction": "memory_move_internal_error",
    "memory.http-invalidate.tracked-rebuild": "memory_invalidate_ok",
    "memory.http-embeddings-reindex.internal-error-redaction": (
        "memory_embeddings_reindex_absent_project"
    ),
    "memory.http-crossrefs-rebuild.internal-error-redaction": (
        "memory_crossrefs_rebuild_internal_error"
    ),
    "memory.http-crossrefs-rebuild.reported-failures": "memory_crossrefs_rebuild_reports_processed",
    "memory.http-graph-rebuild.internal-error-redaction": "memory_graph_rebuild_internal_error",
    "memory.http-graph-rebuild.unsupported-prompt-syntax": "memory_graph_rebuild_prompt_override",
    "memory.http-graph-rebuild-status.internal-error-redaction": (
        "memory_graph_rebuild_status_internal_error"
    ),
    "memory.http-graph-rebuild-status.unsupported-prompt-syntax": (
        "memory_graph_rebuild_status_after_prompt_override"
    ),
    "memory.http-graph-clear.internal-error-redaction": "memory_graph_clear_internal_error",
    "memory.http-dream-status.unsupported-prompt-syntax": "memory_dream_status_prompt_override",
    "memory.http-dream-revert.state-conflict-status": "memory_dream_revert_forfeited",
    "memory.mcp-backup-memories.internal-error-redaction": (
        "memory_mcp_backup_memories_internal_error"
    ),
    "memory.mcp-backup-memories.project-backup-path": "memory_mcp_backup_memories_ok",
    "memory.mcp-create-memory.internal-error-redaction": "memory_mcp_create_memory_internal_error",
    "memory.mcp-delete-memory.internal-error-redaction": "memory_mcp_delete_memory_internal_error",
    "memory.mcp-demote-memory-from-global.internal-error-redaction": (
        "memory_mcp_demote_memory_from_global_internal_error"
    ),
    "memory.mcp-get-memory.internal-error-redaction": "memory_mcp_get_memory_internal_error",
    "memory.mcp-get-related-memories.internal-error-redaction": (
        "memory_mcp_get_related_memories_internal_error"
    ),
    "memory.mcp-list-memories.internal-error-redaction": "memory_mcp_list_memories_internal_error",
    "memory.mcp-memory-dream-status.unsupported-prompt-syntax": (
        "memory_mcp_memory_dream_status_prompt_override"
    ),
    "memory.mcp-memory-stats.internal-error-redaction": (
        "memory_mcp_memory_stats_unreadable_timestamp"
    ),
    "memory.mcp-move-memory.internal-error-redaction": "memory_mcp_move_memory_internal_error",
    "memory.mcp-promote-memory-to-global.internal-error-redaction": (
        "memory_mcp_promote_memory_to_global_internal_error"
    ),
    "memory.mcp-rebuild-crossrefs.internal-error-redaction": (
        "memory_mcp_rebuild_crossrefs_store_internal_error"
    ),
    "memory.mcp-rebuild-crossrefs.reported-failures": "memory_mcp_rebuild_crossrefs_ok",
    "memory.mcp-rebuild-knowledge-graph.internal-error-redaction": (
        "memory_mcp_rebuild_knowledge_graph_internal_error"
    ),
    "memory.mcp-rebuild-knowledge-graph.unsupported-prompt-syntax": (
        "memory_mcp_rebuild_knowledge_graph_prompt_override"
    ),
    "memory.mcp-reindex-embeddings.internal-error-redaction": (
        "memory_mcp_reindex_embeddings_update_refused"
    ),
    "memory.mcp-restore-memories.internal-error-redaction": (
        "memory_mcp_restore_memories_internal_error"
    ),
    "memory.mcp-restore-memories.project-backup-path": "memory_mcp_restore_memories_ok",
    "memory.mcp-restore-memory.internal-error-redaction": (
        "memory_mcp_restore_memory_internal_error"
    ),
    "memory.mcp-review-task-memories.internal-error-redaction": (
        "memory_mcp_review_task_memories_internal_error"
    ),
    "memory.mcp-search-memories.internal-error-redaction": (
        "memory_mcp_search_memories_internal_error"
    ),
    "memory.mcp-update-memory.internal-error-redaction": "memory_mcp_update_memory_internal_error",
    "memory.mcp-list-check-keys.internal-error-redaction": (
        "memory_mcp_list_check_keys_internal_error"
    ),
    "memory.mcp-recall-review-context.internal-error-redaction": (
        "memory_mcp_recall_review_context_internal_error"
    ),
    "memory.mcp-recall-review-lessons-by-class.internal-error-redaction": (
        "memory_mcp_recall_review_lessons_by_class_internal_error"
    ),
    "memory.mcp-recall-review-lessons-for-files.internal-error-redaction": (
        "memory_mcp_recall_review_lessons_for_files_internal_error"
    ),
    "memory.mcp-record-review-lesson.internal-error-redaction": (
        "memory_mcp_record_review_lesson_internal_error"
    ),
    "memory.mcp-retire-review-lesson.internal-error-redaction": (
        "memory_mcp_retire_review_lesson_internal_error"
    ),
    "memory.cli-dream.unsupported-prompt-syntax": {
        **CLI_RECORDER,
        "case": "cli_v4_memory_dream_unsupported_prompt_syntax",
    },
    "memory.cli-dream-status.unsupported-prompt-syntax": {
        **CLI_RECORDER,
        "case": "cli_v4_memory_dream_status_unsupported_prompt_syntax",
    },
    "memory.cli-invalidate.tracked-rebuild": {
        **CLI_RECORDER,
        "case": "cli_v4_memory_invalidate_tracked_rebuild",
    },
    "memory.cli-rebuild-graph.unsupported-prompt-syntax": {
        **CLI_RECORDER,
        "case": "cli_v4_memory_rebuild_graph_unsupported_prompt_syntax",
    },
}
