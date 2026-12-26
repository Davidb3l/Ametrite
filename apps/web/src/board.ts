import { type Issue, type DocRef, STATUSES, STATUS_LABEL, PRIORITIES, esc, icon, isStale, chainIcon, prioSvg } from "./ui";
import { type View, type Preferences, readViews, saveView, viewKey, matches, hasChanges } from "./views";
import { labelCounts, visibleLabels, withLabel } from "./labels";
import { ago } from "./time";

type Actions = {
  main: HTMLElement;
  load: () => Promise<Issue[]>;
  isBoard: () => boolean;
  projects: () => DocRef[];
  open: (id: string) => void;
  create: (status?: string) => void;
  move: (id: string, status: string) => Promise<void>;
  form: (dlg: HTMLDialogElement, save: (data: FormData) => Promise<void>) => void;
  warn: (message: string) => void;
};

const availability = { ready: "Ready to claim", blocked: "Blocked", claimed: "Claimed", unassigned: "Unassigned" };
const distinct = (items: (string | undefined)[]) => [...new Set(items.filter((s): s is string => !!s))].sort();
const display = (s: string) => s.charAt(0).toUpperCase() + s.slice(1);

function select(name: string, title: string, values: string[], selected?: string, labels: Record<string, string> = {}) {
  const options = selected && !values.includes(selected) ? [selected, ...values] : values;
  return `<label>${title}<select name="${name}"><option value="">Any</option>${options.map(value =>
    `<option value="${esc(value)}" ${selected === value ? "selected" : ""}>${esc(Object.hasOwn(labels, value) ? labels[value] : value)}</option>`
  ).join("")}</select></label>`;
}

function issueRow(i: Issue, list: boolean) {
  const owner = i.claimed_by || i.assignee;
  const labels = i.labels.slice(0, 2).map(l =>
    `<span class="chip ${l === "bug" ? "chip-bug" : ""}">${esc(l)}</span>`).join("") +
    (i.labels.length > 2 ? `<small title="${esc(i.labels.slice(2).join(", "))}">+${i.labels.length - 2}</small>` : "");
  const stale = isStale(i);
  const title = i.claimed_by ? `${stale ? "Expired lease" : "Claimed"} · ${i.claimed_by} · ${i.claim_expires_at}` : owner || "Unassigned";
  return `<a class="${list ? "issue-row" : "card"}" data-id="${esc(i.id)}" href="#/issue/${encodeURIComponent(i.id)}" draggable="${!list}">
    <span class="key">${esc(i.id)}${i.blocked ? chainIcon() : ""}</span>
    <span class="card-priority" title="${display(i.priority)} priority">${prioSvg(i.priority)}</span>
    <span class="title">${esc(i.title)}</span>
    ${list ? `<span class="row-stage"><span class="st-dot" style="background:var(--st-${i.status})"></span>${STATUS_LABEL[i.status]}</span>` : ""}
    <span class="card-tags">${labels}</span>
    <span class="card-owner ${stale ? "expired" : ""}" title="${esc(title)}">
      ${i.claimed_by ? icon("lock") : owner ? "" : icon("user")}
      ${owner ? `<span class="avatar">${esc(owner.slice(0, 1).toUpperCase())}</span><span>${esc(owner)}</span>` : ""}
    </span>
    <time title="${esc(i.updated_at)}">${ago(i.updated_at)}</time>
  </a>`;
}

