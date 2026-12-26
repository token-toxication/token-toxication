import { t } from "@lingui/core/macro";
import { Trans } from "@lingui/react/macro";
import type { CapacityReport } from "../types";
import { formatCodexWindow, formatDate, formatQuotaPercent } from "./helpers";

const compact = new Intl.NumberFormat("en", { notation: "compact", maximumFractionDigits: 2 });

function statusText(report: CapacityReport) {
  if (report.historical) return t`Insufficient data`;
  switch (report.status) {
    case "exhausted":
      return t`Quota exhausted. Waiting for reset.`;
    case "pending_recovery":
      return t`Confirming quota recovery`;
    case "incomplete":
      return t`Less than 90% of attempts have complete metering.`;
    case "stale":
      return t`Waiting for a quota update`;
    default:
      return report.consumedPoints >= 3
        ? t`Waiting for recorded token usage`
        : t`Collecting data. Estimates start at 3 percentage points of usage.`;
  }
}

function eventText(event: string) {
  switch (event) {
    case "quota_recovery":
      return t`Quota recovery confirmed`;
    case "period_reset":
      return t`Quota window reset`;
    case "sampling_gap":
      return t`Sampling gap`;
    case "observer_restart":
      return t`Server restarted`;
    case "plan_changed":
      return t`Plan or window changed`;
    case "boundary_changed":
      return t`Reset boundary changed`;
    case "quota_correction":
      return t`Quota correction`;
    case "metering_gap":
      return t`New baseline after incomplete metering`;
    case "settled_baseline":
      return t`Settled baseline`;
    default:
      return t`First observation`;
  }
}

function Observation({ report }: { report: CapacityReport }) {
  const { tokens, estimate, attempts, completeAttempts } = report;
  const total = (v: typeof tokens) => v.uncachedInput + v.cachedInput + v.output;
  const rows = [
    [t`Total`, total(tokens), estimate && total(estimate)],
    [t`Uncached input`, tokens.uncachedInput, estimate?.uncachedInput],
    [t`Cached input`, tokens.cachedInput, estimate?.cachedInput],
    [t`Output`, tokens.output, estimate?.output],
  ] as const;
  const coverage = attempts ? Math.floor((completeAttempts * 1000) / attempts) / 10 : null;
  const observed = formatDate(report.observedAt);
  return (
    <article className="min-w-0 space-y-3 rounded-lg border p-4 text-xs text-muted-foreground">
      <div className="flex flex-wrap items-center justify-between gap-2">
        <h4 className="text-sm font-medium text-foreground">
          {formatCodexWindow(report.windowSeconds)} ·{" "}
          {report.window === "primary" ? t`Primary` : t`Secondary`}
          {report.limitId !== "codex" && ` · ${report.limitId}`}
        </h4>
        <div className="flex flex-wrap gap-x-2 tabular-nums">
          <span>
            {formatQuotaPercent(report.remainingStart)} → {formatQuotaPercent(report.remainingEnd)}
          </span>
          <time dateTime={report.observedAt}>
            <Trans>As of {observed}</Trans>
          </time>
        </div>
      </div>
      {report.status === "unassigned_pool" ? (
        <p>
          <Trans>Tokens cannot be attributed to this quota pool.</Trans>
        </p>
      ) : (
        <>
          <table className="w-full text-right tabular-nums">
            <thead>
              <tr className="border-b [&>th]:pb-2 [&>th]:font-normal">
                <th className="text-left">Token</th>
                <th>
                  <Trans>Recorded</Trans>
                </th>
                {estimate && (
                  <th>
                    <Trans>Full quota</Trans>
                  </th>
                )}
              </tr>
            </thead>
            <tbody>
              {rows.slice(0, estimate ? 4 : 1).map(([label, actual, projected], index) => (
                <tr
                  key={label}
                  className={index === 0 ? "text-sm font-semibold text-foreground" : ""}
                >
                  <th scope="row" className="pt-2 text-left font-[inherit]">
                    {label}
                  </th>
                  <td className="pt-2" title={actual.toLocaleString()}>
                    {compact.format(actual)}
                  </td>
                  {projected != null && <td className="pt-2">≈ {compact.format(projected)}</td>}
                </tr>
              ))}
            </tbody>
          </table>
          {!estimate && <p>{statusText(report)}</p>}
        </>
      )}
      <details className="border-t pt-2">
        <summary className="cursor-pointer">
          <Trans>Observation details</Trans>
          {coverage !== null && (
            <span>
              {" "}
              · <Trans>{coverage}% of attempts metered</Trans>
            </span>
          )}
        </summary>
        <p className="mt-2">
          {formatDate(report.startedAt)} — {formatDate(report.observedAt)}
        </p>
        {attempts > 0 && (
          <p>
            <Trans>
              Complete metering: {completeAttempts} / {attempts} attempts
            </Trans>
          </p>
        )}
        <p className="mt-2">{eventText(report.event)}</p>
        {report.workload.length > 0 && (
          <ul className="mt-2 space-y-1">
            {report.workload.map((item) => (
              <li key={`${item.model}:${item.serviceTier}`} className="break-words">
                {item.model} · {item.serviceTier} · {item.attempts}
              </li>
            ))}
          </ul>
        )}
        <p className="mt-2">
          <Trans>Tier is the requested service tier. Retries count as separate attempts.</Trans>
        </p>
      </details>
    </article>
  );
}

export function QuotaCapacity({ reports }: { reports: readonly CapacityReport[] }) {
  if (!reports.length) return null;
  const current = reports.filter((r) => !r.historical);
  const history = reports.filter((r) => r.historical);
  return (
    <section className="min-w-0 space-y-3" aria-label={t`Token usage estimate`}>
      <h3 className="font-medium">
        <Trans>Token usage estimate</Trans>
      </h3>
      <div className={current.length > 1 ? "grid gap-3 sm:grid-cols-2" : "grid gap-3"}>
        {current.map((r) => (
          <Observation key={`${r.limitId}:${r.window}`} report={r} />
        ))}
      </div>
      <p className="text-xs text-muted-foreground">
        <Trans>Based on the current workload. Usage outside this proxy can skew estimates.</Trans>
        {current.length > 1 && (
          <>
            {" "}
            <Trans>Do not add overlapping windows.</Trans>
          </>
        )}
      </p>
      {history.length > 0 && (
        <details>
          <summary className="cursor-pointer text-sm text-muted-foreground">
            <Trans>Recent observation segments</Trans>
          </summary>
          <div className="mt-3 grid gap-3 sm:grid-cols-2">
            {history.map((r, index) => (
              <Observation key={`${r.startedAt}:${index}`} report={r} />
            ))}
          </div>
        </details>
      )}
    </section>
  );
}
