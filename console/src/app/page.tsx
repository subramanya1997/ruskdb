import { PageHeader } from "@/components/layout/page-header";
import { Overview } from "@/features/overview/components/overview";

export default function OverviewPage() {
  return (
    <>
      <PageHeader title="Overview" description="What this node holds and how hard it is working object storage." />
      <Overview />
    </>
  );
}
