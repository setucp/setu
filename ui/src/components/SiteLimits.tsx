import * as React from "react";
import { SlidersHorizontal } from "lucide-react";
import { toast } from "sonner";
import { useMe, usePlans, useSetSiteLimits, useSiteLimits } from "@/lib/api";
import { ApiError, type Plan, type SiteDetail, type SiteLimitsDetail } from "@/lib/client";
import { formatBytes, formatSeconds } from "@/lib/format";
import { ErrorText } from "./ErrorText";
import { RelativeTime } from "./RelativeTime";
import { Alert } from "./ui/alert";
import { Badge } from "./ui/badge";
import { Button } from "./ui/button";
import { Card, CardContent, CardDescription, CardHeader, CardTitle } from "./ui/card";
import { Field } from "./ui/field";
import { Input } from "./ui/input";
import { Progress } from "./ui/progress";
import { Select } from "./ui/select";
import { SkeletonRows } from "./ui/skeleton";
import { Table, TableBody, TableCell, TableHead, TableHeader, TableRow } from "./ui/table";

const MB = 1024 * 1024;

/** The smallest memory override the API accepts, in MB. */
export const MIN_MEMORY_MB = 64;

/** Whether a plan may run `appId` (an empty list allows every app). */
function allows(plan: Plan, appId: string) {
  return plan.allowed_app_ids.length === 0 || plan.allowed_app_ids.includes(appId);
}

/** A whole number from a form field, or `null` when blank. */
function parseOverride(text: string): number | null | "invalid" {
  const t = text.trim();
  if (t === "") return null;
  if (!/^\d+$/.test(t)) return "invalid";
  return Number.parseInt(t, 10);
}

/**
 * What the change form would submit, or the first field error. Memory
 * MIN_MEMORY_MB..=the server's room, CPU 1..=100 per core.
 */
export function checkLimits(
  memory: string,
  cpu: string,
  detail: Pick<SiteLimitsDetail, "room_mb" | "max_cpu_percent">,
): { memory: number | null; cpu: number | null } | { field: "memory" | "cpu"; error: string } {
  const m = parseOverride(memory);
  if (m === "invalid") return { field: "memory", error: "A whole number of MB, or blank for the plan's." };
  if (m !== null && (m < MIN_MEMORY_MB || m > detail.room_mb)) {
    return {
      field: "memory",
      error: `Between ${MIN_MEMORY_MB} and ${detail.room_mb} MB (the room on this site's server).`,
    };
  }
  const c = parseOverride(cpu);
  if (c === "invalid") return { field: "cpu", error: "A whole percentage, or blank for the plan's." };
  if (c !== null && (c < 1 || c > detail.max_cpu_percent)) {
    return { field: "cpu", error: `Between 1 and ${detail.max_cpu_percent}% (100 per core).` };
  }
  return { memory: m, cpu: c };
}

/**
 * The site's limits (its plan's values with the site's own overrides on
 * top) next to its usage from the latest metrics sample, with a bar per
 * resource. CPU is limited as a share of one core and reported as
 * cumulative CPU seconds, so it gets no bar. Operators can move the site
 * to another plan or override memory and CPU: a limits job applies them
 * to the running service without a restart (reported via `onSubmitted`).
 */
