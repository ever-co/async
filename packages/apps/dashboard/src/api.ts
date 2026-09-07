// Typed client for the Ever Async REST API. Shapes mirror the Rust core
// (`PluginInfo`, `ModelInfo`, `ChannelPolicy`, `DigestCounters`, `Charter`).
// Everything is same-origin: the `everasync` binary serves this dashboard and
// `/api/v1` from one process, so there is no base URL to configure.

export type PluginKind = "channel" | "connector" | "llm" | "notify" | "auth";
export type Sensitivity = "high" | "balanced" | "conservative";
export type AuthMode = "local_trusted" | "authenticated";
/** Ordinal, exactly like `Role` in the Rust core: viewer < operator < board. */
export type Role = "viewer" | "operator" | "board";

export interface PluginInfo {
  id: string;
  name: string;
  version: string;
  kind: PluginKind;
  /** LLM providers only: the model currently selected in config. */
  model?: string;
}

export interface ModelInfo {
  id: string;
  name?: string;
  context_length?: number;
  pricing?: string;
}

export interface QuietHours {
  start: string;
  end: string;
}

export interface ChannelPolicy {
  enabled: boolean;
  sensitivity: Sensitivity;
  nudge_delay_secs: number;
  min_confidence: number;
  quiet_hours?: QuietHours | null;
  unfurl_links: boolean;
}

export interface DigestCounters {
  events_seen: number;
  nudges_sent: number;
  context_items_attached: number;
}

/** The single implicit tenant a self-hosted install runs in — `DEFAULT_TENANT`
 *  in crates/core/src/tenant.rs. Self-hosting is a tenant count of one, so this
 *  is a fallback, never a special case. */
export const DEFAULT_TENANT = "default";

/** One SSO button on the sign-in screen. */
export interface SsoProvider {
  /** Registry id — the `{id}` in `/api/v1/auth/oauth/{id}/start`. */
  id: string;
  /** Human label: "Slack", "GitHub". */
  name: string;
}

/** `GET /api/v1/auth/mode` — public, and the first call the app makes.
 *
 *  Fields a server is too old to send are filled in by `normalizeAuthMode`, so
 *  every reader here can treat this shape as guaranteed. Unknown extra fields
 *  (a `tenants` list, say) are ignored until a surface actually needs them. */
export interface AuthModeInfo {
  mode: AuthMode;
  /** Whether the provider issues sessions (a login form) or only verifies
   *  credentials minted elsewhere (a token field). */
  supports_login: boolean;
  /** Registry id of the provider, `null` in `local_trusted` mode. */
  provider: string | null;
  /** SSO providers to offer as buttons. Empty on a server that predates them —
   *  the credential field then stands alone, exactly as it did before. */
  sso_providers: SsoProvider[];
  /** Whether this deployment can store tenant-owned tool connections. */
  connections_enabled: boolean;
  /** Whether this session provider can create a tenant and reissue its session. */
  supports_tenant_creation: boolean;
}

/** One person's standing in one tenant — `Membership` in the core. */
export interface Membership {
  tenant: string;
  /** Display name, so the switcher needs no second lookup. Falls back to the id. */
  tenant_name: string;
  roles: Role[];
}

/** A verified caller — `Principal` in crates/core/src/auth.rs. */
export interface Principal {
  user_id: string;
  /** The tenant this principal is acting in right now. Read-only here: the UI
   *  never sends a tenant with a request, because a client-supplied tenant id
   *  is an authorization bug. Scoping happens in the storage layer, from the
   *  principal the server itself verified. */
  tenant: string;
  /** Roles held in the active tenant. */
  roles: Role[];
  /** Every tenant this principal may switch to. */
  memberships: Membership[];
  /** Empty means every workspace, the core's wildcard convention. */
  workspaces: string[];
}

/** `IssuedSession`: what a successful login hands back. */
export interface IssuedSession {
  token: string;
  principal: Principal;
  /** Unix seconds, when the session expires at all. */
  expires_at?: number | null;
}

const ROLE_ORDER: Role[] = ["viewer", "operator", "board"];

/** The tier a set of roles actually grants. Roles are ordinal, so the highest
 *  one is the whole story — same rule as `Principal::highest_role()`. */
export function highestRole(roles: Role[]): Role {
  return roles.reduce<Role>(
    (best, role) => (ROLE_ORDER.indexOf(role) > ROLE_ORDER.indexOf(best) ? role : best),
    "viewer",
  );
}

/** Where an SSO sign-in starts. A plain navigation, not a fetch: the provider
 *  needs the browser itself to follow the redirect chain. */
