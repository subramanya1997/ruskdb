"use client";

import { useQuery } from "@tanstack/react-query";
import Link from "next/link";
import { usePathname } from "next/navigation";
import type { ReactNode } from "react";

import { Button } from "@/components/ui/button";
import { ApiError } from "@/lib/api/client";
import { getNodeInfo } from "@/lib/api/node";
import { listIndexes } from "@/lib/api/indexes";
import { keyStore } from "@/lib/auth/key-store";
import { useApiKey } from "@/lib/auth/use-api-key";
import { queryKeys } from "@/lib/query-keys";
import { cn } from "@/lib/utils";

import { NAV_ITEMS } from "./nav";
import { SignIn } from "./sign-in";

function isActive(pathname: string, href: string) {
  const path = pathname.endsWith("/") ? pathname : `${pathname}/`;
  return href === "/" ? path === "/" : path.startsWith(href);
}

export function AppShell({ children }: { children: ReactNode }) {
  const pathname = usePathname();
  const apiKey = useApiKey();
  const node = useQuery({ queryKey: queryKeys.node, queryFn: getNodeInfo });
  const authRequired = node.data?.auth_required ?? false;
  // A cheap authenticated call tells us whether the stored key still works.
  const probe = useQuery({
    queryKey: [...queryKeys.indexes, "probe", apiKey],
    queryFn: listIndexes,
    enabled: authRequired && apiKey !== "",
  });
  const rejected = probe.error instanceof ApiError && probe.error.unauthorized;
  const signedOut = authRequired && (apiKey === "" || rejected);

  return (
    <div className="flex min-h-dvh flex-col">
      <header className="sticky top-0 z-10 border-b bg-background/90 backdrop-blur">
        <div className="mx-auto flex max-w-6xl flex-wrap items-center gap-x-6 gap-y-2 px-4 py-3">
          <Link href="/" className="font-mono text-base font-semibold tracking-tight">
            rusk<span className="text-primary">db</span>
          </Link>
          {signedOut ? null : (
            <nav aria-label="Main" className="flex flex-wrap gap-1">
              {NAV_ITEMS.map(({ href, label, icon: Icon }) => (
                <Link
                  key={href}
                  href={href}
                  aria-current={isActive(pathname, href) ? "page" : undefined}
                  className={cn(
                    "flex items-center gap-1.5 rounded-md px-2.5 py-1.5 text-sm text-muted-foreground hover:text-foreground",
                    isActive(pathname, href) && "bg-muted font-medium text-foreground",
                  )}
                >
                  <Icon className="size-4" aria-hidden />
                  {label}
                </Link>
              ))}
            </nav>
          )}
          <div className="ml-auto flex items-center gap-3 text-xs text-muted-foreground">
            {node.data ? <span className="font-mono">v{node.data.version.number}</span> : null}
            {node.isError ? <span className="text-destructive">Node unreachable</span> : null}
            {authRequired && !signedOut ? (
              <Button variant="ghost" size="sm" onClick={() => keyStore.clear()}>
                Sign out
              </Button>
            ) : null}
          </div>
        </div>
      </header>
      {signedOut ? (
        <SignIn rejected={rejected} />
      ) : (
        <main className="mx-auto w-full max-w-6xl flex-1 px-4 py-8">{children}</main>
      )}
    </div>
  );
}
