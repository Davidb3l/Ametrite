import { type Issue, PRIORITIES, STATUSES } from "./ui";

// Views contain predicates and preferences only. Results always come from live issues.
export type View = {
  project?: string; label?: string; assignee?: string; priority?: string;
  status?: string; availability?: "ready" | "blocked" | "claimed" | "unassigned";
  query?: string; closed?: boolean; compact?: boolean; list?: boolean;
};
export type SavedView = { name: string; settings: View };
export type Preferences = { current: View; saved: SavedView[]; active?: string };

export const viewKey = (ws: string) => "amt-views-v1:" + ws;

function readSettings(raw: any): View {
  const view: View = {};
  for (const key of ["project", "label", "assignee", "priority", "status", "availability", "query"] as const) {
    if (typeof raw?.[key] === "string" && raw[key]) view[key] = raw[key];
  }
  for (const key of ["closed", "compact", "list"] as const) {
    if (raw?.[key] === true) view[key] = true;
  }
  if (view.status && !STATUSES.includes(view.status)) delete view.status;
  if (view.priority && !PRIORITIES.includes(view.priority)) delete view.priority;
  if (view.availability && !["ready", "blocked", "claimed", "unassigned"].includes(view.availability)) {
    delete view.availability;
  }
  return view;
}

export function readViews(json: string | null): Preferences {
  try {
    const raw = JSON.parse(json ?? "{}");
    const saved: SavedView[] = (Array.isArray(raw?.saved) ? raw.saved : [])
      .filter((v: any) => typeof v?.name === "string" && v.name.trim())
      .map((v: any) => ({ name: v.name, settings: readSettings(v.settings) }));
    const active = saved.find(v => v.name === raw.active)?.name;
    return { current: readSettings(raw.current), active, saved };
  } catch {
    return { current: {}, saved: [] };
  }
}

export function saveView(state: Preferences, name: string, editing?: string): Preferences {
  name = name.trim();
  if (!name) throw new Error("Give this view a name.");
  const saved = state.saved.slice();
  if (saved.some(v => v.name !== editing && v.name.toLowerCase() === name.toLowerCase())) {
    throw new Error("A view with this name already exists.");
  }
  const value = { name, settings: readSettings(state.current) };
  const index = saved.findIndex(v => v.name === editing);
  if (index === -1) saved.push(value);
  else saved[index] = value;
  return { ...state, active: name, saved };
}

export function hasChanges(state: Preferences) {
  const saved = state.saved.find(v => v.name === state.active);
  return !!saved && JSON.stringify(readSettings(saved.settings)) !== JSON.stringify(readSettings(state.current));
}

export function matches(i: Issue, view: View, now: number): boolean {
  if (view.status ? i.status !== view.status : !view.closed && ["done", "canceled"].includes(i.status)) return false;
  if (view.project && view.project !== i.project) return false;
  if (view.priority && view.priority !== i.priority) return false;
  if (view.assignee && view.assignee !== i.assignee) return false;
  if (view.label && !i.labels.includes(view.label)) return false;
  const query = view.query?.trim().toLowerCase();
  if (query && !(i.id + " " + i.title).toLowerCase().includes(query)) return false;
  const expired = !!i.claimed_by && !!i.claim_expires_at && Date.parse(i.claim_expires_at) < now;
  switch (view.availability) {
    case "ready": // Workspace eligibility. Personal cooldowns apply when claiming.
      return !i.blocked && ((!i.claimed_by && ["todo", "backlog"].includes(i.status)) ||
        (expired && i.status === "in_progress"));
    case "blocked": return !!i.blocked;
    case "claimed": return !!i.claimed_by && !expired;
    case "unassigned": return !i.assignee;
    default: return true;
  }
}
