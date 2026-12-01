import { Button } from "@/components/ui/button";
import type { SuggestResponse } from "@/lib/api/types";
import { formatCount } from "@/lib/format";

interface SuggestionBarProps {
  suggestions: SuggestResponse | undefined;
  onPick: (text: string) => void;
}

/** Completions for the word being typed, and a correction if it looks misspelt. */
export function SuggestionBar({ suggestions, onPick }: SuggestionBarProps) {
  if (!suggestions) return null;
  const { completions, correction } = suggestions;
  if (completions.length === 0 && !correction) return null;
  return (
    <div className="grid gap-2">
      {completions.length > 0 ? (
        <div className="flex flex-wrap gap-1.5" aria-label="Suggestions">
          {completions.map((completion) => (
            <Button key={completion.text} variant="outline" size="sm" className="font-mono" onClick={() => onPick(`${completion.text} `)}>
              {completion.text}
              <span className="text-muted-foreground">{formatCount(completion.doc_count)}</span>
            </Button>
          ))}
        </div>
      ) : null}
      {correction ? (
        <p className="text-sm">
          Did you mean{" "}
          <button type="button" className="font-medium text-primary underline underline-offset-4" onClick={() => onPick(correction.text)}>
            {correction.text}
          </button>
          ?
        </p>
      ) : null}
    </div>
  );
}
