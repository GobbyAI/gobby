-- Both code-index BM25 indexes read as damaged when the daemon starts, until each is rebuilt.
-- The extension's verifier is kept under another name, and pdb.verify_index answers the
-- corruption SQLSTATE XX001 while an index still has the storage it had before the start. The
-- startup repair then REINDEXes each damaged index, which gives it new storage, and its second
-- verification is the extension's own answer on the rebuilt index.
ALTER FUNCTION pdb.verify_index(
    regclass, boolean, double precision, boolean, boolean, boolean, integer[]
) RENAME TO verify_index_before_corpus_damage;

DO $seed$
DECLARE
    damaged text[];
BEGIN
    SELECT array_agg(c.oid::text || ':' || c.relfilenode::text)
    INTO damaged
    FROM pg_class AS c
    WHERE c.oid IN (
        to_regclass('code_symbols_search_bm25'),
        to_regclass('code_content_search_bm25')
    );
    IF coalesce(array_length(damaged, 1), 0) <> 2 THEN
        RAISE EXCEPTION 'corpus seed: both code-index BM25 indexes must exist';
    END IF;
    EXECUTE format(
        $function$
        CREATE FUNCTION pdb.verify_index(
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
        AS $body$
        BEGIN
            IF (
                SELECT c.oid::text || ':' || c.relfilenode::text
                FROM pg_class AS c
                WHERE c.oid = $1
            ) = ANY (%L::text[]) THEN
                RAISE EXCEPTION 'corpus sentinel: the BM25 index segments are damaged'
                    USING ERRCODE = 'XX001';
            END IF;
            RETURN QUERY
            SELECT *
            FROM pdb.verify_index_before_corpus_damage($1, $2, $3, $4, $5, $6, $7);
        END
        $body$
        $function$,
        damaged
    );
END
$seed$;
