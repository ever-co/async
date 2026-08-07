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

/** `GET /api/v1/auth/mode` — public, and the first call the app makes. */
export interface AuthModeInfo {
  mode: AuthMode;
  /** Whether the provider issues sessions (a login form) or only verifies
   *  credentials minted elsewhere (a token field). */
  supports_login: boolean;
  /** Registry id of the provider, `null` in `local_trusted` mode. */
  provider: string | null;
}

/** A verified caller — `Principal` in crates/core/src/auth.rs. */
export interface Principal {
  user_id: string;
  roles: Role[];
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

/** The tier a principal actually has. Roles are ordinal, so the highest one is
 *  the whole story — same rule as `Principal::highest_role()`. */
export function highestRole(principal: Principal): Role {
  return principal.roles.reduce<Role>(
    (best, role) => (ROLE_ORDER.indexOf(role) > ROLE_ORDER.indexOf(best) ? role : best),
    "viewer",
  );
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
      clearToken();
      if (options.bounce !== false) {
        for (const listener of sessionListeners) listener();
        throw new ApiError(401, "your session is no longer valid — sign in again");
      }
      throw new ApiError(401, "that credential was not accepted");
    }
    if (res.status === 403) {
      throw new ApiError(403, "your role cannot do this; ask someone with a higher role");
    }
    throw new ApiError(res.status, unwrapError(detail) || `${res.status} ${res.statusText}`);
  }
  return res;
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
    return await getJson<AuthModeInfo>("/api/v1/auth/mode");
  } catch (e) {
    if (errorStatus(e) === 404) {
      return { mode: "local_trusted", supports_login: false, provider: null };
    }
    throw e;
  }
}

/** `GET /api/v1/auth/me` — who the presented credential resolves to. Pass a
 *  token to check one that is not stored yet. */
export async function fetchMe(token?: string): Promise<Principal> {
  const res = await request("/api/v1/auth/me", undefined, { token, bounce: false });
  return (await res.json()) as Principal;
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
  const session = (await res.json()) as IssuedSession;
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
): Promise<ChannelPolicy | null> {
  const res = await request(policyUrl(channel, conversation));
  return (await res.json()) as ChannelPolicy | null;
}

export async function savePolicy(
  channel: string,
  conversation: string,
  policy: ChannelPolicy,
): Promise<void> {
  await request(policyUrl(channel, conversation), {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(policy),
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
