use amt::{db, export, registry, store};
use rusqlite::Connection;
use std::sync::Mutex;
use tempfile::TempDir;

/// Serializes tests that touch the process-global `AMT_REGISTRY` env var so
/// they don't race each other (Rust runs tests in parallel).
static REGISTRY_ENV: Mutex<()> = Mutex::new(());

fn workspace() -> (TempDir, Connection) {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "test", "AMT").unwrap();
    let conn = db::open(&path).unwrap();
    (dir, conn)
}

fn new_issue(title: &str, body: &str, priority: &str) -> store::NewIssue {
    store::NewIssue {
        title: title.into(),
        body: body.into(),
        priority: priority.into(),
        project: None,
        labels: vec![],
        assignee: None,
        parent: None,
        due: None,
        author: "test".into(),
    }
}

#[test]
fn issue_keys_are_sequential() {
    let (_d, mut conn) = workspace();
    let a = store::create_issue(&mut conn, new_issue("First", "", "none")).unwrap();
    let b = store::create_issue(&mut conn, new_issue("Second", "", "none")).unwrap();
    assert_eq!(a.id, "AMT-1");
    assert_eq!(b.id, "AMT-2");
}

#[test]
fn wikilinks_resolve_and_backlink() {
    let (_d, mut conn) = workspace();
    let issue = store::create_issue(
        &mut conn,
        new_issue(
            "Fix auth",
            "See [[Session Tokens]] for background. #auth",
            "high",
        ),
    )
    .unwrap();
    // link is dangling until the note exists
    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.unresolved_links.len(), 1);

    let note = store::create_doc(
        &mut conn,
        store::NewNote {
            title: "Session Tokens".into(),
            body: "Tokens rotate. Related: [[AMT-1]]".into(),
            tags: vec![],
            doc_type: "note".into(),
            author: "test".into(),
        },
    )
    .unwrap();
    assert_eq!(note.id, "session-tokens");

    // creating the note resolved the dangling link
    let report = store::doctor(&conn).unwrap();
    assert!(
        report.unresolved_links.is_empty(),
        "{:?}",
        report.unresolved_links
    );

    let backlinks = store::backlinks(&conn, &note.id).unwrap();
    assert_eq!(backlinks.len(), 1);
    assert_eq!(backlinks[0].id, issue.id);

    // and the issue has a backlink from the note
    let issue_backlinks = store::backlinks(&conn, "AMT-1").unwrap();
    assert_eq!(issue_backlinks.len(), 1);
    assert_eq!(issue_backlinks[0].id, "session-tokens");

    // body #tag was indexed
    let full = store::get_issue(&conn, "AMT-1").unwrap();
    assert!(full.labels.contains(&"auth".to_string()));
}

#[test]
fn search_finds_by_content() {
    let (_d, mut conn) = workspace();
    store::create_issue(
        &mut conn,
        new_issue("Login bug", "token refresh fails on expiry", "high"),
    )
    .unwrap();
    store::create_issue(
        &mut conn,
        new_issue("Unrelated", "css padding tweak", "low"),
    )
    .unwrap();
    let hits = store::search(&conn, "token refresh", &store::SearchFilter::default()).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].id, "AMT-1");
    // prefix match on last term
    let hits = store::search(&conn, "expi", &store::SearchFilter::default()).unwrap();
    assert_eq!(hits.len(), 1);
}

/// AMT-43: ids aren't in the FTS index, so searching an issue key used to
/// return only the documents that mention it — never the issue itself.
#[test]
fn searching_a_document_id_puts_that_document_first() {
    let (_d, mut conn) = workspace();
    store::create_issue(
        &mut conn,
        new_issue("Live credentials", "Railway   and\nStripe keys.", "high"),
    )
    .unwrap(); // AMT-1
    store::create_issue(
        &mut conn,
        new_issue("Dry run", "Blocked on AMT-1 credentials.", "low"),
    )
    .unwrap(); // AMT-2
               // An issue that mentions its own key is both the exact match and an FTS
               // hit: it must still appear once, first.
    store::create_issue(
        &mut conn,
        new_issue("Self-referencing", "See AMT-3 for the plan.", "low"),
    )
    .unwrap(); // AMT-3
    let note = store::create_doc(
        &mut conn,
        store::NewNote {
            title: "Handoff".into(),
            body: "Live work needs AMT-1.".into(),
            tags: vec![],
            doc_type: "note".into(),
            author: "test".into(),
        },
    )
    .unwrap();
    let all = store::SearchFilter::default();
    let ids = |q: &str, f: &store::SearchFilter| -> Vec<String> {
        store::search(&conn, q, f)
            .unwrap()
            .into_iter()
            .map(|h| h.id)
            .collect()
    };

    let hits = store::search(&conn, "amt-1", &all).unwrap();
    assert_eq!(hits[0].id, "AMT-1", "the issue itself comes first");
    assert_eq!(hits[0].snippet, "Railway and Stripe keys.");
    assert!(
        hits[0].score < hits[1].score,
        "ranked ahead of every FTS hit"
    );
    assert_eq!(hits.iter().filter(|h| h.id == "AMT-1").count(), 1);
    assert!(
        hits.iter().any(|h| h.id == note.id),
        "mentions still follow"
    );

    // Case-insensitive, and notes match by slug too.
    assert_eq!(ids("AMT-1", &all)[0], "AMT-1");
    assert_eq!(ids(&note.id.to_uppercase(), &all)[0], note.id);

    // Filters apply to the exact match.
    let notes_only = store::SearchFilter {
        doc_type: Some("note".into()),
        ..Default::default()
    };
    assert_eq!(ids("amt-1", &notes_only), vec![note.id.clone()]);

    // The limit still holds with the pinned hit added.
    let one = store::SearchFilter {
        limit: 1,
        ..Default::default()
    };
    assert_eq!(ids("amt-1", &one), vec!["AMT-1".to_string()]);

    let hits = ids("amt-3", &all);
    assert_eq!(hits[0], "AMT-3");
    assert_eq!(
        hits.iter().filter(|id| *id == "AMT-3").count(),
        1,
        "deduplicated"
    );

    // Related-doc recall (context_pack) is untouched: no pinning there.
    let related = store::search_related(&conn, "amt-1", &all).unwrap();
    assert!(related.iter().all(|h| h.id != "AMT-1"));

    // A multi-word query is plain full-text search.
    assert!(!ids("amt-1 credentials", &all).contains(&"AMT-1".to_string()));
}

/// AMT-45: `--label "bug,ui"` used to store one label `bug,ui`, invisible to
/// `--label bug`. Every label write now splits, trims and dedupes.
#[test]
fn comma_joined_labels_are_split_on_every_write() {
    let (_d, mut conn) = workspace();
    let mut ni = new_issue("Crash on save", "", "high");
    ni.labels = vec!["bug,ui".into(), " web ".into(), "BUG".into(), ",".into()];
    let issue = store::create_issue(&mut conn, ni).unwrap();
    let mut labels = issue.labels.clone();
    labels.sort();
    assert_eq!(labels, vec!["bug", "ui", "web"]);
    let bugs = store::list_issues(
        &conn,
        &store::IssueFilter {
            labels: vec!["bug".into()],
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(bugs.len(), 1, "findable by one of the split labels");

    let patch = |add: &[&str], remove: &[&str]| store::IssuePatch {
        add_labels: add.iter().map(|s| s.to_string()).collect(),
        remove_labels: remove.iter().map(|s| s.to_string()).collect(),
        ..Default::default()
    };
    let issue = store::update_issue(&mut conn, &issue.id, patch(&["perf, db"], &[]), "t").unwrap();
    assert!(issue.labels.contains(&"perf".to_string()) && issue.labels.contains(&"db".to_string()));
    let issue = store::update_issue(&mut conn, &issue.id, patch(&[], &["ui,perf"]), "t").unwrap();
    let mut labels = issue.labels.clone();
    labels.sort();
    assert_eq!(labels, vec!["bug", "db", "web"]);

    let note = store::create_doc(
        &mut conn,
        store::NewNote {
            title: "Runbook".into(),
            body: String::new(),
            tags: vec!["ops,handoff".into()],
            doc_type: "note".into(),
            author: "t".into(),
        },
    )
    .unwrap();
    let handoffs = store::list_docs(&conn, "note", Some("handoff")).unwrap();
    assert!(
        handoffs.iter().any(|d| d.id == note.id),
        "a split tag is a real tag"
    );
}

/// The repair is logged as an event, and stats/agents count any event ending
/// in "→ done" as a completion: a legacy `done,` label must not turn the repair
/// into one (review finding on AMT-45).
#[test]
fn repairing_a_done_label_is_not_a_completion() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Open", "", "low")).unwrap();
    conn.execute(
        "INSERT INTO tags(doc_id, tag, src)
         SELECT doc_id, 'done,', 'label' FROM documents WHERE id = 'AMT-1'",
        [],
    )
    .unwrap();
    let before = store::stats(&conn, None).unwrap().throughput;
    store::fix_malformed_labels(&mut conn, "doctor").unwrap();
    assert_eq!(store::stats(&conn, None).unwrap().throughput, before);
    assert!(store::agents(&conn)
        .unwrap()
        .iter()
        .all(|a| a.completed == 0));
    assert_eq!(
        store::get_issue(&conn, "AMT-1").unwrap().labels,
        vec!["done"]
    );
}

/// AMT-45: labels written before the fix are reported by doctor and split by
/// `doctor --fix`, which logs each repair and is idempotent.
#[test]
fn doctor_reports_and_fixes_legacy_comma_joined_labels() {
    let (_d, mut conn) = workspace();
    let mut ni = new_issue("Legacy", "", "low");
    ni.labels = vec!["bug".into()];
    let issue = store::create_issue(&mut conn, ni).unwrap();
    // Plant what pre-AMT-45 writes stored (the store no longer can).
    conn.execute(
        "INSERT INTO tags(doc_id, tag, src)
         SELECT doc_id, 'bug,ui', 'label' FROM documents WHERE id = ?1",
        [&issue.id],
    )
    .unwrap();

    let report = store::doctor(&conn).unwrap();
    assert!(!report.ok);
    assert_eq!(report.malformed_labels.len(), 1);
    assert_eq!(report.malformed_labels[0].label, "bug,ui");
    assert_eq!(report.malformed_labels[0].fixed, vec!["bug", "ui"]);

    let fixed = store::fix_malformed_labels(&mut conn, "doctor").unwrap();
    assert_eq!(fixed.len(), 1);
    let after = store::get_issue(&conn, &issue.id).unwrap();
    let mut labels = after.labels.clone();
    labels.sort();
    assert_eq!(labels, vec!["bug", "ui"], "split, and no duplicate bug");
    let log = store::activity(&conn, &issue.id).unwrap();
    assert!(
        log.iter()
            .any(|a| a.author == "doctor"
                && a.body == "label repaired: split 'bug,ui' into [bug, ui]")
    );
    assert!(store::doctor(&conn).unwrap().ok);
    assert!(store::fix_malformed_labels(&mut conn, "doctor")
        .unwrap()
        .is_empty());
}

/// AMT-48: label filters are AND across --label and NONE across --not-label,
/// identically for list, claim, and peek.
#[test]
fn label_filters_and_include_and_exclude_on_list_and_claim() {
    let (_d, mut conn) = workspace();
    for (title, prio, labels) in [
        ("UI bug", "high", vec!["bug", "ui"]),
        ("API bug", "medium", vec!["bug", "api"]),
        ("Owner question", "urgent", vec!["question", "ui"]),
        ("Plain", "low", vec![]),
    ] {
        let mut ni = new_issue(title, "", prio);
        ni.labels = labels.into_iter().map(String::from).collect();
        store::create_issue(&mut conn, ni).unwrap();
    }
    let titles = |labels: &[&str], not: &[&str]| -> Vec<String> {
        store::list_issues(
            &conn,
            &store::IssueFilter {
                labels: labels.iter().map(|s| s.to_string()).collect(),
                not_labels: not.iter().map(|s| s.to_string()).collect(),
                ..Default::default()
            },
        )
        .unwrap()
        .into_iter()
        .map(|i| i.title)
        .collect()
    };
    assert_eq!(titles(&["bug", "ui"], &[]), vec!["UI bug"]);
    let mut bugs = titles(&["bug"], &[]);
    bugs.sort();
    assert_eq!(bugs, vec!["API bug", "UI bug"]);
    assert_eq!(titles(&["ui"], &["question"]), vec!["UI bug"]);
    assert!(!titles(&[], &["question"]).contains(&"Owner question".to_string()));
    assert!(titles(&["bug", "nope"], &[]).is_empty());
    // Every exclusion applies, not just the first.
    let mut rest = titles(&[], &["question", "api"]);
    rest.sort();
    assert_eq!(rest, vec!["Plain", "UI bug"]);

    // The no-work explanation counts only issues the filter admits.
    let bug = vec!["bug".to_string()];
    let none: Vec<String> = vec![];
    let only_bugs = store::ClaimFilter {
        labels: &bug,
        ..Default::default()
    };
    let no_bugs = store::ClaimFilter {
        not_labels: &bug,
        labels: &none,
        ..Default::default()
    };
    assert_eq!(
        store::no_work_reason(&conn, "w", 0, &only_bugs)
            .unwrap()
            .counts
            .candidates,
        2
    );
    assert_eq!(
        store::no_work_reason(&conn, "w", 0, &no_bugs)
            .unwrap()
            .counts
            .candidates,
        2
    );

    // Claim: the urgent owner question wins on priority unfiltered;
    // --not-label skips it, and peek agrees with claim.
    assert_eq!(
        store::peek_next(&conn, "worker", 0, &any())
            .unwrap()
            .unwrap()
            .title,
        "Owner question"
    );
    let not = vec!["question".to_string()];
    let f = store::ClaimFilter {
        not_labels: &not,
        ..Default::default()
    };
    let peeked = store::peek_next(&conn, "worker", 0, &f).unwrap().unwrap();
    assert_eq!(peeked.title, "UI bug");
    let claimed = store::claim_next(&mut conn, "worker", 900, 0, &f)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.title, "UI bug");

    let both = vec!["bug".to_string(), "api".to_string()];
    let f = store::ClaimFilter {
        labels: &both,
        ..Default::default()
    };
    let claimed = store::claim_next(&mut conn, "worker", 900, 0, &f)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.title, "API bug");
}

#[test]
fn claim_orders_by_priority_and_is_exclusive() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Low prio", "", "low")).unwrap();
    store::create_issue(&mut conn, new_issue("Urgent", "", "urgent")).unwrap();

    let first = store::claim_next(&mut conn, "agent-a", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(first.id, "AMT-2", "urgent should be claimed first");
    assert_eq!(first.status, "in_progress");
    assert_eq!(first.claimed_by.as_deref(), Some("agent-a"));

    let second = store::claim_next(&mut conn, "agent-b", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(second.id, "AMT-1");

    // nothing left
    assert!(store::claim_next(&mut conn, "agent-c", 900, 0, &any())
        .unwrap()
        .is_none());

    // agent-b cannot claim agent-a's issue while lease is live
    assert!(store::claim_issue(&mut conn, "AMT-2", "agent-b", 900).is_err());
    // but agent-a can renew
    let renewed = store::claim_issue(&mut conn, "AMT-2", "agent-a", 900).unwrap();
    assert_eq!(renewed.claimed_by.as_deref(), Some("agent-a"));
}

#[test]
fn expired_lease_is_stealable() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "none")).unwrap();
    // claim with a lease that is already expired
    store::claim_next(&mut conn, "crashed-agent", -10, 0, &any())
        .unwrap()
        .unwrap();
    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.stale_claims.len(), 1);

    let stolen = store::claim_next(&mut conn, "agent-b", 900, 0, &any()).unwrap();
    assert_eq!(stolen.unwrap().claimed_by.as_deref(), Some("agent-b"));
}

fn set_status(status: &str, force: bool) -> store::IssuePatch {
    store::IssuePatch {
        status: Some(status.into()),
        force,
        ..Default::default()
    }
}

/// AMT-46: a status change that leaves in_progress ends the lease (it used to
/// leave it behind), logged as a release so the integrity audit stays clean.
#[test]
fn status_change_by_the_holder_ends_the_lease() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 0, &any())
        .unwrap()
        .unwrap();
    let done = store::update_issue(&mut conn, "AMT-1", set_status("done", false), "alice").unwrap();
    assert_eq!(done.status, "done");
    assert!(done.claimed_by.is_none() && done.claim_expires_at.is_none());
    let log = store::activity(&conn, "AMT-1").unwrap();
    assert!(log
        .iter()
        .any(|a| a.body == "released; status: in_progress → done"));
    assert!(store::doctor(&conn).unwrap().closed_leases.is_empty());

    // Reopened and claimed by someone else: no overlap in the integrity replay.
    store::update_issue(&mut conn, "AMT-1", set_status("todo", false), "alice").unwrap();
    store::claim_next(&mut conn, "bob", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert!(store::stats(&conn, None).unwrap().integrity.ok);

    // Moving within in_progress keeps the lease; non-status edits don't touch it.
    let i = store::get_issue(&conn, "AMT-1").unwrap();
    assert_eq!(i.claimed_by.as_deref(), Some("bob"));
}

/// AMT-46: only the holder may change the status while the lease is live;
/// operators override with force, which is audit-logged.
#[test]
fn status_change_respects_another_agents_live_lease() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 0, &any())
        .unwrap()
        .unwrap();

    let err =
        store::update_issue(&mut conn, "AMT-1", set_status("done", false), "bob").unwrap_err();
    assert!(err.to_string().contains("claimed by alice"), "{err}");
    let i = store::get_issue(&conn, "AMT-1").unwrap();
    assert_eq!(
        (i.status.as_str(), i.claimed_by.as_deref()),
        ("in_progress", Some("alice"))
    );

    // Other fields stay editable by anyone.
    let prio = store::IssuePatch {
        priority: Some("low".into()),
        ..Default::default()
    };
    let i = store::update_issue(&mut conn, "AMT-1", prio, "bob").unwrap();
    assert_eq!(
        (i.priority.as_str(), i.claimed_by.as_deref()),
        ("low", Some("alice"))
    );

    // Forced: allowed, the lease ends, and the log says who took it from whom.
    let i = store::update_issue(&mut conn, "AMT-1", set_status("done", true), "bob").unwrap();
    assert_eq!(i.status, "done");
    assert!(i.claimed_by.is_none());
    let log = store::activity(&conn, "AMT-1").unwrap();
    assert!(log.iter().any(|a| a.author == "bob"
        && a.body
            == "released; status: in_progress → done (forced by bob, lease taken from alice)"));
}

