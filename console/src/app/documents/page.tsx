import type { Metadata } from "next";
import { Suspense } from "react";

import { PageHeader } from "@/components/layout/page-header";
import { Skeleton } from "@/components/ui/skeleton";
import { DocumentForm } from "@/features/documents/components/document-form";

export const metadata: Metadata = { title: "Add documents" };

export default function DocumentsPage() {
  return (
    <>
      <PageHeader title="Add documents" description="Paste documents to index them. They are searchable as soon as this returns." />
      <Suspense fallback={<Skeleton className="h-40" />}>
        <DocumentForm />
      </Suspense>
    </>
  );
}
