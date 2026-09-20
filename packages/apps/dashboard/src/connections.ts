import type { ConnectionProvider, ConnectionView } from "./api";

export const CONNECTION_PROVIDERS: Record<ConnectionProvider, {
  name: string;
  secrets: { key: string; label: string }[];
}> = {
  slack: {
    name: "Slack",
    secrets: [{ key: "bot_token", label: "Bot token" }, { key: "signing_secret", label: "Signing secret" }],
  },
  discord: {
    name: "Discord",
    secrets: [{ key: "bot_token", label: "Bot token" }],
  },
  gauzy: {
    name: "Ever Gauzy",
    secrets: [{ key: "api_key", label: "API key" }, { key: "api_secret", label: "API secret" }],
  },
};

export function settingText(record: ConnectionView | undefined, key: string): string {
  const value = record?.settings[key];
  return typeof value === "string" ? value : "";
}

export function selectedSources(record: ConnectionView | undefined): string[] {
  const value = record?.settings.source_connection_ids;
  return Array.isArray(value) ? value.filter((id): id is string => typeof id === "string") : [];
}

export function webhookUrls(record: ConnectionView): { label: string; value: string }[] {
  if (!record.ingress_path) return [];
  const base = `${window.location.origin}${record.ingress_path.replace(/\/$/, "")}`;
  return record.provider === "slack"
    ? [{ label: "Events URL", value: `${base}/events` },
       { label: "Commands URL", value: `${base}/commands` },
       { label: "Interactivity URL", value: `${base}/interactions` }]
    : record.provider === "discord"
      ? [{ label: "Interactions URL", value: `${base}/interactions` }]
      : [];
}
