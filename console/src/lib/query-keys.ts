/** One place for cache keys, so invalidation cannot drift from fetching. */
export const queryKeys = {
  node: ["node"] as const,
  storage: ["storage"] as const,
  indexes: ["indexes"] as const,
  index: (name: string) => ["indexes", name] as const,
  indexStats: (name: string) => ["indexes", name, "stats"] as const,
  keys: ["keys"] as const,
  search: (input: unknown) => ["search", input] as const,
  suggest: (index: string, field: string, text: string) => ["suggest", index, field, text] as const,
};
