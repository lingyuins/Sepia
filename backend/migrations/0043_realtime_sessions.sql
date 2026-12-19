CREATE TABLE realtime_sessions (
  id TEXT PRIMARY KEY,
  request_id TEXT NOT NULL REFERENCES requests(id) ON DELETE CASCADE,
  transport TEXT NOT NULL,
  protocol TEXT NOT NULL,
  model TEXT NOT NULL,
  provider_id INTEGER REFERENCES providers(id),
  status TEXT NOT NULL,
  close_reason TEXT,
  started_at TEXT NOT NULL,
  ended_at TEXT,
  client_to_upstream_frames INTEGER NOT NULL DEFAULT 0,
  upstream_to_client_frames INTEGER NOT NULL DEFAULT 0,
  client_to_upstream_bytes INTEGER NOT NULL DEFAULT 0,
  upstream_to_client_bytes INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX realtime_sessions_request ON realtime_sessions(request_id);

CREATE TABLE realtime_events (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  session_id TEXT NOT NULL REFERENCES realtime_sessions(id) ON DELETE CASCADE,
  sequence INTEGER NOT NULL,
  direction TEXT NOT NULL,
  frame_type TEXT NOT NULL,
  event_type TEXT,
  byte_count INTEGER NOT NULL DEFAULT 0,
  payload_preview TEXT,
  created_at TEXT NOT NULL,
  UNIQUE(session_id, sequence)
);
