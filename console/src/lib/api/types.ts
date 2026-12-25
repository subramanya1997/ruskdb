/** Shapes of the RuskDB REST API that the console uses. */

export type FieldType = "text" | "keyword" | "long" | "double" | "boolean" | "date";

export interface FieldMapping {
  type: FieldType;
}

export type Properties = Record<string, FieldMapping>;

export interface NodeInfo {
  name: string;
  auth_required: boolean;
  version: { number: string };
}

/** Counts are missing, and there is an error, if the index is damaged. */
export interface IndexSummary {
  index: string;
  health: "green" | "yellow" | "red";
  "docs.count": string | null;
  "store.size": string | null;
  splits: string | null;
  error: string | null;
}

export interface IndexDefinition {
  mappings: { properties: Properties };
  settings: { index: { timestamp_field?: string } };
}

export interface IndexStats {
  docs: { count: number };
  store: { size_in_bytes: number };
  segments: { count: number };
}

export interface StorageStats {
  gets: number;
  get_bytes: number;
  puts: number;
  put_bytes: number;
  lists: number;
  deletes: number;
  cache_hit_blocks: number;
  cache_miss_blocks: number;
}

export interface SearchHit {
  _id: string;
  _score: number | null;
  _source?: Record<string, unknown>;
  sort?: unknown[];
}

export interface SearchResponse {
  took: number;
  /** `relation` is "gte" when counting stopped early (10,000 by default). */
  hits: { total: { value: number; relation?: "eq" | "gte" }; hits: SearchHit[] };
  aggregations?: Record<string, unknown>;
  _ruskdb?: {
    splits: { splits_total: number; splits_searched: number; splits_pruned: number; splits_opened: number };
    storage: { gets: number; get_bytes: number };
  };
}

export interface Completion {
  text: string;
  doc_count: number;
}

export interface SuggestResponse {
  took_ms: number;
  completions: Completion[];
  correction: { text: string; changes: [string, string][] } | null;
}

export type KeyRole = "read" | "write" | "admin";

export interface ApiKeyRecord {
  id: string;
  name: string;
  role: KeyRole;
  created_at_ms: number;
}

export interface BulkItem {
  index: { _id: string; status: number; error?: { type: string; reason: string } };
}

export interface BulkResponse {
  took: number;
  errors: boolean;
  items: BulkItem[];
}
