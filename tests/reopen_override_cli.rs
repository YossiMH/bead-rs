use assert_cmd::Command;
use rusqlite::{params, Connection};
use serde_json::Value;
use std::path::Path;

fn bead(workspace: &Path, args: &[&str]) -> std::process::Output {
    Command::cargo_bin("bead")
        .unwrap()
        .arg("--skip-foreign-workspace")
        .args(args)
        .current_dir(workspace)
        .output()
        .unwrap()
}

fn run(workspace: &Path, args: &[&str]) -> std::process::Output {
    let output = bead(workspace, args);
    assert!(
        output.status.success(),
        "bead {args:?} failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
    output
}

fn assert_failure_contains(workspace: &Path, args: &[&str], expected: &str) {
    assert_failure_code_contains(workspace, args, 4, expected);
}

fn assert_failure_code_contains(workspace: &Path, args: &[&str], code: i32, expected: &str) {
    let output = bead(workspace, args);
    assert_eq!(
        output.status.code(),
        Some(code),
        "bead {args:?} should fail with exit code {code}:\n{}",
        String::from_utf8_lossy(&output.stderr),
    );
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(expected),
        "bead {args:?} stderr did not contain {expected:?}: {}",
        String::from_utf8_lossy(&output.stderr),
    );
}

fn expired_closed_claim(workspace: &Path) -> (String, i64) {
    run(workspace, &["init", "--prefix", "reopen"]);
    let id = String::from_utf8(run(workspace, &["create", "--title", "closed claim"]).stdout)
        .unwrap()
        .trim()
        .to_owned();
    let claimed: Value = serde_json::from_slice(
        &run(
            workspace,
            &[
                "claim",
                "--assignee",
                "reopen-test-worker",
                "--lease-ttl",
                "3600",
                "--json",
            ],
        )
        .stdout,
    )
    .unwrap();
    assert_eq!(claimed["bead_id"], id);
    let epoch = claimed["claim_epoch"].as_i64().unwrap();

    run(
        workspace,
        &[
            "close",
            &id,
            "--reason",
            "closed with a retained claim",
            "--fencing-token",
            &epoch.to_string(),
        ],
    );

    let conn = Connection::open(workspace.join(".beads/beads.db")).unwrap();
    let changed = conn
        .execute(
            "UPDATE leases SET expires_at = '2000-01-01T00:00:00Z' WHERE issue_id = ?1 AND fencing_token = ?2",
            params![id, epoch],
        )
        .unwrap();
    assert_eq!(changed, 1, "the current retained lease must be expired");
    (id, epoch)
}

fn issue_state(workspace: &Path, id: &str) -> (String, Option<String>, i64) {
    let conn = Connection::open(workspace.join(".beads/beads.db")).unwrap();
    conn.query_row(
        "SELECT base_status, assignee, revision FROM issues WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn event_count(workspace: &Path, id: &str) -> i64 {
    Connection::open(workspace.join(".beads/beads.db"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM events WHERE issue_id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap()
}

#[test]
fn expired_closed_claim_requires_a_reasoned_override_and_publishes_it() {
    let workspace = tempfile::tempdir().unwrap();
    let (id, epoch) = expired_closed_claim(workspace.path());
    let closed_state = issue_state(workspace.path(), &id);
    let initial_events = event_count(workspace.path(), &id);

    // The option is explicit: ordinary reopen keeps the expired-lease guard.
    assert_failure_contains(
        workspace.path(),
        &["reopen", &id],
        "has expired or is invalid",
    );
    assert_eq!(issue_state(workspace.path(), &id), closed_state);
    assert_eq!(event_count(workspace.path(), &id), initial_events);

    // A selected override must carry a non-empty reason.
    assert_failure_code_contains(
        workspace.path(),
        &[
            "reopen",
            &id,
            "--override-claim",
            "",
            "--if-revision",
            &closed_state.2.to_string(),
        ],
        2,
        "--override-claim requires a non-empty recovery reason",
    );
    assert_eq!(issue_state(workspace.path(), &id), closed_state);
    assert_eq!(event_count(workspace.path(), &id), initial_events);

    // The override changes only claim recovery; optimistic revision guards
    // continue to reject stale writers before anything is published.
    assert_failure_contains(
        workspace.path(),
        &[
            "reopen",
            &id,
            "--override-claim",
            "recover a closed issue with an expired retained claim",
            "--if-revision",
            &(closed_state.2 + 1).to_string(),
        ],
        "Revision mismatch",
    );
    assert_eq!(issue_state(workspace.path(), &id), closed_state);
    assert_eq!(event_count(workspace.path(), &id), initial_events);

    run(
        workspace.path(),
        &[
            "reopen",
            &id,
            "--override-claim",
            "recover a closed issue with an expired retained claim",
            "--if-revision",
            &closed_state.2.to_string(),
        ],
    );

    assert_eq!(
        issue_state(workspace.path(), &id),
        ("open".to_owned(), None, closed_state.2 + 1)
    );
    assert_eq!(event_count(workspace.path(), &id), initial_events + 2);
    let conn = Connection::open(workspace.path().join(".beads/beads.db")).unwrap();
    let detail: String = conn
        .query_row(
            "SELECT detail FROM events WHERE issue_id = ?1 AND kind = 'claim_override'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    let detail: Value = serde_json::from_str(&detail).unwrap();
    assert_eq!(detail["actor"], "operator");
    assert_eq!(
        detail["reason"],
        "recover a closed issue with an expired retained claim"
    );
    assert_eq!(detail["claim_epoch"], epoch);
    assert!(detail["presented_fencing_token"].is_null());

    // The normal native checkpoint auto-flushes through its current pointer.
    let pointer: Value = serde_json::from_slice(
        &std::fs::read(workspace.path().join(".beads/checkpoint/current.json")).unwrap(),
    )
    .unwrap();
    let latest_event: i64 = conn
        .query_row(
            "SELECT MAX(sequence) FROM events WHERE issue_id = ?1",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(pointer["snapshot_sequence"].as_i64(), Some(latest_event));
}

#[test]
fn reopen_help_explains_the_audited_claim_override() {
    let output = bead(Path::new("."), &["reopen", "--help"]);
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--override-claim <REASON>"));
    assert!(stdout.contains("audited"));
    assert!(stdout.contains("operator"));
}

#[test]
fn claim_override_does_not_allow_reopen_from_an_open_claim() {
    let workspace = tempfile::tempdir().unwrap();
    run(workspace.path(), &["init", "--prefix", "reopen"]);
    let id =
        String::from_utf8(run(workspace.path(), &["create", "--title", "active claim"]).stdout)
            .unwrap()
            .trim()
            .to_owned();
    run(
        workspace.path(),
        &["claim", "--assignee", "reopen-test-worker"],
    );
    let before = issue_state(workspace.path(), &id);
    let initial_events = event_count(workspace.path(), &id);

    assert_failure_contains(
        workspace.path(),
        &[
            "reopen",
            &id,
            "--override-claim",
            "explicit recovery reason",
        ],
        "only closed issues can be reopened",
    );
    assert_eq!(issue_state(workspace.path(), &id), before);
    assert_eq!(event_count(workspace.path(), &id), initial_events);
}
