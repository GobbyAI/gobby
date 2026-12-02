# Shared Code Graph Schema

This contract defines the live FalkorDB code graph produced by `gcode` and
consumed by code-index search and graph APIs.

## Graph

The shared code graph is the FalkorDB graph named `gobby_code`. Graph name
selection remains consumer-owned; `gcore` only carries FalkorDB connection
configuration.

Every node that belongs to a Gobby project carries a `project` property. Consumers
must include `project` in reads, and producers must include `project` in node
identity writes.

## Labels

`CodeFile`
: Source file indexed by gcode. Identity is `(project, path)`.

`CodeModule`
: Imported module or package. Identity is `(project, name)`.

`CodeSymbol`
: Definition or resolvable call target. Identity is `(project, id)`.

`ExternalSymbol`
: Resolved external call target outside the indexed project. Identity is
`(project, id)`.

`UnresolvedCallee`
: Call target that gcode could not resolve to an indexed or external symbol.
Identity is `(project, id)`.

## Relationships

Each relationship lists the exact property set the writer stores on it. The
`content_hash` is the content hash of the file version that wrote the
relationship. The `sync_token` is a short string, decimal nanoseconds and an
in-process counter joined by a colon, that names one sync of that file; the
per-file stale sweep deletes the version's relationships
whose token differs from the current sync's.

`IMPORTS`
: `CodeFile -> CodeModule`. Stores
`{content_hash, provenance, confidence, source_system, source_file_path, sync_token}`:
the importing file version, the extracted provenance with its confidence and
source system, the importing file path, and the sync token.

`DEFINES`
: `CodeFile -> CodeSymbol`. Ties each indexed definition to its containing file.
Stores `{content_hash, sync_token}` only. Readers derive the link metadata:
provenance `EXTRACTED`, confidence 1.0 and source system `gcode`, the source
file path from the file, and the source line and source symbol id from the
symbol. A relationship that still stores those properties reads its stored
values.

`CALLS`
: `CodeSymbol -> CodeSymbol`, `CodeSymbol -> ExternalSymbol`, or
`CodeSymbol -> UnresolvedCallee`. Stores `{file, line, content_hash, sync_token}`
only: the call's file and line, which key the relationship together with the
content hash, and the sync token. Readers derive the link metadata: provenance
`EXTRACTED`, confidence 1.0 and source system `gcode`, the source file path from
`file`, the source line from `line`, and the source symbol id from the caller. A
relationship that still stores those properties reads its stored values.

`INHERITS`
: `CodeSymbol -> CodeSymbol`, `CodeSymbol -> ExternalSymbol`, `CodeSymbol -> UnresolvedCallee`,
`ExternalSymbol -> CodeSymbol`, `ExternalSymbol -> ExternalSymbol`, `ExternalSymbol -> UnresolvedCallee`,
`UnresolvedCallee -> CodeSymbol`, `UnresolvedCallee -> ExternalSymbol`, or
`UnresolvedCallee -> UnresolvedCallee`. Explicit heritage from a derived type to
its base. Either endpoint may be a code symbol, external symbol, or unresolved
callee. Stores
`{file, line, content_hash, provenance, confidence, source_system, source_file_path, source_line, source_symbol_id, sync_token}`:
the owner file and line, which key the relationship together with the content
hash, the extracted provenance with its confidence and source system, the source
file path (which heritage deletes match on), the source line, the source symbol
id, and the sync token.

`EXTENDS`
: `CodeSymbol -> CodeSymbol`, `CodeSymbol -> ExternalSymbol`, `CodeSymbol -> UnresolvedCallee`,
`ExternalSymbol -> CodeSymbol`, `ExternalSymbol -> ExternalSymbol`, `ExternalSymbol -> UnresolvedCallee`,
`UnresolvedCallee -> CodeSymbol`, `UnresolvedCallee -> ExternalSymbol`, or
`UnresolvedCallee -> UnresolvedCallee`. Same endpoint set and properties as
INHERITS:
`{file, line, content_hash, provenance, confidence, source_system, source_file_path, source_line, source_symbol_id, sync_token}`.

`IMPLEMENTS`
: `CodeSymbol -> CodeSymbol`, `CodeSymbol -> ExternalSymbol`, `CodeSymbol -> UnresolvedCallee`,
`ExternalSymbol -> CodeSymbol`, `ExternalSymbol -> ExternalSymbol`, `ExternalSymbol -> UnresolvedCallee`,
`UnresolvedCallee -> CodeSymbol`, `UnresolvedCallee -> ExternalSymbol`, or
`UnresolvedCallee -> UnresolvedCallee`. Same endpoint set and properties as
INHERITS, including external-symbol sources implementing a project trait:
`{file, line, content_hash, provenance, confidence, source_system, source_file_path, source_line, source_symbol_id, sync_token}`.

## Consumer Contract

Consumers read this graph through the code-index graph boundary and retain
project scoping. Graph-dependent HTTP routes return `503` with
`Code graph not available` when the graph service is unavailable. Search paths
that can retain lexical results report degradation for unavailable graph data.
