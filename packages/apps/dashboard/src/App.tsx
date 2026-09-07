import {
  createEffect,
  createResource,
  createSignal,
  For,
  Match,
  onCleanup,
  onMount,
  Show,
  Switch,
  type Component,
} from "solid-js";
import { Dynamic } from "solid-js/web";
import {
  adoptToken,
  clearToken,
  errorStatus,
  fetchAuthMode,
  fetchHealth,
  fetchMe,
  highestRole,
  normalizeAuthMode,
  onSessionExpired,
  storedToken,
  takeOAuthHandoff,
  type AuthModeInfo,
  type Principal,
} from "./api";
import { Icon, type IconName } from "./icons";
import TenantSwitcher from "./TenantSwitcher";
import { loadCollapsed, saveCollapsed, theme, toggleTheme } from "./theme";
import { FetchError, Loading, safe, toast, ToastHost } from "./ui";
import Login from "./views/Login";
import Status from "./views/Status";
import Providers from "./views/Providers";
import Policies from "./views/Policies";
import Digest from "./views/Digest";
import Charter from "./views/Charter";
import Connections, { type ConnectionsProps } from "./views/Connections";

interface NavEntry {
  id: string;
  label: string;
  icon: IconName;
  component: Component<ConnectionsProps>;
}

const NAV: NavEntry[] = [
  { id: "status", label: "Status", icon: "status", component: Status },
  { id: "connections", label: "Connections", icon: "connections", component: Connections },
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
  /** Why an SSO round trip came back empty-handed, when it did. */
  notice: string | null;
}

/** Ask the server whether anyone has to sign in, then try the stored token.
 *
 *  A token that no longer works is dropped here rather than left to fail on
 *  the first view's fetch, so the operator sees the login card instead of five
 *  identical 401 toasts. */
async function boot(): Promise<Boot> {
  // Read this before anything can navigate: it also scrubs the address bar.
  const handoff = takeOAuthHandoff();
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
    auth = normalizeAuthMode(null);
  }
  if (auth.mode !== "authenticated") {
    return { auth, principal: null, notice: null };
  }
  if (handoff.token) {
    try {
      return { auth, principal: await adoptToken(handoff.token), notice: null };
    } catch {
      // Fall through to the stored token, then to the sign-in screen.
    }
  }
  const notice = handoff.problem === null ? null : `Sign-in did not complete — ${handoff.problem}`;
  if (!storedToken()) {
    return { auth, principal: null, notice };
  }
  try {
    return { auth, principal: await fetchMe(), notice: null };
  } catch {
    // `fetchMe` already cleared the token on a 401; anything else (a blip, a
    // restart mid-load) is treated the same way — ask for a credential rather
    // than guess that the old one is still good.
    clearToken();
    return { auth, principal: null, notice };
  }
}

export default function App() {
  const fromHash = () => NAV.find((entry) => `#${entry.id}` === window.location.hash)?.id ?? NAV[0].id;
  const [viewId, setViewId] = createSignal(fromHash());
  onMount(() => {
    const changed = () => setViewId(fromHash());
    window.addEventListener("hashchange", changed);
    onCleanup(() => window.removeEventListener("hashchange", changed));
  });
  const [collapsed, setCollapsed] = createSignal(loadCollapsed());
  const [healthy] = createResource(fetchHealth);
  const [session, { refetch: retryBoot }] = createResource(boot);
  const [principal, setPrincipal] = createSignal<Principal | null>(null);
  // Bumped when the data underneath every view changes tenant. Views hold their
  // own resources, so the honest way to reload all of them is to remount the
  // one on screen and let the rest fetch fresh when they are next opened.
  const [epoch, setEpoch] = createSignal(1);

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

  /** A new tenant means every row on screen belongs to someone else now. */
  const onSwitched = (next: Principal) => {
    setPrincipal(next);
    setEpoch(epoch() + 1);
  };

  /** How the caller proved who they are — `null` when nothing is enforced. */
  const providerId = (): string | null => safe(session)?.auth.provider ?? null;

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
            {(loaded) => (
              <Login
                auth={loaded().auth}
                notice={loaded().notice}
                onSignedIn={setPrincipal}
              />
            )}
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
                ever <span>async</span>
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
                    onClick={() => { setViewId(entry.id); window.location.hash = entry.id; }}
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
                  be signed in as, no session to end, and — at a tenant count of
                  one — nothing to switch between. */}
              <Show when={principal()}>
                {(who) => (
                  <>
                    <TenantSwitcher principal={who()} onSwitched={onSwitched}
                      canCreate={safe(session)?.auth.supports_tenant_creation} />
                    <span
                      class="pill user"
                      title={`Signed in as ${who().user_id} · role ${highestRole(who().roles)}${
                        providerId() ? ` · via ${providerId()}` : ""
                      }`}
                    >
                      <Icon name="user" size={14} />
                      <span class="who">{who().user_id}</span>
                      <Show when={providerId()}>{(id) => <span class="via">{id()}</span>}</Show>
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
                {/* Keyed on the epoch: a tenant switch discards the mounted
                    view and its resources rather than leaving the previous
                    tenant's rows on screen under a new name. */}
                <Show when={epoch()} keyed>
                  {(_generation: number) => <Dynamic component={active().component}
                    principal={principal()} connectionsEnabled={safe(session)?.auth.connections_enabled ?? false} />}
                </Show>
              </div>
            </main>
          </div>

          <ToastHost />
        </div>
      </Match>
    </Switch>
  );
}
