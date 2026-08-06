import { createSignal } from "solid-js";
import type { ChannelPolicy, Sensitivity } from "../api";
import { DEFAULT_POLICY, loadPolicy, savePolicy } from "../api";

export default function Policies() {
  const [channel, setChannel] = createSignal("slack");
  const [conversation, setConversation] = createSignal("");
  const [policy, setPolicy] = createSignal<ChannelPolicy>({ ...DEFAULT_POLICY });
  const [note, setNote] = createSignal("");
  const [busy, setBusy] = createSignal(false);

  const set = <K extends keyof ChannelPolicy>(key: K, value: ChannelPolicy[K]) =>
    setPolicy({ ...policy(), [key]: value });

  const num = (raw: string, fallback: number) => {
    const n = Number(raw);
    return Number.isFinite(n) ? n : fallback;
  };

  async function load() {
    setBusy(true);
    setNote("");
    try {
      const stored = await loadPolicy(channel(), conversation());
      setPolicy(stored ?? { ...DEFAULT_POLICY });
      setNote(stored ? "Loaded stored policy." : "No stored policy — showing defaults.");
    } catch (e) {
      setNote(`Load failed: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setBusy(false);
    }
  }

  async function save() {
    setBusy(true);
    setNote("");
    try {
      await savePolicy(channel(), conversation(), policy());
      setNote("Policy saved.");
    } catch (e) {
      setNote(`Save failed: ${e instanceof Error ? e.message : String(e)}`);
    } finally {
      setBusy(false);
    }
  }

  return (
    <section>
      <header class="view-head">
        <h1>Policies</h1>
      </header>
      <div class="panel form">
        <div class="row">
          <label>
            Channel
            <input
              value={channel()}
              placeholder="slack"
              onInput={(e) => setChannel(e.currentTarget.value)}
            />
          </label>
          <label>
            Conversation
            <input
              value={conversation()}
              placeholder="C0123456789"
              onInput={(e) => setConversation(e.currentTarget.value)}
            />
          </label>
          <button class="primary" disabled={busy() || !channel() || !conversation()} onClick={load}>
            Load
          </button>
        </div>
        <hr />
        <div class="row">
          <label class="check">
            <input
              type="checkbox"
              checked={policy().enabled}
              onChange={(e) => set("enabled", e.currentTarget.checked)}
            />
            Enabled
          </label>
          <label>
            Sensitivity
            <select
              value={policy().sensitivity}
              onChange={(e) => set("sensitivity", e.currentTarget.value as Sensitivity)}
            >
              <option value="conservative">conservative</option>
              <option value="balanced">balanced</option>
              <option value="high">high</option>
            </select>
          </label>
          <label>
            Nudge delay (secs)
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
        <div class="row">
          <button class="primary" disabled={busy() || !channel() || !conversation()} onClick={save}>
            Save
          </button>
          <span class="muted">{note()}</span>
        </div>
      </div>
    </section>
  );
}
