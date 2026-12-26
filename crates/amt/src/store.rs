use crate::db;
use crate::error::{msg, Result};
use crate::model::*;
use crate::wikilink;
use rusqlite::{params, Connection, OptionalExtension, ToSql, Transaction, TransactionBehavior};
use serde::Serialize;

pub struct NewIssue {
    pub title: String,
    pub body: String,
    pub priority: String,
    pub project: Option<String>,
    pub labels: Vec<String>,
    pub assignee: Option<String>,
    pub parent: Option<String>,
    pub due: Option<String>,
    pub author: String,
}

#[derive(Default)]
pub struct IssuePatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub status: Option<String>,
    pub priority: Option<String>,
    /// `Some(None)` clears the field.
    pub project: Option<Option<String>>,
    pub assignee: Option<Option<String>>,
    pub parent: Option<Option<String>>,
    pub due: Option<Option<String>>,
    pub add_labels: Vec<String>,
    pub remove_labels: Vec<String>,
    /// Operator override: change the status of an issue another agent holds
    /// a live lease on (audit-logged, like `release --force`).
    pub force: bool,
}

#[derive(Default)]
pub struct IssueFilter {
    pub status: Vec<String>,
    pub assignee: Option<String>,
    pub project: Option<String>,
    /// Issues carrying ALL of these labels (AMT-48).
    pub labels: Vec<String>,
    /// Issues carrying NONE of these labels.
    pub not_labels: Vec<String>,
    pub claimed: Option<bool>,
    /// Restrict to issues whose live claim is held by this agent.
    pub claimed_by: Option<String>,
    /// Exclude issues claimed by this agent (unclaimed rows still match).
    pub not_claimed_by: Option<String>,
    pub include_closed: bool,
    pub limit: i64,
}

#[derive(Default)]
pub struct SearchFilter {
    pub doc_type: Option<String>,
    pub status: Option<String>,
    pub tag: Option<String>,
    pub project: Option<String>,
    pub limit: i64,
}

fn immediate(conn: &mut Connection) -> Result<Transaction<'_>> {
    Ok(conn.transaction_with_behavior(TransactionBehavior::Immediate)?)
}

fn doc_id_of(conn: &Connection, id: &str) -> Result<i64> {
    conn.query_row("SELECT doc_id FROM documents WHERE id = ?1", [id], |r| {
        r.get(0)
    })
    .optional()?
    .ok_or_else(|| msg(format!("no document with id '{id}'")))
}

/// Resolve a wikilink target: exact id first (NOCASE via collation), then title.
fn resolve_target(conn: &Connection, raw: &str) -> Result<Option<i64>> {
    if let Some(id) = conn
        .query_row("SELECT doc_id FROM documents WHERE id = ?1", [raw], |r| {
            r.get::<_, i64>(0)
        })
        .optional()?
    {
        return Ok(Some(id));
    }
    Ok(conn
        .query_row(
            "SELECT doc_id FROM documents WHERE lower(title) = lower(?1) LIMIT 1",
            [raw],
            |r| r.get(0),
        )
        .optional()?)
}

/// Re-extract wikilinks and #tags from `body` for `doc_id`.
fn refresh_body_derived(conn: &Connection, doc_id: i64, body: &str) -> Result<()> {
    let extracted = wikilink::extract(body);
    conn.execute("DELETE FROM links WHERE source_doc_id = ?1", [doc_id])?;
    conn.execute(
        "DELETE FROM tags WHERE doc_id = ?1 AND src = 'body'",
        [doc_id],
    )?;
    for raw in &extracted.links {
        let target = resolve_target(conn, raw)?;
        conn.execute(
            "INSERT INTO links(source_doc_id, target_raw, target_doc_id) VALUES (?1, ?2, ?3)",
            params![doc_id, raw, target],
        )?;
    }
    for tag in &extracted.tags {
        conn.execute(
            "INSERT OR IGNORE INTO tags(doc_id, tag, src) VALUES (?1, lower(?2), 'body')",
            params![doc_id, tag],
        )?;
    }
    Ok(())
}

/// Point previously-unresolved links at a newly created/renamed document.
fn resolve_dangling(conn: &Connection, doc_id: i64, id: &str, title: &str) -> Result<()> {
    conn.execute(
        "UPDATE links SET target_doc_id = ?1
         WHERE target_doc_id IS NULL
           AND (lower(target_raw) = lower(?2) OR lower(target_raw) = lower(?3))",
        params![doc_id, id, title],
    )?;
    Ok(())
}

/// Normalize labels before they are written: split comma-joined entries,
/// trim, drop empties, and dedupe (first occurrence wins). Without this,
/// `--label "bug,ui"` stored the single label `bug,ui`, which no `--label bug`
/// filter or board chip could find (AMT-45). Case is left to SQLite's
/// `lower()` at insert, the same fold every tag filter uses — Rust's Unicode
/// lowercasing would store `übergabe` where filters look for `Übergabe`.
pub fn split_labels<S: AsRef<str>>(raw: &[S]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for l in raw.iter().flat_map(|r| r.as_ref().split(',')) {
        let l = l.trim();
        if !l.is_empty() && !out.iter().any(|o| o.eq_ignore_ascii_case(l)) {
            out.push(l.to_string());
        }
    }
    out
}

/// A label that `split_labels` would change (comma-joined or padded).
fn is_malformed_label(l: &str) -> bool {
    l.contains(',') || l.trim() != l
}

/// The refusal for changing the status of an issue someone else holds a live
/// lease on. Worded for every surface: MCP and the board have no override.
fn lease_refusal(id: &str, holder: &str, expires: &str) -> crate::error::Error {
    msg(format!(
        "'{id}' is claimed by {holder} until {expires}; only {holder} can change its status \
         until then (an operator can override with `amt issue update --force`)"
    ))
}

/// Preview the lease check for a status change. The write must still enforce
/// the lease inside its transaction.
pub fn check_status_change(
    conn: &Connection,
    key: &str,
    status: &str,
    author: &str,
    force: bool,
) -> Result<()> {
    let issue = load_issue(conn, key, false)?;
    if force || issue.status == status {
        return Ok(());
    }
    let now = db::now(conn)?;
    if let (Some(holder), Some(expires)) = (&issue.claimed_by, &issue.claim_expires_at) {
        if holder != author && *expires >= now {
            return Err(lease_refusal(&issue.id, holder, expires));
        }
    }
    Ok(())
}

fn append_activity(
    conn: &Connection,
    doc_id: i64,
    author: &str,
    kind: &str,
    body: &str,
) -> Result<()> {
    let at = db::now(conn)?;
    conn.execute(
        "INSERT INTO activity(doc_id, seq, at, author, kind, body)
         VALUES (?1, (SELECT COALESCE(MAX(seq),0)+1 FROM activity WHERE doc_id = ?1), ?2, ?3, ?4, ?5)",
        params![doc_id, at, author, kind, body],
    )?;
    Ok(())
}

fn touch(conn: &Connection, doc_id: i64) -> Result<()> {
    let at = db::now(conn)?;
    conn.execute(
        "UPDATE documents SET updated_at = ?1 WHERE doc_id = ?2",
        params![at, doc_id],
    )?;
    Ok(())
}