export function SiteLimits({
  site,
  onSubmitted,
}: {
  site: SiteDetail;
  onSubmitted?: (jobId: string) => void;
}) {
  const plans = usePlans();
  const me = useMe();
  const [editing, setEditing] = React.useState(false);

  if (plans.isPending) return <SkeletonRows rows={3} label="Loading limits…" />;
  if (plans.error instanceof ApiError) return <ErrorText error={plans.error} />;
  const plan = (plans.data ?? []).find((p) => p.id === site.plan_id);
  const limits = site.limits;
  const m = site.metrics ?? null;
  const canEdit = me.data !== undefined && me.data.role !== "viewer";

  function bar(used: number | null | undefined, limitMb: number, label: string) {
    if (used === null || used === undefined || limitMb <= 0) {
      return <span className="text-xs text-muted-foreground">—</span>;
    }
    const pct = Math.round((used / (limitMb * MB)) * 100);
    return (
      <span className="flex items-center gap-3">
        <Progress value={used / MB} max={limitMb} label={`${label} usage`} className="w-full min-w-24" />
        <span className="w-10 shrink-0 text-right text-xs tabular-nums text-muted-foreground">
          {pct}%
        </span>
      </span>
    );
  }
  const own = (
    <Badge variant="outline" className="ml-2">
      site override
    </Badge>
  );

  return (
    <div className="flex flex-col gap-4">
      <Card>
        <CardHeader className="pb-4">
          <CardTitle className="flex flex-wrap items-center justify-between gap-2">
            <span>
              Plan <span className="font-semibold text-link">{plan?.name ?? site.plan_id}</span>
            </span>
            {canEdit && !editing ? (
              <Button type="button" variant="outline" size="sm" onClick={() => setEditing(true)}>
                <SlidersHorizontal aria-hidden="true" />
                Change limits
              </Button>
            ) : null}
          </CardTitle>
          <CardDescription>
            {m === null ? (
              "No usage sample yet — the agent reports one every minute while the site runs."
            ) : (
              <>
                Usage sampled <RelativeTime iso={m.at} />; CPU time is cumulative.
              </>
            )}
          </CardDescription>
        </CardHeader>
        <div className="px-5 pb-5 sm:px-6 sm:pb-6">
          <Table aria-label="Limits">
            <TableHeader>
              <TableRow className="hover:bg-transparent">
                <TableHead>Resource</TableHead>
                <TableHead>Limit</TableHead>
                <TableHead>Current</TableHead>
                <TableHead className="w-2/5 max-sm:hidden">Usage</TableHead>
              </TableRow>
            </TableHeader>
            <TableBody>
              <TableRow>
                <TableCell className="font-medium">Memory</TableCell>
                <TableCell className="tabular-nums">
                  {limits.memory_mb} MB{limits.memory_override != null ? own : null}
                </TableCell>
                <TableCell className="tabular-nums">{m === null ? "—" : formatBytes(m.memory_bytes)}</TableCell>
                <TableCell className="max-sm:hidden">{bar(m?.memory_bytes, limits.memory_mb, "Memory")}</TableCell>
              </TableRow>
              <TableRow>
                <TableCell className="font-medium">CPU</TableCell>
                <TableCell>
                  {limits.cpu_percent}% of one core{limits.cpu_override != null ? own : null}
                </TableCell>
                <TableCell className="tabular-nums">{m === null ? "—" : formatSeconds(m.cpu_seconds)}</TableCell>
                <TableCell className="text-xs text-muted-foreground max-sm:hidden">
                  Cumulative time, not a share
                </TableCell>
              </TableRow>
              <TableRow>
                <TableCell className="font-medium">Disk</TableCell>
                <TableCell className="tabular-nums">{limits.disk_mb} MB</TableCell>
                <TableCell className="tabular-nums">{m === null ? "—" : formatBytes(m.disk_bytes)}</TableCell>
                <TableCell className="max-sm:hidden">{bar(m?.disk_bytes, limits.disk_mb, "Disk")}</TableCell>
              </TableRow>
            </TableBody>
          </Table>
        </div>
      </Card>
      {editing ? (
        <ChangeLimits
          site={site}
          plans={(plans.data ?? []).filter((p) => allows(p, site.app_id))}
          onDone={(jobId) => {
            setEditing(false);
            onSubmitted?.(jobId);
          }}
          onCancel={() => setEditing(false)}
        />
      ) : null}
    </div>
  );
}

