-- One dream-hidden memory of the e2e project, and a trigger that refuses every update of that row,
-- so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('d0ab5d58-f0dc-5db1-9fd5-733aeaf4717e', '00000000-0000-0000-0000-000000000e2e', false, 'fact', 'Corpus memory for the memory_restore_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', 'delete');
CREATE FUNCTION corpus_refuse_restore_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_restore_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_restore_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = 'd0ab5d58-f0dc-5db1-9fd5-733aeaf4717e') EXECUTE FUNCTION corpus_refuse_restore_write();
