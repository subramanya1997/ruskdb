import type { ReactNode } from "react";

import { ApiError } from "@/lib/api/client";

export function EmptyState({ title, children }: { title: string; children?: ReactNode }) {
  return (
    <div className="rounded-lg border border-dashed px-4 py-8 text-center">
      <p className="text-sm font-medium">{title}</p>
      {children ? <div className="mt-1 text-sm text-muted-foreground">{children}</div> : null}
    </div>
  );
}

/** Says what went wrong and, where the cause is known, what to do about it. */
export function ErrorNote({ error }: { error: unknown }) {
  const message = error instanceof Error ? error.message : "Something went wrong.";
  const advice =
    error instanceof ApiError && error.forbidden ? " Sign in with a key that has a higher role to do this." : "";
  return (
    <p role="alert" className="rounded-lg border border-destructive/40 bg-destructive/5 px-3 py-2 text-sm text-destructive">
      {message}
      {advice}
    </p>
  );
}
