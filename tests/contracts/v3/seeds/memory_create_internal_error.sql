-- A trigger refuses every memory insert into the case project, so the create fails on its write.
CREATE FUNCTION corpus_refuse_create_write() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    RAISE EXCEPTION 'corpus fault: corpus_refuse_create_write refuses the write';
END;
$$;
CREATE TRIGGER corpus_refuse_create_write BEFORE INSERT ON memories FOR EACH ROW
    WHEN (NEW.project_id = 'd022d8d2-5ef2-5b9b-95ef-7b4abec795c8') EXECUTE FUNCTION corpus_refuse_create_write();
