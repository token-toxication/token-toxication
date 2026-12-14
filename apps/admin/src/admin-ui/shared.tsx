import { useEffect, useRef, useState } from "react";
import type { ComponentProps, ReactNode } from "react";
import { Trans, useLingui } from "@lingui/react/macro";
import { ClipboardCopyIcon } from "lucide-react";
import { Link } from "react-router";

import { adminPaths } from "../admin-routes";
import { copyText } from "./helpers";
import { Button } from "@/components/ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Label } from "@/components/ui/label";
import { Skeleton } from "@/components/ui/skeleton";

export function MissingRecordView({
  title,
  body,
  to,
  label,
}: {
  title: string;
  body: string;
  to: string;
  label: string;
}) {
  return (
    <Card>
      <CardHeader>
        <CardTitle>{title}</CardTitle>
        <CardDescription>{body}</CardDescription>
      </CardHeader>
      <CardContent>
        <Button asChild type="button">
          <Link to={to}>{label}</Link>
        </Button>
      </CardContent>
    </Card>
  );
}

export function NotFoundView() {
  const { t } = useLingui();

  return (
    <MissingRecordView
      title={t`Page not found`}
      body={t`This admin location does not exist.`}
      to={adminPaths.overview()}
      label={t`Back to overview`}
    />
  );
}

export function SettingRow({ label, value }: { label: string; value: string }) {
  return (
    <div className="flex min-w-0 flex-wrap items-center justify-between gap-2 rounded-md border p-3">
      <span className="shrink-0 text-sm text-muted-foreground">{label}</span>
      <span className="min-w-0 break-words text-right font-mono text-sm">{value}</span>
    </div>
  );
}

export function Field({
  label,
  htmlFor,
  children,
}: {
  label: string;
  htmlFor: string;
  children: ReactNode;
}) {
  return (
    <div className="flex flex-col gap-2">
      <Label htmlFor={htmlFor}>{label}</Label>
      {children}
    </div>
  );
}

export function LoadingState() {
  return (
    <div className="grid gap-4 md:grid-cols-2 xl:grid-cols-4">
      {Array.from({ length: 4 }).map((_, index) => (
        <Card key={index}>
          <CardHeader>
            <Skeleton className="h-4 w-28" />
          </CardHeader>
          <CardContent className="flex flex-col gap-3">
            <Skeleton className="h-8 w-20" />
            <Skeleton className="h-3 w-32" />
          </CardContent>
        </Card>
      ))}
    </div>
  );
}

export function EmptyNotice({ title, body }: { title: string; body: string }) {
  return (
    <div className="flex min-h-28 flex-col items-center justify-center gap-2 rounded-md border border-dashed p-6 text-center">
      <div className="text-sm font-medium">{title}</div>
      <div className="text-sm text-muted-foreground">{body}</div>
    </div>
  );
}

// Shows "Copy failed" on the button itself for a moment when copying fails.
// Both labels share one grid cell so the button keeps the width of the longer
// one and does not jump when the label switches.
export function CopyButton({
  value,
  children,
  ...props
}: Omit<ComponentProps<typeof Button>, "type" | "onClick" | "value"> & {
  value: string | null | undefined;
}) {
  const [failed, setFailed] = useState(false);
  const resetTimer = useRef<number | undefined>(undefined);
  useEffect(() => () => window.clearTimeout(resetTimer.current), []);

  async function copy() {
    if (!value) return;
    const copied = await copyText(value);
    window.clearTimeout(resetTimer.current);
    setFailed(!copied);
    if (!copied) {
      resetTimer.current = window.setTimeout(() => setFailed(false), 2000);
    }
  }

  return (
    <Button type="button" {...props} onClick={() => void copy()}>
      <ClipboardCopyIcon data-icon="inline-start" />
      <span className="inline-grid justify-items-center">
        <span className={`[grid-area:1/1] ${failed ? "invisible" : ""}`}>{children}</span>
        <span className={`[grid-area:1/1] ${failed ? "" : "invisible"}`}>
          <Trans>Copy failed</Trans>
        </span>
      </span>
    </Button>
  );
}
