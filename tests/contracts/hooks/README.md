# Hook ingress sequences

`manifest.json` pins the Python checkout for these fixtures. Replay the Python sequences with `tests/contracts/test_hook_ingress_sequences.py` on the isolated test hub. The HTTP client calls the ASGI app in-process. Each case uses temporary spool files, a synthetic adapter and fixture envelopes. The observations contain HTTP status, body and cumulative adapter calls.

`execute_markers` checks machine refusal, initial execution, stored-response replay, the three conflict replies, and the STOP replay boundaries. Its clock and marker history are supplied by the fixture. It distinguishes reaching the adapter from returning a stored response even when both return the same body.
