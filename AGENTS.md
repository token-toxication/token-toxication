# AGENTS.md

Token Toxication is a self-hosted Rust relay server (`crates/token-toxication-server/`)
with SQLite persistence, managed ACME TLS, an OpenAPI contract, and an embedded
React admin console (`apps/admin/`). Use Rust edition 2024 and the toolchain
pinned in [rust-toolchain.toml](rust-toolchain.toml).

## Standards and guardrails

- Read and follow the [Rust coding standards](contributing/rust-coding-standards.md)
  before writing, planning, or reviewing Rust changes.
- Before editing code or reviewing a PR, check
  [.agents/defensive-patterns.md](.agents/defensive-patterns.md) for the change
  surface you touch.
- Before adding, changing, or reviewing error types, foreign-error boundary
  conversions, or failure-recovery control flow, read
  [.agents/error-architecture.md](.agents/error-architecture.md).
- Read [CONTEXT.md](CONTEXT.md) before changing Admin UI terminology or domain
  concepts.
- Keep logs and metrics metadata-only: never log prompts, credentials, API
  keys, request/response bodies, or raw upstream payloads.
- After changing `utoipa` schemas or API routes, run `just sdk-generate` so the
  generated OpenAPI document and admin client stay synchronized.

## Route by change surface

Read the owning guide before changing behavior, and update it in the same PR
when observable behavior changes:

| Changing | Read first |
| --- | --- |
| Relay endpoints, wire protocols, headers | [docs/relay-api.md](docs/relay-api.md) |
| Provider accounts, model routes, failover | [docs/routing-and-providers.md](docs/routing-and-providers.md) |
| Reliability, TLS/ACME, privacy, configuration | [docs/operations.md](docs/operations.md) |
| Usage analytics and query limits | [docs/metrics.md](docs/metrics.md) |
| Client setup and generated configs | [docs/client-setup.md](docs/client-setup.md) |
| Build, test, and SDK generation workflow | [docs/development.md](docs/development.md) |

## Workspace layout

```text
crates/token-toxication-server/  Axum relay server, routing, SQLite, ACME/TLS, OpenAPI
apps/admin/                      Embedded React/TypeScript admin interface
CONTRIBUTING.md                  Contributor guide
contributing/                    Workspace coding standards
CONTEXT.md                       Admin UI domain glossary
docs/                            User, operations, API, and development guides
.agents/                         Agent-only checklists and workflow references
```

## Verification gates

Run the narrowest meaningful tests while iterating, then verify the gates
relevant to your change before handing off:

- Formatting and lints: `just fmt-check`, `just clippy`
- Rust suite: `just test`
- OpenAPI SDK & Admin UI: `just sdk-generate`, `just ui-check`, `just ui-test`,
  `just ui-build`
- Full local CI pipeline: `just ci`
