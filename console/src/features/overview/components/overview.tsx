"use client";

import { useQuery } from "@tanstack/react-query";

import { Stat } from "@/components/shared/stat";
import { ErrorNote } from "@/components/shared/states";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "@/components/ui/card";
import { Skeleton } from "@/components/ui/skeleton";
import { IndexTable } from "@/features/indexes/components/index-table";
import { useIndexes } from "@/features/indexes/hooks/use-indexes";
import { getStorageStats } from "@/lib/api/node";
import { formatBytes, formatCount } from "@/lib/format";
import { queryKeys } from "@/lib/query-keys";

export function Overview() {
  const indexes = useIndexes();
  const storage = useQuery({ queryKey: queryKeys.storage, queryFn: getStorageStats, refetchInterval: 5_000 });

  const rows = indexes.data ?? [];
  const documents = rows.reduce((sum, row) => sum + Number(row["docs.count"]), 0);
  const bytes = rows.reduce((sum, row) => sum + Number(row["store.size"]), 0);
  const s = storage.data;
  const reads = s ? s.cache_hit_blocks + s.cache_miss_blocks : 0;

  return (
    <div className="grid gap-6">
      <div className="grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
        {indexes.isPending ? (
          [0, 1, 2, 3].map((i) => <Skeleton key={i} className="h-24" />)
        ) : (
          <>
            <Stat label="Indexes" value={formatCount(rows.length)} />
            <Stat label="Documents" value={formatCount(documents)} />
            <Stat label="Size in storage" value={formatBytes(bytes)} />
            <Stat
              label="Reads served from cache"
              value={s && reads > 0 ? `${((s.cache_hit_blocks / reads) * 100).toFixed(1)}%` : "-"}
              detail="Higher means fewer trips to object storage"
            />
          </>
        )}
      </div>
      <Card>
        <CardHeader>
          <CardTitle>Indexes</CardTitle>
        </CardHeader>
        <CardContent>
          <IndexTable />
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>Object storage requests</CardTitle>
          <CardDescription>Since this node started. Requests are what object storage bills for.</CardDescription>
        </CardHeader>
        <CardContent>
          {storage.error ? (
            <ErrorNote error={storage.error} />
          ) : s ? (
            <dl className="grid grid-cols-2 gap-x-6 gap-y-3 sm:grid-cols-4">
              {[
                ["Reads (GET)", formatCount(s.gets)],
                ["Data read", formatBytes(s.get_bytes)],
                ["Writes (PUT)", formatCount(s.puts)],
                ["Data written", formatBytes(s.put_bytes)],
                ["Listings", formatCount(s.lists)],
                ["Deletes", formatCount(s.deletes)],
              ].map(([label, value]) => (
                <div key={label}>
                  <dt className="text-xs text-muted-foreground">{label}</dt>
                  <dd className="font-mono text-sm tabular-nums">{value}</dd>
                </div>
              ))}
            </dl>
          ) : (
            <Skeleton className="h-16" />
          )}
        </CardContent>
      </Card>
    </div>
  );
}