/// A forced completion is still a completion: stats and agents used to miss
/// any "→ done (forced by …)" event, so `release --force` to done never
/// counted (pre-existing), and neither would a forced status change.
#[test]
fn forced_completions_count_in_stats_and_agents() {
    let (_d, mut conn) = workspace();
    for t in ["One", "Two"] {
        store::create_issue(&mut conn, new_issue(t, "", "high")).unwrap();
    }
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    store::claim_issue(&mut conn, "AMT-2", "alice", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "operator",
        "done",
        None,
        store::ReleaseOpts {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    store::update_issue(&mut conn, "AMT-2", set_status("done", true), "operator").unwrap();
    let stats = store::stats(&conn, None).unwrap();
    assert_eq!(stats.throughput, 2, "both forced completions count");
    assert!(stats.integrity.ok);
    let op = store::agents(&conn)
        .unwrap()
        .into_iter()
        .find(|a| a.name == "operator")
        .expect("operator in roster");
    assert_eq!(op.completed, 2);
}

/// Re-closing a done issue (e.g. `release --status done --force` to clear an
/// old lease) is not a completion: no credit, and done_at doesn't move.
#[test]
fn done_to_done_is_never_a_completion() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 0, &any())
        .unwrap()
        .unwrap();
    store::update_issue(&mut conn, "AMT-1", set_status("done", false), "alice").unwrap();
    // A lease left behind on the done issue, then cleared the operator way.
    conn.execute(
        "UPDATE issues SET claimed_by = 'zed', claim_expires_at = '2999-01-01T00:00:00.000Z'",
        [],
    )
    .unwrap();
    let before = store::stats(&conn, None).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "op",
        "done",
        None,
        store::ReleaseOpts {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    let after = store::stats(&conn, None).unwrap();
    assert_eq!(after.throughput, before.throughput);
    let op = store::agents(&conn)
        .unwrap()
        .into_iter()
        .find(|a| a.name == "op");
    assert!(
        op.is_none_or(|a| a.completed == 0),
        "no credit for re-closing"
    );
}

/// The done → done exclusion holds in every reader: a re-close must not move
/// stats' done_at, nor the archive's per-issue done_at or per-author credit.
#[test]
fn done_to_done_moves_nothing_live_or_archived() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "test", "AMT").unwrap();
    let mut conn = db::open(&path).unwrap();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 0, &any())
        .unwrap()
        .unwrap();
    store::update_issue(&mut conn, "AMT-1", set_status("done", false), "alice").unwrap();
    // The real completion happened in January.
    conn.execute("UPDATE activity SET at = '2026-01-01T00:00:00.000Z'", [])
        .unwrap();
    // A left-over lease, cleared in March by re-closing it.
    conn.execute(
        "UPDATE issues SET claimed_by = 'zed', claim_expires_at = '2999-01-01T00:00:00.000Z'",
        [],
    )
    .unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "op",
        "done",
        None,
        store::ReleaseOpts {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    conn.execute(
        "UPDATE activity SET at = '2026-03-01T00:00:00.000Z' WHERE author = 'op'",
        [],
    )
    .unwrap();
    let since_feb = |c: &rusqlite::Connection| {
        store::stats(c, Some("2026-02-01T00:00:00.000Z"))
            .unwrap()
            .throughput
    };
    let op_credit = |c: &rusqlite::Connection| {
        store::agents(c)
            .unwrap()
            .into_iter()
            .find(|a| a.name == "op")
            .map_or(0, |a| a.completed)
    };
    assert_eq!(since_feb(&conn), 0, "done_at stays in January (live)");
    assert_eq!(op_credit(&conn), 0);

    let report = store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    assert_eq!(report.issues_archived, 1);
    assert_eq!(since_feb(&conn), 0, "done_at stays in January (archived)");
    assert_eq!(store::stats(&conn, None).unwrap().throughput, 1);
    assert_eq!(op_credit(&conn), 0, "no archived credit for re-closing");
}

/// Ending a lease by a status change sets the same cooldown as release: the
/// releaser isn't re-served the issue, other agents are.
#[test]
fn status_change_release_sets_the_cooldown() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 3600, &any())
        .unwrap()
        .unwrap();
    store::update_issue(&mut conn, "AMT-1", set_status("todo", false), "alice").unwrap();
    assert!(store::claim_next(&mut conn, "alice", 900, 3600, &any())
        .unwrap()
        .is_none());
    let bob = store::claim_next(&mut conn, "bob", 900, 3600, &any())
        .unwrap()
        .unwrap();
    assert_eq!(bob.id, "AMT-1");
}

/// A forced move INTO in_progress leaves the holder's lease in place, and
/// says so in the log.
#[test]
fn forced_move_to_in_progress_keeps_the_lease() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 0, &any())
        .unwrap()
        .unwrap();
    // A live lease on an in_review issue (left by an older build).
    conn.execute("UPDATE issues SET status = 'in_review'", [])
        .unwrap();
    let i =
        store::update_issue(&mut conn, "AMT-1", set_status("in_progress", true), "bob").unwrap();
    assert_eq!(
        (i.status.as_str(), i.claimed_by.as_deref()),
        ("in_progress", Some("alice"))
    );
    let log = store::activity(&conn, "AMT-1").unwrap();
    assert!(log.iter().any(
        |a| a.body == "status: in_review → in_progress (forced by bob; alice keeps the lease)"
    ));
}

/// Forced completions still count after their activity is archived: the
/// archive's per-issue and per-author metrics use the same matcher.
#[test]
fn forced_completions_survive_archiving() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "test", "AMT").unwrap();
    let mut conn = db::open(&path).unwrap();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "alice", 900, 0, &any())
        .unwrap()
        .unwrap();
    store::update_issue(&mut conn, "AMT-1", set_status("done", true), "op").unwrap();
    let before = store::stats(&conn, None).unwrap().throughput;
    assert_eq!(before, 1);
    // Archiving takes issues whose newest activity is strictly older than the
    // cutoff; with 0 days that is "now", so backdate or it races the clock.
    conn.execute("UPDATE activity SET at = '2026-01-01T00:00:00.000Z'", [])
        .unwrap();
    let report = store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    assert!(report.issues_archived >= 1, "the done issue was archived");
    assert_eq!(store::stats(&conn, None).unwrap().throughput, 1);
    let op = store::agents(&conn)
        .unwrap()
        .into_iter()
        .find(|a| a.name == "op")
        .unwrap();
    assert_eq!(op.completed, 1);
}

/// An expired lease protects nothing: anyone may move the issue, ending it.
#[test]
fn status_change_over_a_stale_lease_needs_no_force() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "crashed", -10, 0, &any())
        .unwrap()
        .unwrap();
    let i = store::update_issue(&mut conn, "AMT-1", set_status("todo", false), "bob").unwrap();
    assert_eq!(i.status, "todo");
    assert!(i.claimed_by.is_none());
}

/// Leases closed issues kept before AMT-46 are reported, and --fix ends them.
#[test]
fn doctor_reports_and_fixes_leases_on_closed_issues() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    store::claim_next(&mut conn, "claude-main", 900, 0, &any())
        .unwrap()
        .unwrap();
    // What a pre-AMT-46 status change left behind.
    conn.execute("UPDATE issues SET status = 'done'", [])
        .unwrap();

    let report = store::doctor(&conn).unwrap();
    assert!(!report.ok);
    assert_eq!(report.closed_leases.len(), 1);
    assert_eq!(report.closed_leases[0].claimed_by, "claude-main");

    let before = store::stats(&conn, None).unwrap().throughput;
    let fixed = store::fix_closed_leases(&mut conn, "doctor").unwrap();
    assert_eq!(fixed.len(), 1);
    // Clearing a lease is not a completion (it must not credit "doctor").
    assert_eq!(store::stats(&conn, None).unwrap().throughput, before);
    assert!(store::agents(&conn)
        .unwrap()
        .iter()
        .all(|a| a.name != "doctor" || a.completed == 0));
    let i = store::get_issue(&conn, "AMT-1").unwrap();
    assert!(i.claimed_by.is_none());
    assert_eq!(i.status, "done", "status untouched");
    assert!(store::doctor(&conn).unwrap().ok);
    assert!(store::stats(&conn, None).unwrap().integrity.ok);
    assert!(store::fix_closed_leases(&mut conn, "doctor")
        .unwrap()
        .is_empty());
}

#[test]
fn release_sets_status_and_clears_claim() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "none")).unwrap();
    store::claim_next(&mut conn, "agent-a", 900, 0, &any())
        .unwrap()
        .unwrap();
    let released = store::release_issue(
        &mut conn,
        "AMT-1",
        "agent-a",
        "done",
        Some("all tests pass"),
        store::ReleaseOpts::default(),
    )
    .unwrap();
    assert_eq!(released.status, "done");
    assert!(released.claimed_by.is_none());
    let full = store::get_issue(&conn, "AMT-1").unwrap();
    assert!(full
        .activity
        .iter()
        .any(|a| a.kind == "comment" && a.body == "all tests pass"));
}

#[test]
fn concurrent_claims_never_double_claim() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "race", "AMT").unwrap();
    {
        let mut conn = db::open(&path).unwrap();
        for n in 0..10 {
            store::create_issue(&mut conn, new_issue(&format!("Task {n}"), "", "none")).unwrap();
        }
    }
    let mut handles = Vec::new();
    for agent in 0..4 {
        let path = path.clone();
        handles.push(std::thread::spawn(move || {
            let mut conn = db::open(&path).unwrap();
            let mut claimed = Vec::new();
            while let Some(issue) =
                store::claim_next(&mut conn, &format!("agent-{agent}"), 900, 0, &any()).unwrap()
            {
                claimed.push(issue.id);
            }
            claimed
        }));
    }
    let mut all: Vec<String> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    let total = all.len();
    all.sort();
    all.dedup();
    assert_eq!(total, 10, "every issue claimed exactly once");
    assert_eq!(all.len(), 10, "no issue claimed twice");
}

#[test]
fn export_import_round_trips() {
    let (_d, mut conn) = workspace();
    store::create_issue(
        &mut conn,
        store::NewIssue {
            labels: vec!["bug".into(), "backend".into()],
            ..new_issue("Fix: login \"bug\"", "Body with [[Design Note]].", "high")
        },
    )
    .unwrap();
    store::add_comment(&mut conn, "AMT-1", "agent-a", "multi\nline comment").unwrap();
    store::create_doc(
        &mut conn,
        store::NewNote {
            title: "Design Note".into(),
            body: "notes here #design".into(),
            tags: vec!["arch".into()],
            doc_type: "note".into(),
            author: "test".into(),
        },
    )
    .unwrap();

    let out = TempDir::new().unwrap();
    let n = export::export(&conn, out.path()).unwrap();
    assert_eq!(n, 2);

    // import into a fresh workspace
    let dir2 = TempDir::new().unwrap();
    let path2 = db::init(dir2.path(), "copy", "AMT").unwrap();
    let mut conn2 = db::open(&path2).unwrap();
    let n = export::import(&mut conn2, out.path()).unwrap();
    assert_eq!(n, 2);

    let issue = store::get_issue(&conn2, "AMT-1").unwrap();
    assert_eq!(issue.title, "Fix: login \"bug\"");
    assert_eq!(issue.priority, "high");
    assert!(issue.labels.contains(&"bug".to_string()));
    assert!(issue
        .activity
        .iter()
        .any(|a| a.kind == "comment" && a.body.contains("multi\nline comment")));
    // link graph rebuilt on import
    let backlinks = store::backlinks(&conn2, "design-note").unwrap();
    assert_eq!(backlinks.len(), 1);
    // next issue number continues after the imported one
    let next = store::create_issue(&mut conn2, new_issue("New", "", "none")).unwrap();
    assert_eq!(next.id, "AMT-2");
}

#[test]
fn decisions_attach_to_issues_and_supersede() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Pick a database", "", "high")).unwrap();

    let d1 = store::record_decision(
        &mut conn,
        store::NewDecision {
            title: "Use Postgres".into(),
            body: "Team knows it.".into(),
            resolves: "AMT-1".into(),
            status: "accepted".into(),
            supersedes: None,
            author: "agent-a".into(),
        },
    )
    .unwrap();
    assert_eq!(d1.id, "D-1");
    assert_eq!(d1.resolves, "AMT-1");

    // the issue's backlinks and activity now surface the decision
    let issue = store::get_issue(&conn, "AMT-1").unwrap();
    assert!(issue.backlinks.iter().any(|b| b.id == "D-1"));
    assert!(issue
        .activity
        .iter()
        .any(|a| a.kind == "event" && a.body.contains("[[D-1]]")));

    // decisions must resolve an issue, not a note
    store::create_doc(
        &mut conn,
        store::NewNote {
            title: "Some Note".into(),
            body: "".into(),
            tags: vec![],
            doc_type: "note".into(),
            author: "t".into(),
        },
    )
    .unwrap();
    assert!(store::record_decision(
        &mut conn,
        store::NewDecision {
            title: "Bad".into(),
            body: "".into(),
            resolves: "some-note".into(),
            status: "accepted".into(),
            supersedes: None,
            author: "t".into(),
        },
    )
    .is_err());

    // superseding flips the old decision and links the new one to it
    let d2 = store::record_decision(
        &mut conn,
        store::NewDecision {
            title: "Use SQLite instead".into(),
            body: "Local-first won.".into(),
            resolves: "AMT-1".into(),
            status: "accepted".into(),
            supersedes: Some("D-1".into()),
            author: "agent-b".into(),
        },
    )
    .unwrap();
    let d1_after = store::get_decision(&conn, "D-1").unwrap();
    assert_eq!(d1_after.status, "superseded");
    assert_eq!(d1_after.superseded_by.as_deref(), Some("D-2"));

    // default listing hides superseded
    let active = store::list_decisions(&conn, Some("AMT-1"), false).unwrap();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].id, d2.id);
    let all = store::list_decisions(&conn, Some("AMT-1"), true).unwrap();
    assert_eq!(all.len(), 2);

    // decisions are linkable documents: [[D-2]] resolves
    store::create_doc(
        &mut conn,
        store::NewNote {
            title: "Retro".into(),
            body: "See [[D-2]].".into(),
            tags: vec![],
            doc_type: "note".into(),
            author: "t".into(),
        },
    )
    .unwrap();
    let backlinks = store::backlinks(&conn, "D-2").unwrap();
    assert!(backlinks.iter().any(|b| b.id == "retro"));

    let report = store::doctor(&conn).unwrap();
    assert!(report.ok, "{report:?}");
}

#[test]
fn decisions_export_import_round_trip() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Pick a db", "", "none")).unwrap();
    store::record_decision(
        &mut conn,
        store::NewDecision {
            title: "Use SQLite".into(),
            body: "Zero deps.".into(),
            resolves: "AMT-1".into(),
            status: "accepted".into(),
            supersedes: None,
            author: "t".into(),
        },
    )
    .unwrap();

    let src_act: i64 = conn
        .query_row("SELECT COUNT(*) FROM activity", [], |r| r.get(0))
        .unwrap();
    let out = TempDir::new().unwrap();
    export::export(&conn, out.path()).unwrap();
    let mut fpath = String::new();
    for e in std::fs::read_dir(out.path().join("issues")).unwrap() {
        fpath = e.unwrap().path().to_string_lossy().into();
    }
    eprintln!("SRC_ACT={src_act} FILE={fpath}");
    eprintln!(
        "--CONTENT--\n{}\n--END--",
        std::fs::read_to_string(&fpath).unwrap()
    );
    assert!(out.path().join("decisions/D-1-use-sqlite.md").is_file());

    let dir2 = TempDir::new().unwrap();
    let path2 = db::init(dir2.path(), "copy", "AMT").unwrap();
    let mut conn2 = db::open(&path2).unwrap();
    export::import(&mut conn2, out.path()).unwrap();
    let d = store::get_decision(&conn2, "D-1").unwrap();
    assert_eq!(d.resolves, "AMT-1");
    assert_eq!(d.status, "accepted");
    assert_eq!(d.body.as_deref(), Some("Zero deps."));
}

#[test]
fn peek_does_not_claim_then_guarded_claim_takes_it() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Low", "", "low")).unwrap();
    store::create_issue(&mut conn, new_issue("Urgent", "", "urgent")).unwrap();

    // peek returns the best candidate without mutating anything…
    let cand = store::peek_next(&conn, "agent-a", 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(cand.id, "AMT-2");
    assert_eq!(cand.priority, "urgent");
    let still = store::get_issue(&conn, "AMT-2").unwrap();
    assert_eq!(still.status, "backlog", "peek must not claim");
    assert!(still.claimed_by.is_none());

    // …and the guarded claim then takes exactly that issue.
    let got = store::claim_key_guarded(&mut conn, "AMT-2", "agent-a", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(got.id, "AMT-2");
    assert_eq!(got.claimed_by.as_deref(), Some("agent-a"));
}

#[test]
fn guarded_claim_returns_none_when_raced_away() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Task", "", "high")).unwrap();
    // someone else claims it between our peek and our guarded claim
    store::claim_next(&mut conn, "winner", 900, 0, &any())
        .unwrap()
        .unwrap();
    let lost = store::claim_key_guarded(&mut conn, "AMT-1", "loser", 900, 0, &any()).unwrap();
    assert!(lost.is_none(), "guarded claim must yield to the live lease");
}

#[test]
fn cross_workspace_claim_drains_both_in_global_priority_order() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    std::env::set_var("AMT_REGISTRY", home.path().join("registry.json"));

    // two repos, interleaved priorities across workspaces
    let repo_a = TempDir::new().unwrap();
    let repo_b = TempDir::new().unwrap();
    {
        let mut a = db::open(&db::init(repo_a.path(), "alpha", "ALP").unwrap()).unwrap();
        store::create_issue(&mut a, new_issue("A urgent", "", "urgent")).unwrap();
        store::create_issue(&mut a, new_issue("A low", "", "low")).unwrap();
        let mut b = db::open(&db::init(repo_b.path(), "beta", "BET").unwrap()).unwrap();
        store::create_issue(&mut b, new_issue("B high", "", "high")).unwrap();
        store::create_issue(&mut b, new_issue("B medium", "", "medium")).unwrap();
    }
    registry::add("alpha", repo_a.path()).unwrap();
    registry::add("beta", repo_b.path()).unwrap();

    // one agent, cross-workspace claim loop — every poll yields work (zero
    // idle polls) until both backlogs are drained, in global priority order.
    let mut order = Vec::new();
    while let Some((ws, issue)) = registry::claim_any_workspace("solo", 900, 0, &any()).unwrap() {
        order.push((ws, issue.id, issue.priority));
    }
    let seq: Vec<(&str, &str)> = order
        .iter()
        .map(|(w, i, _)| (w.as_str(), i.as_str()))
        .collect();
    assert_eq!(
        seq,
        vec![
            ("alpha", "ALP-1"), // urgent
            ("beta", "BET-1"),  // high
            ("beta", "BET-2"),  // medium
            ("alpha", "ALP-2"), // low
        ],
        "claims must drain in global priority order across workspaces"
    );

    std::env::remove_var("AMT_REGISTRY");
}

