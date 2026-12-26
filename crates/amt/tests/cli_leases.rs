//! CLI-level tests for leases and atomic dependency changes.
//! A refused command must never leave behind edges that block claims.
//!
//! Every run passes `AMT_REGISTRY` as a CHILD-process env var, so these tests
//! never touch the developer's real `~/.ametrite/registry.json`.

use std::path::Path;
use std::process::{Command, Output};
use tempfile::TempDir;

fn amt_as(dir: &Path, registry: &Path, agent: &str, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_amt"))
        .current_dir(dir)
        .env("AMT_REGISTRY", registry)
        .env("AMT_AGENT", agent)
        .args(args)
        .output()
        .expect("run amt")
}

#[test]
fn a_refused_status_change_leaves_no_dependency_edge() {
    let root = TempDir::new().unwrap();
    let reg = root.path().join("registry.json");
    let repo = root.path().join("lease-test");
    std::fs::create_dir_all(&repo).unwrap();
    let ok = |o: Output| assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    ok(amt_as(
        &repo,
        &reg,
        "op",
        &["init", "--name", "Lease", "--prefix", "LS"],
    ));
    ok(amt_as(
        &repo,
        &reg,
        "op",
        &["issue", "create", "--title", "Held"],
    ));
    ok(amt_as(
        &repo,
        &reg,
        "op",
        &["issue", "create", "--title", "Other"],
    ));
    ok(amt_as(&repo, &reg, "alice", &["claim", "--issue", "LS-1"]));

    let refused = amt_as(
        &repo,
        &reg,
        "bob",
        &[
            "issue", "update", "LS-1", "--status", "done", "--blocks", "LS-2",
        ],
    );
    assert!(!refused.status.success());
    let err = String::from_utf8_lossy(&refused.stderr);
    assert!(err.contains("claimed by alice"), "{err}");

    let deps = amt_as(&repo, &reg, "op", &["dep", "list", "LS-1", "--json"]);
    let v: serde_json::Value = serde_json::from_slice(&deps.stdout).unwrap();
    assert!(
        v["blocks"].as_array().is_none_or(|b| b.is_empty()),
        "no edge committed: {v}"
    );

    // The holder may; the operator may with --force.
    ok(amt_as(
        &repo,
        &reg,
        "op",
        &[
            "issue",
            "update",
            "LS-1",
            "--status",
            "in_review",
            "--force",
        ],
    ));
}

#[test]
fn failed_issue_writes_roll_back_dependencies_and_activity() {
    let root = TempDir::new().unwrap();
    let reg = root.path().join("registry.json");
    let run = |args: &[&str]| amt_as(root.path(), &reg, "op", args);
    let ok = |args: &[&str]| {
        let out = run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    ok(&["init", "--name", "Dependencies", "--prefix", "DP"]);
    ok(&["issue", "create", "--title", "First"]);
    ok(&["issue", "create", "--title", "Second"]);
    let snapshot = || ["DP-1", "DP-2"].map(|id| ok(&["issue", "show", id, "--json"]));
    let before = snapshot();
    for extra in [
        ["--status", "invalid"],
        ["--blocks", "DP-99"],
        ["--blocked-by", "DP-2"],
    ] {
        let result = run(&[
            "issue", "update", "DP-1", "--blocks", "DP-2", extra[0], extra[1],
        ]);
        assert!(!result.status.success());
        assert_eq!(snapshot(), before);
    }

    ok(&["issue", "update", "DP-1", "--blocks", "DP-2"]);
    let linked = snapshot();
    assert_ne!(linked, before);
    ok(&["dep", "add", "DP-1", "DP-2"]);
    assert_eq!(snapshot(), linked, "duplicate edge must not add activity");

    let cycle = run(&[
        "issue",
        "create",
        "--title",
        "Third",
        "--blocked-by",
        "DP-2",
        "--blocks",
        "DP-1",
    ]);
    assert!(!cycle.status.success());
    assert!(String::from_utf8_lossy(&cycle.stderr).contains("cycle"));
    assert_eq!(snapshot(), linked);
    assert!(!run(&["issue", "show", "DP-3"]).status.success());

    let created = ok(&[
        "issue",
        "create",
        "--title",
        "Third",
        "--blocked-by",
        "DP-2",
        "--json",
    ]);
    let issue: serde_json::Value = serde_json::from_slice(&created).unwrap();
    assert_eq!(issue["id"], "DP-3");
    assert_eq!(issue["blockers"][0]["id"], "DP-2");

    // A close must see edges introduced by this same update.
    ok(&["issue", "create", "--title", "Fourth"]);
    ok(&[
        "issue", "update", "DP-1", "--blocks", "DP-4", "--status", "done",
    ]);
    let fourth = ok(&["issue", "show", "DP-4", "--json"]);
    let fourth: serde_json::Value = serde_json::from_slice(&fourth).unwrap();
    let events = fourth["activity"].as_array().unwrap();
    assert_eq!(events.last().unwrap()["body"], "unblocked [[DP-1]]");
}

#[test]
fn cli_review_requires_a_version_pair_and_returns_one_issue() {
    let dir = TempDir::new().unwrap();
    let reg = dir.path().join("registry.json");
    let run = |args: &[&str]| amt_as(dir.path(), &reg, "reviewer", args);
    let ok = |args: &[&str]| {
        let out = run(args);
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        out.stdout
    };
    ok(&["init", "--name", "Review", "--prefix", "RV"]);
    ok(&["issue", "create", "--title", "Test review"]);
    ok(&["release", "RV-1", "--status", "in_review", "-m", "Ready"]);
    let snapshot: serde_json::Value =
        serde_json::from_slice(&ok(&["issue", "show", "RV-1", "--json"])).unwrap();
    let seq = snapshot["activity"].as_array().unwrap().last().unwrap()["seq"].to_string();
    let updated = snapshot["updated_at"].as_str().unwrap();
    for flag in [
        format!("--expected-seq={seq}"),
        format!("--expected-updated-at={updated}"),
    ] {
        assert!(!run(&["review", "RV-1", "approve", &flag]).status.success());
    }
    let reviewed: serde_json::Value = serde_json::from_slice(&ok(&[
        "--json",
        "review",
        "RV-1",
        "request-changes",
        "--comment=- Check mobile",
        "--expected-updated-at",
        updated,
        "--expected-seq",
        &seq,
    ]))
    .unwrap();
    assert_eq!(reviewed["status"], "todo");
    assert_eq!(reviewed["id"], "RV-1");
    assert!(!run(&["review", "RV-1", "approve"]).status.success());
}
