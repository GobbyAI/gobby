-- One local session with no stop signal, signalled to stop.
INSERT INTO sessions (id, external_id, machine_id, source, project_id, status, seq_num, transcript_processed, created_at, updated_at, last_activity)
SELECT 'e76e17a1-9198-562f-b5c2-89d62d617677', 'sessions_http_admission_post_sessions_session_id_stop_break_glass_selector/subject', '21000000-0000-4000-8000-000000000002', 'claude', '3dcb3daa-04bd-5146-915d-ea9fa5499e13', 'active', 1, TRUE, '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00', '2026-01-01T00:00:00+00:00';
