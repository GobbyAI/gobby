-- One memory of the case project, and a trigger that refuses every update or delete of
-- that row, so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('a1bf5eb6-4b19-58ac-8c06-51f560b7fe00', 'bc6f642c-b276-5f06-80dc-338cd17249ca', false, 'fact', 'Corpus memory for the memory_mcp_delete_memory_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_mcp_delete_memory_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_delete_memory_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_delete_memory_write BEFORE UPDATE OR DELETE ON memories FOR EACH ROW
    WHEN (OLD.id = 'a1bf5eb6-4b19-58ac-8c06-51f560b7fe00') EXECUTE FUNCTION corpus_refuse_mcp_delete_memory_write();
