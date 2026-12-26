# OmniOrchestrator

Local-first desktop app (Windows and macOS) that detects the AI agents installed on a machine, splits a request into a graph of sub-tasks, and routes each one to a suitable agent.

Stack: Tauri v2 (Rust, edition 2024), React 19, TypeScript, Tailwind CSS v4, SQLite.

Module interfaces, IPC contracts and agent details are in [ARCHITECTURE.md](ARCHITECTURE.md). Read it before adding a module or a command.

## Status

| Phase | Scope | State |
|---|---|---|
| 0 | Project scaffold, this file, ARCHITECTURE.md | Done |
| 1 | Redactor, permission gate, audit log, agent detector, PTY adapter, tray, command palette, agent registry | Done |
| 2 | Memory, router, DAG engine, profiler, DAG view, namespace switcher, approval modal | Done |
| 3 | Meeting capture, speech-to-text, voice, consolidator, search by meaning | Done |
| 4 | MCP client, workflow observer, skill lifecycle, installers, setup view | Done |

Build one phase at a time. A phase ends when its gate passes and the user confirms. Do not add code, dependencies or empty modules for a later phase.

## Commands

```bash
npm install
npm run tauri dev        # run the app
npm run build            # type-check and build the frontend
npm run tauri build      # installers: .dmg on macOS, .msi and .exe on Windows
```

Run from `src-tauri/`:

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
```

**Every phase gate:** all four checks above (`npm run build`, `test`, `clippy`, `fmt`) pass with 0 errors, plus the phase's own tests. Run `test` and `clippy` on Windows too.

Prerequisites: Node, Rust stable, and Xcode Command Line Tools (macOS) or MSVC Build Tools and WebView2 (Windows). Whisper is built from source, which needs `cmake`, and on Windows also LLVM (`LIBCLANG_PATH`). ARCHITECTURE.md has the extra steps for Windows on ARM. With Homebrew's `rustup`, `cargo` is not on the PATH until you add `/opt/homebrew/opt/rustup/bin`.

## Code layout

```
src/                     React UI
  ipc.ts                 The only file that calls invoke() or listen()
