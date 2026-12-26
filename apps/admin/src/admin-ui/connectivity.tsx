import { useEffect, useRef, useState } from "react";
import { t } from "@lingui/core/macro";
import { Trans } from "@lingui/react/macro";
import { LoaderCircleIcon, RadioTowerIcon, RefreshCwIcon } from "lucide-react";

import { api } from "../api";
import type { ConnectivityCheck, ConnectivityResponse } from "../types";
import { Button } from "@/components/ui/button";
import {
  Dialog,
  DialogContent,
  DialogDescription,
  DialogFooter,
  DialogHeader,
  DialogTitle,
  DialogTrigger,
} from "@/components/ui/dialog";

function summary({ providers, references }: ConnectivityResponse) {
  const reachable = (item: ConnectivityCheck) => item.status != null;
  if (!references.some(reachable) && !providers.some(reachable)) {
    return t`No site responded. Check the relay server’s network, DNS and proxy settings.`;
  }
  if (providers.some((item) => !reachable(item))) {
    return t`Some sites responded. Check the network path to the unreachable providers.`;
  }
  if (providers.some((item) => (item.status ?? 0) >= 500)) {
    return t`A provider or gateway returned a server error. Check its service status.`;
  }
  if (providers.some((item) => item.status === 429)) {
    return t`Provider sites responded. A site rate-limited the check.`;
  }
  return t`All provider sites responded. This does not verify model availability.`;
}

function result(item: ConnectivityCheck) {
  if (item.status != null) return `HTTP ${item.status}`;
  switch (item.outcome) {
    case "timeout":
      return t`Timed out`;
    case "dns":
      return t`DNS lookup failed`;
    case "tls":
      return t`TLS handshake failed`;
    default:
      return t`Connection failed`;
  }
}

function Sites({ title, items }: { title: string; items: readonly ConnectivityCheck[] }) {
  return (
    <section className="min-w-0">
      <h3 className="mb-1 text-xs font-medium text-muted-foreground">{title}</h3>
      <ul className="divide-y">
        {items.map((item) => (
          <li
            key={item.origin}
            className="flex flex-wrap items-center justify-between gap-x-3 gap-y-1 py-2 text-sm"
          >
            <span className="min-w-0 break-all">{item.origin.replace(/^https:\/\//, "")}</span>
            <span className="flex items-center gap-3 text-xs tabular-nums">
              <span
                className={
                  item.status == null || item.status >= 500
                    ? "text-destructive"
                    : item.status === 429
                      ? "text-amber-600 dark:text-amber-400"
                      : "text-foreground"
                }
              >
                {result(item)}
              </span>
              <span className="w-16 text-right text-muted-foreground">{item.elapsedMs} ms</span>
            </span>
          </li>
        ))}
      </ul>
    </section>
  );
}

export function ConnectivityButton() {
  const current = useRef<AbortController | null>(null);
  const [data, setData] = useState<ConnectivityResponse | null>(null);
  const [failed, setFailed] = useState(false);
  useEffect(() => () => current.current?.abort(), []);

  async function check() {
    current.current?.abort();
    const controller = new AbortController();
    current.current = controller;
    setData(null);
    setFailed(false);
    try {
      const response = await api.checkConnectivity(controller.signal);
      if (!controller.signal.aborted) setData(response);
    } catch {
      if (!controller.signal.aborted) setFailed(true);
    }
  }

  const loading = !data && !failed;
  return (
    <Dialog
      onOpenChange={(open) => {
        if (open) void check();
        else current.current?.abort();
      }}
    >
      <DialogTrigger asChild>
        <Button variant="outline">
          <RadioTowerIcon data-icon="inline-start" />
          <Trans>Check network</Trans>
        </Button>
      </DialogTrigger>
      <DialogContent className="max-h-[85svh] overflow-y-auto">
        <DialogHeader>
          <DialogTitle>
            <Trans>Relay network check</Trans>
          </DialogTitle>
          <DialogDescription>
            <Trans>
              Checks run from the TT server without credentials. Even 401, 403 or 405 confirms an
              HTTP response.
            </Trans>
          </DialogDescription>
        </DialogHeader>
        <div role="status" className="rounded-md bg-muted px-3 py-2 text-sm">
          {data ? (
            summary(data)
          ) : failed ? (
            t`Could not run the check. Verify your connection to the TT server.`
          ) : (
            <span className="flex items-center gap-2">
              <LoaderCircleIcon className="size-4 animate-spin" />
              <Trans>Checking connectivity…</Trans>
            </span>
          )}
        </div>
        {data && (
          <>
            <Sites title={t`Provider sites`} items={data.providers} />
            <Sites title={t`Public network references`} items={data.references} />
          </>
        )}
        <DialogFooter>
          <Button variant="outline" disabled={loading} onClick={() => void check()}>
            <RefreshCwIcon data-icon="inline-start" />
            <Trans>Check again</Trans>
          </Button>
        </DialogFooter>
      </DialogContent>
    </Dialog>
  );
}
