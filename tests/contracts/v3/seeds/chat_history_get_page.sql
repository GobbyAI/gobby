-- Five messages of the paged conversation; the page after seq 1 with a limit of 2 holds seqs 2
-- and 3, and max_seq still reports 5.
INSERT INTO chat_messages (id, conversation_id, role, content, seq, created_at)
VALUES
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1101', 'corpus-chat-page', 'user', 'corpus line one', 1, '2026-01-01T00:00:01Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1102', 'corpus-chat-page', 'agent', 'corpus line two', 2, '2026-01-01T00:00:02Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1103', 'corpus-chat-page', 'user', 'corpus line three', 3, '2026-01-01T00:00:03Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1104', 'corpus-chat-page', 'agent', 'corpus line four', 4, '2026-01-01T00:00:04Z'),
  ('c4a7e2d1-5b3f-4e8a-9c61-0c0a0c0a1105', 'corpus-chat-page', 'user', 'corpus line five', 5, '2026-01-01T00:00:05Z');
