"use client";

import { useSearchParams } from "next/navigation";
import { Suspense } from "react";

import { Skeleton } from "@/components/ui/skeleton";
import { IndexDetail } from "@/features/indexes/components/index-detail";

function View() {
  const name = useSearchParams().get("name") ?? "";
  return <IndexDetail name={name} />;
}

export default function IndexViewPage() {
  return (
    <Suspense fallback={<Skeleton className="h-40" />}>
      <View />
    </Suspense>
  );
}
