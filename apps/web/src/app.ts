// Ametrite web app — vanilla TS, zero dependencies.

import { ago, agoLabel } from "./time";
import { bindDraft, clearDraft, draftKey } from "./drafts";
import { type Issue, type Activity, type DocRef, STATUSES, STATUS_LABEL, PRIORITIES, esc, h, prioSvg, isStale, icon } from "./ui";
import { createReviews, reviewSummary } from "./review";
import { createBoard } from "./board";

const main = document.getElementById("main")!;
let projects: DocRef[] = [];
let workspaces: any[] = [];
let currentWs = localStorage.getItem("amt-ws") ?? "";

// ---------- utilities ----------
function toast(msg: string, success = false) {
  const el = document.createElement("div");
  el.className = success ? "toast-msg success" : "toast-msg";
  el.textContent = msg;
  const toasts = document.getElementById("toast")!;
  (drawer?.open ? drawer : document.body).append(toasts);
  toasts.appendChild(el);
  setTimeout(() => el.remove(), 4200);
}

async function api(path: string, init?: RequestInit): Promise<any> {
  if (currentWs) {
    path += (path.includes("?") ? "&" : "?") + "ws=" + encodeURIComponent(currentWs);
  }
  // Modal forms display write errors inline, including after live refreshes.
  const inlineError = init?.method && document.querySelector("dialog[open] form");
  const res = await fetch(path, init).catch((error) => {
    const message = "Could not reach the board. Check your connection and try again.";
    if (!inlineError) toast(message);
    throw new Error(message, { cause: error });
  });
  const data = await res.json().catch(() => ({}));
  if (!res.ok) {
    const message = data.error ?? `Request failed (${res.status})`;
    if (!inlineError) toast(message);
    throw new Error(message);
  }
  return data;
}

const post = (path: string, body: any) =>
  api(path, { method: "POST", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });
const patch = (path: string, body: any) =>
  api(path, { method: "PATCH", headers: { "content-type": "application/json" }, body: JSON.stringify(body) });

// ---------- tiny markdown renderer (escape first, then transform) ----------
function md(src: string): string {
  const lines = src.split("\n");
  const out: string[] = [];
  let inCode = false, inList = false;
  const closeList = () => { if (inList) { out.push("</ul>"); inList = false; } };
  const inline = (s: string): string =>
    esc(s)
      .replace(/\[\[([^\[\]]+)\]\]/g, (_, inner) => {
        const [target, alias] = inner.split("|");
        const clean = target.split("#")[0].trim();
        // [[ws:KEY]] — a link into another registered workspace's board.
        const xw = clean.match(/^([A-Za-z0-9][\w-]*):([A-Za-z0-9][\w-]*)$/);
        if (xw) {
          // `inner` is already HTML-escaped by esc(s) above — do NOT re-escape
          // the display text (the local-link branch below doesn't either).
          return `<a class="wikilink xws" href="#/x/${encodeURIComponent(xw[1])}/${encodeURIComponent(xw[2])}" title="${xw[1]} workspace">${alias?.trim() || clean}</a>`;
        }
        return `<a class="wikilink" href="#/doc/${encodeURIComponent(clean)}">${alias?.trim() || target.trim()}</a>`;
      })
      .replace(/`([^`]+)`/g, "<code>$1</code>")
      .replace(/\*\*([^*]+)\*\*/g, "<strong>$1</strong>")
      .replace(/(^|\s)\*([^*\s][^*]*)\*/g, "$1<em>$2</em>")
      .replace(/\[([^\]]+)\]\((https?:[^)\s]+)\)/g, '<a href="$2" target="_blank" rel="noopener">$1</a>');
  for (const line of lines) {
    if (line.trim().startsWith("```")) {
      closeList();
      out.push(inCode ? "</code></pre>" : "<pre><code>");
      inCode = !inCode;
      continue;
    }
    if (inCode) { out.push(esc(line) + "\n"); continue; }
    const hm = line.match(/^(#{1,3})\s+(.*)/);
    if (hm) { closeList(); out.push(`<h${hm[1].length}>${inline(hm[2])}</h${hm[1].length}>`); continue; }
    if (/^\s*[-*]\s+/.test(line)) {
      if (!inList) { out.push("<ul>"); inList = true; }
      out.push(`<li>${inline(line.replace(/^\s*[-*]\s+/, ""))}</li>`);
      continue;
    }
    closeList();
    if (line.startsWith(">")) { out.push(`<blockquote>${inline(line.slice(1).trim())}</blockquote>`); continue; }
    if (line.trim() === "") continue;
    out.push(`<p>${inline(line)}</p>`);
  }
  closeList();
  if (inCode) out.push("</code></pre>");
  return out.join("\n");
}

