// The credential gate. Rendered only when the server reports
// `mode = "authenticated"` — a `local_trusted` deployment never loads this
// component at all, which is the point: a private, self-hosted install must
// look exactly as it did before auth existed.
//
// Two shapes, chosen by the provider rather than by preference:
//  - `supports_login` → email + password, exchanged for a session token.
//  - otherwise        → paste an API token minted with `everasync auth token`.

import { createSignal, Show } from "solid-js";
import { adoptToken, errorText, login, type AuthModeInfo, type Principal } from "../api";
import { Icon } from "../icons";
import { Note } from "../ui";

export default function Login(props: {
  auth: AuthModeInfo;
  onSignedIn: (principal: Principal) => void;
}) {
  const [user, setUser] = createSignal("");
  const [password, setPassword] = createSignal("");
  const [token, setToken] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);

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
    <div class="auth-screen">
      <form class="auth-card" onSubmit={(e) => void submit(e)}>
        <div class="auth-head">
          <span class="brand-mark" aria-hidden="true">
            EA
          </span>
          <div>
            <h1 class="brand-name">
              Ever <span>Async</span>
            </h1>
            <p class="hint">
              {props.auth.supports_login
                ? "Sign in to manage policies, the charter and digests."
                : "This deployment authenticates with API tokens."}
            </p>
          </div>
        </div>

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

        <button class="btn primary" type="submit" disabled={busy() || !ready()}>
          <Icon name="lock" size={16} />
          {busy() ? "Checking…" : props.auth.supports_login ? "Sign in" : "Use this token"}
        </button>

        <Show when={props.auth.provider}>
          {(provider) => (
            <p class="hint auth-foot">
              Provider <code>{provider()}</code>
            </p>
          )}
        </Show>
      </form>
    </div>
  );
}
