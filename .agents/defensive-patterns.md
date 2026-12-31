# Defensive patterns for agents

High-signal failure modes encountered in `token-toxication` that `rustc` alone
does not prevent. Check the sections relevant to your change before
implementing or reviewing a PR. For general Rust rules, see the
[Rust coding standards](../contributing/rust-coding-standards.md).

## Codex Responses WebSocket reuse, rate limits, and interrupts

- **Keep reusable client sockets open on request-scoped failures and defer
  upstream replacement until send succeeds.** In
  [responses_websocket.rs](../crates/token-toxication-server/src/routes/responses_websocket.rs),
  a model change replaces the prior upstream binding only after sending the
  replacement `response.create`. If route selection, credits policy, or the
  upstream WebSocket handshake returns `429`, emit a wrapped `type: "error"`
  event carrying `headers["retry-after"]` and keep both the client connection
  and existing binding open (`connection_action = "keep_open"`).
- **Scope `response.interrupt` strictly to the active `response_id` and log
  rejections as control events.** Reject stale or unknown interrupts with
  `response.interrupt.failed` (`already_finished`, `response_not_found`, or
  `no_active_response`, with a distinct `control_event_id`) without cancelling
  queued or active work or closing the client socket.
- **Service pings while queued and retire closed idle upstreams cleanly.**
  Continue answering client and idle upstream `Ping` frames while waiting on
  account concurrency or reconnecting, clear closed idle slots cleanly, and
  extend `relay_stream_max_duration` by queue wait time.
- **Keep relay-owned headers authoritative and emit Codex retry codes.** Set
  `openai-model` from `selection.upstream_model_id` (not the public alias), use
  Codex retry codes (`previous_response_not_found`,
  `websocket_connection_limit_reached`), and release connections on cancelled
  upgrades ([websocket_transport.rs](../crates/token-toxication-server/src/websocket_transport.rs)).

## Upstream Codex catalog versioning and managed reconciliation

- **Always query `/codex/models` with the latest verified Codex
  `client_version`.** Never send `0.0.0` or let an older client downgrade the
  managed model set. `ClientVersionCache` in
  [remote.rs](../crates/token-toxication-server/src/codex_catalog/remote.rs)
  validates semver and retains the last successful version on registry failure.
- **Key the in-memory catalog cache by `(account_id, client_version)` and serve
  stale on transient upstream failure.** Revalidate with ETag (`304`), keep
  catalog bodies strictly in memory (never on disk, as they carry instruction
  templates), and keep `CATALOG_TIMEOUT` inside Codex's refresh deadline
  ([cache.rs](../crates/token-toxication-server/src/codex_catalog/cache.rs)).
- **Pass upstream catalog entries verbatim and never invent `-fast` slugs.**
  Drop only client-fatal entries (`MissingSlug`, `DuplicateSlug`,
  `MissingInstructions`, `OverSizeBudget` under the 1 MiB budget) in
  [upstream.rs](../crates/token-toxication-server/src/codex_catalog/upstream.rs),
  and reconcile `managed_model_sources` per `(model_id, provider_account_id,
  source_kind)` in [db.rs](../crates/token-toxication-server/src/db.rs) so one
  account dropping a model cannot disable a model still served by another
  account or overwrite manual entries.

## SQLite relay mutex vs. analytics read isolation

- **Never run analytics queries on `Db`'s relay `Arc<Mutex<Connection>>`.**
  `AnalyticsReader` in
  [analytics.rs](../crates/token-toxication-server/src/analytics.rs) opens a
  dedicated `SQLITE_OPEN_READ_ONLY` WAL connection (`PRAGMA query_only=ON`)
  inside `spawn_blocking` (sharing a named in-memory URI for `:memory:` tests).
- **Keep the analytics worker permit inside `spawn_blocking` and bound SQLite
  work explicitly.** Move the `OwnedSemaphorePermit` into the blocking closure
  so client disconnect cannot free a slot while SQLite is still scanning. Bound
  execution with `progress_handler`, cap percentile scans
  (`MAX_MEASURED_ATTEMPTS` in
  [query.rs](../crates/token-toxication-server/src/analytics/query.rs)), bound
  the filter cache, map unknown legacy rows explicitly to `'unknown'`, and
  count completed retries rather than summing cumulative retry indexes. Keep
  the analytics queries covered by `idx_request_logs_analytics` in
  [db.rs](../crates/token-toxication-server/src/db.rs); new analytics columns
  or expressions must be added to that covering index or long windows will
  fall back to table scans and exceed the interruption limit.