// ---------- routing ----------
function route(): { view: string; arg?: string } {
  const hash = location.hash.replace(/^#\/?/, "");
  const [view, ...rest] = hash.split("/");
  return { view: view || "board", arg: rest.join("/") ? decodeURIComponent(rest.join("/")) : undefined };
}

async function render() {
  const r = route();
  // AMT-28: live SSE updates re-render this pane under the user's hands. Note
  // the focused main-pane field so the cursor lands back exactly where it was
  // (the text itself survives via the draft store, not via the DOM).
  const ae = document.activeElement as HTMLInputElement | HTMLTextAreaElement | null;
  const refocus =
    ae && ae.id && main.contains(ae) && (ae.tagName === "TEXTAREA" || ae.tagName === "INPUT")
      ? { id: ae.id, start: ae.selectionStart, end: ae.selectionEnd }
      : null;
  document.querySelectorAll("nav a").forEach((a) =>
    a.classList.toggle("active", (a as HTMLAnchorElement).dataset.nav === r.view));
  try {
    board.sidebar();
    if (r.view === "board") {
      if (drawer?.open) refreshDrawer();
      await board.render();
    }
    else if (r.view === "review") await renderReview(r.arg);
    else if (r.view === "inbox") await renderInbox();
    else if (r.view === "issue" && r.arg) await renderIssue(r.arg);
    else if (r.view === "notes") await renderNotes(r.arg);
    else if (r.view === "search") renderSearch();
    else if (r.view === "agents") await renderAgents();
    else if (r.view === "graph") await renderGraph();
    else if (r.view === "decisions") await renderDecisions();
    else if (r.view === "doc" && r.arg) await renderDocRedirect(r.arg);
    else if (r.view === "x" && r.arg) await crossWorkspace(r.arg);
    else location.hash = "#/board";
  } catch (e) {
    // toast already shown by api()
  }
  if (refocus && !ae?.isConnected && document.activeElement === document.body) {
    const el = main.querySelector(`#${CSS.escape(refocus.id)}`) as HTMLTextAreaElement | null;
    if (el) {
      el.focus();
      try {
        el.setSelectionRange(refocus.start ?? el.value.length, refocus.end ?? el.value.length);
      } catch {}
    }
  }
}

// [[ws:KEY]] follow: switch to workspace `alias`, then open `KEY`. If the
// alias isn't registered here, fall back to the Inbox rather than 404.
async function crossWorkspace(arg: string) {
  const [alias, ...rest] = arg.split("/");
  const key = rest.join("/");
  const target = workspaces.find((w) => w.alias === alias);
  if (!target) { toast(`workspace “${alias}” not registered`); location.hash = "#/inbox"; return; }
  if (alias !== currentWs) {
    main.replaceChildren();
    currentWs = alias;
    localStorage.setItem("amt-ws", currentWs);
    board.setWorkspace(currentWs);
    await loadSidebar();
  }
  location.hash = key ? `#/doc/${encodeURIComponent(key)}` : "#/board";
}

async function renderDocRedirect(id: string) {
  const doc = await api(`/api/docs/${encodeURIComponent(id)}`).catch(() => null);
  if (!doc) { main.innerHTML = `<div class="content"><div class="empty">No document “${esc(id)}” — it may not exist yet.</div></div>`; return; }
  if (doc.type === "issue") location.hash = `#/issue/${doc.id}`;
  else location.hash = `#/notes/${doc.id}`;
}

// ---------- board ----------
const board = createBoard({
  main, projects: () => projects, isBoard: () => route().view === "board",
  load: () => api("/api/issues?all=1"), open: openDrawer, create: issueDialog,
  move: (id, status) => patch(`/api/issues/${encodeURIComponent(id)}`, { status }),
  form: showForm, warn: toast,
});
const renderReview = createReviews({
  main, workspace: () => currentWs, api, post, form: showForm,
  detail: (target, issue) => paintIssue(target, issue, "review"),
  refresh: () => { loadSidebar(); render(); },
  notify: message => toast(message, true),
});

let drawer: HTMLDialogElement | undefined;
let drawerGeneration = 0;
function openDrawer(id: string) {
  const panel = document.createElement("dialog");
  panel.className = "drawer";
  panel.setAttribute("aria-label", id);
  panel.dataset.id = id;
  panel.innerHTML = '<div class="empty">Loading issue…</div>';
  panel.onclose = () => {
    document.body.append(document.getElementById("toast")!);
    panel.remove();
    if (drawer === panel) drawer = undefined;
    main.querySelector<HTMLElement>(`[data-id="${CSS.escape(id)}"]`)?.focus({ preventScroll: true });
  };
  panel.onclick = e => {
    if (e.target === panel && e.clientX < panel.getBoundingClientRect().left) panel.close();
  };
  drawer = panel;
  document.body.append(panel);
  panel.showModal();
  refreshDrawer();
}

async function refreshDrawer() {
  const panel = drawer;
  if (!panel?.open) return;
  const request = ++drawerGeneration;
  const issue = await api(`/api/issues/${encodeURIComponent(panel.dataset.id!)}`).catch(() => null);
  if (!panel.open || panel !== drawer || request !== drawerGeneration) return;
  if (!issue) {
    document.body.append(document.getElementById("toast")!);
    panel.innerHTML = '<div class="empty">Issue unavailable. <button>Close</button></div>';
    panel.querySelector("button")!.onclick = () => panel.close();
    return;
  }
  const top = panel.querySelector(".content")?.scrollTop ?? 0;
  const focused = panel.querySelector<HTMLTextAreaElement>("#comment:focus");
  const toasts = panel.querySelector("#toast");
  paintIssue(panel, issue, "drawer");
  if (toasts) panel.append(toasts);
  panel.querySelector(".content")!.scrollTop = top;
  if (focused) {
    const field = panel.querySelector<HTMLTextAreaElement>("#comment")!;
    field.focus({ preventScroll: true });
    field.setSelectionRange(focused.selectionStart, focused.selectionEnd);
  }
}

// ---------- inbox (cross-workspace) ----------
async function renderInbox() {
  const issues: (Issue & { workspace: string; workspace_name: string })[] = await api("/api/inbox");
  if (route().view !== "inbox") return;
  // A live update from any workspace should preserve the reader's place.
  const previous = main.querySelector<HTMLElement>("#inbox");
  const scrollTop = previous?.parentElement?.scrollTop ?? 0;
  const initialSize = Math.max(100, previous?.querySelectorAll(".inbox-row").length ?? 0);
  main.innerHTML = "";
  main.append(h(`
    <div class="topbar">
      <h1>Inbox</h1>
      <span class="crumb">${issues.length} open across ${new Set(issues.map((i) => i.workspace)).size} workspace(s)</span>
      <div class="spacer"></div>
    </div>
    <div class="content"><div class="inbox" id="inbox"></div></div>
  `));
  const box = main.querySelector("#inbox")!;
  if (!issues.length) {
    box.innerHTML = '<div class="empty big"><span class="facet"></span>Nothing open anywhere. Enjoy it.</div>';
    return;
  }
  let lastPrio = "";
  let offset = 0;
  const more = document.createElement("button");
  const renderMore = () => {
    more.remove();
    const batch = issues.slice(offset, offset + (offset ? 100 : initialSize));
    offset += batch.length;
    for (const i of batch) {
      if (i.priority !== lastPrio) {
        lastPrio = i.priority;
        box.append(h(`<div class="inbox-group">${prioSvg(i.priority)}<span>${esc(i.priority)}</span></div>`));
      }
      const claim = i.claimed_by
        ? `<span class="claim ${isStale(i) ? "stale" : ""}">🔒 ${esc(i.claimed_by)}</span>` : "";
      const row = h(`
        <a class="inbox-row" href="#/x/${encodeURIComponent(i.workspace)}/${encodeURIComponent(i.id)}">
          <span class="ws-badge" title="${esc(i.workspace_name)}">${esc(i.workspace_name)}</span>
          <span class="key">${esc(i.id)}</span>
          <span class="ititle">${esc(i.title)}</span>
          <span class="st-dot" style="background:var(--st-${i.status})" title="${esc(i.status)}"></span>
          ${i.labels.slice(0, 2).map((l) => `<span class="chip">${esc(l)}</span>`).join("")}
          ${claim}
        </a>`);
      box.append(row);
    }
    if (offset < issues.length) {
      more.textContent = `Show more (${issues.length - offset} remaining)`;
      box.append(more);
    }
  };
  more.addEventListener("click", () => {
    const firstNewRow = offset;
    renderMore();
    box.querySelectorAll<HTMLElement>(".inbox-row")[firstNewRow]?.focus();
  });
  renderMore();
  box.parentElement!.scrollTop = scrollTop;
}

// Collapse consecutive lease-heartbeat events (same author, "claim renewed")
// into one row with a ×N count, so a long agent loop doesn't flood the timeline.
function compactActivity(activity: Activity[]): (Activity & { n?: number })[] {
  const out: (Activity & { n?: number })[] = [];
  for (const a of activity) {
    const prev = out[out.length - 1];
    const beat = a.kind === "event" && a.body.startsWith("claim renewed");
    if (beat && prev && prev.kind === "event" && prev.author === a.author && prev.body.startsWith("claim renewed")) {
      prev.n = (prev.n ?? 1) + 1;
      prev.at = a.at; // surface the most recent heartbeat time
    } else {
      out.push({ ...a, n: 1 });
    }
  }
  return out;
}

// ---------- agents / fleet visibility (R9) ----------
function fmtSecs(s: number): string {
  if (s < 60) return `${Math.round(s)}s`;
  if (s < 3600) return `${Math.round(s / 60)}m`;
  if (s < 86400) return `${Math.round(s / 3600)}h`;
  return `${Math.round(s / 86400)}d`;
}

async function renderAgents() {
  const [roster, stats] = await Promise.all([
    api("/api/agents").catch(() => []),
    api("/api/stats").catch(() => null),
  ]);
  main.innerHTML = "";
  const integ = stats?.integrity;
  main.append(h(`
    <div class="topbar"><h1>Agents</h1><div class="spacer"></div></div>
    <div class="content">
      ${stats ? `<div class="stats-bar">
        <div class="stat"><span class="n">${stats.throughput}</span><span class="l">completed</span></div>
        <div class="stat"><span class="n">${stats.avg_cycle_secs != null ? fmtSecs(stats.avg_cycle_secs) : "—"}</span><span class="l">avg cycle</span></div>
        <div class="stat"><span class="n">${stats.median_cycle_secs != null ? fmtSecs(stats.median_cycle_secs) : "—"}</span><span class="l">median cycle</span></div>
        <div class="stat ${integ?.ok ? "ok" : "bad"}"><span class="n">${integ?.ok ? "✓" : "✗ " + integ.overlaps.length}</span><span class="l">claim integrity</span></div>
      </div>` : ""}
      <div class="agents" id="agents"></div>
    </div>`));

  const box = main.querySelector("#agents")!;
  if (!roster.length) {
    box.innerHTML = '<div class="empty big"><span class="facet"></span>No agents have acted yet.</div>';
    return;
  }
  box.append(h(`<div class="agent-row head">
    <span class="who">Agent</span><span class="leases">Leases</span>
    <span class="num">Claims</span><span class="num">Done</span><span class="last">Last active</span></div>`));
  for (const a of roster) {
    const lease = a.active_leases.length
      ? `<span class="claim ${a.has_stale_lease ? "stale" : ""}" title="${a.active_leases.join(", ")}">${a.has_stale_lease ? "⚠" : "🔒"} ${a.active_leases.length}</span>`
      : '<span class="muted">—</span>';
    box.append(h(`<div class="agent-row">
      <span class="who">${esc(a.name)}</span>
      <span class="leases">${lease}</span>
      <span class="num">${a.claims}</span>
      <span class="num">${a.completed}</span>
      <span class="last">${a.last_activity ? agoLabel(a.last_activity) : "—"}</span>
    </div>`));
  }
}

// Dialog forms otherwise close on submit, before the server can reject the
// write. Keep the entered values and show errors inside the modal.
function showForm(dlg: HTMLDialogElement, save: (data: FormData) => Promise<void>) {
  const ws = currentWs;
  const form = dlg.querySelector("form")!;
  const error = document.createElement("div");
  error.setAttribute("role", "alert");
  error.hidden = true;
  form.querySelector(".dlg-actions")!.before(error);
  const submit = form.querySelector<HTMLButtonElement>('[type="submit"]')!;
  const cancel = form.querySelector<HTMLButtonElement>(".cancel")!;
  cancel.addEventListener("click", () => dlg.close());
  dlg.addEventListener("cancel", (e) => { if (submit.disabled) e.preventDefault(); });
  dlg.addEventListener("close", () => dlg.remove());
  form.addEventListener("submit", async (e) => {
    e.preventDefault();
    if (submit.disabled) return;
    error.hidden = true;
    const data = new FormData(form);
    const controls = form.querySelectorAll("input, textarea, select, button");
    controls.forEach((el) => el.setAttribute("disabled", ""));
    try {
      if (currentWs !== ws) throw new Error("The workspace changed. Copy your draft before closing.");
      await save(data);
      dlg.close();
    } catch (e) {
      error.textContent = e instanceof Error ? e.message : "Could not save. Please try again.";
      error.hidden = false;
      controls.forEach((el) => el.removeAttribute("disabled"));
      submit.focus();
    }
  });
  document.body.appendChild(dlg);
  dlg.showModal();
}

function issueDialog(status = board.view.status) {
  const dlg = document.createElement("dialog");
  dlg.innerHTML = `
    <div class="dlg-head">New issue</div>
    <form method="dialog">
      <input name="title" placeholder="Issue title" required autofocus />
      <div class="row2">
        <select name="priority" aria-label="Priority">
          ${PRIORITIES.map((p) => `<option value="${p}" ${p === (board.view.priority ?? "none") ? "selected" : ""}>${p}</option>`).join("")}
        </select>
        <select name="project" aria-label="Project">
          <option value="">no project</option>
          ${projects.map((p) => `<option value="${esc(p.id)}" ${p.id === board.view.project ? "selected" : ""}>${esc(p.title)}</option>`).join("")}
        </select>
      </div>
      <input name="assignee" placeholder="Assignee" value="${esc(board.view.assignee ?? "")}" />
      <input name="labels" placeholder="labels, comma separated" value="${esc(board.view.label ?? "")}" />
      <textarea name="body" placeholder="Description — markdown, [[wikilinks]] and #tags supported"></textarea>
      <div class="dlg-actions">
        <button type="button" class="cancel">Cancel</button>
        <button class="primary" type="submit">Create</button>
      </div>
    </form>`;
  showForm(dlg, async (f) => {
    const created: Issue = await post("/api/issues", {
      title: f.get("title"),
      priority: f.get("priority"),
      assignee: String(f.get("assignee")).trim() || undefined,
      project: f.get("project") || undefined,
      body: f.get("body") || undefined,
      labels: String(f.get("labels") ?? "").split(",").map((s) => s.trim()).filter(Boolean),
    });
    if (status && status !== "backlog") {
      // Creation succeeded. Retrying the whole form would create a duplicate.
      try {
        await patch(`/api/issues/${encodeURIComponent(created.id)}`, { status });
      } catch {
        toast(`Created ${created.id}. Check its status before trying to move it again.`);
      }
    }
    render();
  });
}

// ---------- issue detail ----------
async function renderIssue(id: string) {
  const ws = currentWs;
  const i: Issue = await api(`/api/issues/${encodeURIComponent(id)}`);
  if (ws !== currentWs || route().view !== "issue" || route().arg !== id) return;
  paintIssue(main, i, "full");
}

function paintIssue(root: HTMLElement, i: Issue, mode: "drawer" | "review" | "full") {
  const review = mode === "review";
  const issueUrl = `#/issue/${encodeURIComponent(i.id)}`;
  const reviewUrl = `#/review/${encodeURIComponent(i.id)}`;
  const summary = review && reviewSummary(i.activity ?? []);
  const context = review ? `
    ${summary ? `<section class="summary-block"><div class="side-heading">${summary.label} · @${esc(summary.comment.author)}</div><div class="prose">${md(summary.comment.body)}</div></section>` : ""}
    ${i.handoff ? `<details class="context-note"><summary>Handoff · ${esc(i.handoff.title)}</summary><div class="prose">${md(i.handoff.body)}</div></details>` : ""}
    ${i.decisions?.map(d => `<details class="context-note"><summary>${esc(d.id)} · ${esc(d.title)} · ${esc(d.status)}</summary><div class="prose">${md(d.body || "")}</div></details>`).join("") ?? ""}` : "";
  const dependencies = (heading: string, refs?: DocRef[]) => !refs?.length ? "" : `
    <div class="panel-block">
      <div class="side-heading">${heading}</div>
      ${refs.map((ref) => `<a class="dependency" href="#/issue/${encodeURIComponent(ref.id)}">
        <span>${esc(ref.id)}</span> ${esc(ref.title)}</a>`).join("")}
    </div>`;
  root.innerHTML = "";
  root.append(h(`
    <div class="topbar">
      ${mode === "full" ? '<a class="crumb" href="#/board">← Board</a>' : ""}
      ${review ? '<a class="crumb back-queue" href="#/review">← Queue</a>' : ""}
      <h1>${esc(i.id)}</h1>
      <div class="spacer"></div>
      ${!review && i.status === "in_review" ? `<a class="review-link" href="${reviewUrl}">Review issue</a>` : ""}
      ${mode !== "full" ? `<a class="expand-link" href="${issueUrl}" aria-label="Open full issue" title="Open full issue">${icon("expand")}</a>` : ""}
      ${mode === "drawer" ? `<button id="close-drawer" aria-label="Close issue">${icon("close")}</button>` : ""}
    </div>
    <div class="content">
      <div class="issue-page">
        <div class="issue-main">
          <div class="issue-key">${esc(i.id)}${i.parent ? ` · sub-issue of <a class="wikilink" href="#/issue/${encodeURIComponent(i.parent)}">${esc(i.parent)}</a>` : ""}</div>
          <h2 class="issue-title">${esc(i.title)}</h2>
          <div class="prose">${i.body?.trim() ? md(i.body) : '<p style="color:var(--text-3)">No description.</p>'}</div>
          ${context}
          <div class="activity">
            <div class="side-heading">Activity</div>
            <div id="activity"></div>
            <div class="comment-box">
              <textarea id="comment" placeholder="Leave a comment…"></textarea>
              <div class="row"><button class="primary" id="send-comment">Comment</button></div>
            </div>
          </div>
        </div>
        <div class="side-panel">
          <div class="panel-block" id="fields"></div>
          ${dependencies("Blocked by", i.blockers)}
          ${dependencies("Blocks", i.blocks)}
          <div class="panel-block">
            <div class="side-heading">Decisions</div>
            <div id="decisions"></div>
            <button id="new-decision" class="ghost-add">＋ Record decision</button>
          </div>
          <div class="panel-block">
            <div class="side-heading">Backlinks</div>
            <div id="backlinks"></div>
          </div>
        </div>
      </div>
    </div>
  `));

  root.querySelector("#close-drawer")?.addEventListener("click", () => drawer?.close());
  const fields = root.querySelector("#fields")!;
  const fieldRow = (label: string, control: string) =>
    `<div class="field-row"><span class="lbl">${label}</span>${control}</div>`;
  fields.innerHTML =
    fieldRow("Status", `<select id="f-status" aria-label="Status">${STATUSES.map((s) =>
      `<option value="${s}" ${s === i.status ? "selected" : ""}>${STATUS_LABEL[s]}</option>`).join("")}</select>`) +
    fieldRow("Priority", `<select id="f-priority" aria-label="Priority">${PRIORITIES.map((p) =>
      `<option ${p === i.priority ? "selected" : ""}>${p}</option>`).join("")}</select>`) +
    fieldRow("Assignee", `<span class="val">${esc(i.assignee ?? "—")}</span>`) +
    fieldRow("Project", `<span class="val">${i.project ? `<a class="wikilink" href="#/doc/${esc(i.project)}">${esc(i.project)}</a>` : "—"}</span>`) +
    (i.due ? fieldRow("Due", `<span class="val">${esc(i.due)}</span>`) : "") +
    fieldRow("Labels", `<span class="val">${i.labels.map(esc).join(", ") || "—"}</span>`) +
    (i.claimed_by
      ? fieldRow("Claim", `<span class="claim ${isStale(i) ? "stale" : ""}">🔒 ${esc(i.claimed_by)}</span>`)
      : "");
  if (review) {
    fields.querySelector<HTMLSelectElement>("#f-status")!.disabled = true;
    fields.querySelector<HTMLSelectElement>("#f-priority")!.disabled = true;
    root.querySelector("#decisions")!.parentElement!.hidden = true;
  }
  fields.querySelector("#f-status")!.addEventListener("change", async (e) => {
    // A refused change (e.g. another agent's live lease, AMT-46) has already
    // toasted; re-render either way so the dropdown shows the real status.
    await patch(`/api/issues/${encodeURIComponent(i.id)}`, { status: (e.target as HTMLSelectElement).value }).catch(() => {});
    render();
  });
  fields.querySelector("#f-priority")!.addEventListener("change", async (e) => {
    await patch(`/api/issues/${encodeURIComponent(i.id)}`, { priority: (e.target as HTMLSelectElement).value }).catch(() => {});
    render();
  });

  const decisions = root.querySelector("#decisions")!;
  decisions.innerHTML = i.decisions?.length
    ? i.decisions.map((d) => `
        <div class="decision-item ${d.status}">
          <a href="#/doc/${encodeURIComponent(d.id)}"><span class="key">${esc(d.id)}</span> ${esc(d.title)}</a>
          <span class="d-status">${d.status === "superseded" ? `superseded by ${esc(d.superseded_by ?? "")}` : d.status}</span>
        </div>`).join("")
    : '<div class="empty" style="padding:4px 0;text-align:left">No decisions recorded.</div>';
  root.querySelector("#new-decision")!.addEventListener("click", () => decisionDialog(i));

  const bl = root.querySelector("#backlinks")!;
  const backlinks = i.backlinks?.filter(b => !review || (b.id !== i.handoff?.id && !i.decisions?.some(d => d.id === b.id)));
  if (review && !backlinks?.length) bl.parentElement!.hidden = true;
  bl.innerHTML = backlinks?.length
    ? backlinks.map((b) =>
        `<div class="backlink-item"><span class="key">${esc(b.id)}</span><a href="#/doc/${encodeURIComponent(b.id)}">${esc(b.title)}</a></div>`).join("")
    : '<div class="empty" style="padding:6px 0">Nothing links here yet.</div>';

  const act = root.querySelector("#activity")!;
  act.innerHTML = compactActivity(i.activity ?? []).map((a) =>
    a.kind === "comment"
      ? `<div class="activity-entry comment"><div><span class="who">@${esc(a.author)}</span>
           <span class="when">${agoLabel(a.at)}</span><div class="prose">${md(a.body)}</div></div></div>`
      : `<div class="activity-entry event"><span class="when">${ago(a.at)}</span>
           <span class="what"><span class="who">@${esc(a.author)}</span> ${esc(a.body)}${(a as any).n > 1 ? ` <span class="xn">×${(a as any).n}</span>` : ""}</span></div>`
  ).join("") || '<div class="empty" style="padding:6px 0">No activity.</div>';

  // AMT-28: the comment box sits inside #main, so every live update rebuilds
  // it — the draft store is what makes that lossless.
  const commentDraft = draftKey(currentWs, i.id, "comment");
  bindDraft(root.querySelector("#comment") as HTMLTextAreaElement, commentDraft, localStorage);
  root.querySelector("#send-comment")!.addEventListener("click", async () => {
    const ta = root.querySelector("#comment") as HTMLTextAreaElement;
    if (!ta.value.trim()) return;
    const sent = ta.value;
    const button = root.querySelector<HTMLButtonElement>("#send-comment")!;
    button.disabled = true;
    try {
      await post(`/api/issues/${encodeURIComponent(i.id)}/comments`, { body: sent });
      clearDraft(commentDraft, localStorage, sent);
      render();
    } catch {
      button.disabled = false;
    }
  });
}

function decisionDialog(issue: Issue) {
  const active = (issue.decisions ?? []).filter((d) => d.status !== "superseded");
  const dlg = document.createElement("dialog");
  dlg.innerHTML = `
    <div class="dlg-head">Record decision · ${esc(issue.id)}</div>
    <form method="dialog">
      <input name="title" placeholder="Decision — e.g. 'Use SQLite as source of truth'" required autofocus />
      <textarea name="body" placeholder="## Context&#10;…&#10;## Decision&#10;…&#10;## Consequences&#10;…"></textarea>
      <div class="row2">
        <select name="status">
          <option value="accepted" selected>accepted</option>
          <option value="proposed">proposed</option>
        </select>
        <select name="supersedes">
          <option value="">supersedes nothing</option>
          ${active.map((d) => `<option value="${esc(d.id)}">supersedes ${esc(d.id)} — ${esc(d.title)}</option>`).join("")}
        </select>
      </div>
      <div class="dlg-actions">
        <button type="button" class="cancel">Cancel</button>
        <button class="primary" type="submit">Record</button>
      </div>
    </form>`;
  showForm(dlg, async (f) => {
    await post("/api/decisions", {
      issue: issue.id,
      title: f.get("title"),
      body: f.get("body") || undefined,
      status: f.get("status"),
      supersedes: f.get("supersedes") || undefined,
    });
    render();
  });
}

// ---------- notes ----------
async function renderNotes(selected?: string) {
  const notes: any[] = await api("/api/notes");
  main.innerHTML = "";
  main.append(h(`
    <div class="topbar">
      <h1>Notes</h1>
      <div class="spacer"></div>
      <button class="primary" id="new-note">＋ New note</button>
    </div>
    <div class="content">
      <div class="notes-page">
        <div class="notes-list" id="note-list"></div>
        <div class="note-view" id="note-view"><div class="empty big"><span class="facet"></span>Select a note — or create one.</div></div>
      </div>
    </div>
  `));
  const list = main.querySelector("#note-list")!;
  list.innerHTML = notes.length
    ? notes.map((n) =>
        `<a class="note-item ${n.id === selected ? "active" : ""}" href="#/notes/${encodeURIComponent(n.id)}">
           <span class="t">${esc(n.title)}</span><span class="d">${agoLabel(n.updated_at)}</span></a>`).join("")
    : '<div class="empty">No notes yet.</div>';

  main.querySelector("#new-note")!.addEventListener("click", () => {
    const dlg = document.createElement("dialog");
    dlg.innerHTML = `
      <div class="dlg-head">New note</div>
      <form method="dialog">
        <input name="title" placeholder="Note title" required autofocus />
        <input name="tags" placeholder="tags, comma separated" />
        <textarea name="body" placeholder="Markdown — link work with [[AMT-1]], link ideas with [[Other Note]]"></textarea>
        <div class="dlg-actions">
          <button type="button" class="cancel">Cancel</button>
          <button class="primary" type="submit">Create</button>
        </div>
      </form>`;
    showForm(dlg, async (f) => {
      const doc = await post("/api/notes", {
        title: f.get("title"),
        body: f.get("body") || undefined,
        tags: String(f.get("tags") ?? "").split(",").map((s) => s.trim()).filter(Boolean),
      });
      location.hash = `#/notes/${encodeURIComponent(doc.id)}`;
    });
  });

  if (selected) {
    const doc = await api(`/api/docs/${encodeURIComponent(selected)}`).catch(() => null);
    if (doc) {
      const view = main.querySelector("#note-view")!;
      view.innerHTML = `
        <div class="issue-key">${esc(doc.id)}</div>
        <h2 class="issue-title">${esc(doc.title)}</h2>
        <div class="tags">${doc.tags.map((t: string) => `<span class="chip">#${esc(t)}</span>`).join("")}</div>
        <div class="prose">${doc.body?.trim() ? md(doc.body) : '<p style="color:var(--text-3)">Empty note.</p>'}</div>
        <div class="activity">
          <div class="side-heading">Backlinks</div>
          ${doc.backlinks?.length
            ? doc.backlinks.map((b: DocRef) =>
                `<div class="backlink-item"><span class="key">${esc(b.id)}</span><a href="#/doc/${encodeURIComponent(b.id)}">${esc(b.title)}</a></div>`).join("")
            : '<div class="empty" style="padding:6px 0;text-align:left">Nothing links here yet.</div>'}
        </div>`;
    }
  }
}

// ---------- search ----------
function renderSearch() {
  main.innerHTML = "";
  main.append(h(`
    <div class="topbar"><h1>Search</h1><div class="spacer"></div></div>
    <div class="content"><div class="search-page">
      <div class="bar"><input type="search" id="q" placeholder="Search issues, notes, projects… (FTS5, no embeddings)" autofocus /></div>
      <div class="filter-chips" id="chips">
        <button class="chip on" aria-pressed="true" data-type="">all</button>
        <button class="chip" aria-pressed="false" data-type="issue">issues</button>
        <button class="chip" aria-pressed="false" data-type="note">notes</button>
        <button class="chip" aria-pressed="false" data-type="project">projects</button>
      </div>
      <div id="results"></div>
    </div></div>
  `));
  const q = main.querySelector("#q") as HTMLInputElement;
  const results = main.querySelector("#results")!;
  let type = "";
  let timer: any;
  const run = async () => {
    if (!q.value.trim()) { results.innerHTML = ""; return; }
    const params = new URLSearchParams({ q: q.value });
    if (type) params.set("type", type);
    const hits: any[] = await api(`/api/search?${params}`).catch(() => null);
    if (!hits || params.get("q") !== q.value || (params.get("type") ?? "") !== type) return;
    results.innerHTML = hits.length
      ? hits.map((hit) => `
          <a class="hit" href="#/doc/${encodeURIComponent(hit.id)}">
            <div class="h-top"><span class="h-key">${esc(hit.id)}</span>
              <span class="h-title">${esc(hit.title)}</span>
              <span class="h-type">${hit.type}</span></div>
            ${hit.snippet ? `<div class="h-snip">${esc(hit.snippet)}</div>` : ""}
          </a>`).join("")
      : '<div class="empty big"><span class="facet"></span>No results.</div>';
  };
  q.addEventListener("input", () => { clearTimeout(timer); timer = setTimeout(run, 180); });
  bindDraft(q, draftKey(currentWs, "search", "q"), localStorage);
  if (q.value.trim()) run(); // a repopulated query gets its results back too
  main.querySelector("#chips")!.addEventListener("click", (e) => {
    const chip = (e.target as HTMLElement).closest(".chip") as HTMLElement | null;
    if (!chip) return;
    main.querySelectorAll("#chips .chip").forEach((c) => {
      c.classList.toggle("on", c === chip);
      c.setAttribute("aria-pressed", String(c === chip));
    });
    type = chip.dataset.type ?? "";
    run();
  });
}

// ---------- sidebar data + live updates ----------
async function loadSidebar(initial = false) {
  workspaces = await api("/api/workspaces").catch(() => []);
  if ((initial || !currentWs) && workspaces.length && !workspaces.some((w) => w.alias === currentWs)) {
    currentWs = workspaces[0].alias;
    localStorage.setItem("amt-ws", currentWs);
  }
  board.setWorkspace(currentWs);
  const reviewCount = workspaces.find(w => w.alias === currentWs)?.reviews;
  document.getElementById("review-count")!.textContent = reviewCount ? String(reviewCount) : "";
  const wsList = document.getElementById("ws-list")!;
  wsList.innerHTML = workspaces.map((w) => `
    <a class="project-link ws-link ${w.alias === currentWs ? "active" : ""}" href="#/board" data-ws="${esc(w.alias)}">
      <span class="dot"></span>${esc(w.name)}<span class="ws-count">${w.open_issues}</span>
    </a>`).join("");
  wsList.querySelectorAll(".ws-link").forEach((el) =>
    el.addEventListener("click", () => {
      main.replaceChildren(); // remove the previous workspace's write controls immediately
      currentWs = (el as HTMLElement).dataset.ws!;
      localStorage.setItem("amt-ws", currentWs);
      board.setWorkspace(currentWs);
      loadSidebar().then(render);
    }));
  const selected = currentWs;
  const [ws, nextProjects] = await Promise.all([
    api("/api/workspace").catch(() => null),
    api("/api/projects").catch(() => []),
  ]);
  if (selected !== currentWs) return;
  document.getElementById("ws-name")!.textContent = ws?.name ?? selected;
  projects = nextProjects;
  const list = document.getElementById("project-list")!;
  list.innerHTML = projects.map((p) =>
    `<a class="project-link" href="#/board" data-project="${esc(p.id)}"><span class="dot"></span>${esc(p.title)}</a>`).join("");
  list.querySelectorAll(".project-link").forEach((a) =>
    a.addEventListener("click", () => {
      board.project((a as HTMLElement).dataset.project!);
    }));
}

function connectSSE() {
  const es = new EventSource("/api/events");
  const dot = document.getElementById("live-dot")!;
  es.addEventListener("hello", () => dot.classList.add("on"));
  // Debounce bursts, but remember every workspace named while waiting: with a
  // single last-event-wins timer, a change for another workspace arriving
  // inside the window silently swallowed OUR workspace's re-render (and a
  // misbehaving peer emitting continuously could starve updates entirely).
  let timer: any;
  let firstPending = 0;
  const pending = new Set<string | undefined>();
  es.addEventListener("change", (e) => {
    pending.add(JSON.parse((e as MessageEvent).data ?? "{}").ws);
    if (!firstPending) firstPending = Date.now();
    clearTimeout(timer);
    // Trailing-edge debounce with a max-wait: without the cap, a peer emitting
    // faster than the window would postpone the flush forever and freeze the
    // board exactly when the most is happening.
    const wait = Date.now() - firstPending > 1000 ? 0 : 150;
    timer = setTimeout(() => {
      firstPending = 0;
      loadSidebar();
      const mine = pending.has(undefined) || pending.has(currentWs);
      pending.clear();
      if (mine || route().view === "inbox") render();
    }, wait);
  });
  // A workspace was registered live (e.g. `amt init` elsewhere) — refresh the
  // sidebar, and re-render the Inbox since it spans every workspace (AMT-10).
  es.addEventListener("workspaces", () => {
    loadSidebar().then(() => { if (route().view === "inbox") render(); });
  });
  es.onerror = () => {
    dot.classList.remove("on");
    es.close();
    setTimeout(connectSSE, 3000);
  };
}

// ---------- keyboard shortcuts ----------
window.addEventListener("keydown", (e) => {
  const t = e.target as HTMLElement;
  if (
    t instanceof HTMLInputElement || t instanceof HTMLTextAreaElement ||
    t instanceof HTMLSelectElement || t.closest?.("dialog") ||
    e.metaKey || e.ctrlKey || e.altKey
  ) return;
  if (e.key === "r") location.hash = "#/review";
  else if (e.key === "b") location.hash = "#/board";
  else if (e.key === "i") location.hash = "#/inbox";
  else if (e.key === "a") location.hash = "#/agents";
  else if (e.key === "g") location.hash = "#/graph";
  else if (e.key === "d") location.hash = "#/decisions";
  else if (e.key === "n") location.hash = "#/notes";
  else if (e.key === "/") { location.hash = "#/search"; e.preventDefault(); }
  else if (e.key === "c" && route().view === "board") { issueDialog(); e.preventDefault(); }
});

// ---------- ⌘K command palette ----------
type Cmd = { label: string; kind: string; run: () => void };
function navCommands(): Cmd[] {
  const go = (hash: string) => () => (location.hash = hash);
  return [
    { label: "Go to Board", kind: "nav", run: go("#/board") },
    { label: "Go to Review queue", kind: "nav", run: go("#/review") },
    { label: "Go to Inbox", kind: "nav", run: go("#/inbox") },
    { label: "Go to Agents", kind: "nav", run: go("#/agents") },
    { label: "Go to Graph", kind: "nav", run: go("#/graph") },
    { label: "Go to Decisions", kind: "nav", run: go("#/decisions") },
    { label: "Go to Notes", kind: "nav", run: go("#/notes") },
    { label: "New issue", kind: "action", run: () => { location.hash = "#/board"; setTimeout(issueDialog, 30); } },
  ];
}

let paletteOpen = false;
function openPalette() {
  if (paletteOpen) return;
  paletteOpen = true;
  const ov = document.createElement("div");
  ov.className = "cmdk-overlay";
  ov.innerHTML = `
    <div class="cmdk">
      <div class="cmdk-top"><svg viewBox="0 0 16 16" class="cmdk-mag"><circle cx="7" cy="7" r="4.5" fill="none" stroke="currentColor" stroke-width="1.6"/><path d="M10.5 10.5 14 14" stroke="currentColor" stroke-width="1.6"/></svg>
        <input class="cmdk-input" placeholder="Search issues, notes, decisions — or jump…" /></div>
      <div class="cmdk-list"></div>
      <div class="cmdk-foot"><span><kbd>↑</kbd><kbd>↓</kbd> navigate</span><span><kbd>↵</kbd> open</span><span><kbd>esc</kbd> close</span></div>
    </div>`;
  document.body.appendChild(ov);
  requestAnimationFrame(() => ov.classList.add("show"));
  const input = ov.querySelector(".cmdk-input") as HTMLInputElement;
  const list = ov.querySelector(".cmdk-list")!;
  let items: Cmd[] = [];
  let sel = 0;
  let timer: any;
  const close = () => { paletteOpen = false; ov.remove(); };
  const paint = () => {
    list.innerHTML = items.length
      ? items.map((c, i) => `<div class="cmdk-item ${i === sel ? "on" : ""}" data-i="${i}">
          <span class="cmdk-k ${c.kind}">${c.kind === "nav" ? "→" : c.kind === "action" ? "＋" : esc(c.kind)}</span>
          <span class="cmdk-label">${esc(c.label)}</span></div>`).join("")
      : '<div class="cmdk-empty">No matches</div>';
    list.querySelector(".cmdk-item.on")?.scrollIntoView({ block: "nearest" });
  };
  const build = async () => {
    const query = input.value.trim();
    const cmds = navCommands().filter((c) => !query || c.label.toLowerCase().includes(query.toLowerCase()));
    let docs: Cmd[] = [];
    if (query) {
      const hits: any[] = await api(`/api/search?q=${encodeURIComponent(query)}`).catch(() => []);
      if (query !== input.value.trim() || !ov.isConnected) return;
      docs = hits.slice(0, 8).map((hit) => ({
        label: `${hit.id}  ${hit.title}`, kind: hit.type,
        run: () => (location.hash = `#/doc/${encodeURIComponent(hit.id)}`),
      }));
    }
    items = [...docs, ...cmds];
    sel = 0; paint();
  };
  input.addEventListener("input", () => { clearTimeout(timer); timer = setTimeout(build, 130); });
  input.addEventListener("keydown", (e) => {
    if (e.key === "ArrowDown") { sel = Math.min(sel + 1, items.length - 1); paint(); e.preventDefault(); }
    else if (e.key === "ArrowUp") { sel = Math.max(sel - 1, 0); paint(); e.preventDefault(); }
    else if (e.key === "Enter") { const c = items[sel]; close(); c?.run(); e.preventDefault(); }
    else if (e.key === "Escape") { close(); e.preventDefault(); }
  });
  list.addEventListener("click", (e) => {
    const el = (e.target as HTMLElement).closest(".cmdk-item") as HTMLElement | null;
    if (!el) return; const c = items[Number(el.dataset.i)]; close(); c?.run();
  });
  ov.addEventListener("mousedown", (e) => { if (e.target === ov) close(); });
  build();
  setTimeout(() => input.focus(), 20);
}

