-- A trigger refuses every memory insert into the case project, so the create fails on its write.
CREATE FUNCTION corpus_refuse_mcp_create_memory_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_mcp_create_memory_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_mcp_create_memory_write BEFORE INSERT ON memories FOR EACH ROW
    WHEN (NEW.project_id = 'b6f4b842-20b9-5de8-8450-1d5569385a86') EXECUTE FUNCTION corpus_refuse_mcp_create_memory_write();
