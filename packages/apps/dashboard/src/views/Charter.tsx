import { createResource, For, Show } from "solid-js";
import { fetchCharter } from "../api";

export default function Charter() {
  const [rules] = createResource(fetchCharter);

  return (
    <section>
      <header class="view-head">
        <h1>Charter</h1>
      </header>
      <p class="muted">The team's own async-communication rules — every nudge cites them.</p>
      <Show when={rules.error}>
        <p class="error">Failed to load charter — is the server running on :8100?</p>
      </Show>
      <Show when={rules()}>
        {(list) => (
          <ol class="charter">
            <For each={list()} fallback={<li class="muted">No rules configured.</li>}>
              {(rule) => <li>{rule}</li>}
            </For>
          </ol>
        )}
      </Show>
    </section>
  );
}