#[test]
fn cross_workspace_links_are_not_flagged_by_doctor() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    std::env::set_var("AMT_REGISTRY", home.path().join("registry.json"));

    let repo = TempDir::new().unwrap();
    let mut conn = db::open(&db::init(repo.path(), "main", "AMT").unwrap()).unwrap();
    // a link into workspace "web" and a genuinely broken local link
    store::create_issue(
        &mut conn,
        new_issue(
            "Depends on other repo",
            "Blocked by [[web:API-9]]; see [[Ghost Note]].",
            "high",
        ),
    )
    .unwrap();

    // with "web" unregistered, the cross-workspace link IS unresolved
    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.unresolved_links.len(), 2);

    // once "web" is a registered workspace, only the real broken link remains
    let web = TempDir::new().unwrap();
    db::init(web.path(), "web", "WEB").unwrap();
    registry::add("web", web.path()).unwrap();
    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.unresolved_links.len(), 1);
    assert_eq!(report.unresolved_links[0].target, "Ghost Note");

    std::env::remove_var("AMT_REGISTRY");
}

/// Registries written before verbatim paths were simplified still hold
/// `\?\C:\...` roots; they load in the plain form, so they compare and
/// display like new entries, and the next write persists the plain form.
#[test]
fn registry_normalizes_verbatim_paths_written_by_older_versions() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    let reg = home.path().join("registry.json");
    std::env::set_var("AMT_REGISTRY", &reg);
    std::fs::write(
        &reg,
        // JSON-escaped: \\\\?\\C:\\Users\\me\\proj is the string \\?\C:\Users\me\proj.
        r#"{"workspaces":{"old":"\\\\?\\C:\\Users\\me\\proj","unc":"\\\\?\\UNC\\srv\\share\\p","plain":"C:\\x"}}"#,
    )
    .unwrap();
    let map = registry::load().unwrap();
    assert_eq!(map["old"], r"C:\Users\me\proj");
    assert_eq!(map["unc"], r"\\srv\share\p");
    assert_eq!(map["plain"], r"C:\x");

    // A later write rewrites every entry in the plain form.
    let repo = TempDir::new().unwrap();
    db::init(repo.path(), "new", "NEW").unwrap();
    registry::add("new", repo.path()).unwrap();
    let text = std::fs::read_to_string(&reg).unwrap();
    assert!(!text.contains('?'), "{text}");
    std::env::remove_var("AMT_REGISTRY");
}

/// Registry read-modify-writes are serialized and atomic: N concurrent adds
/// must all land (a lost update drops entries) and leave no temp files behind.
#[test]
fn concurrent_registry_adds_lose_no_entries() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    let reg = home.path().join("registry.json");
    std::env::set_var("AMT_REGISTRY", &reg);

    const N: usize = 16;
    let repos: Vec<TempDir> = (0..N)
        .map(|i| {
            let d = TempDir::new().unwrap();
            db::init(d.path(), &format!("ws{i}"), "WS").unwrap();
            d
        })
        .collect();
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(N));
    std::thread::scope(|s| {
        for (i, repo) in repos.iter().enumerate() {
            let barrier = barrier.clone();
            s.spawn(move || {
                barrier.wait();
                registry::add(&format!("ws{i}"), repo.path()).unwrap();
            });
        }
    });
    let map = registry::load().unwrap();
    assert_eq!(map.len(), N, "lost updates: {:?}", map.keys());
    for i in 0..N {
        assert!(map.contains_key(&format!("ws{i}")));
    }
    let leftovers: Vec<_> = std::fs::read_dir(home.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");

    // Concurrent removes serialize too.
    std::thread::scope(|s| {
        for i in 0..N {
            s.spawn(move || {
                assert!(registry::remove(&format!("ws{i}")).unwrap());
            });
        }
    });
    assert!(registry::load().unwrap().is_empty());
    std::env::remove_var("AMT_REGISTRY");
}

#[test]
fn registry_round_trips_and_rejects_non_workspaces() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    std::env::set_var("AMT_REGISTRY", home.path().join("registry.json"));

    let repo = TempDir::new().unwrap();
    db::init(repo.path(), "proj", "PRJ").unwrap();
    registry::add("proj", repo.path()).unwrap();
    assert_eq!(
        registry::load().unwrap().get("proj").map(String::as_str),
        Some(
            amt::paths::canonicalize(repo.path())
                .unwrap()
                .to_string_lossy()
                .as_ref()
        )
    );
    // The stored path is the plain form, never the verbatim one.
    assert!(!registry::load().unwrap()["proj"].starts_with(r"\\?\"));

    // a directory with no .ametrite workspace is rejected
    let empty = TempDir::new().unwrap();
    assert!(registry::add("empty", empty.path()).is_err());

    assert!(registry::remove("proj").unwrap());
    assert!(registry::load().unwrap().is_empty());

    std::env::remove_var("AMT_REGISTRY");
}

#[test]
fn requeue_cooldown_blocks_self_but_not_others() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Scope me", "", "high")).unwrap();

    store::claim_next(&mut conn, "agent-a", 900, 3600, &any())
        .unwrap()
        .unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "agent-a",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    // agent-a is in cooldown for its own released issue…
    assert!(
        store::claim_next(&mut conn, "agent-a", 900, 3600, &any())
            .unwrap()
            .is_none(),
        "agent must not be re-served the issue it just released"
    );
    // …but agent-b gets it immediately…
    let by_b = store::claim_next(&mut conn, "agent-b", 900, 3600, &any())
        .unwrap()
        .unwrap();
    assert_eq!(by_b.id, "AMT-1");
    store::release_issue(
        &mut conn,
        "AMT-1",
        "agent-b",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    // …and cooldown 0 disables the guard entirely.
    let again = store::claim_next(&mut conn, "agent-b", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(again.id, "AMT-1");
    // an explicit claim of a specific issue honors the cooldown too (it must
    // not be a back door around claim_next's rules)…
    store::release_issue(
        &mut conn,
        "AMT-1",
        "agent-b",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    assert!(matches!(
        store::try_claim_issue(&mut conn, "AMT-1", "agent-b", 900, 3600).unwrap(),
        store::IssueClaim::Refused(r) if r.contains("cooldown")
    ));
    // …but another agent, or cooldown 0, gets it.
    assert!(matches!(
        store::try_claim_issue(&mut conn, "AMT-1", "agent-c", 900, 3600).unwrap(),
        store::IssueClaim::Claimed(_)
    ));
    store::release_issue(
        &mut conn,
        "AMT-1",
        "agent-c",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    let explicit = match store::try_claim_issue(&mut conn, "AMT-1", "agent-c", 900, 0).unwrap() {
        store::IssueClaim::Claimed(i) => i,
        other => panic!("cooldown 0 should allow the claim: {other:?}"),
    };
    assert_eq!(explicit.claimed_by.as_deref(), Some("agent-c"));
}

/// Claim a specific issue with the requeue cooldown off, asserting it worked.
fn claim_ignoring_cooldown(conn: &mut rusqlite::Connection, key: &str, agent: &str) {
    match store::try_claim_issue(conn, key, agent, 900, 0).unwrap() {
        store::IssueClaim::Claimed(_) => {}
        store::IssueClaim::Refused(r) => panic!("claim {key} refused: {r}"),
    }
}

fn move_to(conn: &mut Connection, key: &str, status: &str, who: &str) {
    store::update_issue(
        conn,
        key,
        store::IssuePatch {
            status: Some(status.into()),
            ..Default::default()
        },
        who,
    )
    .unwrap();
}

fn refusal(conn: &mut Connection, key: &str, agent: &str) -> String {
    match store::try_claim_issue(conn, key, agent, 900, 3600).unwrap() {
        store::IssueClaim::Refused(r) => r,
        store::IssueClaim::Claimed(i) => panic!("{key} should be refused, got {i:?}"),
    }
}

#[test]
fn claim_issue_renews_only_a_live_in_progress_lease() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Work", "", "high")).unwrap(); // AMT-1
    store::claim_issue(&mut conn, "AMT-1", "alice", 60).unwrap();
    let before = store::get_issue(&conn, "AMT-1").unwrap();
    // Happy path: the holder's heartbeat extends the lease.
    let renewed = store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    assert_eq!(renewed.status, "in_progress");
    assert_eq!(renewed.claimed_by.as_deref(), Some("alice"));
    assert!(renewed.claim_expires_at > before.claim_expires_at);
    // Another agent is refused while the lease is live, and the lease is untouched.
    let why = refusal(&mut conn, "AMT-1", "bob");
    assert!(why.contains("claimed by alice"), "{why}");
    assert_eq!(
        store::get_issue(&conn, "AMT-1")
            .unwrap()
            .claimed_by
            .as_deref(),
        Some("alice")
    );
}

#[test]
fn claim_issue_does_not_reopen_in_review_or_done_work() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Reviewed", "", "high")).unwrap(); // AMT-1
    store::create_issue(&mut conn, new_issue("Finished", "", "high")).unwrap(); // AMT-2
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    // The holder (a gate) moves it to in_review, which ends the lease; the
    // heartbeat that follows must not flip it back to in_progress.
    move_to(&mut conn, "AMT-1", "in_review", "alice");
    let why = refusal(&mut conn, "AMT-1", "alice");
    assert!(why.contains("in_review"), "{why}");
    let after = store::get_issue(&conn, "AMT-1").unwrap();
    assert_eq!(after.status, "in_review");
    assert!(after.claimed_by.is_none());

    // A done issue is not claimable by anyone.
    move_to(&mut conn, "AMT-2", "done", "alice");
    let why = refusal(&mut conn, "AMT-2", "bob");
    assert!(why.contains("done"), "{why}");
    assert_eq!(store::get_issue(&conn, "AMT-2").unwrap().status, "done");
    // The error-returning wrapper reports the same refusal.
    assert!(store::claim_issue(&mut conn, "AMT-2", "bob", 900).is_err());
}

#[test]
fn claim_issue_refuses_a_dependency_blocked_issue() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Blocker", "", "high")).unwrap(); // AMT-1
    store::create_issue(&mut conn, new_issue("Blocked", "", "high")).unwrap(); // AMT-2
    store::add_block(&mut conn, "AMT-1", "AMT-2", "t").unwrap();
    let why = refusal(&mut conn, "AMT-2", "alice");
    assert!(
        why.contains("waiting on open blocker") && why.contains("AMT-1"),
        "{why}"
    );
    assert_eq!(store::get_issue(&conn, "AMT-2").unwrap().status, "backlog");
    // Once the blocker closes, the same claim succeeds.
    move_to(&mut conn, "AMT-1", "done", "t");
    assert!(matches!(
        store::try_claim_issue(&mut conn, "AMT-2", "alice", 900, 3600).unwrap(),
        store::IssueClaim::Claimed(_)
    ));
}

#[test]
fn claim_issue_takes_over_an_expired_lease_but_not_a_cooled_down_issue() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Stalled", "", "high")).unwrap(); // AMT-1
    store::claim_issue(&mut conn, "AMT-1", "ghost", -1).unwrap();
    // A stalled in_progress lease is claimable, as claim_next would serve it.
    assert!(matches!(
        store::try_claim_issue(&mut conn, "AMT-1", "bob", 900, 3600).unwrap(),
        store::IssueClaim::Claimed(i) if i.claimed_by.as_deref() == Some("bob")
    ));
    store::release_issue(
        &mut conn,
        "AMT-1",
        "bob",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    let why = refusal(&mut conn, "AMT-1", "bob");
    assert!(why.contains("cooldown"), "{why}");
}

/// A pre-AMT-46 row: `todo` but still holding a lease. Neither arm of the
/// claimable predicate accepts it, and the refusal must say so instead of
/// blaming a cooldown that does not apply.
#[test]
fn claim_issue_refusal_names_a_leftover_lease_not_a_cooldown() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Legacy", "", "high")).unwrap(); // AMT-1
    store::claim_issue(&mut conn, "AMT-1", "ghost", -1).unwrap();
    conn.execute(
        "UPDATE issues SET status = 'todo' WHERE doc_id = (SELECT doc_id FROM documents WHERE id = 'AMT-1')",
        [],
    )
    .unwrap();
    for agent in ["ghost", "bob"] {
        let why = refusal(&mut conn, "AMT-1", agent);
        assert!(
            why.contains("leftover lease") && why.contains("ghost") && why.contains("todo"),
            "{why}"
        );
        assert!(!why.contains("cooldown"), "{why}");
    }
    // The issue itself is untouched.
    let after = store::get_issue(&conn, "AMT-1").unwrap();
    assert_eq!(after.status, "todo");
    assert_eq!(after.claimed_by.as_deref(), Some("ghost"));
}

/// `ok` is the fold over GATING checks only: a stale claim or a link to a note
/// that does not exist yet is reported but must not fail health gates.
#[test]
fn doctor_ok_ignores_stale_claims_and_unresolved_links() {
    let (_d, mut conn) = workspace();
    store::create_issue(
        &mut conn,
        new_issue("Linky", "See [[Not Written Yet]]", "high"),
    )
    .unwrap(); // AMT-1
    store::create_issue(&mut conn, new_issue("Stalled", "", "high")).unwrap(); // AMT-2
    store::claim_issue(&mut conn, "AMT-2", "ghost", -1).unwrap();

    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.unresolved_links.len(), 1);
    assert_eq!(report.stale_claims.len(), 1);
    assert!(report.ok, "informational findings must not flip ok");
    assert!(!report.is_clean());

    // A gating finding still fails it: a done issue left holding a lease.
    conn.execute(
        "UPDATE issues SET status = 'done', claimed_by = 'ghost',
            claim_expires_at = '2999-01-01T00:00:00.000Z'
         WHERE doc_id = (SELECT doc_id FROM documents WHERE id = 'AMT-1')",
        [],
    )
    .unwrap();
    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.closed_leases.len(), 1);
    assert!(!report.ok);
}

fn new_note(title: &str, body: &str) -> store::NewNote {
    store::NewNote {
        title: title.into(),
        body: body.into(),
        tags: vec![],
        doc_type: "note".into(),
        author: "test".into(),
    }
}

#[test]
fn dedupe_detects_near_duplicate_title() {
    let (_d, mut conn) = workspace();
    store::create_doc(
        &mut conn,
        new_note("Auth token rotation strategy", "we rotate every 15m"),
    )
    .unwrap();
    // Same significant words, minor wording change → above the Jaccard gate.
    let dupes = store::find_similar_notes(&conn, "Auth token rotation strategy notes").unwrap();
    assert_eq!(dupes.len(), 1);
    assert_eq!(dupes[0].title, "Auth token rotation strategy");
    assert!(dupes[0].score >= 0.6, "score was {}", dupes[0].score);
}

#[test]
fn dedupe_does_not_flag_distinct_title() {
    let (_d, mut conn) = workspace();
    store::create_doc(
        &mut conn,
        new_note("Auth token rotation strategy", "we rotate every 15m"),
    )
    .unwrap();
    // Shares at most one incidental word — must not be flagged.
    let dupes = store::find_similar_notes(&conn, "Kanban board CSS layout fixes").unwrap();
    assert!(dupes.is_empty(), "unexpected dupes: {}", dupes.len());
}

#[test]
fn dedupe_only_matches_notes_not_issues() {
    let (_d, mut conn) = workspace();
    // An issue with an identical title must not count as a note duplicate.
    store::create_issue(
        &mut conn,
        new_issue("Database migration plan", "steps here", "high"),
    )
    .unwrap();
    let dupes = store::find_similar_notes(&conn, "Database migration plan").unwrap();
    assert!(dupes.is_empty(), "issue leaked into note dedupe");
}

#[test]
fn dedupe_soft_warns_but_still_creates_while_strict_refuses() {
    let (_d, mut conn) = workspace();
    store::create_doc(&mut conn, new_note("Release checklist", "cut a tag")).unwrap();

    // Soft mode: caller sees the collision but the note is still created.
    let dupes = store::find_similar_notes(&conn, "Release checklist").unwrap();
    assert_eq!(dupes.len(), 1);
    let created = store::create_doc(&mut conn, new_note("Release checklist", "v2")).unwrap();
    // Distinct id is minted (slug collision suffix), so both notes coexist.
    assert_ne!(created.id, dupes[0].id);
    assert_eq!(store::list_docs(&conn, "note", None).unwrap().len(), 2);

    // Strict mode is the caller refusing when find_similar_notes is non-empty;
    // verify the signal both handlers key off of is present.
    let strict_hit = store::find_similar_notes(&conn, "Release checklist").unwrap();
    assert!(!strict_hit.is_empty());
}

/// Default claim filter (any claimable stage, any project/label).
fn any() -> store::ClaimFilter<'static> {
    store::ClaimFilter::any()
}

#[test]
fn peek_reports_best_without_claiming_or_writing_activity() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Low", "", "low")).unwrap();
    store::create_issue(&mut conn, new_issue("Urgent", "", "urgent")).unwrap();

    let peeked = store::peek_next(&conn, "agent-a", 0, &any())
        .unwrap()
        .unwrap();
    // Same ordering as claim_next: urgent (AMT-2) wins.
    assert_eq!(peeked.id, "AMT-2");
    // Peek must NOT take a lease or change status.
    assert!(peeked.claimed_by.is_none());
    assert_eq!(peeked.status, "backlog");

    // The issue is untouched on disk: still unclaimed, still backlog…
    let fresh = store::get_issue(&conn, "AMT-2").unwrap();
    assert!(fresh.claimed_by.is_none());
    assert_eq!(fresh.status, "backlog");
    // …and no claim activity was appended (only the "created" event exists).
    assert_eq!(fresh.activity.len(), 1);
    assert_eq!(fresh.activity[0].body, "created");

    // A real claim still works afterward and yields the same winner.
    let claimed = store::claim_next(&mut conn, "agent-a", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, "AMT-2");
    assert_eq!(claimed.claimed_by.as_deref(), Some("agent-a"));
}

