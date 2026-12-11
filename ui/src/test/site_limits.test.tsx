import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { PlanDialog } from "@/components/PlansTable";
import { SiteLimits, checkLimits } from "@/components/SiteLimits";
import type { SiteDetail } from "@/lib/client";
import { json, notFound, planFixture, renderWithClient, siteFixture, stubFetch } from "./helpers";

const me = { id: "op1", email: "owner@example.com", role: "owner", created_at: "2026-10-01T00:00:00Z" };
const limits = {
  plan_id: "plan1",
  memory_mb: 512,
  cpu_percent: 100,
  disk_mb: 5120,
  memory_override: null,
  cpu_override: null,
};
const detail = { ...siteFixture(), limits } as SiteDetail;
const room = { ...limits, room_mb: 2000, max_cpu_percent: 400, peak_memory_mb_24h: 300 };

describe("checkLimits", () => {
  it("blank follows the plan; numbers are bounded by room and cores", () => {
    expect(checkLimits("", "", room)).toEqual({ memory: null, cpu: null });
    expect(checkLimits(" 768 ", "150", room)).toEqual({ memory: 768, cpu: 150 });
    expect(checkLimits("1.5", "", room)).toMatchObject({ field: "memory" });
    expect(checkLimits("32", "", room)).toMatchObject({ field: "memory" });
    expect(checkLimits("2001", "", room)).toMatchObject({ field: "memory", error: /2000 MB/ });
    expect(checkLimits("", "abc", room)).toMatchObject({ field: "cpu" });
    expect(checkLimits("", "0", room)).toMatchObject({ field: "cpu" });
    expect(checkLimits("", "401", room)).toMatchObject({ field: "cpu", error: /400%/ });
  });
});

describe("site limits form", () => {
  it("warns below the 24 h peak and applies the change", async () => {
    const calls = stubFetch((url, method) => {
      if (url.endsWith("/api/v1/plans")) return json({ plans: [planFixture] });
      if (url.endsWith("/api/v1/auth/me")) return json(me);
      if (url.endsWith("/api/v1/sites/s1/limits") && method === "GET") return json(room);
      if (url.endsWith("/api/v1/sites/s1/limits") && method === "PUT") {
        return json({ limits: { ...limits, memory_mb: 256, memory_override: 256 }, job: { id: "job-l" } }, 202);
      }
      return notFound();
    });
    const onSubmitted = vi.fn();
    const user = userEvent.setup();
    renderWithClient(<SiteLimits site={detail} onSubmitted={onSubmitted} />);
    await user.click(await screen.findByRole("button", { name: /change limits/i }));
    const form = await screen.findByRole("form", { name: /change limits/i });
    const memory = within(form).getByLabelText(/override memory/i);
    await user.type(memory, "256");
    expect(await within(form).findByText(/below the site's peak of 300 MB/)).toBeInTheDocument();
    expect(within(form).getByText("256 MB")).toBeInTheDocument();
    await user.clear(memory);
    await user.type(memory, "5000");
    expect(within(form).getByRole("button", { name: /apply limits/i })).toBeDisabled();
    await user.clear(memory);
    await user.type(memory, "256");
    await user.click(within(form).getByRole("button", { name: /apply limits/i }));
    await waitFor(() => expect(onSubmitted).toHaveBeenCalledWith("job-l"));
    const put = calls.find((c) => c.method === "PUT");
    expect(put?.body).toEqual({ plan_id: "plan1", memory_mb: 256, cpu_percent: null });
  }, 20000);

  it("plan dialog names the sites that follow the plan", async () => {
    stubFetch((url) => {
      if (url.endsWith("/api/v1/sites")) {
        return json({ sites: [siteFixture(), siteFixture({ id: "s2", plan_id: "other" })] });
      }
      return notFound();
    });
    renderWithClient(<PlanDialog plan={planFixture} open onClose={() => {}} />);
    expect(await screen.findByText(/1 site follows this plan/)).toBeInTheDocument();
  });
});
