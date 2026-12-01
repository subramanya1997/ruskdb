import type { SearchResponse } from "@/lib/api/types";
import { formatCount, formatMs } from "@/lib/format";

/** How long the search took and what it cost, the numbers to watch. */
export function SearchStats({ response, roundTripMs }: { response: SearchResponse; roundTripMs: number }) {
  const details = [
    `${formatMs(roundTripMs)} round trip`,
    `${formatCount(response.hits.total.value)}${response.hits.total.relation === "gte" ? "+" : ""} hits`,
    response._ruskdb ? `${response._ruskdb.splits.splits_searched} of ${response._ruskdb.splits.splits_total} splits read` : null,
    response._ruskdb ? `${response._ruskdb.storage.gets} storage requests` : null,
  ].filter(Boolean);
  return (
    <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
      <span className="font-mono text-2xl font-semibold tabular-nums text-primary">{response.took} ms</span>
      <span className="text-xs text-muted-foreground">in the engine</span>
      <span className="font-mono text-xs text-muted-foreground">{details.join(" · ")}</span>
    </div>
  );
}
