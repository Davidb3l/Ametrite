// Ametrite web server — one board, every registered workspace.
// Reads: bun:sqlite per workspace. Writes: shell to `amt`. Zero npm deps.
import { Database } from "bun:sqlite";
import { existsSync, readFileSync, realpathSync, statSync } from "node:fs";
import { join, dirname, resolve, basename } from "node:path";
import { homedir } from "node:os";
import index from "./index.html";
import { BOARD_HOSTNAME, guarded } from "./guard";
import { search } from "./search";

// 1776 — a local-first declaration of independence from cloud SaaS.
// This parse must agree with `ui_port()` in crates/amt/src/main.rs, which
// advertises the board's address in the doctor envelope (SUITE_CONTRACTS §3.2):
// anything unparseable, empty, out of u16 range, or 0 falls back to the default,
// so doctor can never point peers at a port the board never bound.
const PORT = ((raw: string | undefined): number => {
  if (raw === undefined) return 1776;
  const n = Number(raw.trim());
  return Number.isInteger(n) && n > 0 && n <= 65535 ? n : 1776;
})(process.env.AMT_PORT);

type Workspace = { alias: string; root: string; db: Database | null };
const workspaces = new Map<string, Workspace>();

function slug(s: string): string {
  return s.toLowerCase().replace(/[^a-z0-9]+/g, "-").replace(/^-|-$/g, "") || "workspace";
}

// Match the registry's canonical roots when a workspace is also discovered
// through a symlink (including /var -> /private/var on macOS).
function canonicalRoot(root: string) {
  try { return realpathSync(root); }
  catch { return resolve(root); }
}

function addWorkspace(alias: string, root: string) {
  if (existsSync(join(root, ".ametrite", "ametrite.db")) && !workspaces.has(alias)) {
    workspaces.set(alias, { alias, root: canonicalRoot(root), db: null });
  }
}

// Registry first (AMT_REGISTRY or ~/.ametrite/registry.json), then
// AMT_WORKSPACE / cwd walk-up. Honors the same override as the `amt` engine
// so the board and the CLI never read different registries.
const registryPath = process.env.AMT_REGISTRY ?? join(homedir(), ".ametrite", "registry.json");

function readRegistry(): Record<string, string> {
  try {
    return (JSON.parse(readFileSync(registryPath, "utf8")).workspaces ?? {}) as Record<string, string>;
  } catch {
    return {};
  }
}

// (Re-)read the registry and add any workspaces we aren't tracking yet.
// Returns the newly-added aliases so a live update can be announced (AMT-10).
function syncRegistry(): string[] {
  const before = new Set(workspaces.keys());
  for (const [alias, root] of Object.entries(readRegistry())) addWorkspace(alias, String(root));
  return [...workspaces.keys()].filter((a) => !before.has(a));
}
syncRegistry();
if (process.env.AMT_WORKSPACE) {
  const root = canonicalRoot(process.env.AMT_WORKSPACE);
  const existing = [...workspaces.values()].find((w) => w.root === root);
  if (!existing) addWorkspace(slug(basename(root)), root);
} else {
  let dir = canonicalRoot(process.cwd());
  while (true) {
    if (existsSync(join(dir, ".ametrite", "ametrite.db"))) {
      if (![...workspaces.values()].some((w) => w.root === dir)) {
        addWorkspace(slug(basename(dir)), dir);
      }
      break;
    }
    const parent = dirname(dir);
    if (parent === dir) break;
    dir = parent;
  }
}
if (workspaces.size === 0) {
  console.error("no workspaces found — run `amt init` in a repo (auto-registers) or `amt ws add <path>`");
  process.exit(1);
}
const defaultAlias =
  process.env.AMT_WORKSPACE
    ? [...workspaces.values()].find((w) => w.root === canonicalRoot(process.env.AMT_WORKSPACE!))?.alias
    : undefined;