fn labels_of(conn: &Connection, doc_id: i64) -> Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT DISTINCT tag FROM tags WHERE doc_id = ?1 ORDER BY tag")?;
    let rows = stmt.query_map([doc_id], |r| r.get(0))?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn backlinks_of(conn: &Connection, doc_id: i64) -> Result<Vec<DocRef>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT d.id, d.type, d.title
         FROM links l JOIN documents d ON d.doc_id = l.source_doc_id
         WHERE l.target_doc_id = ?1 ORDER BY d.id",
    )?;
    let rows = stmt.query_map([doc_id], |r| {
        Ok(DocRef {
            id: r.get(0)?,
            doc_type: r.get(1)?,
            title: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Docs this doc links *out* to (resolved forward wikilinks) — the notes/issues
/// an issue references. Complements `backlinks_of` (inbound) for context packs.
fn forward_links_of(conn: &Connection, doc_id: i64) -> Result<Vec<DocRef>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT d.id, d.type, d.title
         FROM links l JOIN documents d ON d.doc_id = l.target_doc_id
         WHERE l.source_doc_id = ?1 AND l.target_doc_id IS NOT NULL ORDER BY d.id",
    )?;
    let rows = stmt.query_map([doc_id], |r| {
        Ok(DocRef {
            id: r.get(0)?,
            doc_type: r.get(1)?,
            title: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn activity_of(conn: &Connection, doc_id: i64) -> Result<Vec<ActivityEntry>> {
    let mut stmt = conn.prepare(
        "SELECT seq, at, author, kind, body FROM activity WHERE doc_id = ?1 ORDER BY seq",
    )?;
    let rows = stmt.query_map([doc_id], |r| {
        Ok(ActivityEntry {
            seq: r.get(0)?,
            at: r.get(1)?,
            author: r.get(2)?,
            kind: r.get(3)?,
            body: r.get(4)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

fn issue_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<(i64, Issue)> {
    let doc_id: i64 = r.get(0)?;
    Ok((
        doc_id,
        Issue {
            id: r.get(1)?,
            title: r.get(2)?,
            status: r.get(3)?,
            priority: r.get(4)?,
            project: r.get(5)?,
            assignee: r.get(6)?,
            parent: r.get(7)?,
            due: r.get(8)?,
            claimed_by: r.get(9)?,
            claim_expires_at: r.get(10)?,
            created_at: r.get(11)?,
            updated_at: r.get(12)?,
            labels: Vec::new(),
            body: None,
            activity: Vec::new(),
            backlinks: Vec::new(),
            blockers: Vec::new(),
            blocks: Vec::new(),
        },
    ))
}

const ISSUE_COLS: &str = "d.doc_id, d.id, d.title, i.status, i.priority, i.project, i.assignee,
    i.parent_id, i.due, i.claimed_by, i.claim_expires_at, d.created_at, d.updated_at";

fn load_issue(conn: &Connection, key: &str, full: bool) -> Result<Issue> {
    let sql = format!(
        "SELECT {ISSUE_COLS}, d.body FROM documents d JOIN issues i ON i.doc_id = d.doc_id WHERE d.id = ?1"
    );
    let (doc_id, mut issue, body): (i64, Issue, String) = conn
        .query_row(&sql, [key], |r| {
            let (doc_id, issue) = issue_from_row(r)?;
            Ok((doc_id, issue, r.get(13)?))
        })
        .optional()?
        .ok_or_else(|| msg(format!("no issue '{key}'")))?;
    issue.labels = labels_of(conn, doc_id)?;
    if full {
        issue.body = Some(body);
        issue.activity = activity_of(conn, doc_id)?;
        issue.backlinks = backlinks_of(conn, doc_id)?;
        issue.blockers = blockers_of(conn, &issue.id)?;
        issue.blocks = blocked_by(conn, &issue.id)?;
    }
    Ok(issue)
}

pub fn create_issue(conn: &mut Connection, ni: NewIssue) -> Result<Issue> {
    create_issue_with_dependencies(conn, ni, &[], &[])
}

/// Create the issue and all its edges together. Two individually valid
/// edges can close a cycle through the new issue.
pub fn create_issue_with_dependencies(
    conn: &mut Connection,
    ni: NewIssue,
    blocked_by: &[String],
    blocks: &[String],
) -> Result<Issue> {
    if !valid_priority(&ni.priority) {
        return Err(msg(format!(
            "invalid priority '{}' (one of {:?})",
            ni.priority, PRIORITIES
        )));
    }
    let tx = immediate(conn)?;
    if let Some(parent) = &ni.parent {
        doc_id_of(&tx, parent).map_err(|_| msg(format!("parent issue '{parent}' not found")))?;
    }
    let prefix = db::id_prefix(&tx)?;
    let num: i64 = tx.query_row(
        "SELECT COALESCE(MAX(issue_num), 0) + 1 FROM issues",
        [],
        |r| r.get(0),
    )?;
    let key = format!("{prefix}-{num}");
    let at = db::now(&tx)?;
    tx.execute(
        "INSERT INTO documents(id, type, title, body, created_at, updated_at)
         VALUES (?1, 'issue', ?2, ?3, ?4, ?4)",
        params![key, ni.title, ni.body, at],
    )?;
    let doc_id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO issues(doc_id, issue_num, status, priority, project, assignee, parent_id, due)
         VALUES (?1, ?2, 'backlog', ?3, ?4, ?5, ?6, ?7)",
        params![
            doc_id,
            num,
            ni.priority,
            ni.project,
            ni.assignee,
            ni.parent,
            ni.due
        ],
    )?;
    for label in split_labels(&ni.labels) {
        tx.execute(
            "INSERT OR IGNORE INTO tags(doc_id, tag, src) VALUES (?1, lower(?2), 'label')",
            params![doc_id, label],
        )?;
    }
    refresh_body_derived(&tx, doc_id, &ni.body)?;
    resolve_dangling(&tx, doc_id, &key, &ni.title)?;
    append_activity(&tx, doc_id, &ni.author, "event", "created")?;
    add_dependencies(&tx, &key, blocked_by, blocks, &ni.author)?;
    tx.commit()?;
    load_issue(conn, &key, false)
}

pub fn get_issue(conn: &Connection, key: &str) -> Result<Issue> {
    load_issue(conn, key, true)
}

pub fn list_issues(conn: &Connection, f: &IssueFilter) -> Result<Vec<Issue>> {
    let mut sql = format!(
        "SELECT {ISSUE_COLS} FROM documents d JOIN issues i ON i.doc_id = d.doc_id WHERE 1=1"
    );
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    if !f.status.is_empty() {
        let ph = vec!["?"; f.status.len()].join(",");
        sql.push_str(&format!(" AND i.status IN ({ph})"));
        for s in &f.status {
            args.push(Box::new(s.clone()));
        }
    } else if !f.include_closed {
        sql.push_str(" AND i.status NOT IN ('done','canceled')");
    }
    if let Some(a) = &f.assignee {
        sql.push_str(" AND i.assignee = ?");
        args.push(Box::new(a.clone()));
    }
    if let Some(p) = &f.project {
        sql.push_str(" AND i.project = ?");
        args.push(Box::new(p.clone()));
    }
    push_label_filters(&mut sql, &mut args, &f.labels, &f.not_labels);
    if let Some(claimed) = f.claimed {
        if claimed {
            sql.push_str(" AND i.claimed_by IS NOT NULL");
        } else {
            sql.push_str(" AND i.claimed_by IS NULL");
        }
    }
    if let Some(agent) = &f.claimed_by {
        sql.push_str(" AND i.claimed_by = ?");
        args.push(Box::new(agent.clone()));
    }
    if let Some(agent) = &f.not_claimed_by {
        sql.push_str(" AND (i.claimed_by IS NULL OR i.claimed_by != ?)");
        args.push(Box::new(agent.clone()));
    }
    sql.push_str(&format!(
        " ORDER BY {}, d.created_at LIMIT ?",
        priority_rank_sql("i.priority")
    ));
    args.push(Box::new(if f.limit > 0 { f.limit } else { 200 }));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        issue_from_row,
    )?;
    let mut issues = Vec::new();
    for row in rows {
        let (doc_id, mut issue) = row?;
        issue.labels = labels_of(conn, doc_id)?;
        issues.push(issue);
    }
    Ok(issues)
}

pub fn update_issue(
    conn: &mut Connection,
    key: &str,
    patch: IssuePatch,
    author: &str,
) -> Result<Issue> {
    update_issue_with_dependencies(conn, key, patch, author, &[], &[])
}

pub fn update_issue_with_dependencies(
    conn: &mut Connection,
    key: &str,
    patch: IssuePatch,
    author: &str,
    blocked_by: &[String],
    blocks: &[String],
) -> Result<Issue> {
    let tx = immediate(conn)?;
    // Closing an issue must see its new dependents when emitting unblock events.
    add_dependencies(&tx, key, blocked_by, blocks, author)?;
    let before = load_issue(&tx, key, true)?;
    apply_issue_patch(&tx, &before, patch, author)?;
    tx.commit()?;
    load_issue(conn, key, false)
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum ReviewAction {
    Approve,
    RequestChanges,
}

/// A review applies to the submitted issue the reviewer actually saw. Check
/// its status and optional revision under the same lock as the two writes.
pub fn review_issue(
    conn: &mut Connection,
    key: &str,
    action: ReviewAction,
    feedback: &str,
    author: &str,
    expected: Option<(&str, i64)>,
) -> Result<Issue> {
    let feedback = feedback.trim();
    let (status, verdict) = match action {
        ReviewAction::Approve => ("done", "Approved"),
        ReviewAction::RequestChanges if feedback.is_empty() => {
            return Err(msg(
                "Describe the changes needed before returning this issue.",
            ));
        }
        ReviewAction::RequestChanges => ("todo", "Changes requested"),
    };
    let tx = immediate(conn)?;
    let before = load_issue(&tx, key, true)?;
    if before.status != "in_review" {
        return Err(msg(format!("{} is no longer in review.", before.id)));
    }
    if let Some((updated, seq)) = expected {
        if before.updated_at != updated || before.activity.last().map_or(0, |a| a.seq) != seq {
            return Err(msg(
                "This issue has changed. Close the dialog and review the latest version.",
            ));
        }
    }
    let body = if feedback.is_empty() {
        verdict.to_string()
    } else {
        format!("{verdict}\n\n{feedback}")
    };
    append_activity(&tx, doc_id_of(&tx, &before.id)?, author, "comment", &body)?;
    let patch = IssuePatch {
        status: Some(status.into()),
        ..Default::default()
    };
    apply_issue_patch(&tx, &before, patch, author)?;
    tx.commit()?;
    load_issue(conn, key, false)
}

fn apply_issue_patch(
    tx: &Transaction<'_>,
    before: &Issue,
    patch: IssuePatch,
    author: &str,
) -> Result<()> {
    let doc_id = doc_id_of(tx, &before.id)?;

    if let Some(status) = &patch.status {
        if !valid_status(status) {
            return Err(msg(format!(
                "invalid status '{status}' (one of {STATUSES:?})"
            )));
        }
        if *status != before.status {
            // AMT-46: a lease protects work in progress, so only its holder may
            // move the issue while the lease is live (operators: --force, as
            // with `release --force`). Leaving in_progress ends the lease — a
            // status change used to leave it behind, so done issues still
            // counted as claimed.
            let now = db::now(tx)?;
            let mut displaced: Option<&str> = None;
            if let (Some(holder), Some(expires)) = (&before.claimed_by, &before.claim_expires_at) {
                if holder != author && *expires >= now {
                    if !patch.force {
                        return Err(lease_refusal(&before.id, holder, expires));
                    }
                    displaced = Some(holder);
                }
            }
            let ends_lease = before.claimed_by.is_some() && status != "in_progress";
            let event = if ends_lease {
                tx.execute(
                    "UPDATE issues SET status = ?1, claimed_by = NULL, claim_expires_at = NULL,
                        last_released_by = ?2, last_released_at = ?3
                     WHERE doc_id = ?4",
                    params![status, author, now, doc_id],
                )?;
                // Same "released; status:" prefix as release_issue, so the
                // claim-integrity replay sees the lease end here.
                match displaced {
                    Some(holder) => format!(
                        "released; status: {} → {status} (forced by {author}, lease taken from {holder})",
                        before.status
                    ),
                    None => format!("released; status: {} → {status}", before.status),
                }
            } else {
                tx.execute(
                    "UPDATE issues SET status = ?1 WHERE doc_id = ?2",
                    params![status, doc_id],
                )?;
                match displaced {
                    Some(holder) => format!(
                        "status: {} → {status} (forced by {author}; {holder} keeps the lease)",
                        before.status
                    ),
                    None => format!("status: {} → {}", before.status, status),
                }
            };
            append_activity(tx, doc_id, author, "event", &event)?;
            // Closing this issue may free dependents whose last blocker it was.
            if is_terminal(status) && !is_terminal(&before.status) {
                emit_unblock_events(tx, &before.id, author)?;
            }
        }
    }
    if let Some(priority) = &patch.priority {
        if !valid_priority(priority) {
            return Err(msg(format!(
                "invalid priority '{priority}' (one of {PRIORITIES:?})"
            )));
        }
        if *priority != before.priority {
            tx.execute(
                "UPDATE issues SET priority = ?1 WHERE doc_id = ?2",
                params![priority, doc_id],
            )?;
            append_activity(
                tx,
                doc_id,
                author,
                "event",
                &format!("priority: {} → {}", before.priority, priority),
            )?;
        }
    }
    if let Some(assignee) = &patch.assignee {
        tx.execute(
            "UPDATE issues SET assignee = ?1 WHERE doc_id = ?2",
            params![assignee, doc_id],
        )?;
        append_activity(
            tx,
            doc_id,
            author,
            "event",
            &format!(
                "assignee: {} → {}",
                before.assignee.as_deref().unwrap_or("nobody"),
                assignee.as_deref().unwrap_or("nobody")
            ),
        )?;
    }
    if let Some(project) = &patch.project {
        tx.execute(
            "UPDATE issues SET project = ?1 WHERE doc_id = ?2",
            params![project, doc_id],
        )?;
    }
    if let Some(parent) = &patch.parent {
        if let Some(p) = parent {
            doc_id_of(tx, p).map_err(|_| msg(format!("parent issue '{p}' not found")))?;
        }
        tx.execute(
            "UPDATE issues SET parent_id = ?1 WHERE doc_id = ?2",
            params![parent, doc_id],
        )?;
    }
    if let Some(due) = &patch.due {
        tx.execute(
            "UPDATE issues SET due = ?1 WHERE doc_id = ?2",
            params![due, doc_id],
        )?;
    }
    if let Some(title) = &patch.title {
        tx.execute(
            "UPDATE documents SET title = ?1 WHERE doc_id = ?2",
            params![title, doc_id],
        )?;
        resolve_dangling(tx, doc_id, &before.id, title)?;
    }
    if let Some(body) = &patch.body {
        tx.execute(
            "UPDATE documents SET body = ?1 WHERE doc_id = ?2",
            params![body, doc_id],
        )?;
        refresh_body_derived(tx, doc_id, body)?;
    }
    for label in split_labels(&patch.add_labels) {
        tx.execute(
            "INSERT OR IGNORE INTO tags(doc_id, tag, src) VALUES (?1, lower(?2), 'label')",
            params![doc_id, label],
        )?;
    }
    for label in split_labels(&patch.remove_labels) {
        // Only remove the explicit label, not an identically-named body-derived
        // #tag (which the body still contains and refresh_body_derived owns).
        tx.execute(
            "DELETE FROM tags WHERE doc_id = ?1 AND tag = lower(?2) AND src = 'label'",
            params![doc_id, label],
        )?;
    }
    touch(tx, doc_id)?;
    Ok(())
}

pub fn add_comment(conn: &mut Connection, id: &str, author: &str, body: &str) -> Result<()> {
    // A blank comment is a mistake (a lost variable, an empty -m), never a
    // record worth keeping; refuse it rather than log nothing (AMT-36).
    if body.trim().is_empty() {
        return Err(msg("comment body is empty"));
    }
    let tx = immediate(conn)?;
    let doc_id = doc_id_of(&tx, id)?;
    append_activity(&tx, doc_id, author, "comment", body)?;
    touch(&tx, doc_id)?;
    tx.commit()?;
    Ok(())
}

/// Filters that scope what an agent may claim: stage(s) (`--from`, for
/// scoper→builder pipelines), project, and label. `None` fields mean "any".
/// The same-agent requeue cooldown is applied separately (it needs the agent).
#[derive(Default)]
pub struct ClaimFilter<'a> {
    /// Restrict claimable stages. `None`/empty = default (`CLAIMABLE_STATUSES`).
    /// Values are validated by the caller against `CLAIMABLE_STATUSES`.
    pub stages: Option<&'a [String]>,
    pub project: Option<&'a str>,
    /// Only issues carrying ALL of these labels (AMT-48).
    pub labels: &'a [String],
    /// Never issues carrying any of these labels.
    pub not_labels: &'a [String],
}

impl ClaimFilter<'_> {
    /// The default filter (any claimable stage, any project/label).
    pub fn any() -> Self {
        Self::default()
    }
}

/// Emit the shared "is this issue claimable right now" predicate into `sql`
/// (leading ` WHERE`), pushing binds into `args` in positional order via bare
/// `?`. Every claim/peek/no-work path funnels through here, so "claimable" is
/// defined in exactly one place.
fn claimable_predicate(
    sql: &mut String,
    args: &mut Vec<Box<dyn ToSql>>,
    now: &str,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) {
    let stages: Vec<&str> = match f.stages {
        Some(s) if !s.is_empty() => s.iter().map(|s| s.as_str()).collect(),
        _ => CLAIMABLE_STATUSES.to_vec(),
    };
    let ph = vec!["?"; stages.len()].join(",");
    // Arm A: fresh, unclaimed work in a requested stage. Arm B: reclaim a
    // stalled lease — scoped to `in_progress` (the status a claim produces), so
    // a `--from todo` builder recovers dead in-progress work but does NOT get
    // an expired-lease issue that was moved to in_review/backlog out of band.
    sql.push_str(&format!(
        " WHERE ((i.status IN ({ph}) AND i.claimed_by IS NULL)
                OR (i.claimed_by IS NOT NULL AND i.claim_expires_at < ?
                    AND i.status = 'in_progress'))
          AND NOT EXISTS(
                SELECT 1 FROM blocks b JOIN issues bi
                  ON bi.doc_id = (SELECT doc_id FROM documents WHERE id = b.blocker)
                WHERE b.blocked = d.id AND bi.status NOT IN ('done','canceled'))"
    ));
    for s in &stages {
        args.push(Box::new(s.to_string()));
    }
    args.push(Box::new(now.to_string()));
    if cooldown_secs > 0 {
        // Requeue cooldown: don't re-serve an issue to the agent that just
        // released it (dogfooding finding — a scoping loop was re-claiming
        // its own issue forever). `claim --issue KEY` bypasses this.
        sql.push_str(
            " AND (i.last_released_by IS NULL OR i.last_released_by != ?
                   OR i.last_released_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now','-' || ? || ' seconds'))",
        );
        args.push(Box::new(agent.to_string()));
        args.push(Box::new(cooldown_secs));
    }
    if let Some(p) = f.project {
        sql.push_str(" AND i.project = ?");
        args.push(Box::new(p.to_string()));
    }
    push_label_filters(sql, args, f.labels, f.not_labels);
}

/// AND-of-labels and NONE-of-labels, shared by list, claim, and the no-work
/// explanation so "matches the label filter" means one thing (AMT-48). Folds
/// with SQLite `lower()` like every other tag comparison.
fn push_label_filters(
    sql: &mut String,
    args: &mut Vec<Box<dyn ToSql>>,
    labels: &[String],
    not_labels: &[String],
) {
    for l in labels {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM tags t WHERE t.doc_id = d.doc_id AND t.tag = lower(?))",
        );
        args.push(Box::new(l.clone()));
    }
    for l in not_labels {
        sql.push_str(
            " AND NOT EXISTS(SELECT 1 FROM tags t WHERE t.doc_id = d.doc_id AND t.tag = lower(?))",
        );
        args.push(Box::new(l.clone()));
    }
}

/// The first `limit` claimable issue keys, in `claim_next`'s ordering, without
/// taking a lease. Shared by `claim_next`, `peek_next`, the cross-workspace
/// fan-out (limit 1) and `brief`'s top-of-backlog preview (limit N).
fn best_claimable_keys(
    conn: &Connection,
    now: &str,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
    limit: i64,
) -> Result<Vec<String>> {
    let mut sql = "SELECT d.id FROM documents d JOIN issues i ON i.doc_id = d.doc_id".to_string();
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    claimable_predicate(&mut sql, &mut args, now, agent, cooldown_secs, f);
    sql.push_str(&format!(
        " ORDER BY {}, d.created_at LIMIT ?",
        priority_rank_sql("i.priority")
    ));
    args.push(Box::new(limit));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        |r| r.get(0),
    )?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// The single best claimable issue's key (the claim/peek head of the queue).
fn best_claimable_key(
    conn: &Connection,
    now: &str,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) -> Result<Option<String>> {
    Ok(best_claimable_keys(conn, now, agent, cooldown_secs, f, 1)?
        .into_iter()
        .next())
}

pub fn claim_next(
    conn: &mut Connection,
    agent: &str,
    ttl_secs: i64,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) -> Result<Option<Issue>> {
    let tx = immediate(conn)?;
    let now = db::now(&tx)?;
    let Some(key) = best_claimable_key(&tx, &now, agent, cooldown_secs, f)? else {
        return Ok(None);
    };
    do_claim(&tx, &key, agent, ttl_secs)?;
    tx.commit()?;
    Ok(Some(load_issue(conn, &key, true)?))
}

/// Read-only: report the best claimable issue WITHOUT taking a lease or writing
/// any activity (`claim --peek`). Returns the full issue, or None when nothing
/// is claimable. The cross-workspace fan-out sorts these by priority then age.
pub fn peek_next(
    conn: &Connection,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) -> Result<Option<Issue>> {
    let now = db::now(conn)?;
    let Some(key) = best_claimable_key(conn, &now, agent, cooldown_secs, f)? else {
        return Ok(None);
    };
    Ok(Some(load_issue(conn, &key, false)?))
}

/// Read-only: the first `limit` issues `claim` would serve, in claim order,
/// without taking a lease or writing activity (`brief`'s top-of-backlog).
pub fn peek_claimable(
    conn: &Connection,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
    limit: i64,
) -> Result<Vec<Issue>> {
    if limit <= 0 {
        return Ok(Vec::new());
    }
    let now = db::now(conn)?;
    let keys = best_claimable_keys(conn, &now, agent, cooldown_secs, f, limit)?;
    keys.iter().map(|k| load_issue(conn, k, false)).collect()
}

/// The key of `key`'s issue iff it satisfies the claimable predicate right now
/// (claimable stage or stalled lease, no open blocker, outside `agent`'s
/// cooldown, matching `f`). Runs inside the caller's transaction so the check
/// and the claim that follows are one atomic step.
fn claimable_key_in(
    tx: &Transaction<'_>,
    now: &str,
    key: &str,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) -> Result<Option<String>> {
    let mut sql = "SELECT d.id FROM documents d JOIN issues i ON i.doc_id = d.doc_id".to_string();
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    claimable_predicate(&mut sql, &mut args, now, agent, cooldown_secs, f);
    sql.push_str(" AND d.id = ? LIMIT 1");
    args.push(Box::new(key.to_string()));
    Ok(tx
        .query_row(
            &sql,
            rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
            |r| r.get(0),
        )
        .optional()?)
}

/// Claim `key` iff it *still* satisfies the claimable predicate. Returns
/// `Ok(None)` when the issue was taken, closed, or cooled-down in the race
/// window between peek and claim, so the cross-workspace caller can fall
/// through to its next-best candidate.
pub fn claim_key_guarded(
    conn: &mut Connection,
    key: &str,
    agent: &str,
    ttl_secs: i64,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) -> Result<Option<Issue>> {
    let tx = immediate(conn)?;
    let now = db::now(&tx)?;
    let Some(found) = claimable_key_in(&tx, &now, key, agent, cooldown_secs, f)? else {
        return Ok(None);
    };
    do_claim(&tx, &found, agent, ttl_secs)?;
    tx.commit()?;
    Ok(Some(load_issue(conn, &found, true)?))
}

/// Why nothing is claimable, with enough detail for an agent loop to decide
/// whether to back off and for how long (structured `{claimed:false}`).
#[derive(Debug, Serialize)]
pub struct NoWork {
    /// Human-readable one-liner.
    pub reason: String,
    pub counts: NoWorkCounts,
    /// Seconds until the soonest cooldown/lease expiry that would make
    /// something claimable, or null if nothing is ever coming.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<i64>,
}

/// Candidate issues (matching stage + project + label, ignoring lease/cooldown)
/// bucketed by *why* they are not claimable right now.
#[derive(Debug, Serialize)]
pub struct NoWorkCounts {
    /// Held under an unexpired lease by some agent.
    pub blocked_by_lease: i64,
    /// Excluded only by this agent's requeue cooldown.
    pub blocked_by_cooldown: i64,
    /// Candidates held back only because an open blocker (a `blocks` edge whose
    /// blocker issue isn't done/canceled) sits in front of them (R3).
    pub blocked_by_dep: i64,
    /// Total candidates in a claimable stage (regardless of lease/cooldown).
    pub candidates: i64,
}

/// Compute the structured no-work report. Called only when a claim/peek came
/// back empty, so the extra reads are off the hot path.
pub fn no_work_reason(
    conn: &Connection,
    agent: &str,
    cooldown_secs: i64,
    f: &ClaimFilter<'_>,
) -> Result<NoWork> {
    let now = db::now(conn)?;
    let stages: Vec<String> = match f.stages {
        Some(s) if !s.is_empty() => s.to_vec(),
        _ => CLAIMABLE_STATUSES.iter().map(|s| s.to_string()).collect(),
    };
    let ph = vec!["?"; stages.len()].join(",");

    // Base scope: candidates for claiming ignoring lease and cooldown,
    // mirroring the two arms of `claimable_predicate` — (a) in a claimable
    // stage, or (b) a stalled in-progress lease (claimable once it expires) —
    // plus any project/label restriction.
    let mut scope = format!(
        "FROM documents d JOIN issues i ON i.doc_id = d.doc_id
         WHERE ((i.status IN ({ph}))
                OR (i.claimed_by IS NOT NULL AND i.status = 'in_progress'))"
    );
    let mut scope_args: Vec<Box<dyn ToSql>> = stages
        .iter()
        .map(|s| Box::new(s.clone()) as Box<dyn ToSql>)
        .collect();
    if let Some(p) = f.project {
        scope.push_str(" AND i.project = ?");
        scope_args.push(Box::new(p.to_string()));
    }
    push_label_filters(&mut scope, &mut scope_args, f.labels, f.not_labels);

    let count = |extra: &str, extra_args: &[Box<dyn ToSql>]| -> Result<i64> {
        let sql = format!("SELECT COUNT(*) {scope}{extra}");
        let mut all: Vec<&dyn ToSql> = scope_args.iter().map(|a| a.as_ref()).collect();
        all.extend(extra_args.iter().map(|a| a.as_ref()));
        Ok(conn.query_row(&sql, rusqlite::params_from_iter(all), |r| r.get(0))?)
    };

    let candidates = count("", &[])?;
    let lease_args: Vec<Box<dyn ToSql>> = vec![Box::new(now.clone())];
    let blocked_by_lease = count(
        " AND i.claimed_by IS NOT NULL AND i.claim_expires_at >= ?",
        &lease_args,
    )?;
    // Excluded only by *this agent's* cooldown: unclaimed (or expired lease),
    // released by this agent, still inside the cooldown window.
    let blocked_by_cooldown = if cooldown_secs > 0 {
        let cd_args: Vec<Box<dyn ToSql>> = vec![
            Box::new(now.clone()),
            Box::new(agent.to_string()),
            Box::new(cooldown_secs),
        ];
        count(
            " AND (i.claimed_by IS NULL OR i.claim_expires_at < ?)
              AND i.last_released_by = ?
              AND i.last_released_at > strftime('%Y-%m-%dT%H:%M:%fZ','now','-' || ? || ' seconds')",
            &cd_args,
        )?
    } else {
        0
    };

    // Candidates unclaimable *only* because an open blocker sits in front of
    // them: they'd be claimable (not under a live lease, not in this agent's
    // cooldown) if the blocker were gone. Mirroring those guards keeps this
    // bucket disjoint from blocked_by_lease and blocked_by_cooldown, so the
    // buckets don't double-count an issue that is both leased and blocked.
    let mut dep_extra = " AND (i.claimed_by IS NULL OR i.claim_expires_at < ?)".to_string();
    let mut dep_args: Vec<Box<dyn ToSql>> = vec![Box::new(now.clone())];
    if cooldown_secs > 0 {
        dep_extra.push_str(
            " AND (i.last_released_by IS NULL OR i.last_released_by != ?
                   OR i.last_released_at <= strftime('%Y-%m-%dT%H:%M:%fZ','now','-' || ? || ' seconds'))",
        );
        dep_args.push(Box::new(agent.to_string()));
        dep_args.push(Box::new(cooldown_secs));
    }
    dep_extra.push_str(
        " AND EXISTS(
              SELECT 1 FROM blocks b JOIN issues bi
                ON bi.doc_id = (SELECT doc_id FROM documents WHERE id = b.blocker)
              WHERE b.blocked = d.id AND bi.status NOT IN ('done','canceled'))",
    );
    let blocked_by_dep = count(&dep_extra, &dep_args)?;

    let retry_after = soonest_retry(conn, &now, agent, cooldown_secs, &scope, &scope_args)?;

    Ok(NoWork {
        reason: no_work_reason_text(
            candidates,
            blocked_by_lease,
            blocked_by_cooldown,
            blocked_by_dep,
        ),
        counts: NoWorkCounts {
            blocked_by_lease,
            blocked_by_cooldown,
            blocked_by_dep,
            candidates,
        },
        retry_after,
    })
}

/// The human-readable no-work one-liner for a set of bucket counts. Shared by
/// the single-workspace `no_work_reason` and the cross-workspace aggregator so
/// the CLI and MCP emit identical phrasing for the same situation.
pub fn no_work_reason_text(
    candidates: i64,
    blocked_by_lease: i64,
    blocked_by_cooldown: i64,
    blocked_by_dep: i64,
) -> String {
    if candidates == 0 {
        "no candidate issues in a claimable stage".to_string()
    } else if blocked_by_lease > 0 && blocked_by_cooldown > 0 {
        format!("{blocked_by_lease} held by active leases, {blocked_by_cooldown} in your cooldown")
    } else if blocked_by_lease > 0 {
        format!("{blocked_by_lease} candidate(s) held by active leases")
    } else if blocked_by_cooldown > 0 {
        format!("{blocked_by_cooldown} candidate(s) in your requeue cooldown")
    } else if blocked_by_dep > 0 {
        format!("{blocked_by_dep} candidate(s) waiting on an open blocker")
    } else {
        "no claimable issues match".to_string()
    }
}

/// Seconds until the soonest lease-expiry or cooldown-expiry within `scope`
/// that would unblock a claim, or None if nothing is pending.
fn soonest_retry(
    conn: &Connection,
    now: &str,
    agent: &str,
    cooldown_secs: i64,
    scope: &str,
    scope_args: &[Box<dyn ToSql>],
) -> Result<Option<i64>> {
    let lease_sql = format!(
        "SELECT MIN(i.claim_expires_at) {scope}
         AND i.claimed_by IS NOT NULL AND i.claim_expires_at >= ?"
    );
    let mut lease_args: Vec<&dyn ToSql> = scope_args.iter().map(|a| a.as_ref()).collect();
    lease_args.push(&now);
    let lease_at: Option<String> = conn
        .query_row(&lease_sql, rusqlite::params_from_iter(lease_args), |r| {
            r.get(0)
        })
        .optional()?
        .flatten();

    let cd_at: Option<String> = if cooldown_secs > 0 {
        let cd_sql = format!(
            "SELECT MIN(i.last_released_at) {scope}
             AND (i.claimed_by IS NULL OR i.claim_expires_at < ?)
             AND i.last_released_by = ?
             AND i.last_released_at > strftime('%Y-%m-%dT%H:%M:%fZ','now','-' || ? || ' seconds')"
        );
        let mut cd_args: Vec<&dyn ToSql> = scope_args.iter().map(|a| a.as_ref()).collect();
        let agent_s = agent.to_string();
        cd_args.push(&now);
        cd_args.push(&agent_s);
        cd_args.push(&cooldown_secs);
        conn.query_row(&cd_sql, rusqlite::params_from_iter(cd_args), |r| r.get(0))
            .optional()?
            .flatten()
    } else {
        None
    };

    let mut best: Option<i64> = None;
    if let Some(exp) = lease_at {
        if let Some(secs) = secs_until(conn, now, &exp, 0)? {
            best = Some(best.map_or(secs, |b: i64| b.min(secs)));
        }
    }
    if let Some(rel) = cd_at {
        if let Some(secs) = secs_until(conn, now, &rel, cooldown_secs)? {
            best = Some(best.map_or(secs, |b: i64| b.min(secs)));
        }
    }
    Ok(best)
}

/// Whole seconds from `now` until (`instant` + `offset_secs`), clamped at 0.
/// Uses SQLite's julianday for the diff to avoid a time crate.
fn secs_until(
    conn: &Connection,
    now: &str,
    instant: &str,
    offset_secs: i64,
) -> Result<Option<i64>> {
    let secs: f64 = conn.query_row(
        "SELECT (julianday(?1, '+' || ?2 || ' seconds') - julianday(?3)) * 86400.0",
        params![instant, offset_secs, now],
        |r| r.get(0),
    )?;
    Ok(Some(secs.ceil().max(0.0) as i64))
}

/// Reject a lease TTL below one second. `--ttl 0` (or negative) would create
/// a lease that is already expired, so the "claim" would protect nothing.
/// Checked at the CLI and MCP boundaries, not in the store, so engine tests
/// can still stage expired leases directly.
pub fn check_ttl(ttl_secs: i64) -> Result<i64> {
    if ttl_secs < 1 {
        return Err(msg(format!(
            "invalid lease TTL {ttl_secs}: must be at least 1 second"
        )));
    }
    Ok(ttl_secs)
}

/// The result of asking for one specific issue (`claim --issue`).
#[derive(Debug)]
// Built once per call and matched immediately; boxing buys nothing.
#[allow(clippy::large_enum_variant)]
pub enum IssueClaim {
    /// The lease was taken or renewed; the issue as it now stands.
    Claimed(Issue),
    /// Refused, with a human-readable reason. The CLI and MCP render this as
    /// `{"claimed": false, "reason": ...}`, the shape suite consumers (Sirius's
    /// lease heartbeat) already decode as "you do not hold this lease".
    Refused(String),
}

/// Claim or renew a specific issue (`claim --issue KEY`).
///
/// * Renewal: allowed iff `agent` holds a LIVE lease on an `in_progress` issue.
/// * Fresh claim: only if `claim_next` would also serve the issue, via the same
///   predicate: a claimable stage (or a stalled `in_progress` lease), no open
///   blocker, no other agent's live lease, outside `agent`'s requeue cooldown.
///
/// Anything else is `Refused` rather than an error, so a heartbeat can never
/// reopen work that was moved to `in_review`/`done` after its lease ended.
pub fn try_claim_issue(
    conn: &mut Connection,
    key: &str,
    agent: &str,
    ttl_secs: i64,
    cooldown_secs: i64,
) -> Result<IssueClaim> {
    let tx = immediate(conn)?;
    let now = db::now(&tx)?;
    let issue = load_issue(&tx, key, false)?;
    let live_holder = match (&issue.claimed_by, &issue.claim_expires_at) {
        (Some(holder), Some(expires)) if *expires >= now => Some((holder.as_str(), expires)),
        _ => None,
    };
    let renewal =
        matches!(live_holder, Some((h, _)) if h == agent) && issue.status == "in_progress";
    if !renewal
        && claimable_key_in(
            &tx,
            &now,
            &issue.id,
            agent,
            cooldown_secs,
            &ClaimFilter::any(),
        )?
        .is_none()
    {
        let reason = refusal_reason(&tx, &issue, agent, live_holder)?;
        return Ok(IssueClaim::Refused(reason));
    }
    do_claim(&tx, &issue.id, agent, ttl_secs)?;
    tx.commit()?;
    Ok(IssueClaim::Claimed(load_issue(conn, key, true)?))
}

/// Why `claim --issue` refused `issue` for `agent`. Mirrors the clauses of
/// `claimable_predicate` in the order an operator would want to hear them.
fn refusal_reason(
    tx: &Transaction<'_>,
    issue: &Issue,
    agent: &str,
    live_holder: Option<(&str, &String)>,
) -> Result<String> {
    if let Some((holder, expires)) = live_holder {
        if holder != agent {
            return Ok(format!(
                "'{}' is claimed by {holder} until {expires}",
                issue.id
            ));
        }
        return Ok(format!(
            "'{}' is {}, not in_progress; a lease only renews while the issue is in_progress",
            issue.id, issue.status
        ));
    }
    // A stalled lease is claimable only while `in_progress`; otherwise only an
    // unclaimed issue in a claimable stage is.
    let stalled = issue.claimed_by.is_some() && issue.status == "in_progress";
    if !stalled && !CLAIMABLE_STATUSES.contains(&issue.status.as_str()) {
        return Ok(format!(
            "'{}' is {}, not claimable (claimable stages: {})",
            issue.id,
            issue.status,
            CLAIMABLE_STATUSES.join(", ")
        ));
    }
    let mut stmt = tx.prepare(
        "SELECT b.blocker FROM blocks b JOIN issues bi
           ON bi.doc_id = (SELECT doc_id FROM documents WHERE id = b.blocker)
         WHERE b.blocked = ?1 AND bi.status NOT IN ('done','canceled') ORDER BY b.blocker",
    )?;
    let open: Vec<String> = stmt
        .query_map([&issue.id], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    if !open.is_empty() {
        return Ok(format!(
            "'{}' is waiting on open blocker(s): {}",
            issue.id,
            open.join(", ")
        ));
    }
    // Stage, lease and blockers all allow it. Name the cooldown only if it is
    // what actually excludes the issue: with the cooldown off, would it pass?
    let now = db::now(tx)?;
    if claimable_key_in(tx, &now, &issue.id, agent, 0, &ClaimFilter::any())?.is_some() {
        return Ok(format!(
            "'{}' is in your requeue cooldown (you released it recently)",
            issue.id
        ));
    }
    // Still refused with no cooldown: a leftover lease on an issue that is not
    // in_progress (rows from before AMT-46), which neither arm of the claimable
    // predicate accepts.
    if let (Some(holder), Some(expires)) = (&issue.claimed_by, &issue.claim_expires_at) {
        return Ok(format!(
            "'{}' is {} but still carries a leftover lease ({holder}, until {expires}); \
             a lease only counts while the issue is in_progress, so it can be neither \
             claimed nor renewed",
            issue.id, issue.status
        ));
    }
    Ok(format!("'{}' is not claimable right now", issue.id))
}

/// [`try_claim_issue`] with the default cooldown, a refusal as an error.
/// For callers that want `Result<Issue>` (tests, embedders).
pub fn claim_issue(conn: &mut Connection, key: &str, agent: &str, ttl_secs: i64) -> Result<Issue> {
    match try_claim_issue(conn, key, agent, ttl_secs, DEFAULT_COOLDOWN_SECS)? {
        IssueClaim::Claimed(i) => Ok(i),
        IssueClaim::Refused(reason) => Err(msg(reason)),
    }
}

fn do_claim(tx: &Transaction<'_>, key: &str, agent: &str, ttl_secs: i64) -> Result<()> {
    let doc_id = doc_id_of(tx, key)?;
    let prev_status: String = tx.query_row(
        "SELECT status FROM issues WHERE doc_id = ?1",
        [doc_id],
        |r| r.get(0),
    )?;
    let prev_holder: Option<String> = tx.query_row(
        "SELECT claimed_by FROM issues WHERE doc_id = ?1",
        [doc_id],
        |r| r.get(0),
    )?;
    tx.execute(
        "UPDATE issues SET claimed_by = ?1, assignee = ?1,
            claim_expires_at = strftime('%Y-%m-%dT%H:%M:%fZ','now', ?2 || ' seconds'),
            status = 'in_progress'
         WHERE doc_id = ?3",
        params![agent, ttl_secs, doc_id],
    )?;
    let event = match prev_holder.as_deref() {
        Some(h) if h == agent => format!("claim renewed (+{ttl_secs}s)"),
        Some(h) => format!("claim taken over from {h} (expired lease, +{ttl_secs}s)"),
        None => format!("claimed (+{ttl_secs}s)"),
    };
    append_activity(tx, doc_id, agent, "event", &event)?;
    if prev_status != "in_progress" {
        append_activity(
            tx,
            doc_id,
            agent,
            "event",
            &format!("status: {prev_status} → in_progress"),
        )?;
    }
    touch(tx, doc_id)?;
    Ok(())
}

/// Operator overrides for `release_issue` (AMT-25). Both defaults are the
/// agent-facing behavior; these exist for a HUMAN resetting state after a
/// fleet died holding leases, and are deliberately not exposed over MCP.
#[derive(Default, Clone, Copy)]
pub struct ReleaseOpts {
    /// Release a lease held by a DIFFERENT agent that is still live. Without
    /// this, only the holder can release (leases protect work in progress), so
    /// an operator had to impersonate the dead worker with `--agent`.
    pub force: bool,
    /// Leave no requeue-cooldown marker, and clear any existing one, so the
    /// issue is immediately claimable by ANY agent — including its previous
    /// holder. "Put it back exactly as if it was never claimed."
    pub no_cooldown: bool,
}

pub fn release_issue(
    conn: &mut Connection,
    key: &str,
    agent: &str,
    status: &str,
    comment: Option<&str>,
    opts: ReleaseOpts,
) -> Result<Issue> {
    if !valid_status(status) {
        return Err(msg(format!(
            "invalid status '{status}' (one of {STATUSES:?})"
        )));
    }
    let tx = immediate(conn)?;
    let now = db::now(&tx)?;
    let issue = load_issue(&tx, key, false)?;
    // Whose live lease (if any) this release is taking away from someone else —
    // recorded in the event so a forced release is auditable, not a silent steal.
    let mut displaced: Option<String> = None;
    if let (Some(holder), Some(expires)) = (&issue.claimed_by, &issue.claim_expires_at) {
        if holder != agent && *expires >= now {
            if !opts.force {
                return Err(msg(format!(
                    "'{}' is claimed by {holder} until {expires} \
                     (use --force to release it anyway)",
                    issue.id
                )));
            }
            displaced = Some(holder.clone());
        }
    }
    let doc_id = doc_id_of(&tx, &issue.id)?;
    if opts.no_cooldown {
        tx.execute(
            "UPDATE issues SET claimed_by = NULL, claim_expires_at = NULL, status = ?1,
                last_released_by = NULL, last_released_at = NULL
             WHERE doc_id = ?2",
            params![status, doc_id],
        )?;
    } else {
        tx.execute(
            "UPDATE issues SET claimed_by = NULL, claim_expires_at = NULL, status = ?1,
                last_released_by = ?2, last_released_at = ?3
             WHERE doc_id = ?4",
            params![status, agent, now, doc_id],
        )?;
    }
    if let Some(c) = comment {
        append_activity(&tx, doc_id, agent, "comment", c)?;
    }
    // The body must keep its "released; status:" prefix: the claim-integrity
    // replay matches on it, and a forced release IS a release — it must clear
    // the holder there, not read as an overlapping claim.
    let event = match &displaced {
        Some(holder) => format!(
            "released; status: {} → {status} (forced by {agent}, lease taken from {holder})",
            issue.status
        ),
        None => format!("released; status: {} → {status}", issue.status),
    };
    append_activity(&tx, doc_id, agent, "event", &event)?;
    // If this release closes the issue, anything it was blocking whose last open
    // blocker just went away should learn it's now free to be claimed.
    if is_terminal(status) && !is_terminal(&issue.status) {
        emit_unblock_events(&tx, &issue.id, agent)?;
    }
    touch(&tx, doc_id)?;
    tx.commit()?;
    load_issue(conn, key, false)
}

/// `done`/`canceled` — a "closed" issue that no longer blocks its dependents.
fn is_terminal(status: &str) -> bool {
    status == "done" || status == "canceled"
}

/// After `blocker_key` transitions to a terminal status, append an
/// "unblocked [[blocker_key]]" event to every issue it was blocking that now has
/// *no* remaining open blocker (so the last blocker closing is announced once,
/// on exactly the issues that became claimable). Shared by `release_issue` and
/// `update_issue` so both paths emit the same signal.
fn emit_unblock_events(conn: &Connection, blocker_key: &str, agent: &str) -> Result<()> {
    // Issues this key blocks whose remaining blockers are all terminal now.
    let mut stmt = conn.prepare(
        "SELECT b.blocked FROM blocks b
         WHERE b.blocker = ?1
           AND NOT EXISTS(
             SELECT 1 FROM blocks b2 JOIN issues bi
               ON bi.doc_id = (SELECT doc_id FROM documents WHERE id = b2.blocker)
             WHERE b2.blocked = b.blocked AND bi.status NOT IN ('done','canceled'))",
    )?;
    let freed: Vec<String> = stmt
        .query_map([blocker_key], |r| r.get(0))?
        .collect::<std::result::Result<_, _>>()?;
    for key in freed {
        // Skip if the blocked issue itself no longer exists / isn't an issue.
        if let Some(doc_id) = conn
            .query_row(
                "SELECT doc_id FROM documents WHERE id = ?1 AND type = 'issue'",
                [&key],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
        {
            append_activity(
                conn,
                doc_id,
                agent,
                "event",
                &format!("unblocked [[{blocker_key}]]"),
            )?;
            touch(conn, doc_id)?;
        }
    }
    Ok(())
}

/// Add a `blocker` → `blocked` dependency edge. Both must be existing issues.
/// Rejects self-blocks and any edge that would introduce a cycle. Idempotent.
pub fn add_block(conn: &mut Connection, blocker: &str, blocked: &str, agent: &str) -> Result<()> {
    let tx = immediate(conn)?;
    add_block_in_tx(&tx, blocker, blocked, agent)?;
    tx.commit()?;
    Ok(())
}

fn add_dependencies(
    tx: &Transaction<'_>,
    key: &str,
    blocked_by: &[String],
    blocks: &[String],
    agent: &str,
) -> Result<()> {
    for blocker in blocked_by {
        add_block_in_tx(tx, blocker, key, agent)?;
    }
    for blocked in blocks {
        add_block_in_tx(tx, key, blocked, agent)?;
    }
    Ok(())
}

fn add_block_in_tx(tx: &Transaction<'_>, blocker: &str, blocked: &str, agent: &str) -> Result<()> {
    if blocker.eq_ignore_ascii_case(blocked) {
        return Err(msg("an issue cannot block itself"));
    }
    let (bk, blocker_doc) = issue_key_and_doc(tx, blocker)?;
    let (bd, blocked_doc) = issue_key_and_doc(tx, blocked)?;
    // Adding blocker→blocked closes a cycle iff blocker is already reachable
    // from blocked along existing edges.
    if reaches(tx, &bd, &bk)? {
        return Err(msg(format!(
            "'{bk}' blocks '{bd}' would create a dependency cycle"
        )));
    }
    let inserted = tx.execute(
        "INSERT OR IGNORE INTO blocks(blocker, blocked) VALUES (?1, ?2)",
        params![bk, bd],
    )?;
    if inserted == 0 {
        return Ok(());
    }
    append_activity(
        tx,
        blocked_doc,
        agent,
        "event",
        &format!("blocked by [[{bk}]]"),
    )?;
    append_activity(tx, blocker_doc, agent, "event", &format!("blocks [[{bd}]]"))?;
    touch(tx, blocked_doc)?;
    Ok(())
}

/// Remove a `blocker` → `blocked` dependency edge. If removing it leaves the
/// blocked issue with no open blocker, emit an unblock event for it.
pub fn remove_block(
    conn: &mut Connection,
    blocker: &str,
    blocked: &str,
    agent: &str,
) -> Result<()> {
    let tx = immediate(conn)?;
    let (bk, blocker_doc) = issue_key_and_doc(&tx, blocker)?;
    let (bd, blocked_doc) = issue_key_and_doc(&tx, blocked)?;
    let n = tx.execute(
        "DELETE FROM blocks WHERE blocker = ?1 AND blocked = ?2",
        params![bk, bd],
    )?;
    if n == 0 {
        return Err(msg(format!("'{bk}' does not block '{bd}'")));
    }
    // Announce an unblock only if THIS removal actually freed the issue: the
    // removed blocker was itself open, and no other open blocker remains. This
    // avoids a false "claimable" signal when other blockers persist and a
    // duplicate event when the removed blocker was already done/canceled (the
    // close path already emitted for it).
    let bk_was_open: bool = tx.query_row(
        "SELECT status NOT IN ('done','canceled') FROM issues WHERE doc_id = ?1",
        [blocker_doc],
        |r| r.get(0),
    )?;
    let still_blocked: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM blocks b JOIN issues bi
            ON bi.doc_id = (SELECT doc_id FROM documents WHERE id = b.blocker)
            WHERE b.blocked = ?1 AND bi.status NOT IN ('done','canceled'))",
        [&bd],
        |r| r.get(0),
    )?;
    if bk_was_open && !still_blocked {
        append_activity(
            &tx,
            blocked_doc,
            agent,
            "event",
            &format!("unblocked [[{bk}]]"),
        )?;
    }
    touch(&tx, blocked_doc)?;
    tx.commit()?;
    Ok(())
}

/// Resolve a key to (canonical key, doc_id), erroring if it isn't an issue.
fn issue_key_and_doc(conn: &Connection, key: &str) -> Result<(String, i64)> {
    conn.query_row(
        "SELECT id, doc_id FROM documents WHERE id = ?1 AND type = 'issue'",
        [key],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .optional()?
    .ok_or_else(|| msg(format!("no issue '{key}'")))
}

/// True if `target` is reachable from `start` by following blocker→blocked
/// edges (i.e. `start` transitively blocks `target`). Used for cycle detection.
fn reaches(conn: &Connection, start: &str, target: &str) -> Result<bool> {
    let mut stack = vec![start.to_string()];
    let mut seen = std::collections::HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == target {
            return Ok(true);
        }
        if !seen.insert(cur.clone()) {
            continue;
        }
        let mut stmt = conn.prepare("SELECT blocked FROM blocks WHERE blocker = ?1")?;
        let next: Vec<String> = stmt
            .query_map([&cur], |r| r.get(0))?
            .collect::<std::result::Result<_, _>>()?;
        stack.extend(next);
    }
    Ok(false)
}

/// The open (non-terminal) issues blocking `key`, as `DocRef`s for display —
/// exactly the blockers that make `key` unclaimable right now.
pub fn blockers_of(conn: &Connection, key: &str) -> Result<Vec<DocRef>> {
    dep_refs(
        conn,
        "SELECT d.id, d.type, d.title FROM blocks b
         JOIN documents d ON d.id = b.blocker
         JOIN issues bi ON bi.doc_id = d.doc_id
         WHERE b.blocked = ?1 AND bi.status NOT IN ('done','canceled')
         ORDER BY d.id",
        key,
    )
}

/// The issues that `key` blocks (its dependents), as `DocRef`s.
pub fn blocked_by(conn: &Connection, key: &str) -> Result<Vec<DocRef>> {
    dep_refs(
        conn,
        "SELECT d.id, d.type, d.title FROM blocks b
         JOIN documents d ON d.id = b.blocked
         WHERE b.blocker = ?1 ORDER BY d.id",
        key,
    )
}

fn dep_refs(conn: &Connection, sql: &str, key: &str) -> Result<Vec<DocRef>> {
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([key], |r| {
        Ok(DocRef {
            id: r.get(0)?,
            doc_type: r.get(1)?,
            title: r.get(2)?,
        })
    })?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

pub struct NewNote {
    pub title: String,
    pub body: String,
    pub tags: Vec<String>,
    pub doc_type: String, // "note" | "project"
    pub author: String,
}

pub fn create_doc(conn: &mut Connection, nn: NewNote) -> Result<Doc> {
    let tx = immediate(conn)?;
    let base = wikilink::slugify(&nn.title);
    let mut id = base.clone();
    let mut n = 1;
    while tx
        .query_row("SELECT 1 FROM documents WHERE id = ?1", [&id], |_| Ok(()))
        .optional()?
        .is_some()
    {
        n += 1;
        id = format!("{base}-{n}");
    }
    let at = db::now(&tx)?;
    tx.execute(
        "INSERT INTO documents(id, type, title, body, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
        params![id, nn.doc_type, nn.title, nn.body, at],
    )?;
    let doc_id = tx.last_insert_rowid();
    for tag in split_labels(&nn.tags) {
        tx.execute(
            "INSERT OR IGNORE INTO tags(doc_id, tag, src) VALUES (?1, lower(?2), 'label')",
            params![doc_id, tag],
        )?;
    }
    refresh_body_derived(&tx, doc_id, &nn.body)?;
    resolve_dangling(&tx, doc_id, &id, &nn.title)?;
    append_activity(&tx, doc_id, &nn.author, "event", "created")?;
    tx.commit()?;
    get_doc(conn, &id)
}

pub fn append_to_doc(conn: &mut Connection, id: &str, text: &str, author: &str) -> Result<Doc> {
    let tx = immediate(conn)?;
    let doc_id = doc_id_of(&tx, id)?;
    let body: String = tx.query_row(
        "SELECT body FROM documents WHERE doc_id = ?1",
        [doc_id],
        |r| r.get(0),
    )?;
    let new_body = if body.trim().is_empty() {
        text.to_string()
    } else {
        format!("{}\n\n{}", body.trim_end(), text)
    };
    tx.execute(
        "UPDATE documents SET body = ?1 WHERE doc_id = ?2",
        params![new_body, doc_id],
    )?;
    refresh_body_derived(&tx, doc_id, &new_body)?;
    append_activity(&tx, doc_id, author, "event", "appended content")?;
    touch(&tx, doc_id)?;
    tx.commit()?;
    get_doc(conn, id)
}

pub fn get_doc(conn: &Connection, id_or_title: &str) -> Result<Doc> {
    let row = conn
        .query_row(
            "SELECT doc_id, id, type, title, body, created_at, updated_at
             FROM documents WHERE id = ?1
             UNION ALL
             SELECT doc_id, id, type, title, body, created_at, updated_at
             FROM documents WHERE lower(title) = lower(?1)
             LIMIT 1",
            [id_or_title],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    Doc {
                        id: r.get(1)?,
                        doc_type: r.get(2)?,
                        title: r.get(3)?,
                        body: Some(r.get(4)?),
                        created_at: r.get(5)?,
                        updated_at: r.get(6)?,
                        tags: Vec::new(),
                        backlinks: Vec::new(),
                    },
                ))
            },
        )
        .optional()?;
    let (doc_id, mut doc) = row.ok_or_else(|| msg(format!("no document '{id_or_title}'")))?;
    doc.tags = labels_of(conn, doc_id)?;
    doc.backlinks = backlinks_of(conn, doc_id)?;
    Ok(doc)
}

pub fn list_docs(conn: &Connection, doc_type: &str, tag: Option<&str>) -> Result<Vec<Doc>> {
    // Tag filtering happens in SQL with `lower(?)` on the query side only —
    // tags are already lowercased at insertion by the same SQLite `lower()`,
    // so both sides fold identically (ASCII-only), matching every other tag
    // filter (`search --tag`, `issue list --label`). A Rust `to_lowercase()`
    // here would fold non-ASCII that storage did not, and never match it.
    let mut sql = "SELECT doc_id, id, type, title, created_at, updated_at
         FROM documents WHERE type = ?1"
        .to_string();
    let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(doc_type.to_string())];
    if let Some(tag) = tag {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM tags t WHERE t.doc_id = documents.doc_id
                         AND t.tag = lower(?))",
        );
        args.push(Box::new(tag.to_string()));
    }
    sql.push_str(" ORDER BY updated_at DESC");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        |r| {
            Ok((
                r.get::<_, i64>(0)?,
                Doc {
                    id: r.get(1)?,
                    doc_type: r.get(2)?,
                    title: r.get(3)?,
                    created_at: r.get(4)?,
                    updated_at: r.get(5)?,
                    body: None,
                    tags: Vec::new(),
                    backlinks: Vec::new(),
                },
            ))
        },
    )?;
    let mut docs = Vec::new();
    for row in rows {
        let (doc_id, mut doc) = row?;
        doc.tags = labels_of(conn, doc_id)?;
        docs.push(doc);
    }
    Ok(docs)
}

