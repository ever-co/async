// The credential gate. Rendered only when the server reports
// `mode = "authenticated"` — a `local_trusted` deployment never loads this
// component at all, which is the point: a private, self-hosted install must
// look exactly as it did before auth existed. The mode is re-checked here too,
// so a stale render can never draw a login wall in front of a shape that has
// none.
//
// The order of the offers is the product decision:
//  1. SSO buttons, one per entry in `sso_providers` — the way almost everyone
//     signs in to the hosted product.
//  2. A rule, then the credential the operator types. On a server with SSO that
//     is the n-th option and stays folded away until asked for; on a server
//     without it — every install today — it is the only option and is open, so
//     nothing about that experience changes.

import { createSignal, For, Show } from "solid-js";
import {
  adoptToken,
  errorText,
  login,
  ssoStartUrl,
  type AuthModeInfo,
  type Principal,
} from "../api";
import { BrandMark, Icon } from "../icons";
import { Note } from "../ui";

export default function Login(props: {
  auth: AuthModeInfo;
  /** A message from a failed OAuth round trip, shown above the buttons. */
  notice?: string | null;
  onSignedIn: (principal: Principal) => void;
}) {
  const [user, setUser] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [token, setToken] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  const [showCredential, setShowCredential] = createSignal(false);

  const enforced = () => props.auth.mode === "authenticated";
  const sso = () => (enforced() ? props.auth.sso_providers : []);
  /** With no SSO to offer, the credential form is the whole screen. */
  const credentialOpen = () => sso().length === 0 || showCredential();

  const submit = async (event: SubmitEvent) => {
    event.preventDefault();
    if (busy()) return;
    setBusy(true);
    setProblem(null);
    try {
      const principal = props.auth.supports_login
        ? await login(user().trim(), password())
        : await adoptToken(token().trim());
      // Clear the secret from component state the moment it is no longer
      // needed; the session token in storage is the only copy that survives.
      setPassword("");
      setToken("");
      props.onSignedIn(principal);
    } catch (e) {
      setProblem(errorText(e));
    } finally {
      setBusy(false);
    }
  };

  const ready = () =>
    props.auth.supports_login ? user().trim() !== "" && password() !== "" : token().trim() !== "";

  return (
    <Show when={enforced()}>
      <div class="auth-screen">
        <div class="auth-card">
          <div class="auth-head">
            <span class="brand-mark" aria-hidden="true">
              EA
            </span>
            <div>
              <h1 class="brand-name">
                ever <span>async</span>
              </h1>
              <p class="hint">
                {sso().length > 0 || props.auth.supports_login
                  ? "Sign in to connect your team’s tools and manage policies, the charter and digests."
                  : "This deployment authenticates with API tokens."}
              </p>
            </div>
          </div>

          <Show when={props.notice}>{(message) => <Note tone="error">{message()}</Note>}</Show>

          {/* A plain navigation, not a fetch: the provider has to redirect the
              browser itself, and an <a> is the honest element for that. */}
          <Show when={sso().length > 0}>
            <div class="sso-list">
              <For each={sso()}>
                {(provider) => (
                  <a class="btn sso" href={ssoStartUrl(provider.id)} rel="nofollow">
                    <BrandMark id={provider.id} name={provider.name} />
                    Continue with {provider.name}
                  </a>
                )}
              </For>
            </div>
          </Show>

          <Show when={sso().length > 0 && !credentialOpen()}>
            <div class="divider">
              <span>or</span>
            </div>
            <button class="btn quiet" type="button" onClick={() => setShowCredential(true)}>
              <Icon name="lock" size={16} />
              {props.auth.supports_login ? "Use a password instead" : "Use an API token instead"}
            </button>
          </Show>

          <Show when={credentialOpen()}>
            <Show when={sso().length > 0}>
              <div class="divider">
                <span>or</span>
              </div>
            </Show>

            <form class="auth-alt" onSubmit={(e) => void submit(e)}>
              <Show
                when={props.auth.supports_login}
                fallback={
                  <label>
                    API token
                    <input
                      type="password"
                      value={token()}
                      autocomplete="off"
                      spellcheck={false}
                      placeholder="evasync_…"
                      aria-label="API token"
                      onInput={(e) => setToken(e.currentTarget.value)}
                    />
                    <span class="hint">
                      Mint one on the server with{" "}
                      <code>everasync auth token --user you --role operator</code>.
                    </span>
                  </label>
                }
              >
                <label>
                  Email
                  <input
                    type="email"
                    value={user()}
                    autocomplete="username"
                    placeholder="you@your-team.com"
                    onInput={(e) => setUser(e.currentTarget.value)}
                  />
                </label>
                <label>
                  Password
                  <input
                    type="password"
                    value={password()}
                    autocomplete="current-password"
                    onInput={(e) => setPassword(e.currentTarget.value)}
                  />
                </label>
              </Show>

              <Show when={problem()}>{(message) => <Note tone="error">{message()}</Note>}</Show>

              <button
                class={sso().length > 0 ? "btn" : "btn primary"}
                type="submit"
                disabled={busy() || !ready()}
              >
                <Icon name="lock" size={16} />
                {busy() ? "Checking…" : props.auth.supports_login ? "Sign in" : "Use this token"}
              </button>
            </form>
          </Show>

          <Show when={props.auth.provider}>
            {(provider) => (
              <p class="hint auth-foot">
                Provider <code>{provider()}</code>
              </p>
            )}
          </Show>
        </div>
      </div>
    </Show>
  );
}
