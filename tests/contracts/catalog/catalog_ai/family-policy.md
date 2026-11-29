# AI family policy

## Rust replay debt

Rust seed loader must accept content_base64 file seeds (tests/contracts/recorder_v3_seeds.py, key content_base64)

Rust replay must honour provider_loopback match order "request" (sort by fake, method, path, query, body; tests/contracts/catalog/daemon_cases.py RequestOrderedCapture) and refuse any other order value

Rust replay must expand @loopback:<name>@ in request templates to the fake's base URL at send time

Rust replay must arm hold_qdrant on the disposable proxy, discard case holds at teardown, and capture sorted aliases and exact collection point counts through qdrant_state after the answer.

Rust replay must create the declared Qdrant startup collections and aliases in the disposable container before starting the daemon.

Rust replay must poll the disposable Qdrant in qdrant_state until the declared collection is absent, then capture state or fail the case at its declared deadline.

## LM Studio embedding switch recordings

| Case | Replay expectation |
| --- | --- |
| `catalog_ai_switch_start_lmstudio_loaded_model` | Select the sole loaded embedding model, measure 768 dimensions despite the 1024-dimensional catalog entry, and start the switch with a persisted journal. The run-local CLI stub ends background staging before a second provider probe. |
| `catalog_ai_switch_start_lmstudio_model_count` | Return HTTP 400 when no embedding model is loaded, even if a chat model is loaded. |
