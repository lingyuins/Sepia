# Sepia gateway backend

Rust/Axum service for native OpenAI, Anthropic and Gemini text APIs plus OpenAI-compatible auxiliary endpoints. The React console is fully integrated through the same-origin `/api/v1` management API.

## Requirements

- Rust stable (verified with 1.99.1)
- Windows: Visual Studio Build Tools with the C++ workload; run Cargo from a Visual Studio Developer Command Prompt
- Production: an operating-system keyring (Windows/macOS), an explicit `SEPIA_MASTER_KEY`, or the auto-generated `master-key` file in the data directory (platforms without a persistent keyring, e.g. Linux/containers)

## Run

```sh
cargo run --manifest-path backend/Cargo.toml
```

Defaults: `127.0.0.1:5000`, SQLite under the user data directory. On first start, a one-time bootstrap token is printed and written in that directory. `POST /api/v1/auth/bootstrap` with `{username,password,token}` initializes the administrator and revokes the token file. Passwords must contain at least 8 characters.

Useful environment variables:

- `SEPIA_DATA_DIR`: database and bootstrap-token directory
- `SEPIA_LISTEN`: listen address
- `SEPIA_BOOTSTRAP_TOKEN`: explicit token for automation
- `SEPIA_MASTER_KEY`: Base64-encoded 32-byte master key; takes precedence over the OS keyring and the data-directory key file and cannot be rotated; optional (without a persistent keyring the key is auto-generated and persisted to `<data dir>/master-key`)
- `SEPIA_FRONTEND_DIR`: optional absolute console build directory; containers use `/opt/sepia/frontend/dist`
- `SEPIA_HTTP_LOOPBACK_COOKIE=true`: only for local HTTP access to a container published on loopback at `0.0.0.0:5000`; remove for remote/LAN deployment
- `SEPIA_TRUSTED_PROXY=true`: required for non-loopback listening; TLS is terminated by a trusted proxy
- `SEPIA_DEV_INSECURE_KEYSTORE=1`: debug builds only; uses a file test key and must not protect production secrets
- `SEPIA_METADATA_SOURCE`: primary metadata source; defaults to `https://models.dev/api.json`, with OpenAI-style model-list overrides also accepted
- `SEPIA_OPENROUTER_SOURCE`: live-price/context overlay; defaults to `https://openrouter.ai/api/v1/models`, empty disables it
- `SEPIA_LITELLM_SOURCE`: missing-price/context calibration; defaults to the BerriAI LiteLLM table, empty disables it; any source may fail with a warning, and sync fails only if no source yields models

`POST /api/v1/models/metadata/sync` replaces the merged catalog and per-source records in one transaction with channel price backfill. `GET /api/v1/models/metadata/sources?model=<encoded-model-id>` reads the latest source records on demand. The response uses `models_dev` (or `primary` for an OpenAI-style override), `openrouter` and `litellm`. An absent key means the source did not sync, `null` means no matching model, and `{}` means individual records have yet to be synced. Source prices are USD nanos per token, including explicit zeros. The catalog and billing use positive rates only.

The service serves `frontend/dist/` as a same-origin SPA when built. Run `npm run build --prefix frontend` and start the gateway from the repository root before using the production UI. At startup the console path is resolved before the process changes to `SEPIA_DATA_DIR`: an existing working-directory `frontend/dist` wins, otherwise packaged `bin/sepia-gateway` resolves the sibling package-root `frontend/dist`. `SEPIA_FRONTEND_DIR` overrides both. The root `Dockerfile` embeds migrations in the release binary, serves `/opt/sepia/frontend/dist`, and stores runtime state in `/data`.

