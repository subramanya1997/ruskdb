import { EmptyState } from "@/components/shared/states";
import type { SearchHit } from "@/lib/api/types";

export function SearchHits({ hits }: { hits: SearchHit[] }) {
  if (hits.length === 0) {
    return <EmptyState title="No documents match">Try fewer words, or turn on typo tolerance.</EmptyState>;
  }
  return (
    <ol className="grid gap-3">
      {hits.map((hit) => (
        <li key={hit._id} className="rounded-lg border p-3">
          <p className="font-mono text-xs text-muted-foreground">
            {hit._id}
            {hit._score == null ? "" : ` · score ${hit._score.toFixed(3)}`}
          </p>
          <pre className="mt-2 overflow-x-auto whitespace-pre-wrap break-words font-mono text-xs leading-relaxed">
            {JSON.stringify(hit._source ?? {}, null, 2)}
          </pre>
        </li>
      ))}
    </ol>
  );
}
