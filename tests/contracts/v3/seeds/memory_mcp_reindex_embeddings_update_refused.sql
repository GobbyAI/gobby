-- One memory of the case project, and a trigger that refuses every update of that row, so the
-- reindex's sweep of its rebuilt rows fails on the write after the vectors are rebuilt.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('337187cf-a2c7-5867-a34d-81f27efc0ef6', '0ee243bf-fcba-5ed8-b7db-472aa246df3c', false, 'fact', 'Corpus memory for the memory_mcp_reindex_embeddings_update_refused case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_memory_update() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: memory % refuses updates', OLD.id;
END;
$$;
CREATE TRIGGER corpus_refuse_memory_update BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = '337187cf-a2c7-5867-a34d-81f27efc0ef6') EXECUTE FUNCTION corpus_refuse_memory_update();
