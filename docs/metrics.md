# Relay analytics

Open **Metrics** in the sidebar (`/analytics`) for ECharts and authenticated
SQLite-backed analytics. Overview keeps the provider pool and recent requests.
The existing `/metrics` URL remains the runtime JSON endpoint, not a UI page.
Choose the last hour, 24 hours, seven days, 30 days, or 60 days, then optionally
filter by model or provider account. Sixty days is the longest supported
window. Historical account search includes deleted accounts; those rows retain
their stable IDs rather than disappearing from totals.

## Reading the charts

- Counts are **completed upstream attempts**, grouped by completion time, not
  user requests, arrival rate, or live concurrency. A retry can add an attempt.
- Success rate uses classified attempts as its denominator, including client
  cancellations and service shutdowns. Unknown outcomes are shown separately.
  This is not an end-to-end availability or logical-request success metric.
- TTFT, attempt duration, queue wait, and output speed use successful measured
  attempts only. Percentiles use exact nearest rank; absent samples stay empty.
  Attempt duration excludes queueing and previous attempts. Output speed excludes
  the wait for the first token.
- Total recorded tokens are input plus output. Cached tokens are part of input.
  The cache split and weighted hit rate only use complete, valid usage records;
  other recorded input is shown as unclassified. Missing usage is not free usage.
- The rightmost bucket is still in progress. Times display in the browser's local
  timezone; the API returns UTC boundaries. Historical series survive restarts.
- Runtime diagnostics are **unfiltered counters since service startup**. They
  reset on restart and include routing rejections that have no upstream attempt.
  Internal overload retries and cross-account retry attempts are distinct counts.
  Internal retry totals count completed attempts explicitly marked as internal
  retries, never the cumulative retry index attached to each log row.

Older logs do not have persisted transport/outcome metadata. Their attempts,
status codes, and recorded tokens remain visible, but classifications and
successful-performance sample coverage may initially be incomplete. The relay
does not guess WebSocket transport from the request path.
Old records without the per-attempt internal-retry marker are excluded from that
counter; cumulative retry indexes are preserved in request logs, not summed.

## Requested and upstream-reported service tiers

Request-log `requestSummary.serviceTier` records the **forwarded request** tier.
`requestSummary.upstreamServiceTier` independently records the last non-null tier
reported in the upstream JSON response or SSE/WebSocket response events. A final
report supersedes an earlier report; missing events do not erase an observation.
Observations reset between attempts and between responses on a reused connection.

- Missing or null reports, including historical rows, stay null. They are not
  filled from the request and do not imply `default` or a downgrade.
- Recognized values retain their reported spelling; unrecognized strings and
  invalid types become the bounded `unknown` value, never raw upstream text.
- A report is what the provider claimed, not proof of the scheduling resources
  actually allocated. Compare the same model, account, input, reasoning settings,
  transport, and cache conditions before attributing speed changes to a tier.
- `relay attempt completed` journal events include request/account correlation,
  transport, status, outcome, retries, both tiers, timings, and token counts. The
  journal uses `unreported` for a missing upstream tier. No bodies are logged.

This is additive metadata in existing SQLite JSON summaries; no migration or
backfill is required. Response bodies and forwarded request settings are unchanged.

## Zero, missing measurements, and empty results

Chart behavior follows the distinctions in Grafana's current Time series panel,
inspected at Grafana `13.3.0-pre` revision
`918b1dd9b50b054bd0d36988f33f8b1f2fdc9950`.
This is semantic alignment within ECharts, not pixel-identical rendering.

- **Zero is data:** a measured `0 ms`, `0%` with a valid denominator, and an
  explicit aggregate count of zero remain zero in charts, stats, tables, and
  tooltips. The recorded-token counter is not an estimate of missing usage.
- **Missing is not zero:** nullable/non-finite measurements leave gaps; missing
  stat/table values display `—`. No null-to-zero filling or gap connection is
  enabled. Tooltip rows without measurements are omitted; zero rows remain.
- **No rows:** a successfully loaded plot without rows shows `No data`. Rows
  containing only null measurements retain their series and selected time axis,
  without a fabricated line, markers, or numeric y-axis. An empty ranking is not
  a group with a zero value.
- **Stable time range:** time plots use timestamp coordinates and the response's
  UTC window boundaries. Sparse data does not collapse or expand the selected
  range. No samples are duplicated to extend a line; invalid timestamps are not
  plotted at the Unix epoch. Group comparisons keep category axes.
- **Points and scales:** automatic point density keeps dense lines readable and
  isolated observations visible, including isolated zero. An all-zero numeric
  axis uses a non-degenerate `[0, 1]` fallback, without changing the observations.
  These exact bounds and the density cutoff are ECharts application policy, not
  a claim about Grafana's full-graph uPlot tick calculation. Zero is not centered.
- **Query lifecycle:** initial loading, refreshing buffered data, and query errors
  stay separate from successful empty results. A failed refresh keeps only the
  same filter's snapshot and its visible warning; it never becomes zero data.

## Refresh and resource limits

The Metrics page refreshes analytics every 15 seconds for the hour and 24-hour
ranges, every 30 seconds for seven days, and every 60 seconds for 30 and 60 days
while visible. Leaving the page stops its refresh timer and aborts pending
analytics requests. A failed refresh keeps the snapshot for the **same filters**
and marks it stale. Changing filters never displays another filter's snapshot;
late responses are ignored. Each chart also exposes an accessible data table.

Analytics use an independent query-only SQLite connection in a blocking worker,
not the relay's shared connection mutex. One worker runs at a time, a queued
request waits at most one second, SQLite work is interrupted after five seconds
(ten seconds for the 30- and 60-day cold-cache scans), and up to 16 query
contexts are cached for ten seconds (hour and 24 hours), 30
seconds (seven days), or 60 seconds (30 and 60 days). Responses have at most 288
buckets and each ranking has ten entries plus Other. Hour and 24-hour ranges use
1-minute and 5-minute buckets; seven days uses hourly buckets; 30 days uses
3-hour buckets; 60 days uses 6-hour buckets. Exact percentiles accept at most
2,000,000 successful attempts per query to bound memory; larger or timed-out
queries fail rather than sampling silently. Select a shorter range or narrower
filter if necessary. Each history refresh reads only the columns and
classifications it needs, merges classification and ranking passes, and keeps
percentile samples in one bucket-grouped copy before computing exact nearest
ranks. Analytic scans use the `idx_request_logs_analytics` covering index,
which includes the normalized `usageComplete` expression, so long windows do
not re-read request rows or re-parse summary JSON for each pass. These limits
bound analysis work, not relay request traffic.

Admin-only endpoints:

- `GET /admin/api/analytics?range=24h&rankBy=attempts`
- `GET /admin/api/analytics/options?range=24h&dimension=account&search=&page=0`

Optional history filters are `model` and `accountId` (`unassigned` selects no
account). Ranking choices are `attempts`, `tokens`, and `failures`. Options are
searchable by name or ID, 50 per page. Responses contain aggregate metadata only,
not prompts, credentials, request bodies, or upstream error messages. No separate
monitoring service or production configuration change is required.
