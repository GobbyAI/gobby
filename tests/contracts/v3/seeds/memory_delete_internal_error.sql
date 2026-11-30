-- One memory of the case project, and a trigger that refuses every update or delete of that row,
-- so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('b698f8f7-fea4-549f-be69-342a2dec04c0', 'f69fa34b-7b9a-58f8-b604-195048e87c49', false, 'fact', 'Corpus memory for the memory_delete_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_delete_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_delete_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_delete_write BEFORE UPDATE OR DELETE ON memories FOR EACH ROW
    WHEN (OLD.id = 'b698f8f7-fea4-549f-be69-342a2dec04c0') EXECUTE FUNCTION corpus_refuse_delete_write();