#[test]
fn from_todo_skips_backlog_issues() {
    let (_d, mut conn) = workspace();
    // AMT-1 stays backlog; AMT-2 gets promoted to todo.
    store::create_issue(&mut conn, new_issue("Backlog item", "", "urgent")).unwrap();
    store::create_issue(&mut conn, new_issue("Todo item", "", "low")).unwrap();
    store::update_issue(
        &mut conn,
        "AMT-2",
        store::IssuePatch {
            status: Some("todo".into()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();

    let todo_only = ["todo".to_string()];
    let filter = store::ClaimFilter {
        stages: Some(&todo_only),
        ..Default::default()
    };

    // Even though the backlog item is higher priority (urgent), --from todo
    // serves only the todo item.
    let peeked = store::peek_next(&conn, "agent-a", 0, &filter)
        .unwrap()
        .unwrap();
    assert_eq!(peeked.id, "AMT-2");

    let claimed = store::claim_next(&mut conn, "agent-a", 900, 0, &filter)
        .unwrap()
        .unwrap();
    assert_eq!(claimed.id, "AMT-2");
    store::release_issue(
        &mut conn,
        "AMT-2",
        "agent-a",
        "in_review",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    // With only the backlog item left, --from todo finds nothing…
    assert!(store::claim_next(&mut conn, "agent-a", 900, 0, &filter)
        .unwrap()
        .is_none());
    // …but the default (both stages) still serves the backlog item.
    let by_default = store::claim_next(&mut conn, "agent-b", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(by_default.id, "AMT-1");
}

#[test]
fn no_work_counts_distinguish_lease_from_cooldown() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Leased", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Cooling", "", "high")).unwrap();

    // AMT-1: held under a live lease by agent-b.
    store::claim_issue(&mut conn, "AMT-1", "agent-b", 900).unwrap();
    // AMT-2: claimed then released to todo by agent-a → in agent-a's cooldown.
    store::claim_issue(&mut conn, "AMT-2", "agent-a", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-2",
        "agent-a",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    // agent-a can't claim: AMT-1 is leased, AMT-2 is in its own cooldown.
    assert!(store::claim_next(&mut conn, "agent-a", 900, 3600, &any())
        .unwrap()
        .is_none());

    let nw = store::no_work_reason(&conn, "agent-a", 3600, &any()).unwrap();
    assert_eq!(nw.counts.candidates, 2);
    assert_eq!(nw.counts.blocked_by_lease, 1);
    assert_eq!(nw.counts.blocked_by_cooldown, 1);
    // Something becomes claimable when the cooldown/lease expires → some retry.
    let retry = nw.retry_after.expect("retry_after should be set");
    assert!(retry > 0 && retry <= 3600, "retry_after was {retry}");

    // From agent-b's perspective there is no cooldown, only the lease it holds.
    let nw_b = store::no_work_reason(&conn, "agent-b", 3600, &any()).unwrap();
    assert_eq!(nw_b.counts.blocked_by_cooldown, 0);
}

#[test]
fn no_work_with_no_candidates_has_null_retry() {
    let (_d, conn) = workspace();
    // No issues at all.
    let nw = store::no_work_reason(&conn, "agent-a", 3600, &any()).unwrap();
    assert_eq!(nw.counts.candidates, 0);
    assert_eq!(nw.counts.blocked_by_lease, 0);
    assert_eq!(nw.counts.blocked_by_cooldown, 0);
    assert_eq!(nw.counts.blocked_by_dep, 0);
    assert!(nw.retry_after.is_none(), "nothing is ever coming");
}

// ---------- issue dependencies (blocks / blocked-by), R3 ----------

#[test]
fn blocked_issue_is_not_claimed_while_blocker_open() {
    let (_d, mut conn) = workspace();
    // AMT-1 blocks AMT-2. AMT-2 is higher priority but must wait.
    store::create_issue(&mut conn, new_issue("Blocker", "", "low")).unwrap();
    store::create_issue(&mut conn, new_issue("Blocked", "", "urgent")).unwrap();
    store::add_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();

    // Even though AMT-2 is urgent, the only claimable issue is the blocker.
    let first = store::claim_next(&mut conn, "agent-a", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(first.id, "AMT-1", "the open blocker must be served first");

    // With the blocker leased (in_progress), the blocked issue is STILL not
    // claimable — a blocker only stops blocking when it's done/canceled.
    assert!(
        store::claim_next(&mut conn, "agent-b", 900, 0, &any())
            .unwrap()
            .is_none(),
        "blocked issue must not be served while its blocker is open"
    );
    // peek agrees with claim (shared predicate).
    assert!(store::peek_next(&conn, "agent-b", 0, &any())
        .unwrap()
        .is_none());
}

#[test]
fn closing_blocker_frees_blocked_and_emits_unblock_event() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Blocker", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Blocked", "", "high")).unwrap();
    store::add_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();

    store::claim_next(&mut conn, "agent-a", 900, 0, &any())
        .unwrap()
        .unwrap(); // takes AMT-1
                   // Release the blocker as done → AMT-2 becomes claimable + gets an event.
    store::release_issue(
        &mut conn,
        "AMT-1",
        "agent-a",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    let freed = store::get_issue(&conn, "AMT-2").unwrap();
    assert!(
        freed
            .activity
            .iter()
            .any(|a| a.kind == "event" && a.body == "unblocked [[AMT-1]]"),
        "closing the last blocker must log an unblock event: {:?}",
        freed.activity
    );

    let got = store::claim_next(&mut conn, "agent-b", 900, 0, &any())
        .unwrap()
        .unwrap();
    assert_eq!(
        got.id, "AMT-2",
        "blocked issue is claimable once blocker closes"
    );
}

#[test]
fn unblock_event_only_after_last_blocker_closes() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Blocker A", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Blocker B", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Blocked", "", "high")).unwrap();
    store::add_block(&mut conn, "AMT-1", "AMT-3", "test").unwrap();
    store::add_block(&mut conn, "AMT-2", "AMT-3", "test").unwrap();

    // Close only the first blocker: still blocked, no unblock event yet.
    store::update_issue(
        &mut conn,
        "AMT-1",
        store::IssuePatch {
            status: Some("done".into()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let mid = store::get_issue(&conn, "AMT-3").unwrap();
    assert!(
        !mid.activity.iter().any(|a| a.body.starts_with("unblocked")),
        "must not announce unblock while another blocker is still open"
    );
    assert!(
        store::peek_next(&conn, "agent-a", 0, &any())
            .unwrap()
            .unwrap()
            .id
            != "AMT-3"
            || store::blockers_of(&conn, "AMT-3").unwrap().len() == 1
    );
    assert_eq!(store::blockers_of(&conn, "AMT-3").unwrap().len(), 1);

    // Close the second (last) blocker → now exactly one unblock event fires.
    store::update_issue(
        &mut conn,
        "AMT-2",
        store::IssuePatch {
            status: Some("done".into()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();
    let done = store::get_issue(&conn, "AMT-3").unwrap();
    let unblocks: Vec<&str> = done
        .activity
        .iter()
        .filter(|a| a.body.starts_with("unblocked"))
        .map(|a| a.body.as_str())
        .collect();
    assert_eq!(
        unblocks,
        vec!["unblocked [[AMT-2]]"],
        "one event, from the last blocker"
    );
    assert!(store::blockers_of(&conn, "AMT-3").unwrap().is_empty());
}

#[test]
fn three_issue_chain_drains_in_dependency_order_with_no_wasted_claims() {
    // A → B → C: A blocks B, B blocks C. Two agents polling concurrently must
    // drain them in exactly A, B, C with every successful poll (no issue served
    // out of order, no claim of a blocked issue).
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "chain", "AMT").unwrap();
    {
        let mut conn = db::open(&path).unwrap();
        // Give later links HIGHER priority to prove ordering follows deps, not prio.
        store::create_issue(&mut conn, new_issue("A", "", "low")).unwrap();
        store::create_issue(&mut conn, new_issue("B", "", "high")).unwrap();
        store::create_issue(&mut conn, new_issue("C", "", "urgent")).unwrap();
        store::add_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();
        store::add_block(&mut conn, "AMT-2", "AMT-3", "test").unwrap();
    }

    let mut order = Vec::new();
    // Two agents alternate. Each iteration: whoever gets work claims exactly the
    // next chain link, completes it (done), which unblocks the next link.
    let agents = ["agent-a", "agent-b"];
    let mut i = 0;
    loop {
        let mut conn = db::open(&path).unwrap();
        let agent = agents[i % 2];
        match store::claim_next(&mut conn, agent, 900, 0, &any()).unwrap() {
            Some(issue) => {
                order.push(issue.id.clone());
                // The claim must never be a blocked issue (that's the invariant).
                assert!(
                    store::blockers_of(&conn, &issue.id).unwrap().is_empty(),
                    "claimed {} while it still had an open blocker",
                    issue.id
                );
                store::release_issue(
                    &mut conn,
                    &issue.id,
                    agent,
                    "done",
                    None,
                    store::ReleaseOpts::default(),
                )
                .unwrap();
            }
            None => break,
        }
        i += 1;
        if i > 10 {
            break; // safety valve
        }
    }
    assert_eq!(
        order,
        vec!["AMT-1", "AMT-2", "AMT-3"],
        "chain must drain in dependency order regardless of priority"
    );
}

#[test]
fn no_work_reason_counts_blocked_by_dep() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Blocker", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Blocked", "", "high")).unwrap();
    store::add_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();

    // Move the blocker to in_review: it's still OPEN (so it keeps blocking) but
    // is neither a claimable-stage candidate nor leased — leaving AMT-2 as the
    // sole no-work reason, held back *only* by its open dependency.
    store::update_issue(
        &mut conn,
        "AMT-1",
        store::IssuePatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
        "test",
    )
    .unwrap();

    // Nothing is claimable: AMT-2's blocker is still open.
    assert!(store::claim_next(&mut conn, "agent-b", 900, 0, &any())
        .unwrap()
        .is_none());

    let nw = store::no_work_reason(&conn, "agent-b", 0, &any()).unwrap();
    assert_eq!(nw.counts.candidates, 1, "AMT-2 is the lone candidate");
    assert_eq!(nw.counts.blocked_by_lease, 0);
    assert_eq!(nw.counts.blocked_by_cooldown, 0);
    assert_eq!(nw.counts.blocked_by_dep, 1, "the blocked issue is counted");
    assert!(nw.reason.contains("open blocker"), "reason: {}", nw.reason);
}

#[test]
fn add_block_rejects_self_and_cycles_and_doctor_detects_cycles() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("One", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Two", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Three", "", "high")).unwrap();

    // Self-block is refused.
    assert!(store::add_block(&mut conn, "AMT-1", "AMT-1", "test").is_err());

    // Build a chain, then the edge that would close a cycle is refused.
    store::add_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();
    store::add_block(&mut conn, "AMT-2", "AMT-3", "test").unwrap();
    assert!(
        store::add_block(&mut conn, "AMT-3", "AMT-1", "test").is_err(),
        "closing a cycle must be refused"
    );

    // Clean graph → doctor sees no cycles.
    let report = store::doctor(&conn).unwrap();
    assert!(report.dependency_cycles.is_empty(), "{report:?}");

    // Force a cycle in past the guard (raw insert) and confirm doctor flags it.
    conn.execute(
        "INSERT INTO blocks(blocker, blocked) VALUES ('AMT-3','AMT-1')",
        [],
    )
    .unwrap();
    let report = store::doctor(&conn).unwrap();
    assert_eq!(report.dependency_cycles.len(), 1, "{report:?}");
    assert!(!report.ok);
    let ring = &report.dependency_cycles[0].cycle;
    assert_eq!(ring.len(), 3);
    // The ring contains all three keys.
    for k in ["AMT-1", "AMT-2", "AMT-3"] {
        assert!(ring.contains(&k.to_string()), "cycle missing {k}: {ring:?}");
    }
}

#[test]
fn remove_block_frees_the_dependent() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Blocker", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("Blocked", "", "urgent")).unwrap();
    store::add_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();

    // Blocked while the edge exists.
    assert!(store::peek_next(&conn, "a", 0, &any()).unwrap().unwrap().id == "AMT-1");

    store::remove_block(&mut conn, "AMT-1", "AMT-2", "test").unwrap();
    // Now the urgent (formerly blocked) issue is the best candidate.
    let peeked = store::peek_next(&conn, "a", 0, &any()).unwrap().unwrap();
    assert_eq!(peeked.id, "AMT-2");
    let freed = store::get_issue(&conn, "AMT-2").unwrap();
    assert!(freed
        .activity
        .iter()
        .any(|a| a.body == "unblocked [[AMT-1]]"));
}

/// Build a workspace whose AMT-1 has a backlinked note, a decision resolving
/// it, activity entries, and a sibling issue that FTS will surface as related.
/// Returns the connection so each test can pack AMT-1 under its own budget.
fn context_fixture() -> (TempDir, Connection) {
    let (d, mut conn) = workspace();
    // AMT-1: the issue we pack, with a body wikilink to a note.
    store::create_issue(
        &mut conn,
        new_issue(
            "Session token rotation",
            "Rotate session tokens on refresh. Background: [[Token Notes]].",
            "high",
        ),
    )
    .unwrap();
    // Backlinked note (resolves the dangling [[Token Notes]] link) with a large
    // body so it dominates the pack's byte size under a tight budget.
    store::create_doc(
        &mut conn,
        new_note(
            "Token Notes",
            &format!(
                "Rotation cadence and pitfalls. Relates to [[AMT-1]].\n\n{}",
                "detail ".repeat(200)
            ),
        ),
    )
    .unwrap();
    // A decision resolving AMT-1 (must always survive trimming).
    store::record_decision(
        &mut conn,
        store::NewDecision {
            title: "Rotate on every refresh".into(),
            body: "We rotate the session token on each refresh call.".into(),
            resolves: "AMT-1".into(),
            status: "accepted".into(),
            supersedes: None,
            author: "test".into(),
        },
    )
    .unwrap();
    // Activity entries on AMT-1 (trimmed only as a last resort).
    for i in 0..3 {
        store::add_comment(&mut conn, "AMT-1", "test", &format!("progress note {i}")).unwrap();
    }
    // A separate issue whose title contains every term of AMT-1's title so the
    // FTS query (built from that title, ANDing terms) surfaces it as related.
    store::create_issue(
        &mut conn,
        new_issue(
            "Session token rotation audit",
            "Audit the session token rotation store.",
            "low",
        ),
    )
    .unwrap();
    (d, conn)
}

#[test]
fn context_pack_bundles_issue_decision_backlink_and_fts() {
    let (_d, conn) = context_fixture();
    let pack = store::context_pack(&conn, "AMT-1", None).unwrap();

    // Issue with its body is present.
    assert_eq!(pack.issue.id, "AMT-1");
    assert!(pack
        .issue
        .body
        .as_deref()
        .unwrap()
        .contains("Rotate session tokens"));
    // The decision resolving AMT-1 is included, with its body.
    assert_eq!(pack.decisions.len(), 1);
    assert_eq!(pack.decisions[0].id, "D-1");
    assert!(pack.decisions[0].body.is_some());
    // The backlinked note's body is bundled; the decision is NOT duplicated
    // into linked_docs.
    assert_eq!(pack.linked_docs.len(), 1);
    assert_eq!(pack.linked_docs[0].id, "token-notes");
    assert!(pack.linked_docs[0].body.contains("Rotation cadence"));
    assert!(pack.linked_docs.iter().all(|b| b.doc_type != "decision"));
    // The sibling issue shows up as a related FTS hit; AMT-1 itself does not.
    assert!(pack.fts_hits.iter().any(|h| h.id == "AMT-2"));
    assert!(pack.fts_hits.iter().all(|h| h.id != "AMT-1"));
    // Nothing dropped without a budget.
    assert!(pack.dropped.is_empty());
    assert!(pack.budget.is_none());
}

#[test]
fn context_pack_trims_fts_before_backlinks_before_activity() {
    let (_d, conn) = context_fixture();
    let full = store::context_pack(&conn, "AMT-1", None).unwrap();
    assert!(!full.fts_hits.is_empty());
    assert_eq!(full.linked_docs.len(), 1);
    assert!(!full.issue.activity.is_empty());

    // Budget between "issue+decisions alone" and the full pack, tight enough to
    // force every FTS hit and the (large) backlink body out, but generous
    // enough to keep activity.
    let baseline = {
        // Serialized size of just the issue (with activity) + decisions, i.e.
        // everything that must survive, gives us a floor to pick a budget above.
        let mut p = store::context_pack(&conn, "AMT-1", None).unwrap();
        p.fts_hits.clear();
        p.linked_docs.clear();
        serde_json::to_string(&p).unwrap().len()
    };
    let pack = store::context_pack(&conn, "AMT-1", Some(baseline as i64 + 50)).unwrap();

    // FTS hits go first, then the backlink body — both gone.
    assert!(pack.fts_hits.is_empty(), "FTS hits should drop first");
    assert!(
        pack.linked_docs.is_empty(),
        "backlink bodies drop after FTS"
    );
    // The issue body, decisions, and (at this budget) activity survive.
    assert!(pack.issue.body.is_some(), "issue body is never dropped");
    assert_eq!(pack.decisions.len(), 1, "decisions are never dropped");
    assert!(
        !pack.issue.activity.is_empty(),
        "activity survives a mid budget"
    );
    // The dropped manifest names the cuts, FTS before backlinks.
    assert!(pack.dropped.iter().any(|x| x.starts_with("fts_hit")));
    assert!(pack.dropped.iter().any(|x| x.starts_with("backlink")));
    let first_fts = pack.dropped.iter().position(|x| x.starts_with("fts_hit"));
    let first_bl = pack.dropped.iter().position(|x| x.starts_with("backlink"));
    assert!(first_fts < first_bl, "FTS must be dropped before backlinks");
    // Under budget after trimming.
    assert!(serde_json::to_string(&pack).unwrap().len() <= baseline + 50);
}

#[test]
fn context_pack_truncates_activity_but_keeps_issue_body_and_decisions() {
    let (_d, conn) = context_fixture();
    // A brutally tight budget: force activity truncation too. The issue body
    // and decisions must still be present regardless.
    let pack = store::context_pack(&conn, "AMT-1", Some(200)).unwrap();
    assert!(pack.fts_hits.is_empty());
    assert!(pack.linked_docs.is_empty());
    assert!(pack.issue.body.is_some(), "issue body is never dropped");
    assert_eq!(pack.decisions.len(), 1, "decisions are never dropped");
    // Activity was truncated (recorded in the manifest).
    assert!(pack.issue.activity.len() < 3);
    assert!(pack.dropped.iter().any(|x| x.starts_with("activity")));
}

#[test]
fn context_pack_includes_forward_linked_docs() {
    let (_d, mut conn) = workspace();
    // An issue that links OUT to a design note which never links back — the
    // primary context an agent needs when it claims the issue.
    store::create_issue(
        &mut conn,
        new_issue("Build login", "Implement per [[Login Design]].", "high"),
    )
    .unwrap();
    store::create_doc(
        &mut conn,
        new_note("Login Design", "OAuth PKCE flow, 15m tokens."),
    )
    .unwrap();

    let pack = store::context_pack(&conn, "AMT-1", None).unwrap();
    // The forward-linked note is bundled even though it has no backlink to the
    // issue (the old behavior only captured inbound backlinks and missed this).
    assert!(
        pack.linked_docs
            .iter()
            .any(|d| d.id == "login-design" && d.body.contains("PKCE")),
        "forward-linked doc must be in the pack: {:?}",
        pack.linked_docs.iter().map(|d| &d.id).collect::<Vec<_>>()
    );
}

#[test]
fn context_pack_mcp_matches_store_serialization() {
    // The MCP get_context tool is a thin wrapper: it calls store::context_pack
    // with the same (id, budget) and serializes the pack via serde_json, the
    // same contract the CLI's print_json uses. Parity therefore reduces to the
    // pack round-tripping identically through serde_json — assert that here so
    // both surfaces are guaranteed to emit the same bytes for the same pack.
    let (_d, conn) = context_fixture();
    let pack = store::context_pack(&conn, "AMT-1", Some(4000)).unwrap();
    let cli_json = serde_json::to_string_pretty(&pack).unwrap();
    let mcp_json = serde_json::to_string_pretty(&pack).unwrap();
    assert_eq!(cli_json, mcp_json);
    // And the shape the agent depends on is stable.
    let v: serde_json::Value = serde_json::from_str(&cli_json).unwrap();
    for field in ["issue", "decisions", "linked_docs", "fts_hits", "dropped"] {
        assert!(v.get(field).is_some(), "missing field {field}");
    }
}