// ---------- force-directed link graph (R6) ----------
async function renderGraph() {
  const g = await api("/api/graph").catch(() => ({ nodes: [], edges: [] }));
  main.innerHTML = "";
  main.append(h(`
    <div class="topbar"><h1>Graph</h1>
      <span class="crumb">${g.nodes.length} nodes · ${g.edges.length} links</span>
      <div class="spacer"></div>
      <div class="graph-legend">
        <span class="lg t-issue">issue</span><span class="lg t-note">note</span>
        <span class="lg t-decision">decision</span><span class="lg t-project">project</span>
      </div>
    </div>
    <div class="content graph-content"><svg id="graph-svg" xmlns="http://www.w3.org/2000/svg"></svg></div>`));
  if (!g.nodes.length) {
    main.querySelector(".graph-content")!.innerHTML =
      '<div class="empty big"><span class="facet"></span>Nothing linked yet — connect work with [[wikilinks]].</div>';
    return;
  }
  forceGraph(main.querySelector("#graph-svg") as unknown as SVGSVGElement, g.nodes, g.edges);
}

type GNode = { id: string; type: string; x: number; y: number; vx: number; vy: number; deg: number; fixed?: boolean };
function forceGraph(svg: SVGSVGElement, rawNodes: any[], rawEdges: any[]) {
  const NS = "http://www.w3.org/2000/svg";
  const box = (svg.parentElement as HTMLElement).getBoundingClientRect();
  const W = Math.max(box.width, 400), H = Math.max(box.height - 8, 400);
  svg.setAttribute("viewBox", `0 0 ${W} ${H}`);
  const nodes: GNode[] = rawNodes.map((n, i) => ({
    id: n.id, type: n.type, deg: 0, vx: 0, vy: 0,
    x: W / 2 + Math.cos(i * 2.4) * (40 + i * 3),
    y: H / 2 + Math.sin(i * 2.4) * (40 + i * 3),
  }));
  const byId = new Map(nodes.map((n) => [n.id, n]));
  const edges = rawEdges.map((e: any) => ({ s: byId.get(e.source)!, t: byId.get(e.target)! })).filter((e) => e.s && e.t);
  edges.forEach((e) => { e.s.deg++; e.t.deg++; });
  const adj = new Map<string, Set<string>>();
  nodes.forEach((n) => adj.set(n.id, new Set()));
  edges.forEach((e) => { adj.get(e.s.id)!.add(e.t.id); adj.get(e.t.id)!.add(e.s.id); });

  svg.innerHTML = "";
  const gE = document.createElementNS(NS, "g");
  const gN = document.createElementNS(NS, "g");
  svg.append(gE, gN);
  const edgeEls = edges.map(() => { const l = document.createElementNS(NS, "line"); l.setAttribute("class", "g-edge"); gE.append(l); return l; });
  const rOf = (n: GNode) => 4 + Math.min(n.deg, 10);
  let drag: GNode | null = null;
  let hover: GNode | null = null;
  const nodeEls = nodes.map((n) => {
    const grp = document.createElementNS(NS, "g");
    grp.setAttribute("class", `g-node t-${n.type}`);
    const c = document.createElementNS(NS, "circle"); c.setAttribute("r", String(rOf(n)));
    const tx = document.createElementNS(NS, "text"); tx.setAttribute("class", "g-label");
    tx.setAttribute("y", String(-rOf(n) - 4)); tx.textContent = n.id;
    grp.append(c, tx);
    grp.addEventListener("mousedown", (ev) => { drag = n; n.fixed = true; ev.preventDefault(); });
    grp.addEventListener("mouseenter", () => { hover = n; paintHover(); });
    grp.addEventListener("mouseleave", () => { hover = null; paintHover(); });
    grp.addEventListener("click", () => { if (!moved) location.hash = `#/doc/${encodeURIComponent(n.id)}`; });
    gN.append(grp); return grp;
  });
  const paintHover = () => {
    nodeEls.forEach((el, i) => {
      const n = nodes[i];
      const near = !hover || n.id === hover.id || adj.get(hover.id)!.has(n.id);
      el.classList.toggle("dim", !near);
    });
    edgeEls.forEach((el, i) => {
      const e = edges[i];
      const near = !hover || e.s.id === hover.id || e.t.id === hover.id;
      el.classList.toggle("hot", !!hover && near);
      el.classList.toggle("dim", !!hover && !near);
    });
  };
  let moved = false;
  svg.addEventListener("mousemove", (ev) => {
    if (!drag) return;
    moved = true;
    const pt = svgPoint(svg, ev);
    drag.x = pt.x; drag.y = pt.y; drag.vx = drag.vy = 0;
  });
  const drop = () => { if (drag) drag.fixed = false; drag = null; setTimeout(() => (moved = false), 0); };
  window.addEventListener("mouseup", drop);

  let alpha = 1;
  const tick = () => {
    if (route().view !== "graph") { window.removeEventListener("mouseup", drop); return; }
    // repulsion (O(n^2), fine for a few hundred nodes)
    for (let i = 0; i < nodes.length; i++) {
      const a = nodes[i];
      for (let j = i + 1; j < nodes.length; j++) {
        const b = nodes[j];
        let dx = a.x - b.x, dy = a.y - b.y; let d2 = dx * dx + dy * dy || 0.01;
        const f = (1400 * alpha) / d2; const d = Math.sqrt(d2);
        const fx = (dx / d) * f, fy = (dy / d) * f;
        a.vx += fx; a.vy += fy; b.vx -= fx; b.vy -= fy;
      }
    }
    // springs
    for (const e of edges) {
      let dx = e.t.x - e.s.x, dy = e.t.y - e.s.y; const d = Math.hypot(dx, dy) || 0.01;
      const f = (d - 70) * 0.04 * alpha; const fx = (dx / d) * f, fy = (dy / d) * f;
      e.s.vx += fx; e.s.vy += fy; e.t.vx -= fx; e.t.vy -= fy;
    }
    // gravity to centre + integrate
    for (const n of nodes) {
      n.vx += (W / 2 - n.x) * 0.002 * alpha; n.vy += (H / 2 - n.y) * 0.002 * alpha;
      if (n.fixed) { n.vx = n.vy = 0; continue; }
      n.vx *= 0.86; n.vy *= 0.86;
      n.x = Math.max(14, Math.min(W - 14, n.x + n.vx));
      n.y = Math.max(14, Math.min(H - 14, n.y + n.vy));
    }
    nodeEls.forEach((el, i) => el.setAttribute("transform", `translate(${nodes[i].x.toFixed(1)},${nodes[i].y.toFixed(1)})`));
    edgeEls.forEach((el, i) => {
      const e = edges[i];
      el.setAttribute("x1", e.s.x.toFixed(1)); el.setAttribute("y1", e.s.y.toFixed(1));
      el.setAttribute("x2", e.t.x.toFixed(1)); el.setAttribute("y2", e.t.y.toFixed(1));
    });
    alpha = Math.max(alpha * 0.994, drag ? 0.35 : 0.02);
    requestAnimationFrame(tick);
  };
  requestAnimationFrame(tick);
}
function svgPoint(svg: SVGSVGElement, ev: MouseEvent) {
  const r = svg.getBoundingClientRect();
  const vb = svg.viewBox.baseVal;
  return { x: ((ev.clientX - r.left) / r.width) * vb.width, y: ((ev.clientY - r.top) / r.height) * vb.height };
}