/** The change form: plan, optional overrides, the result and warnings. */
function ChangeLimits({
  site,
  plans,
  onDone,
  onCancel,
}: {
  site: SiteDetail;
  plans: Plan[];
  onDone: (jobId: string) => void;
  onCancel: () => void;
}) {
  const detail = useSiteLimits(site.id);
  const set = useSetSiteLimits(site.id);
  const [planId, setPlanId] = React.useState(site.plan_id);
  const [memory, setMemory] = React.useState(
    site.limits.memory_override != null ? String(site.limits.memory_override) : "",
  );
  const [cpu, setCpu] = React.useState(
    site.limits.cpu_override != null ? String(site.limits.cpu_override) : "",
  );

  if (detail.isError) return <ErrorText error={detail.error} />;
  if (detail.data === undefined) return <SkeletonRows rows={3} label="Loading server room…" />;
  const d = detail.data;
  const plan = plans.find((p) => p.id === planId);
  const checked = checkLimits(memory, cpu, d);
  const fieldError = "field" in checked ? checked : null;
  const newMemory = "field" in checked ? null : (checked.memory ?? plan?.limits.memory_mb ?? null);
  const newCpu = "field" in checked ? null : (checked.cpu ?? plan?.limits.cpu_percent ?? null);
  const peak = d.peak_memory_mb_24h ?? null;
  const belowPeak = newMemory !== null && peak !== null && newMemory < peak;
  const settled = site.status === "running" || site.status === "stopped";

  return (
    <Card>
      <CardHeader>
        <CardTitle>Change limits</CardTitle>
        <CardDescription>
          The new limits apply to the running service at once, without a restart. Up to {d.room_mb} MB
          of memory is free for this site on its server.
        </CardDescription>
      </CardHeader>
      <CardContent>
        <form
          aria-label="Change limits"
          className="flex flex-col gap-4"
          onSubmit={(e) => {
            e.preventDefault();
            if ("field" in checked) return;
            set.mutate(
              { plan_id: planId, memory_mb: checked.memory, cpu_percent: checked.cpu },
              {
                onSuccess: (res) => {
                  toast.success(`Applying ${res.limits.memory_mb} MB, ${res.limits.cpu_percent}% CPU`);
                  onDone(res.job.id);
                },
                onError: (err) => {
                  toast.error(err instanceof ApiError ? err.message : "Change failed");
                },
              },
            );
          }}
        >
          <Field label="Plan">
            <Select value={planId} onChange={(e) => setPlanId(e.target.value)}>
              {plans.map((p) => (
                <option key={p.id} value={p.id}>
                  {p.name} — {p.limits.memory_mb ?? "?"} MB, {p.limits.cpu_percent ?? "?"}% CPU
                </option>
              ))}
            </Select>
          </Field>
          <div className="grid grid-cols-1 gap-4 sm:grid-cols-2">
            <Field
              label="Override memory (MB)"
              optional
              hint="Blank follows the plan."
              error={fieldError?.field === "memory" ? fieldError.error : undefined}
            >
              <Input inputMode="numeric" value={memory} onChange={(e) => setMemory(e.target.value)} />
            </Field>
            <Field
              label="Override CPU (%)"
              optional
              hint="100 = one core; blank follows the plan."
              error={fieldError?.field === "cpu" ? fieldError.error : undefined}
            >
              <Input inputMode="numeric" value={cpu} onChange={(e) => setCpu(e.target.value)} />
            </Field>
          </div>
          {newMemory !== null && newCpu !== null ? (
            <p className="text-sm" aria-live="polite">
              The site will run with <strong>{newMemory} MB</strong> and <strong>{newCpu}% CPU</strong>.
            </p>
          ) : null}
          {belowPeak ? (
            <Alert variant="warning">
              {newMemory} MB is below the site's peak of {peak} MB in the last 24 hours: the kernel may
              kill it, and it restarts with the new limit.
            </Alert>
          ) : null}
          {!settled ? (
            <Alert variant="warning">
              The site is {site.status}; its limits can change once it is running or stopped.
            </Alert>
          ) : null}
          {set.error instanceof ApiError ? <ErrorText error={set.error} /> : null}
          <div className="flex gap-2">
            <Button type="submit" loading={set.isPending} disabled={fieldError !== null || !settled}>
              Apply limits
            </Button>
            <Button type="button" variant="outline" onClick={onCancel}>
              Cancel
            </Button>
          </div>
        </form>
      </CardContent>
    </Card>
  );
}
