# Family policy files

Each recording family may own one hand-written file here, `<family>.json`, read by the
loader in `tests/contracts/pilot_policy.py` beside `pilot_policy.json`. The recorder's
`--pins` run never writes these files.

```json
{
  "family": "<family>",
  "cannot_record": [{"item": "...", "reason": "...", "owner": "..."}],
  "admits": ["<METHOD> <route>"],
  "routes": {"<block>": [{"method": "<METHOD>", "route": "<route>"}]},
  "tools": {"<block>": [{"server": "<server>", "tool": "<tool>"}]},
  "role_issuers": {"<role class prefix>": ["<family>_<case>"]}
}
```

- `family`, `cannot_record` and `admits` are required; `routes`, `tools` and
  `role_issuers` are optional.
  Any other key is a load error.
- `family` equals the file stem.
- `cannot_record` rows have the shape of the pilot's rows. They join the cannot-record
  index after the pilot's rows, each tagged with its family.
- `admits` entries are `"<METHOD> <route>"`, with an upper-case method and an absolute
  route. Each one names a route the pilot restricts as refusal-only or never sent. A
  success on that route is admitted for a case of this family only. Every other case is
  judged by the pilot policy alone.
- An `admits` entry can never name or cover an activation route, under any method. A
  literal route of the pilot's activation block, or a template such as
  `/api/admin/{action}` that matches one, is a load error. The send check also ignores
  a family admit on an activation route.
- `routes` and `tools` blocks have the shapes of the pilot's blocks. The loader merges
  them into the effective inventory as `<family>.<block>`. A block name already in use is
  a load error. So is a route pair or tool entry that the pilot or another family already
  lists, and a route pair that names or covers an activation route under any method.
- `role_issuers` has the shape of the pilot's block: each role class prefix maps to the
  cases that issue it. Every case name starts with `<family>_`; a case of another family,
  of no family, or listed under a second class (by the pilot or another family) is a load
  error. The recorder checks issued roles against the union of the pilot block and every
  family block, so a listed case that issues a class it is not listed under is still
  refused.
- On a path the pilot's activation block covers, the send check counts only that block's
  pairs and ignores every family admit and every other block, so only a session
  credential reaches an activation route, and only with the method the block lists.