function dbOf(ws: Workspace): Database {
  // Not readonly: a WAL database needs the connection to be able to
  // (re)create -shm/-wal sidecars — which is also why we can NOT open with
  // create:false: stripping SQLITE_OPEN_CREATE forbids creating a missing
  // -wal sidecar too, and a workspace whose -wal was cleaned up then fails
  // every query with SQLITE_CANTOPEN while opening fine (seen live on
  // carbillpro). A deleted workspace must still read as GONE rather than be
  // resurrected as an empty db inside someone's repo, so check the file
  // ourselves and throw the same shape the recovery layer already handles.
  const path = join(ws.root, ".ametrite", "ametrite.db");
  if (!ws.db) {
    if (!existsSync(path)) {
      throw Object.assign(new Error(`no database at ${path}`), { code: "SQLITE_CANTOPEN" });
    }
    const db = new Database(path);
    // A freshly-opened file with no meta table is not a workspace: either the
    // existsSync/open race just resurrected an empty db, or an `amt init` is
    // mid-flight. Don't cache it (and NEVER delete it — init may own it);
    // report gone so the recovery layer treats it like a missing db.
    try {
      db.query("SELECT 1 FROM meta LIMIT 1").get();
    } catch {
      try {
        db.close();
      } catch {}
      throw Object.assign(new Error(`not an ametrite database at ${path}`), { code: "SQLITE_CANTOPEN" });
    }
    ws.db = db;
  }
  return ws.db;
}

function wsOf(req: Request): Workspace {
  const alias = new URL(req.url).searchParams.get("ws");
  // Explicit aliases are validated before the handler runs. Only an omitted
  // workspace may use the default, especially for writes.
  if (alias !== null) return workspaces.get(alias)!;
  return workspaces.get(defaultAlias ?? "") ?? workspaces.values().next().value!;
}

function findAmt(): string {
  if (process.env.AMT_BIN) return process.env.AMT_BIN;
  const repo = dirname(import.meta.dir);
  const exe = process.platform === "win32" ? "amt.exe" : "amt";
  // A checkout may have an older installed release alongside a fresh dev build.
  const builds = ["release", "debug"].map(profile => join(dirname(repo), "target", profile, exe))
    .filter(path => existsSync(path));
  return builds.sort((a, b) => statSync(b).mtimeMs - statSync(a).mtimeMs)[0] ?? "amt";
}
const amtBin = findAmt();

// ---------- write path: every mutation shells to the Rust engine ----------
async function amt(ws: Workspace, args: string[]): Promise<Response> {
  const proc = Bun.spawn([amtBin, "--workspace", ws.root, "--json", ...args], {
    stdout: "pipe",
    stderr: "pipe",
  });
  const [out, err] = await Promise.all([
    new Response(proc.stdout).text(),
    new Response(proc.stderr).text(),
  ]);
  const code = await proc.exited;
  if (code !== 0) {
    return Response.json({ error: err.replace(/^error:\s*/, "").trim() || "amt failed" }, { status: 400 });
  }
  return new Response(out, { headers: { "content-type": "application/json" } });
}

// ---------- read path: direct SQL ----------
// Single source for priority ordering on the web side (mirrors Rust
// `model::PRIORITIES`). Both the SQL rank below and the cross-workspace inbox
// sort derive from this array, so reordering priorities means editing one line.
const PRIORITIES = ["urgent", "high", "medium", "low", "none"] as const;
const priorityRank = (p: string): number => {
  const i = (PRIORITIES as readonly string[]).indexOf(p);
  return i < 0 ? PRIORITIES.length : i;
};
const PRIORITY_RANK =
  "CASE i.priority " +
  PRIORITIES.map((p, i) => `WHEN '${p}' THEN ${i}`).join(" ") +
  ` ELSE ${PRIORITIES.length} END`;
