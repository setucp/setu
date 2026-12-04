import type { components } from "./api-types";

export type Operator = components["schemas"]["OperatorOut"];
export type Site = components["schemas"]["SiteOut"];
export type SiteDetail = components["schemas"]["SiteDetailOut"];
export type SiteListItem = components["schemas"]["SiteListItemOut"];
export type SiteMetric = components["schemas"]["SiteMetricOut"];
export type Prompt = components["schemas"]["PromptOut"];
export type RevealOut = components["schemas"]["RevealOut"];
export type Server = components["schemas"]["ServerOut"];
export type RotateTokenResponse = components["schemas"]["RotateTokenResponse"];
export type SelfBackup = components["schemas"]["SelfBackupOut"];
export type AppInfo = components["schemas"]["AppOut"];
export type AppCheckOut = components["schemas"]["CheckOut"];
export type AppVersion = components["schemas"]["AppVersionOut"];
export type Job = components["schemas"]["JobOut"];
export type AuditEntry = components["schemas"]["AuditEntryOut"];
export type EnvEntry = components["schemas"]["EnvEntryOut"];
export type EnvPutBody = components["schemas"]["EnvPutRequest"];
export type BasicAuth = components["schemas"]["BasicAuthOut"];
export type BasicAuthPutBody = components["schemas"]["BasicAuthPutRequest"];
export type BasicAuthJobResponse = components["schemas"]["BasicAuthJobResponse"];
export type BasicAuthState = components["schemas"]["BasicAuthGetOut"];
export type BasicAuthRoute = components["schemas"]["BasicAuthRoute"];
export type ResetGetOut = components["schemas"]["ResetGetOut"];
export type Backup = components["schemas"]["BackupOut"];
export type ManifestError = components["schemas"]["ManifestErrorOut"];
export type ValidateResponse = components["schemas"]["ValidateResponse"];
export type CreateServerResponse = components["schemas"]["CreateServerResponse"];
export type Certificate = components["schemas"]["CertificateOut"];
export type Alias = components["schemas"]["AliasItem"];
export type AliasMode = components["schemas"]["AliasMode"];
export type AliasesSet = components["schemas"]["AliasesSetResponse"];
export type NoindexSet = components["schemas"]["NoindexSetResponse"];
export type SiteLimitsDetail = components["schemas"]["LimitsDetailOut"];
export type SiteLimitsSet = components["schemas"]["LimitsPutResponse"];

/** `PUT /sites/{id}/limits`: the plan, and overrides (`null` follows it). */
export interface SiteLimitsInput {
  plan_id: string;
  memory_mb: number | null;
  cpu_percent: number | null;
}
export type CertState = components["schemas"]["CertState"];
export type SystemLogs = components["schemas"]["SystemLogsOut"];
export type SystemUnit = components["schemas"]["SystemUnit"];
export type SiteJobResponse = components["schemas"]["SiteJobResponse"];
export type SetupStatus = components["schemas"]["SetupStatusOut"];
export type LocalServerResponse = components["schemas"]["LocalServerResponse"];
export type DomainCheck = components["schemas"]["DomainCheckOut"];
export type DomainFinding = components["schemas"]["Finding"];
export type FindingLevel = components["schemas"]["Level"];

export interface PlanLimits {
  memory_mb?: number;
  cpu_percent?: number;
  disk_mb?: number;
}

/** `PlanOut` with its opaque `limits`/`allowed_app_ids` JSON narrowed. */
export type Plan = Omit<components["schemas"]["PlanOut"], "limits" | "allowed_app_ids"> & {
  limits: PlanLimits;
  allowed_app_ids: string[];
};

export type CreateSiteResponse = components["schemas"]["CreateSiteResponse"];

export interface CreateSitePayload {
  name: string;
  app_id: string;
  version: string;
  plan_id: string;
  domain: string;
  owner_email: string;
  prompts: Record<string, string>;
  server_id?: string;
}

