-- Another expired session on the caller's machine, holding no claim hold.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'da8b9498-50e7-5b1a-8e8f-3f2cfdf70afb', 'sessions_mcp_release_hold/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3699db34-5bc3-58e2-a8fe-1b1d4bbfc9ac', 'expired', 2, TRUE, '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00', '2100-01-01T00:00:00+00:00';