// `blocked`: 1 when this issue has at least one OPEN blocker (a `blocks` edge
// whose blocker isn't done/canceled) — the chain-icon signal (R3), matching the
// engine's claimable predicate. The `blocks` table only exists at schema v4+;
// the web layer never migrates (only the `amt` engine does), so a workspace
// still on v3 has no `blocks` table. Detect it per-DB and fall back to
// `blocked = 0` there, so the board serves un-migrated workspaces without
// erroring. Once any `amt` command migrates that workspace, the icon appears.
const hasBlocksCache = new WeakMap<Database, boolean>();
function hasBlocks(db: Database): boolean {
  let v = hasBlocksCache.get(db);
  if (v === undefined) {
    v = !!db.query("SELECT 1 FROM sqlite_master WHERE type='table' AND name='blocks'").get();
    if (v) hasBlocksCache.set(db, v); // a live migration may add the table
  }
  return v;
}
function issueSelect(db: Database): string {
  const blocked = hasBlocks(db)
    ? `EXISTS(
           SELECT 1 FROM blocks b JOIN issues bi
             ON bi.doc_id = (SELECT doc_id FROM documents WHERE id = b.blocker)
           WHERE b.blocked = d.id AND bi.status NOT IN ('done','canceled')
         )`
    : "0";
  return `
  SELECT d.doc_id, d.id, d.title, i.status, i.priority, i.project, i.assignee,
         i.parent_id AS parent, i.due, i.claimed_by, i.claim_expires_at,
         d.created_at, d.updated_at,
         (SELECT json_group_array(tag) FROM (
            SELECT DISTINCT tag FROM tags WHERE doc_id = d.doc_id ORDER BY tag
         )) AS labels,
         ${blocked} AS blocked
  FROM documents d JOIN issues i ON i.doc_id = d.doc_id`;
}

function withLabels(db: Database, rows: any[]): any[] {
  const stmt = db.query("SELECT DISTINCT tag FROM tags WHERE doc_id = ? ORDER BY tag");
  for (const r of rows) {
    r.labels = stmt.all(r.doc_id).map((t: any) => t.tag);
    delete r.doc_id;
  }
  return rows;
}

function listIssues(db: Database, params: URLSearchParams): any[] {
  let sql = `${issueSelect(db)} WHERE 1=1`;
  const args: any[] = [];
  if (params.get("status")) {
    sql += " AND i.status = ?";
    args.push(params.get("status"));
  } else if (!params.get("all")) {
    sql += " AND i.status NOT IN ('done','canceled')";
  }
  for (const [key, col] of [["project", "i.project"], ["assignee", "i.assignee"]] as const) {
    if (params.get(key)) {
      sql += ` AND ${col} = ?`;
      args.push(params.get(key));
    }
  }
  if (params.get("label")) {
    sql += " AND EXISTS(SELECT 1 FROM tags t WHERE t.doc_id = d.doc_id AND t.tag = lower(?))";
    args.push(params.get("label"));
  }
  // Board and Inbox totals depend on the complete set of matching summaries.
  sql += ` ORDER BY ${PRIORITY_RANK}, d.created_at, d.doc_id`;
  const rows = db.query(sql).all(...args) as any[];
  for (const row of rows) {
    row.labels = JSON.parse(row.labels);
    delete row.doc_id;
  }
  return rows;
}

function getIssue(db: Database, id: string): any | null {
  const row: any = db.query(`${issueSelect(db)} WHERE d.id = ?`).get(id);
  if (!row) return null;
  const docId = row.doc_id;
  delete row.doc_id;
  row.labels = JSON.parse(row.labels);
  if (hasBlocks(db)) {
    // Match the CLI: only open blockers, but all downstream dependencies.
    row.blockers = db.query(`
      SELECT d.id, d.type, d.title FROM blocks b JOIN documents d ON d.id = b.blocker
      JOIN issues i ON i.doc_id = d.doc_id
      WHERE b.blocked = ? AND i.status NOT IN ('done','canceled') ORDER BY d.id
    `).all(row.id);
    row.blocks = db.query(`
      SELECT d.id, d.type, d.title FROM blocks b JOIN documents d ON d.id = b.blocked
      WHERE b.blocker = ? ORDER BY d.id
    `).all(row.id);
  }
  row.body = (db.query("SELECT body FROM documents WHERE id = ?").get(id) as any)?.body ?? "";
  row.activity = db
    .query("SELECT seq, at, author, kind, body FROM activity WHERE doc_id = ? ORDER BY seq")
    .all(docId);
  row.backlinks = backlinksOf(db, docId);
  row.decisions = listDecisions(db, row.id);
  if (row.status === "in_review") {
    row.handoff = db.query(`
      SELECT d.id, d.title, d.body, d.updated_at FROM links l
      JOIN documents d ON d.doc_id = l.source_doc_id
      JOIN tags t ON t.doc_id = d.doc_id AND t.tag = 'handoff'
      WHERE l.target_doc_id = ? AND d.type = 'note'
      ORDER BY d.updated_at DESC, d.doc_id DESC LIMIT 1
    `).get(docId);
  }
  return row;
}

