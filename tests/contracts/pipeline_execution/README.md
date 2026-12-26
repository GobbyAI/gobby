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

## Runtime, control, and cron

`runtime.json` records the Python workflow registry and HTTP pipeline router
over the real executor and isolated storage. The subprocess boundary returns
synthetic results and records the rendered commands. The cron section records
the worker reply and the committed child link before the scheduler continues the
execution. Identifiers, approval tokens, and timestamps are normalized for
replay while preserving their relationships and null values.

Replay with the protected test hub configured:

```sh
GOBBY_TEST_PROTECT=1 uv run --no-sync pytest \
  tests/contracts/test_pipeline_execution_runtime.py -q
```

Use the same scratch recording procedure above with
`GOBBY_PIPELINE_RUNTIME_CORPUS` as the output and replay path.

## Completion waits

`wait.json` records the executor's return or exception, persisted execution and
step state, and completion registry state for three full runs. The cases cover
a zero timeout with a stored result, an `error` status without an `error` key,
and an unregistered synthetic ID that is not a UUID.

Replay with the protected test hub configured:

```sh
GOBBY_TEST_PROTECT=1 uv run --no-sync pytest \
  tests/contracts/test_pipeline_execution_wait.py -q
```

Use `GOBBY_PIPELINE_WAIT_CORPUS` to select the scratch recording or replay path.

## MCP steps

`mcp.json` records full Python execution and resume with a synthetic tool proxy.
It captures dict and SDK replies, the resulting execution and step state, and
the repeated calls when a failed run resumes from a completed step.

Replay with the protected test hub configured:

```sh
GOBBY_TEST_PROTECT=1 uv run --no-sync pytest \
  tests/contracts/test_pipeline_execution_mcp.py -q
```

Use `GOBBY_PIPELINE_MCP_CORPUS` to select the scratch recording or replay path.

## Completion delivery

`completions.json` records how a finished execution reaches its durable
subscribers. Each case starts through the `run_pipeline` tool from a seeded
child session, so the parent and child lineage are registered in the completion
registry and stored as durable subscriber rows. The registry's wake callback
records each call's arguments and its return value around the real wake
dispatcher, which stores the inter-session message. For each subscriber the
corpus records the stored execution row, its steps, the subscriber's
inter-session messages with content, type, priority and metadata, the wake
calls, the durable subscriber rows left afterwards, and the registry state.

The cases cover a completed run, a run failed by a step exception, a run failed
by the failed-step check after its steps finish, a failed run resumed to
completion through the `resume_pipeline` tool, a completed run with a
continuation prompt, and a subscriber whose session does not exist next to one
that does. Generated execution and message IDs become ordered placeholders, and
timestamps become markers that preserve null values.

Replay with the protected test hub configured:

```sh
GOBBY_TEST_PROTECT=1 uv run --no-sync pytest \
  tests/contracts/test_pipeline_execution_completions.py -q
```

Use `GOBBY_PIPELINE_COMPLETIONS_CORPUS` to select the scratch recording or
replay path.

## Execution tools

`tools.json` records the 13 execution tools of the Python workflow registry and
the `pipeline:` tools it builds for exposed definitions. It holds the full input
schemas, the exposed tools before and after definitions change, the refusals of
each tool, list and search pages, history clearing, and the value conversion of
`pipeline_eval` as Python's type and text. A reply that Python raised is stored
as `raised` with the exception's type.

`routes` sends the same calls through MCP `call_tool`, both REST call routes and
the WebSocket tool call. Each row keeps only the parts that tell a refusal, a
tool's answer and a started run apart. The first three check the arguments
against the listed schema and refuse a text for a number; the WebSocket route
calls the registry directly, which converts it and checks nothing else. The
other sections call the registry directly too.

`sessions` records the child session of a run started by `run_pipeline` and by an
exposed tool, and whether its parent and project are the caller's.

Replay with the protected test hub configured:

```sh
GOBBY_TEST_PROTECT=1 uv run --no-sync pytest \
  tests/contracts/test_pipeline_execution_tools.py -q
```

Use `GOBBY_PIPELINE_TOOLS_CORPUS` to select the scratch recording or replay path.
