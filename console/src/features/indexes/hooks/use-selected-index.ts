"use client";

import { usePathname, useRouter, useSearchParams } from "next/navigation";

import { useIndexes } from "./use-indexes";

/**
 * The index named in the URL (`?name=`), falling back to the first index.
 * Keeping it in the URL makes views linkable and survives a reload.
 */
export function useSelectedIndex(): [string, (name: string) => void] {
  const params = useSearchParams();
  const router = useRouter();
  const pathname = usePathname();
  const { data } = useIndexes();
  const selected = params.get("name") ?? data?.[0]?.index ?? "";
  const select = (name: string) => router.replace(`${pathname}?name=${encodeURIComponent(name)}`);
  return [selected, select];
}
