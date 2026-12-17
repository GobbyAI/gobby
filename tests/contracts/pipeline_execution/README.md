# Pipeline execution storage corpus

`store.json` records Python's execution, step, history and subscriber storage
operations through the isolated PostgreSQL test hub. Those four sections can be
replayed independently by native storage tests. Execution and project IDs are
synthetic and fixed. Timestamp markers preserve whether a column was populated.
The generated step row ID is normalized. Subscriber lists are sorted where the
storage API specifies no order.

Replay the committed snapshot with the protected test hub configured:

```sh
GOBBY_TEST_PROTECT=1 uv run --no-sync pytest \
  tests/contracts/test_pipeline_execution_store.py -q
```

To re-record, set `GOBBY_CORPUS_RECORD=1` and set
`GOBBY_PIPELINE_STORE_CORPUS` to a new, absolute scratch file path. Run the same
test, then run it again with the scratch path and recording disabled to check
the result. Review the diff before replacing the committed snapshot. The
`python_sha` field identifies the Python source used by the recording.
