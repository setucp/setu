import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import {
  api,
  type Alias,
  type BasicAuthPutBody,
  type CreateSitePayload,
  type EnvPutBody,
  type Operator,
  type PlanInput,
  type SiteLimitsInput,
} from "./client";

export function useMe() {
  return useQuery({
    queryKey: ["me"],
    queryFn: () => api.me(),
    retry: false,
    staleTime: 60_000,
  });
}

export function useLogin() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ email, password }: { email: string; password: string }) =>
      api.login(email, password),
    onSuccess: (operator: Operator) => {
      queryClient.setQueryData(["me"], operator);
    },
  });
}

export function useLogout() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.logout(),
    onSuccess: () => {
      queryClient.setQueryData(["me"], null);
      void queryClient.invalidateQueries();
    },
  });
}

export function useSites() {
  return useQuery({ queryKey: ["sites"], queryFn: () => api.listSites(), retry: 0 });
}

export function useSite(id: string) {
  return useQuery({ queryKey: ["sites", id], queryFn: () => api.getSite(id) });
}

export function useServers() {
  return useQuery({ queryKey: ["servers"], queryFn: () => api.listServers(), retry: 0 });
}

export function useApps() {
  return useQuery({ queryKey: ["apps"], queryFn: () => api.listApps() });
}

export function useVersionPrompts(appId: string, version: string | null) {
  return useQuery({
    queryKey: ["apps", appId, "versions", version, "prompts"],
    queryFn: () => api.versionPrompts(appId, version ?? ""),
    enabled: version !== null && version !== "",
  });
}

export function useAppVersions(appId: string | null) {
  return useQuery({
    queryKey: ["apps", appId, "versions"],
    queryFn: () => api.appVersions(appId ?? ""),
    enabled: appId !== null && appId !== "",
  });
}

export function useCheckApp(appId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.checkApp(appId),
    onSettled: () => {
      void queryClient.invalidateQueries({ queryKey: ["apps"] });
    },
  });
}

export function useClearAppSource(appId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.clearAppSource(appId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["apps"] });
    },
  });
}

export function usePlans() {
  return useQuery({ queryKey: ["plans"], queryFn: () => api.listPlans(), retry: 0 });
}

/** Whether a job is still queued or running. */
export function jobIsOpen(status: string): boolean {
  return status === "queued" || status === "running";
}

export function useJob(id: string) {
  return useQuery({
    queryKey: ["jobs", id],
    queryFn: () => api.getJob(id),
    // Keep polling while the job is live; stop once it finishes.
    refetchInterval: (query) => {
      const data = query.state.data;
      return data !== undefined && jobIsOpen(data.status) ? 1000 : false;
    },
  });
}

export function useCreateSite() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (payload: CreateSitePayload) => api.createSite(payload),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites"] });
    },
  });
}

export function useServer(id: string) {
  return useQuery({ queryKey: ["servers", id], queryFn: () => api.getServer(id) });
}

export function useCreateServer() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (name: string) => api.createServer(name),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["servers"] });
    },
  });
}

export function usePanelBackup() {
  return useQuery({ queryKey: ["panel", "backup"], queryFn: () => api.panelBackup() });
}

export function useRotateServerToken(id: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.rotateServerToken(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["servers"] });
    },
  });
}

export function useCordonServer(id: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (cordoned: boolean) => api.cordonServer(id, cordoned),
    onSuccess: (server) => {
      queryClient.setQueryData(["servers", id], server);
      void queryClient.invalidateQueries({ queryKey: ["servers"] });
    },
  });
}

export function useDeleteServer() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => api.deleteServer(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["servers"] });
    },
  });
}

export function useValidateManifest() {
  return useMutation({
    mutationFn: (toml: string) => api.validateManifest(toml),
  });
}

export function usePublishApp() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (payload: { toml?: string; url?: string }) => api.publishApp(payload),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["apps"] });
    },
  });
}

export function useCreatePlan() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: PlanInput) => api.createPlan(input),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["plans"] });
    },
  });
}

export function useUpdatePlan() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ id, input }: { id: string; input: PlanInput }) => api.updatePlan(id, input),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["plans"] });
    },
  });
}

export function useJobs() {
  return useQuery({
    queryKey: ["jobs"],
    queryFn: () => api.listJobs(),
    refetchInterval: 5000,
  });
}

export function useSiteEnv(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "env"],
    queryFn: () => api.getSiteEnv(siteId),
  });
}

export function usePutSiteEnv(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (body: EnvPutBody) => api.putSiteEnv(siteId, body),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId, "env"] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useBasicAuth(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "basic-auth"],
    queryFn: () => api.getBasicAuth(siteId),
    // Poll while the route job runs, so the tab turns to applied or failed.
    refetchInterval: (query) => (query.state.data?.route.status === "applying" ? 1000 : false),
  });
}

/** `PUT` with a body sets or replaces the credentials; `null` removes them. */
export function useSetBasicAuth(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (body: BasicAuthPutBody | null) =>
      body === null ? api.deleteBasicAuth(siteId) : api.putBasicAuth(siteId, body),
    onSuccess: (res) => {
      queryClient.setQueryData(["sites", siteId, "basic-auth"], {
        basic_auth: res.basic_auth ?? null,
        route: res.route,
      });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

/**
 * The DNS pre-check for a domain on a server. Disabled until both are known
 * (pass `null`); a result stays fresh for 30 s, and "Check again" refetches.
 */
export function useDomainCheck(domain: string | null, serverId: string | null) {
  return useQuery({
    queryKey: ["domain-check", domain, serverId],
    queryFn: () => api.domainCheck(domain ?? "", serverId ?? ""),
    enabled: domain !== null && serverId !== null,
    staleTime: 30_000,
  });
}

export function useAliases(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "aliases"],
    queryFn: () => api.getAliases(siteId),
  });
}

