-- One global memory of the case project, and a trigger that refuses every update of
-- that row, so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('02ec5a9b-7652-5234-941c-1017d7085879', 'ee4b153d-a45d-51fe-bdfa-1896c399c1b6', true, 'fact', 'Corpus memory for the memory_mcp_demote_memory_from_global_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_mcp_demote_memory_from_global_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_demote_memory_from_global_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_demote_memory_from_global_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = '02ec5a9b-7652-5234-941c-1017d7085879') EXECUTE FUNCTION corpus_refuse_mcp_demote_memory_from_global_write();
