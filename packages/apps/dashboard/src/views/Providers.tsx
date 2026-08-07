import { createMemo, createResource, createSignal, For, Match, Show, Switch } from "solid-js";
import { copyText, errorStatus, errorText, fetchModels, fetchStatus, type ModelInfo } from "../api";
import { Icon } from "../icons";
import { Empty, FetchError, Loading, Note, Panel, safe, toast } from "../ui";

function snippet(id: string): string {
  return `model = "${id}"`;
}

export default function Providers() {
  const [plugins] = createResource(fetchStatus);
  const [models, { refetch }] = createResource(fetchModels);
  const [query, setQuery] = createSignal("");

  const llm = () => (safe(plugins) ?? []).find((p) => p.kind === "llm");
  const catalog = (): ModelInfo[] => safe(models) ?? [];
  /** A 502 is the provider itself failing — not the same thing as no provider. */
  const providerError = () => (errorStatus(models.error) === 502 ? errorText(models.error) : null);

  const matches = createMemo<ModelInfo[]>(() => {
    const q = query().trim().toLowerCase();
    const all = catalog();
    if (!q) return all;
    return all.filter(
      (m) => m.id.toLowerCase().includes(q) || (m.name ?? "").toLowerCase().includes(q),
    );
  });

  async function copy(id: string) {
    if (await copyText(snippet(id))) toast("success", `Copied ${snippet(id)}`);
    else toast("error", "Clipboard unavailable — select and copy the snippet manually.");
  }

  return (
    <>
      <Panel title="Active provider">
        <div class="panel-body stack">
          <Switch>
            <Match when={plugins.loading}>
              <span class="muted">Loading provider…</span>
            </Match>
            <Match when={plugins.error}>
              <FetchError what="the provider status" error={plugins.error} />
            </Match>
            <Match when={llm()}>
              {(provider) => (
                <div class="row-meta">
                  <span>
                    id <code>{provider().id}</code>
                  </span>
                  <span>name {provider().name}</span>
                  <span>version {provider().version}</span>
                  <span>
                    model <code>{provider().model ?? "not set"}</code>
                  </span>
                </div>
              )}
            </Match>
            <Match when={!llm()}>
              <Note tone="warn">
                <strong>No LLM provider is configured.</strong> Ever Async still runs — the
                rule-based classifier handles the clear cases — but the ambiguous middle and
                rewrite suggestions need a provider. Add an <code>[llm]</code> section to{" "}
                <code>everasync.toml</code> and restart the server.
              </Note>
            </Match>
          </Switch>
          <p class="hint">
            This picker is read-only: model selection lives in <code>everasync.toml</code>, not in
            the API. Copy a model id below into your config and restart the server to switch.
          </p>
        </div>
      </Panel>

      <Panel
        title="Selectable models"
        actions={
          <>
            <Show when={catalog().length > 0}>
              <div class="search">
                <Icon name="search" size={16} />
                <input
                  type="search"
                  placeholder="Filter by model id or name"
                  value={query()}
                  onInput={(e) => setQuery(e.currentTarget.value)}
                  aria-label="Filter models"
                />
              </div>
            </Show>
            <button class="btn" type="button" onClick={() => void refetch()} disabled={models.loading}>
              <Icon name="refresh" size={16} />
              Refresh
            </button>
          </>
        }
      >
        <Switch>
          <Match when={models.loading}>
            <Loading what="models" />
          </Match>
          <Match when={providerError()}>
            {(message) => (
              <div class="panel-body">
                <Note tone="error">
                  <strong>The provider returned an error (HTTP 502).</strong>
                  <pre>{message()}</pre>
                </Note>
              </div>
            )}
          </Match>
          <Match when={models.error}>
            <div class="panel-body">
              <FetchError what="the model catalog" error={models.error} />
            </div>
          </Match>
          <Match when={catalog().length === 0 && !llm()}>
            <Empty>
              No models to list, because no LLM provider is configured. Configure{" "}
              <code>[llm]</code> in <code>everasync.toml</code> first.
            </Empty>
          </Match>
          <Match when={catalog().length === 0}>
            <Empty>
              This provider publishes no model catalog. Set <code>model</code> in its{" "}
              <code>[llm]</code> section by hand.
            </Empty>
          </Match>
          <Match when={matches().length === 0}>
            <Empty>No model matches “{query()}”.</Empty>
          </Match>
          <Match when={matches().length > 0}>
            <ul class="rows">
              <For each={matches()}>
                {(m) => (
                  <li>
                    <div class="row-main">
                      <span class="row-title mono">{m.id}</span>
                      <div class="row-meta">
                        <Show when={m.name && m.name !== m.id}>
                          <span>{m.name}</span>
                        </Show>
                        <Show when={m.context_length}>
                          {(len) => <span>{len().toLocaleString()} token context</span>}
                        </Show>
                        <Show when={m.pricing}>{(p) => <span>{p()}</span>}</Show>
                      </div>
                    </div>
                    <div class="row-actions">
                      <button
                        class="btn"
                        type="button"
                        onClick={() => void copy(m.id)}
                        title={`Copy ${snippet(m.id)}`}
                      >
                        <Icon name="copy" size={16} />
                        Copy config
                      </button>
                    </div>
                  </li>
                )}
              </For>
            </ul>
          </Match>
        </Switch>
      </Panel>
    </>
  );
}
