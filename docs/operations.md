# Operations

[Back to the project README](../README.md)

## Reliability

Provider account health and route health are tracked separately.

| Upstream outcome | Recorded behavior |
| --- | --- |
| HTTP 401 or 403 | Block the provider account |
| HTTP 429 | Cool the selected route for 60 seconds |
| MiniMax model quota reaches zero | Cool the selected route for one hour |
| HTTP 5xx or transport failure | Cool the selected route for 30 seconds |
| Responses `server_error` event | Record 502 and cool the route for 30 seconds |
| Responses `rate_limit_exceeded` event | Record 429 and cool the route for 60 seconds |
| Unknown Responses failure code | Record 502 without changing route health |

Codex subscription retries that have not produced text, reasoning, or tool output use the
OpenCode-compatible bounded policy: up to ten attempts, exponential gaps starting at two
seconds and capped at ten seconds per gap, jitter, and a maximum accepted `Retry-After` of
15 minutes. Requests with `previous_response_id` or already-started output are not replayed.

OpenAI Responses streams can fail after the upstream has already returned HTTP 200. The relay recognizes terminal `error` and `response.failed` events and records the attempt as failed.

The original response stream is forwarded unchanged. Failure classification affects route health and request logs, not the bytes returned to the client.

### Check network connectivity

In the dashboard's **Provider pool**, select **Check network** to compare the
TT server's connectivity to OpenAI API, ChatGPT and enabled provider origins
against Cloudflare and Google. This works even with no accounts. Each click
calls the authenticated `POST /admin/api/connectivity` endpoint. The server
sends anonymous HTTP HEAD requests to site roots, once per distinct origin,
without following redirects. It uses up to eight concurrent checks, each
bounded by the upstream connection timeout or five seconds, whichever is
shorter. No model calls, account health changes or background polling occur.

Times include connection setup and the wait for response headers. HTTP 401,
403 and 405 still show that an HTTP endpoint responded. A 5xx response can
come from a gateway or the site. If only a provider fails, check the route
to that site. If all checks fail, check the server's egress, DNS and proxy.
These results do not verify credentials, inference, or a global outage.

### Codex catalog client version

`GET /openai/v1/codex/models` sends the newest `@openai/codex` release as
`client_version`, not the version reported by the calling client. The relay
checks the package registry at startup and then at most once every two hours,
reusing the last successful value when a check fails. The checked version and
the fallback used after a failed check are logged as bounded metadata.

### Codex subscription credits

In **Provider Accounts → Codex quota**, choose **Allow credits continuation** and
confirm the spending notice. This account-level permission defaults off, persists
across restarts and future quota cycles, and can be disabled in the same dialog,
even when the quota query fails. It applies to all clients routed to that account.
Reset credits (usage-limit reset vouchers) remain a separate, read-only display.

The relay retains the exhausted included-quota observation. An opted-in account
can bypass only that observation, with positively reported available or unlimited
credits and no spending restriction. It rechecks once per minute; credit metadata
older than two minutes cannot authorize continuation. Missing metadata, failed
refreshes, additional-model restrictions and unknown limit types do not authorize
a bypass. Disabling permission immediately restores normal quota eligibility for
new requests, including queued work and requests on reused WebSockets. It does not
cancel already-running work.

Actual upstream quota, credit-balance and spend-limit failures are not erased by
enabling permission or opening the quota dialog. Credit-balance and organization/
project spend-limit failures block the account, not just the selected model, until
the normal quota recheck is due and a subsequent observation permits retry.
Authentication blocks, inactive accounts, route cooldowns and ordinary upstream
rate limits remain effective. A WebSocket policy rejection is request-scoped and
keeps the client connection open.

This is a **local routing continuation permission, not a billing cap**. OpenAI uses
included allowance first and can automatically debit credits afterward. Accounting
may lag and the account may be used elsewhere, so switching this off cannot
guarantee zero credit charges. The relay does not configure automatic purchases,
change OpenAI spend controls, redeem vouchers or report a request as billed to
credits without upstream evidence.

API: `ProviderAccount.allowCredits` is false for existing and newly created
accounts. Use `PATCH /admin/api/provider-accounts/{id}` with only
`{"allowCredits":true}` or `{"allowCredits":false}`. Enabling requires an active,
non-blocked Codex subscription account and a successful current quota read;
disabling does not require an upstream read. Permission changes do not repair
credentials or reset health. The quota response adds `creditsUsable`, describing
that observation only, not the account's opt-in or actual upstream rejections.

Metadata-only logs expose permission changes and bounded quota outcomes. Existing
request outcomes retain transport, status and retry-count dimensions. Reused
WebSocket rejections log request/connection IDs and `connection_action=keep_open`.
No production debit verification was performed for this feature.