export function ssoStartUrl(id: string): string {
  return `/api/v1/auth/oauth/${encodeURIComponent(id)}/start`;
}

function stringList(value: unknown): string[] {
  return Array.isArray(value) ? value.filter((v): v is string => typeof v === "string") : [];
}

function roleList(value: unknown): Role[] {
  return stringList(value).filter((v): v is Role => (ROLE_ORDER as string[]).includes(v));
}

function membershipList(value: unknown): Membership[] {
  if (!Array.isArray(value)) return [];
  const out: Membership[] = [];
  for (const entry of value) {
    if (!entry || typeof entry !== "object") continue;
    const raw = entry as Record<string, unknown>;
    if (typeof raw.tenant !== "string" || raw.tenant === "") continue;
    const name = raw.tenant_name;
    out.push({
      tenant: raw.tenant,
      tenant_name: typeof name === "string" && name !== "" ? name : raw.tenant,
      roles: roleList(raw.roles),
    });
  }
  return out;
}

function ssoList(value: unknown): SsoProvider[] {
  // The whole point of this function: a server that never heard of SSO sends
  // no field at all, and that must read as "no buttons", not as a crash.
  if (!Array.isArray(value)) return [];
  const out: SsoProvider[] = [];
  for (const entry of value) {
    if (!entry || typeof entry !== "object") continue;
    const raw = entry as Record<string, unknown>;
    if (typeof raw.id !== "string" || raw.id === "") continue;
    out.push({
      id: raw.id,
      name: typeof raw.name === "string" && raw.name !== "" ? raw.name : raw.id,
    });
  }
  return out;
}

/** Read `GET /auth/mode` defensively. Every field is optional on the wire so
 *  that an older server — or a newer one this build has not seen — degrades to
 *  the behaviour that existed before the field did. */
export function normalizeAuthMode(data: unknown): AuthModeInfo {
  const raw = (data ?? {}) as Record<string, unknown>;
  return {
    mode: raw.mode === "authenticated" ? "authenticated" : "local_trusted",
    supports_login: raw.supports_login === true,
    provider: typeof raw.provider === "string" && raw.provider !== "" ? raw.provider : null,
    sso_providers: ssoList(raw.sso_providers),
    connections_enabled: raw.connections_enabled === true,
    supports_tenant_creation: raw.supports_tenant_creation === true,
  };
}

/** Read a principal defensively. A server that predates tenancy sends neither
 *  `tenant` nor `memberships`; both then resolve to the single-tenant shape,
 *  which is the same thing that install has always been. */
export function normalizePrincipal(data: unknown): Principal {
  const raw = (data ?? {}) as Record<string, unknown>;
  const tenant = raw.tenant;
  return {
    user_id: typeof raw.user_id === "string" ? raw.user_id : "unknown",
    tenant: typeof tenant === "string" && tenant !== "" ? tenant : DEFAULT_TENANT,
    roles: roleList(raw.roles),
    memberships: membershipList(raw.memberships),
    workspaces: stringList(raw.workspaces),
  };
}

/** Read an issued session. A reply without a usable token is a failure, not a
 *  session — never overwrite a working token with nothing. */
function normalizeSession(data: unknown): IssuedSession {
  const raw = (data ?? {}) as Record<string, unknown>;
  if (typeof raw.token !== "string" || raw.token === "") {
    throw new ApiError(502, "the server did not return a session token");
  }
  return {
    token: raw.token,
    principal: normalizePrincipal(raw.principal),
    expires_at: typeof raw.expires_at === "number" ? raw.expires_at : null,
  };
}

/** Mirrors `ChannelPolicy::default()` in crates/core/src/policy.rs. */
export const DEFAULT_POLICY: ChannelPolicy = {
  enabled: true,
  sensitivity: "conservative",
  nudge_delay_secs: 150,
  min_confidence: 0.7,
  quiet_hours: null,
  unfurl_links: true,
};

/** Server-side charter limits, mirrored so the UI fails before the request. */
export const MAX_RULE_LEN = 500;

/** An HTTP failure that keeps the status code — 502 needs different copy to 404. */
export class ApiError extends Error {
  status: number;

  constructor(status: number, message: string) {
    super(message);
    this.name = "ApiError";
    this.status = status;
  }
}

export function errorText(err: unknown): string {
  if (err instanceof Error) return err.message;
  return String(err);
}

/** HTTP status of a failure, or `null` when the request never got a response. */
export function errorStatus(err: unknown): number | null {
  return err instanceof ApiError && err.status > 0 ? err.status : null;
}

