//! Inert descriptors for the shared memory tool server.

use serde_json::{Value, json};

/// A public tool's metadata, without a handler or registration.
pub struct MemoryToolDescriptor {
    pub name: &'static str,
    pub brief: &'static str,
    pub description: &'static str,
    pub input_schema: Value,
}

impl MemoryToolDescriptor {
    /// Hash of the public description and input schema, as in the Python gateway.
    pub fn definition_hash(&self) -> String {
        gobby_core::mcp::definition_hash(self.description, &self.input_schema)
    }
}

fn descriptor(
    name: &'static str,
    brief: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
) -> MemoryToolDescriptor {
    MemoryToolDescriptor {
        name,
        brief,
        description,
        input_schema: json!({"type": "object", "properties": properties, "required": required}),
    }
}

/// The catalog in Python registration order; serving still requires bound handlers.
pub fn descriptors() -> Vec<MemoryToolDescriptor> {
    vec![
        descriptor(
            "create_memory",
            "Create a new memory. Requires: content, rationale",
            "Create a new memory. Fix bugs, incidents, and incorrect runtime behavior in the current task under the repository found-work ladder; do not store them as memories. rationale is mandatory: one or two sentences on why a future, unrelated session should be served this memory (max 500 chars). content is capped at 3000 chars; longer bodies are rejected, never truncated. source_task_id and created_by_agent are derived unless overridden. Returns similar existing memories to help detect duplicates.",
            json!({
                "content": {"type": "string", "maxLength": 3000, "description": "Memory body, at most 3000 characters. Longer content is rejected with content_too_long, never truncated: condense it, or update or supersede a narrower existing memory instead."},
                "rationale": {"type": "string", "maxLength": 500, "description": "Durable-value claim: one or two sentences on why a future, unrelated session should be served this memory (at most 500 characters). Always required."},
                "memory_type": {"type": "string", "default": "fact"},
                "tags": {"type": "array"},
                "supersedes": {"type": "array"},
                "session_id": {"type": "string"},
                "source_task_id": {"type": "string"},
                "created_by_agent": {"type": "string"},
                "is_global": {"type": "boolean", "default": false},
            }),
            &["content", "rationale"],
        ),
        descriptor(
            "update_memory",
            "Update an existing memory's content or tags. Requires: memory_id",
            "Update an existing memory's content or tags.",
            json!({
                "memory_id": {"type": "string"},
                "content": {"type": "string", "maxLength": 3000, "description": "Memory body, at most 3000 characters. Longer content is rejected with content_too_long, never truncated: condense it, or update or supersede a narrower existing memory instead."},
                "tags": {"type": "array"},
                "rationale": {"type": "string", "maxLength": 500, "description": "Durable-value claim: one or two sentences on why a future, unrelated session should be served this memory (at most 500 characters). Required when content is supplied; optional for tags-only or type-only updates."},
                "memory_type": {"type": "string"},
            }),
            &["memory_id"],
        ),
        descriptor(
            "delete_memory",
            "Delete a memory by ID. Requires: memory_id",
            "Delete a memory by ID.",
            json!({
                "memory_id": {"type": "string"},
            }),
            &["memory_id"],
        ),
        descriptor(
            "restore_memory",
            "Restore a soft-hidden (dream-flagged) memory back to active visibility. Requires: memory_id",
            "Restore a soft-hidden (dream-flagged) memory back to active visibility.",
            json!({
                "memory_id": {"type": "string"},
            }),
            &["memory_id"],
        ),
        descriptor(
            "review_task_memories",
            "Search project/global memories related to a task closed by the calling session or one of its spawned",
            "Search project/global memories related to a task closed by the calling session or one of its spawned descendants, or reviewed by an operator coordinator. Accepts <project>#N and UUIDs across authorized local projects. Returns candidates for optional cleanup or durable capture; never writes memories. Reviewing a closure acknowledges it for every session awaiting that closure. Reviewing every queued closure releases the post-close stop/compact review gate.",
            json!({
                "task_id": {"type": "string"},
                "changes_summary": {"type": "string"},
                "session_id": {"type": "string"},
            }),
            &["task_id", "changes_summary", "session_id"],
        ),
        descriptor(
            "surface_memories",
            "Search project/global memories related to a block of text and return the ranked hits as a compact in",
            "Search project/global memories related to a block of text and return the ranked hits as a compact index. Built for rule-driven surfacing at a turn, an agent spawn, a task claim, or a handoff; review lessons are excluded because they have their own injection path. The turn trigger skips prompts under six words and searches the session's last assistant message instead when the prompt is missing or a longer prompt states no work. Never writes memories, and returns an empty result rather than failing the caller.",
            json!({
                "text": {"type": "string"},
                "trigger": {"type": "string", "enum": ["turn", "spawn_agent", "task", "handoff"]},
                "session_id": {"type": "string"},
            }),
            &["text", "trigger", "session_id"],
        ),
        descriptor(
            "search_memories",
            "Hybrid search (semantic + keyword + graph) over memories with tag filtering.",
            "Hybrid search (semantic + keyword + graph) over memories with tag filtering. Scores are for the agent's judgment: raw cosine on the live corpus sits in a narrow band (p10 0.62 / p50 0.69 / p90 0.75), so read each hit's rationale and content rather than expecting a bimodal score. Results alternate two orders, similarity first: undecayed similarity, and the fused score of the three searches. A hit several searches confirm can therefore outrank one with higher similarity. Near-duplicate hits are folded into the best-ranked one (collapsed_duplicates).",
            json!({
                "query": {"type": "string"},
                "limit": {"type": "integer", "default": 10},
                "min_score": {"type": "number", "default": 0.0},
                "memory_type": {"type": "string"},
                "tags_all": {"type": "array"},
                "tags_any": {"type": "array"},
                "tags_none": {"type": "array"},
            }),
            &[],
        ),
        descriptor(
            "promote_memory_to_global",
            "Promote a project-scoped memory to global memory scope. Requires: memory_id",
            "Promote a project-scoped memory to global memory scope.",
            json!({
                "memory_id": {"type": "string"},
            }),
            &["memory_id"],
        ),
        descriptor(
            "demote_memory_from_global",
            "Restrict a globally visible memory to its owning project. Requires: memory_id",
            "Restrict a globally visible memory to its owning project.",
            json!({
                "memory_id": {"type": "string"},
            }),
            &["memory_id"],
        ),
        descriptor(
            "move_memory",
            "Move memory ownership to another concrete project. Requires: memory_id, new_project_id",
            "Move memory ownership to another concrete project.",
            json!({
                "memory_id": {"type": "string"},
                "new_project_id": {"type": "string"},
            }),
            &["memory_id", "new_project_id"],
        ),
        descriptor(
            "list_memories",
            "List all memories with optional filtering.",
            "List all memories with optional filtering. Supports tag-based filtering.",
            json!({
                "memory_type": {"type": "string"},
                "limit": {"type": "integer", "default": 50},
                "tags_all": {"type": "array"},
                "tags_any": {"type": "array"},
                "tags_none": {"type": "array"},
            }),
            &[],
        ),
        descriptor(
            "get_memory",
            "Get details of a specific memory by ID. Requires: memory_id, session_id",
            "Get details of a specific memory by ID.",
            json!({
                "memory_id": {"type": "string"},
                "session_id": {"type": "string"},
            }),
            &["memory_id", "session_id"],
        ),
        descriptor(
            "get_related_memories",
            "Get memories related to a specific memory via cross-references. Requires: memory_id",
            "Get memories related to a specific memory via cross-references.",
            json!({
                "memory_id": {"type": "string"},
                "limit": {"type": "integer", "default": 5},
                "min_similarity": {"type": "number", "default": 0.0},
            }),
            &["memory_id"],
        ),
        descriptor(
            "memory_stats",
            "Get statistics about the memory system.",
            "Get statistics about the memory system.",
            json!({}),
            &[],
        ),
        descriptor(
            "search_knowledge_graph",
            "Search the knowledge graph backend for entities matching a query. Requires: query",
            "Search the knowledge graph backend for entities matching a query.",
            json!({
                "query": {"type": "string"},
                "limit": {"type": "integer", "default": 10},
            }),
            &["query"],
        ),
        descriptor(
            "recluster_knowledge_graph_entities",
            "Run offline HDBSCAN clustering over knowledge-graph entity embeddings and persist _Entity.",
            "Run offline HDBSCAN clustering over knowledge-graph entity embeddings and persist _Entity.cluster_id labels.",
            json!({
                "project_id": {"type": "string"},
            }),
            &[],
        ),
        descriptor(
            "densify_knowledge_graph_cooccurrence",
            "Bulk-materialize derived CO_OCCURS edges over the existing knowledge graph from MENTIONED_IN structu",
            "Bulk-materialize derived CO_OCCURS edges over the existing knowledge graph from MENTIONED_IN structure and stored entity embeddings (no LLM). Idempotent and batched; safe to rerun.",
            json!({
                "project_id": {"type": "string"},
            }),
            &[],
        ),
        descriptor(
            "rebuild_crossrefs",
            "Rebuild cross-references between all memories based on semantic similarity.",
            "Rebuild cross-references between all memories based on semantic similarity. Creates edges for the 2D memory graph.",
            json!({
                "project_id": {"type": "string"},
                "limit": {"type": "integer", "default": 500},
            }),
            &[],
        ),
        descriptor(
            "rebuild_knowledge_graph",
            "Extract entities and relationships from all memories into the FalkorDB knowledge graph.",
            "Extract entities and relationships from all memories into the FalkorDB knowledge graph. Powers the 3D graph visualization.",
            json!({
                "project_id": {"type": "string"},
                "limit": {"type": "integer", "default": 500},
            }),
            &[],
        ),
        descriptor(
            "reindex_embeddings",
            "Regenerate embedding vectors for all stored memories.",
            "Regenerate embedding vectors for all stored memories. Useful after changing embedding models or for initial setup.",
            json!({}),
            &[],
        ),
        descriptor(
            "restore_memories",
            "Restore memories from ~/.",
            "Restore memories from ~/.gobby/backups/<project-uuid>/memories.jsonl when backup timestamps win.",
            json!({}),
            &[],
        ),
        descriptor(
            "backup_memories",
            "Write current live memories to ~/.",
            "Write current live memories to ~/.gobby/backups/<project-uuid>/memories.jsonl.",
            json!({}),
            &[],
        ),
        descriptor(
            "memory_dream",
            "Start an asynchronous memory dream run and return its run ID; use memory_dream_status for bounded pr",
            "Start an asynchronous memory dream run and return its run ID; use memory_dream_status for bounded progress diagnostics.",
            json!({
                "dry_run": {"type": "boolean", "default": false},
                "skip_consolidation": {"type": "boolean", "default": false},
                "memory_type": {"type": "string"},
                "full_sweep": {"type": "boolean", "default": false},
            }),
            &[],
        ),
        descriptor(
            "memory_dream_status",
            "Return status, durable checkpoint, and summary for a memory dream run. Requires: run_id",
            "Return status, durable checkpoint, and summary for a memory dream run.",
            json!({
                "run_id": {"type": "string"},
            }),
            &["run_id"],
        ),
        descriptor(
            "memory_dream_decisions",
            "Read a page of proposed Dream decisions, effective actions, snapshots and outcomes. Requires: run_id",
            "Read a page of proposed Dream decisions, effective actions, snapshots and outcomes.",
            json!({
                "run_id": {"type": "string"},
                "offset": {"type": "integer", "default": 0},
                "limit": {"type": "integer", "default": 50},
            }),
            &["run_id"],
        ),
        descriptor(
            "memory_dream_revert",
            "Revert a completed memory dream run from snapshots. Requires: run_id",
            "Revert a completed memory dream run from snapshots.",
            json!({
                "run_id": {"type": "string"},
            }),
            &["run_id"],
        ),
    ]
}
