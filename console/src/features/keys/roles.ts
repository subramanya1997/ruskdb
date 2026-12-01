import type { KeyRole } from "@/lib/api/types";

export const ROLES: { value: KeyRole; label: string; can: string }[] = [
  { value: "read", label: "Read", can: "Search, count and suggest. Safe to use from a website or app." },
  { value: "write", label: "Write", can: "Everything Read can do, plus adding documents." },
  { value: "admin", label: "Admin", can: "Everything, including creating and deleting indexes and keys." },
];
