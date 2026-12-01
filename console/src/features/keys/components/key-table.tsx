"use client";

import { useState } from "react";
import { toast } from "sonner";

import { ConfirmDialog } from "@/components/shared/confirm-dialog";
import { EmptyState, ErrorNote } from "@/components/shared/states";
import { Badge } from "@/components/ui/badge";
import { Button } from "@/components/ui/button";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import type { ApiKeyRecord } from "@/lib/api/types";
import { formatDate } from "@/lib/format";

import { useKeys, useRevokeKey } from "../hooks/use-keys";

export function KeyTable() {
  const { data, error, isPending } = useKeys();
  const revoke = useRevokeKey();
  const [target, setTarget] = useState<ApiKeyRecord | null>(null);

  if (isPending) return <Skeleton className="h-28 w-full" />;
  if (error) return <ErrorNote error={error} />;
  if (data.length === 0) {
    return <EmptyState title="No keys yet">Create a read key for searching, or a write key for indexing.</EmptyState>;
  }
  return (
    <>
      <div className="overflow-x-auto rounded-lg border">
        <Table>
          <TableHeader>
            <TableRow>
              <TableHead>Name</TableHead>
              <TableHead>Role</TableHead>
              <TableHead>Created</TableHead>
              <TableHead>Id</TableHead>
              <TableHead />
            </TableRow>
          </TableHeader>
          <TableBody>
            {data.map((key) => (
              <TableRow key={key.id}>
                <TableCell className="font-medium">{key.name}</TableCell>
                <TableCell>
                  <Badge variant={key.role === "admin" ? "default" : "secondary"}>{key.role}</Badge>
                </TableCell>
                <TableCell>{formatDate(key.created_at_ms)}</TableCell>
                <TableCell className="font-mono text-xs text-muted-foreground">{key.id}</TableCell>
                <TableCell className="text-right">
                  <Button variant="outline" size="sm" onClick={() => setTarget(key)}>
                    Revoke
                  </Button>
                </TableCell>
              </TableRow>
            ))}
          </TableBody>
        </Table>
      </div>
      <ConfirmDialog
        open={target !== null}
        onOpenChange={(open) => !open && setTarget(null)}
        title={`Revoke ${target?.name ?? "key"}?`}
        description="Anything using this key stops working within about 30 seconds. This cannot be undone."
        confirmLabel="Revoke key"
        pending={revoke.isPending}
        onConfirm={() =>
          target &&
          revoke.mutate(target.id, {
            onSuccess: () => {
              toast.success(`Key ${target.name} revoked`);
              setTarget(null);
            },
            onError: (cause) => toast.error(cause.message),
          })
        }
      />
    </>
  );
}