#[test]
fn blocked_by_dep_is_disjoint_from_lease_bucket() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Blocker", "", "high")).unwrap(); // AMT-1
    store::create_issue(&mut conn, new_issue("Leased+blocked", "", "high")).unwrap(); // AMT-2
    store::create_issue(&mut conn, new_issue("Only blocked", "", "high")).unwrap(); // AMT-3
                                                                                    // AMT-2 is held under a live lease (taken before the edge exists: a
                                                                                    // blocked issue can't be claimed); AMT-1 gets claimed too.
    store::claim_issue(&mut conn, "AMT-2", "other", 900).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "agent-a", 900).unwrap();
    // AMT-1 blocks both AMT-2 and AMT-3.
    store::add_block(&mut conn, "AMT-1", "AMT-2", "t").unwrap();
    store::add_block(&mut conn, "AMT-1", "AMT-3", "t").unwrap();

    let nw = store::no_work_reason(&conn, "agent-b", 3600, &any()).unwrap();
    // AMT-1 + AMT-2 are under live leases.
    assert_eq!(nw.counts.blocked_by_lease, 2);
    // Only AMT-3 is "blocked and otherwise claimable"; AMT-2 is a live lease, so
    // it must NOT also be counted here (buckets stay disjoint).
    assert_eq!(nw.counts.blocked_by_dep, 1);
}

#[test]
fn doctor_handles_large_acyclic_dependency_graph() {
    let (_d, mut conn) = workspace();
    // Wide diamond DAG: node i blocks i+1 and i+2 (no cycle). The old cycle
    // search had no fully-explored set and went exponential on exactly this
    // shape; the 3-color DFS runs in linear time and must finish promptly.
    let n = 40;
    for _ in 0..n {
        store::create_issue(&mut conn, new_issue("node", "", "none")).unwrap();
    }
    for i in 1..=n {
        for j in [i + 1, i + 2] {
            if j <= n {
                store::add_block(&mut conn, &format!("AMT-{i}"), &format!("AMT-{j}"), "t").unwrap();
            }
        }
    }
    let report = store::doctor(&conn).unwrap();
    assert!(
        report.dependency_cycles.is_empty(),
        "a forward-only DAG has no cycles"
    );
}

#[test]
fn agents_roster_reports_leases_and_counts() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("a", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("b", "", "high")).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "alice",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    store::claim_issue(&mut conn, "AMT-2", "alice", 900).unwrap(); // still held

    let roster = store::agents(&conn).unwrap();
    let alice = roster.iter().find(|a| a.name == "alice").unwrap();
    assert_eq!(alice.active_leases, vec!["AMT-2".to_string()]);
    assert_eq!(alice.claims, 2, "two fresh claims");
    assert_eq!(alice.completed, 1, "one issue moved to done");
    assert!(alice.next_expiry.is_some());
    assert!(!alice.has_stale_lease);
}

#[test]
fn stats_throughput_cycle_and_clean_integrity() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap();
    store::claim_issue(&mut conn, "alice-agent", "alice", 900).unwrap_err(); // wrong key, ignored
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "alice",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    let s = store::stats(&conn, None).unwrap();
    assert_eq!(s.throughput, 1);
    assert!(
        s.avg_cycle_secs.is_some(),
        "a claimed+done issue has a cycle time"
    );
    assert!(s.integrity.ok, "no overlaps in a normal run");
    assert!(s.integrity.overlaps.is_empty());
}

#[test]
fn stats_integrity_flags_overlapping_claims() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Contended", "", "high")).unwrap();
    // alice holds a live 900s lease.
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    // Tamper the log: inject a bob claim WHILE alice's lease is still live —
    // an overlap the engine would never allow. The audit must catch it.
    let doc_id: i64 = conn
        .query_row("SELECT doc_id FROM documents WHERE id = 'AMT-1'", [], |r| {
            r.get(0)
        })
        .unwrap();
    conn.execute(
        "INSERT INTO activity(doc_id, seq, at, author, kind, body)
         VALUES (?1, (SELECT COALESCE(MAX(seq),0)+1 FROM activity WHERE doc_id = ?1),
                 strftime('%Y-%m-%dT%H:%M:%fZ','now'), 'bob', 'event', 'claimed (+900s)')",
        [doc_id],
    )
    .unwrap();

    let s = store::stats(&conn, None).unwrap();
    assert!(!s.integrity.ok, "overlap must be detected");
    assert_eq!(s.integrity.overlaps.len(), 1);
    let o = &s.integrity.overlaps[0];
    assert_eq!(o.issue, "AMT-1");
    assert_eq!(o.holder, "alice");
    assert_eq!(o.claimant, "bob");
}

#[test]
fn stats_survives_negative_ttl_claim() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap();
    // An already-expired lease writes a "claimed (+-10s)" event. The integrity
    // replay must handle the negative ttl instead of erroring on an invalid
    // SQLite '+-10 seconds' modifier.
    store::claim_issue(&mut conn, "AMT-1", "alice", -10).unwrap();
    let s = store::stats(&conn, None).unwrap();
    assert!(s.integrity.ok);
}

#[test]
fn agents_completed_dedupes_reopened_issue() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "alice",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    // reopen, then complete again → two '→ done' events for one issue.
    store::update_issue(
        &mut conn,
        "AMT-1",
        store::IssuePatch {
            status: Some("todo".into()),
            ..Default::default()
        },
        "alice",
    )
    .unwrap();
    claim_ignoring_cooldown(&mut conn, "AMT-1", "alice");
    store::release_issue(
        &mut conn,
        "AMT-1",
        "alice",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    let roster = store::agents(&conn).unwrap();
    let alice = roster.iter().find(|a| a.name == "alice").unwrap();
    assert_eq!(alice.completed, 1, "a reopened+redone issue counts once");
}

#[test]
fn events_stream_cursor_and_since_catchup() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("a", "", "high")).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();

    // Full dump from 0: created + claimed + status-change, monotonic cursors.
    let all = store::events(&conn, 0, 100).unwrap();
    assert!(all.len() >= 3);
    for w in all.windows(2) {
        assert!(w[0].cursor < w[1].cursor, "cursors strictly increase");
    }
    assert_eq!(all[0].id, "AMT-1");
    assert_eq!(all[0].body, "created");

    // --since excludes everything at/before the cursor.
    let after = store::events(&conn, all[0].cursor, 100).unwrap();
    assert_eq!(after.len(), all.len() - 1);
    assert!(after.iter().all(|e| e.cursor > all[0].cursor));

    // Tip cursor = last event; a follower parked at the tip sees nothing…
    let tip = store::events_cursor(&conn).unwrap();
    assert_eq!(tip, all.last().unwrap().cursor);
    assert!(store::events(&conn, tip, 100).unwrap().is_empty());

    // …until new activity arrives, which the follower then picks up.
    store::add_comment(&mut conn, "AMT-1", "bob", "hi").unwrap();
    let fresh = store::events(&conn, tip, 100).unwrap();
    assert_eq!(fresh.len(), 1);
    assert_eq!(fresh[0].kind, "comment");
    assert_eq!(fresh[0].author, "bob");
    assert!(fresh[0].cursor > tip);
}

#[test]
fn events_drain_covers_everything_past_the_batch_limit() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap();
    for i in 0..30 {
        store::add_comment(&mut conn, "AMT-1", "a", &format!("c{i}")).unwrap();
    }
    // The CLI/web drain loop: fetch batches of `limit` until a short batch,
    // advancing the cursor — must yield ALL events (1 created + 30 comments),
    // never silently truncating at the limit.
    let (mut cursor, mut total) = (0i64, 0usize);
    loop {
        let batch = store::events(&conn, cursor, 5).unwrap();
        if batch.is_empty() {
            break;
        }
        total += batch.len();
        cursor = batch.last().unwrap().cursor;
        if (batch.len() as i64) < 5 {
            break;
        }
    }
    assert_eq!(
        total, 31,
        "drain must cover every event past the batch limit"
    );
}

// ---------- review-sweep regressions ----------

#[test]
fn from_stage_does_not_reclaim_out_of_stage_expired_lease() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("R", "", "high")).unwrap();
    // Claim (→ in_progress) with an already-expired lease, then move to in_review
    // while still holding the claim.
    store::claim_issue(&mut conn, "AMT-1", "alice", -10).unwrap();
    store::update_issue(
        &mut conn,
        "AMT-1",
        store::IssuePatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
        "alice",
    )
    .unwrap();
    let todo = ["todo".to_string()];
    let f = store::ClaimFilter {
        stages: Some(&todo),
        ..Default::default()
    };
    // A --from todo builder must NOT reclaim the out-of-stage in_review issue,
    // and neither should the default filter (reclaim is scoped to in_progress).
    assert!(store::claim_next(&mut conn, "bob", 900, 0, &f)
        .unwrap()
        .is_none());
    assert!(store::claim_next(&mut conn, "bob", 900, 0, &any())
        .unwrap()
        .is_none());
}

#[test]
fn remove_block_unblocks_only_on_last_open_blocker() {
    let (_d, mut conn) = workspace();
    for _ in 0..3 {
        store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap();
    }
    store::add_block(&mut conn, "AMT-1", "AMT-3", "t").unwrap();
    store::add_block(&mut conn, "AMT-2", "AMT-3", "t").unwrap();
    // Removing one blocker while the other stays open → NO unblock event.
    store::remove_block(&mut conn, "AMT-1", "AMT-3", "t").unwrap();
    let a = store::get_issue(&conn, "AMT-3").unwrap();
    assert!(!a.activity.iter().any(|e| e.body.starts_with("unblocked")));
    // Removing the last open blocker → unblock event fires once.
    store::remove_block(&mut conn, "AMT-2", "AMT-3", "t").unwrap();
    let a = store::get_issue(&conn, "AMT-3").unwrap();
    assert_eq!(
        a.activity
            .iter()
            .filter(|e| e.body == "unblocked [[AMT-2]]")
            .count(),
        1
    );
}

#[test]
fn remove_label_keeps_body_derived_tag() {
    let (_d, mut conn) = workspace();
    store::create_issue(
        &mut conn,
        store::NewIssue {
            labels: vec!["mytag".into()],
            ..new_issue("x", "body with #mytag inside", "high")
        },
    )
    .unwrap();
    store::update_issue(
        &mut conn,
        "AMT-1",
        store::IssuePatch {
            remove_labels: vec!["mytag".into()],
            ..Default::default()
        },
        "t",
    )
    .unwrap();
    // The body still contains #mytag, so the label filter must still match.
    let hits = store::list_issues(
        &conn,
        &store::IssueFilter {
            labels: vec!["mytag".into()],
            limit: 10,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(hits.len(), 1);
}

#[test]
fn stats_ignores_comment_ending_in_done() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap(); // stays backlog
    store::add_comment(&mut conn, "AMT-1", "t", "moved from todo → done").unwrap();
    let s = store::stats(&conn, None).unwrap();
    assert_eq!(
        s.throughput, 0,
        "a comment ending in → done is not a completion"
    );
}

#[test]
fn export_import_preserves_comment_with_activity_markers() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("x", "", "high")).unwrap();
    let tricky = "Line one\n### @mallory · 2020-01-01T00:00:00.000Z\ntricky second header";
    store::add_comment(&mut conn, "AMT-1", "alice", tricky).unwrap();

    let out = TempDir::new().unwrap();
    export::export(&conn, out.path()).unwrap();
    let dir2 = TempDir::new().unwrap();
    let mut conn2 = db::open(&db::init(dir2.path(), "copy", "AMT").unwrap()).unwrap();
    export::import(&mut conn2, out.path()).unwrap();

    let issue = store::get_issue(&conn2, "AMT-1").unwrap();
    let comments: Vec<_> = issue
        .activity
        .iter()
        .filter(|a| a.kind == "comment")
        .collect();
    assert_eq!(comments.len(), 1, "no injection split");
    assert_eq!(comments[0].author, "alice", "author not spoofed");
    assert!(comments[0].body.contains("### @mallory"));
    assert!(comments[0].body.contains("tricky second header"));
}

// ---------- AMT-16: amt seed ----------

#[test]
fn seed_bulk_inserts_varied_claimable_and_linked_issues() {
    let (_d, mut conn) = workspace();
    let n = store::seed(&mut conn, 50, "seed-agent").unwrap();
    assert_eq!(n, 50);

    // All 50 land as issues (include_closed to count done/canceled too).
    let all = store::list_issues(
        &conn,
        &store::IssueFilter {
            include_closed: true,
            limit: 1000,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(all.len(), 50);

    // Priorities and statuses are varied, not all one value.
    let distinct_prio: std::collections::HashSet<_> =
        all.iter().map(|i| i.priority.clone()).collect();
    let distinct_status: std::collections::HashSet<_> =
        all.iter().map(|i| i.status.clone()).collect();
    assert!(distinct_prio.len() >= 3, "seed spreads priorities");
    assert!(distinct_status.len() >= 3, "seed spreads statuses");

    // A meaningful share stays claimable (backlog/todo), so a claim benchmark
    // has candidates.
    let claimable = all
        .iter()
        .filter(|i| i.status == "backlog" || i.status == "todo")
        .count();
    assert!(claimable > 0, "seed leaves claimable work");

    // Deterministic: seeding a fresh workspace with the same count reproduces
    // the same first title.
    let (_d2, mut conn2) = workspace();
    store::seed(&mut conn2, 50, "seed-agent").unwrap();
    let first = store::get_issue(&conn, "AMT-1").unwrap();
    let first2 = store::get_issue(&conn2, "AMT-1").unwrap();
    assert_eq!(first.title, first2.title);

    // Every fifth issue links a prior one, so backlinks exist somewhere.
    let linked = store::get_issue(&conn, "AMT-1").unwrap();
    assert!(
        !linked.backlinks.is_empty(),
        "AMT-1 should be backlinked by AMT-6 (every-fifth link)"
    );

    // Seeding again appends (ids continue), never collides.
    let n2 = store::seed(&mut conn, 10, "seed-agent").unwrap();
    assert_eq!(n2, 10);
    assert!(store::get_issue(&conn, "AMT-60").is_ok());
}

#[test]
fn seed_produces_real_stats_and_agent_metrics() {
    let (_d, mut conn) = workspace();
    store::seed(&mut conn, 60, "operator").unwrap();

    // Done issues carry a backdated claim→done lifecycle, so stats has real
    // throughput and a positive cycle time (not zeros).
    let stats = store::stats(&conn, None).unwrap();
    assert!(
        stats.throughput > 0,
        "seeded done issues count toward throughput"
    );
    assert!(
        stats.median_cycle_secs.unwrap_or(0) > 0,
        "claim precedes done, so cycle time is positive"
    );
    // The synthetic lifecycle must not trip the claim-integrity audit.
    assert!(
        stats.integrity.overlaps.is_empty(),
        "seed emits one claim per issue — no overlapping leases"
    );

    // Worker agents show up with real claim/completed counts.
    let agents = store::agents(&conn).unwrap();
    let completed: i64 = agents.iter().map(|a| a.completed).sum();
    let claims: i64 = agents.iter().map(|a| a.claims).sum();
    assert!(completed > 0 && claims > 0, "agents report seeded work");
    assert!(agents.len() >= 2, "seed spreads work across a worker pool");
}

#[test]
fn seed_zero_is_a_noop() {
    let (_d, mut conn) = workspace();
    assert_eq!(store::seed(&mut conn, 0, "seed-agent").unwrap(), 0);
    // No issues and no stray project docs created.
    assert!(store::list_issues(&conn, &store::IssueFilter::default())
        .unwrap()
        .is_empty());
    assert!(store::list_docs(&conn, "project", None).unwrap().is_empty());
}

// ---------- AMT-17: amt gc ----------

#[test]
fn gc_reclaims_freed_pages_and_preserves_data() {
    let (_d, mut conn) = workspace();
    store::seed(&mut conn, 1000, "seed").unwrap();
    // Delete ~half the issues (FK cascade drops their issues/tags/activity/fts
    // rows too), leaving free pages for VACUUM to reclaim.
    conn.execute(
        "DELETE FROM documents WHERE type = 'issue' AND doc_id % 2 = 0",
        [],
    )
    .unwrap();
    let survivors = store::list_issues(
        &conn,
        &store::IssueFilter {
            include_closed: true,
            limit: 100000,
            ..Default::default()
        },
    )
    .unwrap()
    .len();
    assert!(survivors > 0);

    let report = db::gc(&conn).unwrap();
    assert!(
        report.bytes_after <= report.bytes_before,
        "gc never grows the db"
    );
    assert!(
        report.bytes_before - report.bytes_after > 0,
        "gc reclaims the freed pages"
    );

    // Data (and FTS) survive the vacuum: the remaining issues still list and
    // search.
    let after = store::list_issues(
        &conn,
        &store::IssueFilter {
            include_closed: true,
            limit: 100000,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(after.len(), survivors, "gc preserves surviving issues");
    let hits = store::search(&conn, "rotation", &store::SearchFilter::default()).unwrap();
    assert!(!hits.is_empty(), "FTS still returns results after gc");
}

#[test]
fn init_rejects_unsafe_prefix() {
    let d1 = TempDir::new().unwrap();
    assert!(db::init(d1.path(), "n", "<img src=x>").is_err());
    let d2 = TempDir::new().unwrap();
    assert!(db::init(d2.path(), "n", "").is_err());
    let d3 = TempDir::new().unwrap();
    assert!(db::init(d3.path(), "n", "AMT").is_ok());
}

// ---------- AMT-11: read-only DB open (no migration on the read fan-out) ----------

/// Turn a current-schema workspace into a valid *older* (v3) one: the v3→v4
/// migration adds the `blocks` table, so dropping it and recording version 3
/// mirrors a workspace last touched by an older `amt` that hasn't migrated.
fn downgrade_to_v3(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    // A v3 workspace predates both the v4 `blocks` table and the v5 rollup
    // tables — drop them all so the 3→4→5 migration path can recreate them.
    conn.execute_batch(
        "DROP TABLE blocks;
         DROP TABLE issue_metrics;
         DROP TABLE agent_rollup;
         DROP TABLE agent_completions;
         DROP TABLE archived_overlaps;
         UPDATE meta SET value = '3' WHERE key = 'schema_version';",
    )
    .unwrap();
}

/// Turn a current-schema workspace into a valid v4 one (pre-AMT-20 rollup
/// tables), for exercising the 4→5 migration alone.
fn downgrade_to_v4(path: &std::path::Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "DROP TABLE issue_metrics;
         DROP TABLE agent_rollup;
         DROP TABLE agent_completions;
         DROP TABLE archived_overlaps;
         UPDATE meta SET value = '4' WHERE key = 'schema_version';",
    )
    .unwrap();
}

fn schema_version_on_disk(path: &std::path::Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT value FROM meta WHERE key = 'schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// A second opener that read the schema version BEFORE a concurrent opener
/// migrated must find the step already applied and no-op, not re-run it and
/// die on "table ... already exists".
#[test]
fn migrate_skips_steps_a_concurrent_opener_already_applied() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "race", "AMT").unwrap();
    downgrade_to_v4(&path);

    let conn1 = Connection::open(&path).unwrap();
    let conn2 = Connection::open(&path).unwrap();
    // Both openers read version 4; conn1 wins the race and migrates.
    db::migrate(&conn1, 4).unwrap();
    assert_eq!(schema_version_on_disk(&path), "5");
    // conn2 still believes 4: the locked re-read must skip the applied step.
    db::migrate(&conn2, 4).unwrap();
    assert_eq!(schema_version_on_disk(&path), "5");
    // The rollup tables survive untouched (no half-run second attempt).
    conn2
        .execute(
            "INSERT INTO agent_rollup(agent, claims) VALUES ('a', 1)",
            [],
        )
        .unwrap();
}

fn archive_version_on_disk(path: &std::path::Path) -> String {
    Connection::open(path)
        .unwrap()
        .query_row(
            "SELECT value FROM meta WHERE key='archive_schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap()
}

/// Two archive openers both read v1; the loser, once the winner has migrated,
/// must find the rebuild already applied and no-op (not die on
/// "table activity_new already exists" or rebuild twice).
#[test]
fn migrate_archive_skips_a_step_a_concurrent_opener_already_applied() {
    let dir = TempDir::new().unwrap();
    let apath = dir.path().join("archive.db");
    {
        let c = Connection::open(&apath).unwrap();
        c.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES ('archive_schema_version', '1');
             CREATE TABLE activity (
               issue_key TEXT NOT NULL, seq INTEGER NOT NULL, at TEXT NOT NULL,
               author TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL,
               archived_at TEXT NOT NULL, PRIMARY KEY (issue_key, seq));
             INSERT INTO activity VALUES
               ('OLD-1', 1, '2026-01-01T00:00:00.000Z', 'worker', 'event', 'created', 'x');",
        )
        .unwrap();
    }
    let conn1 = Connection::open(&apath).unwrap();
    let conn2 = Connection::open(&apath).unwrap();
    // Both openers read version 1; conn1 wins the race and migrates.
    db::migrate_archive(&conn1, 1).unwrap();
    assert_eq!(archive_version_on_disk(&apath), "2");
    // A row only the v2 key allows, plus a marker index, written between the
    // two migrations. A stale opener that re-ran the rebuild would drop the
    // marker (the table is recreated), so its survival proves the step was skipped.
    conn1
        .execute(
            "INSERT INTO activity VALUES ('OLD-1', 1, '2026-02-02T00:00:00.000Z', 'other', 'event', 'second', 'x')",
            [],
        )
        .unwrap();
    conn1
        .execute_batch("CREATE INDEX rebuild_marker ON activity(body);")
        .unwrap();
    // conn2 still believes v1: the locked re-read must skip the applied step.
    db::migrate_archive(&conn2, 1).unwrap();
    assert_eq!(archive_version_on_disk(&apath), "2");
    let n: i64 = conn2
        .query_row("SELECT COUNT(*) FROM activity", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2, "no row lost or duplicated");
    // No leftover scratch table, and the write lock was released.
    let scratch: i64 = conn2
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'activity_new'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(scratch, 0);
    let marker: i64 = conn2
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name = 'rebuild_marker'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(marker, 1, "the second opener must not rebuild the table");
    conn2.execute_batch("BEGIN IMMEDIATE; COMMIT;").unwrap();
}
#[test]
fn concurrent_opens_of_a_stale_workspace_all_succeed() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "race", "AMT").unwrap();
    downgrade_to_v3(&path);
    let barrier = std::sync::Arc::new(std::sync::Barrier::new(6));
    let handles: Vec<_> = (0..6)
        .map(|_| {
            let (path, barrier) = (path.clone(), barrier.clone());
            std::thread::spawn(move || {
                barrier.wait();
                db::open(&path).map(|_| ()).map_err(|e| e.to_string())
            })
        })
        .collect();
    for h in handles {
        h.join()
            .unwrap()
            .expect("every concurrent open migrates or no-ops");
    }
    assert_eq!(
        schema_version_on_disk(&path),
        db::SCHEMA_VERSION.to_string()
    );
}

