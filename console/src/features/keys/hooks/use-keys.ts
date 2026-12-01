"use client";

import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";

import { createKey, listKeys, revokeKey } from "@/lib/api/keys";
import type { KeyRole } from "@/lib/api/types";
import { queryKeys } from "@/lib/query-keys";

export const useKeys = () => useQuery({ queryKey: queryKeys.keys, queryFn: listKeys });

export function useCreateKey() {
  const client = useQueryClient();
  return useMutation({
    mutationFn: ({ name, role }: { name: string; role: KeyRole }) => createKey(name, role),
    onSuccess: () => client.invalidateQueries({ queryKey: queryKeys.keys }),
  });
}

export function useRevokeKey() {
  const client = useQueryClient();
  return useMutation({ mutationFn: revokeKey, onSuccess: () => client.invalidateQueries({ queryKey: queryKeys.keys }) });
}