pub fn activity(conn: &Connection, id: &str) -> Result<Vec<ActivityEntry>> {
    let doc_id = doc_id_of(conn, id)?;
    activity_of(conn, doc_id)
}

pub fn backlinks(conn: &Connection, id: &str) -> Result<Vec<DocRef>> {
    let doc_id = doc_id_of(conn, id)?;
    backlinks_of(conn, doc_id)
}

/// Quote a single whitespace-token so user input is never parsed as FTS5
/// syntax (a bare `"` is doubled to escape it).
fn quote_term(t: &str) -> String {
    format!("\"{}\"", t.replace('"', "\"\""))
}

/// Quote each whitespace-separated term so user input is never parsed as
/// FTS5 syntax; ANDs them (FTS5's implicit conjunction) and gives the final
/// term prefix matching. This is the precision-oriented explicit-search query.
fn fts_query(q: &str) -> String {
    let terms: Vec<String> = q.split_whitespace().map(quote_term).collect();
    match terms.split_last() {
        Some((last, rest)) if !rest.is_empty() => {
            format!("{} {last}*", rest.join(" "))
        }
        Some((last, _)) => format!("{last}*"),
        None => String::new(),
    }
}

/// Quote each term and OR-join them, so a doc matches if it shares *any* term.
/// Recall-oriented — the opposite trade-off from [`fts_query`]'s AND — for
/// surfacing partially-overlapping related docs (context packs), where a doc
/// need not contain every word of the source title to be relevant.
fn fts_query_any(q: &str) -> String {
    q.split_whitespace()
        .map(quote_term)
        .collect::<Vec<_>>()
        .join(" OR ")
}

