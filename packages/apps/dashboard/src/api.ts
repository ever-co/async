// Typed client for the Ever Async REST API. Shapes mirror the Rust core
// (`PluginInfo`, `ModelInfo`, `ChannelPolicy`, `DigestCounters`, `Charter`).
// Everything is same-origin: the `everasync` binary serves this dashboard and
// `/api/v1` from one process, so there is no base URL to configure.

export type PluginKind = "channel" | "connector" | "llm" | "notify";
export type Sensitivity = "high" | "balanced" | "conservative";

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

async function request(path: string, init?: RequestInit): Promise<Response> {
  let res: Response;
  try {
    res = await fetch(path, init);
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
    throw new ApiError(res.status, detail || `${res.status} ${res.statusText}`);
  }
  return res;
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
