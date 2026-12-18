# Contributing to Token Toxication

Read the [Rust coding standards](contributing/rust-coding-standards.md) before
writing or reviewing Rust code, and [CONTEXT.md](CONTEXT.md) before changing
Admin UI terminology. The [development guide](docs/development.md) explains
prerequisites, repository layout, and common build and test commands.

## Before opening a pull request

- Add a focused test for the behavior you change (routing, normalization,
  provider health, streaming/WebSocket behavior, or HTTP contract).
- When changing `utoipa` schemas or API routes, register them in
  `src/openapi.rs`, run `just sdk-generate`, and commit any updated callers in
  `apps/admin/`.
- When changing visible Admin UI copy, update Lingui catalogs and verify
  `just ui-i18n-check`.
- If users or operators can observe the change, update the owning guide under
  `docs/` in the same pull request.
- Keep logs, metrics, and HTTP error responses metadata-only—never commit
  `.env`, credentials, prompts, raw upstream bodies, or SQLite data.
- Run the affected checks (`just fmt-check`, `just clippy`, `just test`,
  `just ui-check`, `just ui-test`) or the full local pipeline `just ci`. See
  the [Justfile](Justfile) for additional recipes.
