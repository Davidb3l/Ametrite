import { afterAll, beforeAll, describe, expect, test } from "bun:test";
import { Database } from "bun:sqlite";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { networkInterfaces, tmpdir } from "node:os";
import { join } from "node:path";
import { rejectReason } from "./guard";

const PORT = 1776;
const req = (method: string, headers: Record<string, string>) =>
  new Request(`http://localhost:${PORT}/api/issues`, { method, headers });

describe("rejectReason (AMT-34)", () => {
  test("the board's own page may read and write", () => {
    for (const host of [`localhost:${PORT}`, `127.0.0.1:${PORT}`]) {
      expect(rejectReason(req("GET", { host }), PORT)).toBeNull();
      const own = { host, origin: `http://${host}`, "sec-fetch-site": "same-origin" };
      expect(rejectReason(req("POST", own), PORT)).toBeNull();
      expect(rejectReason(req("PATCH", own), PORT)).toBeNull();
    }
  });

  test("local non-browser clients (no Origin, no Sec-Fetch-Site) may write", () => {
    expect(rejectReason(req("POST", { host: `localhost:${PORT}` }), PORT)).toBeNull();
  });

  test("a foreign Host is refused for reads too (DNS rebinding)", () => {
    expect(rejectReason(req("GET", { host: `attacker.example:${PORT}` }), PORT)).toContain("host");
    // Right name, wrong port: some other local service's page, not the board.
    expect(rejectReason(req("GET", { host: "localhost:3000" }), PORT)).toContain("host");
    // The board binds IPv4 only, so the IPv6 name never legitimately reaches it.
    expect(rejectReason(req("GET", { host: `[::1]:${PORT}` }), PORT)).toContain("host");
    expect(rejectReason(req("GET", {}), PORT)).toContain("host");
  });

  test("a mutation from another origin is refused", () => {
    const host = `localhost:${PORT}`;
    for (const origin of ["https://evil.example", "null", "http://localhost:3000"]) {
      expect(rejectReason(req("POST", { host, origin }), PORT)).toContain("cross-origin");
    }
    // Origin stripped but the browser still says cross-site.
    expect(rejectReason(req("PATCH", { host, "sec-fetch-site": "cross-site" }), PORT)).toContain("cross-site");
    expect(rejectReason(req("POST", { host, "sec-fetch-site": "same-site" }), PORT)).toContain("cross-site");
  });

  test("Host and Origin compare case-insensitively", () => {
    const host = `LOCALHOST:${PORT}`;
    expect(rejectReason(req("POST", { host, origin: `HTTP://LocalHost:${PORT}` }), PORT)).toBeNull();
  });
});

