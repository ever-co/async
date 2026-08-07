// Shared presentation pieces: panels, the loading/error/empty state block,
// and the toast store every view writes into.

import { createSignal, For, type JSX, type Resource } from "solid-js";
import { errorStatus, errorText } from "./api";
import { Icon } from "./icons";

/** Read a resource without re-throwing. Solid's accessor rethrows once a fetch
 *  has failed, which aborts the very render that is trying to show the error —
 *  the view then freezes on its loading state. Always read through this. */
export function safe<T>(resource: Resource<T>): T | undefined {
  return resource.error ? undefined : resource();
}

export function Panel(props: { title?: string; actions?: JSX.Element; children: JSX.Element }) {
  return (
    <section class="panel">
      {props.title ? (
        <header class="panel-head">
          <h2>{props.title}</h2>
          {props.actions}
        </header>
      ) : null}
      {props.children}
    </section>
  );
}

/** One neutral message body — used for loading, empty and note states. */
export function Note(props: { tone?: "warn" | "error"; children: JSX.Element }) {
  return (
    <div class={`state ${props.tone ?? ""}`}>
      <Icon name={props.tone === "error" ? "alert" : "info"} size={16} />
      <div>{props.children}</div>
    </div>
  );
}

/** The failure half of every fetch: names the status so a 502 from the LLM
 *  provider reads differently to a 404 from a server that lacks the route. */
export function FetchError(props: { what: string; error: unknown }) {
  const status = () => errorStatus(props.error);
  return (
    <Note tone="error">
      <strong>
        {status() === null
          ? `Could not reach the server while loading ${props.what}.`
          : `Loading ${props.what} failed with HTTP ${status()}.`}
      </strong>
      <pre>{errorText(props.error)}</pre>
    </Note>
  );
}

export function Loading(props: { what: string }) {
  return <div class="state inline">Loading {props.what}…</div>;
}

export function Empty(props: { children: JSX.Element }) {
  return <div class="state inline">{props.children}</div>;
}

export type ToastKind = "success" | "error";

interface Toast {
  id: number;
  kind: ToastKind;
  text: string;
}

const [toasts, setToasts] = createSignal<Toast[]>([]);
let nextId = 0;

export function toast(kind: ToastKind, text: string): void {
  const id = ++nextId;
  setToasts([...toasts(), { id, kind, text }]);
  setTimeout(() => setToasts(toasts().filter((t) => t.id !== id)), 5000);
}

export function ToastHost() {
  return (
    <div class="toasts" aria-live="polite">
      <For each={toasts()}>
        {(t) => (
          <div class={`toast ${t.kind}`}>
            <Icon name={t.kind === "success" ? "check" : "alert"} size={16} />
            <span>{t.text}</span>
          </div>
        )}
      </For>
    </div>
  );
}
