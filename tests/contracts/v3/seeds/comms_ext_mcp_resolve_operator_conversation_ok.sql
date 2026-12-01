-- The enrolled operator's Telegram identity on the startup Telegram channel, with its DM.
INSERT INTO comms_identities (id, channel_id, external_user_id, external_username, session_id, project_id, metadata_json)
VALUES ('c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0201', '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002', '700001', 'corpus_operator', NULL, NULL, '{"telegram_dm_conversation_id": "700001"}')
ON CONFLICT DO NOTHING;
