import { type Activity, type Issue, esc, icon, prioSvg } from "./ui";
import { agoLabel } from "./time";
import { bindDraft, clearDraft, draftKey } from "./drafts";

type ReviewActions = {
  main: HTMLElement;
  api: (path: string) => Promise<any>;
  post: (path: string, data: unknown) => Promise<any>;
  workspace: () => string;
  detail: (target: HTMLElement, issue: Issue) => void;
  form: (dlg: HTMLDialogElement, save: (data: FormData) => Promise<void>) => void;
  refresh: () => void;
  notify: (message: string) => void;
};

// A release records the submitter's comment immediately before the status
// event. Keep that summary visible even when someone adds a follow-up.
export function reviewSummary(activity: Activity[]) {
  const submitted = activity.findLastIndex(a => a.kind === "event" && a.body.includes("→ in_review"));
  const event = activity[submitted];
  const comment = activity[submitted - 1];
  if (event?.body.startsWith("released; status:") && comment?.kind === "comment" &&
      comment.author === event.author) {
    return { label: "Submission", comment };
  }
  const latest = activity.findLast(a => a.kind === "comment");
  return latest && { label: "Latest comment", comment: latest };
}

export function createReviews(actions: ReviewActions) {
  const { main, workspace } = actions;
  let generation = 0;
  let lastDetail: Issue | undefined;
  function verdict(i: Issue, approve: boolean) {
    // Capture the version shown when the reviewer opened the dialog. A live
    // refresh behind this dialog must never silently change its subject.
    const action = approve ? "approve" : "request-changes";
    const label = approve ? "Approve" : "Request changes";
    const key = draftKey(workspace(), i.id, action);
    const dlg = document.createElement("dialog");
    dlg.innerHTML = `<div class="dlg-head">${label} · ${esc(i.id)}</div>
      <form>
        <strong>${esc(i.title)}</strong>
        <p class="form-help">${approve ? "This moves the issue to Done. Work with no other blockers becomes available."
          : "This returns the issue to Todo. Your feedback will be recorded in its activity."}</p>
        <label>${approve ? "Comment (optional)" : "What needs to change?"}
          <textarea name="comment" autofocus ${approve ? "" : "required"} placeholder="${approve ? "What did you verify?" : "Describe the changes needed before approval"}"></textarea>
        </label>
        <div class="dlg-actions"><button type="button" class="cancel">Cancel</button>
          <button type="submit" class="primary">${label}</button></div>
      </form>`;
    bindDraft(dlg.querySelector("textarea")!, key, localStorage);
    actions.form(dlg, async data => {
      const comment = String(data.get("comment"));
      if (!approve && !comment.trim()) throw new Error("Describe the changes needed.");
      try {
        await actions.post(`/api/issues/${encodeURIComponent(i.id)}/review`, {
          action, comment, updated_at: i.updated_at, seq: i.activity?.at(-1)?.seq ?? 0,
        });
      } catch (error) {
        actions.refresh();
        throw error;
      }
      clearDraft(key, localStorage, comment);
      actions.notify(`${i.id} · ${approve ? "Approved and moved to Done" : "Changes requested · returned to Todo"}`);
      if (location.hash.startsWith("#/review/")) location.hash = "#/review";
      actions.refresh();
    });
  }

  return async function renderReview(requested?: string) {
    const current = ++generation;
    const ws = workspace();
    const hash = location.hash;
    const stale = () => current !== generation || workspace() !== ws || hash !== location.hash;
    const queue: Issue[] = await actions.api("/api/issues?status=in_review");
    if (stale()) return;
    const previous = main.querySelector<HTMLElement>(".review-detail");
    const selected = queue.find(i => i.id === (requested ?? previous?.dataset.id)) ?? (!requested ? queue[0] : undefined);
    const showDetail = !!requested || !matchMedia("(max-width: 760px)").matches;
    const top = main.querySelector(".review-list")?.scrollTop ?? 0;
    const seenKey = (id: string) => `amt-seen:${ws}:${id}`;
    const items = queue.map(i => {
      const seen = localStorage.getItem(seenKey(i.id));
      const badge = !seen ? "New" : seen !== i.updated_at ? "Updated" : "";
      return `<a class="review-item" href="#/review/${encodeURIComponent(i.id)}" aria-current="${showDetail && selected === i}">
        <span class="review-line">${prioSvg(i.priority)} <span class="key">${esc(i.id)}</span>
        ${badge && (!showDetail || selected !== i) ? `<span class="fresh">${badge}</span>` : ""}
        <time>${agoLabel(i.updated_at)}</time></span>
        <strong>${esc(i.title)}</strong>
        <span class="review-line">${icon("user")} ${esc(i.assignee || "Unassigned")}</span>
      </a>`;
    }).join("");
    const markup = `<div class="topbar"><h1>Review queue</h1><span class="total">${queue.length}</span>
      <div class="spacer"></div><span class="crumb">${esc(ws)}</span></div>`;
    if (!queue.length) {
      main.innerHTML = markup + `<div class="empty big">${icon("done")}<h2>All caught up</h2>
        <p>Issues moved to In Review will appear here.</p><a class="wikilink" href="#/board">Back to board</a></div>`;
      return;
    }
    const i: Issue | undefined = selected ? await actions.api(`/api/issues/${encodeURIComponent(selected.id)}`) : undefined;
    if (stale()) return;
    const sameIssue = i && previous?.dataset.id === i.id;
    if (showDetail && i?.status === "in_review") localStorage.setItem(seenKey(i.id), i.updated_at);
    if (sameIssue && i.status === "in_review" && previous?.parentElement?.classList.contains("with-selection") === !!requested &&
        JSON.stringify(i) === JSON.stringify(lastDetail)) {
      // Unrelated live updates should leave focus, open sections and scroll alone.
      main.querySelector(".total")!.textContent = String(queue.length);
      const list = main.querySelector(".review-list")!;
      list.innerHTML = items;
      list.scrollTop = top;
      return;
    }
    const detailTop = sameIssue ? previous?.querySelector(".content")?.scrollTop : 0;
    const expanded = new Set(sameIssue ? [...previous!.querySelectorAll("details[open] summary")].map(s => s.textContent) : []);
    lastDetail = i;
    main.innerHTML = markup + `<div class="review-split ${requested ? "with-selection" : ""}">
      <div class="review-list">${items}</div>
      <section class="review-detail" data-id="${esc(i?.id ?? "")}"></section></div>`;
    main.querySelector(".review-list")!.scrollTop = top;
    const detail = main.querySelector<HTMLElement>(".review-detail")!;
    if (!i || i.status !== "in_review") {
      detail.innerHTML = '<div class="empty big">This issue left the review queue.<a class="wikilink" href="#/review">View remaining work</a></div>';
      return;
    }
    actions.detail(detail, i);
    detail.querySelectorAll("details").forEach(d => {
      if (expanded.has(d.querySelector("summary")?.textContent ?? "")) d.open = true;
    });
    detail.querySelector(".content")!.scrollTop = detailTop || 0;
    detail.insertAdjacentHTML("beforeend", `<div class="verdict">
      <button id="revise">${icon("return")} Request changes</button>
      <button class="primary" id="approve">${icon("check")} Approve</button></div>`);
    detail.querySelector("#approve")!.addEventListener("click", () => verdict(i, true));
    detail.querySelector("#revise")!.addEventListener("click", () => verdict(i, false));
  };
}