function listDecisions(db: Database, issue?: string | null): any[] {
  let sql = `
    SELECT d.id, d.title, ${issue ? "d.body," : ""} dc.resolves, dc.status, dc.superseded_by, d.created_at
    FROM decisions dc JOIN documents d ON d.doc_id = dc.doc_id`;
  const args: any[] = [];
  if (issue) {
    sql += " WHERE dc.resolves = ?";
    args.push(issue);
  }
  sql += " ORDER BY dc.decision_num";
  return db.query(sql).all(...args) as any[];
}

function backlinksOf(db: Database, docId: number): any[] {
  return db
    .query(
      `SELECT DISTINCT d.id, d.type, d.title FROM links l
       JOIN documents d ON d.doc_id = l.source_doc_id
       WHERE l.target_doc_id = ? ORDER BY d.id`
    )
    .all(docId);
}

function getDoc(db: Database, id: string): any | null {
  const row: any = db
    .query("SELECT doc_id, id, type, title, body, created_at, updated_at FROM documents WHERE id = ? OR lower(title) = lower(?) LIMIT 1")
    .get(id, id);
  if (!row) return null;
  row.tags = db.query("SELECT DISTINCT tag FROM tags WHERE doc_id = ? ORDER BY tag").all(row.doc_id).map((t: any) => t.tag);
  row.backlinks = backlinksOf(db, row.doc_id);
  delete row.doc_id;
  return row;
}


// ---------- SSE: poll the registry + every workspace's data_version ----------
const sseClients = new Set<ReadableStreamDefaultController>();
const versions = new Map<string, number>();

function broadcast(event: string, data: string) {
  for (const c of sseClients) {
    try {
      c.enqueue(`event: ${event}\ndata: ${data}\n\n`);
    } catch {}
  }
}

let registryMtime = (() => {
  try {
    return statSync(registryPath).mtimeMs;
  } catch {
    return 0;
  }
})();

// Activity events with rowid > since (the R4 event stream), oldest first.
// `activity.rowid` is a global monotonic cursor, matching store::events.
function eventsSince(db: Database, since: number, limit: number): any[] {
  return db
    .query(
      `SELECT a.rowid AS cursor, d.id, d.type, a.seq, a.at, a.author, a.kind, a.body
       FROM activity a JOIN documents d ON d.doc_id = a.doc_id
       WHERE a.rowid > ? ORDER BY a.rowid LIMIT ?`
    )
    .all(since, limit);
}
function eventsTip(db: Database): number {
  return (db.query("SELECT COALESCE(MAX(rowid),0) AS c FROM activity").get() as any).c;
}
const cursors = new Map<string, number>(); // per-workspace last-emitted event cursor

