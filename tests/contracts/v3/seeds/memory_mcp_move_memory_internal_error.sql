-- One memory of the case project, and a trigger that refuses every update of
-- that row, so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('c77ff159-1827-51da-b26c-93617e43d83e', '589bd79c-316a-56be-aba6-d38fed36683e', false, 'fact', 'Corpus memory for the memory_mcp_move_memory_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_mcp_move_memory_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_move_memory_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_move_memory_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = 'c77ff159-1827-51da-b26c-93617e43d83e') EXECUTE FUNCTION corpus_refuse_mcp_move_memory_write();