Provider keys are AES-GCM encrypted with an OS-keyring master key (Windows Credential Manager / macOS Keychain via the keyring crate's native backends), or with explicit `SEPIA_MASTER_KEY` when supplied. When no persistent keyring backend exists (e.g. Linux containers, where the keyring crate would silently fall back to an in-memory mock store) and `SEPIA_MASTER_KEY` is unset, the master key is generated once and persisted to `<data dir>/master-key` (0600 on Unix) so restarts keep working; key and data then share one trust boundary. Migration `0008_keystore_metadata.sql` stores an encrypted check value on first startup; later startups reject a different master key before listening rather than failing later during upstream-key decryption. Invalid Base64 and non-32-byte keys fail immediately.

## API surfaces

- OpenAI: `GET /v1/models`, `POST /v1/chat/completions`, `POST /v1/responses` with Bearer key. Responses accepts string/message-array input, `input_text`, assistant `output_text` history, function tools and tool outputs, images/audio/files, `instructions` and `max_output_tokens`, response retrieval, input-item listing, `previous_response_id` history, background polling/cancellation and stream-event replay (migration `0007_responses.sql`). Non-background `store:false` responses cannot be retrieved.
- Anthropic: `GET /v1/models` with `x-api-key`; `anthropic-version: 2023-06-01` is optional for model listing but required by `POST /v1/messages`
- Gemini: `GET /v1/models` or `/v1beta/models`, `POST /v1/models/{model}:generateContent` or `/v1beta/models/{model}:generateContent`, and `:streamGenerateContent` with `x-goog-api-key` or `?key=`. Both stable and beta paths share protocol conversion; `/v1/models` selects Gemini listing when `x-goog-api-key` is supplied. Current `@google/genai` default stable-v1 listing, JSON and streaming are covered by local SDK verification.
- Auxiliary passthrough (`auxiliary.rs`, OpenAI/OpenAI Responses providers only): `POST /v1/embeddings|rerank|moderations|images/generations|audio/speech|videos|video/generations|search|alpha/search|tools/search|tools/fetch`, multipart `POST /v1/images/edits|audio/transcriptions|audio/translations`, `GET /v1/videos/:task_id` and `GET /v1/video/generations/:task_id`, and the Suno-style proxy `POST /suno/submit/:action`, `POST /suno/fetch`, `GET /suno/fetch/:task_id`. Bodies pass through verbatim except task identity mapping; terminal upstream errors return the upstream status/body and binary responses keep their content type. Client-key auth, model scopes, routing, quotas (1024-token reservation settled from usage) and `max_attempts` failover are shared with inference. Async submissions return gateway-global task IDs: use those IDs for polls and Suno batches; the gateway maps them to upstream IDs and pins the submitting provider/key/exact endpoint snapshot, even after address edits. Tasks are client-key scoped, Suno batches require one submitting channel, and media clip IDs stay unchanged. Pre-upgrade task IDs remain pollable. A task-binding write failure returns an explicit error, but the upstream task may already exist and retrying can create a duplicate.
- Management: `/api/v1/auth/*`, `/providers` (incl. per-key model scopes, `/providers/:id/test` catalog discovery, `/providers/:id/probe` real inference probe, `POST/DELETE /providers/:id/keys` key add/remove), `/routes` (incl. `POST /routes/:id/test` real per-candidate probes), `/keys`, `/groups`, `/settings`, `/requests` (incl. `/requests/:id/bodies`), `/analytics`, `/models/catalog`, `/models/metadata/sync`, `/models/pricing`, `/plugins/*`; session cookie required except bootstrap/login
- Plugins: local `.zip` install (`POST /api/v1/plugins/install`, multipart), enable/disable, config, uninstall, sandboxed UI bundle and RPC. Runtime is `wasmtime` (`plugin.rs`): fuel + epoch timeouts, memory caps, no WASI; manifest-validated permissions gate relay/route/strategy/response/observation/provider/RPC hooks and kv/secret/http/log/admin host capabilities. Plugin-backed providers (`providers.plugin_id`) discover models via `provider.models` and serve inference via `provider.fetch`. Guest SDK: `backend/plugin-sdk` (no_std, wasm32-unknown-unknown; `host()` surfaces real host errors, kv strings stored verbatim). The reference plugin lives in the separate [Sepia-plugin-examples](https://github.com/lingyuins/Sepia-plugin-examples) repository; its model/system/header/response-marker rewrites are opt-in, and it ships a sandboxed RPC UI (`node package.mjs` → `sepia-examples.zip`). Its current request hook returns a text-only message projection, so it is not a lossless multimodal/tool relay. Its WASM supplies the `backend/tests/fixtures/echo.wasm` fixture; update that fixture only with gateway regression verification.

Management API responses use gzip when the client advertises support; this includes the full `/models/catalog` payload and does not truncate model records. Plugin UI RPC methods are encoded per path segment by the console, and the gateway rejects decoded traversal, empty segments, backslashes, percent escapes and control characters before invoking a plugin.

Provider creation saves metadata, proxy binding, ordered addresses and all entered keys in one transaction. Provider updates accept `key_updates` entries with `{id, models}` and `removed_key_ids` alongside the address and metadata fields. A `models` value of `null` restores a stored key's access to every provider model. Stored key ids must belong to that provider, and each key may appear in only one change. The complete save rolls back if any address or key change fails.

Client-key creation and updates accept optional `enabled` and `policy` fields in the same request as metadata and MCP grants. The policy object uses `ip_whitelist`, `model_quotas`, `allowed_groups`, `excluded_providers` and optional `model_groups`, matching the dedicated policy endpoint. Updates preserve omitted policy and enabled fields. Creation defaults to an enabled key with an empty policy. All supplied fields commit together. The existing policy and enabled endpoints remain available for individual changes.

Route creation commits candidates, strategy, weights, enabled state, attempt budget and automatic client-key grants together. Route updates commit `max_attempts` with the other route fields. Both the gateway setting and route overrides accept integers **0–64**. The gateway defaults to **3**. On creation an omitted route budget inherits the gateway setting. On update, omission keeps the override and `null` restores inheritance. A positive cap counts upstream calls including the first call, endpoint fallback and key rotation, not distinct models. Zero removes the cap for recoverable failures only.

When a management write commits and its runtime snapshot refresh fails, the API returns HTTP 500 with `configuration saved; runtime snapshot refresh failed` and publishes the affected workspace domains. The console can read the saved database state while inference continues using the previous snapshot. Resolve the snapshot read failure and refresh the runtime configuration or restart the gateway before repeating a creation request.

OpenAI providers are universal dual-endpoint: `server.rs` `candidate_protocols` picks Chat Completions or Responses first from the inbound request and tries the other endpoint once per provider before advancing candidates; protocol `openai-responses` pins Responses-first with Chat fallback. 401/403 rotate provider keys within one leg (bounded by the eligible key count for the requested model); 404/405/501 mark the endpoint unsupported and advance. Redirects are not followed. Outbound requests default to `User-Agent: Sepia/<crate version>` (`relay.rs` `protected_http_client`); an explicitly set request header takes precedence. Client-key creation returns the new id. Authentication uses a SHA-256 hash, and new keys also retain encrypted plaintext for administrator copying after a fresh TOTP check.

Routing strategies (`strategy.rs`, migration `0017_route_strategies.sql`): each route stores one of `priority` (saved order, default), `weighted` (per-candidate weights 1–100, sampling without replacement), `round-robin` (per-route rotating cursor), `random`, `p2c` (power of two choices by in-flight load), `least-used` (in-flight load ascending), `cost-optimized` (configured channel price ascending, unpriced last), `latency` (EWMA of time-to-first-byte, failures penalized, unknown first), `context-fit` (estimated request tokens vs. synced model context lengths) or `sticky` (last successful candidate first). Strategies only reorder candidates; budgets, key cooldowns, dual-endpoint legs and no retry after client output are unchanged. With `max_attempts=0`, recoverable failures trigger another round after a 5 s pause. A round of only terminal failures (including unsupported endpoints) ends the request; a zero-attempt round waits for the earliest cooldown or fails if nothing can serve. Pinned async polls stay bounded. Process-wide `RoutingStats` tracks in-flight requests, latency, cursors and last success for inference and auxiliary forwarding. Configured channel prices and synced model contexts drive ordering. Plugin filter/strategy hooks run first; `priority` preserves their order. Route writes accept strategy, weights (one per candidate, clamped 1–100) and max_attempts; route reads and catalog ownership expose strategy.

Outbound proxy pools (`proxy.rs`, `proxy_feed.rs`, `tunnel.rs`) support HTTP/HTTPS/SOCKS5/SOCKS5H entries, subscriptions and pasted share links; vmess/vless/trojan/ss use a local sing-box sidecar. Provider-bound inference/discovery/probes and default-pool plugin host HTTP/self-update use pools; metadata sync and the AI pool stay direct. The master switch defaults off, and missing/disabled/unhealthy pools fall back to direct access, not fail-closed routing. Configure pools and the optional local `sing_box_path` in Settings → Proxy.

Request logs record client IP/User-Agent, time-to-first-byte, cache-read/write and reasoning tokens, and real total latency. In-flight rows expose provider/model/TTFT plus a process-local progress snapshot at `GET /api/v1/requests/live`; character progress is not a token estimate. Body capture is opt-in via `log_bodies` (default off), stored in `request_bodies` with a 1 MiB cap. Retention and clear-all delete in bounded batches; startup cancels orphaned in-flight rows and refunds their unsettled reservations.

Unfiltered `GET /api/v1/requests` still returns the latest 200 records as an array. `GET /api/v1/requests/{id}` reads one retained record (404 if missing). `GET /api/v1/audit` without filters returns an array (default 100, legacy `limit=1..1000`). CSV/JSON exports of the latest 200 requests live in Settings → General. The adjacent clear-all action removes the entire retained history, including attempts and bodies. Gateway version and in-app updates live on the System page, not in Settings.

For either log, supplying a pagination or filter parameter selects the paginated response `{items,total,page,page_size}`, ordered by creation time then ID descending. `page` starts at 1; `page_size` is 1–100 (defaults: requests 25, audit 50). Optional `from` and `to` are inclusive RFC 3339 timestamps. `search` matches literal substrings. Requests accept `provider` and `status`; audit accepts `tool` and `only_failed=true|false` and adds `tools` (up to 200 most recently used distinct names). Do not mix legacy `limit` with paginated audit parameters. Example: `GET /api/v1/requests?page=2&page_size=25&from=2026-01-01T00:00:00Z&status=success`.

Provider creation accepts `plugin_id`. On PUT, omitting it preserves the binding, a string selects a plugin and explicit `null` switches to HTTP. The console lists enabled `provider.fetch` plugins and keeps the current binding visible when unavailable.

## Reverse sessions for provider plugins

Declare `session` and `provider` permissions and subscribe to `provider.models` and `provider.fetch`. The host sends the provider descriptor and secret, plus `model`, `protocol` and `stream` for inference. Return `{"session":"<id>"}` to select one of the plugin's own peers or `{"error":"..."}` to reject the request. The host retains the final rewritten request and streams the response through normal protocol handling. Ordinary providers without `session` keep their existing JSON ABI. Supported upstream paths are `GET /v1/models` and `POST /v1/chat/completions`, `/v1/responses`, `/v1/messages`.

- `session.issue` and `session.revoke` take `{"id":"<32 lowercase hex characters>"}` in an administrator `http.rpc` with `rpc:write`. Issue returns a new `token` once. Either operation disconnects the current peer. Store the token only on the connector. RPC payloads include the gateway `origin` when Host is present.
- `session.list` returns `sessions` with `id`, `connected_at`, `latency_ms` (null until measured), `in_flight` and `max_concurrency`. Optional `session.connected` and `session.disconnected` events carry `id`. Use the list as the authority after reconnects. Optional `plugin.enabled` and `plugin.disabled` events report administrative toggles.
- Connect to `/plugins/{plugin-id}/connect` over WSS with Bearer authentication, subprotocol `sepia-session-v1` and no browser Origin. A binary message carries one kind byte, one big-endian unsigned 64-bit request ID and up to 32 KiB of payload. Send HELLO (1, ID zero) within 10 seconds with JSON `{"version":1,"max_concurrency":4,"max_request_bytes":16777216}`. Serve at most 32 concurrent requests, each at most 16 MiB. Reply to WebSocket pings.
- Host sends REQUEST (2) with JSON `method`, `path` and `header` (string arrays), then zero or more DATA (3) frames and END (4). IDs increase within a connection. Return RESPONSE (5) with JSON `status` and `header`, then raw body chunks (6) and COMPLETE (7), or ERROR (8). On CANCEL (9) or disconnect, abort the local request. Never replay requests across connections.

## Verification

The Release workflow’s `verify` job creates disposable PostgreSQL 16, MySQL 8.0 and Redis 7 service containers. Only its backend test step receives the three URLs below. Missing variables in a local run mean **not verified**, even when the test runner reports success.

- `SEPIA_TEST_POSTGRES_URL` and `SEPIA_TEST_MYSQL_URL`: use dedicated test servers with a database name containing `test` (e.g. `sepia_test`). The accounts must be allowed to create and drop temporary databases. PostgreSQL migration and switch tests also use this service.
- `SEPIA_TEST_REDIS_URL`: use an isolated Redis instance. Pub/Sub channels are not isolated by a database number. The relay test connects two event bridges and verifies remote hints and routing snapshot refresh. This does not permit two active gateways against one SQL database.

```sh
cargo fmt --manifest-path backend/Cargo.toml --check
cargo clippy --manifest-path backend/Cargo.toml --all-targets -- -D warnings
cargo test --manifest-path backend/Cargo.toml
npm run build --prefix frontend
npm test --prefix frontend
```

Tests use local mock HTTP upstreams. They cover native/cross-protocol JSON and SSE, auxiliary passthrough endpoints, failover, secrets, per-key model scopes, quotas, Responses lifecycle, model metadata, the WASM plugin runtime and management. They do not claim live third-party provider verification; that requires separately supplied credentials.
