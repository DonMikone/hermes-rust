// Typed REST client: paths, methods and bodies exactly as upstream web/src/lib/api.ts @ b071c23b.
// Every route is listed with its upstream source in webui/ROUTES.md.
import type { ModelOptionsResult } from "../gateway/contract";
import { auth, authedFetch, createConditionalGet, fetchJSON, jsonBody } from "./http";
import type * as T from "./types";

const enc = encodeURIComponent;
const sessionsGet = createConditionalGet();

export interface SessionQuery {
  limit?: number;
  offset?: number;
  order?: "created" | "recent";
  source?: string;
}

function sessionListUrl(q: SessionQuery, profile: string): string {
  const qs = new URLSearchParams({
    limit: String(q.limit ?? 20),
    offset: String(q.offset ?? 0),
    order: q.order ?? "created",
  });
  if (q.source) qs.set("source", q.source);
  if (profile) qs.set("profile", profile);
  return `/api/sessions?${qs}`;
}

function profileParam(url: string): string {
  return auth.profile ? `${url}${url.includes("?") ? "&" : "?"}profile=${enc(auth.profile)}` : url;
}

/**
 * Owner-guarded session mutation (upstream web/src/lib/session-mutations.ts): read the row's
 * revision counters, then send them with a fresh request_id so the owner can fence and dedupe.
 */
async function mutateSession<R>(id: string, method: "PATCH" | "DELETE" | "POST", payload: Record<string, unknown>) {
  const path = `/api/sessions/${enc(id)}`;
  const snap = await fetchJSON<T.SessionMutationSnapshot>(profileParam(`${path}/mutation-snapshot`));
  const identity = {
    request_id: crypto.randomUUID(),
    expected_revision: snap.runtime_revision,
    ...(snap.runtime_generation === null ? {} : { expected_generation: snap.runtime_generation }),
  };
  if (method === "DELETE") {
    const qs = new URLSearchParams(Object.entries(identity).map(([k, v]) => [k, String(v)]));
    if (auth.profile) qs.set("profile", auth.profile);
    return fetchJSON<R>(`${path}?${qs}`, { method });
  }
  const { expected_generation, ...base } = identity;
  return fetchJSON<R>(
    method === "POST" ? "/api/sessions/import" : path,
    jsonBody(method, {
      ...payload,
      ...base,
      ...(method === "PATCH" && expected_generation !== undefined ? { expected_generation } : {}),
      profile: auth.profile || undefined,
    }),
  );
}

