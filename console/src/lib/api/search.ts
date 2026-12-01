import { request, segment } from "./client";
import type { FieldType, SearchResponse, SuggestResponse } from "./types";

export interface SearchInput {
  index: string;
  field: string;
  fieldType: FieldType;
  text: string;
  typoTolerance: boolean;
  size?: number;
}

/** Builds the query for search-as-you-type on one field. */
export function buildQuery({ field, fieldType, text, typoTolerance }: Omit<SearchInput, "index" | "size">) {
  if (!text.trim()) return { match_all: {} };
  if (fieldType !== "text") return { match: { [field]: text } };
  // The last word is still being typed, so it matches as a prefix.
  return {
    match_bool_prefix: {
      [field]: { query: text, operator: "and", ...(typoTolerance ? { fuzziness: "AUTO" } : {}) },
    },
  };
}

export const search = (input: SearchInput, signal?: AbortSignal) =>
  request<SearchResponse>(`/${segment(input.index)}/_search`, {
    method: "POST",
    body: { query: buildQuery(input), size: input.size ?? 10 },
    signal,
  });

export const runRawSearch = (index: string, body: unknown) =>
  request<SearchResponse>(`/${segment(index)}/_search`, { method: "POST", body });

export const suggest = (index: string, field: string, text: string, signal?: AbortSignal) =>
  request<SuggestResponse>(`/${segment(index)}/_suggest`, { method: "POST", body: { field, text, size: 6 }, signal });