setInterval(() => {
  // Pick up workspaces registered since boot (e.g. `amt init` in a new repo)
  // without a restart, then tell open boards to refresh their sidebar (AMT-10).
  try {
    const m = statSync(registryPath).mtimeMs;
    if (m !== registryMtime) {
      registryMtime = m;
      const added = syncRegistry();
      if (added.length) broadcast("workspaces", JSON.stringify({ added }));
    }
  } catch {}

  for (const ws of workspaces.values()) {
    if (!ws.db) continue; // only poll workspaces someone has looked at
    let v: number;
    try {
      v = (ws.db.query("PRAGMA data_version").get() as any).data_version;
    } catch (e) {
      // AMT-27: a workspace re-created underneath us kills the cached handle
      // with SQLITE_IOERR_VNODE — reopen so polling (and the board) heal.
      if (isDbGoneError(e)) evictDb(ws);
      continue;
    }
    if (!cursors.has(ws.alias)) cursors.set(ws.alias, eventsTip(ws.db)); // start at tip
    else {
      // `amt gc --archive-older-than` deletes high-rowid activity, and SQLite
      // reuses freed rowids — after archival the tip can sit BELOW our cursor,
      // which would silence the stream forever (new rows never exceed it).
      // Clamp back to the live tip so the stream resumes with the next event.
      const tip = eventsTip(ws.db);
      if (tip < cursors.get(ws.alias)!) cursors.set(ws.alias, tip);
    }
    if (versions.has(ws.alias) && versions.get(ws.alias) !== v) {
      broadcast("change", JSON.stringify({ ws: ws.alias }));
      // Push the actual new activity rows so live consumers (R4 event stream)
      // react without re-fetching the whole board. Drain fully — a burst larger
      // than one batch must not be stranded until the next unrelated commit.
      try {
        for (;;) {
          const batch = eventsSince(ws.db, cursors.get(ws.alias)!, 500);
          for (const e of batch) {
            broadcast("activity", JSON.stringify({ ws: ws.alias, ...e }));
            cursors.set(ws.alias, e.cursor);
          }
          if (batch.length < 500) break;
        }
      } catch {}
    }
    versions.set(ws.alias, v);
  }
}, 400);

function json(data: any, status = 200): Response {
  return Response.json(data, { status });
}

// Keep values such as Markdown lists attached to their flag so clap treats
// leading hyphens as text, even when the value looks like another option.
const flag = (name: string, v: unknown): string[] => v == null ? [] : [`--${name}=${v}`];

