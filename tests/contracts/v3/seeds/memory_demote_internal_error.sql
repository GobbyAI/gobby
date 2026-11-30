-- One global memory of the e2e project, and a trigger that refuses every update of that row,
-- so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('79c6163b-8ce2-5da1-a528-f087aa496892', '00000000-0000-0000-0000-000000000e2e', true, 'fact', 'Corpus memory for the memory_demote_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_demote_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_demote_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_demote_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = '79c6163b-8ce2-5da1-a528-f087aa496892') EXECUTE FUNCTION corpus_refuse_demote_write();
