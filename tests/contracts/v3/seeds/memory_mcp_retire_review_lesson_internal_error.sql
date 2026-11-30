-- A trigger refuses every update of the case project's memories, so retiring the lesson the
-- previous seed step recorded fails on its retag.
CREATE FUNCTION corpus_refuse_mcp_retire_review_lesson_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_retire_review_lesson_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_retire_review_lesson_write BEFORE UPDATE ON memories FOR EACH ROW
    WHEN (OLD.project_id = '4f5f2337-60e0-5053-99dc-b5e179a5a380') EXECUTE FUNCTION corpus_refuse_mcp_retire_review_lesson_write();
