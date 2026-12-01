"use client";

import { useState } from "react";

import { Field } from "@/components/shared/field";
import { NativeSelect } from "@/components/shared/native-select";
import { EmptyState, ErrorNote } from "@/components/shared/states";
import { Card, CardContent } from "@/components/ui/card";
import { Input } from "@/components/ui/input";
import { Skeleton } from "@/components/ui/skeleton";
import { IndexPicker } from "@/features/indexes/components/index-picker";
import { useIndex } from "@/features/indexes/hooks/use-indexes";
import { useSelectedIndex } from "@/features/indexes/hooks/use-selected-index";
import { useDebouncedValue } from "@/hooks/use-debounced-value";
import type { FieldType } from "@/lib/api/types";

import { useSearch, useSuggestions } from "../hooks/use-search";
import { SearchHits } from "./search-hits";
import { SearchStats } from "./search-stats";
import { SuggestionBar } from "./suggestion-bar";

const SEARCHABLE: FieldType[] = ["text", "keyword"];

export function SearchPlayground() {
  const [index, setIndex] = useSelectedIndex();
  const definition = useIndex(index);
  const [chosenField, setChosenField] = useState("");
  const [text, setText] = useState("");
  const [typoTolerance, setTypoTolerance] = useState(true);
  // Short enough to feel instant, long enough not to query on every keystroke.
  const query = useDebouncedValue(text, 80);

  const properties = definition.data?.mappings.properties ?? {};
  const fields = Object.keys(properties)
    .filter((name) => SEARCHABLE.includes(properties[name].type))
    .sort((a, b) => Number(properties[a].type !== "text") - Number(properties[b].type !== "text"));
  const field = fields.includes(chosenField) ? chosenField : (fields[0] ?? "");
  const fieldType = properties[field]?.type;

  const results = useSearch(index && field && fieldType ? { index, field, fieldType, text: query, typoTolerance } : null);
  const suggestions = useSuggestions(index, field, query);

  if (!index) return <EmptyState title="No indexes yet">Create an index and add documents to search them.</EmptyState>;

  return (
    <div className="grid gap-4">
      <Card>
        <CardContent className="grid gap-4">
          <div className="grid gap-4 sm:grid-cols-3">
            <Field label="Index" htmlFor="search-index">
              <IndexPicker id="search-index" value={index} onChange={setIndex} />
            </Field>
            <Field label="Field" htmlFor="search-field">
              <NativeSelect id="search-field" value={field} onChange={(e) => setChosenField(e.target.value)} disabled={fields.length === 0}>
                {fields.length === 0 ? <option value="">No text or keyword fields</option> : null}
                {fields.map((name) => (
                  <option key={name} value={name}>
                    {name} ({properties[name].type})
                  </option>
                ))}
              </NativeSelect>
            </Field>
            <Field label="Typo tolerance" htmlFor="search-typos">
              <NativeSelect id="search-typos" value={typoTolerance ? "on" : "off"} onChange={(e) => setTypoTolerance(e.target.value === "on")}>
                <option value="on">On</option>
                <option value="off">Off</option>
              </NativeSelect>
            </Field>
          </div>
          <Field label="Search" htmlFor="search-text">
            <Input
              id="search-text"
              value={text}
              onChange={(e) => setText(e.target.value)}
              placeholder="Start typing"
              autoComplete="off"
              spellCheck={false}
              className="h-10 text-base"
            />
          </Field>
          <SuggestionBar suggestions={text.trim() ? suggestions.data : undefined} onPick={setText} />
        </CardContent>
      </Card>
      <Card>
        <CardContent className="grid gap-4">
          {results.error ? (
            <ErrorNote error={results.error} />
          ) : results.data ? (
            <>
              <SearchStats response={results.data.response} roundTripMs={results.data.roundTripMs} />
              <SearchHits hits={results.data.response.hits.hits} />
            </>
          ) : (
            <Skeleton className="h-40" />
          )}
        </CardContent>
      </Card>
    </div>
  );
}
