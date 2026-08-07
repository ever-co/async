// Inline 24-box icons drawn at 20px with a 1.5 stroke — the thin stroke is
// part of the Ever Works look. No icon dependency; every glyph is a path so
// the renderer stays four lines long.

import { For } from "solid-js";

const PATHS = {
  status: ["M22 12h-4l-3 9L9 3l-3 9H2"],
  providers: [
    "M5 7a2 2 0 0 1 2-2h10a2 2 0 0 1 2 2v10a2 2 0 0 1-2 2H7a2 2 0 0 1-2-2z",
    "M9 9h6v6H9z",
    "M9 2v3M15 2v3M9 19v3M15 19v3M2 9h3M2 15h3M19 9h3M19 15h3",
  ],
  policies: [
    "M4 6h16M4 12h16M4 18h16",
    "M9 6m-2 0a2 2 0 1 0 4 0a2 2 0 1 0-4 0",
    "M15 12m-2 0a2 2 0 1 0 4 0a2 2 0 1 0-4 0",
    "M8 18m-2 0a2 2 0 1 0 4 0a2 2 0 1 0-4 0",
  ],
  digest: ["M3 20h18", "M6 20v-6M12 20V8M18 20v-9"],
  charter: [
    "M4 5a2 2 0 0 1 2-2h13v18H6a2 2 0 0 1-2-2z",
    "M19 17H6a2 2 0 0 0-2 2",
    "M8 7h7M8 11h7",
  ],
  sun: [
    "M12 12m-4 0a4 4 0 1 0 8 0a4 4 0 1 0-8 0",
    "M12 2v2M12 20v2M4.9 4.9l1.4 1.4M17.7 17.7l1.4 1.4M2 12h2M20 12h2M4.9 19.1l1.4-1.4M17.7 6.3l1.4-1.4",
  ],
  moon: ["M21 12.8A9 9 0 1 1 11.2 3a7 7 0 0 0 9.8 9.8z"],
  panel: ["M3 5a2 2 0 0 1 2-2h14a2 2 0 0 1 2 2v14a2 2 0 0 1-2 2H5a2 2 0 0 1-2-2z", "M9 3v18"],
  search: ["M11 11m-7 0a7 7 0 1 0 14 0a7 7 0 1 0-14 0", "M20 20l-4-4"],
  copy: [
    "M9 9a2 2 0 0 1 2-2h8a2 2 0 0 1 2 2v8a2 2 0 0 1-2 2h-8a2 2 0 0 1-2-2z",
    "M5 15H4a2 2 0 0 1-2-2V4a2 2 0 0 1 2-2h9a2 2 0 0 1 2 2v1",
  ],
  check: ["M20 6L9 17l-5-5"],
  plus: ["M12 5v14M5 12h14"],
  trash: [
    "M3 6h18M8 6V4a1 1 0 0 1 1-1h6a1 1 0 0 1 1 1v2",
    "M19 6l-1 14a2 2 0 0 1-2 2H8a2 2 0 0 1-2-2L5 6",
  ],
  up: ["M12 19V5M5 12l7-7 7 7"],
  down: ["M12 5v14M19 12l-7 7-7-7"],
  send: ["M22 2L11 13", "M22 2l-7 20-4-9-9-4z"],
  refresh: ["M21 12a9 9 0 1 1-2.6-6.4", "M21 3v6h-6"],
  alert: ["M10.3 3.9L1.8 18a2 2 0 0 0 1.7 3h17a2 2 0 0 0 1.7-3L13.7 3.9a2 2 0 0 0-3.4 0z", "M12 9v4M12 17h.01"],
  info: ["M12 12m-9 0a9 9 0 1 0 18 0a9 9 0 1 0-18 0", "M12 16v-4M12 8h.01"],
  lock: [
    "M5 11a1 1 0 0 1 1-1h12a1 1 0 0 1 1 1v9a1 1 0 0 1-1 1H6a1 1 0 0 1-1-1z",
    "M8 10V7a4 4 0 0 1 8 0v3",
  ],
  user: ["M12 8m-4 0a4 4 0 1 0 8 0a4 4 0 1 0-8 0", "M4 21a8 8 0 0 1 16 0"],
  signout: ["M15 17l5-5-5-5", "M20 12H9", "M9 3H6a2 2 0 0 0-2 2v14a2 2 0 0 0 2 2h3"],
} as const satisfies Record<string, readonly string[]>;

export type IconName = keyof typeof PATHS;

export function Icon(props: { name: IconName; size?: number }) {
  return (
    <svg
      class="icon"
      width={props.size ?? 20}
      height={props.size ?? 20}
      viewBox="0 0 24 24"
      fill="none"
      stroke="currentColor"
      stroke-width="1.5"
      stroke-linecap="round"
      stroke-linejoin="round"
      aria-hidden="true"
    >
      <For each={PATHS[props.name] as readonly string[]}>{(d) => <path d={d} />}</For>
    </svg>
  );
}