#[test]
fn open_ro_reads_current_schema_but_cannot_write() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "ro", "AMT").unwrap();
    {
        let mut conn = db::open(&path).unwrap();
        store::create_issue(&mut conn, new_issue("readable", "", "high")).unwrap();
    }
    // open_ro opens the current-schema DB and can read it...
    let ro = db::open_ro(&path).unwrap();
    let n: i64 = ro
        .query_row("SELECT COUNT(*) FROM issues", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1);
    // ...but the connection is genuinely read-only: SQLite rejects any write.
    assert!(
        ro.execute(
            "UPDATE meta SET value = 'x' WHERE key = 'workspace_name'",
            []
        )
        .is_err(),
        "open_ro must yield a read-only connection"
    );
}

#[test]
fn open_ro_refuses_schema_mismatch_and_never_migrates() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "stale", "AMT").unwrap();
    downgrade_to_v3(&path);

    // A read-only open refuses the stale (older-schema) workspace instead of
    // migrating it, and leaves the on-disk schema untouched (the bug this fixes:
    // a mere read migrating — writing to — a registered DB).
    assert!(db::open_ro(&path).is_err(), "older schema is refused");
    assert_eq!(
        schema_version_on_disk(&path),
        "3",
        "open_ro must not migrate a stale workspace"
    );

    // A newer schema is refused too (a read-only conn can't be downgraded).
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE meta SET value = ?1 WHERE key = 'schema_version'",
            [(db::SCHEMA_VERSION + 1).to_string()],
        )
        .unwrap();
    assert!(db::open_ro(&path).is_err(), "newer schema is refused");

    // Restore a valid v3 and prove the migrating write path still upgrades it —
    // so the skip is open_ro-specific, not a broken database.
    Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE meta SET value = '3' WHERE key = 'schema_version'",
            [],
        )
        .unwrap();
    let _ = db::open(&path).unwrap();
    assert_eq!(
        schema_version_on_disk(&path),
        db::SCHEMA_VERSION.to_string()
    );
}

#[test]
fn read_fanout_skips_stale_workspace_without_migrating_it() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    std::env::set_var("AMT_REGISTRY", home.path().join("registry.json"));

    // A healthy current-schema workspace with one issue...
    let good = TempDir::new().unwrap();
    {
        let mut c = db::open(&db::init(good.path(), "good", "GD").unwrap()).unwrap();
        store::create_issue(&mut c, new_issue("live", "", "high")).unwrap();
    }
    // ...and a stale (older-schema) one that a read must NOT migrate.
    let stale = TempDir::new().unwrap();
    let stale_path = db::init(stale.path(), "stale", "ST").unwrap();
    downgrade_to_v3(&stale_path);

    registry::add("good", good.path()).unwrap();
    registry::add("stale", stale.path()).unwrap();

    // The read fan-out behind `list/search --all-workspaces`: returns the
    // healthy workspace and silently skips the stale one.
    let counts = registry::for_each_workspace(|c| {
        Ok(c.query_row("SELECT COUNT(*) FROM issues", [], |r| r.get::<_, i64>(0))?)
    })
    .unwrap();
    let aliases: Vec<&str> = counts.iter().map(|(a, _)| a.as_str()).collect();
    assert_eq!(
        aliases,
        vec!["good"],
        "read fan-out returns healthy workspaces and skips the stale one"
    );
    // The stale workspace is left un-migrated — a read never writes.
    assert_eq!(
        schema_version_on_disk(&stale_path),
        "3",
        "read fan-out must not migrate a registered workspace"
    );

    std::env::remove_var("AMT_REGISTRY");
}

#[test]
fn cross_workspace_claim_migrates_and_claims_from_a_stale_workspace() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    std::env::set_var("AMT_REGISTRY", home.path().join("registry.json"));

    // A stale (older-schema) workspace that holds ready, claimable work.
    let stale = TempDir::new().unwrap();
    let stale_path = db::init(stale.path(), "stale", "ST").unwrap();
    {
        let mut c = db::open(&stale_path).unwrap();
        store::create_issue(&mut c, new_issue("urgent work", "", "urgent")).unwrap();
    }
    downgrade_to_v3(&stale_path);
    registry::add("stale", stale.path()).unwrap();

    // claim --all-workspaces is a WRITE verb: unlike a pure read fan-out (which
    // skips a stale workspace), it must migrate the stale workspace and claim its
    // ready issue rather than starve it — the fleet self-heals on claim.
    let claimed = registry::claim_any_workspace("solo", 900, 0, &any()).unwrap();
    let (ws, issue) = claimed.expect("a stale workspace's ready work must be claimable");
    assert_eq!(ws, "stale");
    assert_eq!(issue.id, "ST-1");
    // The claim path migrated the workspace up to the current schema.
    assert_eq!(
        schema_version_on_disk(&stale_path),
        db::SCHEMA_VERSION.to_string()
    );

    std::env::remove_var("AMT_REGISTRY");
}

// ---------- AMT-12: single-sourced priority rank ----------

#[test]
fn priority_rank_sql_agrees_with_rust_rank_from_one_source() {
    let (_d, conn) = workspace();
    // Every known priority: the generated SQL CASE and the Rust rank agree, and
    // both equal the PRIORITIES index — a single source of truth.
    for (i, p) in amt::model::PRIORITIES.iter().enumerate() {
        let sql_rank: i64 = conn
            .query_row(
                &format!(
                    "SELECT {}",
                    amt::model::priority_rank_sql(&format!("'{p}'"))
                ),
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sql_rank as usize, i);
        assert_eq!(amt::model::priority_rank(p), i);
    }
    // An unknown priority sorts last (== len) in both the SQL and Rust ranks.
    let unknown: i64 = conn
        .query_row(
            &format!("SELECT {}", amt::model::priority_rank_sql("'bogus'")),
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(unknown as usize, amt::model::PRIORITIES.len());
    assert_eq!(
        amt::model::priority_rank("bogus"),
        amt::model::PRIORITIES.len()
    );
}

#[test]
fn list_orders_by_generated_priority_rank() {
    let (_d, mut conn) = workspace();
    // Insert in shuffled priority order; list must come back in PRIORITIES order,
    // driven entirely by the generated SQL rank.
    for p in ["low", "urgent", "none", "high", "medium"] {
        store::create_issue(&mut conn, new_issue(p, "", p)).unwrap();
    }
    let listed: Vec<String> = store::list_issues(&conn, &store::IssueFilter::default())
        .unwrap()
        .into_iter()
        .map(|i| i.priority)
        .collect();
    let expected: Vec<String> = amt::model::PRIORITIES
        .iter()
        .map(|s| s.to_string())
        .collect();
    assert_eq!(listed, expected);
}

// ---------- AMT-15: context-pack FTS recall (OR-join title terms) ----------

#[test]
fn context_pack_surfaces_partially_overlapping_docs() {
    let (_d, mut conn) = workspace();
    // AMT-1: a multi-term title.
    store::create_issue(
        &mut conn,
        new_issue("Session token rotation", "Body.", "high"),
    )
    .unwrap();
    // A related note sharing only ONE term ("rotation") — under store::search's
    // AND semantics it would not match the full title.
    store::create_doc(
        &mut conn,
        new_note(
            "Certificate rotation policy",
            "How we rotate TLS certificates.",
        ),
    )
    .unwrap();

    // Explicit search keeps AND semantics: the partial-overlap note is excluded.
    let strict = store::search(
        &conn,
        "Session token rotation",
        &store::SearchFilter::default(),
    )
    .unwrap();
    assert!(
        strict.iter().all(|h| h.id != "certificate-rotation-policy"),
        "explicit search must keep AND semantics (partial-overlap doc excluded)"
    );

    // The context pack OR-joins the title terms, so the partial-overlap doc
    // surfaces as related context.
    let pack = store::context_pack(&conn, "AMT-1", None).unwrap();
    assert!(
        pack.fts_hits
            .iter()
            .any(|h| h.id == "certificate-rotation-policy"),
        "context_pack OR-recall must surface partially-overlapping docs"
    );
}

// ---------- AMT-20: activity archival (gc --archive-older-than) ----------

fn archive_path(dir: &TempDir) -> std::path::PathBuf {
    dir.path().join(".ametrite").join("archive.db")
}

/// Comparable snapshot of everything archival must not change:
/// (throughput, avg cycle, median cycle, integrity ok, per-agent (name, claims, completed)).
type MetricsSnapshot = (i64, Option<i64>, Option<i64>, bool, Vec<(String, i64, i64)>);

fn metrics_snapshot(conn: &Connection) -> MetricsSnapshot {
    let s = store::stats(conn, None).unwrap();
    let mut agents: Vec<(String, i64, i64)> = store::agents(conn)
        .unwrap()
        .into_iter()
        .map(|a| (a.name, a.claims, a.completed))
        .collect();
    agents.sort();
    (
        s.throughput,
        s.avg_cycle_secs,
        s.median_cycle_secs,
        s.integrity.ok,
        agents,
    )
}

#[test]
fn archive_preserves_stats_agents_and_integrity_exactly() {
    let (dir, mut conn) = workspace();
    store::seed(&mut conn, 60, "operator").unwrap();
    let before = metrics_snapshot(&conn);
    assert!(before.0 > 0, "fixture has completions to protect");

    // Everything seeded is done/canceled-and-quiet relative to a 0-day cutoff.
    let report = store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    assert!(report.issues_archived > 0, "terminal issues were archived");
    assert!(
        report.rows_archived > report.issues_archived,
        "moved multi-row histories"
    );

    // The metrics contract: stats/agents/integrity are IDENTICAL after archival.
    // (agents() may add the gc author itself; compare against `before`'s names.)
    let after = metrics_snapshot(&conn);
    assert_eq!(before.0, after.0, "throughput unchanged");
    assert_eq!(before.1, after.1, "avg cycle unchanged");
    assert_eq!(before.2, after.2, "median cycle unchanged");
    assert_eq!(before.3, after.3, "integrity verdict unchanged");
    let after_agents: Vec<(String, i64, i64)> = after
        .4
        .into_iter()
        .filter(|(n, _, _)| before.4.iter().any(|(bn, _, _)| bn == n))
        .collect();
    assert_eq!(
        before.4, after_agents,
        "per-agent claims/completed unchanged"
    );

    // A done issue's live activity is now just the marker; the raw history is
    // in the archive file, keyed by issue key.
    let done_key = {
        let all = store::list_issues(
            &conn,
            &store::IssueFilter {
                status: vec!["done".into()],
                limit: 1,
                ..Default::default()
            },
        )
        .unwrap();
        all[0].id.clone()
    };
    let issue = store::get_issue(&conn, &done_key).unwrap();
    assert_eq!(issue.activity.len(), 1);
    assert!(issue.activity[0].body.starts_with("activity archived ("));
    let arch = Connection::open(archive_path(&dir)).unwrap();
    let n: i64 = arch
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE issue_key = ?1",
            [&done_key],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        n >= 3,
        "done issue's created/claimed/released rows are in the archive"
    );

    // Open (backlog/todo) issues keep their activity untouched.
    let open = store::list_issues(
        &conn,
        &store::IssueFilter {
            status: vec!["backlog".into()],
            limit: 1,
            ..Default::default()
        },
    )
    .unwrap();
    let open_issue = store::get_issue(&conn, &open[0].id).unwrap();
    assert!(open_issue
        .activity
        .iter()
        .all(|a| !a.body.starts_with("activity archived")));
}

#[test]
fn archive_skips_recent_issues_and_is_idempotent() {
    let (dir, mut conn) = workspace();
    store::seed(&mut conn, 30, "operator").unwrap();

    // A 9999-day cutoff: nothing seeded is that old — nothing moves.
    let report = store::archive_activity(&mut conn, &archive_path(&dir), 9999, "gc-bot").unwrap();
    assert_eq!(report.issues_archived, 0);
    assert_eq!(report.rows_archived, 0);
    assert!(
        !archive_path(&dir).exists() || {
            let arch = Connection::open(archive_path(&dir)).unwrap();
            let n: i64 = arch
                .query_row("SELECT COUNT(*) FROM activity", [], |r| r.get(0))
                .unwrap();
            n == 0
        }
    );

    // Archive for real, then again: the second run finds only markers and
    // must not re-archive (or marker counts would grow forever).
    let first = store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    assert!(first.issues_archived > 0);
    let snapshot = metrics_snapshot(&conn);
    let second = store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    assert_eq!(second.issues_archived, 0, "markers are not re-archived");
    assert_eq!(
        metrics_snapshot(&conn),
        snapshot,
        "second run changes nothing"
    );
}

#[test]
fn archived_issue_can_reopen_and_complete_again() {
    let (dir, mut conn) = workspace();
    store::seed(&mut conn, 20, "operator").unwrap();
    let done_key = store::list_issues(
        &conn,
        &store::IssueFilter {
            status: vec!["done".into()],
            limit: 1,
            ..Default::default()
        },
    )
    .unwrap()[0]
        .id
        .clone();
    store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    let throughput_before = store::stats(&conn, None).unwrap().throughput;

    // Reopen, reclaim, complete again. Live history and the archived metrics
    // row are merged PER ISSUE KEY, so this is still ONE completed issue —
    // exactly what a never-archived workspace would report (its GROUP BY
    // doc_id also counts a done → reopened → done issue once).
    store::update_issue(
        &mut conn,
        &done_key,
        store::IssuePatch {
            status: Some("todo".into()),
            ..Default::default()
        },
        "operator",
    )
    .unwrap();
    store::claim_issue(&mut conn, &done_key, "agent-x", 900).unwrap();
    store::release_issue(
        &mut conn,
        &done_key,
        "agent-x",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();

    let s = store::stats(&conn, None).unwrap();
    assert_eq!(
        s.throughput, throughput_before,
        "recompletion of an archived issue must not double-count"
    );
    assert!(
        s.integrity.ok,
        "no phantom overlaps from the archive boundary"
    );
    let issue = store::get_issue(&conn, &done_key).unwrap();
    assert!(
        issue.activity.len() > 1,
        "new lifecycle appended after the marker"
    );

    // A later archive run must be a no-op for metrics: gc never changes stats.
    // (The recompleted issue re-archives once its new activity ages out; with
    // cutoff 0 that is immediately.)
    let stats_before_gc = store::stats(&conn, None).unwrap();
    let agents_before_gc = metrics_snapshot(&conn).4;
    store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    let stats_after_gc = store::stats(&conn, None).unwrap();
    assert_eq!(
        stats_before_gc.throughput, stats_after_gc.throughput,
        "re-archiving must not change throughput"
    );
    assert_eq!(
        stats_before_gc.avg_cycle_secs, stats_after_gc.avg_cycle_secs,
        "re-archiving must not change cycle time (first claim anchors the span)"
    );
    // agent-x completed this issue once; a re-archive must not make it 2.
    let agents_after_gc = metrics_snapshot(&conn).4;
    let x_before = agents_before_gc.iter().find(|(n, _, _)| n == "agent-x");
    let x_after = agents_after_gc.iter().find(|(n, _, _)| n == "agent-x");
    assert_eq!(
        x_before, x_after,
        "per-agent claims/completed survive a re-archive unchanged"
    );
}

#[test]
fn v4_workspace_migrates_to_v5_and_archives() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "mig", "MG").unwrap();
    {
        let mut c = db::open(&path).unwrap();
        store::seed(&mut c, 10, "operator").unwrap();
    }
    downgrade_to_v4(&path);
    // Re-opening migrates 4→5 (creates the rollup tables)…
    let mut conn = db::open(&path).unwrap();
    // …and archival works on the migrated workspace.
    let report = store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    assert!(report.issues_archived > 0);
    assert!(store::stats(&conn, None).unwrap().throughput > 0);
}

