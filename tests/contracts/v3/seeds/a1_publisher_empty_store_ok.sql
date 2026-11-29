-- Keep the isolated daemon's safety settings and require no publisher test override.
DO $$
BEGIN
    IF EXISTS (SELECT 1 FROM config_store WHERE key IN (
        'code_index.symbol_summary.batch_size',
        'code_index.nightly_repair_enabled',
        'code_index.symbol_summary.max_concurrency',
        'code_index.maintenance_interval_seconds',
        'code_index.community_label.decisions_model'
    )) THEN
        RAISE EXCEPTION 'unexpected publisher override in the baseline store';
    END IF;
END;
$$;
