"use client";

import Link from "next/link";
import { useRouter } from "next/navigation";
import { useState } from "react";
import { toast } from "sonner";

import { PageHeader } from "@/components/layout/page-header";
import { ConfirmDialog } from "@/components/shared/confirm-dialog";
import { Stat } from "@/components/shared/stat";
import { EmptyState, ErrorNote } from "@/components/shared/states";
import { Badge } from "@/components/ui/badge";
import { Button, buttonVariants } from "@/components/ui/button";
import { Card, CardContent, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { formatBytes, formatCount } from "@/lib/format";

import { fieldTypeLabel } from "../field-types";
import { useDeleteIndex, useIndex, useIndexStats, useMergeIndex } from "../hooks/use-indexes";

export function IndexDetail({ name }: { name: string }) {
  const router = useRouter();
  const definition = useIndex(name);
  const stats = useIndexStats(name);
  const remove = useDeleteIndex();
  const merge = useMergeIndex();
  const [confirming, setConfirming] = useState(false);

  if (!name) return <EmptyState title="No index selected">Pick one from the Indexes page.</EmptyState>;
  if (definition.error) return <ErrorNote error={definition.error} />;

  const properties = Object.entries(definition.data?.mappings.properties ?? {});
  const timestampField = definition.data?.settings.index.timestamp_field;
  const query = `?name=${encodeURIComponent(name)}`;

  return (
    <>
      <PageHeader
        title={name}
        description="Fields, size and maintenance for this index."
        actions={
          <>
            <Link href={`/search/${query}`} className={buttonVariants({ variant: "outline" })}>
              Search
            </Link>
            <Link href={`/documents/${query}`} className={buttonVariants({ variant: "outline" })}>
              Add documents
            </Link>
          </>
        }
      />
      <div className="grid gap-4 sm:grid-cols-3">
        {stats.data ? (
          <>
            <Stat label="Documents" value={formatCount(stats.data.docs.count)} />
            <Stat label="Size in storage" value={formatBytes(stats.data.store.size_in_bytes)} />
            <Stat label="Splits" value={formatCount(stats.data.segments.count)} detail="Fewer is faster to search" />
          </>
        ) : (
          [0, 1, 2].map((i) => <Skeleton key={i} className="h-24" />)
        )}
      </div>

      <Card className="mt-6">
        <CardHeader>
          <CardTitle>Fields</CardTitle>
        </CardHeader>
        <CardContent>
          {definition.isPending ? (
            <Skeleton className="h-24" />
          ) : properties.length === 0 ? (
            <EmptyState title="This index has no fields" />
          ) : (
            <Table>
              <TableHeader>
                <TableRow>
                  <TableHead>Name</TableHead>
                  <TableHead>Type</TableHead>
                </TableRow>
              </TableHeader>
              <TableBody>
                {properties.map(([field, mapping]) => (
                  <TableRow key={field}>
                    <TableCell className="font-mono">
                      {field}
                      {field === timestampField ? (
                        <Badge variant="secondary" className="ml-2">
                          timestamp
                        </Badge>
                      ) : null}
                    </TableCell>
                    <TableCell>{fieldTypeLabel(mapping.type)}</TableCell>
                  </TableRow>
                ))}
              </TableBody>
            </Table>
          )}
        </CardContent>
      </Card>

      <Card className="mt-6">
        <CardHeader>
          <CardTitle>Maintenance</CardTitle>
        </CardHeader>
        <CardContent className="grid gap-4">
          <div className="flex flex-wrap items-center justify-between gap-3">
            <p className="text-sm text-muted-foreground">Merge small splits now instead of waiting for background compaction.</p>
            <Button
              variant="outline"
              disabled={merge.isPending}
              onClick={() =>
                merge.mutate(name, {
                  onSuccess: (result) => toast.success(result.merges ? `Merged into ${result.splits} splits` : "Nothing to merge"),
                  onError: (error) => toast.error(error.message),
                })
              }
            >
              {merge.isPending ? "Merging" : "Merge splits"}
            </Button>
          </div>
          <div className="flex flex-wrap items-center justify-between gap-3 border-t pt-4">
            <p className="text-sm text-muted-foreground">Delete this index and every document in it.</p>
            <Button variant="destructive" onClick={() => setConfirming(true)}>
              Delete index
            </Button>
          </div>
        </CardContent>
      </Card>

      <ConfirmDialog
        open={confirming}
        onOpenChange={setConfirming}
        title={`Delete ${name}?`}
        description="All documents in this index are removed from storage. This cannot be undone."
        confirmLabel="Delete index"
        pending={remove.isPending}
        onConfirm={() =>
          remove.mutate(name, {
            onSuccess: () => {
              toast.success(`Index ${name} deleted`);
              router.push("/indexes/");
            },
            onError: (error) => toast.error(error.message),
          })
        }
      />
    </>
  );
}
