-- One memory of the case project, and a trigger that refuses every update of
-- that row, so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('e03d38d9-bc2b-57c6-9fb0-63bba800ccd4', '033e270d-6c9e-58b6-a4f1-cb56e9e8bd1b', false, 'fact', 'Corpus memory for the memory_mcp_promote_memory_to_global_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_mcp_promote_memory_to_global_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_promote_memory_to_global_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_promote_memory_to_global_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = 'e03d38d9-bc2b-57c6-9fb0-63bba800ccd4') EXECUTE FUNCTION corpus_refuse_mcp_promote_memory_to_global_write();
