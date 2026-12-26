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