/** Where the session token lives. Not a cookie: the token is only ever sent
 *  by this code, on same-origin XHR, so there is nothing for a cross-site
 *  request to ride along on. */
const TOKEN_KEY = "everasync.token";

/** Every browser storage call is guarded — a throw in private mode would
 *  otherwise take the whole app down, exactly as `theme.ts` guards its own. */
export function storedToken(): string | null {
  try {
    return localStorage.getItem(TOKEN_KEY);
  } catch {
    return null;
  }
}

export function storeToken(token: string): void {
  try {
    localStorage.setItem(TOKEN_KEY, token);
  } catch {
    /* the session just will not survive a reload */
  }
}

export function clearToken(): void {
  try {
    localStorage.removeItem(TOKEN_KEY);
  } catch {
    /* nothing to recover: the in-memory app state is the source of truth */
  }
}

const sessionListeners = new Set<() => void>();

/** Called whenever a request comes back 401 — the stored token has already
 *  been cleared by then. The shell subscribes and returns to the login card;
 *  returns its own unsubscribe so nothing leaks if that ever unmounts. */
export function onSessionExpired(listener: () => void): () => void {
  sessionListeners.add(listener);
  return () => sessionListeners.delete(listener);
}

interface RequestOptions {
  /** Send this token instead of the stored one — used to check a token the
   *  operator has just pasted, before it is trusted enough to store. */
  token?: string;
  /** Whether a 401 should clear the session and bounce the app to the login
   *  card. False on the login exchange itself, where a 401 means "those
   *  credentials were refused", not "your session ended". */
  bounce?: boolean;
}

async function request(
  path: string,
  init?: RequestInit,
  options: RequestOptions = {},
): Promise<Response> {
  const headers = new Headers(init?.headers);
  const token = options.token ?? storedToken();
  if (token) headers.set("authorization", `Bearer ${token}`);

  let res: Response;
  try {
    res = await fetch(path, { ...init, headers });
  } catch (e) {
    // Status 0 = never reached the server (offline, wrong port, CORS).
    throw new ApiError(0, `cannot reach the server — ${errorText(e)}`);
  }
  if (!res.ok) {
    let detail = "";
    try {
      detail = (await res.text()).trim();
    } catch {
      detail = "";
    }
    // 401 and 403 carry a deliberately uninformative JSON body — the server
    // will not say whether a user exists or what role a route wants. Turn them
    // into something a person can act on without inventing detail it withheld.
    if (res.status === 401) {
      // A request started in the previous tenant must not erase the new
      // tenant's reissued session when its late response arrives.
      const currentSession = token === storedToken();
      if (currentSession) clearToken();
      if (options.bounce !== false && currentSession) {
        for (const listener of sessionListeners) listener();
        throw new ApiError(401, "your session is no longer valid — sign in again");
      }
      throw new ApiError(401, "that credential was not accepted");
    }
    if (res.status === 403) {
      const needed = requiredRole(detail);
      throw new ApiError(
        403,
        needed
          ? `your role cannot do this here — it needs the ${needed} role`
          : "your role cannot do this here — ask someone with a higher role",
      );
    }
    throw new ApiError(res.status, unwrapError(detail) || `${res.status} ${res.statusText}`);
  }
  return res;
}

/** The role a 403 body says the route wanted, when it says so at all.
 *
 *  Only ever returns one of the three roles this app knows: the body is server
 *  text, and naming an arbitrary string as "the required role" would put words
 *  in the server's mouth. A body that names nothing — which is what the current
 *  server sends, on purpose — yields `null` and the generic sentence. */
function requiredRole(detail: string): Role | null {
  if (!detail.startsWith("{")) return null;
  try {
    const parsed: unknown = JSON.parse(detail);
    if (!parsed || typeof parsed !== "object") return null;
    const raw = parsed as Record<string, unknown>;
    // `resource` is what `AsyncError::Forbidden` carries the needed role in.
    for (const key of ["required_role", "required", "role", "resource"]) {
      const value = raw[key];
      if (typeof value === "string" && (ROLE_ORDER as string[]).includes(value)) {
        return value as Role;
      }
    }
  } catch {
    /* not JSON after all — nothing to name */
  }
  return null;
}

/** Server errors arrive as `{"error":"…"}`; show the sentence, not the JSON. */
function unwrapError(detail: string): string {
  if (!detail.startsWith("{")) return detail;
  try {
    const parsed: unknown = JSON.parse(detail);
    if (parsed && typeof parsed === "object" && "error" in parsed) {
      const message = (parsed as { error: unknown }).error;
      if (typeof message === "string") return message;
    }
  } catch {
    /* not JSON after all — fall through to the raw text */
  }
  return detail;
}

