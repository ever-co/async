import { createResource, createSignal, For, onCleanup, Show } from "solid-js";
import type { ChannelPolicy, Sensitivity } from "../api";
import { DEFAULT_POLICY, errorText, fetchConnections, loadPolicy, savePolicy } from "../api";
import { CONNECTION_PROVIDERS } from "../connections";
import { FetchError, Loading, Note, Panel, safe, toast } from "../ui";

const SENSITIVITIES: Sensitivity[] = ["conservative", "balanced", "high"];

export default function Policies(props: { connectionsEnabled?: boolean }) {
  const controller = new AbortController();
  let active = true;
  onCleanup(() => { active = false; controller.abort(); });
  const [connections, { refetch }] = createResource(
    () => props.connectionsEnabled,
    () => fetchConnections(controller.signal),
  );
  const chatConnections = () => (safe(connections) ?? []).filter((record) => record.provider !== "gauzy" && record.workspace);
  const [channel, setChannel] = createSignal(props.connectionsEnabled ? "" : "slack");
  const [conversation, setConversation] = createSignal("");
  const [policy, setPolicy] = createSignal<ChannelPolicy>({ ...DEFAULT_POLICY });
  const [origin, setOrigin] = createSignal("Showing built-in defaults — nothing loaded yet.");
  const [busy, setBusy] = createSignal(false);

  const ready = () => conversation().trim() !== "" && (props.connectionsEnabled
    ? chatConnections().some((record) => record.id === channel())
    : channel().trim() !== "");

  function changeChannel(value: string) {
    setChannel(value);
    setConversation("");
    setPolicy({ ...DEFAULT_POLICY });
    setOrigin("Showing built-in defaults — nothing loaded yet.");
  }

  const set = <K extends keyof ChannelPolicy>(key: K, value: ChannelPolicy[K]) =>
    setPolicy({ ...policy(), [key]: value });

  const num = (raw: string, fallback: number): number => {
    const n = Number(raw);
    return Number.isFinite(n) ? n : fallback;
  };

  async function load() {
    if (busy() || !ready()) return;
    setBusy(true);
    try {
      const stored = await loadPolicy(channel().trim(), conversation().trim(), controller.signal);
      if (!active) return;
      // Spread over the defaults so a policy stored before a field existed
      // still populates every control.
      setPolicy(stored ? { ...DEFAULT_POLICY, ...stored } : { ...DEFAULT_POLICY });
      setOrigin(
        stored
          ? `Loaded the stored policy for ${channel()} / ${conversation()}.`
          : `No stored policy for ${channel()} / ${conversation()} — showing defaults.`,
      );
      toast("success", stored ? "Policy loaded." : "No stored policy — defaults shown.");
    } catch (e) {
      if (!active) return;
      setOrigin(`Load failed: ${errorText(e)}`);
      toast("error", `Load failed — ${errorText(e)}`);
    } finally {
      if (active) setBusy(false);
    }
  }

  async function save() {
    if (busy() || !ready()) return;
    setBusy(true);
    try {
      await savePolicy(channel().trim(), conversation().trim(), policy(), controller.signal);
      if (!active) return;
      setOrigin(`Saved the policy for ${channel()} / ${conversation()}.`);
      toast("success", "Policy saved.");
    } catch (e) {
      if (!active) return;
      setOrigin(`Save failed: ${errorText(e)}`);
      toast("error", `Save failed — ${errorText(e)}`);
    } finally {
      if (active) setBusy(false);
    }
  }

  return (
    <div class="policies-view">
      <Panel title="Conversation">
        <div class="panel-body stack">
          <Show when={props.connectionsEnabled}>
            <p class="hint">Select the saved chat connection and enter its conversation ID. Policies are scoped to that connection in the current tenant. You can configure a disabled connection before enabling it.</p>
            <Show when={connections.loading}><Loading what="chat connections" /></Show>
            <Show when={connections.error}>
              <FetchError what="chat connections" error={connections.error} />
              <button class="btn" type="button" onClick={() => void refetch()}>Try again</button>
            </Show>
            <Show when={!connections.loading && !connections.error && chatConnections().length === 0}>
              <Note>Add and verify a Slack or Discord connection in Connections first.</Note>
            </Show>
          </Show>
          <div class="row">
            <Show when={props.connectionsEnabled} fallback={
              <label>Channel
                <input value={channel()} placeholder="slack" disabled={busy()}
                  onInput={(e) => changeChannel(e.currentTarget.value)} />
              </label>
            }>
              <label>Chat connection
                <select value={channel()} disabled={busy() || connections.loading || !!connections.error}
                  onChange={(e) => changeChannel(e.currentTarget.value)}>
                  <option value="">Select a connection</option>
                  <For each={chatConnections()}>{(record) => (
                    <option value={record.id}>{record.label} · {CONNECTION_PROVIDERS[record.provider].name} · {record.workspace}</option>
                  )}</For>
                </select>
              </label>
            </Show>
            <label>
              Conversation
              <input
                value={conversation()}
                disabled={busy()}
                placeholder="C0123456789"
                onInput={(e) => setConversation(e.currentTarget.value)}
              />
            </label>
            <button class="btn" type="button" disabled={busy() || !ready()} onClick={() => void load()}>
              Load
            </button>
          </div>
          <p class="hint">{origin()}</p>
        </div>
      </Panel>

      <Panel title="Behaviour">
        <div class="panel-body stack">
          <div class="row">
            <label class="check">
              <input
                type="checkbox"
                checked={policy().enabled}
                onChange={(e) => set("enabled", e.currentTarget.checked)}
              />
              Enabled
            </label>
            <label class="check">
              <input
                type="checkbox"
                checked={policy().unfurl_links}
                onChange={(e) => set("unfurl_links", e.currentTarget.checked)}
              />
              Unfurl links
            </label>
          </div>
          <p class="hint">
            Unfurling enriches links the author already posted with live connector status — whether
            the PR is approved or the ticket is blocked, not just its title.
          </p>
          <div class="row">
            <label>
              Sensitivity
              <select
                value={policy().sensitivity}
                onChange={(e) => set("sensitivity", e.currentTarget.value as Sensitivity)}
              >
                {SENSITIVITIES.map((s) => (
                  <option value={s}>{s}</option>
                ))}
              </select>
            </label>
            <label>
              Nudge delay (seconds)
              <input
                type="number"
                min="0"
                step="1"
                value={policy().nudge_delay_secs}
                onInput={(e) => set("nudge_delay_secs", num(e.currentTarget.value, 150))}
              />
            </label>
            <label>
              Min confidence
              <input
                type="number"
                min="0"
                max="1"
                step="0.05"
                value={policy().min_confidence}
                onInput={(e) => set("min_confidence", num(e.currentTarget.value, 0.7))}
              />
            </label>
          </div>
          <Show when={policy().quiet_hours}>
            {(hours) => (
              <Note>
                Quiet hours <code>{hours().start}</code>–<code>{hours().end}</code> UTC are stored
                for this conversation and are preserved on save. Edit them in{" "}
                <code>everasync.toml</code>.
              </Note>
            )}
          </Show>
          <div class="row">
            <button
              class="btn primary"
              type="button"
              disabled={busy() || !ready()}
              onClick={() => void save()}
            >
              Save policy
            </button>
          </div>
        </div>
      </Panel>
    </div>
  );
}
