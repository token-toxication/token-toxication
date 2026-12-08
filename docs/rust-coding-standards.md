# Rust coding standards

[Back to the project README](../README.md)

Use these rules when writing or reviewing Rust in Token Toxication. For build,
format, test, and generation commands, use the
[development guide](development.md#common-commands).

The server is one crate with one library target and one binary target. Every
rule below is written for that shape: a long-running Axum process that relays
streaming traffic, owns a SQLite database, and publishes an OpenAPI contract.

## Workspace shape

- **Declare module visibility in `lib.rs`.** Use `pub` for the crate's real
  surface and `pub(crate)` for internal modules such as `codex_context`,
  `relay_attempt`, and `relay_retry`. Widening a module to `pub` is an API
  decision, not a convenience.
- **Keep layers apart.** Persistence lives in `db.rs`, request parsing and
  responses in `routes.rs` and `routes/`, selection policy in `routing.rs`,
  provider wire adaptation in the adapter modules (`gemini_code_assist`,
  `codex_catalog`, `antigravity_oauth`), and observable state in
  `relay_metrics` and `analytics`. A handler that speaks SQL or rewrites a
  provider payload belongs in one of those modules instead.
- **Add dependencies to the workspace manifest.** Declare versions once in the
  root `Cargo.toml` under `[workspace.dependencies]` and reference them with
  `workspace = true`. Do not pin a second version inside the crate.
- **Do not introduce `unsafe`.** The crate contains none; a change that needs it
  is an architecture decision that belongs in review before it is code.

## Formatting and lints

- Run `cargo fmt`. The repository has no `rustfmt.toml` and no `clippy.toml`, so
  default style is the style; do not rely on local overrides.
- Clippy runs as `cargo clippy --workspace --all-targets -- -D warnings`, and CI
  sets `RUSTFLAGS=-Dwarnings`. A warning is a failed build.
- Suppress a lint only with a trailing comment that names the reason, as
  `#[allow(clippy::too_many_arguments)]` does in `quota_capacity.rs`. Prefer
  fixing the code over allowing it.

## Imports

- Group imports the way rustfmt does: `std` first, then external crates, then
  `crate::`, `super::`, and `self::`, with a blank line between groups.
- Name imported items explicitly. Glob imports such as `use super::*;` are
  allowed only in test code and in test-only files.
- Keep multi-item paths in braces and sorted; the wide `use crate::{...}` blocks
  in `db.rs` and `analytics.rs` are the reference.

## Ownership and borrowing

- **Prefer one owner and borrowed references over `Rc` or `Arc`.** Shared
  ownership is justified where it already is: `AppState` fields, `Db`'s
  `Arc<Mutex<Connection>>`, and the concurrency and OAuth registries behind
  `Arc<Mutex<_>>`. Anywhere else, explain the trade-off in review instead of
  defaulting to a handle.
- **Clone handles, not payloads.** Cloning `AppState`, `Db`, or an `Arc` is
  cheap; cloning a request body, a response stream, or a large JSON `Value` is
  not. Borrow instead, especially on the relay path.
- **Tie returned borrows to their source with an explicit lifetime.** When a
  function returns data owned by an argument, name the relationship, as
  `select_route<'a>(candidates: &'a [ProviderRouteSelection], ...) ->
  Option<&'a ProviderRouteSelection>` does. Avoid returning borrowed data when
  the caller needs it beyond the input's lifetime.
- **Use `Cow` or `&str` over `String` for read-only text**, and convert to an
  owned `String` only when the value outlives its input or is stored.

## Function inputs and outputs

- **Borrow the data, not its container.** Prefer `&T`, `&[T]`, `&str`, and
  `Option<&T>` over `&Box<T>`, `&Vec<T>`, `&String`, and `&Option<T>`. Require a
  particular container only when the function depends on it.
- **Accept generics for behavior the function only invokes.** `rng: &mut impl
  Rng` in `routing.rs` is the model: state the capability, not the concrete
  type.
- **Return owned values at the crate's public boundary.** Handlers, database
  functions, and adapter conversions return `Vec<T>`, `String`, or a named
  struct. Return an iterator or `impl Iterator` only for internal traversal
  helpers whose callers consume results lazily.
- **Avoid `impl Into<T>` in application code.** Take the concrete type and
  convert at the call site; reserve `Into` for genuinely generic library APIs.
- **Give an ambiguous `bool` a name at the call site.** Prefer a small enum when
  a parameter selects behavior; otherwise add an inline comment naming the
  argument's purpose.

## Async, locks, and blocking work

- **Never hold a mutex guard across external I/O.** Database functions lock,
  perform the synchronous `rusqlite` work, and return. Relay, upstream, and
  filesystem awaits happen outside the guard.
- **Bound external waits.** Every upstream call, stream wait, and handshake has
  a timeout derived from configuration (`relay_stream_idle_timeout`,
  `relay_stream_max_duration`, HTTP timeouts) rather than a hidden constant.
- **Keep the analytics path off the relay path.** Dashboard reads use their own
  connection and their own bound so a slow report cannot stall requests. Extend
  that separation rather than adding queries to the relay mutex.
- **Spawn detached tasks only for process-lifetime work** such as signal
  handling and background monitors. Per-request work whose failure must be
  reported to the client is awaited, not detached.
- **Propagate cancellation.** Honour the shutdown signal and client
  disconnects; a cancelled request must release its account slot, queue entry,
  and metrics bookkeeping.

## Error handling

- **Use `thiserror` and nothing else.** Do not add `anyhow`, `eyre`, or a crate
  local `Result` alias. Spell out `Result<T, E>` in signatures.
- **One error enum per owning domain.** `ConfigError`, `AcmeError`,
  `ServerError`, `MainError`, and `AppError` live in `error.rs` because they
  cross module and process boundaries. A module may keep its own error next to
  it (`CatalogError`, `ConnectError`, `HeaderError`) only while it stays inside
  that module. Add a variant to the owning enum instead of a new error type per
  operation.
- **Write messages as short lowercase clauses** that name the failed action,
  with no trailing period: `bind HTTP listener at {addr}: {source}`. Acronyms
  such as `ACME` keep their case. Include the underlying failure once, through
  `{source}`.
- **Mark the cause as `#[source]`**, and use `#[error(transparent)]` with
  `#[from]` only for pure pass-through.
- **Attach context where the error is raised**, not where it surfaces. Use
  `map_err` into the target variant and carry the values that make the failure
  diagnosable (path, address, identifier).
- **`AppError` is the HTTP surface.** Variants map to status codes through
  `status()`. Keep handler errors typed rather than formatting strings at each
  call site, and do not leak internal addresses or credentials into `message`.
- **Reserve panics for bugs.** Invalid client input, upstream failures, absent
  optional values, and ordinary I/O return `Result` or `Option`. Test code may
  `unwrap`; prefer `expect("...")` that names the fixture being built.
- **Distinguish expected outcomes from failures.** A rate limit, a quota
  exhaustion, a client cancellation, and a service shutdown are recorded
  outcomes with their own classification, not generic internal errors.

## Public types and the API contract

- **Anything reachable from a handler is contract.** Derive `Serialize`,
  `Deserialize`, and `ToSchema` on request and response models, then run
  `just sdk-generate` and commit the schema-consistent code. A field added
  without regeneration breaks the admin client.
- **Use camelCase on the wire, snake_case in Rust.** API models carry
  `#[serde(rename_all = "camelCase")]`; database columns and Rust fields stay
  snake_case.
- **Make optional request fields defaultable.** Use `#[serde(default)]` so older
  clients that omit a field keep working, and
  `skip_serializing_if = "Option::is_none"` only when the field is genuinely
  optional in responses.
- **Tolerate unknown upstream values.** When parsing provider data, add a
  `#[serde(other)]` catch-all variant such as `ReportedServiceTier::Unknown`
  instead of failing deserialization on a value the provider introduces later.
- **Treat exhaustively matched public enums as a migration.** Client, database,
  and admin UI all depend on the full variant set; adding a variant is one
  change that updates every match arm, the generated SDK, and the UI.

## Logging, metrics, and privacy

- **Log metadata only.** Never log prompts, messages, credentials, API keys,
  request or response bodies, raw upstream payloads, or unbounded header
  values. Log identifiers, status codes, bounded outcome classes, and counts.
- **Make live behavior verifiable.** Relay, authentication, routing, retry, and
  transport changes must expose enough bounded metrics or structured logs
  (transport, status, outcome class, retry index) to confirm the behavior on the
  running service.
- **Attribute a terminal error to one request.** Keep request and connection
  correlation IDs separate, record the terminal event and the connection action
  independently, and never let a rate limit cancel unrelated in-flight
  requests without an explicit, observable connection-level reason.
- **Use `tracing` fields for values** that operators will filter on, and keep
  the message a stable, low-cardinality phrase.

## Documentation comments

- **Start each non-obvious module with `//!`** stating what it owns and the
  invariants a maintainer must preserve, as `account_concurrency.rs`,
  `analytics.rs`, and `provider_account_quota.rs` do.
- **Use `///` on public items to state the contract**, not to restate the name.
  Document units, ranges, and the meaning of `None` where they are not obvious.
- **Comment the reason, not the mechanics.** Delete a comment when the code it
  describes changes; a stale comment is worse than none.

## Testing

- **Keep tests in the library.** This crate has no `tests/` integration
  directory. Use `#[cfg(test)] mod tests` for a small suite, `#[cfg(test)] mod
  tests;` plus `<module>/tests.rs` for a large one, and
  `#[cfg(test)] mod tests { mod name; }` with `routes/tests/*.rs` for handler
  suites. Use `#[path = "..."]` when the file cannot live in a same-named
  directory, as `db.rs` does with `codex_credits_tests.rs`.
- **Name tests as full sentences describing behavior.** For example
  `analytics_reads_do_not_wait_for_the_relay_connection_mutex` or
  `migrates_existing_codex_routes_to_managed_catalog_entries`.
- **Use `#[tokio::test]` for async tests** and `Connection::open_in_memory()` or
  `Db::open(Path::new(":memory:"))` for database fixtures.
- **Exercise the contract through the router** when status codes, headers,
  streaming framing, or the OpenAPI shape matter; call internals directly only
  for pure logic such as selection, normalization, or parsing.
- **Add a focused test in the same change** for routing, normalization,
  provider health, retry behavior, or public API behavior. Run `just ci` before
  submitting.

## Review checklist

Before handing off a Rust change, confirm:

- `cargo fmt` and `cargo clippy --workspace --all-targets -- -D warnings` are
  clean, and `just test` passes.
- New errors are variants of an existing enum, or a module-local error that
  stays inside its module, with a named cause and no lost context.
- No new `Arc`, `clone()`, or `unwrap()` appears on the relay hot path without a
  reason in review.
- Contract changes regenerated the OpenAPI document and admin SDK.
- Logs and metrics stay metadata-only, and new behavior is observable on the
  running service.