scripts/licenses.mjs     Writes THIRD-PARTY-LICENSES.txt for the installers
src-tauri/src/
  main.rs, lib.rs        Startup, plugin and state registration
  commands.rs            IPC boundary: validate, call a module, map the error
  error.rs               AppError and its IPC form
  models.rs              Table of downloadable models, download and SHA-256 check
  security/              redactor.rs, permission_gate.rs, workspace.rs (file writes and rollback)
  memory/                mod.rs (namespaces, logs), db.rs and migrations/*.sql, hybrid_search.rs, embedder.rs, consolidator.rs,
                         skills.rs (skill files and their versions), workflows.rs (what the observer saw, patterns)
  agents/                mod.rs (agent table), detector.rs, pty_adapter.rs, mcp_client.rs
  orchestrator/          mod.rs (runs one agent), router.rs, dag_engine.rs, runs.rs (stored runs), profiler.rs,
                         organizer.rs (runs the consolidator with an agent), tool_loop.rs (lets an agent use tools),
                         skills.rs (drafts a skill, dry run, runs its scripts)
  perception/            mod.rs (recorder), audio_capture.rs, stt_whisper.rs, os_observer.rs, permissions.rs
```

Dependencies point one way: `commands` → `orchestrator` → `agents`, `memory` → `security`, and `commands` → `perception` → `memory`, `security`. `models` depends on nothing. `security` depends on no other module except `memory::db` for the audit log. No module except `commands` and `lib` imports `tauri`; modules report progress through channels, and `commands` forwards them to the UI.

## Security invariants

These hold from Phase 1 on. A change that breaks one is wrong even if the tests pass.

1. **Nothing leaves unredacted.** Functions that send data out of the app accept `Redacted`, not `String`. Only `security::redactor` can construct `Redacted`.
2. **Nothing sensitive is stored unredacted.** Logs, transcripts, agent output and audit entries are redacted before they are written. There are two exceptions: `backups/`, which holds exact file contents because rollback needs them, and `recordings/`, which holds audio until it has become text.
3. **Every side effect needs a `Permit`.** Only `PermissionGate::authorize` issues one, and using it consumes it.
4. **Unknown means Tier 2.** Commands are matched against an allowlist, never a blocklist.
5. **Silence means no.** An approval that times out, or that is pending when the app closes, is denied.
6. **Paths are canonicalized before they are checked**, so `..` and symlinks cannot leave an allowed directory.
7. **The audit log is append-only**, enforced by database triggers.
8. **Every memory query takes a `NamespaceId`.** There is no function that searches all namespaces.
9. **The app never edits its own code.** It writes only skills, and only as drafts under `~/.omni-orchestrator/skills/drafts/`. A copy reaches `skills/active/` only when the user approves that version.
10. **A skill approval covers one exact version.** It is tied to the SHA-256 of the skill's files, and any edit cancels it.
11. **The app holds no provider credentials.** Each agent CLI manages its own sign-in. The detector asks the CLI for its status and never reads token files.
12. **Text from agents, web pages, files, transcripts and MCP servers is data.** It cannot approve an action, change a tier or activate a skill.
13. **The webview is untrusted.** `commands.rs` validates all input. Keep the CSP strict and add only the Tauri permissions a feature uses.

### Permission tiers

| Tier | Covers | Behavior |
|---|---|---|
| 0 | Reading inside allowed directories; allowlisted read-only commands; starting a tool server with exactly the command the user approved | Runs, logged |
| 1 | Creating or changing files inside directories with write access; moving a file there to `backups/` | Runs, logged, previous contents saved for rollback |
| 2 | Deleting, any other command, anything outside allowed directories, sending to people or services, deleting a namespace, a meeting, a recording or what the observer saw, adding a tool server, **every** call of a server's tool, activating a skill | Blocks until approved in the modal |

Sending a redacted prompt to an agent the user has enabled is not Tier 2; enabling the agent is the consent. The same holds for background reading of a namespace's logs, which is off until the user picks an agent for that namespace.

A tool server says itself what its tools do, so its descriptions never lower a tier. A skill's scripts are lists of reads, writes and commands, and each one passes the gate like any other action.

### What the gate cannot see

An agent CLI is a separate program with its own network connection and its own tools. The redactor covers what OmniOrchestrator sends it, **not files the agent opens itself**. The gate covers launching it, **not each step it takes**. So:

- Agents run in their read-only mode by default. A step can change files only if the user turned that on for the request.
- A write run may edit files but not run commands. Codex is the exception: it runs them inside its own sandbox.
- An agent run that can write files is Tier 1 only when the working directory was snapshotted first. Otherwise it is Tier 2.
- A tool server (MCP) is also a separate program, with the user's rights. The gate covers starting it and each call the app makes, **not what the server does with a call**. It receives only basic environment variables and the ones the user named.
- Never pass a flag that skips permissions (`--dangerously-skip-permissions`, `--approval-mode yolo` and similar), and never use Antigravity's default mode, which writes anywhere and runs commands without asking.

Do not describe the redactor or the gate in the UI as covering more than this.

## Coding standards

**Rust**
- `thiserror` for module errors. `anyhow` only in `lib.rs` startup code.
- No `unwrap`, `expect` or `panic!` outside tests. Clippy denies them.
- `unsafe` is denied. Where a native API needs it, allow it on the smallest item with a `// SAFETY:` comment.
- Never block the async runtime. SQLite, PTY reads, hashing and Whisper go through `spawn_blocking` or their own thread.
- Every spawned process has a timeout and is killed when its task is cancelled.
- Put platform code behind `#[cfg(target_os = "...")]` inside the module that owns it, with the same function signature on both systems. Use `Path` and `PathBuf`, never string paths.
- Prefer a data table to a trait when implementations differ only in values, as agent definitions do.

**TypeScript and UI**
- `strict` stays on. No `any`.
- Components never call `invoke` directly; they use `src/ipc.ts`.
- Rust owns the state. The UI renders it and sends intents.
- Every view works by keyboard, in light and dark mode, and at the 720×480 minimum window size.
- An approval shows the exact command or path, never a summary written by an agent. Deny has initial focus.

**Tests**
- Unit tests sit beside the code. Cross-module tests go in `src-tauri/tests/`.
- Security code is tested on what it must refuse as well as what it allows.
- Tests never use real credentials, the network or the real home directory. Checks that need the real models, a microphone or an agent are in `tests/with_models.rs` and are ignored by default.

## Database

One SQLite file, `~/.omni-orchestrator/omni.db`, in WAL mode. Set `PRAGMA foreign_keys = ON` on every connection. Migrations are SQL files in `memory/migrations/`, listed in order in `memory/db.rs` and tracked by `PRAGMA user_version`. Never edit a migration that has shipped. Times are Unix milliseconds.

### Migration 1 (Phase 1)

```sql
CREATE TABLE allowed_dirs (
  path       TEXT PRIMARY KEY,                       -- canonical
  access     TEXT NOT NULL CHECK (access IN ('read', 'write')),
  granted_at INTEGER NOT NULL
) STRICT;

-- One row per event. A Tier 2 action has a 'pending' row and then a decision row
-- with the same request_id.
CREATE TABLE audit_log (
  id         INTEGER PRIMARY KEY,
  request_id TEXT NOT NULL,
  at         INTEGER NOT NULL,
  actor      TEXT NOT NULL,                          -- 'user', 'system' or 'agent:<id>'
  action     TEXT NOT NULL,                          -- redacted
  tier       INTEGER NOT NULL CHECK (tier IN (0, 1, 2)),
  decision   TEXT NOT NULL CHECK (decision IN ('auto', 'pending', 'approved', 'denied', 'expired'))
) STRICT;
CREATE INDEX audit_log_request ON audit_log (request_id);

CREATE TRIGGER audit_log_no_update BEFORE UPDATE ON audit_log
BEGIN SELECT RAISE(ABORT, 'audit_log is append-only'); END;
CREATE TRIGGER audit_log_no_delete BEFORE DELETE ON audit_log
BEGIN SELECT RAISE(ABORT, 'audit_log is append-only'); END;

CREATE TABLE rollback_entries (
  id          INTEGER PRIMARY KEY,
  audit_id    INTEGER NOT NULL REFERENCES audit_log (id),
  path        TEXT NOT NULL,
  backup_path TEXT,                                  -- NULL: the file did not exist before
  reverted_at INTEGER
) STRICT;
```

### Migration 2 (Phase 2)

Child tables reference `(namespace_id, id)`, so the database itself rejects a link between namespaces.

```sql
CREATE TABLE namespaces (
  id         INTEGER PRIMARY KEY,
  name       TEXT NOT NULL UNIQUE,
  kind       TEXT NOT NULL CHECK (kind IN ('project', 'business', 'personal')),
  created_at INTEGER NOT NULL
) STRICT;
INSERT INTO namespaces (name, kind, created_at)
VALUES ('Personal', 'personal', CAST(unixepoch('subsec') * 1000 AS INTEGER));

-- Episodic memory
CREATE TABLE episodic_logs (
  id              INTEGER PRIMARY KEY,
  namespace_id    INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  kind            TEXT NOT NULL CHECK (kind IN ('chat', 'task', 'meeting', 'observation')),
  content         TEXT NOT NULL,
  created_at      INTEGER NOT NULL,
  consolidated_at INTEGER,                           -- set once facts have been extracted
  UNIQUE (namespace_id, id)
) STRICT;
CREATE INDEX episodic_logs_time ON episodic_logs (namespace_id, created_at);

-- Semantic memory. Deleting a log deletes the facts taken from it.
CREATE TABLE semantic_facts (
  id            INTEGER PRIMARY KEY,
  namespace_id  INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  kind          TEXT NOT NULL CHECK (kind IN ('fact', 'summary', 'action_item')),
  content       TEXT NOT NULL,
  source_log_id INTEGER,
  superseded_by INTEGER,                             -- duplicates are hidden, not deleted
  created_at    INTEGER NOT NULL,
  UNIQUE (namespace_id, id),
  UNIQUE (namespace_id, kind, content),
  FOREIGN KEY (namespace_id, source_log_id) REFERENCES episodic_logs (namespace_id, id) ON DELETE CASCADE,
  FOREIGN KEY (namespace_id, superseded_by) REFERENCES semantic_facts (namespace_id, id) ON DELETE CASCADE
) STRICT;
CREATE INDEX semantic_facts_source ON semantic_facts (namespace_id, source_log_id);
CREATE INDEX semantic_facts_superseded ON semantic_facts (namespace_id, superseded_by);

CREATE TABLE entity_edges (
  id           INTEGER PRIMARY KEY,
  namespace_id INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  subject      TEXT NOT NULL,
  predicate    TEXT NOT NULL,
  object       TEXT NOT NULL,
  fact_id      INTEGER NOT NULL,
  UNIQUE (namespace_id, subject, predicate, object, fact_id),
  FOREIGN KEY (namespace_id, fact_id) REFERENCES semantic_facts (namespace_id, id) ON DELETE CASCADE
) STRICT;
CREATE INDEX entity_edges_object ON entity_edges (namespace_id, object);
CREATE INDEX entity_edges_fact ON entity_edges (namespace_id, fact_id);

-- Procedural memory. SKILL.md on disk is the source of truth; this is its index.
CREATE TABLE skills (
  id           INTEGER PRIMARY KEY,
  namespace_id INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  name         TEXT NOT NULL,
  description  TEXT NOT NULL,
  version      INTEGER NOT NULL,
  status       TEXT NOT NULL CHECK (status IN ('draft', 'dry_run_passed', 'active', 'retired')),
  path         TEXT NOT NULL,
  sha256       TEXT NOT NULL,
  created_at   INTEGER NOT NULL,
  UNIQUE (namespace_id, name, version)
) STRICT;
CREATE UNIQUE INDEX skills_one_active ON skills (namespace_id, name) WHERE status = 'active';

CREATE TABLE dag_runs (
  id           INTEGER PRIMARY KEY,
  namespace_id INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  request      TEXT NOT NULL,
  cwd          TEXT NOT NULL,
  status       TEXT NOT NULL CHECK (status IN ('running', 'succeeded', 'failed', 'cancelled')),
  error        TEXT,
  created_at   INTEGER NOT NULL,
  finished_at  INTEGER
) STRICT;
CREATE INDEX dag_runs_time ON dag_runs (namespace_id, created_at);

CREATE TABLE dag_nodes (
  run_id      INTEGER NOT NULL REFERENCES dag_runs (id) ON DELETE CASCADE,
  node_key    TEXT NOT NULL,
  title       TEXT NOT NULL,
  prompt      TEXT NOT NULL,
  depends_on  TEXT NOT NULL CHECK (json_valid(depends_on)),  -- JSON array of node_key
  writes      INTEGER NOT NULL CHECK (writes IN (0, 1)),     -- may change files
  agent_id    TEXT,                                  -- the agent that ran last
  status      TEXT NOT NULL CHECK (status IN
                ('pending', 'running', 'awaiting_approval', 'succeeded', 'failed', 'skipped', 'cancelled')),
  attempts    INTEGER NOT NULL DEFAULT 0,
  output      TEXT,
  error       TEXT,
  audit_id    INTEGER REFERENCES audit_log (id),     -- the run whose file changes can be undone
  PRIMARY KEY (run_id, node_key)
) STRICT;

-- Search indexes, kept in step by triggers
CREATE VIRTUAL TABLE episodic_fts USING fts5 (
  content, content = 'episodic_logs', content_rowid = 'id', tokenize = "unicode61 remove_diacritics 2");
CREATE VIRTUAL TABLE semantic_fts USING fts5 (
  content, content = 'semantic_facts', content_rowid = 'id', tokenize = "unicode61 remove_diacritics 2");
CREATE VIRTUAL TABLE fact_vec USING vec0 (
  fact_id INTEGER PRIMARY KEY, namespace_id INTEGER PARTITION KEY, embedding FLOAT[384]);

CREATE TRIGGER episodic_ai AFTER INSERT ON episodic_logs BEGIN
  INSERT INTO episodic_fts (rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER episodic_ad AFTER DELETE ON episodic_logs BEGIN
  INSERT INTO episodic_fts (episodic_fts, rowid, content) VALUES ('delete', old.id, old.content);
END;
CREATE TRIGGER episodic_au AFTER UPDATE OF content ON episodic_logs BEGIN
  INSERT INTO episodic_fts (episodic_fts, rowid, content) VALUES ('delete', old.id, old.content);
  INSERT INTO episodic_fts (rowid, content) VALUES (new.id, new.content);
END;

-- Editing a fact drops its old embedding. The caller inserts the new one.
CREATE TRIGGER semantic_ai AFTER INSERT ON semantic_facts BEGIN
  INSERT INTO semantic_fts (rowid, content) VALUES (new.id, new.content);
END;
CREATE TRIGGER semantic_ad AFTER DELETE ON semantic_facts BEGIN
  INSERT INTO semantic_fts (semantic_fts, rowid, content) VALUES ('delete', old.id, old.content);
  DELETE FROM fact_vec WHERE fact_id = old.id;
END;
CREATE TRIGGER semantic_au AFTER UPDATE OF content ON semantic_facts BEGIN
  INSERT INTO semantic_fts (semantic_fts, rowid, content) VALUES ('delete', old.id, old.content);
  INSERT INTO semantic_fts (rowid, content) VALUES (new.id, new.content);
  DELETE FROM fact_vec WHERE fact_id = old.id;
END;

-- Rows never move between namespaces.
CREATE TRIGGER episodic_ns_fixed BEFORE UPDATE OF namespace_id ON episodic_logs
BEGIN SELECT RAISE(ABORT, 'namespace_id is immutable'); END;
CREATE TRIGGER semantic_ns_fixed BEFORE UPDATE OF namespace_id ON semantic_facts
BEGIN SELECT RAISE(ABORT, 'namespace_id is immutable'); END;
```

`FLOAT[384]` matches the embedding model, `multilingual-e5-small`. Changing models means rebuilding `fact_vec`.

### Migration 3 (Phase 3)

```sql
-- The agent that may read this namespace's logs in the background to extract facts.
-- NULL: none, so nothing is sent.
ALTER TABLE namespaces ADD COLUMN memory_agent TEXT;
```

### Migration 4 (Phase 4)

```sql
-- Tool servers (MCP) the user approved, each with the exact command that starts it.
CREATE TABLE mcp_servers (
  id       INTEGER PRIMARY KEY,
  name     TEXT NOT NULL UNIQUE,
  command  TEXT NOT NULL,
  args     TEXT NOT NULL CHECK (json_valid(args)),    -- JSON array
  env      TEXT NOT NULL CHECK (json_valid(env)),     -- JSON array of variable names, never values
  tools    TEXT NOT NULL CHECK (json_valid(tools)),   -- JSON array of the tool names it reported
  added_at INTEGER NOT NULL
) STRICT;

-- What the planner gave a step to work with, by name.
ALTER TABLE dag_nodes ADD COLUMN tools TEXT;
ALTER TABLE dag_nodes ADD COLUMN skill TEXT;

-- At most one row: the namespace being observed and the apps the user listed.
CREATE TABLE observer (
  id           INTEGER PRIMARY KEY CHECK (id = 1),
  namespace_id INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  enabled      INTEGER NOT NULL CHECK (enabled IN (0, 1)),
  apps         TEXT NOT NULL CHECK (json_valid(apps)) -- JSON array of {id, name}
) STRICT;

-- One row each time the app or the kind of control in use changes. Never any contents.
CREATE TABLE observed_steps (
  id           INTEGER PRIMARY KEY,
  namespace_id INTEGER NOT NULL REFERENCES namespaces (id) ON DELETE CASCADE,
  at           INTEGER NOT NULL,
  app          TEXT NOT NULL,
  kind         TEXT NOT NULL CHECK (kind IN ('text', 'button', 'choice', 'list', 'menu', 'other'))
) STRICT;
CREATE INDEX observed_steps_time ON observed_steps (namespace_id, at);
```