// End to end against the real server: the attack the review reproduced must
// now get a 403, and the board must not be reachable off-host.
describe("board server", () => {
  const port = 20000 + Math.floor(Math.random() * 40000);
  const base = `http://127.0.0.1:${port}`;
  let dir = "";
  let proc: ReturnType<typeof Bun.spawn> | null = null;

  beforeAll(async () => {
    dir = mkdtempSync(join(tmpdir(), "amt-guard-"));
    // Enough of the schema for workspace, board, detail and Inbox reads.
    mkdirSync(join(dir, ".ametrite"));
    const db = new Database(join(dir, ".ametrite", "ametrite.db"));
    db.run("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)");
    db.run("INSERT INTO meta VALUES ('workspace_name', 'Guard'), ('id_prefix', 'GD')");
    db.exec(`
      CREATE TABLE documents (doc_id INTEGER PRIMARY KEY, id TEXT, title TEXT, type TEXT, body TEXT, created_at TEXT, updated_at TEXT);
      CREATE TABLE issues (doc_id INTEGER PRIMARY KEY, status TEXT, priority TEXT, project TEXT, assignee TEXT, parent_id TEXT, due TEXT, claimed_by TEXT, claim_expires_at TEXT);
      CREATE TABLE tags (doc_id INTEGER, tag TEXT);
      CREATE TABLE blocks (blocker TEXT, blocked TEXT);
      CREATE TABLE activity (doc_id INTEGER, seq INTEGER, at TEXT, author TEXT, kind TEXT, body TEXT);
      CREATE TABLE links (source_doc_id INTEGER, target_doc_id INTEGER);
      CREATE TABLE decisions (doc_id INTEGER, resolves TEXT, status TEXT, superseded_by TEXT, decision_num INTEGER);
      WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n < 502)
      INSERT INTO documents SELECT n, 'GD-' || n, 'Issue ' || n, 'issue', '', '2026-01-01', '2026-01-01' FROM seq;
      INSERT INTO issues(doc_id, status, priority)
        SELECT doc_id, CASE WHEN doc_id=1 THEN 'done' ELSE 'todo' END, 'none' FROM documents;
      INSERT INTO blocks VALUES ('GD-1','GD-3'), ('GD-2','GD-3'), ('GD-3','GD-4');
      INSERT INTO tags VALUES (502,'web'), (502,'bug'), (502,'bug');
      UPDATE issues SET status='in_review' WHERE doc_id=3;
      INSERT INTO documents VALUES
        (503,'old','Older','note','Old context','2026-01-01','2026-01-01'),
        (504,'new','Latest','note','New context','2026-01-02','2026-01-02'),
        (505,'unrelated','Other','note','Skip me','2026-01-03','2026-01-03'),
        (506,'D-1','Decision','decision','Rationale','2026-01-03','2026-01-03');
      INSERT INTO tags VALUES (503,'handoff'), (504,'handoff'), (505,'handoff');
      INSERT INTO links VALUES (503,3), (504,3), (505,4);
      INSERT INTO decisions VALUES (506,'GD-3','active',NULL,1);
    `);
    db.close();
    writeFileSync(join(dir, "registry.json"), JSON.stringify({ workspaces: { guard: dir + "/." } }));
    // Echo each argument on its own line. No write can reach a real amt.
    const stub = join(dir, "args-only");
    if (process.platform !== "win32") {
      writeFileSync(stub, `#!/bin/sh
printf '%s\\n' "$@"
`, { mode: 0o700 });
    }
    proc = Bun.spawn([process.execPath, "run", join(import.meta.dir, "server.ts")], {
      cwd: dir,
      env: {
        ...process.env,
        AMT_REGISTRY: join(dir, "registry.json"),
        AMT_PORT: String(port),
        AMT_WORKSPACE: "",
        AMT_BIN: stub,
      },
      stdout: "ignore",
      stderr: "pipe",
    });
    for (let i = 0; i < 80; i++) {
      if (proc.exitCode !== null) {
        throw new Error(`board exited ${proc.exitCode}: ${await new Response(proc.stderr as ReadableStream).text()}`);
      }
      try {
        await fetch(`${base}/api/workspaces`);
        return;
      } catch {
        await Bun.sleep(50);
      }
    }
    throw new Error("board did not start");
  });

  afterAll(() => {
    proc?.kill(); // this exact child only
    if (dir) rmSync(dir, { recursive: true, force: true });
  });

  test("same-origin reads work", async () => {
    const res = await fetch(`${base}/api/workspaces`);
    expect(res.status).toBe(200);
    // The registry and cwd refer to the same directory through different paths.
    expect((await res.json()).map((w: any) => w.prefix)).toEqual(["GD"]);
  });

  test("explicit unknown aliases never read or write the default workspace", async () => {
    for (const ws of ["missing", ""]) {
      expect((await fetch(`${base}/api/workspace?ws=${ws}`)).status).toBe(404);
      const res = await fetch(`${base}/api/issues?ws=${ws}`, {
        method: "POST", body: JSON.stringify({ title: "wrong workspace" }),
      });
      expect(res.status).toBe(404);
    }
    expect((await fetch(`${base}/api/workspaces?ws=missing`)).status).toBe(200);
    expect((await (await fetch(`${base}/api/workspace`)).json()).alias).toBe("guard");
  });

  test.skipIf(process.platform === "win32")("Markdown list items stay attached to the CLI body flag", async () => {
    for (const path of ["issues", "issues/GD-3/comments", "notes", "decisions"]) {
      const res = await fetch(`${base}/api/${path}?ws=guard`, {
        method: "POST",
        body: JSON.stringify({ issue: "GD-3", title: "Test", body: "- First step" }),
      });
      expect(res.status).toBe(200);
      expect((await res.text()).split("\n")).toContain("--body=- First step");
    }
  });

  test("Board and Inbox include rows beyond 500, with sorted distinct labels", async () => {
    const board = await (await fetch(`${base}/api/issues?all=1`)).json();
    expect(board).toHaveLength(502);
    expect(board.at(-1).labels).toEqual(["bug", "web"]);
    expect(board[0].labels).toEqual([]);
    const inbox = await (await fetch(`${base}/api/inbox`)).json();
    expect(inbox).toHaveLength(501);
    expect(inbox.some((row: any) => row.id === "GD-502")).toBe(true);
    expect(inbox.some((row: any) => row.status === "done")).toBe(false);
  });

  test("queue counts match review issues and detail includes the latest linked handoff", async () => {
    const [ws] = await (await fetch(`${base}/api/workspaces`)).json();
    const rows = await (await fetch(`${base}/api/issues?status=in_review`)).json();
    expect(ws.reviews).toBe(1);
    expect(rows.map((i: any) => i.id)).toEqual(["GD-3"]);
    const issue = await (await fetch(`${base}/api/issues/GD-3`)).json();
    expect(issue.handoff.body).toBe("New context");
    expect(issue.decisions[0].body).toBe("Rationale");
  });

  test("review rejects incomplete or malformed submissions", async () => {
    const valid = { action: "request-changes", updated_at: "2026-01-01", seq: 3, comment: "Retry" };
    for (const patch of [{ action: "close" }, { updated_at: "" }, { seq: null }, { seq: -1 }, { comment: "  " }]) {
      const res = await fetch(`${base}/api/issues/GD-3/review`, {
        method: "POST", body: JSON.stringify({ ...valid, ...patch }),
      });
      expect(res.status).toBe(400);
    }
  });

  test.skipIf(process.platform === "win32")("review passes the displayed version and feedback in one call", async () => {
    const res = await fetch(`${base}/api/issues/GD-3/review?ws=guard`, {
      method: "POST",
      body: JSON.stringify({ action: "request-changes", updated_at: "2026-01-01", seq: 0, comment: "- Retry" }),
    });
    expect(res.status).toBe(200);
    expect((await res.text()).trim().split("\n").slice(-6)).toEqual([
      "review", "GD-3", "request-changes", "--comment=- Retry", "--expected-updated-at=2026-01-01", "--expected-seq=0",
    ]);
  });

  test("issue detail lists open blockers and downstream issues", async () => {
    const issue = await (await fetch(`${base}/api/issues/GD-3`)).json();
    expect(issue.blockers.map((d: any) => d.id)).toEqual(["GD-2"]);
    expect(issue.blocks.map((d: any) => d.id)).toEqual(["GD-4"]);
    expect(issue.blocked).toBe(1);
  });

  test("a cross-origin text/plain POST is refused before it reaches amt", async () => {
    const res = await fetch(`${base}/api/issues?ws=guard`, {
      method: "POST",
      headers: { origin: "https://evil.example", "content-type": "text/plain" },
      body: JSON.stringify({ title: "cross-origin write" }),
    });
    expect(res.status).toBe(403);
  });

  test("a rebinding Host is refused, including on the live event stream", async () => {
    for (const path of ["/api/workspaces", "/api/issues?ws=guard", "/api/events"]) {
      const res = await fetch(`${base}${path}`, { headers: { host: `attacker.example:${port}` } });
      expect(res.status).toBe(403);
      await res.body?.cancel();
    }
  });

  test("the board is not reachable on a non-loopback address", async () => {
    const lan = Object.values(networkInterfaces())
      .flat()
      .find((a) => a && a.family === "IPv4" && !a.internal)?.address;
    if (!lan) return; // no external interface on this machine: nothing to probe
    const reached = await fetch(`http://${lan}:${port}/api/workspaces`, { signal: AbortSignal.timeout(2000) })
      .then(() => true)
      .catch(() => false);
    expect(reached).toBe(false);
  });
});
