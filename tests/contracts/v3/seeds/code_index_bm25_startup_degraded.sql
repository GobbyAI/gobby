-- The BM25 verifier fails when the daemon starts, so the startup repair cannot verify the
-- code-index BM25 indexes and leaves the code-index BM25 service degraded. The indexes stay in
-- the catalog (the front door refuses a schema whose BM25 index is missing), and the sentinel
-- error is no corruption SQLSTATE, so the repair rebuilds nothing.
CREATE OR REPLACE FUNCTION pdb.verify_index(
    index regclass,
    heapallindexed boolean DEFAULT false,
    sample_rate double precision DEFAULT NULL::double precision,
    report_progress boolean DEFAULT false,
    "verbose" boolean DEFAULT false,
    on_error_stop boolean DEFAULT false,
    segment_ids integer[] DEFAULT NULL::integer[]
)
RETURNS TABLE(check_name text, passed boolean, details text)
LANGUAGE plpgsql
AS $$
BEGIN
    RAISE EXCEPTION 'corpus sentinel: the BM25 verifier is unavailable' USING ERRCODE = 'P0001';
END
$$;
