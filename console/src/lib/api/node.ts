import { request } from "./client";
import type { NodeInfo, StorageStats } from "./types";

export const getNodeInfo = () => request<NodeInfo>("/");

export const getStorageStats = async () => (await request<{ storage: StorageStats }>("/_ruskdb/stats")).storage;