const routes: Record<string, any> = {
    "/": index,
    // Aggregate routes iterate EVERY workspace, so one dead workspace must
    // degrade to a skipped entry — never an error. Letting the error reach the
    // recovery wrapper is actively harmful here: wsOf(req) resolves to the
    // CLIENT'S workspace, so the wrapper would evict (and broadcast for) a
    // healthy db while the whole sidebar 503s — a self-sustaining refetch
    // storm. Review finding; the per-workspace catch is the fix.
    "/api/workspaces": () =>
      json(
        [...workspaces.values()].flatMap((ws) => {
          try {
            const meta = Object.fromEntries(
              (dbOf(ws).query("SELECT key, value FROM meta").all() as any[]).map((r) => [r.key, r.value])
            );
            const counts = dbOf(ws).query(
              "SELECT COUNT(*) AS open, COUNT(*) FILTER (WHERE status='in_review') AS reviews FROM issues WHERE status NOT IN ('done','canceled')"
            ).get() as { open: number; reviews: number };
            return [{ alias: ws.alias, name: meta.workspace_name, prefix: meta.id_prefix, root: ws.root, open_issues: counts.open, reviews: counts.reviews }];
          } catch (e) {
            if (!isDbGoneError(e)) throw e;
            evictDb(ws); // heals it if it's back; stays quietly absent if not
            return [];
          }
        })
      ),
    // Inbox: every workspace's open issues in one globally priority-sorted
    // list, each row tagged with its workspace (R1 cross-workspace view).
    "/api/inbox": () => {
        const out: any[] = [];
        for (const ws of workspaces.values()) {
            try {
                const db = dbOf(ws);
                const name = (db.query("SELECT value FROM meta WHERE key = 'workspace_name'").get() as any)?.value ?? ws.alias;
                for (const r of listIssues(db, new URLSearchParams())) {
                    r.workspace = ws.alias;
                    r.workspace_name = name;
                    out.push(r);
                }
            } catch (e) {
                // Same degradation rule as /api/workspaces (see comment there).
                if (!isDbGoneError(e)) throw e;
                evictDb(ws);
            }
        }
        out.sort((a, b) => priorityRank(a.priority) - priorityRank(b.priority) || a.created_at.localeCompare(b.created_at));
        return json(out);
    },
    "/api/workspace": (req) => {
      const ws = wsOf(req);
      const meta = Object.fromEntries(
        (dbOf(ws).query("SELECT key, value FROM meta").all() as any[]).map((r) => [r.key, r.value])
      );
      return json({ name: meta.workspace_name, prefix: meta.id_prefix, alias: ws.alias });
    },
    "/api/issues": {
      GET: (req) => json(listIssues(dbOf(wsOf(req)), new URL(req.url).searchParams)),
      POST: async (req) => {
        const b: any = await req.json();
        if (!b.title) return json({ error: "title required" }, 400);
        return amt(wsOf(req), [
          "issue", "create", ...flag("title", b.title),
          ...flag("body", b.body), ...flag("priority", b.priority),
          ...flag("project", b.project), ...flag("assignee", b.assignee),
          ...(b.labels ?? []).flatMap((l: string) => flag("label", l)),
        ]);
      },
    },
    "/api/issues/:id": {
      GET: (req) => {
        const issue = getIssue(dbOf(wsOf(req)), req.params.id);
        return issue ? json(issue) : json({ error: "not found" }, 404);
      },
      PATCH: async (req) => {
        const b: any = await req.json();
        return amt(wsOf(req), [
          "issue", "update", req.params.id,
          ...flag("status", b.status), ...flag("priority", b.priority),
          ...flag("title", b.title), ...flag("body", b.body),
          ...flag("assignee", b.assignee), ...flag("project", b.project),
          ...flag("due", b.due),
          ...(b.add_labels ?? []).flatMap((l: string) => flag("add-label", l)),
          ...(b.remove_labels ?? []).flatMap((l: string) => flag("remove-label", l)),
        ]);
      },
    },
    "/api/issues/:id/review": {
      POST: async (req) => {
        const b: any = await req.json();
        if (!["approve", "request-changes"].includes(b?.action) ||
            typeof b.updated_at !== "string" || !b.updated_at ||
            !Number.isSafeInteger(b.seq) || b.seq < 0 ||
            typeof b.comment !== "string" || (b.action === "request-changes" && !b.comment.trim())) {
          return json({ error: "Provide a review action, issue version and feedback for requested changes." }, 400);
        }
        return amt(wsOf(req), [
          "review", req.params.id, b.action, ...flag("comment", b.comment),
          ...flag("expected-updated-at", b.updated_at), ...flag("expected-seq", b.seq),
        ]);
      },
    },
    "/api/issues/:id/comments": {
      POST: async (req) => {
        const b: any = await req.json();
        if (!b.body) return json({ error: "body required" }, 400);
        return amt(wsOf(req), ["issue", "comment", req.params.id, ...flag("body", b.body), ...flag("author", b.author)]);
      },
    },
    "/api/decisions": {
      GET: (req) => json(listDecisions(dbOf(wsOf(req)), new URL(req.url).searchParams.get("issue"))),
      POST: async (req) => {
        const b: any = await req.json();
        if (!b.title || !b.issue) return json({ error: "title and issue required" }, 400);
        return amt(wsOf(req), [
          "decide", ...flag("issue", b.issue), ...flag("title", b.title),
          ...flag("body", b.body), ...flag("status", b.status),
          ...flag("supersedes", b.supersedes), ...flag("author", b.author),
        ]);
      },
    },
    "/api/notes": {
      GET: (req) => {
        const db = dbOf(wsOf(req));
        return json(
          withLabels(
            db,
            db.query(
              "SELECT doc_id, id, title, updated_at FROM documents WHERE type = 'note' ORDER BY updated_at DESC"
            ).all() as any[]
          )
        );
      },
      POST: async (req) => {
        const b: any = await req.json();
        if (!b.title) return json({ error: "title required" }, 400);
        return amt(wsOf(req), [
          "note", "create", ...flag("title", b.title), ...flag("body", b.body),
          ...(b.tags ?? []).flatMap((t: string) => flag("tag", t)),
        ]);
      },
    },
    "/api/projects": (req) =>
      json(dbOf(wsOf(req)).query("SELECT id, title FROM documents WHERE type = 'project' ORDER BY title").all()),
    // The wikilink graph (R6): every document as a node, every resolved link as
    // an edge. Powers the force-directed graph view.
    "/api/graph": (req) => {
      const db = dbOf(wsOf(req));
      const nodes = db.query("SELECT id, type, title FROM documents ORDER BY id").all();
      const edges = db
        .query(
          `SELECT DISTINCT s.id AS source, t.id AS target
           FROM links l
           JOIN documents s ON s.doc_id = l.source_doc_id
           JOIN documents t ON t.doc_id = l.target_doc_id
           WHERE l.target_doc_id IS NOT NULL AND s.doc_id != t.doc_id`
        )
        .all();
      return json({ nodes, edges });
    },
    "/api/docs/:id": (req) => {
      const doc = getDoc(dbOf(wsOf(req)), decodeURIComponent(req.params.id));
      return doc ? json(doc) : json({ error: "not found" }, 404);
    },
    "/api/search": (req) => json(search(dbOf(wsOf(req)), new URL(req.url).searchParams)),
    // Fleet visibility (R9) — reuse the engine so the roster/stats logic lives
    // in exactly one place. `amt` shells out and already emits JSON.
    "/api/agents": (req) => amt(wsOf(req), ["agents"]),
    "/api/stats": (req) => {
      const since = new URL(req.url).searchParams.get("since");
      return amt(wsOf(req), ["stats", ...flag("since", since)]);
    },
    "/api/events": (req) => {
      // REST catch-up: `?since=<cursor>` returns the events after that cursor as
      // a JSON array (poll with the highest cursor to resume). No `since` opens
      // the live SSE stream (hello + change/activity/workspaces frames).
      const sinceParam = new URL(req.url).searchParams.get("since");
      if (sinceParam !== null) {
        // This route is excluded from the recovery wrapper for the SSE
        // stream's sake, so the REST branch carries its own evict+retry.
        const since = Number(sinceParam) || 0;
        const ws = wsOf(req);
        try {
          return json(eventsSince(dbOf(ws), since, 500));
        } catch (e) {
          if (!isDbGoneError(e)) throw e;
          evictDb(ws);
          try {
            return json(eventsSince(dbOf(ws), since, 500));
          } catch (e2) {
            if (isDbGoneError(e2)) return json({ error: `workspace '${ws.alias}' database is unavailable` }, 503);
            throw e2;
          }
        }
      }
      let ctrl: ReadableStreamDefaultController;
      const stream = new ReadableStream({
        start(c) {
          ctrl = c;
          sseClients.add(c);
          c.enqueue("event: hello\ndata: {}\n\n");
        },
        cancel() {
          sseClients.delete(ctrl);
        },
      });
      return new Response(stream, {
        headers: {
          "content-type": "text/event-stream",
          "cache-control": "no-cache",
          connection: "keep-alive",
        },
      });
    },
};

