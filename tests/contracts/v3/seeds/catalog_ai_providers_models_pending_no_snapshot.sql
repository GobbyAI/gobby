-- No provider holds a capability snapshot, so every provider entry reads the pending payload.
DELETE FROM provider_model_capabilities;
DELETE FROM provider_capability_refresh_state;
