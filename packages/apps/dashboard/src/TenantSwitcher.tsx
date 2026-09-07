// Tenant navigation appears for multiple memberships or when the server offers
// self-service tenant creation. Each switch adopts the newly issued session.
//
// Switching does not tag later requests with a tenant. It asks the server to
// re-issue the session bound to the new tenant and then replaces the stored
// token, so every scoped query still derives its tenant from the principal the
// server itself verified. A tenant id travelling on each request would be an
// authorization bug: any caller could then simply ask for someone else's rows.

import { createEffect, createSignal, For, onCleanup, Show } from "solid-js";
import { errorText, highestRole, switchTenant, type Membership, type Principal } from "./api";
import { Icon } from "./icons";
import CreateTenantDialog from "./CreateTenantDialog";
import { toast } from "./ui";

export default function TenantSwitcher(props: {
  principal: Principal;
  canCreate?: boolean;
  /** Handed the re-issued principal; the shell reloads every view from it. */
  onSwitched: (principal: Principal) => void;
}) {
  const [open, setOpen] = createSignal(false);
  const [busy, setBusy] = createSignal(false);
  const [creating, setCreating] = createSignal(false);
  let root: HTMLDivElement | undefined;

  const memberships = (): Membership[] => props.principal.memberships;
  const current = () => memberships().find((m) => m.tenant === props.principal.tenant);
  const label = () => current()?.tenant_name ?? props.principal.tenant;

  // Listeners exist only while the menu is open, and are torn down with it.
  createEffect(() => {
    if (!open()) return;
    const onPointerDown = (event: PointerEvent) => {
      const target = event.target;
      if (root && target instanceof Node && !root.contains(target)) setOpen(false);
    };
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") setOpen(false);
    };
    document.addEventListener("pointerdown", onPointerDown);
    document.addEventListener("keydown", onKeyDown);
    onCleanup(() => {
      document.removeEventListener("pointerdown", onPointerDown);
      document.removeEventListener("keydown", onKeyDown);
    });
  });

  async function choose(membership: Membership) {
    if (busy()) return;
    if (membership.tenant === props.principal.tenant) {
      setOpen(false);
      return;
    }
    setBusy(true);
    try {
      const next = await switchTenant(membership.tenant);
      setOpen(false);
      props.onSwitched(next);
      toast("success", `Now working in ${membership.tenant_name}.`);
    } catch (e) {
      toast("error", `Could not switch tenant — ${errorText(e)}`);
    } finally {
      setBusy(false);
    }
  }

  return (
    <Show when={memberships().length >= 2 || props.canCreate}>
      <div class="tenant" ref={root}>
        <button
          class="btn tenant-current"
          type="button"
          aria-haspopup="menu"
          aria-expanded={open()}
          disabled={busy()}
          title={`Tenant: ${label()}`}
          onClick={() => setOpen(!open())}
        >
          <Icon name="tenant" size={16} />
          <span class="tenant-name">{busy() ? "Switching…" : label()}</span>
          <Icon name="chevron" size={14} />
        </button>

        <Show when={open()}>
          <div class="menu" role="menu">
            <For each={memberships()}>
              {(membership) => (
                <button
                  class="menu-item"
                  type="button"
                  role="menuitem"
                  aria-current={membership.tenant === props.principal.tenant ? "true" : undefined}
                  onClick={() => void choose(membership)}
                >
                  <span class="menu-label">{membership.tenant_name}</span>
                  <span class="hint">{highestRole(membership.roles)}</span>
                  <Show when={membership.tenant === props.principal.tenant}>
                    <Icon name="check" size={14} />
                  </Show>
                </button>
              )}
            </For>
            <Show when={props.canCreate}>
              <button class="menu-item" type="button" role="menuitem" onClick={() => { setOpen(false); setCreating(true); }}>
                <Icon name="plus" size={14} /> Create tenant
              </button>
            </Show>
          </div>
        </Show>
        <Show when={creating()}>
          <CreateTenantDialog onClose={() => setCreating(false)} onCreated={(next) => {
            setCreating(false);
            props.onSwitched(next);
            toast("success", "Tenant created. You are now working in your new tenant.");
          }} />
        </Show>
      </div>
    </Show>
  );
}
