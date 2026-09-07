import { createResource, createSignal, For, onCleanup, Show } from "solid-js";
import {
  copyText, errorStatus, errorText, fetchConnections, highestRole, testConnection, updateConnection,
  type ConnectionProvider, type ConnectionView, type Principal,
} from "../api";
import ConnectionEditor from "../ConnectionEditor";
import { CONNECTION_PROVIDERS, selectedSources, settingText, webhookUrls } from "../connections";
import { BrandMark, Icon } from "../icons";
import { FetchError, Loading, Note, Panel, safe, toast } from "../ui";

export interface ConnectionsProps {
  principal: Principal | null;
  connectionsEnabled: boolean;
}

function CopyValue(props: { label: string; value: string }) {
  return <div class="connection-copy">
    <code>{props.value}</code>
    <button class="btn icon-only" type="button" aria-label={`Copy ${props.label}`} title={`Copy ${props.label}`}
      onClick={async () => {
        const copied = await copyText(props.value);
        toast(copied ? "success" : "error", copied ? `${props.label} copied.` : "Clipboard access is unavailable. Copy the displayed value manually.");
      }}>
      <Icon name="copy" size={14} />
    </button>
  </div>;
}

export default function Connections(props: ConnectionsProps) {
  const controller = new AbortController();
  let active = true;
  const [connections, { refetch }] = createResource(
    () => props.connectionsEnabled,
    () => fetchConnections(controller.signal),
  );
  const [draft, setDraft] = createSignal<{ provider: ConnectionProvider; record?: ConnectionView }>();
  const [busyId, setBusyId] = createSignal<string | null>(null);
  const [result, setResult] = createSignal<{ id: string; message: string; error: boolean } | null>(null);
  onCleanup(() => {
    active = false;
    controller.abort();
    setDraft(undefined);
    setResult(null);
  });
  const records = () => safe(connections) ?? [];
  const canManage = () => !!props.principal && highestRole(props.principal.roles) === "board";
  const tenantName = () => props.principal?.memberships.find((membership) => membership.tenant === props.principal?.tenant)?.tenant_name
    ?? props.principal?.tenant ?? "this deployment";

  function edit(provider: ConnectionProvider, record?: ConnectionView) {
    setResult(null);
    setDraft({ provider, record });
  }

  async function act(record: ConnectionView, operation: "verify" | "toggle") {
    if (!canManage() || busyId()) return;
    setBusyId(record.id);
    setResult(null);
    try {
      if (operation === "verify") {
        const verified = await testConnection(record.id, controller.signal);
        if (!active) return;
        setResult({ id: record.id, error: false, message: verified.workspace
          ? `Connection verified. Workspace: ${verified.workspace}. No chat messages were sent.`
          : "Connection verified. No chat messages were sent." });
      } else {
        await updateConnection(record.id, { revision: record.revision, enabled: !record.enabled }, controller.signal);
        if (!active) return;
        setResult({ id: record.id, error: false, message: record.enabled ? "Connection disabled." : "Connection enabled." });
      }
      if (active) await refetch();
    } catch (error) {
      if (!active) return;
      setResult({ id: record.id, error: true, message: errorStatus(error) === 409
        ? "This connection changed or its workspace is already connected. Refresh the list before trying again."
        : errorText(error) });
    } finally {
      if (active) setBusyId(null);
    }
  }

  function saved(record: ConnectionView) {
    if (!active) return;
    setDraft(undefined);
    setResult({ id: record.id, error: false, message: record.enabled
      ? "Connection verified and saved. It remains enabled."
      : "Connection verified and saved. Finish any chat app setup, then enable it." });
    void refetch();
  }

  function sourceSummary(record: ConnectionView): string {
    if (record.settings.source_connection_ids === undefined) return "All verified chat connections in this tenant";
    const ids = selectedSources(record);
    return ids.length ? ids.map((id) => records().find((source) => source.id === id)?.label ?? "Unavailable connection").join(", ")
      : "No chat connections selected";
  }

  return (
    <div class="connections-view">
      <section class="connections-intro">
        <div><h2>Connect your team’s tools</h2>
          <p>Manage Slack workspaces, Discord servers, and Gauzy pairings for <strong>{tenantName()}</strong>.
            Add as many separate connections as your team needs.</p></div>
        <Show when={props.connectionsEnabled && canManage()}>
          <div class="connection-actions">
            <For each={(["slack", "discord", "gauzy"] as const)}>{(provider) => (
              <button class="btn" type="button" disabled={!!draft() || !!busyId()} onClick={() => edit(provider)}>
                <Icon name="plus" size={15} /> {provider === "gauzy" ? "Pair Gauzy" : `Add ${CONNECTION_PROVIDERS[provider].name}`}
              </button>
            )}</For>
          </div>
        </Show>
      </section>

      <Show when={props.connectionsEnabled} fallback={
        <Note>Connection management is not enabled on this deployment. Ask its administrator to enable secure connection storage.</Note>
      }>
        <Show when={!canManage()}>
          <Note>Members with the board role can add, change, verify, and enable connections. Your current access is read-only.</Note>
        </Show>
        <p class="muted">Saving checks the credentials and workspace identity. Verify connection checks them again without sending chat messages.
          Credential values are never shown after saving.</p>
        <Show when={draft()} keyed>{(current) => (
          <ConnectionEditor provider={current.provider} record={current.record} connections={records()}
            onSaved={saved} onCancel={() => setDraft(undefined)} />
        )}</Show>

        <Show when={connections.error}>
          <Panel title="Connections"><div class="panel-body stack">
            <FetchError what="connections" error={connections.error} />
            <button class="btn" type="button" onClick={() => void refetch()}>Try again</button>
          </div></Panel>
        </Show>
        <Show when={connections.loading && !safe(connections)}><Loading what="connections" /></Show>
        <Show when={!connections.error && !connections.loading && records().length === 0}>
          <Panel title="No connections yet"><div class="panel-body stack">
            <p class="muted">Start with a Slack workspace or a Discord server. You can then pair your Gauzy organization with the chat connections you select.</p>
          </div></Panel>
        </Show>
        <Show when={records().length > 0}>
          <div class="connections-list-head"><h2>Saved connections <span class="muted">({records().length})</span></h2>
            <button class="btn" type="button" disabled={connections.loading || !!busyId() || !!draft()} onClick={() => void refetch()}>
              <Icon name="refresh" size={15} /> Refresh
            </button></div>
          <div class="connection-grid">
            <For each={records()}>{(record) => (
              <article class="panel connection-card" aria-label={`${CONNECTION_PROVIDERS[record.provider].name} connection: ${record.label}`}>
                <header class="panel-head">
                  <BrandMark id={record.provider} name={CONNECTION_PROVIDERS[record.provider].name} />
                  <div class="connection-heading"><h3>{record.label}</h3><p class="field-help">{CONNECTION_PROVIDERS[record.provider].name}</p></div>
                  <span class="pill">{record.enabled ? "Enabled" : "Disabled"}</span>
                </header>
                <div class="panel-body stack">
                  <Show when={record.provider !== "gauzy"} fallback={
                    <dl class="connection-details">
                      <div><dt>Gauzy tenant</dt><dd>{settingText(record, "tenant_id")}</dd></div>
                      <div><dt>Organization</dt><dd>{settingText(record, "organization_id")}</dd></div>
                      <div><dt>API address</dt><dd>{settingText(record, "base_url")}</dd></div>
                      <div><dt>Sources</dt><dd>{sourceSummary(record)}</dd></div>
                    </dl>
                  }>
                    <div><p class="field-help">{record.provider === "discord" ? "Verified server ID" : "Verified workspace ID"}</p>
                      <Show when={record.workspace} fallback={<p class="muted">Not verified yet</p>}>
                        {(workspace) => <CopyValue label={`${record.label} workspace ID`} value={workspace()} />}
                      </Show>
                    </div>
                    <p class="field-help">For a Gauzy employee mapping, use provider <code>{record.provider}</code> and this verified ID alongside the chat user ID.</p>
                  </Show>
                  <ul class="credential-status" aria-label="Saved credentials">
                    <For each={CONNECTION_PROVIDERS[record.provider].secrets}>{(field) => (
                      <li><Icon name={record.secret_fields.includes(field.key) ? "check" : "alert"} size={14} />
                        {field.label}: {record.secret_fields.includes(field.key) ? "saved" : "missing"}</li>
                    )}</For>
                  </ul>
                  <Show when={record.provider === "discord"}>
                    <Show when={record.settings.gateway_message_content_enabled === true} fallback={
                      <p class="field-help">Interactions only. Enable Message Content Intent in the Discord Developer Portal,
                        then edit and save this connection or enable it to update its capabilities.</p>
                    }>
                      <p class="field-help">Message Content Intent configured. {record.enabled
                        ? "The connection receives ordinary channel messages."
                        : "Enable this connection to receive ordinary channel messages."}</p>
                    </Show>
                  </Show>
                  <For each={webhookUrls(record)}>{(url) => <div><p class="field-help">{url.label}</p>
                    <CopyValue label={`${record.label} ${url.label}`} value={url.value} /></div>}</For>
                  <Show when={record.provider !== "gauzy"}>
                    <details class="connection-setup"><summary>Finish {CONNECTION_PROVIDERS[record.provider].name} setup</summary>
                      <Show when={record.provider === "slack"} fallback={
                        <div class="stack"><p>Set an interactions URL from a saved connection in your Discord application for commands and buttons.
                          One URL can serve the application’s other saved servers. Install its bot in each server.</p>
                          <p>For ordinary channel messages, enable Message Content Intent in the Discord Developer Portal.
                            Verified apps in 100 or more servers require Discord’s privileged-intent approval.
                            Give the bot View Channels, Send Messages, Send Messages in Threads, and Read Message History permissions.</p>
                          <p>Edit and save, or enable the connection, after changing the intent setting.
                            Verify connection only tests saved credentials; it does not update capabilities.
                            Recipients must allow bot DMs to receive private nudges.</p></div>
                      }><p>Set the Events URL in Event Subscriptions, the Commands URL for your Slack slash command, and the Interactivity URL in Interactivity &amp; Shortcuts.
                        One saved connection’s URLs can serve the same Slack app’s other saved workspaces; each workspace needs its own bot token.
                        Install the app, subscribe to the message events you need, and invite the bot to those channels. Verify this connection, then enable it.</p></Show>
                    </details>
                  </Show>
                  <Show when={result()?.id === record.id}>
                    <div role={result()?.error ? "alert" : "status"}><Note tone={result()?.error ? "error" : undefined}>{result()?.message}</Note></div>
                  </Show>
                  <Show when={canManage()}><div class="connection-actions">
                    <button class="btn" type="button" disabled={!!busyId() || !!draft()} onClick={() => edit(record.provider, record)}>Edit</button>
                    <button class="btn" type="button" disabled={!!busyId() || !!draft() || !record.credentials_configured} onClick={() => void act(record, "verify")}>
                      {busyId() === record.id ? "Working…" : "Verify connection"}
                    </button>
                    <button class="btn" type="button" disabled={!!busyId() || !!draft() || (!record.enabled && !record.credentials_configured)}
                      onClick={() => void act(record, "toggle")}>{record.enabled ? "Disable" : "Enable"}</button>
                  </div></Show>
                </div>
              </article>
            )}</For>
          </div>
        </Show>
      </Show>
    </div>
  );
}
