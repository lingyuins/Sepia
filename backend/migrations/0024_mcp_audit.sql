-- Audit trail for MCP tool calls. Key identity is snapshotted (key_name) so a
-- hard-deleted key still leaves a readable trail: the FK detaches, it does not
-- cascade. Retention follows `body_retention_days` through the same sweep.
CREATE TABLE mcp_audit (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  client_key_id INTEGER REFERENCES client_keys(id) ON DELETE SET NULL,
  key_name TEXT NOT NULL,
  tool TEXT NOT NULL,
  write INTEGER NOT NULL DEFAULT 0,
  ok INTEGER NOT NULL,
  error TEXT,
  args_summary TEXT NOT NULL DEFAULT '',
  client_ip TEXT,
  created_at TEXT NOT NULL
);
CREATE INDEX mcp_audit_created ON mcp_audit(created_at);