// ---------- decisions page with supersede timelines (R6) ----------
async function renderDecisions() {
  const decs: any[] = await api("/api/decisions").catch(() => []);
  main.innerHTML = "";
  main.append(h(`
    <div class="topbar"><h1>Decisions</h1><span class="crumb">${decs.length} recorded</span><div class="spacer"></div></div>
    <div class="content"><div class="decisions-page" id="dpage"></div></div>`));
  const page = main.querySelector("#dpage")!;
  if (!decs.length) {
    page.innerHTML = '<div class="empty big"><span class="facet"></span>No decisions yet — record the “why” with <code>amt decide</code>.</div>';
    return;
  }
  // Group by the issue each decision resolves; order chains oldest→newest.
  const byIssue = new Map<string, any[]>();
  for (const d of decs) (byIssue.get(d.resolves) ?? byIssue.set(d.resolves, []).get(d.resolves)!).push(d);
  const groups = [...byIssue.entries()].sort((a, b) => a[0].localeCompare(b[0]));
  page.innerHTML = groups.map(([issue, ds]) => {
    ds.sort((a: any, b: any) => (a.created_at || "").localeCompare(b.created_at || ""));
    const items = ds.map((d: any) => {
      const superseded = d.status === "superseded";
      return `<a class="d-node ${superseded ? "superseded" : d.status}" href="#/doc/${encodeURIComponent(d.id)}">
        <span class="d-dot"></span>
        <span class="d-body"><span class="d-key">${esc(d.id)}</span> <span class="d-title">${esc(d.title)}</span>
          <span class="d-meta">${superseded ? `superseded by ${esc(d.superseded_by || "")}` : d.status}${d.created_at ? ` · ${agoLabel(d.created_at)}` : ""}</span>
        </span></a>`;
    }).join('<span class="d-link"></span>');
    return `<div class="d-group">
      <a class="d-issue" href="#/doc/${encodeURIComponent(issue)}">${esc(issue)}</a>
      <div class="d-chain">${items}</div></div>`;
  }).join("");
}

