import { createResource, For, Match, Switch } from "solid-js";
import { fetchStatus, type PluginKind } from "../api";
import { Icon } from "../icons";
import { Empty, FetchError, Loading, Panel, safe } from "../ui";

const KINDS: { kind: PluginKind; label: string }[] = [
  { kind: "channel", label: "Channels" },
  { kind: "connector", label: "Connectors" },
  { kind: "llm", label: "LLM providers" },
  { kind: "notify", label: "Notifiers" },
];

export default function Status() {
  const [plugins, { refetch }] = createResource(fetchStatus);
  const list = () => safe(plugins) ?? [];

  return (
    <>
      <div class="tiles">
        <For each={KINDS}>
          {(k) => (
            <div class="tile">
              <div class="eyebrow">{k.label}</div>
              <div class="num">{plugins.loading ? "—" : list().filter((p) => p.kind === k.kind).length}</div>
            </div>
          )}
        </For>
      </div>

      <Panel
        title="Registered plugins"
        actions={
          <button class="btn" type="button" onClick={() => void refetch()} disabled={plugins.loading}>
            <Icon name="refresh" size={16} />
            Refresh
          </button>
        }
      >
        <Switch>
          <Match when={plugins.loading}>
            <Loading what="plugins" />
          </Match>
          <Match when={plugins.error}>
            <div class="panel-body">
              <FetchError what="the plugin inventory" error={plugins.error} />
            </div>
          </Match>
          <Match when={list().length === 0}>
            <Empty>No plugins registered — check the plugin sections in everasync.toml.</Empty>
          </Match>
          <Match when={list().length > 0}>
            <div class="scroll-x">
              <table>
                <thead>
                  <tr>
                    <th>ID</th>
                    <th>Kind</th>
                    <th>Name</th>
                    <th>Model</th>
                    <th>Version</th>
                  </tr>
                </thead>
                <tbody>
                  <For each={list()}>
                    {(p) => (
                      <tr>
                        <td>
                          <code>{p.id}</code>
                        </td>
                        <td>
                          <span class={`badge ${p.kind}`}>{p.kind}</span>
                        </td>
                        <td>{p.name}</td>
                        <td>{p.model ? <code>{p.model}</code> : <span class="hint">—</span>}</td>
                        <td class="hint">{p.version}</td>
                      </tr>
                    )}
                  </For>
                </tbody>
              </table>
            </div>
          </Match>
        </Switch>
      </Panel>
    </>
  );
}
