-- A session over a checkout with one modified file.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT '58bb19b4-52d7-5905-8163-af081c839bcf', 'sessions_http_admission_get_sessions_session_id_changes_machine_key_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '051bdd29-a434-5623-b267-d587cc127107', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
