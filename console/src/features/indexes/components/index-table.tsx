"use client";

import Link from "next/link";

import { EmptyState, ErrorNote } from "@/components/shared/states";
import { Skeleton } from "@/components/ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "@/components/ui/table";
import { formatBytes, formatCount } from "@/lib/format";

import { useIndexes } from "../hooks/use-indexes";

export function IndexTable() {
  const { data, error, isPending } = useIndexes();
  if (isPending) return <Skeleton className="h-28 w-full" />;
  if (error) return <ErrorNote error={error} />;
  if (data.length === 0) {
    return <EmptyState title="No indexes yet">Create one to start adding documents.</EmptyState>;
  }
  return (
    <div className="overflow-x-auto rounded-lg border">
      <Table>
        <TableHeader>
          <TableRow>
            <TableHead>Name</TableHead>
            <TableHead className="text-right">Documents</TableHead>
            <TableHead className="text-right">Size</TableHead>
            <TableHead className="text-right">Splits</TableHead>
          </TableRow>
        </TableHeader>
        <TableBody>
          {data.map((row) => (
            <TableRow key={row.index}>
              <TableCell>
                <Link
                  href={`/indexes/view/?name=${encodeURIComponent(row.index)}`}
                  className="font-mono font-medium underline-offset-4 hover:underline"
                >
                  {row.index}
                </Link>
                {row.error && <p className="text-sm text-destructive">{row.error}</p>}
              </TableCell>
              <TableCell className="text-right font-mono tabular-nums">{formatCount(row["docs.count"])}</TableCell>
              <TableCell className="text-right font-mono tabular-nums">{formatBytes(row["store.size"])}</TableCell>
              <TableCell className="text-right font-mono tabular-nums">{row.splits ?? "-"}</TableCell>
            </TableRow>
          ))}
        </TableBody>
      </Table>
    </div>
  );
}
