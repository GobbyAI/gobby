CREATE OR REPLACE FUNCTION corpus_refuse_tool_result_store() RETURNS trigger
LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'corpus store failure';
END;
$$;

DROP TRIGGER IF EXISTS corpus_refuse_tool_result_store ON tool_results;

CREATE TRIGGER corpus_refuse_tool_result_store
BEFORE INSERT ON tool_results
FOR EACH ROW EXECUTE FUNCTION corpus_refuse_tool_result_store();
