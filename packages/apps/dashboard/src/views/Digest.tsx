import { createResource, createSignal, For, Show } from "solid-js";
import { errorStatus, errorText, fetchDigest, sendDigest } from "../api";
import { Icon } from "../icons";
import { FetchError, Panel, safe, toast } from "../ui";

const TILES = [
  { key: "events_seen", label: "Messages observed" },
  { key: "nudges_sent", label: "Private nudges sent" },
  { key: "context_items_attached", label: "Context links attached" },
] as const;

const RANGES = [7, 30] as const;

export default function Digest() {
  const [days, setDays] = createSignal<number>(RANGES[0]);
  const [digest, { refetch }] = createResource(days, fetchDigest);
  const [sending, setSending] = createSignal(false);

  async function send() {
    setSending(true);
    try {
      await sendDigest();
      toast("success", "Digest accepted for delivery.");
    } catch (e) {
      // 502 means a channel or notify provider refused it — worth quoting.
      const status = errorStatus(e);
      toast(
        "error",
        status === 502
          ? `Delivery failed at the provider — ${errorText(e)}`
          : `Send failed — ${errorText(e)}`,
      );
    } finally {
      setSending(false);
    }
  }

  return (
    <>
      <Panel
        title="Value proof"
        actions={
          <>
            <div class="seg">
              <For each={RANGES}>
                {(r) => (
                  <button
                    type="button"
                    aria-pressed={days() === r}
                    onClick={() => setDays(r)}
                  >
                    {r} days
                  </button>
                )}
              </For>
            </div>
            <button class="btn" type="button" onClick={() => void refetch()} disabled={digest.loading}>
              <Icon name="refresh" size={16} />
              Refresh
            </button>
            <button class="btn primary" type="button" onClick={() => void send()} disabled={sending()}>
              <Icon name="send" size={16} />
              {sending() ? "Sending…" : "Send now"}
            </button>
          </>
        }
      >
        <div class="panel-body stack">
          <Show
            when={!digest.error}
            fallback={<FetchError what="the digest counters" error={digest.error} />}
          >
            <div class="tiles">
              <For each={TILES}>
                {(t) => (
                  <div class="tile">
                    <div class="eyebrow">{t.label}</div>
                    <div class="num">{digest.loading ? "…" : (safe(digest)?.[t.key] ?? "—")}</div>
                  </div>
                )}
              </For>
            </div>
          </Show>
          <p class="hint">
            “Send now” posts one digest immediately to the recipients configured under{" "}
            <code>[digest]</code> in <code>everasync.toml</code>, on top of the scheduled run.
          </p>
        </div>
      </Panel>
    </>
  );
}
