import type { Metadata } from "next";
import { Suspense } from "react";

import { PageHeader } from "@/components/layout/page-header";
import { Skeleton } from "@/components/ui/skeleton";
import { SearchPlayground } from "@/features/search/components/search-playground";

export const metadata: Metadata = { title: "Search" };

export default function SearchPage() {
  return (
    <>
      <PageHeader title="Search" description="Search as you type, with suggestions and spelling corrections." />
      <Suspense fallback={<Skeleton className="h-40" />}>
        <SearchPlayground />
      </Suspense>
    </>
  );
}