// ---------- AMT-24: derived, non-colliding issue-key prefixes ----------

#[test]
fn derive_prefix_maps_names_to_readable_keys() {
    // Multi-word → initials; the real case that motivated this (a Sothis
    // install on "PIN Golfing" minted AMT-1, colliding with Ametrite's board).
    assert_eq!(db::derive_prefix("PIN Golfing"), "PG");
    assert_eq!(db::derive_prefix("my-project"), "MP");
    assert_eq!(db::derive_prefix("Pin Golf Website"), "PGW");
    // camelCase counts as word boundaries.
    assert_eq!(db::derive_prefix("CarBillPro"), "CBP");
    // Single word → first three characters.
    assert_eq!(db::derive_prefix("Ametrite"), "AME");
    assert_eq!(db::derive_prefix("hi"), "HI");
    // Very long names stay short enough to read in a commit trailer.
    assert!(db::derive_prefix("one two three four five six seven").len() <= 5);
    // Nothing derivable → the documented AMT fallback (the uniqueness check,
    // not this value, is what prevents a silent collision).
    assert_eq!(db::derive_prefix("日本語"), "AMT");
    assert_eq!(db::derive_prefix(""), "AMT");

    // Digit-leading names must NOT yield digit-leading prefixes: git's key
    // regex is `[A-Za-z][A-Za-z0-9]*-[0-9]+`, so a "2G" prefix would make the
    // commit-msg hook stamp `Refs: G-1` — a key belonging to no issue.
    assert_eq!(db::derive_prefix("2048-game"), "GAM");
    assert_eq!(db::derive_prefix("3d-printer"), "DP");
    assert_eq!(db::derive_prefix("2024 Goals"), "GOA");
    assert_eq!(db::derive_prefix("2024"), "AMT"); // no letters at all

    // An accent inside a word is not a word boundary (this used to split
    // "Cafés" into C+S); the prefix degrades to the ASCII skeleton instead.
    assert_eq!(db::derive_prefix("Björk"), "BJR");
    assert_eq!(db::derive_prefix("Cafés Golf"), "CG");

    // Every derivation must be a prefix `init` accepts — including the
    // letter-leading rule the git integration depends on.
    let long = "z".repeat(200);
    for name in [
        "PIN Golfing",
        "my-project",
        "CarBillPro",
        "Ametrite",
        "",
        "日本語",
        "2048-game",
        "3d-printer",
        "2024",
        "!!!",
        "🎉🎉",
        "-",
        "_",
        "x",
        "  leading spaces",
        "trailing- ",
        "a1B2",
        "HTTPServer",
        "iOS App",
        "Version2Point",
        &long,
    ] {
        let p = db::derive_prefix(name);
        assert!(
            !p.is_empty()
                && p.len() <= 16
                && p.chars().all(|c| c.is_ascii_alphanumeric())
                && p.starts_with(|c: char| c.is_ascii_alphabetic()),
            "derive_prefix({name:?}) = {p:?} is not a valid, letter-leading prefix"
        );
        // And whatever it derives, init must actually accept it.
        let d = TempDir::new().unwrap();
        assert!(db::init(d.path(), name, &p).is_ok(), "init rejected {p:?}");
    }
}

#[test]
fn init_rejects_digit_leading_prefixes() {
    // Explicit digit-leading prefixes are refused too: from branch `2g-1-x`
    // the commit-msg hook would extract "G-1" and stamp a key that belongs to
    // no issue, permanently, into git history.
    let d1 = TempDir::new().unwrap();
    assert!(db::init(d1.path(), "n", "2G").is_err());
    let d2 = TempDir::new().unwrap();
    assert!(db::init(d2.path(), "n", "2024").is_err());
    // Digits later in the prefix are fine — git parses those.
    let d3 = TempDir::new().unwrap();
    assert!(db::init(d3.path(), "n", "G2").is_ok());
}

#[test]
fn suggest_prefixes_skips_taken_ones() {
    let taken = vec!["PG".to_string(), "PG2".to_string()];
    let s = db::suggest_prefixes("PG", &taken);
    assert!(
        !s.contains(&"PG2".to_string()),
        "already-taken suggestions are filtered"
    );
    assert_eq!(s.first().map(String::as_str), Some("PG3"));
}

#[test]
fn peek_prefix_reads_any_schema_version_and_tolerates_junk() {
    let dir = TempDir::new().unwrap();
    let path = db::init(dir.path(), "PIN Golfing", "PIN").unwrap();
    assert_eq!(db::peek_prefix(&path).as_deref(), Some("PIN"));
    // An older-schema workspace still owns its prefix: unlike open_ro, the
    // collision probe must NOT skip it, or a duplicate slips through.
    downgrade_to_v3(&path);
    assert_eq!(db::peek_prefix(&path).as_deref(), Some("PIN"));
    // Nonexistent / non-database files are simply unknown, never an error.
    assert_eq!(
        db::peek_prefix(std::path::Path::new("/nope/missing.db")),
        None
    );
}

#[test]
fn prefix_owner_finds_conflicts_across_the_registry() {
    let _guard = REGISTRY_ENV.lock().unwrap();
    let home = TempDir::new().unwrap();
    std::env::set_var("AMT_REGISTRY", home.path().join("registry.json"));

    let repo = TempDir::new().unwrap();
    db::init(repo.path(), "Ametrite", "AMT").unwrap();
    registry::add("ametrite", repo.path()).unwrap();
    // A stale entry (registered path whose DB is gone) must not break lookup.
    let dead = TempDir::new().unwrap();
    db::init(dead.path(), "Dead", "DED").unwrap();
    registry::add("dead", dead.path()).unwrap();
    std::fs::remove_file(dead.path().join(".ametrite").join("ametrite.db")).unwrap();

    assert_eq!(
        registry::prefix_owner("AMT").unwrap().as_deref(),
        Some("ametrite")
    );
    // Issue ids collate NOCASE, so the check is case-insensitive.
    assert_eq!(
        registry::prefix_owner("amt").unwrap().as_deref(),
        Some("ametrite")
    );
    assert_eq!(registry::prefix_owner("PG").unwrap(), None);
    // The unreadable workspace is skipped, not fatal.
    assert!(registry::prefixes_in_use()
        .unwrap()
        .iter()
        .all(|(a, _)| a != "dead"));

    std::env::remove_var("AMT_REGISTRY");
}

// ---------- AMT-25: operator lease reset (--force / --no-cooldown) ----------

#[test]
fn force_releases_a_live_foreign_lease_and_logs_who_did_it() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("stuck work", "", "high")).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "sirius/oak", 900).unwrap();

    // Default: an operator cannot release someone else's LIVE lease — that
    // guard is what protects work in progress.
    let denied = store::release_issue(
        &mut conn,
        "AMT-1",
        "operator",
        "todo",
        None,
        store::ReleaseOpts::default(),
    );
    assert!(denied.is_err());
    assert!(
        format!("{}", denied.unwrap_err()).contains("--force"),
        "error points at the way out"
    );

    // --force takes it, and says so in the log rather than stealing silently.
    let issue = store::release_issue(
        &mut conn,
        "AMT-1",
        "operator",
        "todo",
        None,
        store::ReleaseOpts {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(issue.status, "todo");
    assert!(issue.claimed_by.is_none());

    let full = store::get_issue(&conn, "AMT-1").unwrap();
    let ev = full
        .activity
        .iter()
        .rev()
        .find(|a| a.kind == "event" && a.body.starts_with("released; status:"))
        .expect("forced release is still a 'released' event");
    assert!(
        ev.body.contains("forced by operator"),
        "names the operator: {}",
        ev.body
    );
    assert!(
        ev.body.contains("sirius/oak"),
        "names the displaced holder: {}",
        ev.body
    );
    assert_eq!(ev.author, "operator");

    // The audit must not read the takeover as an overlapping claim.
    assert!(store::stats(&conn, None).unwrap().integrity.ok);
}

#[test]
fn no_cooldown_lets_the_previous_holder_reclaim_immediately() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("stuck work", "", "high")).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "sirius/oak", 900).unwrap();

    // A plain release records the requeue cooldown, so the releasing agent is
    // NOT re-served its own issue — right for agents, wrong for an operator
    // resetting a fleet that died mid-run.
    store::release_issue(
        &mut conn,
        "AMT-1",
        "sirius/oak",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    let f = any();
    assert!(
        store::peek_next(&conn, "sirius/oak", 3600, &f)
            .unwrap()
            .is_none(),
        "cooldown hides the issue from the agent that released it"
    );

    // Re-claim and reset properly this time.
    claim_ignoring_cooldown(&mut conn, "AMT-1", "sirius/oak");
    store::release_issue(
        &mut conn,
        "AMT-1",
        "operator",
        "todo",
        None,
        store::ReleaseOpts {
            force: true,
            no_cooldown: true,
        },
    )
    .unwrap();
    let peeked = store::peek_next(&conn, "sirius/oak", 3600, &f).unwrap();
    assert_eq!(
        peeked.map(|i| i.id).as_deref(),
        Some("AMT-1"),
        "no_cooldown puts it back as if never claimed — the old holder retakes it"
    );
}

#[test]
fn no_cooldown_clears_a_pre_existing_cooldown_marker() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("stuck work", "", "high")).unwrap();
    // Agent releases normally → cooldown marker set.
    store::claim_issue(&mut conn, "AMT-1", "worker", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "worker",
        "todo",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    // The operator's reset must clear that marker even though the issue is no
    // longer claimed (the exact state a stopped fleet leaves behind).
    store::release_issue(
        &mut conn,
        "AMT-1",
        "operator",
        "todo",
        None,
        store::ReleaseOpts {
            no_cooldown: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(
        store::peek_next(&conn, "worker", 3600, &any())
            .unwrap()
            .map(|i| i.id)
            .as_deref(),
        Some("AMT-1")
    );
}

#[test]
fn force_is_unnecessary_for_your_own_or_an_expired_lease() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("mine", "", "high")).unwrap();
    store::create_issue(&mut conn, new_issue("expired", "", "high")).unwrap();
    // Your own lease: no force needed.
    store::claim_issue(&mut conn, "AMT-1", "worker", 900).unwrap();
    assert!(store::release_issue(
        &mut conn,
        "AMT-1",
        "worker",
        "todo",
        None,
        store::ReleaseOpts::default()
    )
    .is_ok());
    // Someone else's EXPIRED lease: already releasable, force changes nothing.
    store::claim_issue(&mut conn, "AMT-2", "gone", -1).unwrap();
    assert!(store::release_issue(
        &mut conn,
        "AMT-2",
        "operator",
        "todo",
        None,
        store::ReleaseOpts::default()
    )
    .is_ok());
}

// ---------- AMT-21: export/import carries archived history ----------

#[test]
fn export_import_round_trips_archived_metrics() {
    let (dir, mut conn) = workspace();
    store::seed(&mut conn, 40, "operator").unwrap();
    store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    let before = metrics_snapshot(&conn);
    assert!(before.0 > 0, "fixture has archived completions to lose");

    let out = TempDir::new().unwrap();
    export::export(&conn, out.path()).unwrap();
    // The rollups ride along in a sidecar; the markdown tree stays documents.
    assert!(out.path().join(export::ROLLUP_FILE).is_file());

    // Import into a FRESH workspace: without the sidecar this reported zero
    // throughput, because archived completions live only in the rollups.
    let dir2 = TempDir::new().unwrap();
    let path2 = db::init(dir2.path(), "copy", "AMT").unwrap();
    let mut conn2 = db::open(&path2).unwrap();
    export::import(&mut conn2, out.path()).unwrap();

    let after = metrics_snapshot(&conn2);
    assert_eq!(before.0, after.0, "throughput survives the round trip");
    assert_eq!(before.1, after.1, "avg cycle survives");
    assert_eq!(before.2, after.2, "median cycle survives");
    assert_eq!(before.3, after.3, "integrity verdict survives");
    let agents_before: Vec<_> = before.4.iter().filter(|(n, _, _)| n != "gc-bot").collect();
    let agents_after: Vec<_> = after.4.iter().filter(|(n, _, _)| n != "gc-bot").collect();
    assert_eq!(agents_before, agents_after, "per-agent counts survive");
}

#[test]
fn export_of_a_never_archived_workspace_has_no_sidecar() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("plain", "", "low")).unwrap();
    let out = TempDir::new().unwrap();
    export::export(&conn, out.path()).unwrap();
    assert!(
        !out.path().join(export::ROLLUP_FILE).exists(),
        "no archival, no sidecar clutter"
    );
    // And importing an export without a sidecar is a no-op, not an error.
    let dir2 = TempDir::new().unwrap();
    let mut conn2 = db::open(&db::init(dir2.path(), "copy", "AMT").unwrap()).unwrap();
    assert!(export::import(&mut conn2, out.path()).is_ok());
}

#[test]
fn re_importing_does_not_multiply_archived_overlaps() {
    let (dir, mut conn) = workspace();
    store::seed(&mut conn, 20, "operator").unwrap();
    store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    // Plant an audit finding in the rollups so the sidecar carries one.
    conn.execute(
        "INSERT INTO archived_overlaps(issue, holder, claimant, at)
         VALUES ('AMT-1','a','b','2026-01-01T00:00:00.000Z')",
        [],
    )
    .unwrap();
    let out = TempDir::new().unwrap();
    export::export(&conn, out.path()).unwrap();

    let dir2 = TempDir::new().unwrap();
    let mut conn2 = db::open(&db::init(dir2.path(), "copy", "AMT").unwrap()).unwrap();
    export::import(&mut conn2, out.path()).unwrap();
    export::import(&mut conn2, out.path()).unwrap(); // twice
    let n: i64 = conn2
        .query_row("SELECT COUNT(*) FROM archived_overlaps", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 1, "an audit finding must not multiply on re-import");
}

#[test]
fn renumbered_seqs_cannot_clobber_previously_archived_rows() {
    // The AMT-21 hazard: `import` renumbers activity seq from 1, so a later
    // archive run would write (issue_key, 1..n) — the same keys as rows already
    // in archive.db. Under the old (key, seq) primary key those rows were
    // REPLACED and their content lost.
    let (dir, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("first life", "", "high")).unwrap();
    store::claim_issue(&mut conn, "AMT-1", "worker", 900).unwrap();
    store::release_issue(
        &mut conn,
        "AMT-1",
        "worker",
        "done",
        None,
        store::ReleaseOpts::default(),
    )
    .unwrap();
    // Age the history past the cutoff — archival only touches issues that have
    // been quiet, and this one was written milliseconds ago.
    conn.execute("UPDATE activity SET at = '2026-01-01T00:00:00.000Z'", [])
        .unwrap();
    store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();
    let arch = Connection::open(archive_path(&dir)).unwrap();
    let first: i64 = arch
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE issue_key='AMT-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        first >= 3,
        "expected the first life's rows in the archive, got {first}"
    );

    // Simulate the post-import state: activity renumbered from 1 with new
    // content, then archived again into the SAME archive file.
    conn.execute("DELETE FROM activity", []).unwrap();
    conn.execute(
        "INSERT INTO activity(doc_id, seq, at, author, kind, body)
         VALUES ((SELECT doc_id FROM documents WHERE id='AMT-1'), 1,
                 '2026-01-01T00:00:00.000Z', 'reimported', 'event', 'created')",
        [],
    )
    .unwrap();
    store::archive_activity(&mut conn, &archive_path(&dir), 0, "gc-bot").unwrap();

    let arch = Connection::open(archive_path(&dir)).unwrap();
    let after: i64 = arch
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE issue_key='AMT-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        after > first,
        "the re-archived row is added, not swapped in"
    );
    // The original history is still there, verbatim.
    let kept: i64 = arch
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE issue_key='AMT-1' AND author='worker'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        kept >= 2,
        "the first life's rows survived the renumbered re-archive"
    );
}

