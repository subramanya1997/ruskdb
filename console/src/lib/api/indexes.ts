import { request, segment } from "./client";
import type { BulkResponse, IndexDefinition, IndexStats, IndexSummary, Properties } from "./types";

const COLUMNS = "index,health,docs.count,store.size,splits,error";

export const listIndexes = () => request<IndexSummary[]>(`/_cat/indices?format=json&bytes=b&s=index&h=${COLUMNS}`);

export async function getIndex(name: string): Promise<IndexDefinition> {
  const body = await request<Record<string, IndexDefinition>>(`/${segment(name)}`);
  return body[name];
}

export async function getIndexStats(name: string): Promise<IndexStats> {
  const body = await request<{ _all: { primaries: IndexStats } }>(`/${segment(name)}/_stats/docs,store,segments`);
  return body._all.primaries;
}

export interface CreateIndexInput {
  name: string;
  properties: Properties;
  timestampField?: string;
}

export const createIndex = ({ name, properties, timestampField }: CreateIndexInput) =>
  request<{ acknowledged: boolean }>(`/${segment(name)}`, {
    method: "PUT",
    body: { mappings: { properties }, ...(timestampField ? { settings: { timestamp_field: timestampField } } : {}) },
  });

export const deleteIndex = (name: string) => request<{ acknowledged: boolean }>(`/${segment(name)}`, { method: "DELETE" });

export const mergeIndex = (name: string) =>
  request<{ merges: number; splits: number }>(`/${segment(name)}/_forcemerge`, { method: "POST" });

/** Indexes one JSON document per line. */
export function bulkIndex(name: string, lines: string[]) {
  const body = lines.map((line) => `{"index":{}}\n${line}`).join("\n") + "\n";
  return request<BulkResponse>(`/${segment(name)}/_bulk`, { method: "POST", body });
}
