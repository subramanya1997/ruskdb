/**
 * The API key in use, kept in this browser's local storage. A tiny external
 * store so React components and the API client read the same value.
 */
const STORAGE_KEY = "ruskdb.key";
const listeners = new Set<() => void>();
let cached: string | null = null;
let loaded = false;

function load(): string {
  if (!loaded && typeof window !== "undefined") {
    try {
      cached = window.localStorage.getItem(STORAGE_KEY);
    } catch {
      // Storage can be unavailable (private windows); the key then lives in memory.
    }
    loaded = true;
  }
  return cached ?? "";
}

export const keyStore = {
  get: load,
  set(key: string) {
    cached = key.trim() || null;
    loaded = true;
    try {
      if (cached) window.localStorage.setItem(STORAGE_KEY, cached);
      else window.localStorage.removeItem(STORAGE_KEY);
    } catch {
      // See above.
    }
    listeners.forEach((notify) => notify());
  },
  clear() {
    keyStore.set("");
  },
  subscribe(listener: () => void) {
    listeners.add(listener);
    return () => listeners.delete(listener);
  },
};
