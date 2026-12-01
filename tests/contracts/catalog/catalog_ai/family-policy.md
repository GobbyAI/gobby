# AI family policy

## Rust replay debt

Rust seed loader must accept content_base64 file seeds (tests/contracts/recorder_v3_seeds.py, key content_base64)

Rust replay must honour provider_loopback match order "request" (sort by fake, method, path, query, body; tests/contracts/catalog/daemon_cases.py RequestOrderedCapture) and refuse any other order value

Rust replay must expand @loopback:<name>@ in request templates to the fake's base URL at send time

Rust replay must arm hold_qdrant on the disposable proxy, discard case holds at teardown, and capture sorted aliases and exact collection point counts through qdrant_state after the answer.

Rust replay must create the declared Qdrant startup collections and aliases in the disposable container before starting the daemon.

Rust replay must poll the disposable Qdrant in qdrant_state until the declared collection is absent, then capture state or fail the case at its declared deadline.

Rust replay must honor restart_daemon by waiting for the declared held request, crashing only the run's own daemon, dropping the held request, and continuing on a fresh client with the same database, run root, and fakes.

## LM Studio embedding switch recordings

| Case | Replay expectation |
| --- | --- |
| `catalog_ai_switch_start_lmstudio_loaded_model` | Select the sole loaded embedding model, measure 768 dimensions despite the 1024-dimensional catalog entry, and start the switch with a persisted journal. The run-local CLI stub ends background staging before a second provider probe. |
| `catalog_ai_switch_start_lmstudio_model_count` | Return HTTP 400 when no embedding model is loaded, even if a chat model is loaded. |

## Qdrant embedding switch recordings

| Case | Replay expectation |
| --- | --- |
| `catalog_ai_switch_abort_already_flipping` | Return HTTP 409 with `too_late` while the resumed flip's Qdrant alias read is held. |
| `catalog_ai_switch_start_complete` | Stage and build an empty 1024-dimensional generation, repoint the active aliases, commit the config and remove the retired collections. The project seed isolates the rollover from unrelated tool embeddings. |
| `catalog_ai_switch_start_legacy_bare_flip` | Replace the two bare legacy collections with aliases pointing at the new physical collections. |
| `catalog_ai_switch_resume_legacy_flip` | Keep the already-installed aliases and their physical targets when resuming the interrupted flip. |
| `catalog_ai_switch_resume_gc_legacy_alias` | Keep the bare legacy name as an active alias while deleting the other retired physical collection. |
| `catalog_ai_switch_resume_gc_generation_ack` | Collect the retired physical collection with a compatible acknowledgement for the committed generation and revision. |
| `catalog_ai_switch_start_crash_flip_before_alias` | Crash the daemon on the alias read before either alias is created, then resume the persisted flip on the replacement daemon. The completed switch replaces the journal, both aliases point to the staged collections, and the retired collections are removed. |
| `catalog_ai_switch_start_crash_flip_after_memory_alias` | Crash the daemon at the tool collection delete after the memory alias is in place. Resume installs the tool alias, commits the target generation, and removes the retired collections. |
| `catalog_ai_switch_start_crash_flip_after_tool_alias` | Persisted-state resume with both aliases already pointing at the staged targets and the flipping journal still present. Commit the target generation and remove the retired collections. |
| `catalog_ai_switch_start_crash_promote_staged_vectors` | Persisted-state resume after graph vector promotion, with both aliases on the staged targets and the flipping journal and old serving config still present. Commit the target generation and remove the retired collections. |
| `catalog_ai_switch_start_crash_complete_before_active` | Persisted-state resume from the committed generation with the journal cleared and retired collections still present. Resume returns `not_found` and leaves the collections in place. |
| `catalog_ai_switch_start_crash_gc_delete` | Crash the daemon on a retired-collection delete during GC. Resume returns `not_found` and leaves the held delete's collection in place. |
| `catalog_ai_switch_start_crash_staging_journal` | Start a switch and crash on the first stage dimension probe after the staging journal is durable. Resume validates the provider and completes the generation rollover. |
| `catalog_ai_switch_start_crash_stage_checks` | Persisted-state resume from the staging journal that preceded the building phase write. The new daemon repeats stage checks, builds the generation, flips both aliases, and collects retired collections. |
| `catalog_ai_switch_start_crash_build_before_names` | Crash on creation of the staged tool collection after the staged memory collection exists and before the journal records the physical names. Resume reuses the memory collection, creates the tool collection, and completes the switch. |
