import { createResource, createSignal, For, type Component } from "solid-js";
import { Dynamic } from "solid-js/web";
import { fetchHealth } from "./api";
import { Icon, type IconName } from "./icons";
import { loadCollapsed, saveCollapsed, theme, toggleTheme } from "./theme";
import { ToastHost } from "./ui";
import Status from "./views/Status";
import Providers from "./views/Providers";
import Policies from "./views/Policies";
import Digest from "./views/Digest";
import Charter from "./views/Charter";

interface NavEntry {
  id: string;
  label: string;
  icon: IconName;
  component: Component;
}

const NAV: NavEntry[] = [
  { id: "status", label: "Status", icon: "status", component: Status },
  { id: "providers", label: "AI Providers", icon: "providers", component: Providers },
  { id: "policies", label: "Policies", icon: "policies", component: Policies },
  { id: "digest", label: "Digest", icon: "digest", component: Digest },
  { id: "charter", label: "Charter", icon: "charter", component: Charter },
];

export default function App() {
  const [viewId, setViewId] = createSignal(NAV[0].id);
  const [collapsed, setCollapsed] = createSignal(loadCollapsed());
  const [healthy] = createResource(fetchHealth);

  const active = (): NavEntry => NAV.find((n) => n.id === viewId()) ?? NAV[0];

  const toggleSidebar = () => {
    const next = !collapsed();
    setCollapsed(next);
    saveCollapsed(next);
  };

  return (
    <div class="shell" classList={{ collapsed: collapsed() }}>
      <aside class="sidebar">
        <div class="sidebar-head">
          <span class="brand-mark" aria-hidden="true">
            EA
          </span>
          <span class="brand-name">
            Ever <span>Async</span>
          </span>
        </div>
        <nav aria-label="Views">
          <For each={NAV}>
            {(entry) => (
              <button
                class="nav-item"
                type="button"
                aria-current={viewId() === entry.id ? "page" : undefined}
                title={entry.label}
                onClick={() => setViewId(entry.id)}
              >
                <Icon name={entry.icon} />
                <span>{entry.label}</span>
              </button>
            )}
          </For>
        </nav>
        <div class="sidebar-foot">Source → Ever Async → Target</div>
      </aside>

      <div class="main">
        <header class="topbar">
          <button
            class="btn icon-only"
            type="button"
            onClick={toggleSidebar}
            aria-label={collapsed() ? "Expand sidebar" : "Collapse sidebar"}
            title={collapsed() ? "Expand sidebar" : "Collapse sidebar"}
          >
            <Icon name="panel" size={16} />
          </button>
          <h1>{active().label}</h1>
          <span class="pill" title="GET /healthz">
            <span
              class="dot"
              classList={{ ok: healthy() === true, bad: healthy() === false }}
              aria-hidden="true"
            />
            {healthy.loading ? "checking…" : healthy() ? "server healthy" : "server unreachable"}
          </span>
          <button
            class="btn icon-only"
            type="button"
            onClick={toggleTheme}
            aria-label={`Switch to ${theme() === "dark" ? "light" : "dark"} theme`}
            title={`Switch to ${theme() === "dark" ? "light" : "dark"} theme`}
          >
            <Icon name={theme() === "dark" ? "sun" : "moon"} size={16} />
          </button>
        </header>

        <main class="content">
          <div class="content-inner">
            <Dynamic component={active().component} />
          </div>
        </main>
      </div>

      <ToastHost />
    </div>
  );
}