export interface PlanInput {
  name: string;
  limits: { memory_mb: number; cpu_percent: number; disk_mb: number };
  allowed_app_ids: string[];
}

interface ErrorEnvelope {
  error?: { code?: string; message?: string };
}

export class ApiError extends Error {
  readonly status: number;
  readonly code: string;

  constructor(status: number, code: string, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
    this.code = code;
  }
}

function toApiError(status: number, text: string): ApiError {
  try {
    const parsed = JSON.parse(text) as ErrorEnvelope | null;
    const err = parsed?.error;
    if (err !== null && typeof err === "object" && typeof err?.message === "string") {
      return new ApiError(status, typeof err.code === "string" ? err.code : "unknown", err.message);
    }
  } catch {
    // Not JSON: fall through to the status-based message.
  }
  return new ApiError(status, "unknown", `request failed with ${status}`);
}

/** A list load that has not answered after this long fails, so the page can offer a retry. */
const LIST_TIMEOUT_MS = 15_000;

async function request<T>(path: string, init?: RequestInit): Promise<T> {
  let response: Response;
  try {
    response = await fetch(path, {
      credentials: "same-origin",
      headers: init?.body === undefined ? undefined : { "content-type": "application/json" },
      ...init,
    });
  } catch (e) {
    if (e instanceof DOMException && e.name === "TimeoutError") {
      throw new Error("The panel did not answer in time.");
    }
    throw e;
  }
  if (!response.ok) {
    throw toApiError(response.status, await response.text());
  }
  if (response.status === 204) {
    return undefined as T;
  }
  return (await response.json()) as T;
}

function unwrap<T>(value: Record<string, T>, key: string): T {
  const out = value[key];
  if (out === undefined) throw new Error(`missing ${key} in response`);
  return out;
}

