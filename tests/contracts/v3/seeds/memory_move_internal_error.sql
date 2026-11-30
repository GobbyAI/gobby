-- One memory of the e2e project, and a trigger that refuses every update of that row,
-- so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('31967afe-cef5-50e2-a1fc-5e179c5ddb24', '00000000-0000-0000-0000-000000000e2e', false, 'fact', 'Corpus memory for the memory_move_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_move_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_move_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_move_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = '31967afe-cef5-50e2-a1fc-5e179c5ddb24') EXECUTE FUNCTION corpus_refuse_move_write();