export function createBoard(actions: Actions) {
  const { main } = actions;
  let workspace = "";
  let state: Preferences = { current: {}, saved: [] };
  let issues: Issue[] = [];
  let generation = 0;
  let expanded = false;
  let expiry: ReturnType<typeof setTimeout>;
  const savedList = document.getElementById("saved-list")!;

  function setWorkspace(ws: string) {
    if (ws === workspace) return;
    workspace = ws;
    generation++;
    clearTimeout(expiry);
    issues = [];
    expanded = false;
    state = readViews(localStorage.getItem(viewKey(ws)));
    sidebar();
  }

  // Share newly created or deleted definitions between tabs without switching
  // a board someone is using in another tab to our filter or layout.
  window.addEventListener("storage", event => {
    if (event.key !== viewKey(workspace)) return;
    const { saved } = readViews(event.newValue);
    if (JSON.stringify(saved) === JSON.stringify(state.saved)) return;
    state.saved = saved;
    if (!saved.some(v => v.name === state.active)) state.active = undefined;
    if (actions.isBoard()) paint(true);
    else sidebar();
  });

  function persist(next: Preferences) {
    localStorage.setItem(viewKey(workspace), JSON.stringify(next));
    state = next;
  }

  function change(patch: View, reset = false) {
    const current = reset ? patch : { ...state.current, ...patch };
    const next = { ...state, current, active: reset ? undefined : state.active };
    try { persist(next); }
    catch { state = next; actions.warn("Could not save your board settings in this browser."); }
    if (actions.isBoard()) paint();
  }

  function sidebar() {
    savedList.innerHTML = state.saved.map(({ name }, index) =>
      `<a class="project-link saved-link ${actions.isBoard() && state.active === name ? "active" : ""}" href="#/board" data-view="${index}">
        ${icon("save")}<span>${esc(name)}</span></a>`).join("") ||
      '<div class="saved-hint">Use Save view on the board.</div>';
    savedList.querySelectorAll<HTMLAnchorElement>("a").forEach(link => {
      link.onclick = () => {
        const { name, settings } = state.saved[Number(link.dataset.view)];
        persist({ ...state, current: { ...settings }, active: name });
        if (actions.isBoard()) paint();
      };
    });
  }

  function saveDialog(editing?: string) {
    const dlg = document.createElement("dialog");
    dlg.innerHTML = `<div class="dlg-head">${editing ? "Update view" : "Save view"}</div><form>
      <label>View name<input name="name" required maxlength="64" autofocus placeholder="e.g. Release blockers" value="${esc(editing ?? "")}"></label>
      <p class="form-help">Saves the current filters, layout and density for ${esc(workspace)} in this browser.</p>
      <div class="dlg-actions">
        ${editing ? '<button type="button" class="danger">Delete view</button>' : ""}
        <button type="button" class="cancel">Cancel</button>
        <button class="primary" type="submit">${editing ? "Update view" : "Save view"}</button>
      </div></form>`;
    dlg.querySelector(".danger")?.addEventListener("click", () => {
      if (!confirm(`Delete the saved view “${editing}”?`)) return;
      persist({ ...state, saved: state.saved.filter(v => v.name !== editing), active: undefined });
      dlg.close();
      if (actions.isBoard()) paint();
      else sidebar();
    });
    actions.form(dlg, async data => {
      persist(saveView(state, String(data.get("name")), editing));
      if (actions.isBoard()) paint();
      else sidebar();
    });
  }

  function filtersDialog() {
    const view = state.current;
    const projects = actions.projects();
    const dlg = document.createElement("dialog");
    dlg.innerHTML = `<div class="dlg-head">Filter issues</div><form>
      <div class="row2">
        ${select("availability", "Availability", Object.keys(availability), view.availability, availability)}
        ${select("status", "Status", STATUSES, view.status, STATUS_LABEL)}
        ${select("project", "Project", distinct([...projects.map(p => p.id), ...issues.map(i => i.project)]), view.project, Object.fromEntries(projects.map(p => [p.id, p.title])))}
        ${select("assignee", "Assignee", distinct(issues.map(i => i.assignee)), view.assignee)}
        ${select("priority", "Priority", PRIORITIES, view.priority, Object.fromEntries(PRIORITIES.map(p => [p, display(p)])))}
        ${select("label", "Label", distinct(issues.flatMap(i => i.labels)), view.label)}
      </div>
      <p class="form-help">Ready includes unblocked work and expired claims. Personal cooldowns still apply.</p>
      <div class="dlg-actions"><button type="button" class="cancel">Cancel</button>
      <button type="submit" class="primary">Apply filters</button></div></form>`;
    actions.form(dlg, async data => {
      const fields = Object.fromEntries([...data].map(([key, value]) => [key, value || undefined]));
      change(fields);
    });
  }

  async function render() {
    const request = ++generation;
    const rows = await actions.load();
    if (request !== generation || !actions.isBoard()) return;
    issues = rows;
    paint(true);
  }

  function paint(refresh = false) {
    const view = state.current;
    const now = Date.now();
    const old = main.querySelector<HTMLElement>(".board-body");
    const scroll = new Map<string, [number, number]>();
    const focused = document.activeElement as HTMLElement | null;
    const focusId = focused?.id;
    const restore = refresh && old?.dataset.ws === workspace;
    const left = restore ? old.scrollLeft : 0;
    if (restore) {
      if (old.dataset.stage === "list") scroll.set("list", [old.scrollTop, old.childElementCount]);
      old.querySelectorAll<HTMLElement>("[data-stage]").forEach(el =>
        scroll.set(el.dataset.stage!, [el.scrollTop, el.childElementCount]));
    }
    const statuses = view.status ? [view.status] : STATUSES.slice(0, view.closed ? 6 : 4);
    const withoutLabel = { ...view, label: undefined };
    const base = issues.filter(i => matches(i, withoutLabel, now));
    const shown = withLabel(base, view.label);
    const counts = labelCounts(base, view.label);
    const chips = visibleLabels(counts, view.label, expanded, 8);
    const filters = [view.project, view.assignee, view.priority && display(view.priority),
      view.status && STATUS_LABEL[view.status], view.availability && availability[view.availability]].filter(Boolean);
    const filterCount = filters.length + Number(!!view.label);
    const dirty = hasChanges(state);
    const title = state.active || "Board";
    const toggle = (id: string, name: string, glyph: Parameters<typeof icon>[0], on: boolean) =>
      `<button id="${id}" aria-pressed="${on}" title="${name}">${icon(glyph)}<span>${name}</span></button>`;
    // Keep the search control mounted while typing, including during live updates.
    if (!old) {
      main.innerHTML = `
        <div class="topbar board-top"></div>
        <div class="board-tools">
          <div class="board-query">${icon("search")}<input type="search" id="board-query" aria-label="Find an issue" placeholder="Find by title or ID"></div>
          <div class="board-buttons"></div>
        </div>
        <div class="board-chips filter-chips"></div>
        <div class="board-body"></div>`;
    }
    main.querySelector(".board-top")!.innerHTML = `
        <h1 title="${esc(title)}">${esc(title)}</h1>
        ${dirty ? '<span class="modified" title="Unsaved view changes">Edited</span>' : ""}
        <span class="total">${shown.length}</span>
        <div class="spacer"></div>
        <div class="segment">${toggle("kanban", "Board", "board", !view.list)}${toggle("list", "List", "list", !!view.list)}</div>
        <button class="primary" id="new-issue">${icon("plus")} New issue</button>`;
    main.querySelector(".board-buttons")!.innerHTML = `
        <button id="filters" class="${filterCount ? "selected" : ""}">${icon("filters")} Filters${filterCount ? " · " + filterCount : ""}</button>
        ${toggle("compact", "Compact", "compact", !!view.compact)}
        ${!view.status ? toggle("closed", "Show closed", "done", !!view.closed) : ""}
        <div class="spacer"></div>
        ${state.active ? '<button id="edit-view">Edit view</button>' : ""}
        <button id="save-view">${icon("save")} ${state.active ? "Save as" : "Save view"}</button>`;
    main.querySelector(".board-chips")!.innerHTML = `
        ${state.active || filterCount || view.query ? '<button class="chip reset-view" id="clear-filter">Reset ' + icon("close") + '</button>' : ""}
        ${filters.map(x => `<span class="chip on">${esc(x!)}</span>`).join("")}
        ${chips.shown.map(({label, count}) => `<button class="chip ${view.label === label ? "on" : ""} ${label === "bug" ? "chip-bug" : ""}" aria-pressed="${view.label === label}" data-label="${esc(label)}">${esc(label)} <span class="n">${count}</span></button>`).join("")}
        ${chips.hidden || (expanded && counts.length > 8) ? `<button class="chip more" id="more-labels" aria-expanded="${expanded}">${expanded ? "Fewer" : "+" + chips.hidden + " more"}</button>` : ""}`;
    const body = document.createElement("div");
    body.className = `board-body ${view.list ? "list-body" : "board"} ${view.compact ? "compact" : ""}`;
    body.dataset.ws = workspace;
    main.querySelector(".board-body")!.replaceWith(body);
    const click = (id: string, fn: () => void) => main.querySelector("#" + id)?.addEventListener("click", fn);
    click("new-issue", () => actions.create(view.status));
    click("filters", filtersDialog);
    click("compact", () => change({ compact: !view.compact }));
    click("closed", () => change({ closed: !view.closed }));
    click("kanban", () => change({ list: false }));
    click("list", () => change({ list: true }));
    click("save-view", () => saveDialog());
    click("edit-view", () => saveDialog(state.active));
    click("clear-filter", () => change({ list: view.list, compact: view.compact }, true));
    click("more-labels", () => { expanded = !expanded; paint(); });
    main.querySelectorAll<HTMLElement>("[data-label]").forEach(el => {
      el.onclick = () => change({ label: view.label === el.dataset.label ? undefined : el.dataset.label });
    });
    const query = main.querySelector<HTMLInputElement>("#board-query")!;
    if (query.value !== (view.query ?? "") && !(refresh && focused === query)) query.value = view.query ?? "";
    query.oninput = (e) => { if (!(e as InputEvent).isComposing) change({ query: query.value }); };
    body.onclick = (event) => {
      const row = (event.target as Element).closest<HTMLElement>("[data-id]");
      if (!row || event.metaKey || event.ctrlKey || event.shiftKey || event.altKey) return;
      event.preventDefault();
      actions.open(row.dataset.id!);
    };
    function fill(el: HTMLElement, rows: Issue[], stage: string) {
      el.dataset.stage = stage;
      const [top, previous] = scroll.get(stage) ?? [0, 0];
      let offset = 0;
      const more = (size = 60) => {
        const batch = rows.slice(offset, offset + size);
        el.insertAdjacentHTML("beforeend", batch.map(i => issueRow(i, !!view.list)).join(""));
        offset += batch.length;
      };
      more(Math.max(60, previous));
      el.scrollTop = top;
      el.onscroll = () => {
        if (offset < rows.length && el.scrollTop + el.clientHeight > el.scrollHeight - 400) more();
      };
    }

    if (view.list) {
      body.innerHTML = shown.length ? "" : '<div class="empty big">No matching issues</div>';
      if (shown.length) fill(body, shown, "list");
    } else {
      let dragged: HTMLElement | null = null;
      body.ondragstart = e => {
        dragged = (e.target as Element).closest<HTMLElement>(".card");
        if (!dragged) return;
        e.dataTransfer!.setData("text/amt-issue", dragged.dataset.id!);
        dragged.classList.add("dragging");
      };
      body.ondragend = () => { dragged?.classList.remove("dragging"); dragged = null; };
      for (const status of statuses) {
        const rows = shown.filter(i => i.status === status);
        const col = document.createElement("section");
        col.className = "column";
        col.style.setProperty("--stage", `var(--st-${status})`);
        col.innerHTML = `<div class="col-head"><span class="st-dot"></span>
          ${STATUS_LABEL[status]}<span class="count">${rows.length}</span>
          <button class="add" aria-label="New issue in ${STATUS_LABEL[status]}">${icon("plus")}</button></div>
          <div class="col-body"></div>`;
        col.querySelector("button")!.onclick = () => actions.create(status);
        body.append(col);
        const lane = col.querySelector<HTMLElement>(".col-body")!;
        fill(lane, rows, status);
        if (!rows.length) {
          lane.innerHTML = `<button class="empty-add">${icon("plus")} Add issue</button>`;
          lane.querySelector("button")!.onclick = () => actions.create(status);
        }
        lane.ondragover = e => {
          if (!dragged) return;
          e.preventDefault();
          lane.classList.add("drop-target");
        };
        lane.ondragleave = () => lane.classList.remove("drop-target");
        lane.ondrop = async e => {
          e.preventDefault();
          lane.classList.remove("drop-target");
          if (!dragged || dragged.parentElement === lane) return;
          const id = dragged.dataset.id!;
          try { await actions.move(id, status); }
          catch { return; } // The API shows the refusal. No optimistic state to undo.
          if (actions.isBoard()) await render();
        };
      }
      body.scrollLeft = left;
    }
    if (focused && !focused.isConnected) {
      const selector = focused.dataset.label ? `[data-label="${CSS.escape(focused.dataset.label)}"]`
        : focused.dataset.id ? `[data-id="${CSS.escape(focused.dataset.id)}"]` : focusId ? "#" + CSS.escape(focusId) : "";
      if (selector) main.querySelector<HTMLElement>(selector)?.focus({ preventScroll: true });
    }
    sidebar();
    clearTimeout(expiry);
    const next = issues.reduce((time, i) => {
      const lease = Date.parse(i.claim_expires_at ?? "");
      return lease >= now ? Math.min(time, lease) : time;
    }, Infinity);
    if (Number.isFinite(next)) expiry = setTimeout(() => {
      if (actions.isBoard()) paint(true);
    }, Math.min(next - now + 5, 2_147_483_647));
  }

  return {
    render, setWorkspace, sidebar,
    project: (project: string) => change({ project }),
    get view() { return state.current; },
  };
}
