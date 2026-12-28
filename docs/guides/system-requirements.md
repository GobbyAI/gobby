# System Requirements

The current local installation runs a Python daemon backed by a managed Docker
Compose stack: PostgreSQL, Qdrant, and FalkorDB. The daemon is small; the
datastore stack drives most hardware and Docker requirements. Remote bootstrap
and preflight also exist, with the limits described below.

Use this guide to decide what has to be installed before running Gobby.

## Quick Matrix

| Setup | Required | Good default |
|-------|----------|--------------|
| Local Gobby hub | Python 3.13+, `uv`, Docker with Compose v2, the managed PostgreSQL/Qdrant/FalkorDB stack, and the listed local ports | 4+ CPU cores, 16 GB RAM, SSD/NVMe storage |
| Daemon + web UI | Daemon requirements; installed UI is served on port 60887 | 16 GB RAM |
| Local embedding model | LM Studio with `lms` or Ollama with `ollama` | 16 GB RAM, GPU or unified memory when also running a chat model |
| Local generation (LM Studio, Ollama, vLLM / vllm-metal) | Operator-managed runtime plus a named `ai.generation.endpoints` entry; Gobby does not start the server | 16+ GB RAM or unified memory; GPU or Apple Silicon for chat models |

Hardware figures here are planning estimates, not enforced minimums or measured
capacity guarantees. Model size, concurrency, and stored data determine actual usage.

An embedding provider remains optional. Choosing `None` disables semantic
embedding work, but does not skip installation or startup of the managed
datastore stack.

## Platform Notes

Gobby is packaged as a Python 3.13+ application and is developed for local developer machines.
The practical platform requirements are mostly set by Python, Docker, and whichever embedding
provider you choose.

