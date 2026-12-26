import { expect, test } from "bun:test";
import type { Issue } from "./ui";
import { hasChanges, matches, readViews, saveView, viewKey } from "./views";
import { reviewSummary } from "./review";

const issue: Issue = {
  id: "AMT-42", title: "Handle missing counts", priority: "high", status: "todo",
  project: "board", assignee: "maya", labels: ["web", "bug"],
  created_at: "2026-01-01", updated_at: "2026-01-01",
};
const now = Date.parse("2026-01-02T00:00:00Z");

test("saved settings round-trip independently of subsequent edits and other workspaces", () => {
  const state = readViews(null);
  state.current = { project: "board", availability: "ready", list: true, compact: true, closed: false };
  const saved = saveView(state, "  Ready  ");
  expect(hasChanges(saved)).toBe(false);
  saved.current.label = "bug";
  expect(hasChanges(saved)).toBe(true);
  const loaded = readViews(JSON.stringify(saved));
  expect(loaded.active).toBe("Ready");
  expect(loaded.saved[0].settings).toEqual({ project: "board", availability: "ready", list: true, compact: true });
  expect(loaded.current.label).toBe("bug");
  expect(viewKey("a")).not.toBe(viewKey("b"));
  expect(() => saveView(loaded, "ready")).toThrow("already exists");
  expect(() => saveView(loaded, "  ")).toThrow();
  const renamed = saveView(loaded, "Ready bugs", "Ready");
  expect(renamed.saved).toHaveLength(1);
  expect(renamed.active).toBe("Ready bugs");
  expect(hasChanges(renamed)).toBe(false);
});

test("broken or obsolete preferences fall back to valid filters", () => {
  expect(readViews("{")).toEqual({ saved: [], current: {} });
  const state = readViews(JSON.stringify({ active: "Missing", saved: [null, { name: "" }],
    current: { status: "unknown", priority: "top", availability: "all", project: 45, list: "true", query: "page" } }));
  expect(state.current).toEqual({ query: "page" });
  expect(state.active).toBeUndefined();
  expect(state.saved).toHaveLength(0);
});

test("filters intersect and match fresh rows by title or issue key", () => {
  const view = { priority: "high", project: "board", label: "web", status: "todo", assignee: "maya", query: "  COUNTS" };
  expect(matches(issue, view, now)).toBe(true);
  expect(matches(issue, { ...view, query: "amt-42" }, now)).toBe(true);
  for (const key of Object.keys(view)) expect(matches(issue, { ...view, [key]: "other" }, now)).toBe(false);
  expect(matches({ ...issue, labels: [] }, view, now)).toBe(false);
  expect(matches(issue, {}, now)).toBe(true);
});

test("closed work stays hidden unless included or explicitly selected", () => {
  for (const status of ["done", "canceled"]) {
    const row = { ...issue, status };
    expect(matches(row, {}, now)).toBe(false);
    expect(matches(row, { closed: true }, now)).toBe(true);
    expect(matches(row, { status }, now)).toBe(true);
    expect(matches(row, { status: "todo", closed: true }, now)).toBe(false);
  }
});

test("availability reflects dependencies, assignment and lease expiry", () => {
  const ready = { availability: "ready" } as const;
  const lease = { ...issue, status: "in_progress", claimed_by: "eli", claim_expires_at: new Date(now).toISOString() };
  expect(matches(issue, ready, now)).toBe(true);
  expect(matches({ ...issue, status: "in_review" }, ready, now)).toBe(false);
  expect(matches({ ...issue, blocked: 1 }, ready, now)).toBe(false);
  expect(matches({ ...issue, blocked: true }, { availability: "blocked" }, now)).toBe(true);
  expect(matches({ ...issue, assignee: undefined }, { availability: "unassigned" }, now)).toBe(true);
  expect(matches(lease, { availability: "claimed" }, now)).toBe(true);
  expect(matches(lease, ready, now)).toBe(false);
  expect(matches(lease, ready, now + 1)).toBe(true);
  expect(matches(lease, { availability: "claimed" }, now + 1)).toBe(false);
  expect(matches({ ...lease, blocked: 1 }, ready, now + 1)).toBe(false);
});

test("review keeps the submission visible as follow-up comments arrive", () => {
  const submitted = { seq: 1, at: "2026-01-01", kind: "comment", author: "maya", body: "Tested." };
  const release = { ...submitted, seq: 2, kind: "event", body: "released; status: in_progress → in_review" };
  const followup = { ...submitted, seq: 3, author: "eli", body: "Which test?" };
  expect(reviewSummary([submitted, release, followup])).toEqual({ label: "Submission", comment: submitted });
  expect(reviewSummary([release, followup])?.comment).toBe(followup);
  expect(reviewSummary([])).toBeUndefined();
});
