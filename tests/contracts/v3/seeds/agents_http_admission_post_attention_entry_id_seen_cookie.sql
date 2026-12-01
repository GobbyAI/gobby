-- One open episode with no session or run.
INSERT INTO attention_states (entry_id, run_id, session_id, attention_id, state, reason, kind, fingerprint, payload, since, seen_at, updated_at)
VALUES ('session:69482625-593e-530f-98d5-3db4a943b576', NULL, NULL, 'e15a62c3-26de-59a7-adde-6c2a493ca1a9', 'blocked', 'synthetic_prompt', 'actionable', 'fb16fecdc63d5345a8335f9a81473b2630201f648f623cd56e713d78567d8480', '{"options": [{"option": 1, "label": "Yes"}, {"option": 2, "label": "No"}]}', '2100-01-01T00:00:00+00:00', NULL, '2100-01-01T00:00:00+00:00');