// ⌘K / Ctrl+K — works from anywhere (including inputs).
window.addEventListener("keydown", (e) => {
  if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
    e.preventDefault();
    if (!paletteOpen && !document.querySelector("dialog[open]")) openPalette();
  }
});
document.getElementById("cmdk-hint")?.addEventListener("click", openPalette);

const app = document.getElementById("app")!;
const narrow = matchMedia("(max-width: 760px)");
const sidebar = document.getElementById("sidebar")!;
const navOpen = document.getElementById("open-nav")!;
const navClose = document.getElementById("close-nav")!;
navOpen.innerHTML = navClose.innerHTML = icon("sidebar");
function setNav(open: boolean) {
  app.classList.toggle("nav-open", open);
  navOpen.setAttribute("aria-expanded", String(open));
  main.inert = narrow.matches && open;
  sidebar.inert = !open;
}
function toggleNav(open: boolean) {
  if (!narrow.matches) localStorage.setItem("amt-sidebar", open ? "open" : "collapsed");
  setNav(open);
  (open ? navClose : navOpen).focus();
}
function resetNav() { setNav(!narrow.matches && localStorage.getItem("amt-sidebar") !== "collapsed"); }
resetNav();
narrow.addEventListener("change", () => {
  resetNav();
  if (route().view === "review") render();
});
navOpen.onclick = () => toggleNav(true);
navClose.onclick = document.getElementById("nav-shade")!.onclick = () => toggleNav(false);
sidebar.addEventListener("click", e => {
  if (narrow.matches && (e.target as Element).closest("a, #cmdk-hint")) setNav(false);
});
window.addEventListener("keydown", e => {
  if (e.key === "Escape" && narrow.matches && main.inert) toggleNav(false);
});
window.addEventListener("hashchange", () => {
  drawer?.close();
  if (narrow.matches) setNav(false);
  render();
});
loadSidebar(true).then(render);
connectSSE();
