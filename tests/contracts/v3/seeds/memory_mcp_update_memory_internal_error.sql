-- One memory of the case project, and a trigger that refuses every update of
-- that row, so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('23cf3358-8acd-5f71-aeee-be05629b7eeb', '8e14e72e-5f2e-5336-ada1-65d29e8a3e5f', false, 'fact', 'Corpus memory for the memory_mcp_update_memory_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_mcp_update_memory_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_update_memory_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_update_memory_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = '23cf3358-8acd-5f71-aeee-be05629b7eeb') EXECUTE FUNCTION corpus_refuse_mcp_update_memory_write();