// ---------- AMT-27: self-heal cached connections ----------
// A workspace whose ametrite.db is deleted and re-created (amt init anew)
// leaves this long-running server holding a handle to the unlinked inode;
// every query then fails with SQLITE_IOERR_VNODE until a human restarts the
// service. Instead: recognize the io-flavored errors, drop the cached
// connection, reopen from the registry path, and retry the request once.
function isDbGoneError(e: any): boolean {
  const code = String(e?.code ?? "");
  return (
    code.startsWith("SQLITE_IOERR") ||
    code === "SQLITE_NOTADB" ||
    code === "SQLITE_CANTOPEN" ||
    code === "SQLITE_READONLY_DBMOVED"
  );
}

const lastRecoveryBroadcast = new Map<string, number>();
function evictDb(ws: Workspace) {
  try {
    ws.db?.close();
  } catch {}
  ws.db = null;
  versions.delete(ws.alias);
  // Reopen eagerly when the db is back so SSE polling resumes, and nudge open
  // boards to refetch — the workspace heals live, no reload needed. VERIFY
  // with a real query first: a bare open can succeed while every query still
  // fails, and broadcasting that false recovery creates a feedback storm
  // (browser refetch → error → evict → broadcast → …) that also starves the
  // client's change debounce for every other workspace. Seen live.
  try {
    dbOf(ws).query("SELECT 1 FROM meta LIMIT 1").get();
    // Rate-limit the recovery announcement: a verify that passes while real
    // queries still fail (page-selective IOERR) would otherwise turn every
    // refetch into another evict+broadcast — an unthrottled feedback loop.
    const now = Date.now();
    if ((lastRecoveryBroadcast.get(ws.alias) ?? 0) + 5000 < now) {
      lastRecoveryBroadcast.set(ws.alias, now);
      broadcast("change", JSON.stringify({ ws: ws.alias }));
    }
  } catch {
    try {
      ws.db?.close();
    } catch {}
    ws.db = null; // truly gone/broken: stay evicted, a later request retries
  }
}