/** Replaces the alias list; the caller follows the returned route job. */
export function useSetAliases(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (aliases: Alias[]) => api.putAliases(siteId, aliases),
    onSuccess: (res) => {
      queryClient.setQueryData(["sites", siteId, "aliases"], res.aliases);
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useNoindex(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "noindex"],
    queryFn: () => api.getNoindex(siteId),
  });
}

/** Turns noindex on or off; the caller follows the returned route job. */
export function useSetNoindex(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (enabled: boolean) => api.putNoindex(siteId, enabled),
    onSuccess: (res) => {
      queryClient.setQueryData(["sites", siteId, "noindex"], res.enabled);
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useSiteLimits(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "limits"],
    queryFn: () => api.getSiteLimits(siteId),
  });
}

/** Changes a site's plan or overrides; the caller follows the returned job. */
export function useSetSiteLimits(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (input: SiteLimitsInput) => api.putSiteLimits(siteId, input),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

/** How often a certificate not yet valid after a retry is read again. */
export const CERTIFICATE_FOLLOW_MS = 5000;

/**
 * The site's certificate. `followUntil` (epoch ms) keeps reading it every
 * few seconds until it is valid: after a retry's route job ends,
 * Caddy issues the certificate on its own time.
 */
export function useCertificate(siteId: string, followUntil: number | null = null) {
  return useQuery({
    queryKey: ["sites", siteId, "certificate"],
    queryFn: () => api.getCertificate(siteId),
    // Each read asks the agent; a minute old is fresh enough for a page view.
    staleTime: 60_000,
    refetchInterval: (query) =>
      followUntil !== null &&
      Date.now() < followUntil &&
      query.state.data !== undefined &&
      query.state.data.state !== "valid"
        ? CERTIFICATE_FOLLOW_MS
        : false,
  });
}

/** Queues the route job that makes Caddy retry; the caller follows the job. */
export function useRetryCertificate(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.retryCertificate(siteId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useBackups(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "backups"],
    queryFn: () => api.listBackups(siteId),
  });
}

export function useTakeBackup(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.takeBackup(siteId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId, "backups"] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useRestoreBackup(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (backupId: string) => api.restoreBackup(siteId, backupId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useSiteReset(siteId: string) {
  return useQuery({
    queryKey: ["sites", siteId, "reset"],
    queryFn: () => api.getReset(siteId),
  });
}

export function useSetSiteReset(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (body: { backup_id: string; every_minutes: number }) => api.putReset(siteId, body),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId, "reset"] });
    },
  });
}

export function useClearSiteReset(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.deleteReset(siteId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId, "reset"] });
    },
  });
}

export function useDeleteBackup(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (backupId: string) => api.deleteBackup(siteId, backupId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId, "backups"] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

/** Not cached: the plaintext lives only in the dialog that asked for it. */
export function useRevealEnv(siteId: string) {
  return useMutation({
    mutationFn: ({ name, password }: { name: string; password: string }) =>
      api.revealEnv(siteId, name, password),
  });
}

export function useSiteAction(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (action: "start" | "stop" | "restart" | "retry") => api.siteAction(siteId, action),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId] });
      void queryClient.invalidateQueries({ queryKey: ["sites"] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useUpdateSite(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ version, prompts }: { version: string; prompts: Record<string, string> }) =>
      api.updateSite(siteId, version, prompts),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites", siteId] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useDeleteSite(siteId: string) {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: () => api.deleteSite(siteId),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["sites"] });
      void queryClient.invalidateQueries({ queryKey: ["jobs"] });
    },
  });
}

export function useOperators() {
  return useQuery({ queryKey: ["operators"], queryFn: () => api.listOperators() });
}

export function useCreateOperator() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: ({ email, password, role }: { email: string; password: string; role: string }) =>
      api.createOperator(email, password, role),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["operators"] });
    },
  });
}

export function useDeleteOperator() {
  const queryClient = useQueryClient();
  return useMutation({
    mutationFn: (id: string) => api.deleteOperator(id),
    onSuccess: () => {
      void queryClient.invalidateQueries({ queryKey: ["operators"] });
    },
  });
}

export function useSetOperatorPassword() {
  return useMutation({
    mutationFn: ({
      id,
      password,
      currentPassword,
    }: {
      id: string;
      password: string;
      currentPassword?: string;
    }) => api.setOperatorPassword(id, password, currentPassword),
  });
}

export function useSetupStatus() {
  return useQuery({ queryKey: ["setup"], queryFn: () => api.setupStatus() });
}

export function useAudit() {
  return useQuery({ queryKey: ["audit"], queryFn: () => api.listAudit() });
}

/** Control-plane liveness (`GET /healthz`), polled for the top-bar pill. */
export function useHealth() {
  return useQuery({
    queryKey: ["healthz"],
    queryFn: async (): Promise<{ status: string }> => {
      const response = await fetch("/healthz", { credentials: "same-origin" });
      if (!response.ok) throw new Error(`healthz ${response.status}`);
      return (await response.json()) as { status: string };
    },
    refetchInterval: 30_000,
    retry: false,
  });
}
