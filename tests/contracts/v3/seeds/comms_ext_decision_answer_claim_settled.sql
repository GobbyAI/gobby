-- True once the claimed decision answer's turn has ended, delivered or not.
SELECT EXISTS (
  SELECT 1 FROM comms_messages
  WHERE metadata_json->>'answer_delivery' = 'responder'
    AND metadata_json->>'answer_outcome' IN ('delivered', 'failed', 'in_doubt')
);
