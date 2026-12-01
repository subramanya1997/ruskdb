"use client";

import { useMutation, useQueryClient } from "@tanstack/react-query";
import { useState } from "react";

import { Field } from "@/components/shared/field";
import { EmptyState, ErrorNote } from "@/components/shared/states";
import { Button } from "@/components/ui/button";
import { Card, CardContent } from "@/components/ui/card";
import { Textarea } from "@/components/ui/textarea";
import { IndexPicker } from "@/features/indexes/components/index-picker";
import { useSelectedIndex } from "@/features/indexes/hooks/use-selected-index";
import { bulkIndex } from "@/lib/api/indexes";
import { formatCount, formatMs } from "@/lib/format";
import { queryKeys } from "@/lib/query-keys";

import { parseDocuments } from "../parse-documents";

const SAMPLE = `{"title": "Wireless noise cancelling headphones", "category": "audio"}
{"title": "Mechanical keyboard with brown switches", "category": "computing"}`;

interface Outcome {
  indexed: number;
  rejected: number;
  firstError?: string;
  elapsedMs: number;
}

export function DocumentForm() {
  const [index, setIndex] = useSelectedIndex();
  const [input, setInput] = useState(SAMPLE);
  const [parseError, setParseError] = useState<string>();
  const client = useQueryClient();

  const send = useMutation({
    mutationFn: async (lines: string[]): Promise<Outcome> => {
      const started = performance.now();
      const response = await bulkIndex(index, lines);
      const failed = response.items.filter((item) => item.index.error);
      return {
        indexed: response.items.length - failed.length,
        rejected: failed.length,
        firstError: failed[0]?.index.error?.reason,
        elapsedMs: performance.now() - started,
      };
    },
    onSuccess: () => client.invalidateQueries({ queryKey: queryKeys.indexes }),
  });

  const submit = () => {
    const parsed = parseDocuments(input);
    setParseError(parsed.error);
    if (!parsed.error) send.mutate(parsed.lines);
  };

  if (!index) return <EmptyState title="No indexes yet">Create an index first, then add documents to it.</EmptyState>;

  return (
    <Card>
      <CardContent className="grid gap-4">
        <div className="sm:max-w-xs">
          <Field label="Index" htmlFor="doc-index">
            <IndexPicker id="doc-index" value={index} onChange={setIndex} />
          </Field>
        </div>
        <Field label="Documents" htmlFor="doc-input" hint="One JSON object per line, or a JSON array. Fields not in the index are stored but not searchable.">
          <Textarea
            id="doc-input"
            value={input}
            onChange={(e) => setInput(e.target.value)}
            spellCheck={false}
            className="min-h-64 font-mono text-xs"
          />
        </Field>
        <div className="flex flex-wrap items-center gap-3">
          <Button onClick={submit} disabled={send.isPending}>
            {send.isPending ? "Indexing" : "Index documents"}
          </Button>
          {send.data && !send.isPending ? (
            <p className="text-sm" role="status">
              {formatCount(send.data.indexed)} indexed and searchable in {formatMs(send.data.elapsedMs)}
              {send.data.rejected ? `, ${formatCount(send.data.rejected)} rejected` : ""}.
            </p>
          ) : null}
        </div>
        {parseError ? <ErrorNote error={new Error(parseError)} /> : null}
        {send.error ? <ErrorNote error={send.error} /> : null}
        {send.data?.firstError ? <ErrorNote error={new Error(`First rejected document: ${send.data.firstError}`)} /> : null}
        <p className="text-xs text-muted-foreground">
          From code, send the same documents to <code className="font-mono">POST /{index}/_bulk</code> with an{" "}
          <code className="font-mono">Authorization: Bearer</code> header and a key that has the write role.
        </p>
      </CardContent>
    </Card>
  );
}
