-- Clear the capability snapshot the daemon seeds at boot.
DELETE FROM provider_model_capabilities;
DELETE FROM provider_capability_refresh_state;
