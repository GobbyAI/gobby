-- The enrolled operator's Telegram identity with its DM, and two operator DMs left pending.
-- The first already has its committed mailbox row, written as Python's mailbox writes it; the
-- second has none, so the recovery delivers it.
INSERT INTO comms_identities (id, channel_id, external_user_id, external_username, session_id, project_id, metadata_json)
VALUES ('c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0301', '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002', '700001', 'corpus_operator', NULL, NULL, '{"telegram_dm_conversation_id": "700001"}');
INSERT INTO comms_messages (id, channel_id, identity_id, direction, content, content_type, platform_message_id, session_id, status, metadata_json, created_at)
VALUES
  ('c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0311', '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002', 'c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0301', 'inbound', 'corpus operator line one', 'text', '9001', NULL, 'received', '{"operator_pending": true, "conversation_type": "private", "external_user_id": "700001", "chat_id": "700001"}', '2026-01-01T00:00:01Z'),
  ('c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0312', '5b0c7a1e-3f2d-4c8a-9e61-0c0a0c0a0002', 'c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0301', 'inbound', 'corpus operator line two', 'text', '9002', NULL, 'received', '{"operator_pending": true, "conversation_type": "private", "external_user_id": "700001", "chat_id": "700001"}', '2026-01-01T00:00:02Z');
INSERT INTO inter_session_messages (id, from_session, to_session, content, priority, sent_at, message_type, metadata_json, delivered_at)
VALUES ('c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0311', '779ce83b-b582-5ef5-9099-d8dda27f98c1', '779ce83b-b582-5ef5-9099-d8dda27f98c1', 'corpus operator line one', 'normal', '2026-01-01T00:00:03Z', 'telegram_message', '{"channel": "corpus-telegram", "communications_message_id": "c0a1e2d3-0b5e-4c6d-8e7f-0c0a0c0a0311"}', NULL);
