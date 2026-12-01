"use client";

import { keepPreviousData, useQuery } from "@tanstack/react-query";

import { type SearchInput, search, suggest } from "@/lib/api/search";
import { queryKeys } from "@/lib/query-keys";

/** Runs the search, keeping the previous results on screen while typing. */
export function useSearch(input: SearchInput | null) {
  return useQuery({
    queryKey: queryKeys.search(input),
    queryFn: async ({ signal }) => {
      const started = performance.now();
      const response = await search(input as SearchInput, signal);
      return { response, roundTripMs: performance.now() - started };
    },
    enabled: input !== null,
    placeholderData: keepPreviousData,
    staleTime: 0,
  });
}

export function useSuggestions(index: string, field: string, text: string) {
  return useQuery({
    queryKey: queryKeys.suggest(index, field, text),
    queryFn: ({ signal }) => suggest(index, field, text, signal),
    enabled: index !== "" && field !== "" && text.trim() !== "",
    placeholderData: keepPreviousData,
  });
}
