-- One memory of the case project, and a trigger that refuses every update of that row,
-- so the call fails on its write.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action) VALUES ('e9c9fdaa-ab98-5634-8f6c-f87caaea62c0', 'b83fac3d-37b4-5bc9-8f40-44ac82a9a429', false, 'fact', 'Corpus memory for the memory_update_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL);
CREATE FUNCTION corpus_refuse_update_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_update_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_update_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.id = 'e9c9fdaa-ab98-5634-8f6c-f87caaea62c0') EXECUTE FUNCTION corpus_refuse_update_write();