/** Typed surface over the generated schema. Every body is plain JSON. */
export const api = {
  login(email: string, password: string): Promise<Operator> {
    return request("/api/v1/auth/login", {
      method: "POST",
      body: JSON.stringify({ email, password }),
    });
  },

  logout(): Promise<void> {
    return request("/api/v1/auth/logout", { method: "POST" });
  },

  me(): Promise<Operator> {
    return request("/api/v1/auth/me");
  },

  async listSites(): Promise<SiteListItem[]> {
    const body = await request<{ sites: SiteListItem[] }>("/api/v1/sites", {
      signal: AbortSignal.timeout(LIST_TIMEOUT_MS),
    });
    return body.sites;
  },

  getSite(id: string): Promise<SiteDetail> {
    return request(`/api/v1/sites/${encodeURIComponent(id)}`);
  },

  createSite(payload: CreateSitePayload): Promise<CreateSiteResponse> {
    const { server_id, ...rest } = payload;
    return request("/api/v1/sites", {
      method: "POST",
      body: JSON.stringify(
        server_id === undefined || server_id === "" ? rest : { ...rest, server_id },
      ),
    });
  },

  async listServers(): Promise<Server[]> {
    const body = await request<{ servers: Server[] }>("/api/v1/servers", {
      signal: AbortSignal.timeout(LIST_TIMEOUT_MS),
    });
    return body.servers;
  },

  async listApps(): Promise<AppInfo[]> {
    const body = await request<{ apps: AppInfo[] }>("/api/v1/apps");
    return body.apps;
  },

  /** Fetch the app's followed manifest URL now; publishes a new version. */
  checkApp(appId: string): Promise<AppCheckOut> {
    return request(`/api/v1/apps/${encodeURIComponent(appId)}/check`, { method: "POST" });
  },

  /** Stop following the app's manifest URL. */
  clearAppSource(appId: string): Promise<void> {
    return request(`/api/v1/apps/${encodeURIComponent(appId)}/source`, { method: "DELETE" });
  },

  /** The `prompt` rules of one version: name, label, secret. Never a value. */
  async versionPrompts(appId: string, version: string): Promise<Prompt[]> {
    const body = await request<{ prompts: Prompt[] }>(
      `/api/v1/apps/${encodeURIComponent(appId)}/versions/${encodeURIComponent(version)}/prompts`,
    );
    return body.prompts;
  },

  async appVersions(appId: string): Promise<AppVersion[]> {
    const body = await request<{ versions: AppVersion[] }>(
      `/api/v1/apps/${encodeURIComponent(appId)}/versions`,
    );
    return body.versions;
  },

  async listPlans(): Promise<Plan[]> {
    const body = await request<{ plans: Plan[] }>("/api/v1/plans", {
      signal: AbortSignal.timeout(LIST_TIMEOUT_MS),
    });
    return unwrap(body, "plans").map((p) => ({
      ...p,
      limits: (p.limits ?? {}) as PlanLimits,
      allowed_app_ids: (p.allowed_app_ids ?? []) as string[],
    }));
  },

  getJob(id: string): Promise<Job> {
    return request(`/api/v1/jobs/${encodeURIComponent(id)}`);
  },

  async listJobs(): Promise<Job[]> {
    const body = await request<{ jobs: Job[] }>("/api/v1/jobs?limit=200");
    return body.jobs;
  },

  getServer(id: string): Promise<Server> {
    return request(`/api/v1/servers/${encodeURIComponent(id)}`);
  },

  /**
   * One page of a host service's journal (`caddy` or `agent`). Pass the
   * previous page's `cursor` to read only what came after it.
   */
  serverLogs(id: string, unit: SystemUnit, cursor: string | null): Promise<SystemLogs> {
    const q = new URLSearchParams({ unit });
    if (cursor !== null) q.set("cursor", cursor);
    return request(`/api/v1/servers/${encodeURIComponent(id)}/logs?${q.toString()}`);
  },

  createServer(name: string): Promise<CreateServerResponse> {
    return request("/api/v1/servers", {
      method: "POST",
      body: JSON.stringify({ name }),
    });
  },

  /** The control plane's own nightly database backup (viewer and above). */
  panelBackup(): Promise<SelfBackup> {
    return request("/api/v1/panel/backup");
  },

  /** Owner only: a new single-use join token (1 h) for a joined server. */
  rotateServerToken(id: string): Promise<RotateTokenResponse> {
    return request(`/api/v1/servers/${encodeURIComponent(id)}/rotate-token`, { method: "POST" });
  },

  cordonServer(id: string, cordoned: boolean): Promise<Server> {
    return request(`/api/v1/servers/${encodeURIComponent(id)}/cordon`, {
      method: "POST",
      body: JSON.stringify({ cordoned }),
    });
  },

  deleteServer(id: string): Promise<void> {
    return request(`/api/v1/servers/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
  },

  validateManifest(toml: string): Promise<ValidateResponse> {
    return request("/api/v1/apps/validate", {
      method: "POST",
      body: JSON.stringify({ toml }),
    });
  },

  publishApp(payload: { toml?: string; url?: string }): Promise<unknown> {
    return request("/api/v1/apps", {
      method: "POST",
      body: JSON.stringify(payload),
    });
  },

  createPlan(input: PlanInput): Promise<Plan> {
    return request("/api/v1/plans", {
      method: "POST",
      body: JSON.stringify(input),
    });
  },

  /** The plan, and how many following sites had their limits re-applied. */
  updatePlan(id: string, input: PlanInput): Promise<Plan & { sites_updated: number }> {
    return request(`/api/v1/plans/${encodeURIComponent(id)}`, {
      method: "PUT",
      body: JSON.stringify(input),
    });
  },

  async getSiteEnv(id: string): Promise<EnvEntry[]> {
    const body = await request<{ env: EnvEntry[] }>(`/api/v1/sites/${encodeURIComponent(id)}/env`);
    return body.env;
  },

  /**
   * Change manifest `value`/`prompt` variables (`env`), add or replace
   * extra variables (`extra`), or delete extras (`remove`).
   */
  putSiteEnv(id: string, body: EnvPutBody): Promise<SiteJobResponse> {
    return request(`/api/v1/sites/${encodeURIComponent(id)}/env`, {
      method: "PUT",
      body: JSON.stringify(body),
    });
  },

  /** Plaintext of one env value; the caller's password re-authenticates. */
  revealEnv(siteId: string, name: string, password: string): Promise<RevealOut> {
    return request(
      `/api/v1/sites/${encodeURIComponent(siteId)}/env/${encodeURIComponent(name)}/reveal`,
      { method: "POST", body: JSON.stringify({ password }) },
    );
  },

  /**
   * The site's stored basic-auth setting (`basic_auth: null` when it is set
   * to be open) and whether its route has it yet (`route.status`).
   */
  async getBasicAuth(siteId: string): Promise<BasicAuthState> {
    const body = await request<BasicAuthState>(
      `/api/v1/sites/${encodeURIComponent(siteId)}/basic-auth`,
    );
    return { basic_auth: body.basic_auth ?? null, route: body.route };
  },

  /** Set or replace the site's basic auth; a route job starts. */
  putBasicAuth(siteId: string, body: BasicAuthPutBody): Promise<BasicAuthJobResponse> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/basic-auth`, {
      method: "PUT",
      body: JSON.stringify(body),
    });
  },

  /** Remove the site's basic auth; a route job starts. */
  deleteBasicAuth(siteId: string): Promise<BasicAuthJobResponse> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/basic-auth`, {
      method: "DELETE",
    });
  },

  /**
   * DNS pre-check before a site is created: does `domain` resolve, point at
   * the server, sit behind a proxy, allow Let's Encrypt (CAA)? Reads DNS only.
   */
  domainCheck(domain: string, serverId: string): Promise<DomainCheck> {
    const q = new URLSearchParams({ domain, server_id: serverId });
    return request(`/api/v1/domain-check?${q.toString()}`);
  },

  /** The site's extra hostnames, each redirecting to its domain or served as well. */
  async getAliases(siteId: string): Promise<Alias[]> {
    const body = await request<{ aliases: Alias[] }>(
      `/api/v1/sites/${encodeURIComponent(siteId)}/aliases`,
    );
    return body.aliases;
  },

  /** Replace the whole alias list; a route job starts. */
  putAliases(siteId: string, aliases: Alias[]): Promise<AliasesSet> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/aliases`, {
      method: "PUT",
      body: JSON.stringify({ aliases }),
    });
  },

  /** The site's limits, its server's room and its 24 h memory peak. */
  getSiteLimits(siteId: string): Promise<SiteLimitsDetail> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/limits`);
  },

  /** Change the site's plan or overrides; a limits job starts. */
  putSiteLimits(siteId: string, input: SiteLimitsInput): Promise<SiteLimitsSet> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/limits`, {
      method: "PUT",
      body: JSON.stringify(input),
    });
  },

  /** Whether the site's route asks search engines to stay away. */
  async getNoindex(siteId: string): Promise<boolean> {
    const body = await request<{ enabled: boolean }>(
      `/api/v1/sites/${encodeURIComponent(siteId)}/noindex`,
    );
    return body.enabled;
  },

  /** Turn noindex on or off; a route job starts. */
  putNoindex(siteId: string, enabled: boolean): Promise<NoindexSet> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/noindex`, {
      method: "PUT",
      body: JSON.stringify({ enabled }),
    });
  },

  /** The certificate Caddy serves for the site's domain, read by the agent now. */
  getCertificate(siteId: string): Promise<Certificate> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/certificate`);
  },

  /** Make Caddy try to get the site's certificate now; a route job starts. */
  retryCertificate(siteId: string): Promise<Job> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/certificate/retry`, {
      method: "POST",
    });
  },

  async listBackups(siteId: string): Promise<Backup[]> {
    const body = await request<{ backups: Backup[] }>(
      `/api/v1/sites/${encodeURIComponent(siteId)}/backups`,
    );
    return body.backups;
  },

  takeBackup(siteId: string): Promise<{ job: Job }> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/backups`, {
      method: "POST",
    });
  },

  /** The site's scheduled reset, or `null`. */
  getReset(siteId: string): Promise<ResetGetOut> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/reset`);
  },

  /** Restore `backup_id` every `every_minutes`; the first is one interval away. */
  putReset(
    siteId: string,
    body: { backup_id: string; every_minutes: number },
  ): Promise<ResetGetOut> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/reset`, {
      method: "PUT",
      body: JSON.stringify(body),
    });
  },

  deleteReset(siteId: string): Promise<void> {
    return request(`/api/v1/sites/${encodeURIComponent(siteId)}/reset`, { method: "DELETE" });
  },

  restoreBackup(siteId: string, backupId: string): Promise<{ job: Job }> {
    return request(
      `/api/v1/sites/${encodeURIComponent(siteId)}/backups/${encodeURIComponent(backupId)}/restore`,
      { method: "POST" },
    );
  },

  deleteBackup(siteId: string, backupId: string): Promise<{ job: Job }> {
    return request(
      `/api/v1/sites/${encodeURIComponent(siteId)}/backups/${encodeURIComponent(backupId)}`,
      { method: "DELETE" },
    );
  },

  siteAction(id: string, action: "start" | "stop" | "restart" | "retry"): Promise<SiteJobResponse> {
    return request(`/api/v1/sites/${encodeURIComponent(id)}/${action}`, {
      method: "POST",
    });
  },

  updateSite(
    id: string,
    version: string,
    prompts: Record<string, string>,
  ): Promise<SiteJobResponse> {
    return request(`/api/v1/sites/${encodeURIComponent(id)}/update`, {
      method: "POST",
      body: JSON.stringify({ version, prompts }),
    });
  },

  deleteSite(id: string): Promise<{ job: Job }> {
    return request(`/api/v1/sites/${encodeURIComponent(id)}`, {
      method: "DELETE",
    });
  },

  async listOperators(): Promise<Operator[]> {
    const body = await request<{ operators: Operator[] }>("/api/v1/operators");
    return body.operators;
  },

  createOperator(email: string, password: string, role: string): Promise<Operator> {
    return request("/api/v1/operators", {
      method: "POST",
      body: JSON.stringify({ email, password, role }),
    });
  },

  /** Owner only. Refused for yourself and the last owner (409). */
  deleteOperator(id: string): Promise<void> {
    return request(`/api/v1/operators/${encodeURIComponent(id)}`, { method: "DELETE" });
  },

  /** Own password needs `current_password`; the owner sets anyone else's. */
  setOperatorPassword(id: string, password: string, currentPassword?: string): Promise<void> {
    return request(`/api/v1/operators/${encodeURIComponent(id)}/password`, {
      method: "PUT",
      body: JSON.stringify(
        currentPassword === undefined
          ? { password }
          : { current_password: currentPassword, password },
      ),
    });
  },

  async listAudit(): Promise<AuditEntry[]> {
    const body = await request<{ audit: AuditEntry[] }>("/api/v1/audit?limit=100");
    return body.audit;
  },

  setupStatus(): Promise<SetupStatus> {
    return request("/api/v1/setup");
  },

  setupOwner(token: string, email: string, password: string): Promise<Operator> {
    return request("/api/v1/setup", {
      method: "POST",
      body: JSON.stringify({ token, email, password }),
    });
  },

  setupLocalServer(name?: string): Promise<LocalServerResponse> {
    return request("/api/v1/setup/local-server", {
      method: "POST",
      body: JSON.stringify(name === undefined ? {} : { name }),
    });
  },
};
