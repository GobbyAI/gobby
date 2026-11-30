INSERT INTO unmodeled_observations
    (source, kind, name, count, first_seen_at, last_seen_at, sample_keys, sample_hash)
VALUES ('synthetic-orchard', 'event', 'tree-observed', 2, '2026-01-01 00:00:00+00',
        '2026-01-01 00:00:01+00', '["tree"]', 'synthetic-sample')
ON CONFLICT DO NOTHING;