Reference: OpenAI Codex `6bfdc75f0d9e6fae313234f694839866d7c63c39`
(2026-11-12) and the [official credits guide](https://help.openai.com/en/articles/12642688-using-credits-for-flexible-usage-in-chatgpt-personal-plans).
The installed CLI reports `0.163.0`; a matching build of the reference revision
was blocked while fetching the `rusty_v8` Abseil Git submodule (a SecureTransport
network error), so latest-client compatibility has not been validated. No
request-level credits parameter or wire-format change is introduced.

## Usage analytics and privacy

### Request logs

Request logs store the operational metadata required to diagnose routing and provider behavior:

- Upstream origin and path without query parameters
- Top-level request keys and body size
- Streaming mode
- Public and upstream model IDs
- Stripped parameter names
- Status, latency, average output token throughput (OTPS), error category, and provider account
- Logical request id, physical attempt index, retry-after advice, output boundary, and TTFT

Request logs do not store:

- Prompt, message, or input content
- Authorization headers or API keys
- Query parameters
- Raw request or upstream response bodies
- Provider-controlled failure messages

### Token and cache accounting

When a provider reports usage, the relay stores input, cached-input, and output token counts. It does not estimate or locally tokenize requests.

Streaming logs are finalized after the upstream stream ends so terminal usage events are captured.

`OTPS` is reported as output tokens divided by the time from the first output delta to stream
completion, excluding TTFT. Requests without an observable output delta display no OTPS value.

`TTFT` is the elapsed time from the start of one physical upstream attempt to its first
observable text, reasoning, or tool output. It is stored per attempt and is not folded into
the retry count or total latency. A retried logical request therefore has one TTFT for each
attempt, while the attempt index makes the retry boundary explicit.

```text
cache hit rate = cached input tokens / input tokens
```

The Metrics page shows a weighted cache hit rate for the selected hour, 24 hours,
seven days, 30 days, or 60 days. Only complete usage records with a valid cache
split enter its denominator; other recorded input remains unclassified. With no
valid input denominator it displays `—`, not `0%`. Per-request logs retain their
recorded usage values. See [Relay analytics](metrics.md) for coverage and metric
definitions.

Failed streams retain provider-reported usage when present. If the provider sends no usage, the token fields remain zero and the request status and error identify the failed attempt.

## Configuration and TLS

Every server option is available as a command-line flag and, where listed, an environment variable. Run the server with `--help` for the complete mapping.

### Core settings

| Environment variable | Default | Purpose |
| --- | --- | --- |
| `TT_BIND_ADDR` | `0.0.0.0:3000` | Main HTTP or HTTPS listener |
| `TT_DATABASE_PATH` | `data/token-toxication.sqlite3` | SQLite database path |
| `TT_STATIC_DIR` | `apps/admin/dist` | Optional external admin build; embedded assets are the fallback |
| `TT_INSTANCE_NAME` | unset | Lowercase slug (`a-z`, `0-9`, `-`, `_`; max 32) shown in the admin UI and used as the client setup provider ID, so one client can connect to several deployments; the key env var becomes `TOKEN_TOXICATION_API_KEY_<NAME>` |
| `TT_HTTP_HEADER_TIMEOUT_SECS` | `60` | HTTP/1 header and between-request idle deadline; must be positive |
| `TT_RELAY_STREAM_IDLE_TIMEOUT_SECS` | `1800` | Maximum gap between upstream streaming response chunks |
| `TT_RELAY_STREAM_MAX_DURATION_SECS` | `900` | Maximum lifetime of one relay stream |
| `TT_UPSTREAM_CONNECT_TIMEOUT_SECS` | `10` | Deadline for one upstream TCP and TLS connection attempt; must be positive |
| `TT_UPSTREAM_CONNECTION_MAX_LIFETIME_SECS` | `300` | Maximum age of a pooled upstream connection before a fresh connection is dialed; must be positive |
| `TT_ADMIN_USERNAME` | `admin` | Admin login username |
| `TT_ADMIN_PASSWORD` | `change-this-password` | Admin login password; change before deployment |
| `TT_API_KEY_PREFIX` | `tokentoxication-` | Prefix for generated relay keys |
| `RUST_LOG` | Server and HTTP info logs | Tracing filter |

### HTTP/1 header and keep-alive timeout

`--http-header-timeout-secs` / `TT_HTTP_HEADER_TIMEOUT_SECS` defaults to 60 seconds
and must be positive. The same native Hyper setting applies to plain HTTP,
certificate-file HTTPS, and both ACME HTTP-01 listeners.

After protocol selection, Hyper bounds incomplete HTTP/1 headers and idle waits
between completed requests. Keep-alive reuse remains enabled within that window.
**This is not a request execution timeout:** uploads, inference, response bodies,
SSE, and upgraded WebSockets do not inherit this deadline.

Waits before protocol selection, including completely silent HTTP connections,
are outside this setting. TLS handshake limits, HTTP/2 settings, and existing
request-level metrics and logs are unchanged. No FD monitoring or custom
connection-reclamation mechanism is added.

### Upstream connection timeouts

`--upstream-connect-timeout-secs` / `TT_UPSTREAM_CONNECT_TIMEOUT_SECS` bounds
each fresh TCP and TLS connection attempt to an upstream provider. It is a
connection deadline, not a request execution limit: streamed responses keep
using the existing idle and maximum-duration settings after headers arrive.

`--upstream-connection-max-lifetime-secs` /
`TT_UPSTREAM_CONNECTION_MAX_LIFETIME_SECS` caps how long a pooled upstream
connection may be reused. After that age a new request dials a fresh
connection using the current DNS answer. This prevents one connection to a
dead endpoint from pinning every later request to that endpoint.

Both deadlines apply to the shared relay HTTP clients and the WebSocket
upgrade client. They do not change listener settings, routing policy, or
request-level retry budgets.

### TLS modes

| Mode | Behavior |
| --- | --- |
| `off` | Serve plain HTTP on `TT_BIND_ADDR` |
| `cert-files` | Serve HTTPS from an existing certificate and private key |
| `acme-http-01` | Obtain and renew certificates through ACME HTTP-01 |

Use existing certificate files:

```bash
token-toxication-server \
  --bind-addr 0.0.0.0:443 \
  --https-mode cert-files \
  --tls-cert-path /etc/token-toxication/fullchain.pem \
  --tls-key-path /etc/token-toxication/privkey.pem
```

Manage a certificate through ACME:

```bash
token-toxication-server \
  --bind-addr 0.0.0.0:443 \
  --https-mode acme-http-01 \
  --acme-identifier relay.example.com \
  --acme-email ops@example.com \
  --acme-http-bind-addr 0.0.0.0:80 \
  --acme-cert-dir /var/lib/token-toxication/acme
```

HTTP-01 validation requires the challenge listener to be reachable on public port 80. Use `--acme-allow-nonstandard-http-port` only when an explicit forwarding layer maps public port 80 to another local port.

ACME accepts a domain or public IP address. IP certificates use the short-lived profile and renew aggressively. Account data, certificates, keys, and metadata remain under the configured certificate directory.

When systemd runs the service as a non-root user on ports 80 or 443, grant only the low-port bind capability:

```ini
AmbientCapabilities=CAP_NET_BIND_SERVICE
CapabilityBoundingSet=CAP_NET_BIND_SERVICE
```

## Observed Codex token capacity

The Codex account quota dialog automatically shows observation segments for each
quota window, recorded token composition, and an estimated full-quota capacity.
There is no calibration button or exclusive-use setting. Existing request history
cannot reconstruct old quota changes: observation starts after this version runs.

For active Codex subscription accounts, the server samples quota once per minute
while requests are running and for ten minutes after recent activity. New accounts
receive an initial baseline. Idle accounts continue sampling approximately every
three minutes to preserve a settled baseline for the next session. Sampling uses at most four concurrent queries with a
20-second deadline each and does not change routing health. Large account lists
or slow upstreams can reduce sampling frequency. Opening the quota dialog also
records a sample. Reopen the dialog to retrieve the latest observation.

The generic `codex` pool is evaluated independently for its primary and secondary
windows; these overlap and their token counts must not be added together.
Additional quota pools are displayed without token attribution. Tokens are split
into uncached input (`input - cached input`), cached input, and output. Reasoning
is already part of output. Each upstream attempt, including retries and failures
with reported usage, counts separately. The workload detail lists models and
requested service tiers, not a guarantee of the tier actually delivered.

A full-quota estimate uses `observed tokens × 100 / consumed percentage points`.
Estimates start at 3 percentage points with at least 90% of attempts fully
metered and some recorded tokens. These thresholds are heuristics. Attempts
with missing usage, invalid cache counts or a start outside the observation
count against coverage but contribute no tokens. They do not reset collection.
During activity the report uses a settled sample if it yields an estimate,
otherwise it tries the latest sample. Archived observations use the same rule.
When either window or the account reports subscription exhaustion, both windows
stop counting to exclude subsequent paid usage. A missing window closes at
its last observed sample.
Confirmed recovery starts fresh observations. If analytics is unavailable,
the dialog still shows the upstream quota.

A new segment starts after a server restart, a sampling gap over five minutes,
a plan/window change, or a reset boundary change. A remaining-quota increase of
at least one percentage point is confirmed by a later sample at least 30 seconds
apart; smaller corrections conservatively start a fresh segment. Confirmed
recoveries also work without reset-credit records, including observable extra
resets granted by Tibo. The system labels the observed recovery, not its source.
Consumption that hides a reset between samples cannot be detected reliably.
Ambiguous recovery intervals are excluded from extrapolation.

External account usage, upstream lag, rounding, changes in model/token mix, and
unobserved resets can bias results. Neither an estimate nor a full observed segment
is an official token allowance. The UI always explains this limitation and never
requires users to confirm exclusive proxy use.

Sanitized quota snapshots (no credentials or request bodies) are kept for 90 days
per sampled account. Up to 40 historical window segments are retained per account;
the UI returns the latest six. Historical totals are derived from retained request
logs, so removing logs also removes their metering evidence. Cleanup runs when a
new sample is saved; inactive accounts are not a strict wall-clock retention job.
