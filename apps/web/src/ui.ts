export type Issue = {
  id: string; title: string; status: string; priority: string;
  project?: string; assignee?: string; parent?: string; due?: string;
  labels: string[]; claimed_by?: string; claim_expires_at?: string;
  created_at: string; updated_at: string; body?: string;
  blocked?: number | boolean;
  blockers?: DocRef[]; blocks?: DocRef[];
  handoff?: DocRef & { body: string };
  activity?: Activity[]; backlinks?: DocRef[]; decisions?: Decision[];
};
type Decision = {
  body?: string;
  id: string; title: string; resolves: string; status: string; superseded_by?: string;
};
export type Activity = { seq: number; at: string; author: string; kind: string; body: string };
export type DocRef = { id: string; type: string; title: string };

export const STATUSES = ["backlog", "todo", "in_progress", "in_review", "done", "canceled"];
export const STATUS_LABEL: Record<string, string> = {
  backlog: "Backlog", todo: "Todo", in_progress: "In Progress",
  in_review: "In Review", done: "Done", canceled: "Canceled",
};
export const PRIORITIES = ["urgent", "high", "medium", "low", "none"];

export function esc(s: string): string {
  return s.replace(/[&<>"']/g, (c) =>
    ({ "&": "&amp;", "<": "&lt;", ">": "&gt;", '"': "&quot;", "'": "&#39;" }[c]!));
}

export function h(html: string): DocumentFragment {
  const t = document.createElement("template");
  t.innerHTML = html.trim();
  return t.content;
}

export function prioSvg(p: string): string {
  return `<svg class="prio p-${p}" viewBox="0 0 14 14" aria-label="${p}">
    <rect class="b1" x="1" y="8" width="3" height="5" rx="1"/>
    <rect class="b2" x="5.5" y="5" width="3" height="8" rx="1"/>
    <rect class="b3" x="10" y="2" width="3" height="11" rx="1"/>
  </svg>`;
}

export function isStale(i: Issue): boolean {
  return !!i.claimed_by && !!i.claim_expires_at && Date.parse(i.claim_expires_at) < Date.now();
}

// Small chain-link glyph shown on cards with an open blocker (R3): this issue
// can't be claimed until the blocker closes.
export function chainIcon(): string {
  return `<svg class="chain" viewBox="0 0 16 16" aria-label="blocked by an open issue"><title>blocked — waiting on an open blocker</title>
    <path d="M6.5 9.5 9.5 6.5M5.8 10.9l-1 1a2.4 2.4 0 0 1-3.4-3.4l2-2a2.4 2.4 0 0 1 3.4 0M10.2 5.1l1-1a2.4 2.4 0 0 1 3.4 3.4l-2 2a2.4 2.4 0 0 1-3.4 0" fill="none" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>
  </svg>`;
}

const paths = {
  board: "M3 4h4v16H3z M10 4h4v10h-4z M17 4h4v13h-4z",
  list: "M4 5h1m4 0h11M4 12h1m4 0h11M4 19h1m4 0h11",
  compact: "M4 4h16M4 9h16M4 14h16M4 19h16",
  filters: "M3 6h4m4 0h10M3 17h10m4 0h4M7 4h4v4H7zM13 15h4v4h-4z",
  save: "M6 4a1 1 0 0 1 1-1h10a1 1 0 0 1 1 1v17l-6-4-6 4z",
  search: "M17 10a7 7 0 1 1-14 0 7 7 0 1 1 14 0zm-2 5 6 6",
  plus: "M12 4v16M4 12h16",
  close: "M6 6l12 12M6 18 18 6",
  sidebar: "M2 5h20v14H2zM9 5v14",
  expand: "M14 4h6v6m0-6-8 8M9 5H4v15h15v-5",
  check: "M4 12l5 5L20 6",
  return: "M9 5 3 11l6 6m-6-6h12a6 6 0 0 1 6 6v2",
  done: "M21 12a9 9 0 1 1-18 0 9 9 0 1 1 18 0zM8 12l3 3 5-6",
  user: "M16 8a4 4 0 1 1-8 0 4 4 0 1 1 8 0zM4 21a8 7 0 0 1 16 0",
  lock: "M5 10h14v11H5zM8 10V7a4 4 0 0 1 8 0v3",
};

export function icon(name: keyof typeof paths) {
  return `<svg class="icon" aria-hidden="true" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="${paths[name]}"/></svg>`;
}