/// Explicit full-text search: ANDs the query terms (a hit must contain them
/// all), prefix-matching the last term for incremental typing.
///
/// A query that is exactly a document's id (`MSX-269`, `D-142`, a note slug;
/// case-insensitive) puts that document first. Ids aren't in the FTS index,
/// so without this, searching a key found only the documents that *mention*
/// it, never the document itself (AMT-43).
pub fn search(conn: &Connection, query: &str, f: &SearchFilter) -> Result<Vec<SearchHit>> {
    let mut hits = search_with_expr(conn, &fts_query(query), f)?;
    if let Some(mut exact) = exact_id_hit(conn, query.trim(), f)? {
        hits.retain(|h| !h.id.eq_ignore_ascii_case(&exact.id));
        // bm25 scores are negative and lower is better: rank it one point
        // ahead of the best full-text hit, keeping `score` readable in JSON.
        exact.score = hits.iter().map(|h| h.score).fold(0.0, f64::min) - 1.0;
        hits.insert(0, exact);
        hits.truncate(search_limit(f) as usize);
    }
    Ok(hits)
}

/// The document whose id is exactly `q`, if it passes the filters. Its
/// score is set by the caller, relative to the full-text hits.
fn exact_id_hit(conn: &Connection, q: &str, f: &SearchFilter) -> Result<Option<SearchHit>> {
    if q.is_empty() || q.contains(char::is_whitespace) {
        return Ok(None);
    }
    // documents.id is COLLATE NOCASE, so `=` is already case-insensitive.
    let mut sql = String::from(
        "SELECT d.id, d.type, d.title, substr(d.body, 1, 160) FROM documents d WHERE d.id = ?",
    );
    let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(q.to_string())];
    push_search_filters(f, &mut sql, &mut args);
    let hit = conn
        .query_row(
            &sql,
            rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
            |r| {
                let body: String = r.get(3)?;
                Ok(SearchHit {
                    id: r.get(0)?,
                    doc_type: r.get(1)?,
                    title: r.get(2)?,
                    snippet: body.split_whitespace().collect::<Vec<_>>().join(" "),
                    score: 0.0,
                })
            },
        )
        .optional()?;
    Ok(hit)
}

fn search_limit(f: &SearchFilter) -> i64 {
    if f.limit > 0 {
        f.limit
    } else {
        25
    }
}

/// The type / status / tag / project filters shared by every search query.
fn push_search_filters(f: &SearchFilter, sql: &mut String, args: &mut Vec<Box<dyn ToSql>>) {
    if let Some(t) = &f.doc_type {
        sql.push_str(" AND d.type = ?");
        args.push(Box::new(t.clone()));
    }
    if let Some(s) = &f.status {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM issues i WHERE i.doc_id = d.doc_id AND i.status = ?)",
        );
        args.push(Box::new(s.clone()));
    }
    if let Some(t) = &f.tag {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM tags t WHERE t.doc_id = d.doc_id AND t.tag = lower(?))",
        );
        args.push(Box::new(t.clone()));
    }
    if let Some(p) = &f.project {
        sql.push_str(
            " AND EXISTS(SELECT 1 FROM issues i WHERE i.doc_id = d.doc_id AND i.project = ?)",
        );
        args.push(Box::new(p.clone()));
    }
}

