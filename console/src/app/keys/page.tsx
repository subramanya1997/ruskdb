import type { Metadata } from "next";

import { PageHeader } from "@/components/layout/page-header";
import { CreateKeyForm } from "@/features/keys/components/create-key-form";
import { KeyTable } from "@/features/keys/components/key-table";

export const metadata: Metadata = { title: "API keys" };

export default function KeysPage() {
  return (
    <>
      <PageHeader title="API keys" description="Give each app its own key with the least access it needs." />
      <div className="grid gap-6">
        <CreateKeyForm />
        <KeyTable />
      </div>
    </>
  );
}