export const api = {
  // ── shell / auth ─────────────────────────────────────────────────────────────────────────────
  getStatus: () => fetchJSON<T.StatusResponse>("/api/status"),
  getAuthMe: () => fetchJSON<T.AuthMeResponse>("/api/auth/me", undefined, { allowUnauthorized: true }),
  getAuthProviders: () => fetchJSON<{ providers: T.AuthProvider[] }>("/api/auth/providers"),
  passwordLogin: (body: { provider: string; username: string; password: string; next: string }) =>
    fetchJSON<{ ok: boolean; next: string }>("/auth/password-login", jsonBody("POST", body), {
      allowUnauthorized: true,
    }),
  logout: () => authedFetch("/auth/logout", { method: "POST", redirect: "manual" }),
  getWsTicket: () => fetchJSON<{ ticket: string; ttl_seconds: number }>("/api/auth/ws-ticket", { method: "POST" }),

  // ── sessions ─────────────────────────────────────────────────────────────────────────────────
  getSessions: (q: SessionQuery = {}) => sessionsGet.get<T.PaginatedSessions>(sessionListUrl(q, auth.profile)),
  resetSessionCache: sessionsGet.reset,
  searchSessions: (q: string) =>
    fetchJSON<T.SessionSearchResponse>(profileParam(`/api/sessions/search?q=${enc(q)}`)),
  getSessionDetail: (id: string) => fetchJSON<T.SessionInfo>(profileParam(`/api/sessions/${enc(id)}`)),
  getSessionMessages: (id: string) =>
    fetchJSON<T.SessionMessagesResponse>(profileParam(`/api/sessions/${enc(id)}/messages?limit=500&order=latest`)),
  getSessionStats: () => fetchJSON<T.SessionStoreStats>(profileParam("/api/sessions/stats")),
  getEmptySessionsCount: () => fetchJSON<{ count: number }>(profileParam("/api/sessions/empty/count")),
  deleteEmptySessions: () =>
    fetchJSON<{ ok: boolean; deleted: number }>(profileParam("/api/sessions/empty"), { method: "DELETE" }),
  bulkDeleteSessions: (ids: string[]) =>
    fetchJSON<{ ok: boolean; deleted: number; skipped_active?: string[] }>(
      "/api/sessions/bulk-delete",
      jsonBody("POST", { ids, profile: auth.profile || undefined }),
    ),
  pruneSessions: (older_than_days: number) =>
    fetchJSON<{ ok: boolean; removed: number; skipped_open: number }>(
      "/api/sessions/prune",
      jsonBody("POST", { older_than_days, profile: auth.profile || undefined }),
    ),
  renameSession: (id: string, title: string) => mutateSession<{ ok: boolean; title: string }>(id, "PATCH", { title }),
  deleteSession: (id: string) => mutateSession<{ ok: boolean }>(id, "DELETE", {}),
  importSessions: (sessions: Array<Record<string, unknown>>) => {
    const id = sessions[0]?.id;
    if (typeof id !== "string" || !id) return Promise.reject(new Error("session id is required"));
    return mutateSession<T.SessionImportResponse>(id, "POST", { sessions });
  },
  exportSession: (id: string) => authedFetch(profileParam(`/api/sessions/${enc(id)}/export`)),

  // ── config / env ─────────────────────────────────────────────────────────────────────────────
  getConfig: () => fetchJSON<Record<string, unknown>>("/api/config"),
  getDefaults: () => fetchJSON<Record<string, unknown>>("/api/config/defaults"),
  getSchema: () => fetchJSON<T.ConfigSchema>("/api/config/schema"),
  saveConfig: (config: Record<string, unknown>) => fetchJSON<{ ok: boolean }>("/api/config", jsonBody("PUT", { config })),
  getConfigRaw: () => fetchJSON<{ yaml: string; path?: string }>("/api/config/raw"),
  saveConfigRaw: (yaml_text: string) => fetchJSON<{ ok: boolean }>("/api/config/raw", jsonBody("PUT", { yaml_text })),
  getEnvVars: () => fetchJSON<Record<string, T.EnvVarInfo>>("/api/env"),
  setEnvVar: (key: string, value: string) => fetchJSON<{ ok: boolean }>("/api/env", jsonBody("PUT", { key, value })),
  deleteEnvVar: (key: string) => fetchJSON<{ ok: boolean }>("/api/env", jsonBody("DELETE", { key })),
  revealEnvVar: (key: string) => fetchJSON<{ key: string; value: string }>("/api/env/reveal", jsonBody("POST", { key })),

  // ── cron ─────────────────────────────────────────────────────────────────────────────────────
  getCronJobs: (profile = "all") => fetchJSON<T.CronJob[]>(`/api/cron/jobs?profile=${enc(profile)}`),
  getCronDeliveryTargets: (profile = "default") =>
    fetchJSON<{ targets: T.CronDeliveryTarget[] }>(`/api/cron/delivery-targets?profile=${enc(profile)}`),
  createCronJob: (job: T.CronJobMutation, profile = "default") =>
    fetchJSON<T.CronJob>(`/api/cron/jobs?profile=${enc(profile)}`, jsonBody("POST", job)),
  updateCronJob: (id: string, updates: T.CronJobMutation, profile = "default") =>
    fetchJSON<T.CronJob>(`/api/cron/jobs/${enc(id)}?profile=${enc(profile)}`, jsonBody("PUT", { updates })),
  cronAction: (id: string, action: "pause" | "resume" | "trigger", profile = "default") =>
    fetchJSON<T.CronJob>(`/api/cron/jobs/${enc(id)}/${action}?profile=${enc(profile)}`, { method: "POST" }),
  deleteCronJob: (id: string, profile = "default") =>
    fetchJSON<{ ok: boolean }>(`/api/cron/jobs/${enc(id)}?profile=${enc(profile)}`, { method: "DELETE" }),

  // ── skills / toolsets ────────────────────────────────────────────────────────────────────────
  getSkills: () => fetchJSON<T.SkillInfo[]>("/api/skills"),
  toggleSkill: (name: string, enabled: boolean) =>
    fetchJSON<{ ok: boolean }>("/api/skills/toggle", jsonBody("PUT", { name, enabled, profile: auth.profile || undefined })),
  getSkillContent: (name: string) => fetchJSON<T.SkillContent>(`/api/skills/content?name=${enc(name)}`),
  updateSkillContent: (name: string, content: string) =>
    fetchJSON<T.SkillWriteResult>(
      "/api/skills/content",
      jsonBody("PUT", { name, content, profile: auth.profile || undefined }),
    ),
  createSkill: (skill: { name: string; content: string; category?: string }) =>
    fetchJSON<T.SkillWriteResult>("/api/skills", jsonBody("POST", { ...skill, profile: auth.profile || undefined })),
  getToolsets: () => fetchJSON<T.ToolsetInfo[]>("/api/tools/toolsets"),
  toggleToolset: (name: string, enabled: boolean) =>
    fetchJSON<{ ok: boolean; name: string; platform: string; enabled: boolean }>(
      `/api/tools/toolsets/${enc(name)}`,
      jsonBody("PUT", { enabled, profile: auth.profile || undefined }),
    ),

  // ── profiles ─────────────────────────────────────────────────────────────────────────────────
  getProfiles: () => fetchJSON<T.ProfilesResponse>("/api/profiles"),
  getActiveProfile: () => fetchJSON<T.ActiveProfileInfo>("/api/profiles/active"),
  setActiveProfile: (name: string) =>
    fetchJSON<{ ok: boolean; active: string }>("/api/profiles/active", jsonBody("POST", { name })),
  createProfile: (body: { name: string; clone_from?: string | null; clone_all?: boolean; description?: string }) =>
    fetchJSON<T.ProfileCreateResponse>("/api/profiles", jsonBody("POST", body)),
  renameProfile: (name: string, new_name: string) =>
    fetchJSON<{ ok: boolean; name: string; path: string }>(`/api/profiles/${enc(name)}`, jsonBody("PATCH", { new_name })),
  deleteProfile: (name: string) => fetchJSON<{ ok: boolean }>(`/api/profiles/${enc(name)}`, { method: "DELETE" }),
  getProfileSoul: (name: string) => fetchJSON<{ content: string; exists: boolean }>(`/api/profiles/${enc(name)}/soul`),
  updateProfileSoul: (name: string, content: string) =>
    fetchJSON<{ ok: boolean }>(`/api/profiles/${enc(name)}/soul`, jsonBody("PUT", { content })),
  updateProfileDescription: (name: string, description: string) =>
    fetchJSON<{ ok: boolean; description: string; description_auto: boolean }>(
      `/api/profiles/${enc(name)}/description`,
      jsonBody("PUT", { description }),
    ),
  describeProfileAuto: (name: string) =>
    fetchJSON<T.ProfileDescribeAutoResult>(`/api/profiles/${enc(name)}/describe-auto`, jsonBody("POST", { overwrite: true })),
  setProfileModel: (name: string, provider: string, model: string) =>
    fetchJSON<{ ok: boolean; provider: string; model: string }>(
      `/api/profiles/${enc(name)}/model`,
      jsonBody("PUT", { provider, model }),
    ),
  getProfileSetupCommand: (name: string) => fetchJSON<{ command: string }>(`/api/profiles/${enc(name)}/setup-command`),

  // ── models / analytics ───────────────────────────────────────────────────────────────────────
  getModelInfo: () => fetchJSON<T.ModelInfoResponse>("/api/model/info"),
  getModelOptions: () => fetchJSON<ModelOptionsResult>("/api/model/options?include_unconfigured=1"),
  getAuxiliaryModels: () => fetchJSON<T.AuxiliaryModelsResponse>("/api/model/auxiliary"),
  setModelAssignment: (body: T.ModelAssignmentRequest) =>
    fetchJSON<T.ModelAssignmentResponse>("/api/model/set", jsonBody("POST", body)),
  getAnalytics: (days: number) => fetchJSON<T.AnalyticsResponse>(`/api/analytics/usage?days=${days}`),
  getModelsAnalytics: (days: number) => fetchJSON<T.ModelsAnalyticsResponse>(`/api/analytics/models?days=${days}`),

  // ── logs ─────────────────────────────────────────────────────────────────────────────────────
  getLogs: (p: { file?: string; lines?: number; level?: string; component?: string; search?: string }) => {
    const qs = new URLSearchParams();
    if (p.file) qs.set("file", p.file);
    if (p.lines) qs.set("lines", String(p.lines));
    if (p.level && p.level !== "ALL") qs.set("level", p.level);
    if (p.component && p.component !== "all") qs.set("component", p.component);
    if (p.search) qs.set("search", p.search);
    return fetchJSON<T.LogsResponse>(`/api/logs?${qs}`);
  },

  // ── pairing / webhooks / channels ────────────────────────────────────────────────────────────
  getPairing: () => fetchJSON<T.PairingResponse>("/api/pairing"),
  approvePairing: (platform: string, request_id: string) =>
    fetchJSON<{ ok: boolean; user: T.PairingUser }>(
      "/api/pairing/approve",
      jsonBody("POST", { platform, request_id, profile: auth.profile || undefined }),
    ),
  revokePairing: (platform: string, user_id: string) =>
    fetchJSON<{ ok: boolean }>("/api/pairing/revoke", jsonBody("POST", { platform, user_id, profile: auth.profile || undefined })),
  clearPendingPairing: () => fetchJSON<{ ok: boolean; cleared: number }>("/api/pairing/clear-pending", { method: "POST" }),
  getWebhooks: () => fetchJSON<T.WebhooksResponse>("/api/webhooks"),
  enableWebhooks: () => fetchJSON<T.WebhookEnableResponse>("/api/webhooks/enable", { method: "POST" }),
  createWebhook: (body: T.WebhookCreate) =>
    fetchJSON<T.WebhookRoute & { secret: string }>("/api/webhooks", jsonBody("POST", body)),
  deleteWebhook: (name: string) => fetchJSON<{ ok: boolean }>(`/api/webhooks/${enc(name)}`, { method: "DELETE" }),
  setWebhookEnabled: (name: string, enabled: boolean) =>
    fetchJSON<{ ok: boolean; name: string; enabled: boolean }>(`/api/webhooks/${enc(name)}/enabled`, jsonBody("PUT", { enabled })),
  getMessagingPlatforms: () => fetchJSON<T.MessagingPlatformsResponse>("/api/messaging/platforms"),
  updateMessagingPlatform: (id: string, body: T.MessagingPlatformUpdate) =>
    fetchJSON<{ ok: boolean; platform: string }>(`/api/messaging/platforms/${enc(id)}`, jsonBody("PUT", body)),
  testMessagingPlatform: (id: string) =>
    fetchJSON<T.MessagingPlatformTestResult>(`/api/messaging/platforms/${enc(id)}/test`, { method: "POST" }),

  // ── MCP ──────────────────────────────────────────────────────────────────────────────────────
  getMcpServers: () => fetchJSON<{ servers: T.McpServer[] }>("/api/mcp/servers"),
  addMcpServer: (body: T.McpServerCreate) => fetchJSON<T.McpServer>("/api/mcp/servers", jsonBody("POST", body)),
  removeMcpServer: (name: string) => fetchJSON<{ ok: boolean }>(`/api/mcp/servers/${enc(name)}`, { method: "DELETE" }),
  testMcpServer: (name: string) => fetchJSON<T.McpTestResult>(`/api/mcp/servers/${enc(name)}/test`, { method: "POST" }),
  setMcpServerEnabled: (name: string, enabled: boolean) =>
    fetchJSON<{ ok: boolean; name: string; enabled: boolean }>(`/api/mcp/servers/${enc(name)}/enabled`, jsonBody("PUT", { enabled })),
  authMcpServer: (name: string) => fetchJSON<T.McpOAuthFlow>(`/api/mcp/servers/${enc(name)}/auth`, { method: "POST" }),
  getMcpOAuthFlow: (flowId: string) => fetchJSON<T.McpOAuthFlow>(`/api/mcp/oauth/flows/${enc(flowId)}`),

  // ── system ───────────────────────────────────────────────────────────────────────────────────
  gatewayAction: (action: "start" | "stop" | "restart") =>
    fetchJSON<T.ActionResponse>(`/api/gateway/${action}`, { method: "POST" }),
  getSystemStats: () => fetchJSON<T.SystemStats>("/api/system/stats"),
  getMemory: () => fetchJSON<T.MemoryStatus>("/api/memory"),
  resetMemory: (target: "all" | "memory" | "user") =>
    fetchJSON<{ ok: boolean; deleted: string[] }>("/api/memory/reset", jsonBody("POST", { target })),
  runDoctor: () => fetchJSON<T.ActionResponse>("/api/ops/doctor", { method: "POST" }),
  getActionStatus: (name: string, lines = 200) =>
    fetchJSON<T.ActionStatusResponse>(`/api/actions/${enc(name)}/status?lines=${lines}`),
  getHooks: () => fetchJSON<T.HooksResponse>("/api/ops/hooks"),
  createHook: (body: T.HookCreate) =>
    fetchJSON<{ ok: boolean; event: string; command: string; approved: boolean }>("/api/ops/hooks", jsonBody("POST", body)),
  deleteHook: (event: string, command: string) =>
    fetchJSON<{ ok: boolean }>("/api/ops/hooks", jsonBody("DELETE", { event, command })),
};
