CREATE TABLE accounts (
  id TEXT PRIMARY KEY,
  provider TEXT NOT NULL,
  label TEXT NOT NULL,
  secret_blob TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE TABLE calendars (
  id TEXT PRIMARY KEY,
  account_id TEXT NOT NULL,
  remote_id TEXT NOT NULL,
  title TEXT NOT NULL,
  writable INTEGER NOT NULL,
  extra_json TEXT NOT NULL DEFAULT '{}',
  UNIQUE (account_id, remote_id)
);

CREATE TABLE flows (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL,
  calendar_a TEXT NOT NULL,
  calendar_b TEXT NOT NULL,
  direction TEXT NOT NULL,
  busy_only INTEGER NOT NULL,
  propagate_deletes INTEGER NOT NULL,
  ignore_all_day INTEGER NOT NULL,
  interval_minutes INTEGER NOT NULL,
  enabled INTEGER NOT NULL DEFAULT 0,
  next_run_at TEXT,
  last_run_at TEXT,
  last_summary TEXT
);

CREATE TABLE links (
  flow_id TEXT NOT NULL,
  event_a TEXT,
  event_b TEXT,
  hash_a TEXT NOT NULL DEFAULT '',
  hash_b TEXT NOT NULL DEFAULT '',
  tombstone INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_links_flow ON links (flow_id);

CREATE TABLE cursors (
  flow_id TEXT NOT NULL,
  side TEXT NOT NULL,
  cursor TEXT,
  PRIMARY KEY (flow_id, side)
);

CREATE TABLE activity (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at TEXT NOT NULL,
  flow_id TEXT,
  message TEXT NOT NULL
);
