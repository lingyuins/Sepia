-- MCP server access is an explicit per-key grant, never implied by the
-- inference model scope: read (mcp_enabled) and write (mcp_write) both default
-- off, and write depends on read (enforced in Store::create/update_client_key).
ALTER TABLE client_keys ADD COLUMN mcp_enabled INTEGER NOT NULL DEFAULT 0;
ALTER TABLE client_keys ADD COLUMN mcp_write INTEGER NOT NULL DEFAULT 0;