import { createSignal, For } from "solid-js";
import { Dynamic } from "solid-js/web";
import Status from "./views/Status";
import Policies from "./views/Policies";
import Digest from "./views/Digest";
import Charter from "./views/Charter";

const VIEWS = [
  { id: "status", label: "Status", component: Status },
  { id: "policies", label: "Policies", component: Policies },
  { id: "digest", label: "Digest", component: Digest },
  { id: "charter", label: "Charter", component: Charter },
];

export default function App() {
  const [view, setView] = createSignal("status");
  const active = () => VIEWS.find((v) => v.id === view()) ?? VIEWS[0];

  return (
    <div class="shell">
      <aside>
        <div class="brand">
          Ever <span>Async</span>
        </div>
        <nav>
          <For each={VIEWS}>
            {(v) => (
              <button classList={{ active: view() === v.id }} onClick={() => setView(v.id)}>
                {v.label}
              </button>
            )}
          </For>
        </nav>
        <footer>Source → Ever Async → Target</footer>
      </aside>
      <main>
        <Dynamic component={active().component} />
      </main>
    </div>
  );
}
