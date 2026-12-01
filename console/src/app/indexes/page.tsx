import type { Metadata } from "next";

import { PageHeader } from "@/components/layout/page-header";
import { CreateIndexDialog } from "@/features/indexes/components/create-index-dialog";
import { IndexTable } from "@/features/indexes/components/index-table";

export const metadata: Metadata = { title: "Indexes" };

export default function IndexesPage() {
  return (
    <>
      <PageHeader title="Indexes" description="Each index holds documents with the same fields." actions={<CreateIndexDialog />} />
      <IndexTable />
    </>
  );
}