// GET-only: a retried mutation would re-read an already-consumed request body,
// and every mutation shells out to `amt` rather than touching sqlite anyway.
function withDbRecovery(handler: (req: any) => any) {
  return async (req: any) => {
    try {
      return await handler(req);
    } catch (e) {
      if (!isDbGoneError(e)) throw e;
      const ws = wsOf(req);
      console.error(`workspace '${ws.alias}': ${(e as any)?.code} — reopening (db replaced?)`);
      evictDb(ws);
      try {
        return await handler(req);
      } catch (e2) {
        if (isDbGoneError(e2)) {
          return json(
            { error: `workspace '${ws.alias}' database is unavailable — re-run \`amt init\` there or \`amt ws remove ${ws.alias}\`` },
            503
          );
        }
        throw e2;
      }
    }
  };
}
for (const [path, entry] of Object.entries(routes)) {
  if (path === "/" || path === "/api/events") continue; // static page + SSE stream
  if (typeof entry === "function") routes[path] = withDbRecovery(entry);
  else if (entry && typeof entry === "object" && typeof entry.GET === "function") {
    entry.GET = withDbRecovery(entry.GET);
  }
}

// AMT-34: every API handler checks Host and Origin before it runs (guard.ts).
// "/" is the static page bundle and carries no workspace data.
for (const [path, entry] of Object.entries(routes)) {
  if (path === "/") continue;
  const wrap = (handler: (req: any) => any) => guarded((req) => {
    // Aggregate views must still work when a saved workspace disappears.
    if (path !== "/api/workspaces" && path !== "/api/inbox") {
      const alias = new URL(req.url).searchParams.get("ws");
      if (alias !== null && !workspaces.has(alias)) {
        return json({ error: `Unknown workspace “${alias}”. Select a workspace in the sidebar.` }, 404);
      }
    }
    return handler(req);
  }, PORT);
  let wrapped = 0;
  if (typeof entry === "function") {
    routes[path] = wrap(entry);
    wrapped++;
  } else if (entry && typeof entry === "object") {
    for (const [method, h] of Object.entries(entry)) {
      if (typeof h === "function") {
        entry[method] = wrap(h as any);
        wrapped++;
      }
    }
  }
  // A route that serves data without a handler (a static Response, say) would
  // bypass the guard; refuse to start rather than serve it unchecked.
  if (wrapped === 0) throw new Error(`route ${path} has no handler to guard`);
}

Bun.serve({
  // Loopback only: the board has no authentication (AMT-34).
  hostname: BOARD_HOSTNAME,
  port: PORT,
  idleTimeout: 0,
  routes,
});

console.log(`ametrite ▸ ${workspaces.size} workspace(s): ${[...workspaces.keys()].join(", ")}`);
console.log(`ametrite ▸ http://localhost:${PORT}`);
