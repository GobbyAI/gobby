-- One graph-processed memory of the case project, and a trigger that refuses every update of
-- the project's memories, so the clear's requeue of the project fails after the graph clear.
INSERT INTO memories (id, project_id, is_global, memory_type, content, source_type, tags, rationale, created_at, updated_at, deleted_at, dream_action, graph_processed, graph_status) VALUES ('55186657-1848-528f-a17c-d929bf5131dd', '6481a62e-06e7-5024-8410-e2af5e09cb2e', false, 'fact', 'Corpus memory for the memory_graph_clear_internal_error case.', 'user', '[]'::jsonb, 'Recorded by the memory corpus.', '2026-01-01 00:00:00+00', '2026-01-01 00:00:00+00', NULL, NULL, true, 'completed');
CREATE FUNCTION corpus_refuse_graph_clear_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_graph_clear_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_graph_clear_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.project_id = '6481a62e-06e7-5024-8410-e2af5e09cb2e') EXECUTE FUNCTION corpus_refuse_graph_clear_write();
