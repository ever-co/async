import { createResource, createSignal, Show } from "solid-js";
import { fetchDigest } from "../api";

const TILES = [
  { key: "events_seen", label: "Messages observed" },
  { key: "nudges_sent", label: "Private nudges sent" },
  { key: "context_items_attached", label: "Context links attached" },
] as const;

export default function Digest() {
  const [days, setDays] = createSignal<7 | 30>(7);
  const [digest] = createResource(days, fetchDigest);

  return (
    <section>
      <header class="view-head">
        <h1>Digest</h1>
        <div class="seg">
          <button classList={{ active: days() === 7 }} onClick={() => setDays(7)}>
            7 days
          </button>
          <button classList={{ active: days() === 30 }} onClick={() => setDays(30)}>
            30 days
          </button>
        </div>
      </header>
      <Show when={digest.error}>
        <p class="error">Failed to load digest — is the server running on :8100?</p>
      </Show>
      <div class="tiles">
        {TILES.map((t) => (
          <div class="tile">
            <div class="num">{digest()?.[t.key] ?? "—"}</div>
            <div class="label">{t.label}</div>
          </div>
        ))}
      </div>
    </section>
  );
}