async function getJson<T>(path: string): Promise<T> {
  return (await request(path)).json() as Promise<T>;
}

/** Unwrap either a bare array or the `{ key: [...] }` envelope the server sends. */
function unwrap<T>(data: T[] | Record<string, unknown>, key: string): T[] {
  if (Array.isArray(data)) return data;
  const inner = data[key];
  return Array.isArray(inner) ? (inner as T[]) : [];
}

export async function fetchHealth(): Promise<boolean> {
  try {
    return (await fetch("/healthz")).ok;
  } catch {
    return false;
  }
}

/** `GET /api/v1/auth/mode` — public, so this works before there is a token.
 *  A server too old to serve the route (404) is treated as unauthenticated,
 *  which is what it is: the dashboard must not invent a login wall in front of
 *  a deployment that has none. */
export async function fetchAuthMode(): Promise<AuthModeInfo> {
  try {
    return normalizeAuthMode(await getJson<unknown>("/api/v1/auth/mode"));
  } catch (e) {
    if (errorStatus(e) === 404) {
      return normalizeAuthMode(null);
    }
    throw e;
  }
}

/** `GET /api/v1/auth/me` — who the presented credential resolves to. Pass a
 *  token to check one that is not stored yet. */
export async function fetchMe(token?: string): Promise<Principal> {
  const res = await request("/api/v1/auth/me", undefined, { token, bounce: false });
  return normalizePrincipal(await res.json());
}

/** `POST /api/v1/auth/switch-tenant` — ask for the session to be re-issued
 *  against another tenant, and adopt the token that comes back.
 *
 *  The tenant travels exactly once, here, where the server re-checks it against
 *  the caller's own memberships and mints a new session. Scoped requests never
 *  carry a tenant: they are scoped from the principal the server verified, so a
 *  caller cannot reach someone else's rows just by asking. */
export async function switchTenant(tenant: string): Promise<Principal> {
  const originalToken = storedToken();
  const res = await request("/api/v1/auth/switch-tenant", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ tenant }),
  });
  const session = normalizeSession(await res.json());
  if (storedToken() !== originalToken) {
    throw new ApiError(409, "the session changed while switching tenants; try again");
  }
  storeToken(session.token);
  return session.principal;
}

/** Creation adopts the newly issued session, just like an explicit switch. */
export async function createTenant(slug: string, displayName: string, signal?: AbortSignal): Promise<Principal> {
  const originalToken = storedToken();
  const res = await request("/api/v1/tenants", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ slug, display_name: displayName }),
    signal,
  });
  const session = normalizeSession(await res.json());
  if (signal?.aborted || storedToken() !== originalToken) {
    throw new ApiError(409, "the session changed while creating the tenant; sign in again to reload your memberships");
  }
  storeToken(session.token);
  return session.principal;
}

export type ConnectionProvider = "slack" | "discord" | "gauzy";

/** Credentials are write-only. A saved record carries presence flags only. */
export interface ConnectionView {
  id: string;
  provider: ConnectionProvider;
  label: string;
  enabled: boolean;
  settings: Record<string, unknown>;
  workspace: string | null;
  revision: number;
  credentials_configured: boolean;
  secret_fields: string[];
  ingress_path: string | null;
}

export interface NewConnection {
  provider: ConnectionProvider;
  label: string;
  enabled: boolean;
  settings: Record<string, unknown>;
  secrets: Record<string, string>;
}

export interface ConnectionUpdate {
  revision: number;
  label?: string;
  enabled?: boolean;
  settings?: Record<string, unknown>;
  secrets?: Record<string, string>;
}

export interface ConnectionTestResult {
  ok: true;
  workspace: string | null;
  message: string;
}

function connectionUrl(id: string): string {
  return `/api/v1/connections/${encodeURIComponent(id)}`;
}

export async function fetchConnections(signal?: AbortSignal): Promise<ConnectionView[]> {
  const res = await request("/api/v1/connections", { signal });
  return unwrap(await res.json(), "connections");
}

export async function addConnection(
  connection: NewConnection,
  signal?: AbortSignal,
): Promise<ConnectionView> {
  const res = await request("/api/v1/connections", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(connection),
    signal,
  });
  return res.json() as Promise<ConnectionView>;
}

export async function updateConnection(
  id: string,
  update: ConnectionUpdate,
  signal?: AbortSignal,
): Promise<ConnectionView> {
  const res = await request(connectionUrl(id), {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(update),
    signal,
  });
  return res.json() as Promise<ConnectionView>;
}

