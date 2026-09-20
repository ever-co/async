import { createSignal, For, onCleanup, onMount, Show } from "solid-js";
import {
  addConnection, errorStatus, errorText, updateConnection,
  type ConnectionProvider, type ConnectionView,
} from "./api";
import { CONNECTION_PROVIDERS, selectedSources } from "./connections";
import { Note } from "./ui";

export default function ConnectionEditor(props: {
  provider: ConnectionProvider;
  record?: ConnectionView;
  connections: ConnectionView[];
  onSaved: (record: ConnectionView) => void;
  onCancel: () => void;
}) {
  const [label, setLabel] = createSignal(props.record?.label ?? "");
  const [settings, setSettings] = createSignal<Record<string, unknown>>({ ...props.record?.settings });
  const [secrets, setSecrets] = createSignal<Record<string, string>>({});
  const [sourceIds, setSourceIds] = createSignal(selectedSources(props.record));
  const [allSources, setAllSources] = createSignal(
    !!props.record && props.record.settings.source_connection_ids === undefined,
  );
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  const controller = new AbortController();
  let active = true;
  let heading: HTMLHeadingElement | undefined;
  onMount(() => heading?.focus());
  onCleanup(() => {
    active = false;
    controller.abort();
    setSecrets({});
  });

  const provider = () => CONNECTION_PROVIDERS[props.provider];
  const text = (key: string) => typeof settings()[key] === "string" ? settings()[key] as string : "";
  const setText = (key: string, value: string) => setSettings({ ...settings(), [key]: value });
  const sources = () => props.connections.filter((record) => record.provider !== "gauzy");
  const secretSaved = (key: string) => props.record?.secret_fields.includes(key) ?? false;

  function selectSource(id: string, selected: boolean) {
    setSourceIds(selected ? [...sourceIds(), id] : sourceIds().filter((value) => value !== id));
  }

  function validate(): string | null {
    if (!label().trim()) return "Give this connection a name.";
    if (props.provider === "gauzy") {
      for (const key of ["base_url", "app_base_url"]) {
        try {
          const url = new URL(text(key).trim());
          if (!["https:", "http:"].includes(url.protocol) || url.username || url.password || url.search || url.hash) {
            return "Use an HTTP or HTTPS Gauzy address without credentials, query parameters, or a fragment.";
          }
        } catch {
          return "Enter valid Gauzy API and web app addresses.";
        }
      }
      if (!allSources() && sourceIds().length === 0) return "Select at least one verified chat connection.";
      if (!allSources() && sourceIds().some((id) => !sources().some((source) => source.id === id && source.workspace))) {
        return "Verify each selected chat connection before saving this Gauzy pairing.";
      }
    }
    return null;
  }

  async function save(event: SubmitEvent) {
    event.preventDefault();
    if (busy()) return;
    const invalid = validate();
    if (invalid) { setProblem(invalid); return; }
    setBusy(true);
    setProblem(null);
    const nextSettings = { ...settings() };
    for (const [key, value] of Object.entries(nextSettings)) {
      if (typeof value === "string") nextSettings[key] = value.trim();
    }
    if (props.provider === "gauzy") {
      if (allSources()) delete nextSettings.source_connection_ids;
      else nextSettings.source_connection_ids = sourceIds();
    }
    // Blank password fields mean keep the saved credential, never overwrite it.
    const changedSecrets = Object.fromEntries(Object.entries(secrets()).filter(([, value]) => value !== ""));
    try {
      const record = props.record
        ? await updateConnection(props.record.id, {
            revision: props.record.revision,
            label: label().trim(), settings: nextSettings,
            ...(Object.keys(changedSecrets).length ? { secrets: changedSecrets } : {}),
          }, controller.signal)
        : await addConnection({
            provider: props.provider, label: label().trim(), enabled: false,
            settings: nextSettings, secrets: changedSecrets,
          }, controller.signal);
      if (!active) return;
      setSecrets({});
      props.onSaved(record);
    } catch (error) {
      if (!active) return;
      setProblem(errorStatus(error) === 409
        ? "This connection changed or its workspace is already connected. Close this editor, refresh the list, and review the latest settings."
        : errorText(error));
    } finally {
      if (active) setBusy(false);
    }
  }

  return (
    <form class="panel connection-editor" onSubmit={(event) => void save(event)} autocomplete="off">
      <header class="panel-head">
        <h2 ref={heading} tabIndex={-1}>{props.record ? "Edit" : "Add"} {provider().name} connection</h2>
        <button class="btn" type="button" onClick={props.onCancel}>Cancel</button>
      </header>
      <div class="panel-body stack">
        <p class="muted">{props.record
          ? "Leave credential fields blank to keep the saved values. Saving verifies your changes and keeps the current enabled or disabled state."
          : "Saving verifies this connection without sending chat messages. It starts disabled so you can finish setup before enabling it."}</p>
        <label>Connection name
          <input required maxlength={120} value={label()} placeholder={`${provider().name} for the product team`}
            onInput={(event) => setLabel(event.currentTarget.value)} disabled={busy()} />
        </label>

        <Show when={props.provider === "slack"}>
          <Note>Use the bot token and signing secret from your Slack app. Verification discovers the workspace ID.
            After saving, copy this connection’s URLs into Slack and invite the installed bot to the channels it should receive.</Note>
        </Show>

        <Show when={props.provider === "discord"}>
          <Note>Install your bot in the server. Enable Message Content Intent in the Discord Developer Portal
            to receive ordinary channel messages; saving checks this setting. Without it, the connection supports interactions only.
            Copy the interactions URL after saving for commands and buttons.</Note>
          <div class="connection-fields">
            <label>Discord server ID
              <input required inputmode="numeric" pattern="[0-9]+" value={text("guild_id")}
                onInput={(event) => setText("guild_id", event.currentTarget.value)} disabled={busy()} />
              <span class="field-help">The server (guild) where you installed the bot.</span>
            </label>
            <label>Discord application public key
              <input required pattern="[0-9a-fA-F]{64}" spellcheck={false} value={text("public_key")}
                onInput={(event) => setText("public_key", event.currentTarget.value)} disabled={busy()} />
              <span class="field-help">The 64-character public key from your Discord application.</span>
            </label>
          </div>
        </Show>

        <Show when={props.provider === "gauzy"}>
          <Note>Create the Ever Async integration in your Gauzy organization first. Choose its projects and map
            each person using the chat provider, verified workspace ID, chat user ID, and Gauzy employee ID.
            Use the integration ID, key, and secret that Gauzy issues here.</Note>
          <div class="connection-fields">
            <label>Gauzy API URL
              <input required type="url" value={text("base_url")} placeholder="https://api.your-gauzy.example"
                onInput={(event) => setText("base_url", event.currentTarget.value)} disabled={busy()} />
              <span class="field-help">Use a Gauzy API address approved for this Async service.</span>
            </label>
            <label>Gauzy web app URL
              <input required type="url" value={text("app_base_url")} placeholder="https://app.your-gauzy.example"
                onInput={(event) => setText("app_base_url", event.currentTarget.value)} disabled={busy()} />
              <span class="field-help">Used for task links that people open.</span>
            </label>
            <label>Gauzy tenant ID
              <input required value={text("tenant_id")}
                onInput={(event) => setText("tenant_id", event.currentTarget.value)} disabled={busy()} />
              <span class="field-help">The tenant in Gauzy that owns this integration.</span>
            </label>
            <label>Gauzy organization ID
              <input required value={text("organization_id")}
                onInput={(event) => setText("organization_id", event.currentTarget.value)} disabled={busy()} />
            </label>
            <label>Gauzy integration ID
              <input required value={text("integration_id")}
                onInput={(event) => setText("integration_id", event.currentTarget.value)} disabled={busy()} />
            </label>
          </div>
          <fieldset class="connection-sources" disabled={busy()}>
            <legend>Source chat connections</legend>
            <label class="check"><input type="radio" name="source-scope" checked={!allSources()}
              onChange={() => setAllSources(false)} /> Selected connections</label>
            <label class="check"><input type="radio" name="source-scope" checked={allSources()}
              onChange={() => setAllSources(true)} /> All verified connections in this tenant</label>
            <Show when={allSources()} fallback={
              <div class="source-options">
                <Show when={sources().length > 0} fallback={<p class="muted">Add and verify a Slack or Discord connection first.</p>}>
                  <For each={sources()}>{(source) => (
                    <label class="source-option">
                      <input type="checkbox" checked={sourceIds().includes(source.id)} disabled={!source.workspace}
                        onChange={(event) => selectSource(source.id, event.currentTarget.checked)} />
                      <span><strong>{source.label}</strong><span class="field-help">
                        {CONNECTION_PROVIDERS[source.provider].name} · {source.workspace ?? "Verify this connection first"}
                        {source.enabled ? "" : " · disabled"}
                      </span></span>
                    </label>
                  )}</For>
                </Show>
              </div>
            }>
              <p class="field-help">Includes future verified Slack and Discord connections belonging to this tenant.</p>
            </Show>
          </fieldset>
        </Show>

        <fieldset class="connection-credentials" disabled={busy()}>
          <legend>Credentials</legend>
          <p class="field-help">Saved credentials are never returned to this page. Enter a replacement only when you want to change it.</p>
          <div class="connection-fields">
            <For each={provider().secrets}>{(field) => (
              <label>{field.label}
                <input type="password" autocomplete="new-password" spellcheck={false}
                  required={!secretSaved(field.key)} value={secrets()[field.key] ?? ""}
                  placeholder={secretSaved(field.key) ? "Saved; leave blank to keep" : "Enter credential"}
                  onInput={(event) => setSecrets({ ...secrets(), [field.key]: event.currentTarget.value })} />
                <span class="field-help">{secretSaved(field.key) ? "Credential saved" : "Required for this connection"}</span>
              </label>
            )}</For>
          </div>
        </fieldset>
        <Show when={problem()}>{(message) => <div role="alert"><Note tone="error">{message()}</Note></div>}</Show>
        <div class="row">
          <button class="btn primary" type="submit" disabled={busy()}>{busy() ? "Saving…" : "Save connection"}</button>
          <button class="btn" type="button" onClick={props.onCancel}>Cancel</button>
        </div>
      </div>
    </form>
  );
}
