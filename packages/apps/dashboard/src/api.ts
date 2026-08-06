// Typed client for the Ever Async REST API. Shapes mirror the Rust core
// (`PluginInfo`, `ChannelPolicy`, `DigestCounters`, `Charter`).

export type PluginKind = "channel" | "connector" | "llm" | "notify";
export type Sensitivity = "high" | "balanced" | "conservative";

export interface PluginInfo {
  id: string;
  name: string;
  version: string;
  kind: PluginKind;
}

export interface ChannelPolicy {
  enabled: boolean;
  sensitivity: Sensitivity;
  nudge_delay_secs: number;
  min_confidence: number;
}

export interface DigestCounters {
  events_seen: number;
  nudges_sent: number;
  context_items_attached: number;
}

// Mirrors `ChannelPolicy::default()` in crates/core/src/policy.rs.
export const DEFAULT_POLICY: ChannelPolicy = {
  enabled: true,
  sensitivity: "conservative",
  nudge_delay_secs: 150,
  min_confidence: 0.7,
};

async function getJson<T>(url: string): Promise<T> {
  const res = await fetch(url);
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return (await res.json()) as T;
}

export async function fetchHealth(): Promise<boolean> {
  try {
    return (await fetch("/healthz")).ok;
  } catch {
    return false;
  }
}

export async function fetchStatus(): Promise<PluginInfo[]> {
  const data = await getJson<PluginInfo[] | { plugins?: PluginInfo[] }>("/api/v1/status");
  return Array.isArray(data) ? data : (data.plugins ?? []);
}

export async function fetchDigest(days: number): Promise<DigestCounters> {
  return getJson<DigestCounters>(`/api/v1/digest?days=${days}`);
}

export async function fetchCharter(): Promise<string[]> {
  const data = await getJson<string[] | { rules?: string[] }>("/api/v1/charter");
  return Array.isArray(data) ? data : (data.rules ?? []);
}

function policyUrl(channel: string, conversation: string): string {
  return `/api/v1/policies/${encodeURIComponent(channel)}/${encodeURIComponent(conversation)}`;
}

/** `null` means no stored policy — the server falls back to defaults. */
export async function loadPolicy(
  channel: string,
  conversation: string,
): Promise<ChannelPolicy | null> {
  const res = await fetch(policyUrl(channel, conversation));
  if (res.status === 404) return null;
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
  return (await res.json()) as ChannelPolicy | null;
}

export async function savePolicy(
  channel: string,
  conversation: string,
  policy: ChannelPolicy,
): Promise<void> {
  const res = await fetch(policyUrl(channel, conversation), {
    method: "PUT",
    headers: { "content-type": "application/json" },
    body: JSON.stringify(policy),
  });
  if (!res.ok) throw new Error(`${res.status} ${res.statusText}`);
}
