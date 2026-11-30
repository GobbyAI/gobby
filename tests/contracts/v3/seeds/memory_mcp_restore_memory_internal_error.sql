-- One dream-hidden memory of the case project, and a trigger that refuses every update of
-- that row, so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('e68c8948-42bb-5b07-937f-a45305446184', '0496c5fb-df7f-58d6-a942-073aff5be9f3', false, 'fact', 'Corpus memory for the memory_mcp_restore_memory_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', 'delete');
CREATE FUNCTION corpus_refuse_mcp_restore_memory_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_restore_memory_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_restore_memory_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = 'e68c8948-42bb-5b07-937f-a45305446184') EXECUTE FUNCTION corpus_refuse_mcp_restore_memory_write();