| Platform | Notes |
|----------|-------|
| macOS | Docker Desktop provides the Linux VM for the PostgreSQL hub, Qdrant, and FalkorDB. Apple Silicon is a practical target for the local full stack. Raise the vnode ceiling before working in a large Rust or monorepo checkout: see [The Daemon's Git Commands Time Out On macOS](#the-daemons-git-commands-time-out-on-macos). |
| Linux | Use Docker Engine plus the Docker Compose plugin. Linux avoids the Docker Desktop VM memory allocation step. |
| Windows | Use Windows 10/11 with WSL2 for Docker-based services. Local shell tooling and filesystem paths should be verified in the target environment. |

Docker Compose v2 is required on the local datastore-owning hub. Current
`datastore_mode: remote` skips local Compose provisioning and lifecycle and
checks the configured remote services instead. It is the transitional Python
bridge, not the planned thin-node runtime. Generic external PostgreSQL is not
a substitute for the managed hub schema and service contract.

ROADMAP.md decisions 11, 13, and 17 settle the destination: thin nodes perform
machine-local duties and datastores remain on the hub. Physical M0 acceptance
is still separate from isolated transport tests; the
[historical runbook](remote-docker-acceptance.md#current-status) records its
current files-owner limitation.

## Daemon

The daemon is a native Python process with a local PostgreSQL hub, FastAPI HTTP
server, WebSocket server, and optional UI dev server.

| Resource | Current value |
|----------|---------------|
| Python | 3.13+ (`requires-python = ">=3.13"`) |
| Package runner | `uv` for source/development commands such as `uv run gobby start` |
| Database | Local PostgreSQL hub configured through `bootstrap.yaml` `database_url` |
| HTTP API | `localhost:60887` by default |
| WebSocket | `localhost:60888` by default |
| Installed Web UI | `localhost:60887` by default |
| Dev Web UI | `localhost:60889` when `gobby ui dev` is running |
| Bind host | `localhost` by default |
| Disk | 1 GB for code/dependencies plus PostgreSQL data and transcript growth |
| RAM | Hundreds of MB idle; plan 1-2 GB when many sessions, hooks, or MCP calls are active |

Bootstrap settings live in `src/gobby/install/shared/config/bootstrap.yaml` and are copied into
the user configuration area during setup. Most runtime configuration then moves into the local
database and is managed by the UI or `gobby-config` MCP tools.

## Managed Datastore Stack

Gobby ships a unified Docker Compose service template with three required local
profiles: PostgreSQL, Qdrant, and FalkorDB. A full install provisions all three,
independent of the selected embedding provider.

| Service | Image | Default endpoint | Purpose |
|---------|-------|------------------|---------|
| PostgreSQL | `gobby-postgres-local:18-pgsearch` | `127.0.0.1:60891` | Authoritative relational storage and `pg_search` indexing |
| Qdrant | `qdrant/qdrant:latest` | `http://localhost:6333` | Vector storage for semantic search and code-symbol embeddings |
| FalkorDB | `falkordb/falkordb:6.4.0-redis`, pinned by digest | Redis protocol `127.0.0.1:16379`, Browser `http://localhost:13000` | Graph storage for graph-augmented search and memory relationships |

The installer writes the Compose file under `~/.gobby/services/docker-compose.yml`.
In local mode, `gobby start` starts all profiles and waits for their health
checks before launching the daemon. Remote mode does not manage those local
containers.

Run the default installer to configure hooks, an embedding provider, and the
required managed services:

```bash
uv run gobby install
```

Re-running bare `uv run gobby install` repairs the required stack in place: it
reuses the stored PostgreSQL DSN and FalkorDB secret and never rotates them.
Named components (`uv run gobby install rtk`, `uv run gobby install claude`, ...)
reinstall one piece of an existing install without touching the stack.

## Embeddings

Semantic search needs an embedding endpoint. Gobby uses OpenAI-compatible embedding APIs and
stores vectors in Qdrant when the local vector stack is enabled.

| Provider path | Typical model/config | Notes |
|---------------|----------------------|-------|
| Ollama | `nomic-embed-text`, `http://localhost:11434/v1` | Uses the `ollama` CLI, 768 dimensions |
| LM Studio | `text-embedding-nomic-embed-text-v1.5@f16`, `http://localhost:1234/v1` | Uses the `lms` CLI, 768 dimensions |
| OpenAI | `text-embedding-3-small` with an OpenAI API key | Hosted embeddings, 1536 dimensions |
| vLLM / vllm-metal | Served model resolved from `/v1/models` (e.g. `Qwen/Qwen3-Embedding-0.6B`), operator-chosen `api_base` | Operator-started server on its own port (one model per process, separate from generation); dim probed from the endpoint |
| None | No embedding provider | Managed datastores still install and start; semantic embedding work is disabled |

The default configuration model is `nomic-embed-text` with 768 dimensions. Installer-selected
OpenAI embeddings set dimensions to 1536. If you change models, make sure `embeddings.dim`
matches the model output.

For provider details, see [search.md](./search.md).

## Local generation runtimes

Gobby does not install, launch, or stop local chat servers. Start the runtime
yourself, then add a named endpoint under `ai.generation.endpoints`. Canonical
vLLM and vllm-metal share the Gobby protocol value `vllm`.

| Runtime | Typical `api_base` | Gobby protocol | Notes |
|---------|--------------------|----------------|-------|
| LM Studio | `http://localhost:1234` | `lmstudio` | `lms` CLI; web chat via Codex OSS |
| Ollama | `http://localhost:11434` | `ollama` | `ollama` CLI; web chat via Codex OSS |
| vLLM | `http://localhost:8000/v1` | `vllm` | CUDA/ROCm hosts; web chat via Codex config-override (`wire_api="responses"`), not `--oss`. Tool calling requires `--enable-auto-tool-choice --tool-call-parser <parser>` (`hermes` for Qwen) |
| vllm-metal | `http://localhost:8000/v1` | `vllm` | Apple Silicon/MLX plugin; same protocol as canonical vLLM, including the `--enable-auto-tool-choice --tool-call-parser <parser>` tool-calling flags. Install: [vllm-metal installation](https://docs.vllm.ai/projects/vllm-metal/en/latest/installation/) |

Copy-pasteable endpoint YAML, the `model: auto` exactly-one rule, and API-key
handling live in [llm-features.md](./llm-features.md).

## Memory And Search Footprint

The full local search footprint depends on your data volume.

| Component | Working requirement |
|-----------|---------------------|
| PostgreSQL | Grows with sessions, tasks, transcripts, memories, and task history |
| Qdrant | Grows with vector count and dimensions; SSD/NVMe storage is strongly preferred |
| FalkorDB | Grows with extracted entities and relationships |
| Embedding provider | Small embedding models can run on CPU; local chat models loaded alongside them dominate RAM/VRAM |

Docker Desktop users should allocate enough VM memory for both Qdrant and FalkorDB. A practical
floor is 8 GB assigned to Docker for small local use; 12-16 GB gives better headroom once vector
collections and graph data grow. Leave at least 4 GB for the host OS.

On Linux, Docker Engine uses host memory directly, so there is no Docker Desktop allocation
slider. You still need enough RAM for the daemon, Docker services, and any local embedding/chat
models running at the same time.

## Ports

Default ports are chosen to avoid common development-server conflicts.

| Port | Owner |
|------|-------|
| 60887 | Gobby HTTP API and installed web UI |
| 60888 | Gobby WebSocket server |
| 60889 | Gobby dev web UI |
| 60891 | Gobby PostgreSQL hub (Docker, mapped from container port 5432) |
| 6333 | Qdrant HTTP |
| 6334 | Qdrant gRPC |
| 13000 | FalkorDB Browser |
| 16379 | FalkorDB Redis protocol, mapped from container port 6379 |

If a port is already in use, change the matching bootstrap/config value before starting the
daemon or pass the relevant installer flag where one exists. Qdrant exposes
`--port` on `gobby qdrant install`. FalkorDB defaults to host ports 13000/16379;
the Compose template accepts `GOBBY_FALKORDB_BROWSER_PORT` and
`GOBBY_FALKORDB_PORT`, and the runtime resolves the Redis port from configuration.
Keep advertised endpoints and Compose mappings consistent.

## Storage

Use SSD or NVMe storage for any full-stack local install. PostgreSQL, Qdrant,
and FalkorDB all suffer on slow or networked filesystems under write-heavy use.

Prefer Docker named volumes for PostgreSQL, Qdrant, and FalkorDB data. The
shipped Compose template uses named volumes:

| Volume | Purpose |
|--------|---------|
| `gobby_qdrant_data` | Qdrant vector storage |
| `gobby_falkordb_data` | FalkorDB graph data |
| `gobby_postgres_data` | PostgreSQL hub data |

Hub-owned `USER.md`, `_personal`, and chat attachments are not those volumes. They
live in a host bind directory. See [Hub-owned files home](#hub-owned-files-home).

## Hub-owned files home

The `_personal` tree, chat attachments, and the working profile are hub semantics.
There is one copy, on the hub host. The hub-local profile path is
`<files_home>/USER.md`. It is not `$GOBBY_HOME/personal/USER.md`.

Writers never create the `files_home` root. Provision that existing
absolute directory on the hub first, then install, then migrate, then start.

### Hub host

1. Create the bind directory yourself. On a standalone or laptop hub use
   `$GOBBY_HOME/files` (typically `~/.gobby/files`). A dedicated server may
   use `/var/lib/gobby/files`. It must already exist, must not be a
   filesystem root, and must be disjoint from `$GOBBY_HOME/personal`
   and `$GOBBY_HOME/projects`.
2. Install against that directory:

   ```bash
   uv run gobby install --files-home "$HOME/.gobby/files"
   ```

3. Upgrade or stop every remote before migrate. Copy leftover node-local
   `USER.md`, personal tree, and project attachments onto the hub's
   legacy source locations first (`$GOBBY_HOME/personal`,
   `$GOBBY_HOME/projects/<id>/attachments`). This campaign does not collect
   files from other machines.
4. With the hub daemon stopped, migrate, then start:

   ```bash
   uv run gobby files migrate
   uv run gobby start
   ```

Do not run `gobby start` until migrate has finished. Migrate holds the
maintenance singleton while the daemon is stopped.

### Remote node

Remote bootstrap requires `hub_daemon_url` (the hub owner's HTTP origin,
not `daemon_url`) and refuses `files_home`. Enroll the node with
`gobby auth login`; it stores this machine's hub-issued key as `api_key` in
the owner-only bootstrap. Remote `gobby install` authenticates with that key.
Use an HTTPS hub. For an intentional non-loopback HTTP connection, pass
`--insecure` to `gobby auth login`.

```yaml
datastore_mode: "remote"
hub_daemon_url: "https://<hub-host>"
```

```bash
uv run gobby auth login
uv run gobby install
```

Remote intro and profile writes use `PUT /api/files/user-md` on
`hub_daemon_url`. They do not create `~/.gobby/personal`.

The owner contract lives in
[hub-owned-files-home.md](../architecture/hub-owned-files-home.md).

## Troubleshooting

### `uv run gobby install` Cannot Start Docker Services

Verify Docker is installed, running, and provides the `docker compose` command.
Re-run with the daemon stopped after resolving the Docker or Compose health
error. A local hub install requires the managed stack; remote mode has its own
connectivity and owner-authentication preflight.

### Qdrant Is Not Healthy

Check that port 6333 is free and that the `gobby_qdrant_data` volume is writable. You can install
or reinstall Qdrant with:

```bash
uv run gobby qdrant install --port 6333
```

### FalkorDB Authentication Fails

The installer generates the FalkorDB password on first provisioning and stores
it as the `falkordb_password` secret; installs never rotate it. Rotate it
explicitly, then restart so the container is recreated with the new value:

```bash
uv run gobby datastores rotate-password falkordb
uv run gobby restart
```

The configured auth value is stored in Gobby configuration, and the Compose
container receives the password through `GOBBY_FALKORDB_PASSWORD`.

### The Daemon's Git Commands Time Out On macOS

Symptom: daemon logs repeat `Git command timed out`, hooks feel slow or stop
applying, and `git status --untracked-files=all` in the checkout takes seconds.

One possible cause is vnode-cache pressure from a large build tree. First
compare an ordinary Git invocation with the daemon's timeout and inspect disk
load and untracked-file counts; a timeout alone does not identify this cause.
Check the current vnode count and ceiling:

```bash
sysctl kern.maxvnodes kern.num_vnodes
```

If diagnostics establish vnode pressure, an operator can test a higher ceiling
and persist the selected value with a LaunchDaemon. The following is a privileged
example, not an installer requirement; choose a value appropriate to the host:

```bash
sudo sysctl kern.maxvnodes=1048576
sudo tee /Library/LaunchDaemons/local.gobby.maxvnodes.plist >/dev/null <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>local.gobby.maxvnodes</string>
    <key>ProgramArguments</key>
    <array>
        <string>/usr/sbin/sysctl</string>
        <string>kern.maxvnodes=1048576</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
</dict>
</plist>
PLIST
sudo launchctl bootstrap system /Library/LaunchDaemons/local.gobby.maxvnodes.plist
```

Cached vnodes climbing past the old ceiling afterwards confirms it took effect.

Keep the file count down as well. Gobby gives each Cargo checkout a deterministic
build directory under `~/.gobby/cache/cargo-target-v2/<project_id>/`, plus a sibling
`-agent` directory for unsandboxed spawned agents, which build with a different
Cargo home, and removes both with the managed worktree or clone. This prevents
cross-checkout artifact reuse but means concurrent checkouts can each hold large
target trees. A checkout that already
has a real `target/` directory or foreign symlink keeps it. Any other large untracked
tree inside a checkout costs the same on every walk, so keep scratch output outside
the repository or in an ignored path.

### Local Embeddings Are Slow

Use a smaller embedding model, switch to a hosted embedding endpoint, or disable embeddings when
semantic search is not required. If a local chat model is also loaded, it usually consumes far
more RAM or VRAM than the embedding model.

## See Also

- [configuration.md](./configuration.md) - Daemon and project configuration
- [llm-features.md](./llm-features.md) - Generation endpoint candidates, vLLM, and vllm-metal
- [providers-and-models.md](./providers-and-models.md) - Provider catalogs and web-chat transports
- [search.md](./search.md) - Search and embedding configuration
- [memory.md](./memory.md) - Memory backend configuration
- [hub-owned-files-home.md](../architecture/hub-owned-files-home.md) - Hub files owner contract
- [CONTRIBUTING.md](../../CONTRIBUTING.md) - Development environment setup

_Last verified: 2026-09-13_
