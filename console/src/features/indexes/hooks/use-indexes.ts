"use client";

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import {
  type CreateIndexInput,
  createIndex,
  deleteIndex,
  getIndex,
  getIndexStats,
  listIndexes,
  mergeIndex,
} from "@/lib/api/indexes";
import { queryKeys } from "@/lib/query-keys";

export const useIndexes = () => useQuery({ queryKey: queryKeys.indexes, queryFn: listIndexes });

export const useIndex = (name: string) =>
  useQuery({ queryKey: queryKeys.index(name), queryFn: () => getIndex(name), enabled: name !== "" });

export const useIndexStats = (name: string) =>
  useQuery({ queryKey: queryKeys.indexStats(name), queryFn: () => getIndexStats(name), enabled: name !== "" });

function useInvalidateIndexes() {
  const client = useQueryClient();
  return () => client.invalidateQueries({ queryKey: queryKeys.indexes });
}

export function useCreateIndex() {
  const invalidate = useInvalidateIndexes();
  return useMutation({ mutationFn: (input: CreateIndexInput) => createIndex(input), onSuccess: invalidate });
}

export function useDeleteIndex() {
  const invalidate = useInvalidateIndexes();
  return useMutation({ mutationFn: deleteIndex, onSuccess: invalidate });
}

export function useMergeIndex() {
  const invalidate = useInvalidateIndexes();
  return useMutation({ mutationFn: mergeIndex, onSuccess: invalidate });
}
