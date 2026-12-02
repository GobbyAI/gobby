-- The backed-up memory is deleted and a trigger refuses every memory insert into the case
-- project, so restoring the backup fails on its write.
DELETE FROM memories WHERE id = '0e80fd5c-fcf4-504d-a4a9-20c70c7d28e3';
CREATE FUNCTION corpus_refuse_mcp_restore_memories_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_restore_memories_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_restore_memories_write BEFORE INSERT ON memories FOR EACH ROW
    WHEN (NEW.project_id = '87e0b91c-211b-5b1d-a942-459f8a03b0a4') EXECUTE FUNCTION corpus_refuse_mcp_restore_memories_write();
