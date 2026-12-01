"use client";

import { useSyncExternalStore } from "react";

import { keyStore } from "./key-store";

/** The current API key ("" when none), re-rendering when it changes. */
export function useApiKey(): string {
  return useSyncExternalStore(keyStore.subscribe, keyStore.get, () => "");
}
