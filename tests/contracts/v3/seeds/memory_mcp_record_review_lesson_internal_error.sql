-- A trigger refuses every memory insert into the case project, so recording the lesson fails on
-- its write.
CREATE FUNCTION corpus_refuse_mcp_record_review_lesson_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_record_review_lesson_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_record_review_lesson_write BEFORE INSERT ON memories FOR EACH ROW
    WHEN (NEW.project_id = 'e095e958-d98b-5d82-8248-7f1001cafbc2') EXECUTE FUNCTION corpus_refuse_mcp_record_review_lesson_write();
