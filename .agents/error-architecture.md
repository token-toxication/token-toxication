# Error architecture for agents

Implementation and review reference for `token-toxication-server`'s value-typed
error model. Normative crate rules live in the
[Rust coding standards](../contributing/rust-coding-standards.md#error-handling); this
document maps the request and process-lifecycle error planes, how foreign
errors convert at crate boundaries without leaking secrets into HTTP responses,
which legacy shapes are being retired, and what reviewers must verify.

## Placement decision table

Choose the representation from the role of the failure:

| Role | Representation | Naming | `std::error::Error` |
| --- | --- | --- | --- |
| General or small request/relay failure (1–4 variants) | Direct variant on `AppError` (e.g., auth failure, rate limit with `retry_after_secs`, not found, shutdown, request validation) | Variant on `AppError` | Via `AppError` |
| General or small startup/CLI failure (1–4 variants) | Direct variant on `MainError` (e.g., OpenAPI export write/serialize failure, HTTP client build) | Variant on `MainError` | Via `MainError` |
| Self-contained domain/protocol subsystem (5+ structured variants) | Public `#[non_exhaustive]` payload-only sub-enum on `AppError` or `MainError` + accessor (internal helpers within that subsystem may return `Result<T, <Subsystem>Error>`) | `pub enum <Subsystem>Error` | Yes (`thiserror::Error`) |
| Module-private routing, retry, quota, stream, or WebSocket protocol control flow | Module-private enum/struct pairing `AppError` or bounded codes with control metadata (e.g., `RouteFailure`, `StreamEnd`, `Stop`, `DropReason`, `ProtocolRejection`, `WsConnectOutcome`) | `*Outcome`, `*Disposition`, `*Rejection` | No |
| External trait requiring `std::error::Error` (`instant_acme::HttpClient`, Axum `Body::from_stream`, `axum_server` listener wrappers, `clap` value parsers, Serde deserializers) | Minimal file-private adapter, converted to structured `AppError` or `MainError` before leaving that file | File-private adapter type | Yes (file-local only) |

## Target error planes and public sub-enum map

`token-toxication-server` has two operational entry error enums—`AppError` for
the HTTP request/relay plane (`IntoResponse`) and `MainError` for process
startup, OpenAPI CLI export, and server lifecycle. Public sub-enums under each
plane stay strictly payload-only and follow the value-typed contract
(`Clone + Debug + PartialEq + Eq + thiserror::Error`, `#[non_exhaustive]`):

| Sub-enum | Owning plane | Domain boundary | Accessor |
| --- | --- | --- | --- |
| `StorageError` | `AppError` / `MainError` | SQLite open/query/write failures, structured constraint kinds (`Unique`, `ForeignKey`, `NotNull`), busy/locked, analytics query limits, and DB codec/I/O failures | `storage()` |
| `UpstreamError` | `AppError` / `MainError` | Upstream HTTP client build/dispatch/timeout/TLS/status failures, catalog fetches, and upstream payload decoding | `upstream()` |
| `OAuthError` | `AppError` | Antigravity and Codex device/subscription OAuth flows, redirect/state validation, token exchange/refresh, and credential/account mismatches | `oauth()` |
| `ConfigError` | `MainError` | Startup TLS, ACME, listener, and relay timeout configuration validation (13 variants, already value-typed in payload fields) | `config()` |
| `AcmeError` | `MainError` | ACME account/order/authorization/HTTP-01 challenge lifecycle, certificate PEM/X.509 parsing, and state persistence | `acme()` |
| `ServerError` | `MainError` | HTTP/HTTPS/ACME listener bind and serve failures, TLS certificate loading, and server task join failures | `server()` |

Shared small value carriers (`IoError { kind, os_code, message }`,
`TaskJoinError { cancelled, panicked, message }`) live directly as payloads on
the owning variants. Small 1–4 variant errors (`CatalogError`, `HeaderError`,
and handshake transport errors currently in `ConnectError`) fold into
`AppError` / `UpstreamError` or a structured `WsConnectOutcome` control-flow
carrier instead of remaining standalone cross-module error enums.

`AppError::IntoResponse` must keep internal diagnostics separate from wire
output: serialize a sanitized `client_message(&self)` into
`models::ErrorResponse` (`{"error": {"type": status, "message": ...}}`) while
retaining structured details for metadata-only server logs.

## Foreign-error boundary extraction

Extract every policy- and diagnostic-relevant signal where a foreign error
enters `token-toxication-server` so handlers, retry logic, and analytics match
structured fields directly without `.to_string().contains(...)` or
`downcast_ref`:

| Foreign source | Signals extracted at boundary | Target destination |
| --- | --- | --- |
| `rusqlite::Error` | Inspect `QueryReturnedNoRows`, `sqlite_error_code()` / `extended_code` (`ConstraintUnique`, `ConstraintForeignKey`, `ConstraintNotNull`, `DatabaseBusy`, `DatabaseLocked`), and internal diagnostic message—never substring-match `error.to_string()`, box `io::Error` into `ToSqlConversionFailure`, or reuse `InvalidQuery` as a row/attempt-limit sentinel | `StorageError` (on `AppError` / `MainError`) |
| `aioduct::Error` | Extract timeout, connect/TLS/HTTP-protocol/status/body failure kinds and diagnostic metadata—never discard the cause via `\| _ \| ConnectError::Transport` or leak raw upstream text into HTTP 500 JSON | `UpstreamError` (on `AppError` / `MainError`) |
| `std::io::Error` | Extract `kind: io::ErrorKind`, `os_code: raw_os_error()`, path/address/operation context, and message | `IoError` payload on `StorageError` / `AcmeError` / `ServerError` / `MainError` |
| `instant_acme::Error`, `OrderStatus`, `AuthorizationStatus` | Extract ACME operation, problem type/status, and crate-owned order/authorization status enum | `AcmeError` |
| `serde_json::Error` | Extract encode vs decode phase, category, line/column, and artifact context | Structured codec variant on `AppError` / `StorageError` / `AcmeError` / `MainError` |
| `tokio::task::JoinError` | Extract `cancelled: bool`, `panicked: bool`, task name, and message | `ServerError` / `AppError` |
| `tokio::time::error::Elapsed` / `AcquireError` | Map directly to typed timeout or capacity/concurrency rejection variants | `AppError` / `UpstreamError` / `Stop` |
| `url::ParseError`, `axum::http::Error`, `InvalidHeaderValue` | Map to structured URL, header, or response-build validation variants | `AppError` / `OAuthError` |
| `tokio_tungstenite::tungstenite::Error` / `axum::Error` | Classify into bounded WebSocket disconnect/upstream/client terminal outcomes (`Stop`) | `Stop` / `WsConnectOutcome` |
| `x509_parser` (`PEMError`, `X509Error`) | Extract structured PEM vs X.509 parse failure detail | `AcmeError` |

## Legacy surfaces being retired during convergence

Pre-existing modules still contain legacy shapes until convergence finishes.
Keep edits to adjacent code clean by routing new failure paths through
structured value types rather than extending these legacy items:

- **Unconverted `src/error.rs` enums (retiring):** missing `Clone`, `PartialEq`,
  `Eq`, and `#[non_exhaustive]` on `ConfigError`, `AcmeError`, `ServerError`,
  `MainError`, and `AppError`; raw foreign fields `AppError::Database(rusqlite::Error)`,
  `AppError::Upstream(aioduct::Error)`, `AcmeError` (`instant_acme::Error`,
  `OrderStatus`, `AuthorizationStatus`, `io::Error`, `serde_json::Error`),
  `ServerError` (`io::Error`, `aioduct::Error`, `JoinError`), and `MainError`
  (`rusqlite::Error`, `aioduct::Error`, `io::Error`, `serde_json::Error`).
- **Stringly HTTP catch-alls, text matching, and response leakage (retiring):**
  string-formatted `AppError::{BadRequest, Unauthorized, Forbidden, NotFound,
  TooManyRequests, ServiceUnavailable, Internal}(String)` sites; `AppError::IntoResponse`
  serializing raw `rusqlite::Error` and `aioduct::Error` messages into client
  JSON; upstream body snippets copied into `AppError` in
  `src/codex_subscription.rs`, `src/gemini_code_assist.rs`, and
  `src/antigravity_oauth.rs`; and `error.to_string().contains(...)` SQLite
  constraint checks in `src/routes.rs` (`map_write_error`).
- **Foreign error leaks, aliases, and sentinel workarounds (retiring):** `Db::*`
  (`src/db.rs`) and `quota_capacity_db.rs` returning raw `rusqlite::Error`,
  foreign `rusqlite::Result` alias in `src/analytics/query.rs`, `src/db.rs`
  boxing `io::Error` into `rusqlite::Error::ToSqlConversionFailure`,
  `src/quota_capacity_db.rs` boxing `serde_json::Error` into `rusqlite::Error`,
  `src/analytics/query.rs` synthesizing `rusqlite::Error::InvalidQuery` as a
  query-limit sentinel, `websocket_transport::build_client` and
  `RelayAttempt::send_unrecorded` returning raw `aioduct::Error`, and
  `codex_catalog::remote::fetch_latest_client_version` returning
  `Result<String, String>`.
- **Small cross-module error enums and manual impls (retiring):** 1-variant
  `CatalogError` (`src/codex_catalog/upstream.rs`), 1-variant `HeaderError`
  with hand-written `Display` + `std::error::Error` (`src/codex_context.rs`),
  and 3-variant `ConnectError` (`src/websocket_transport.rs`, discarding
  `aioduct::Error` and passing raw `HeaderMap` for `429 Retry-After` control
  flow).
- **Misclassified control-flow error (retiring):** private `ProtocolError` in
  `src/routes/responses_websocket.rs` deriving `thiserror::Error` solely to
  render snake_case tracing codes (rename to `ProtocolRejection` with
  `Debug + Clone + Copy + PartialEq + Eq` and `code(self) -> &'static str`).

## Review checklist

Verify every item before approving any PR that adds, modifies, or classifies
errors:

- [ ] Request/relay paths converge on `Result<T, AppError>` and startup/CLI
      paths converge on `Result<T, MainError>` (or `T` directly when
      infallible), excluding only file-private foreign-trait adapters (`clap`,
      Serde, `instant_acme::HttpClient`, Axum `Body::from_stream`, `axum_server`
      listeners).
- [ ] Zero crate-local `Result` aliases and zero new foreign `Result` aliases
      (such as `rusqlite::Result`) are introduced.
- [ ] Every newly added error type (excluding file-private foreign-trait
      adapters)—and every error type whose convergence is complete—derives
      `Clone`, `Debug`, `PartialEq`, `Eq`, and `thiserror::Error` with
      `#[non_exhaustive]` and owned structured fields (zero `Arc` clone
      wrappers, `Box<dyn std::error::Error>`, `anyhow`/`eyre`, or foreign error
      fields). Mid-convergence edits to an unconverted type keep every newly
      added variant payload value-typed (`Clone + PartialEq + Eq`).
- [ ] Every public sub-enum owns a self-contained domain boundary, carries 5+
      structured variants, stays payload-only with an accessor on `AppError` or
      `MainError`, and is marked `#[non_exhaustive]`.
- [ ] New failure paths use explicit domain variants with direct pattern
      matching—zero new `error.to_string().contains(...)` classifiers,
      sentinel foreign-error abuse (`ToSqlConversionFailure`, `InvalidQuery`),
      `Result<_, String>` helpers, or `downcast_ref` lookups.
- [ ] Module-private routing, retry, quota, stream, and WebSocket protocol
      rejection carriers are named `*Outcome`, `*Disposition`, or `*Rejection`
      and do not implement `std::error::Error`.
- [ ] File-private foreign-trait adapters (`instant_acme::HttpClient`, Axum
      `Body::from_stream`, `axum_server` wrappers) convert into structured
      crate errors or bounded stream outcomes before leaving their file.
- [ ] `AppError::IntoResponse` and structured logs stay privacy-safe: no raw
      SQLite messages, upstream addresses, prompts, credentials, or upstream
      body snippets leak into `ErrorResponse.error.message` or logs; any
      `ToSchema` / OpenAPI change regenerates the SDK via `just sdk-generate`.
- [ ] Unit tests cover `Clone` and `PartialEq` for every newly value-typed
      error or variant, asserting that semantically distinct failures compare
      unequal, plus HTTP `status()` and redacted wire body assertions for
      `AppError` variants.