/// Recall-oriented related-doc search: ORs the query terms so a doc sharing
/// *some* words surfaces. Used by [`context_pack`]; keeps [`search`]'s AND
/// semantics untouched for explicit user search.
pub fn search_related(conn: &Connection, query: &str, f: &SearchFilter) -> Result<Vec<SearchHit>> {
    search_with_expr(conn, &fts_query_any(query), f)
}

/// Run a prepared FTS5 match expression (already quoted/joined by a `fts_query*`
/// builder) through the shared ranked-hit query. Empty expr → no hits.
fn search_with_expr(
    conn: &Connection,
    match_expr: &str,
    f: &SearchFilter,
) -> Result<Vec<SearchHit>> {
    if match_expr.is_empty() {
        return Ok(Vec::new());
    }
    let match_expr = match_expr.to_string();
    let mut sql = String::from(
        "SELECT d.id, d.type, d.title,
                snippet(documents_fts, 1, '**', '**', '…', 18),
                bm25(documents_fts)
         FROM documents_fts
         JOIN documents d ON d.doc_id = documents_fts.rowid
         WHERE documents_fts MATCH ?",
    );
    let mut args: Vec<Box<dyn ToSql>> = vec![Box::new(match_expr)];
    push_search_filters(f, &mut sql, &mut args);
    sql.push_str(" ORDER BY bm25(documents_fts) LIMIT ?");
    args.push(Box::new(search_limit(f)));
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        |r| {
            Ok(SearchHit {
                id: r.get(0)?,
                doc_type: r.get(1)?,
                title: r.get(2)?,
                snippet: r.get(3)?,
                score: r.get(4)?,
            })
        },
    )?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Lowercased alphanumeric tokens of a title, for cheap similarity.
fn norm_tokens(title: &str) -> Vec<String> {
    title
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_lowercase())
        .collect()
}

/// Jaccard overlap of two token sets: |A∩B| / |A∪B|, in [0.0, 1.0].
fn jaccard(a: &[String], b: &[String]) -> f64 {
    if a.is_empty() && b.is_empty() {
        return 1.0;
    }
    let sa: std::collections::HashSet<&String> = a.iter().collect();
    let sb: std::collections::HashSet<&String> = b.iter().collect();
    let inter = sa.intersection(&sb).count();
    let union = sa.union(&sb).count();
    if union == 0 {
        0.0
    } else {
        inter as f64 / union as f64
    }
}

/// A note flagged as a likely duplicate of a candidate title.
pub struct SimilarNote {
    pub id: String,
    pub title: String,
    /// Normalized-title token Jaccard similarity in (0.0, 1.0]; 1.0 = identical
    /// after normalization.
    pub score: f64,
}

/// Minimum normalized-title token Jaccard for two note titles to count as
/// near-duplicates. 0.6 means the titles share ~60%+ of their significant
/// words (e.g. "Auth token rotation" vs "Auth token rotation notes" ≈ 0.75),
/// while distinct titles stay well below it. We use FTS only to cheaply narrow
/// candidates (any shared term), then confirm with this overlap so an
/// incidental one-word FTS hit is never treated as a duplicate. No fuzzy-match
/// crate — pure std token overlap keeps deps at zero.
const DEDUPE_JACCARD_THRESHOLD: f64 = 0.6;

