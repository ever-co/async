import {
  createEffect,
  createResource,
  createSignal,
  For,
  Match,
  onCleanup,
  Show,
  Switch,
  type Component,
} from "solid-js";
import { Dynamic } from "solid-js/web";
import {
  clearToken,
  errorStatus,
  fetchAuthMode,
  fetchHealth,
  fetchMe,
  highestRole,
  onSessionExpired,
  storedToken,
  type AuthModeInfo,
  type Principal,
} from "./api";
import { Icon, type IconName } from "./icons";
import { loadCollapsed, saveCollapsed, theme, toggleTheme } from "./theme";
import { FetchError, Loading, safe, toast, ToastHost } from "./ui";
import Login from "./views/Login";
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

/** What one boot pass learned: the mode the server is in, and — when it wants
 *  a credential and we already hold a working one — who we are. */
interface Boot {
  auth: AuthModeInfo;
  principal: Principal | null;
}

/** Ask the server whether anyone has to sign in, then try the stored token.
 *
 *  A token that no longer works is dropped here rather than left to fail on
 *  the first view's fetch, so the operator sees the login card instead of five
 *  identical 401 toasts. */
async function boot(): Promise<Boot> {
  let auth: AuthModeInfo;
  try {
    auth = await fetchAuthMode();
  } catch (e) {
    // A server that answered something unusable is a real error and gets said
    // out loud. A server that did not answer at all is just down — and a
    // dashboard that refuses to render at all when the API is down is a worse
    // experience than the one this replaced, so fall back to the open shell.
    // Its views will each report the outage, the health pill will say so, and
    // the first 401 after the server returns re-runs this and asks for a
    // credential then.
    if (errorStatus(e) !== null) throw e;
    auth = { mode: "local_trusted", supports_login: false, provider: null };
  }
  if (auth.mode !== "authenticated" || !storedToken()) {
    return { auth, principal: null };
  }
  try {
    return { auth, principal: await fetchMe() };
  } catch {
    // `fetchMe` already cleared the token on a 401; anything else (a blip, a
    // restart mid-load) is treated the same way — ask for a credential rather
    // than guess that the old one is still good.
    clearToken();
    return { auth, principal: null };
  }
}

export default function App() {
  const [viewId, setViewId] = createSignal(NAV[0].id);
  const [collapsed, setCollapsed] = createSignal(loadCollapsed());
  const [healthy] = createResource(fetchHealth);
  const [session, { refetch: retryBoot }] = createResource(boot);
  const [principal, setPrincipal] = createSignal<Principal | null>(null);

  // Seed from the boot pass; later logins and sign-outs write it directly.
  createEffect(() => {
    const loaded = safe(session);
    if (loaded) setPrincipal(loaded.principal);
  });

  // Any 401, from any view, ends the session. The token is already gone by the
  // time this runs (api.ts clears it); this is the UI half of that.
  onCleanup(
    onSessionExpired(() => {
      // Guard the toast, not the state: several views can 401 at once, and one
      // expiry should not stack five identical messages.
      if (principal()) toast("error", "Your session ended — sign in again.");
      setPrincipal(null);
      // Re-read the mode. Normally it says what it said before and the login
      // card appears; it also covers the two cases where the first answer is
      // stale — the server was down at boot, or auth was turned on since.
      void retryBoot();
    }),
  );

  /** True only when the server enforces credentials AND we have none. */
  const locked = (): boolean => {
    const loaded = safe(session);
    return loaded?.auth.mode === "authenticated" && principal() === null;
  };

  const active = (): NavEntry => NAV.find((n) => n.id === viewId()) ?? NAV[0];

  const toggleSidebar = () => {
    const next = !collapsed();
    setCollapsed(next);
    saveCollapsed(next);
  };

  const signOut = () => {
    clearToken();
    setPrincipal(null);
    toast("success", "Signed out.");
  };

  return (
    <Switch>
      {/* Until the mode is known, render neither the app nor a login card:
          guessing either way flashes the wrong UI at every operator. */}
      <Match when={session.loading}>
        <div class="auth-screen">
          <Loading what="the dashboard" />
        </div>
      </Match>

      <Match when={session.error}>
        <div class="auth-screen">
          <div class="auth-card">
            <FetchError what="the server's auth mode" error={session.error} />
            <button class="btn primary" type="button" onClick={() => void retryBoot()}>
              <Icon name="refresh" size={16} />
              Try again
            </button>
          </div>
        </div>
      </Match>

      <Match when={locked()}>
        <>
          {/* `locked()` is only true once the resource has resolved, so this
              `Show` always has its value — it is how the type is narrowed. */}
          <Show when={safe(session)}>
            {(loaded) => <Login auth={loaded().auth} onSignedIn={setPrincipal} />}
          </Show>
          <ToastHost />
        </>
      </Match>

      <Match when={!locked()}>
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
                {healthy.loading
                  ? "checking…"
                  : healthy()
                    ? "server healthy"
                    : "server unreachable"}
              </span>

              {/* Nothing to show in local_trusted mode: there is no account to
                  be signed in as, and no session to end. */}
              <Show when={principal()}>
                {(who) => (
                  <>
                    <span class="pill user" title={`Role: ${highestRole(who())}`}>
                      <Icon name="user" size={14} />
                      {who().user_id}
                    </span>
                    <button
                      class="btn icon-only"
                      type="button"
                      onClick={signOut}
                      aria-label="Sign out"
                      title="Sign out"
                    >
                      <Icon name="signout" size={16} />
                    </button>
                  </>
                )}
              </Show>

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
      </Match>
    </Switch>
  );
}
