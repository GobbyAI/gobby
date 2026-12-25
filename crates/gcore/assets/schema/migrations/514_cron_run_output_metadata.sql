ALTER TABLE cron_runs
    ADD COLUMN output_bytes_seen BIGINT,
    ADD COLUMN output_truncated BOOLEAN,
    ADD COLUMN output_raw_ref TEXT;