## Streaming deadlines, concurrency slots, and replay-safe retries

- **Bound every relay stream without leaking slots or falsely cooling routes.**
  In [routes.rs](../crates/token-toxication-server/src/routes.rs), select on
  client disconnect (`sender.closed()`), `ShutdownSignal`,
  `relay_stream_max_duration`, and `relay_stream_idle_timeout`. Ensure dropping
  the response body drops `AccountPermit`, record client disconnect and
  shutdown without cooling the route, and let an already-observed upstream
  application failure win over a subsequent disconnect.
- **Preserve FIFO account concurrency invariants and handle cancelled grants.**
  In [account_concurrency.rs](../crates/token-toxication-server/src/account_concurrency.rs),
  keep cancelled waiters removed from the queue, return concurrently granted
  slots to the next waiter, do not let stale snapshots overwrite `set_limit`,
  and exclude `queue_wait_ms` from `latency_ms` and failover budgets.
- **Install Hyper's timer explicitly for HTTP/1 header/idle deadlines.** In
  [server.rs](../crates/token-toxication-server/src/server.rs), pair
  `header_read_timeout` with `.timer(TokioTimer::new())` across HTTP, HTTPS,
  and ACME HTTP-01 listeners (without it, Hyper silently disables the timeout),
  keep `.http2().enable_connect_protocol()` on plain HTTP, and bound shutdown
  with `Handle::graceful_shutdown`.
- **Gate retries on semantic output boundaries and fail closed on credits.**
  Never retry after semantic output begins (`is_output_delta`, including
  reasoning deltas) or on `previous_response_id` continuations; cap
  `Retry-After` to `RETRY_AFTER_MAX`. For Codex subscription credits
  ([codex_subscription.rs](../crates/token-toxication-server/src/codex_subscription.rs)),
  bypass only fresh included-quota observations, never clear real failures or
  auth blocks, and recheck queued requests/reused sockets without cancelling
  active work.

## Metadata-only privacy, Serde compatibility, and errors

- **Keep logs, metrics, quota views, and HTTP error bodies strictly
  metadata-only.** Strip URL query strings (`sanitize_upstream_url`), filter
  Codex headers through `codex_context` (never forwarding client auth or
  upstream-spoofed `token-toxication-account-id`), collapse unknown upstream
  service tiers to `ReportedServiceTier::Unknown` without retaining raw strings,
  and never echo raw upstream payloads or SQLite messages into responses.
- **Keep wire models backward-compatible and isolate Codex Responses
  normalization.** Use `#[serde(default)]` on optional request/stored fields
  and `#[serde(other)]` on upstream-reported enums; force stateless
  `store = false` and strip unsupported `max_output_tokens` only for Codex
  subscription accounts without altering API-key Responses or duplicating
  `strip_params`.
- **Route failures through value-typed `AppError` / `MainError` payloads.**
  Extract foreign errors (`rusqlite`, `aioduct`, `std::io`, `instant_acme`,
  `serde_json`) at boundaries instead of substring-matching `to_string()` or
  abusing `rusqlite::Error::InvalidQuery` / `ToSqlConversionFailure`, keep
  HTTP `IntoResponse` text sanitized, and separate control-flow rejections into
  `*Outcome` / `*Disposition` / `*Rejection` types. Check
  [error-architecture.md](error-architecture.md) for the taxonomy map,
  boundary extractions, and review checklist.

## OpenAPI SDK, Lingui i18n, and client-setup drift

- **Register every `utoipa` route/schema in `src/openapi.rs` and verify with
  `just sdk-generate` + `just ui-check` + `just ui-build`.** Because
  `/openapi/` and `/apps/admin/src/generated/` are `.gitignore`d, drift shows
  up when regenerating with pinned `openapi-nexus` and type-checking
  `apps/admin/`.
- **Always run `just ui-i18n-check` after editing `apps/admin/src/`.** GitHub
  CI does not run `ui-i18n-check` or `ui-test`, so stale `.po` catalogs easily
  slip onto `main`. Run `cd apps/admin && vp exec lingui extract --clean`,
  update translations, and verify `just ui-i18n-check` and `just ui-test`
  (which also validates generated OpenCode client-setup snippets).