/** Verifies the saved identity and credentials without sending chat messages. */
export async function testConnection(id: string, signal?: AbortSignal): Promise<ConnectionTestResult> {
  const res = await request(`${connectionUrl(id)}/test`, { method: "POST", signal });
  return res.json() as Promise<ConnectionTestResult>;
}

/** Collect a session an OAuth callback handed back in the URL, once.
 *
 *  Best-effort by design: a server that returns its session as the
 *  `everasync_session` cookie needs none of this, because every request here is
 *  same-origin and carries it already. When a token *is* in the URL it is taken
 *  and the address bar is scrubbed in the same breath, so the secret never
 *  reaches history, a bookmark or a `Referer`. */
export function takeOAuthHandoff(): { token: string | null; problem: string | null } {
  try {
    // The fragment first: it is the shape that never leaves the browser.
    const fragment = new URLSearchParams(window.location.hash.replace(/^#/, ""));
    const query = new URLSearchParams(window.location.search);
    const token = fragment.get("token") ?? query.get("token");
    const problem = fragment.get("error") ?? query.get("error");
    if (token !== null || problem !== null) {
      window.history.replaceState(null, "", window.location.pathname);
    }
    return { token, problem: problem === null ? null : problem.slice(0, 200) };
  } catch {
    return { token: null, problem: null };
  }
}

/** `POST /api/v1/auth/login` — exchange a password for a session, and keep the
 *  token it returns. Rejections are deliberately indistinguishable: the server
 *  will not say whether the user exists, and neither will this. */
export async function login(user: string, password: string): Promise<Principal> {
  const res = await request(
    "/api/v1/auth/login",
    {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ user, password }),
    },
    { bounce: false },
  );
  const session = normalizeSession(await res.json());
  storeToken(session.token);
  return session.principal;
}

/** Adopt a token the operator pasted, but only once the server has accepted
 *  it — storing first would leave a bad token behind on every typo. */
export async function adoptToken(token: string): Promise<Principal> {
  const principal = await fetchMe(token);
  storeToken(token);
  return principal;
}

export async function fetchStatus(): Promise<PluginInfo[]> {
  return unwrap(await getJson<PluginInfo[] | Record<string, unknown>>("/api/v1/status"), "plugins");
}

export async function fetchModels(): Promise<ModelInfo[]> {
  return unwrap(await getJson<ModelInfo[] | Record<string, unknown>>("/api/v1/llm/models"), "models");
}

export async function fetchDigest(days: number): Promise<DigestCounters> {
  return getJson<DigestCounters>(`/api/v1/digest?days=${days}`);
}

/** `POST /api/v1/digest/send` — 202 on accepted, 502 when delivery fails. */
export async function sendDigest(): Promise<void> {
  await request("/api/v1/digest/send", { method: "POST" });
}

export async function fetchCharter(): Promise<string[]> {
  return unwrap(await getJson<string[] | Record<string, unknown>>("/api/v1/charter"), "rules");
}

/** Validate against the same limits the server enforces. `null` = valid. */
export function validateCharter(rules: string[]): string | null {
  const kept = rules.map((r) => r.trim()).filter(Boolean);
  if (kept.length === 0) return "The charter needs at least one rule.";
  const long = kept.find((r) => r.length > MAX_RULE_LEN);
  if (long) return `Every rule must be ${MAX_RULE_LEN} characters or fewer.`;
  return null;
}

export async function saveCharter(rules: string[]): Promise<void> {
  await request("/api/v1/charter", {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ rules: rules.map((r) => r.trim()).filter(Boolean) }),
  });
}

function policyUrl(channel: string, conversation: string): string {
  return `/api/v1/policies/${encodeURIComponent(channel)}/${encodeURIComponent(conversation)}`;
}

/** `null` means no stored policy — the server falls back to defaults. */
export async function loadPolicy(
  channel: string,
  conversation: string,
  signal?: AbortSignal,
): Promise<ChannelPolicy | null> {
  const res = await request(policyUrl(channel, conversation), { signal });
  return (await res.json()) as ChannelPolicy | null;
}

export async function savePolicy(
  channel: string,
  conversation: string,
  policy: ChannelPolicy,
  signal?: AbortSignal,
): Promise<void> {
  await request(policyUrl(channel, conversation), {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(policy),
    signal,
  });
}

/** Copy `text`, reporting failure instead of throwing (clipboard needs a
 *  secure context and a user gesture; either can be missing). */
export async function copyText(text: string): Promise<boolean> {
  try {
    await navigator.clipboard.writeText(text);
    return true;
  } catch {
    return false;
  }
}
