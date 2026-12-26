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
