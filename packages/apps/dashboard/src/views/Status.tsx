import { createResource, For, Show } from "solid-js";
import { fetchHealth, fetchStatus } from "../api";

export default function Status() {
  const [plugins] = createResource(fetchStatus);
  const [healthy] = createResource(fetchHealth);

  return (
    <section>
      <header class="view-head">
        <h1>Status</h1>
        <span class="health">
          <span
            classList={{ dot: true, ok: healthy() === true, bad: healthy() === false }}
            aria-hidden="true"
          />
          {healthy.loading ? "checking…" : healthy() ? "server healthy" : "server unreachable"}
        </span>
      </header>
      <Show when={plugins.error}>
        <p class="error">Failed to load status — is the server running on :8100?</p>
      </Show>
      <Show when={plugins()}>
        {(list) => (
          <div class="panel scroll-x">
            <table>
              <thead>
                <tr>
                  <th>ID</th>
                  <th>Kind</th>
                  <th>Name</th>
                  <th>Version</th>
                </tr>
              </thead>
              <tbody>
                <For
                  each={list()}
                  fallback={
                    <tr>
                      <td colspan="4" class="muted">
                        No plugins registered.
                      </td>
                    </tr>
                  }
                >
                  {(p) => (
                    <tr>
                      <td>
                        <code>{p.id}</code>
                      </td>
                      <td>
                        <span class="badge">{p.kind}</span>
                      </td>
                      <td>{p.name}</td>
                      <td class="muted">{p.version}</td>
                    </tr>
                  )}
                </For>
              </tbody>
            </table>
          </div>
        )}
      </Show>
    </section>
  );
}
