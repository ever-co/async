import { createSignal, onCleanup, onMount, Show } from "solid-js";
import { createTenant, errorText, type Principal } from "./api";
import { Note } from "./ui";

export default function CreateTenantDialog(props: {
  onCreated: (principal: Principal) => void;
  onClose: () => void;
}) {
  const [name, setName] = createSignal("");
  const [slug, setSlug] = createSignal("");
  const [busy, setBusy] = createSignal(false);
  const [problem, setProblem] = createSignal<string | null>(null);
  const controller = new AbortController();
  let dialog: HTMLDialogElement | undefined;
  let active = true;
  onMount(() => dialog?.showModal());
  onCleanup(() => { active = false; controller.abort(); dialog?.close(); });

  async function submit(event: SubmitEvent) {
    event.preventDefault();
    if (busy()) return;
    setBusy(true);
    setProblem(null);
    try {
      const principal = await createTenant(slug().trim(), name().trim(), controller.signal);
      if (active) props.onCreated(principal);
    } catch (error) {
      if (active) setProblem(errorText(error));
    } finally {
      if (active) setBusy(false);
    }
  }

  return <dialog class="tenant-dialog" ref={dialog} aria-labelledby="create-tenant-title"
    onCancel={(event) => { event.preventDefault(); if (!busy()) props.onClose(); }}>
    <form class="stack" onSubmit={(event) => void submit(event)}>
      <h2 id="create-tenant-title">Create tenant</h2>
      <p class="muted">Create a separate space for another team. You will have the board role in the new tenant, with its own connections and settings.</p>
      <label>Tenant name
        <input required maxlength={120} value={name()} autofocus disabled={busy()}
          onInput={(event) => setName(event.currentTarget.value)} placeholder="Product team" />
      </label>
      <label>Tenant ID
        <input required maxlength={40} pattern="[a-z0-9](?:[a-z0-9-]*[a-z0-9])?" value={slug()} disabled={busy()}
          onInput={(event) => setSlug(event.currentTarget.value)} placeholder="product-team" autocapitalize="none" spellcheck={false} />
        <span class="field-help">Use up to 40 lowercase letters, numbers, or hyphens. Start and end with a letter or number. The ID “default” is reserved.</span>
      </label>
      <Show when={problem()}>{(message) => <div role="alert"><Note tone="error">{message()}</Note></div>}</Show>
      <div class="row">
        <button class="btn primary" type="submit" disabled={busy()}>{busy() ? "Creating…" : "Create tenant"}</button>
        <button class="btn" type="button" disabled={busy()} onClick={props.onClose}>Cancel</button>
      </div>
    </form>
  </dialog>;
}