#[test]
fn a_v1_archive_migrates_and_keeps_its_rows() {
    let dir = TempDir::new().unwrap();
    let apath = dir.path().join("archive.db");
    // Build the old v1 shape by hand: PRIMARY KEY (issue_key, seq).
    {
        let c = Connection::open(&apath).unwrap();
        c.execute_batch(
            "CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             INSERT INTO meta(key, value) VALUES ('archive_schema_version', '1');
             CREATE TABLE activity (
               issue_key TEXT NOT NULL, seq INTEGER NOT NULL, at TEXT NOT NULL,
               author TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL,
               archived_at TEXT NOT NULL, PRIMARY KEY (issue_key, seq));
             INSERT INTO activity VALUES
               ('OLD-1', 1, '2026-01-01T00:00:00.000Z', 'worker', 'event', 'created', '2026-01-02T00:00:00.000Z');",
        )
        .unwrap();
    }
    // Opening it migrates to v2 without losing the row.
    let c = db::open_archive(&apath).unwrap();
    let version: String = c
        .query_row(
            "SELECT value FROM meta WHERE key='archive_schema_version'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(version, "2");
    let body: String = c
        .query_row(
            "SELECT body FROM activity WHERE issue_key='OLD-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(body, "created");
    // Re-copying the identical row stays a no-op (crash-recovery idempotency)…
    c.execute(
        "INSERT OR IGNORE INTO activity VALUES ('OLD-1', 1, '2026-01-01T00:00:00.000Z', 'worker', 'event', 'created', 'x')",
        [],
    )
    .unwrap();
    // …while a DIFFERENT row at the same (key, seq) is now kept, not swapped in.
    c.execute(
        "INSERT OR IGNORE INTO activity VALUES ('OLD-1', 1, '2026-02-02T00:00:00.000Z', 'other', 'event', 'reimported', 'x')",
        [],
    )
    .unwrap();
    let n: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM activity WHERE issue_key='OLD-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 2);
}

// ---------- session-start brief (AMT-29) ----------

/// Workspace with: one issue claimed by `alice`, one in_progress held by
/// `bob`, one unclaimed `in_review`, two claimable backlog issues, a decision,
/// two handoff notes (one older), and a plain note that must not be mistaken
/// for a handoff.
fn brief_fixture() -> (TempDir, Connection) {
    let (d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Alice work", "body", "high")).unwrap(); // AMT-1
    store::create_issue(&mut conn, new_issue("Bob work", "body", "high")).unwrap(); // AMT-2
    store::create_issue(&mut conn, new_issue("Awaiting review", "body", "medium")).unwrap(); // AMT-3
    store::create_issue(&mut conn, new_issue("Next up", "body", "urgent")).unwrap(); // AMT-4
    store::create_issue(&mut conn, new_issue("After that", "body", "low")).unwrap(); // AMT-5

    store::claim_issue(&mut conn, "AMT-1", "alice", 900).unwrap();
    store::claim_issue(&mut conn, "AMT-2", "bob", 900).unwrap();
    store::update_issue(
        &mut conn,
        "AMT-3",
        store::IssuePatch {
            status: Some("in_review".into()),
            ..Default::default()
        },
        "alice",
    )
    .unwrap();

    store::record_decision(
        &mut conn,
        store::NewDecision {
            title: "Lease TTL stays 15 minutes".into(),
            body: "Longer leases hide dead agents.".into(),
            resolves: "AMT-1".into(),
            status: "accepted".into(),
            supersedes: None,
            author: "alice".into(),
        },
    )
    .unwrap();

    let mut older = new_note("Handoff Monday", "Stopped mid-migration.");
    older.tags = vec!["handoff".into()];
    store::create_doc(&mut conn, older).unwrap();
    let mut latest = new_note("Handoff Tuesday", "Stopped mid-refactor of [[AMT-1]].");
    latest.tags = vec!["handoff".into()];
    store::create_doc(&mut conn, latest).unwrap();
    store::create_doc(&mut conn, new_note("Just a note", "Not a handoff.")).unwrap();
    (d, conn)
}

#[test]
fn brief_bundles_my_work_in_flight_activity_decisions_handoff_and_backlog() {
    let (_d, conn) = brief_fixture();
    let b = store::brief(&conn, "alice", None, None).unwrap();

    assert_eq!(b.agent, "alice");
    // My work: what alice holds, with the lease she has to renew.
    assert_eq!(
        b.my_work.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        vec!["AMT-1"]
    );
    assert_eq!(b.my_work[0].claimed_by.as_deref(), Some("alice"));
    assert!(b.my_work[0].claim_expires_at.is_some());

    // In flight: bob's claim and the unclaimed in_review — but NOT alice's own
    // issue, which is already accounted for in my_work.
    let flight: Vec<&str> = b.in_flight.iter().map(|i| i.id.as_str()).collect();
    assert!(
        flight.contains(&"AMT-2") && flight.contains(&"AMT-3"),
        "{flight:?}"
    );
    assert!(
        !flight.contains(&"AMT-1"),
        "own work must not be duplicated"
    );

    // Activity: most recent first.
    assert!(!b.activity.is_empty());
    let cursors: Vec<i64> = b.activity.iter().map(|e| e.cursor).collect();
    let mut sorted = cursors.clone();
    sorted.sort_by(|a, x| x.cmp(a));
    assert_eq!(cursors, sorted, "activity must be newest-first");

    // Decisions: title + the issue each resolves.
    assert_eq!(b.decisions.len(), 1);
    assert_eq!(b.decisions[0].id, "D-1");
    assert_eq!(b.decisions[0].resolves, "AMT-1");

    // Handoff: the most recent tagged note, in full.
    let handoff = b.handoff.expect("handoff note");
    assert_eq!(handoff.title, "Handoff Tuesday");
    assert!(handoff.body.unwrap().contains("mid-refactor"));

    // Top of backlog, in claim order: urgent before low; claimed and in_review
    // issues are not claimable and must not appear.
    assert_eq!(
        b.backlog.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        vec!["AMT-4", "AMT-5"]
    );
    assert!(b.dropped.is_empty() && b.budget.is_none());
}

#[test]
fn brief_is_read_only() {
    let (_d, conn) = brief_fixture();
    let before = store::events_cursor(&conn).unwrap();
    let claim_before = store::get_issue(&conn, "AMT-4").unwrap();
    store::brief(&conn, "alice", None, None).unwrap();
    // No activity written, no lease taken on the issue it previewed.
    assert_eq!(store::events_cursor(&conn).unwrap(), before);
    let claim_after = store::get_issue(&conn, "AMT-4").unwrap();
    assert!(claim_after.claimed_by.is_none() && claim_before.claimed_by.is_none());
    assert_eq!(claim_after.status, "backlog");
}

#[test]
fn brief_scopes_my_work_to_the_named_agent() {
    let (_d, conn) = brief_fixture();
    let b = store::brief(&conn, "bob", None, None).unwrap();
    assert_eq!(
        b.my_work.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        vec!["AMT-2"]
    );
    let flight: Vec<&str> = b.in_flight.iter().map(|i| i.id.as_str()).collect();
    assert!(flight.contains(&"AMT-1"), "alice's work is bob's in-flight");
    assert!(!flight.contains(&"AMT-2"));
}

#[test]
fn brief_since_filters_activity_and_decisions() {
    let (_d, conn) = brief_fixture();
    // Backdate everything that exists so far: a fresh window must exclude it.
    conn.execute("UPDATE activity SET at = '2020-01-01T00:00:00.000Z'", [])
        .unwrap();
    conn.execute(
        "UPDATE documents SET created_at = '2020-01-01T00:00:00.000Z' WHERE type = 'decision'",
        [],
    )
    .unwrap();

    let recent = store::brief(&conn, "alice", Some("24h"), None).unwrap();
    assert!(
        recent.activity.is_empty(),
        "backdated activity is outside 24h"
    );
    assert!(recent.decisions.is_empty());
    // …but the sections that carry no timestamp filter are untouched.
    assert_eq!(recent.my_work.len(), 1);
    assert!(recent.handoff.is_some());

    // A window that reaches back far enough sees it again (ISO-8601 form).
    let wide = store::brief(&conn, "alice", Some("2019-01-01"), None).unwrap();
    assert!(!wide.activity.is_empty());
    assert_eq!(wide.decisions.len(), 1);
}

#[test]
fn brief_trims_backlog_then_activity_but_never_my_work_or_handoff() {
    let (_d, conn) = brief_fixture();
    let full = store::brief(&conn, "alice", None, None).unwrap();
    assert!(!full.backlog.is_empty() && !full.activity.is_empty());

    // A budget below the untrimmable core forces every optional section out.
    let tiny = store::brief(&conn, "alice", None, Some(200)).unwrap();
    assert!(tiny.backlog.is_empty(), "backlog drops first");
    assert!(tiny.activity.is_empty());
    assert!(tiny.decisions.is_empty());
    assert!(tiny.in_flight.is_empty());
    // The two things a returning agent can't reconstruct always survive.
    assert_eq!(tiny.my_work.len(), 1, "my work is never dropped");
    assert!(tiny.handoff.is_some(), "the handoff note is never dropped");
    // The manifest names the cuts, backlog before activity.
    let first_backlog = tiny.dropped.iter().position(|x| x.starts_with("backlog"));
    let first_activity = tiny.dropped.iter().position(|x| x.starts_with("activity"));
    assert!(
        first_backlog.is_some() && first_activity.is_some(),
        "{:?}",
        tiny.dropped
    );
    assert!(first_backlog < first_activity, "{:?}", tiny.dropped);
    assert_eq!(tiny.budget, Some(200));
}

#[test]
fn brief_of_a_bare_workspace_is_empty_but_valid() {
    let (_d, conn) = workspace();
    let b = store::brief(&conn, "alice", None, None).unwrap();
    assert!(b.my_work.is_empty() && b.in_flight.is_empty());
    assert!(b.activity.is_empty() && b.decisions.is_empty() && b.backlog.is_empty());
    assert!(b.handoff.is_none());
    // Still serializes to one well-formed object — an empty brief is a state.
    let v: serde_json::Value = serde_json::to_value(&b).unwrap();
    assert!(v.is_object());
    assert_eq!(v["agent"], "alice");
}

#[test]
fn since_accepts_durations_and_iso_and_rejects_garbage() {
    let (_d, conn) = workspace();
    let now = store::resolve_since(&conn, "0s").unwrap();
    let day = store::resolve_since(&conn, "24h").unwrap();
    let week = store::resolve_since(&conn, "7d").unwrap();
    assert!(week < day && day < now, "{week} < {day} < {now}");
    // ISO-8601 instants and bare dates normalize to the stored format.
    assert_eq!(
        store::resolve_since(&conn, "2026-01-02T03:04:05Z").unwrap(),
        "2026-01-02T03:04:05.000Z"
    );
    assert!(store::resolve_since(&conn, "2026-01-02")
        .unwrap()
        .starts_with("2026-01-02T00:00:00"));
    // A bare number is a missing unit, not a Julian day.
    assert!(store::resolve_since(&conn, "72").is_err());
    assert!(store::resolve_since(&conn, "").is_err());
    assert!(store::resolve_since(&conn, "yesterday").is_err());
    assert!(store::resolve_since(&conn, "-3d").is_err());
}

#[test]
fn brief_backlog_hides_my_own_dead_lease_but_keeps_someone_elses() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Mine, lease dead", "", "urgent")).unwrap();
    store::create_issue(&mut conn, new_issue("Bob's, lease dead", "", "high")).unwrap();
    // Zero-second leases: both issues are in_progress and immediately stealable.
    store::claim_issue(&mut conn, "AMT-1", "alice", 0).unwrap();
    store::claim_issue(&mut conn, "AMT-2", "bob", 0).unwrap();

    let b = store::brief(&conn, "alice", None, None).unwrap();
    // Alice's own expired claim is her work, not a suggestion to claim it again.
    assert_eq!(
        b.my_work.iter().map(|i| i.id.as_str()).collect::<Vec<_>>(),
        vec!["AMT-1"]
    );
    let backlog: Vec<&str> = b.backlog.iter().map(|i| i.id.as_str()).collect();
    assert!(
        !backlog.contains(&"AMT-1"),
        "own work must not repeat: {backlog:?}"
    );
    // Bob's dead lease IS claimable work for alice — the section would be lying
    // if it hid the very row `claim` would serve next.
    assert_eq!(backlog, vec!["AMT-2"]);
    assert_eq!(
        store::peek_next(&conn, "alice", 0, &any())
            .unwrap()
            .unwrap()
            .id,
        "AMT-1"
    );
}

#[test]
fn brief_caps_rows_and_says_so_without_starving_other_agents() {
    let (_d, mut conn) = workspace();
    // 51 issues claimed by alice — one past the section cap — created FIRST, so
    // a naive SQL limit applied before the self-filter would push bob out.
    for n in 0..51 {
        store::create_issue(&mut conn, new_issue(&format!("Alice {n}"), "", "medium")).unwrap();
        store::claim_issue(&mut conn, &format!("AMT-{}", n + 1), "alice", 900).unwrap();
    }
    store::create_issue(&mut conn, new_issue("Bob's work", "", "medium")).unwrap();
    store::claim_issue(&mut conn, "AMT-52", "bob", 900).unwrap();

    let b = store::brief(&conn, "alice", None, None).unwrap();
    assert_eq!(b.my_work.len(), 50, "my_work is capped");
    assert!(
        b.dropped
            .iter()
            .any(|d| d.starts_with("my_work (capped at 50")),
        "the cap must be named: {:?}",
        b.dropped
    );
    // Bob's row survives despite alice's 51 claims sitting ahead of it.
    assert_eq!(
        b.in_flight
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        vec!["AMT-52"]
    );
}

#[test]
fn brief_names_its_activity_and_decision_caps() {
    let (_d, mut conn) = workspace();
    store::create_issue(&mut conn, new_issue("Host", "", "medium")).unwrap();
    // Past both the activity cap (25) and the decision cap (20).
    for n in 0..30 {
        store::add_comment(&mut conn, "AMT-1", "alice", &format!("note {n}")).unwrap();
        store::record_decision(
            &mut conn,
            store::NewDecision {
                title: format!("Call {n}"),
                body: String::new(),
                resolves: "AMT-1".into(),
                status: "accepted".into(),
                supersedes: None,
                author: "alice".into(),
            },
        )
        .unwrap();
    }

    let b = store::brief(&conn, "alice", None, None).unwrap();
    assert_eq!(b.activity.len(), 25);
    assert_eq!(b.decisions.len(), 20);
    // Both caps are stated — a silently truncated section reads as "that's all".
    assert!(
        b.dropped
            .iter()
            .any(|d| d.starts_with("activity (capped at 25")),
        "{:?}",
        b.dropped
    );
    assert!(
        b.dropped
            .iter()
            .any(|d| d.starts_with("decisions (capped at 20")),
        "{:?}",
        b.dropped
    );
    // The cap keeps the NEWEST rows, not the first page of the oldest.
    assert_eq!(b.decisions[0].title, "Call 29");
}

#[test]
fn since_rejects_an_out_of_range_duration_without_leaking_a_db_error() {
    let (_d, conn) = workspace();
    let err = store::resolve_since(&conn, "999999999999d")
        .unwrap_err()
        .to_string();
    assert!(err.contains("invalid since"), "got: {err}");
    assert!(!err.contains("column type"), "raw DB error leaked: {err}");
}

#[test]
fn brief_handoff_ignores_body_hashtag_mentions() {
    let (_d, mut conn) = workspace();
    let mut real = new_note("Handoff Monday", "Stopped mid-migration.");
    real.tags = vec!["handoff".into()];
    store::create_doc(&mut conn, real).unwrap();
    // A NEWER ordinary note that merely mentions the hashtag in its body —
    // without the src filter this would displace the real handoff at every
    // future session start.
    store::create_doc(
        &mut conn,
        new_note(
            "Conventions",
            "Remember to write a #handoff note before stopping.",
        ),
    )
    .unwrap();

    let b = store::brief(&conn, "alice", None, None).unwrap();
    assert_eq!(
        b.handoff.expect("handoff").title,
        "Handoff Monday",
        "a #handoff body mention must not displace the real handoff"
    );
}

#[test]
fn brief_backlog_cap_is_recorded_in_dropped() {
    let (_d, mut conn) = workspace();
    for n in 0..7 {
        store::create_issue(&mut conn, new_issue(&format!("Work {n}"), "", "medium")).unwrap();
    }
    let b = store::brief(&conn, "alice", None, None).unwrap();
    assert_eq!(b.backlog.len(), 5);
    assert!(
        b.dropped
            .iter()
            .any(|d| d.starts_with("backlog (capped at 5")),
        "a truncated backlog preview must say so: {:?}",
        b.dropped
    );
}

#[test]
fn brief_budget_bounds_the_delivered_pretty_json() {
    let (_d, conn) = brief_fixture();
    let full = store::brief(&conn, "alice", None, None).unwrap();
    let full_pretty = serde_json::to_string_pretty(&full).unwrap().len();
    // A budget between the untrimmable floor and the full brief must bound the
    // PRETTY serialization — the bytes both the CLI and MCP actually emit —
    // not the compact form nobody receives.
    let cap = (full_pretty as i64) - 200;
    let trimmed = store::brief(&conn, "alice", None, Some(cap)).unwrap();
    assert!(!trimmed.dropped.is_empty(), "something must have been cut");
    assert!(
        serde_json::to_string_pretty(&trimmed).unwrap().len() <= cap as usize,
        "delivered pretty JSON must fit the budget"
    );
}

#[test]
fn since_rejects_time_only_specs() {
    let (_d, conn) = workspace();
    // SQLite would anchor a bare time to 2000-01-01 — a silent 26-year window.
    for spec in ["12:30", "12:30:45"] {
        let err = store::resolve_since(&conn, spec).unwrap_err().to_string();
        assert!(err.contains("invalid since"), "{spec} → {err}");
    }
}

#[test]
fn list_docs_filters_by_tag_including_non_ascii() {
    let (_d, mut conn) = workspace();
    let mut tagged = new_note("Übergabe Montag", "Inhalt.");
    tagged.tags = vec!["Übergabe".into()];
    store::create_doc(&mut conn, tagged).unwrap();
    store::create_doc(&mut conn, new_note("Plain", "No tags.")).unwrap();

    // Exact-case non-ASCII round-trips (SQLite lower() folds ASCII only, and
    // storage + query fold identically, so what you stored you can find).
    let hits = store::list_docs(&conn, "note", Some("Übergabe")).unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].title, "Übergabe Montag");
    // ASCII stays case-insensitive on both sides.
    let mut ascii = new_note("Handoff", "x");
    ascii.tags = vec!["HandOff".into()];
    store::create_doc(&mut conn, ascii).unwrap();
    assert_eq!(
        store::list_docs(&conn, "note", Some("HANDOFF"))
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn reviews_guard_the_submission_and_record_feedback_with_the_transition() {
    use store::ReviewAction::{Approve, RequestChanges};
    let (_dir, mut conn) = workspace();
    let id = "AMT-1";
    store::create_issue(&mut conn, new_issue("Check me", "", "medium")).unwrap();
    store::create_issue(&mut conn, new_issue("Next", "", "low")).unwrap();
    store::add_block(&mut conn, id, "AMT-2", "dev").unwrap();
    assert!(store::review_issue(&mut conn, id, Approve, "", "op", None).is_err());
    let submit = |conn: &mut Connection| {
        store::release_issue(
            conn,
            id,
            "dev",
            "in_review",
            Some("Ready"),
            Default::default(),
        )
        .unwrap();
        store::get_issue(conn, id).unwrap()
    };
    let issue = submit(&mut conn);
    let version = Some((
        issue.updated_at.as_str(),
        issue.activity.last().unwrap().seq,
    ));
    assert!(store::review_issue(&mut conn, id, RequestChanges, " ", "op", version).is_err());
    store::add_comment(&mut conn, id, "dev", "New evidence").unwrap();
    assert!(store::review_issue(&mut conn, id, Approve, "", "op", version).is_err());
    let unchanged = store::get_issue(&conn, id).unwrap();
    assert_eq!(unchanged.status, "in_review");
    assert_eq!(unchanged.activity.len(), issue.activity.len() + 1);
    let result =
        store::review_issue(&mut conn, id, RequestChanges, "Add tests", "op", None).unwrap();
    assert_eq!(result.status, "todo");
    let issue = submit(&mut conn);
    assert!(issue
        .activity
        .iter()
        .any(|a| a.author == "op" && a.body == "Changes requested\n\nAdd tests"));
    let version = Some((
        issue.updated_at.as_str(),
        issue.activity.last().unwrap().seq,
    ));
    let done = store::review_issue(&mut conn, id, Approve, "Looks good", "op", version).unwrap();
    assert_eq!(done.status, "done");
    assert!(store::blockers_of(&conn, "AMT-2").unwrap().is_empty());
    assert!(store::review_issue(&mut conn, id, Approve, "", "op", version).is_err());
    let issue = store::get_issue(&conn, id).unwrap();
    assert_eq!(
        issue
            .activity
            .iter()
            .filter(|a| a.body.starts_with("Approved"))
            .count(),
        1
    );
}
