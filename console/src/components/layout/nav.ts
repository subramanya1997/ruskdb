import { Database, FilePlus2, KeyRound, LayoutDashboard, Search, type LucideIcon } from "lucide-react";

export interface NavItem {
  href: string;
  label: string;
  icon: LucideIcon;
}

export const NAV_ITEMS: NavItem[] = [
  { href: "/", label: "Overview", icon: LayoutDashboard },
  { href: "/indexes/", label: "Indexes", icon: Database },
  { href: "/search/", label: "Search", icon: Search },
  { href: "/documents/", label: "Add documents", icon: FilePlus2 },
  { href: "/keys/", label: "API keys", icon: KeyRound },
];