/// Find existing notes whose titles are near-duplicates of `title`.
///
/// Cheap two-stage filter: FTS5 over `title` (restricted to `type='note'`) to
/// pull candidates sharing any term, then a normalized-token Jaccard gate.
/// Returns matches sorted by descending similarity. Shared by the CLI
/// `--dedupe` flag and the MCP `create_note` tool.
pub fn find_similar_notes(conn: &Connection, title: &str) -> Result<Vec<SimilarNote>> {
    let cand_tokens = norm_tokens(title);
    if cand_tokens.is_empty() {
        return Ok(Vec::new());
    }
    // OR the title's tokens so FTS returns any note sharing at least one term
    // (store::search ANDs terms, which would miss a note whose title omits one
    // word of the candidate). We then apply the Jaccard gate below; FTS is only
    // the cheap candidate-narrowing pass.
    let match_expr = cand_tokens
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" OR ");
    let mut stmt = conn.prepare(
        "SELECT d.id, d.title
         FROM documents_fts
         JOIN documents d ON d.doc_id = documents_fts.rowid
         WHERE documents_fts MATCH ?1 AND d.type = 'note'
         ORDER BY bm25(documents_fts) LIMIT 50",
    )?;
    let candidates: Vec<(String, String)> = stmt
        .query_map([match_expr], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut out: Vec<SimilarNote> = Vec::new();
    for (cid, ctitle) in candidates {
        let score = jaccard(&cand_tokens, &norm_tokens(&ctitle));
        if score >= DEDUPE_JACCARD_THRESHOLD {
            out.push(SimilarNote {
                id: cid,
                title: ctitle,
                score,
            });
        }
    }
    out.sort_by(|a, b| {
        b.score
            .partial_cmp(&a.score)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(out)
}

pub struct NewDecision {
    pub title: String,
    pub body: String,
    /// Issue key this decision resolves. Required — a decision without an
    /// issue is just a note.
    pub resolves: String,
    pub status: String,
    pub supersedes: Option<String>,
    pub author: String,
}

const DECISION_COLS: &str = "d.id, d.title, dc.resolves, dc.status, dc.superseded_by,
    d.created_at, d.updated_at";

fn decision_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Decision> {
    Ok(Decision {
        id: r.get(0)?,
        title: r.get(1)?,
        resolves: r.get(2)?,
        status: r.get(3)?,
        superseded_by: r.get(4)?,
        created_at: r.get(5)?,
        updated_at: r.get(6)?,
        body: None,
    })
}

/// Record a decision against an issue (ADR-for-agents). The decision becomes
/// a linkable document ([[D-1]]) and shows up in the issue's backlinks and
/// activity log; optionally supersedes an earlier decision.
pub fn record_decision(conn: &mut Connection, nd: NewDecision) -> Result<Decision> {
    if nd.status != "proposed" && nd.status != "accepted" {
        return Err(msg(format!(
            "invalid decision status '{}' (new decisions are 'proposed' or 'accepted')",
            nd.status
        )));
    }
    let tx = immediate(conn)?;
    let (issue_doc_id, issue_type): (i64, String) = tx
        .query_row(
            "SELECT doc_id, type FROM documents WHERE id = ?1",
            [&nd.resolves],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .ok_or_else(|| msg(format!("issue '{}' not found", nd.resolves)))?;
    if issue_type != "issue" {
        return Err(msg(format!(
            "'{}' is a {issue_type}, decisions must resolve an issue",
            nd.resolves
        )));
    }
    let issue_key: String = tx.query_row(
        "SELECT id FROM documents WHERE doc_id = ?1",
        [issue_doc_id],
        |r| r.get(0),
    )?;

    let num: i64 = tx.query_row(
        "SELECT COALESCE(MAX(decision_num), 0) + 1 FROM decisions",
        [],
        |r| r.get(0),
    )?;
    let id = format!("D-{num}");
    let at = db::now(&tx)?;
    tx.execute(
        "INSERT INTO documents(id, type, title, body, created_at, updated_at)
         VALUES (?1, 'decision', ?2, ?3, ?4, ?4)",
        params![id, nd.title, nd.body, at],
    )?;
    let doc_id = tx.last_insert_rowid();
    tx.execute(
        "INSERT INTO decisions(doc_id, decision_num, resolves, status) VALUES (?1, ?2, ?3, ?4)",
        params![doc_id, num, issue_key, nd.status],
    )?;
    refresh_body_derived(&tx, doc_id, &nd.body)?;
    // Guarantee the graph edge decision → issue even if the body never
    // mentions it, so the issue's backlinks always surface its decisions.
    tx.execute(
        "INSERT INTO links(source_doc_id, target_raw, target_doc_id) VALUES (?1, ?2, ?3)",
        params![doc_id, issue_key, issue_doc_id],
    )?;
    resolve_dangling(&tx, doc_id, &id, &nd.title)?;
    append_activity(&tx, doc_id, &nd.author, "event", "recorded")?;
    append_activity(
        &tx,
        issue_doc_id,
        &nd.author,
        "event",
        &format!("decision recorded: [[{id}]] {}", nd.title),
    )?;
    touch(&tx, issue_doc_id)?;

    if let Some(old_id) = &nd.supersedes {
        let old_doc: Option<(i64, String)> = tx
            .query_row(
                "SELECT d.doc_id, d.id FROM documents d JOIN decisions dc ON dc.doc_id = d.doc_id
                 WHERE d.id = ?1",
                [old_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (old_doc_id, old_key) =
            old_doc.ok_or_else(|| msg(format!("decision '{old_id}' not found")))?;
        tx.execute(
            "UPDATE decisions SET status = 'superseded', superseded_by = ?1 WHERE doc_id = ?2",
            params![id, old_doc_id],
        )?;
        append_activity(
            &tx,
            old_doc_id,
            &nd.author,
            "event",
            &format!("superseded by [[{id}]]"),
        )?;
        touch(&tx, old_doc_id)?;
        // graph edge new decision → superseded decision
        tx.execute(
            "INSERT INTO links(source_doc_id, target_raw, target_doc_id) VALUES (?1, ?2, ?3)",
            params![doc_id, old_key, old_doc_id],
        )?;
    }
    tx.commit()?;
    get_decision(conn, &id)
}

pub fn get_decision(conn: &Connection, id: &str) -> Result<Decision> {
    let sql = format!(
        "SELECT {DECISION_COLS}, d.body FROM documents d JOIN decisions dc ON dc.doc_id = d.doc_id
         WHERE d.id = ?1"
    );
    let mut decision: Decision = conn
        .query_row(&sql, [id], |r| {
            let mut dec = decision_from_row(r)?;
            dec.body = Some(r.get(7)?);
            Ok(dec)
        })
        .optional()?
        .ok_or_else(|| msg(format!("no decision '{id}'")))?;
    if decision
        .body
        .as_deref()
        .is_some_and(|b| b.trim().is_empty())
    {
        decision.body = None;
    }
    Ok(decision)
}

pub fn list_decisions(
    conn: &Connection,
    issue: Option<&str>,
    include_superseded: bool,
) -> Result<Vec<Decision>> {
    let mut sql = format!(
        "SELECT {DECISION_COLS} FROM documents d JOIN decisions dc ON dc.doc_id = d.doc_id WHERE 1=1"
    );
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(issue) = issue {
        sql.push_str(" AND dc.resolves = ?");
        args.push(Box::new(issue.to_string()));
    }
    if !include_superseded {
        sql.push_str(" AND dc.status != 'superseded'");
    }
    sql.push_str(" ORDER BY dc.decision_num");
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(
        rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
        decision_from_row,
    )?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Serialized-char size of a `ContextPack` — the metric `--budget` caps.
fn pack_size(pack: &ContextPack) -> usize {
    serde_json::to_string(pack).map(|s| s.len()).unwrap_or(0)
}

/// One-command context bundle for an issue: the full issue (body + activity +
/// backlinks), the decisions resolving it, the bodies of backlinked docs, and
/// top-k FTS hits for related context — all reusing existing store primitives.
///
/// `budget` (chars) is a hard cap on the serialized pack. When exceeded, whole
/// lowest-relevance items are dropped in order — (1) FTS hits, worst-bm25
/// first; (2) backlink bodies, oldest first; (3) truncate activity — never the
/// issue body or decisions. Each cut is named in `pack.dropped`.
pub fn context_pack(conn: &Connection, key: &str, budget: Option<i64>) -> Result<ContextPack> {
    // Issue with body, activity, and backlinks already populated.
    let issue = get_issue(conn, key)?;

    // Decisions resolving this issue (non-superseded), each with its body.
    let mut decisions = list_decisions(conn, Some(&issue.id), false)?;
    for d in &mut decisions {
        if d.body.is_none() {
            d.body = get_decision(conn, &d.id)?.body;
        }
    }

    // Linked docs' bodies, in BOTH directions: the notes/issues this issue
    // references (forward links — the primary context an agent needs) and the
    // docs that reference it (inbound backlinks). Decisions are surfaced in
    // their own field, and the issue links to itself via decision edges, so
    // exclude decisions and the issue itself. FTS hits below also skip these.
    let mut excluded: std::collections::HashSet<String> = std::collections::HashSet::new();
    excluded.insert(issue.id.clone());
    for d in &decisions {
        excluded.insert(d.id.clone());
    }
    let doc_id = doc_id_of(conn, &issue.id)?;
    let mut linked_docs: Vec<LinkedDoc> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    // Forward links first (what the issue points at), then inbound backlinks.
    let candidates = forward_links_of(conn, doc_id)?
        .into_iter()
        .chain(issue.backlinks.iter().cloned());
    for b in candidates {
        if b.doc_type == "decision" || excluded.contains(&b.id) || !seen.insert(b.id.clone()) {
            continue;
        }
        let doc = get_doc(conn, &b.id)?;
        excluded.insert(doc.id.clone());
        linked_docs.push(LinkedDoc {
            id: doc.id,
            doc_type: doc.doc_type,
            title: doc.title,
            body: doc.body.unwrap_or_default(),
            updated_at: doc.updated_at,
        });
    }

    // Top-k related hits by the issue title. Uses the OR-joined recall query
    // (search_related, not search) so a doc that shares only *some* of the
    // title's terms still surfaces — explicit search keeps its stricter AND
    // semantics. Excludes docs already in the pack.
    let query = issue.title.clone();
    let raw_hits = search_related(
        conn,
        &query,
        &SearchFilter {
            limit: 5 + excluded.len() as i64,
            ..Default::default()
        },
    )?;
    let fts_hits: Vec<SearchHit> = raw_hits
        .into_iter()
        .filter(|h| !excluded.contains(&h.id))
        .take(5)
        .collect();

    let mut pack = ContextPack {
        issue,
        decisions,
        linked_docs,
        fts_hits,
        budget,
        dropped: Vec::new(),
    };

    if let Some(cap) = budget {
        trim_to_budget(&mut pack, cap);
    }
    Ok(pack)
}

/// Drop whole lowest-relevance items until the pack serializes under `cap`
/// chars, recording each cut in `pack.dropped`. Order: FTS hits worst-bm25
/// first, then backlink bodies oldest first, then truncate activity. Never
/// drops the issue body or decisions.
fn trim_to_budget(pack: &mut ContextPack, cap: i64) {
    let cap = cap.max(0) as usize;

    // (1) FTS hits: search returns them best-first (bm25 ascending), so the
    // worst match is the last element — pop from the end.
    while pack_size(pack) > cap {
        let Some(hit) = pack.fts_hits.pop() else {
            break;
        };
        pack.dropped.push(format!("fts_hit {}", hit.id));
    }

    // (2) Backlink bodies: oldest first (ascending updated_at).
    if pack_size(pack) > cap && !pack.linked_docs.is_empty() {
        pack.linked_docs
            .sort_by(|a, b| a.updated_at.cmp(&b.updated_at));
        while pack_size(pack) > cap {
            if pack.linked_docs.is_empty() {
                break;
            }
            let doc = pack.linked_docs.remove(0);
            pack.dropped.push(format!("backlink {}", doc.id));
        }
    }

    // (3) Truncate activity (oldest entries first) as a last resort. The issue
    // body and decisions are never touched.
    if pack_size(pack) > cap && !pack.issue.activity.is_empty() {
        let before = pack.issue.activity.len();
        while pack_size(pack) > cap && !pack.issue.activity.is_empty() {
            pack.issue.activity.remove(0);
        }
        let cut = before - pack.issue.activity.len();
        if cut > 0 {
            pack.dropped
                .push(format!("activity ({cut} of {before} entries)"));
        }
    }
}

/// Bulk-insert `count` synthetic issues in a single transaction, for perf
/// benchmarking and demos (`amt seed`). Structure is deterministic: ids, titles,
/// priorities, statuses, projects, labels, and links are pure functions of the
/// row index (no RNG dependency), so a given `count` always produces the same
/// shape. Only timestamps float (they are anchored to "now").
///
/// Issues span all priorities, a spread of statuses (~40% left claimable), a
/// handful of projects and labels, and every fifth issue wikilinks a prior one
/// so backlink/graph reads have realistic fan-in. Non-open issues carry a
/// backdated lifecycle (`created` → `claimed` → `released`/`done`) by a small
/// pool of worker agents, so `stats` and `agents` report real throughput,
/// cycle times, and per-agent counts rather than zeros. Creation times are
/// staggered so age-tiebroken ordering (`claim`/`list`) behaves realistically.
///
/// Returns the number of issues created.
///
/// Note: assumes the workspace has no pre-existing non-project document whose id
/// collides with a seed project slug (`core`/`web`/`cli`/`ops`); such a clash is
/// left to `doctor` to surface, as with any hand-authored data.
pub fn seed(conn: &mut Connection, count: usize, author: &str) -> Result<usize> {
    if count == 0 {
        return Ok(0);
    }
    const TOPICS: &[&str] = &[
        "auth",
        "token",
        "rotation",
        "cache",
        "index",
        "search",
        "migration",
        "registry",
        "claim",
        "lease",
        "webhook",
        "export",
        "import",
        "graph",
        "budget",
        "vacuum",
        "checkpoint",
        "schema",
        "cursor",
        "backlink",
    ];
    const PROJECTS: &[&str] = &["core", "web", "cli", "ops"];
    const LABELS: &[&str] = &["engine", "ops", "ux", "perf", "docs"];
    // Non-terminal-heavy status spread; backlog+todo (2 of 5) stay claimable.
    const STATUS_CYCLE: &[&str] = &["backlog", "todo", "in_review", "done", "canceled"];
    const WORKERS: &[&str] = &["agent-a", "agent-b", "agent-c"];
    // Seconds between successive issues' creation, so ages spread out.
    const STEP: i64 = 600;

    let tx = immediate(conn)?;
    let prefix = db::id_prefix(&tx)?;
    let start: i64 = tx.query_row(
        "SELECT COALESCE(MAX(issue_num), 0) + 1 FROM issues",
        [],
        |r| r.get(0),
    )?;
    let n = count as i64;

    // Insert one activity row with an explicit backdated timestamp (`age`
    // seconds before now — larger = older), so lifecycle events land in
    // chronological order and `stats`/`agents` can reconstruct cycle times.
    let activity = |tx: &Transaction<'_>,
                    doc_id: i64,
                    seq: i64,
                    age: i64,
                    author: &str,
                    kind: &str,
                    body: &str|
     -> Result<()> {
        tx.execute(
            "INSERT INTO activity(doc_id, seq, at, author, kind, body)
             VALUES (?1, ?2, strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||?3||' seconds'), ?4, ?5, ?6)",
            params![doc_id, seq, age, author, kind, body],
        )?;
        Ok(())
    };

    // Referenced projects exist as documents so `doctor` stays quiet on seeds.
    for p in PROJECTS {
        tx.execute(
            "INSERT OR IGNORE INTO documents(id, type, title, body, created_at, updated_at)
             VALUES (?1, 'project', ?1, '',
               strftime('%Y-%m-%dT%H:%M:%fZ','now'), strftime('%Y-%m-%dT%H:%M:%fZ','now'))",
            params![p],
        )?;
    }

    for k in 0..count {
        let ki = k as i64;
        let num = start + ki;
        let key = format!("{prefix}-{num}");
        let topic_a = TOPICS[k % TOPICS.len()];
        let topic_b = TOPICS[(k / TOPICS.len() + 1) % TOPICS.len()];
        let title = format!("Seed {num}: {topic_a} {topic_b}");
        // Every fifth issue (past the first window) links a prior seeded issue.
        let links_back = k >= 5 && k % 5 == 0;
        let body = if links_back {
            format!(
                "Work on {topic_a} and {topic_b}. Relates to [[{prefix}-{}]].",
                num - 5
            )
        } else {
            format!("Work on {topic_a} and {topic_b}.")
        };
        let status = STATUS_CYCLE[k % STATUS_CYCLE.len()];
        let worker = WORKERS[k % WORKERS.len()];
        // Oldest issue first: index 0 created `n*STEP`s ago, the last ~STEPs ago.
        let created_age = (n - ki) * STEP;

        tx.execute(
            "INSERT INTO documents(id, type, title, body, created_at, updated_at)
             VALUES (?1, 'issue', ?2, ?3,
               strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||?4||' seconds'),
               strftime('%Y-%m-%dT%H:%M:%fZ','now','-'||?4||' seconds'))",
            params![key, title, body, created_age],
        )?;
        let doc_id = tx.last_insert_rowid();
        tx.execute(
            "INSERT INTO issues(doc_id, issue_num, status, priority, project)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                doc_id,
                num,
                status,
                PRIORITIES[k % PRIORITIES.len()],
                PROJECTS[k % PROJECTS.len()],
            ],
        )?;
        tx.execute(
            "INSERT OR IGNORE INTO tags(doc_id, tag, src) VALUES (?1, lower(?2), 'label')",
            params![doc_id, LABELS[k % LABELS.len()]],
        )?;
        // Only the linking issues need the (comparatively costly) body-derived
        // link/tag refresh; the rest carry no wikilinks, so skip it for them.
        if links_back {
            refresh_body_derived(&tx, doc_id, &body)?;
        }

        // Backdated lifecycle so `stats`/`agents` see real events. Events use
        // the exact bodies those readers match (`claimed (…)`, `…→ done`).
        activity(&tx, doc_id, 1, created_age, author, "event", "created")?;
        match status {
            // Claimed then released to review/done: one claim, one release, no
            // overlap — clean under `stats`'s claim-integrity replay.
            "in_review" | "done" => {
                activity(
                    &tx,
                    doc_id,
                    2,
                    (created_age - 60).max(0),
                    worker,
                    "event",
                    "claimed (+900s)",
                )?;
                activity(
                    &tx,
                    doc_id,
                    3,
                    (created_age - 420).max(0),
                    worker,
                    "event",
                    &format!("released; status: in_progress → {status}"),
                )?;
            }
            // Abandoned work: a status change, no claim (so it doesn't inflate
            // claim/throughput counts).
            "canceled" => {
                activity(
                    &tx,
                    doc_id,
                    2,
                    (created_age - 300).max(0),
                    worker,
                    "event",
                    "status: backlog → canceled",
                )?;
            }
            // backlog / todo: created only — still open and claimable.
            _ => {}
        }
    }

    // Heal any pre-existing dangling links that point at ids/titles this seed
    // just created, mirroring create_issue's per-insert resolve_dangling
    // (batched into one statement here). Links between seeded issues already
    // resolved inline via refresh_body_derived.
    tx.execute(
        "UPDATE links SET target_doc_id = (
            SELECT d.doc_id FROM documents d
            WHERE lower(d.id) = lower(links.target_raw)
               OR lower(d.title) = lower(links.target_raw)
            LIMIT 1)
         WHERE target_doc_id IS NULL
           AND EXISTS(
             SELECT 1 FROM documents d
             WHERE lower(d.id) = lower(links.target_raw)
                OR lower(d.title) = lower(links.target_raw))",
        [],
    )?;

    tx.commit()?;
    Ok(count)
}

pub fn doctor(conn: &Connection) -> Result<DoctorReport> {
    let now = db::now(conn)?;
    let mut stmt = conn.prepare(
        "SELECT d.id, l.target_raw FROM links l
         JOIN documents d ON d.doc_id = l.source_doc_id
         WHERE l.target_doc_id IS NULL ORDER BY d.id",
    )?;
    // `[[alias:KEY]]` links point into another registered workspace's DB, so
    // they can never resolve locally — don't flag them as broken.
    let registered = crate::registry::load().unwrap_or_default();
    let unresolved_links: Vec<UnresolvedLink> = stmt
        .query_map([], |r| {
            Ok(UnresolvedLink {
                source: r.get(0)?,
                target: r.get(1)?,
            })
        })?
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|l| {
            !wikilink::cross_workspace(&l.target)
                .is_some_and(|(alias, _)| registered.contains_key(alias))
        })
        .collect();

    let mut stmt = conn.prepare(
        "SELECT d.id, i.claimed_by, i.claim_expires_at
         FROM issues i JOIN documents d ON d.doc_id = i.doc_id
         WHERE i.claimed_by IS NOT NULL AND i.claim_expires_at < ?1",
    )?;
    let stale_claims: Vec<StaleClaim> = stmt
        .query_map([&now], |r| {
            Ok(StaleClaim {
                id: r.get(0)?,
                claimed_by: r.get(1)?,
                expired_at: r.get(2)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;

    let mut stmt = conn.prepare(
        "SELECT d.id, i.parent_id FROM issues i JOIN documents d ON d.doc_id = i.doc_id
         WHERE i.parent_id IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM documents p WHERE p.id = i.parent_id)",
    )?;
    let missing_parents: Vec<MissingRef> = stmt
        .query_map([], |r| {
            Ok(MissingRef {
                id: r.get(0)?,
                references: r.get(1)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;

    let mut stmt = conn.prepare(
        "SELECT d.id, i.project FROM issues i JOIN documents d ON d.doc_id = i.doc_id
         WHERE i.project IS NOT NULL
           AND NOT EXISTS(SELECT 1 FROM documents p WHERE p.id = i.project AND p.type = 'project')",
    )?;
    let missing_projects: Vec<MissingRef> = stmt
        .query_map([], |r| {
            Ok(MissingRef {
                id: r.get(0)?,
                references: r.get(1)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;

    let mut stmt = conn.prepare(
        "SELECT d.id, dc.resolves FROM decisions dc JOIN documents d ON d.doc_id = dc.doc_id
         WHERE NOT EXISTS(
           SELECT 1 FROM documents i WHERE i.id = dc.resolves AND i.type = 'issue')",
    )?;
    let dangling_decisions: Vec<MissingRef> = stmt
        .query_map([], |r| {
            Ok(MissingRef {
                id: r.get(0)?,
                references: r.get(1)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;

    let dependency_cycles = find_dependency_cycles(conn)?;
    let malformed_labels = malformed_labels(conn)?;
    let closed_leases = closed_leases(conn)?;

    // `ok` folds only the gating checks: unresolved links and stale claims are
    // normal fleet states (see `DoctorReport::GATING`).
    let ok = missing_parents.is_empty()
        && missing_projects.is_empty()
        && dangling_decisions.is_empty()
        && dependency_cycles.is_empty()
        && malformed_labels.is_empty()
        && closed_leases.is_empty();
    Ok(DoctorReport {
        unresolved_links,
        stale_claims,
        missing_parents,
        missing_projects,
        dangling_decisions,
        dependency_cycles,
        malformed_labels,
        closed_leases,
        ok,
    })
}

/// Done/canceled issues still holding a lease — left behind by status
/// changes before AMT-46 (they count as claims in `agents` forever).
fn closed_leases(conn: &Connection) -> Result<Vec<ClosedLease>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, i.status, i.claimed_by FROM issues i JOIN documents d ON d.doc_id = i.doc_id
         WHERE i.claimed_by IS NOT NULL AND i.status IN ('done','canceled') ORDER BY d.id",
    )?;
    let rows = stmt
        .query_map([], |r| {
            Ok(ClosedLease {
                id: r.get(0)?,
                status: r.get(1)?,
                claimed_by: r.get(2)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    Ok(rows)
}

/// `amt doctor --fix`: end the leases closed issues still hold, logged as a
/// release (the integrity replay's lease-end marker). Idempotent.
pub fn fix_closed_leases(conn: &mut Connection, author: &str) -> Result<Vec<ClosedLease>> {
    let tx = immediate(conn)?;
    let found = closed_leases(&tx)?;
    for c in &found {
        let doc_id = doc_id_of(&tx, &c.id)?;
        tx.execute(
            "UPDATE issues SET claimed_by = NULL, claim_expires_at = NULL WHERE doc_id = ?1",
            [doc_id],
        )?;
        append_activity(
            &tx,
            doc_id,
            author,
            "event",
            &format!(
                "released; status: {s} → {s} (lease left by {} cleared by doctor --fix)",
                c.claimed_by,
                s = c.status
            ),
        )?;
        touch(&tx, doc_id)?;
    }
    tx.commit()?;
    Ok(found)
}

/// Explicit labels/tags that `split_labels` would have rewritten, e.g. the
/// single label `bug,ui` written before AMT-45. Body-derived #tags can't
/// contain commas, so only `src = 'label'` rows are checked.
fn malformed_labels(conn: &Connection) -> Result<Vec<MalformedLabel>> {
    let mut stmt = conn.prepare(
        "SELECT d.id, t.tag FROM tags t JOIN documents d ON d.doc_id = t.doc_id
         WHERE t.src = 'label' ORDER BY d.id, t.tag",
    )?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(rows
        .into_iter()
        .filter(|(_, tag)| is_malformed_label(tag))
        .map(|(id, label)| MalformedLabel {
            fixed: split_labels(&[&label]),
            id,
            label,
        })
        .collect())
}

/// `amt doctor --fix`: rewrite every malformed label into the labels it
/// should have been, logging the change on the document. Idempotent; returns
/// what was repaired.
pub fn fix_malformed_labels(conn: &mut Connection, author: &str) -> Result<Vec<MalformedLabel>> {
    let tx = immediate(conn)?;
    let found = malformed_labels(&tx)?;
    for m in &found {
        let doc_id = doc_id_of(&tx, &m.id)?;
        tx.execute(
            "DELETE FROM tags WHERE doc_id = ?1 AND tag = ?2 AND src = 'label'",
            params![doc_id, m.label],
        )?;
        for l in &m.fixed {
            tx.execute(
                "INSERT OR IGNORE INTO tags(doc_id, tag, src) VALUES (?1, lower(?2), 'label')",
                params![doc_id, l],
            )?;
        }
        // Never end this body in "→ <label>": stats and agents count any event
        // ending in "→ done" as a completion, so a legacy `done,` label would
        // have been logged as one.
        let into = if m.fixed.is_empty() {
            "(removed)".to_string()
        } else {
            format!("[{}]", m.fixed.join(", "))
        };
        append_activity(
            &tx,
            doc_id,
            author,
            "event",
            &format!("label repaired: split '{}' into {into}", m.label),
        )?;
        touch(&tx, doc_id)?;
    }
    tx.commit()?;
    Ok(found)
}

// ---------- event stream (R4) ----------

/// The current tip of the event stream (max activity rowid, 0 if empty). A
/// follower with no `--since` starts here so it only sees *new* events.
pub fn events_cursor(conn: &Connection) -> Result<i64> {
    Ok(
        conn.query_row("SELECT COALESCE(MAX(rowid), 0) FROM activity", [], |r| {
            r.get(0)
        })?,
    )
}

/// Activity events with cursor strictly greater than `since`, oldest first,
/// capped at `limit`. `activity.rowid` is a global monotonic insertion order,
/// so it's a stable cross-document cursor for tailing and catch-up.
pub fn events(conn: &Connection, since: i64, limit: i64) -> Result<Vec<EventRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {EVENT_COLS} FROM activity a JOIN documents d ON d.doc_id = a.doc_id
         WHERE a.rowid > ?1 ORDER BY a.rowid LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![since, limit], event_from_row)?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

const EVENT_COLS: &str = "a.rowid, d.id, d.type, a.seq, a.at, a.author, a.kind, a.body";

fn event_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<EventRow> {
    Ok(EventRow {
        cursor: r.get(0)?,
        id: r.get(1)?,
        doc_type: r.get(2)?,
        seq: r.get(3)?,
        at: r.get(4)?,
        author: r.get(5)?,
        kind: r.get(6)?,
        body: r.get(7)?,
    })
}

// ---------- fleet visibility (R9) ----------

/// Parse the lease TTL out of a claim event body like "claimed (+900s)" or
/// "claim taken over from x (expired lease, +900s)". Returns the seconds.
fn parse_ttl(body: &str) -> Option<i64> {
    let plus = body.rfind('+')?;
    let rest = &body[plus + 1..];
    let end = rest.find('s')?;
    rest[..end].parse::<i64>().ok()
}

fn is_claim_event(body: &str) -> bool {
    body.starts_with("claimed (")
        || body.starts_with("claim renewed")
        || body.starts_with("claim taken over from")
}

/// `at` + `secs` as an ISO-8601 (Z) timestamp, computed by SQLite so the format
/// matches `db::now` and comparisons stay lexicographic. `secs` may be negative
/// (an already-expired lease); the sign is baked into the modifier so SQLite
/// never sees an invalid `+-N seconds` (which would return NULL and error).
fn iso_plus_secs(conn: &Connection, at: &str, secs: i64) -> Result<String> {
    let modifier = format!("{secs:+} seconds"); // "+900 seconds" / "-10 seconds"
    Ok(conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1, ?2)",
        params![at, modifier],
        |r| r.get(0),
    )?)
}

/// Roster of every agent that has acted or holds a lease, with their live
/// leases, soonest expiry, last activity, and lifetime claim/completion counts.
pub fn agents(conn: &Connection) -> Result<Vec<AgentRow>> {
    let now = db::now(conn)?;
    let mut names: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    {
        let mut s = conn.prepare("SELECT DISTINCT author FROM activity")?;
        for r in s.query_map([], |r| r.get::<_, String>(0))? {
            names.insert(r?);
        }
        let mut s =
            conn.prepare("SELECT DISTINCT claimed_by FROM issues WHERE claimed_by IS NOT NULL")?;
        for r in s.query_map([], |r| r.get::<_, String>(0))? {
            names.insert(r?);
        }
        // Agents whose entire history was archived still belong on the roster.
        let mut s = conn.prepare("SELECT agent FROM agent_rollup")?;
        for r in s.query_map([], |r| r.get::<_, String>(0))? {
            names.insert(r?);
        }
    }
    let mut out = Vec::new();
    for name in names {
        let mut ls = conn.prepare(
            "SELECT d.id, i.claim_expires_at FROM issues i JOIN documents d ON d.doc_id = i.doc_id
             WHERE i.claimed_by = ?1 ORDER BY i.claim_expires_at",
        )?;
        let leases: Vec<(String, Option<String>)> = ls
            .query_map([&name], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<std::result::Result<_, _>>()?;
        let active_leases: Vec<String> = leases.iter().map(|(k, _)| k.clone()).collect();
        let next_expiry = leases.iter().filter_map(|(_, e)| e.clone()).min();
        let has_stale_lease = leases
            .iter()
            .any(|(_, e)| matches!(e, Some(exp) if exp.as_str() < now.as_str()));
        let last_activity: Option<String> = conn
            .query_row(
                "SELECT MAX(at) FROM activity WHERE author = ?1",
                [&name],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let claims: i64 = conn.query_row(
            "SELECT COUNT(*) FROM activity WHERE author = ?1 AND kind = 'event'
             AND (body LIKE 'claimed (%' OR body LIKE 'claim taken over from%')",
            [&name],
            |r| r.get(0),
        )?;
        // Distinct issues so a done → reopened → done issue counts once — and
        // distinct ACROSS the archive boundary: live completions (by issue
        // key) union the (agent, issue_key) rows frozen at archive time, so an
        // issue completed, archived, reopened, and completed again by the same
        // agent still counts once, exactly as if nothing had been archived.
        let completed: i64 = conn.query_row(
            "SELECT COUNT(*) FROM (
               SELECT d.id FROM activity a JOIN documents d ON d.doc_id = a.doc_id
                WHERE a.author = ?1 AND a.kind = 'event' AND ((a.body LIKE '%→ done' OR a.body LIKE '%→ done (forced by %') AND a.body NOT LIKE '%done → done%')
               UNION
               SELECT issue_key FROM agent_completions WHERE agent = ?1
             )",
            [&name],
            |r| r.get(0),
        )?;
        // Fold in counters rolled up when this agent's history was archived, so
        // `gc --archive-older-than` never zeroes anyone's lifetime numbers.
        // (claims is a plain event count, so addition is exact.)
        let rollup: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT claims, last_activity FROM agent_rollup WHERE agent = ?1",
                [&name],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        let (arch_claims, arch_last) = rollup.unwrap_or((0, None));
        let last_activity = match (last_activity, arch_last) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        out.push(AgentRow {
            name,
            active_leases,
            next_expiry,
            has_stale_lease,
            last_activity,
            claims: claims + arch_claims,
            completed,
        });
    }
    Ok(out)
}

/// Throughput, cycle time, and the claim-integrity audit over an optional
/// `--since` window (ISO-8601 lower bound on the completion time).
pub fn stats(conn: &Connection, since: Option<&str>) -> Result<Stats> {
    // Per issue: its done-time (latest '→ done' event) and first-claim time.
    // A forced release/status change appends "(forced by …)" after "→ done";
    // every completion reader matches both forms, or forced completions would
    // never count (found while adding forced status changes, AMT-46). A
    // "done → done" event (re-closing to clear a lease) is never a completion:
    // it would credit the closer and move done_at to the clearing time.
    // The '→ done' match must require kind='event' — a comment whose body ends
    // in '→ done' is not a real completion (agents() guards this the same way).
    //
    // Live history and archived history (issue_metrics, written by
    // `gc --archive-older-than`) are merged PER ISSUE KEY before the cycle is
    // computed — done_at takes the MAX and first_claim the MIN across both
    // sides — so an issue that was archived, reopened, and completed again
    // still reports exactly one completion whose cycle spans its full history,
    // identical to a workspace where nothing was ever archived.
    let mut sql = "SELECT (julianday(done_at) - julianday(first_claim)) * 86400.0 AS cycle
        FROM (
          SELECT key, MAX(done_at) AS done_at, MIN(claim_at) AS first_claim FROM (
            SELECT d.id AS key,
                   MAX(CASE WHEN a.kind='event' AND ((a.body LIKE '%→ done' OR a.body LIKE '%→ done (forced by %') AND a.body NOT LIKE '%done → done%') THEN a.at END) AS done_at,
                   MIN(CASE WHEN a.kind='event'
                        AND (a.body LIKE 'claimed (%' OR a.body LIKE 'claim taken over from%')
                        THEN a.at END) AS claim_at
            FROM documents d JOIN activity a ON a.doc_id = d.doc_id
            WHERE d.type = 'issue'
            GROUP BY d.doc_id
            UNION ALL
            SELECT issue_key, done_at, first_claim_at FROM issue_metrics
          )
          GROUP BY key
        )
        WHERE done_at IS NOT NULL"
        .to_string();
    let mut args: Vec<Box<dyn ToSql>> = Vec::new();
    if let Some(s) = since {
        sql.push_str(" AND done_at >= ?");
        args.push(Box::new(s.to_string()));
    }
    let mut stmt = conn.prepare(&sql)?;
    let cycles: Vec<Option<f64>> = stmt
        .query_map(
            rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
            |r| r.get::<_, Option<f64>>(0),
        )?
        .collect::<std::result::Result<_, _>>()?;
    let throughput = cycles.len() as i64;
    // Keep only non-negative cycles for avg/median: an inverted interval
    // (done recorded before the first claim, e.g. a reopened issue) isn't a
    // real cycle — exclude it rather than clamp it to 0 and skew the stats.
    // Throughput still counts every completed issue above.
    let mut vals: Vec<i64> = cycles
        .into_iter()
        .flatten()
        .filter(|c| *c >= 0.0)
        .map(|c| c.round() as i64)
        .collect();
    let avg_cycle_secs = if vals.is_empty() {
        None
    } else {
        Some((vals.iter().sum::<i64>() as f64 / vals.len() as f64).round() as i64)
    };
    vals.sort_unstable();
    let median_cycle_secs = vals.get(vals.len() / 2).copied();
    let integrity = claim_integrity(conn, since)?;
    Ok(Stats {
        since: since.map(String::from),
        throughput,
        avg_cycle_secs,
        median_cycle_secs,
        integrity,
    })
}

/// Replay the claim/release events per issue and flag any claim that landed
/// while another agent's recorded lease was still live — an overlapping claim
/// that should be impossible (the engine refuses it), so a non-empty result
/// means the log was tampered with or imported inconsistently. Automates the
/// manual "no overlapping claims" verification from dogfooding run #1.
fn claim_integrity(conn: &Connection, since: Option<&str>) -> Result<Integrity> {
    // Replay the FULL history — `since` must NOT filter the events here, because
    // the replay is stateful: dropping a lease's opening claim (before the
    // window) would reset the holder and mask an overlap that lands inside it.
    // The window is applied only to the *reported* overlaps, below.
    let sql = "SELECT d.id, a.author, a.at, a.body
        FROM documents d JOIN activity a ON a.doc_id = d.doc_id
        WHERE d.type = 'issue' AND a.kind = 'event'
          AND (a.body LIKE 'claimed (%' OR a.body LIKE 'claim renewed%'
               OR a.body LIKE 'claim taken over from%' OR a.body LIKE 'released; status:%')
        ORDER BY d.id, a.seq";
    let mut stmt = conn.prepare(sql)?;
    let events: Vec<(String, String, String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect::<std::result::Result<_, _>>()?;

    let (mut overlaps, _trailing_lease) = replay_overlaps(conn, events)?;
    // Frozen overlaps from archived history count too — an audit finding does
    // not stop being real because its events moved to the archive.
    let mut stmt =
        conn.prepare("SELECT issue, holder, claimant, at FROM archived_overlaps ORDER BY at")?;
    let frozen: Vec<ClaimOverlap> = stmt
        .query_map([], |r| {
            Ok(ClaimOverlap {
                issue: r.get(0)?,
                holder: r.get(1)?,
                claimant: r.get(2)?,
                at: r.get(3)?,
            })
        })?
        .collect::<std::result::Result<_, _>>()?;
    overlaps.extend(frozen);
    // Scope the *report* to the window (the replay above stayed full-history).
    if let Some(s) = since {
        overlaps.retain(|o| o.at.as_str() >= s);
    }
    Ok(Integrity {
        ok: overlaps.is_empty(),
        overlaps,
    })
}

/// Replay claim/release events (already ordered by issue then seq) and return
/// every overlapping claim, plus the expiry of a lease still open when the
/// history ends (meaningful only for single-issue input). Shared by the live
/// audit (which ignores the trailing lease) and the archiver, which freezes an
/// issue's overlaps into `archived_overlaps` before its events move out of the
/// live table — and skips issues whose trailing lease is still relevant.
fn replay_overlaps(
    conn: &Connection,
    events: Vec<(String, String, String, String)>,
) -> Result<(Vec<ClaimOverlap>, Option<String>)> {
    let mut overlaps = Vec::new();
    let mut cur_issue = String::new();
    let mut holder: Option<String> = None;
    let mut expiry: Option<String> = None;
    for (issue, author, at, body) in events {
        if issue != cur_issue {
            cur_issue = issue.clone();
            holder = None;
            expiry = None;
        }
        if body.starts_with("released; status:") {
            holder = None;
            expiry = None;
            continue;
        }
        if is_claim_event(&body) {
            // Overlap: a different agent claims while the holder's lease is still
            // live (its recorded expiry is strictly after this claim's time).
            if let (Some(h), Some(exp)) = (&holder, &expiry) {
                if h != &author && at.as_str() < exp.as_str() {
                    overlaps.push(ClaimOverlap {
                        issue: issue.clone(),
                        holder: h.clone(),
                        claimant: author.clone(),
                        at: at.clone(),
                    });
                }
            }
            // A claim event with an unparseable ttl is itself an anomaly; hold
            // it as a far-future lease so a later different-agent claim IS
            // flagged (fail toward surfacing overlaps in an audit) rather than
            // treating it as a zero-length lease that silently masks them.
            expiry = Some(match parse_ttl(&body) {
                Some(ttl) => iso_plus_secs(conn, &at, ttl)?,
                None => "9999-12-31T23:59:59.999Z".to_string(),
            });
            holder = Some(author);
        }
    }
    Ok((overlaps, expiry))
}

/// What `archive_activity` did, for the gc report.
#[derive(Debug, Serialize)]
pub struct ArchiveReport {
    pub issues_archived: i64,
    pub rows_archived: i64,
}

/// Archive the activity of long-closed issues into the `archive.db` side file
/// (AMT-20), so `gc`'s VACUUM can actually shrink the main DB.
///
/// Scope: issues in a terminal status (`done`/`canceled`) whose *entire*
/// activity is older than `older_than_days`. The issue itself (body, labels,
/// links) stays in the main DB — only its activity chatter moves. A single
/// marker event replaces the moved rows so `show`/`context` say what happened.
///
/// Metrics are preserved exactly, not approximately: before an issue's rows
/// move, its completion time + cycle time are rolled into `issue_metrics`, its
/// per-agent claim/completion counts into `agent_rollup`, and any claim
/// overlaps into `archived_overlaps`. `stats`, `agents`, and the integrity
/// audit read live + rollup, so their numbers do not change when history moves.
///
/// Crash safety: the copy into archive.db and the delete from the live table
/// are separate commits (WAL mode cannot commit across two databases
/// atomically). The copy goes first and is idempotent — archive rows are keyed
/// by (issue_key, seq) and re-copied with INSERT OR REPLACE — so a crash
/// between the two phases leaves duplicates that the next run resolves, never
/// lost history. Concurrent writers are fenced per issue: only rows up to the
/// seq captured at candidate time are copied, and the delete is skipped for
/// any issue whose max seq moved in the meantime (a comment landed mid-run),
/// so a row can never be deleted without having been copied.
pub fn archive_activity(
    conn: &mut Connection,
    archive_path: &std::path::Path,
    older_than_days: i64,
    agent: &str,
) -> Result<ArchiveReport> {
    if older_than_days < 0 {
        return Err(msg("--archive-older-than must be >= 0 days"));
    }
    let now = db::now(conn)?;
    let cutoff: String = conn.query_row(
        "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1, '-'||?2||' days')",
        params![now, older_than_days],
        |r| r.get(0),
    )?;

    // Candidates: terminal issues whose newest activity predates the cutoff.
    // "Newest activity" (not created_at) so an old issue that someone commented
    // on recently is left alone. An issue already reduced to nothing but its
    // archive marker (kind checked, so a user comment that merely looks like
    // one doesn't block archiving) is skipped, or every later run would
    // re-archive markers. MAX(a.seq) is the fence for the concurrency check in
    // phase 2: only rows up to it are copied, and an issue is skipped if
    // anything newer appears before its delete.
    let mut stmt = conn.prepare(
        "SELECT d.doc_id, d.id, MAX(a.seq)
         FROM documents d
         JOIN issues i ON i.doc_id = d.doc_id
         JOIN activity a ON a.doc_id = d.doc_id
         WHERE i.status IN ('done','canceled')
         GROUP BY d.doc_id
         HAVING MAX(a.at) < ?1
            AND NOT (COUNT(*) = 1 AND MIN(a.kind) = 'event'
                     AND MIN(a.body) LIKE 'activity archived (%')
         ORDER BY d.id",
    )?;
    let candidates: Vec<(i64, String, i64)> = stmt
        .query_map([&cutoff], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<std::result::Result<_, _>>()?;
    drop(stmt);
    if candidates.is_empty() {
        return Ok(ArchiveReport {
            issues_archived: 0,
            rows_archived: 0,
        });
    }

    // Phase 1: copy each candidate's rows — bounded to the seq fence — into
    // the archive (its own commit; idempotent on re-run, see the doc comment).
    let archive = db::open_archive(archive_path)?;
    archive.execute_batch("BEGIN")?;
    {
        let mut read = conn.prepare(
            "SELECT seq, at, author, kind, body FROM activity
             WHERE doc_id = ?1 AND seq <= ?2 ORDER BY seq",
        )?;
        let mut write = archive.prepare(
            "INSERT OR IGNORE INTO activity(issue_key, seq, at, author, kind, body, archived_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        )?;
        for (doc_id, key, max_seq) in &candidates {
            let rows: Vec<(i64, String, String, String, String)> = read
                .query_map(params![doc_id, max_seq], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?
                .collect::<std::result::Result<_, _>>()?;
            for (seq, at, author, kind, body) in rows {
                write.execute(params![key, seq, at, author, kind, body, now])?;
            }
        }
    }
    archive.execute_batch("COMMIT")?;

    // Phase 2: one main-DB transaction — roll up metrics, then delete and mark.
    let tx = immediate(conn)?;
    let mut issues_archived = 0i64;
    let mut rows_archived = 0i64;
    for (doc_id, key, max_seq) in &candidates {
        // Concurrency fence: another agent may have appended to this issue
        // between the candidate scan / phase-1 copy and this transaction.
        // Anything beyond the fence was never copied, so deleting it would
        // destroy history — skip the issue; the stray phase-1 copy in the
        // archive is harmless (nothing reads it until a later run re-copies
        // and supersedes it).
        let live_max: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) FROM activity WHERE doc_id = ?1",
            [doc_id],
            |r| r.get(0),
        )?;
        if live_max != *max_seq {
            continue;
        }

        // Freeze this issue's claim overlaps before its evidence moves out —
        // and if the history ends with a lease still open past the cutoff
        // (e.g. done via a status edit without a release), keep the issue
        // live: archiving would discard the replay state that lets the audit
        // flag a conflicting claim after a reopen.
        let mut ev = tx.prepare(
            "SELECT ?1, author, at, body FROM activity
             WHERE doc_id = ?2 AND kind = 'event'
               AND (body LIKE 'claimed (%' OR body LIKE 'claim renewed%'
                    OR body LIKE 'claim taken over from%' OR body LIKE 'released; status:%')
             ORDER BY seq",
        )?;
        let events: Vec<(String, String, String, String)> = ev
            .query_map(params![key, doc_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(ev);
        let (overlaps, trailing_lease) = replay_overlaps(&tx, events)?;
        if matches!(&trailing_lease, Some(exp) if exp.as_str() >= cutoff.as_str()) {
            continue;
        }
        for o in overlaps {
            tx.execute(
                "INSERT INTO archived_overlaps(issue, holder, claimant, at)
                 VALUES (?1, ?2, ?3, ?4)",
                params![o.issue, o.holder, o.claimant, o.at],
            )?;
        }

        // Completion boundaries for this issue, from the rows about to move.
        // Stored raw (not as a precomputed cycle) and MAX/MIN-merged with any
        // earlier archive pass, so stats can span a history split across
        // archive runs exactly as if it were never archived.
        let (done_at, first_claim): (Option<String>, Option<String>) = tx.query_row(
            "SELECT MAX(CASE WHEN kind='event' AND ((body LIKE '%→ done' OR body LIKE '%→ done (forced by %') AND body NOT LIKE '%done → done%') THEN at END),
                    MIN(CASE WHEN kind='event' AND (body LIKE 'claimed (%'
                         OR body LIKE 'claim taken over from%') THEN at END)
             FROM activity WHERE doc_id = ?1",
            [doc_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )?;
        tx.execute(
            "INSERT INTO issue_metrics(issue_key, done_at, first_claim_at, archived_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(issue_key) DO UPDATE SET
               done_at = CASE
                 WHEN excluded.done_at IS NULL THEN done_at
                 WHEN done_at IS NULL THEN excluded.done_at
                 ELSE MAX(done_at, excluded.done_at) END,
               first_claim_at = CASE
                 WHEN excluded.first_claim_at IS NULL THEN first_claim_at
                 WHEN first_claim_at IS NULL THEN excluded.first_claim_at
                 ELSE MIN(first_claim_at, excluded.first_claim_at) END,
               archived_at = excluded.archived_at",
            params![key, done_at, first_claim, now],
        )?;

        // Per-agent rollups from exactly the rows being moved. Claims are a
        // plain event count (increments are exact); completions are keyed
        // (agent, issue_key) so re-archiving a recompleted issue can never
        // count the same agent+issue twice — mirroring agents()'s
        // COUNT(DISTINCT issue) semantics across the archive boundary.
        let mut per_agent = tx.prepare(
            "SELECT author,
                    SUM(CASE WHEN kind='event' AND (body LIKE 'claimed (%'
                         OR body LIKE 'claim taken over from%') THEN 1 ELSE 0 END),
                    MAX(CASE WHEN kind='event' AND ((body LIKE '%→ done' OR body LIKE '%→ done (forced by %') AND body NOT LIKE '%done → done%') THEN 1 ELSE 0 END),
                    MAX(at)
             FROM activity WHERE doc_id = ?1 GROUP BY author",
        )?;
        let rollups: Vec<(String, i64, i64, String)> = per_agent
            .query_map([doc_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
            })?
            .collect::<std::result::Result<_, _>>()?;
        drop(per_agent);
        for (author, claims, did_complete, last_at) in rollups {
            tx.execute(
                "INSERT INTO agent_rollup(agent, claims, last_activity)
                 VALUES (?1, ?2, ?3)
                 ON CONFLICT(agent) DO UPDATE SET
                   claims = claims + excluded.claims,
                   last_activity = MAX(COALESCE(last_activity, ''), excluded.last_activity)",
                params![author, claims, last_at],
            )?;
            if did_complete > 0 {
                tx.execute(
                    "INSERT OR IGNORE INTO agent_completions(agent, issue_key) VALUES (?1, ?2)",
                    params![author, key],
                )?;
            }
        }

        // Replace the moved rows with one marker. Its seq continues past the
        // archived range so a reopened issue's future activity can never
        // collide with archived seqs (the archive is keyed by (issue_key, seq)).
        let moved: i64 = tx.query_row(
            "SELECT COUNT(*) FROM activity WHERE doc_id = ?1",
            [doc_id],
            |r| r.get(0),
        )?;
        tx.execute("DELETE FROM activity WHERE doc_id = ?1", [doc_id])?;
        tx.execute(
            "INSERT INTO activity(doc_id, seq, at, author, kind, body)
             VALUES (?1, ?2, ?3, ?4, 'event', ?5)",
            params![
                doc_id,
                max_seq + 1,
                now,
                agent,
                format!("activity archived ({moved} entries)")
            ],
        )?;
        issues_archived += 1;
        rows_archived += moved;
    }
    tx.commit()?;

    Ok(ArchiveReport {
        issues_archived,
        rows_archived,
    })
}

/// Find every cycle in the `blocks` graph via DFS, reporting each distinct ring
/// once (canonicalized by its lexicographically smallest rotation). `add_block`
/// already refuses to introduce cycles, so this is a safety net for edges that
/// entered via import or a raw DB edit.
fn find_dependency_cycles(conn: &Connection) -> Result<Vec<DependencyCycle>> {
    // adjacency: blocker -> [blocked...]
    let mut stmt = conn.prepare("SELECT blocker, blocked FROM blocks")?;
    let edges: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<std::result::Result<_, _>>()?;
    let mut adj: std::collections::BTreeMap<String, Vec<String>> =
        std::collections::BTreeMap::new();
    for (b, d) in edges {
        adj.entry(b).or_default().push(d);
    }

    let mut found: std::collections::HashSet<Vec<String>> = std::collections::HashSet::new();
    let mut out = Vec::new();
    // Iterative 3-color DFS: `black` = fully-explored nodes (their whole subtree
    // has been walked and any cycle through them already recorded), `on_path` =
    // the gray stack. A node is expanded at most once, so this is O(V+E) — the
    // earlier version had no `black` set and re-walked shared subtrees, going
    // exponential on acyclic diamond graphs and hanging `doctor`.
    let mut black: std::collections::HashSet<String> = std::collections::HashSet::new();
    let nodes: Vec<String> = adj.keys().cloned().collect();
    for start in nodes {
        if black.contains(&start) {
            continue;
        }
        let mut path: Vec<String> = Vec::new();
        let mut on_path: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut stack: Vec<(String, usize)> = vec![(start.clone(), 0)];
        while let Some((node, idx)) = stack.last().cloned() {
            if idx == 0 {
                if on_path.contains(&node) {
                    // Back-edge to a node on the current path → the ring is path[pos..].
                    let pos = path.iter().position(|n| n == &node).unwrap();
                    if let Some(canon) = canonical_cycle(&path[pos..]) {
                        if found.insert(canon.clone()) {
                            out.push(DependencyCycle { cycle: canon });
                        }
                    }
                    stack.pop();
                    continue;
                }
                if black.contains(&node) {
                    // Subtree already explored (and any cycle through it found).
                    stack.pop();
                    continue;
                }
                path.push(node.clone());
                on_path.insert(node.clone());
            }
            let neighbors = adj.get(&node).cloned().unwrap_or_default();
            if idx < neighbors.len() {
                stack.last_mut().unwrap().1 += 1;
                stack.push((neighbors[idx].clone(), 0));
            } else {
                // All edges out of `node` walked — mark it fully explored.
                path.pop();
                on_path.remove(&node);
                black.insert(node);
                stack.pop();
            }
        }
    }
    Ok(out)
}

/// Canonicalize a cycle to its lexicographically-smallest rotation so the same
/// ring discovered from different start nodes dedupes to one entry.
fn canonical_cycle(ring: &[String]) -> Option<Vec<String>> {
    if ring.is_empty() {
        return None;
    }
    let n = ring.len();
    let start = (0..n).min_by(|&a, &b| ring[a].cmp(&ring[b])).unwrap_or(0);
    let mut rot = Vec::with_capacity(n);
    for k in 0..n {
        rot.push(ring[(start + k) % n].clone());
    }
    Some(rot)
}

// ---------- session-start brief (AMT-29) ----------

/// Default `--since` window for [`brief`]: three days back covers a weekend
/// gap without burying the reader in a fortnight of log.
pub const BRIEF_DEFAULT_SINCE: &str = "72h";
/// Max activity entries a brief carries (the tail is re-readable via `events`).
pub const BRIEF_ACTIVITY_LIMIT: i64 = 25;
/// Max rows the `my_work` / `in_flight` sections carry before truncating (and
/// saying so in `dropped`).
pub const BRIEF_ISSUE_LIMIT: i64 = 50;
/// Max decisions a brief carries (newest first).
pub const BRIEF_DECISION_LIMIT: i64 = 20;
/// Max top-of-backlog rows a brief carries.
pub const BRIEF_BACKLOG_LIMIT: i64 = 5;
/// Tag marking a session-handoff note (the narrative half of continuity).
pub const HANDOFF_TAG: &str = "handoff";

/// Seconds in a simple duration spec (`90s`, `30m`, `24h`, `7d`, `2w`), or
/// `None` when `spec` isn't one.
fn duration_secs(spec: &str) -> Option<i64> {
    let mut chars = spec.chars();
    let unit = chars.next_back()?;
    let n: i64 = chars.as_str().parse().ok()?;
    if n < 0 {
        return None;
    }
    let mult = match unit {
        's' => 1,
        'm' => 60,
        'h' => 3600,
        'd' => 86_400,
        'w' => 604_800,
        _ => return None,
    };
    n.checked_mul(mult)
}

/// Resolve a `--since` spec — an ISO-8601 instant/date or a simple duration
/// like `24h` / `7d` — into an ISO-8601 UTC instant in `db::now`'s format, so
/// it compares lexicographically against stored timestamps.
pub fn resolve_since(conn: &Connection, spec: &str) -> Result<String> {
    let spec = spec.trim();
    let invalid = || {
        msg(format!(
            "invalid since '{spec}' (expected an ISO-8601 instant or a duration like 24h / 7d)"
        ))
    };
    if spec.is_empty() {
        return Err(invalid());
    }
    if let Some(secs) = duration_secs(spec) {
        // Own query rather than `iso_plus_secs`: a duration far enough out of
        // range makes SQLite return NULL, and this branch must answer that with
        // the same "invalid since" message, not a column-type error.
        let now = db::now(conn)?;
        let modifier = format!("-{secs} seconds");
        return conn
            .query_row(
                "SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1, ?2)",
                params![now, modifier],
                |r| r.get::<_, Option<String>>(0),
            )?
            .ok_or_else(invalid);
    }
    // A bare number is a missing unit, not a Julian day — SQLite would happily
    // read `72` as one and hand back a date in 4713 BC.
    if spec.parse::<f64>().is_ok() {
        return Err(invalid());
    }
    // SQLite also reads bare times ("12:30") as anchored to 2000-01-01 — a
    // silent 26-year window. Every real instant or date carries a date
    // separator, so require one before handing the spec to strftime.
    if !spec.contains('-') {
        return Err(invalid());
    }
    conn.query_row("SELECT strftime('%Y-%m-%dT%H:%M:%fZ', ?1)", [spec], |r| {
        r.get::<_, Option<String>>(0)
    })?
    .ok_or_else(invalid)
}

/// Workspace-wide activity at/after `since`, most recent first, capped.
/// The windowed sibling of [`events`], sharing its column list and row mapper.
fn recent_activity(conn: &Connection, since: &str, limit: i64) -> Result<Vec<EventRow>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT {EVENT_COLS} FROM activity a JOIN documents d ON d.doc_id = a.doc_id
         WHERE a.at >= ?1 ORDER BY a.rowid DESC LIMIT ?2"
    ))?;
    let rows = stmt.query_map(params![since, limit], event_from_row)?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// Decisions recorded at/after `since`, newest first, capped — the windowed
/// sibling of [`list_decisions`], which reads the whole table. Superseded
/// decisions are excluded, matching `list_decisions`' default.
fn recent_decisions(conn: &Connection, since: &str, limit: i64) -> Result<Vec<Decision>> {
    let sql = format!(
        "SELECT {DECISION_COLS} FROM documents d JOIN decisions dc ON dc.doc_id = d.doc_id
         WHERE dc.status != 'superseded' AND d.created_at >= ?1
         ORDER BY dc.decision_num DESC LIMIT ?2"
    );
    let mut stmt = conn.prepare(&sql)?;
    let rows = stmt.query_map(params![since, limit], decision_from_row)?;
    Ok(rows.collect::<std::result::Result<_, _>>()?)
}

/// The most recent note tagged [`HANDOFF_TAG`], with its full body. Handoffs
/// are append-only history, so "most recent" is by creation, not by edit.
///
/// Only explicit label tags (`--tag handoff` at creation) count: an ordinary
/// note whose *body* merely mentions `#handoff` also lands in the tags table
/// (src = 'body'), and without this filter the newest such mention would
/// displace the real handoff at every future session start.
fn latest_handoff(conn: &Connection) -> Result<Option<Doc>> {
    let id: Option<String> = conn
        .query_row(
            "SELECT d.id FROM documents d JOIN tags t ON t.doc_id = d.doc_id
             WHERE d.type = 'note' AND t.tag = ?1 AND t.src = 'label'
             ORDER BY d.created_at DESC, d.doc_id DESC LIMIT 1",
            [HANDOFF_TAG],
            |r| r.get(0),
        )
        .optional()?;
    id.map(|id| get_doc(conn, &id)).transpose()
}

/// Truncate `rows` to `limit` and name the cut in `dropped`. A section silently
/// cut to N rows reads as "that's all there is" — the exact lie a brief exists
/// to prevent. The message doesn't claim a total: sections are over-fetched by
/// one to *detect* truncation, so how many rows exist beyond the cap is
/// deliberately unknown rather than guessed at.
fn cap_rows<T>(rows: &mut Vec<T>, limit: i64, section: &str, dropped: &mut Vec<String>) {
    let limit = limit.max(0) as usize;
    if rows.len() > limit {
        rows.truncate(limit);
        dropped.push(format!("{section} (capped at {limit}; more rows exist)"));
    }
}

/// Serialized size of a `Brief` in bytes — the metric `--budget` targets.
/// Measured on the pretty-printed form, because that is what both delivery
/// surfaces actually emit (`print_json` and MCP's `text_result`); measuring
/// compact JSON would let a "fitting" brief blow the budget by ~2x on the wire.
fn brief_size(b: &Brief) -> usize {
    serde_json::to_string_pretty(b)
        .map(|s| s.len())
        .unwrap_or(0)
}

/// One-bundle workspace orientation for a session start: what `agent` holds,
/// what everyone else holds, what happened since `since`, the decisions behind
/// it, the latest handoff note, and the top of the claim queue.
///
/// Strictly read-only — no lease is taken, no activity written — so injecting
/// it at every session start costs the board nothing.
///
/// `since` accepts an ISO-8601 instant or a duration (`24h`, `7d`); it defaults
/// to [`BRIEF_DEFAULT_SINCE`]. `budget` (bytes of the JSON actually delivered)
/// is a target, not a guarantee: it drops
/// whole low-value sections until the brief fits, but stops when only the
/// untrimmable core is left, so a budget below that floor is still exceeded.
/// The drop order is:
/// (1) top-of-backlog, (2) the activity tail (oldest first), (3) decisions,
/// (4) in-flight rows — never `my_work` and never the handoff note, the two
/// things a returning agent cannot reconstruct. Each cut is named in `dropped`.
pub fn brief(
    conn: &Connection,
    agent: &str,
    since: Option<&str>,
    budget: Option<i64>,
) -> Result<Brief> {
    let since = resolve_since(conn, since.unwrap_or(BRIEF_DEFAULT_SINCE))?;

    let mut dropped: Vec<String> = Vec::new();

    // ALL of the agent's claims (the set is also the dedup filter for the
    // backlog preview below, so it must not be pre-capped), then cap the
    // section that ships. One query, one predicate — a second hand-written
    // "issues this agent holds" query would eventually disagree with this one.
    let mut my_work = list_issues(
        conn,
        &IssueFilter {
            claimed_by: Some(agent.to_string()),
            limit: i64::MAX,
            ..Default::default()
        },
    )?;
    let mine: std::collections::HashSet<String> = my_work.iter().map(|i| i.id.clone()).collect();
    cap_rows(&mut my_work, BRIEF_ISSUE_LIMIT, "my_work", &mut dropped);

    // Everything in flight EXCEPT this agent's own rows — those are already in
    // `my_work` with their lease, and a brief that lists them twice reads as if
    // two agents were on the same issue. Excluded in SQL, so the reader's own
    // claim count can never eat into how much of the fleet's work they see.
    // Fetch one past the cap so truncation is detectable rather than assumed.
    let mut in_flight = list_issues(
        conn,
        &IssueFilter {
            status: vec!["in_progress".into(), "in_review".into()],
            not_claimed_by: Some(agent.to_string()),
            limit: BRIEF_ISSUE_LIMIT + 1,
            ..Default::default()
        },
    )?;
    cap_rows(&mut in_flight, BRIEF_ISSUE_LIMIT, "in_flight", &mut dropped);

    let mut activity = recent_activity(conn, &since, BRIEF_ACTIVITY_LIMIT + 1)?;
    cap_rows(
        &mut activity,
        BRIEF_ACTIVITY_LIMIT,
        "activity",
        &mut dropped,
    );

    let mut decisions = recent_decisions(conn, &since, BRIEF_DECISION_LIMIT + 1)?;
    cap_rows(
        &mut decisions,
        BRIEF_DECISION_LIMIT,
        "decisions",
        &mut dropped,
    );

    let handoff = latest_handoff(conn)?;
    // An issue whose lease died is claimable again, so an agent whose OWN lease
    // expired would otherwise read its issue under both "my work" and "next
    // up". Drop those; a *stale* row held by someone else deliberately stays —
    // "bob's lease is dead, this is yours to take" is the whole point of the
    // section. Over-fetch by one past the cap (plus the rows the self-filter
    // can remove) so a truncated preview is recorded, not silently assumed.
    let mut backlog: Vec<Issue> = peek_claimable(
        conn,
        agent,
        DEFAULT_COOLDOWN_SECS,
        &ClaimFilter::any(),
        BRIEF_BACKLOG_LIMIT + 1 + mine.len() as i64,
    )?
    .into_iter()
    .filter(|i| !mine.contains(&i.id))
    .collect();
    cap_rows(&mut backlog, BRIEF_BACKLOG_LIMIT, "backlog", &mut dropped);

    let mut brief = Brief {
        agent: agent.to_string(),
        since,
        my_work,
        in_flight,
        activity,
        decisions,
        handoff,
        backlog,
        budget,
        dropped,
    };
    if let Some(cap) = budget {
        trim_brief_to_budget(&mut brief, cap);
    }
    Ok(brief)
}

/// Drop whole low-value sections until the brief serializes under `cap` bytes,
/// recording each cut in `dropped`. Order: top-of-backlog (re-derivable with
/// `claim --peek`), the activity tail, decisions, then in-flight rows. `my_work`
/// and the handoff note are never touched.
fn trim_brief_to_budget(b: &mut Brief, cap: i64) {
    let cap = cap.max(0) as usize;

    while brief_size(b) > cap {
        let Some(i) = b.backlog.pop() else { break };
        b.dropped.push(format!("backlog {}", i.id));
    }

    // Activity is most-recent-first, so popping the tail sheds the oldest.
    {
        let before = b.activity.len();
        while brief_size(b) > cap && b.activity.pop().is_some() {}
        let cut = before - b.activity.len();
        if cut > 0 {
            b.dropped
                .push(format!("activity ({cut} of {before} entries)"));
        }
    }

    while brief_size(b) > cap {
        let Some(d) = b.decisions.pop() else { break };
        b.dropped.push(format!("decision {}", d.id));
    }

    // Lowest-priority in-flight rows first (the list is priority-ordered).
    while brief_size(b) > cap {
        let Some(i) = b.in_flight.pop() else { break };
        b.dropped.push(format!("in_flight {}", i.id));
    }
}
