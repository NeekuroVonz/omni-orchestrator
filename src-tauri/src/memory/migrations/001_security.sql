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
