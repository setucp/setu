import { SkeletonRows } from "@/components/ui/skeleton";
import { ErrorText } from "@/components/ErrorText";
import { createFileRoute, useNavigate } from "@tanstack/react-router";
import { SiteLimits } from "@/components/SiteLimits";
import { useSite } from "@/lib/api";
import { ApiError } from "@/lib/client";

export const Route = createFileRoute("/sites/$id/limits")({
  component: SiteLimitsTab,
});

function SiteLimitsTab() {
  const { id } = Route.useParams();
  const site = useSite(id);
  const navigate = useNavigate({ from: Route.fullPath });

  if (site.isPending) {
    return <SkeletonRows rows={3} />;
  }
  if (site.error instanceof ApiError) {
    return <ErrorText error={site.error} />;
  }
  if (site.data === undefined) {
    return <SkeletonRows rows={3} />;
  }
  return (
    <SiteLimits
      site={site.data}
      onSubmitted={(jobId) => void navigate({ to: "/jobs/$id", params: { id: jobId } })}
    />
  );
}
