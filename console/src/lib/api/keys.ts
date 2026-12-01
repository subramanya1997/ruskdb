import { request, segment } from "./client";
import type { ApiKeyRecord, KeyRole } from "./types";

export const listKeys = async () => (await request<{ keys: ApiKeyRecord[] }>("/_ruskdb/keys")).keys;

export const createKey = (name: string, role: KeyRole) =>
  request<{ key: string; record: ApiKeyRecord }>("/_ruskdb/keys", { method: "POST", body: { name, role } });

export const revokeKey = (id: string) => request<{ acknowledged: boolean }>(`/_ruskdb/keys/${segment(id)}`, { method: "DELETE" });
