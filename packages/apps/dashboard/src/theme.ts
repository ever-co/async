// Theme state. The class is already on <html> by the time this module loads —
// index.html sets it before first paint — so we only read it, then keep it and
// localStorage in step. Every browser call is guarded: a throw in private mode
// would otherwise take the whole app down.

import { createSignal } from "solid-js";

export type Theme = "light" | "dark";

function current(): Theme {
  try {
    return document.documentElement.classList.contains("dark") ? "dark" : "light";
  } catch {
    return "light";
  }
}

const [theme, setTheme] = createSignal<Theme>(current());

export { theme };

export function toggleTheme(): void {
  const next: Theme = theme() === "dark" ? "light" : "dark";
  setTheme(next);
  try {
    document.documentElement.classList.toggle("dark", next === "dark");
  } catch {
    /* styling only — nothing to recover */
  }
  try {
    localStorage.setItem("theme", next);
  } catch {
    /* the choice just will not survive a reload */
  }
}

/** Sidebar collapse, persisted next to the theme. */
export function loadCollapsed(): boolean {
  try {
    return localStorage.getItem("sidebar") === "collapsed";
  } catch {
    return false;
  }
}

export function saveCollapsed(collapsed: boolean): void {
  try {
    localStorage.setItem("sidebar", collapsed ? "collapsed" : "expanded");
  } catch {
    /* non-fatal */
  }
}
