mod lease_history_seeding;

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

fn stale_claim(workspace: &Path) -> String {
    run(workspace, &["init", "--prefix", "watchdog"]);
    let id = String::from_utf8(run(workspace, &["create", "--title", "watchdog target"]).stdout)
        .unwrap()
        .trim()
        .to_string();
    let claim = run(
        workspace,
        &["claim", "--assignee", "watchdog-test-worker", "--json"],
    );
    let claimed: Value = serde_json::from_slice(&claim.stdout).unwrap();
    assert_eq!(claimed["bead_id"], id);

    let conn = Connection::open(workspace.join(".beads/beads.db")).unwrap();
    conn.execute(
        "UPDATE issues SET updated_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
        [&id],
    )
    .unwrap();
    id
}

fn issue_state(workspace: &Path, id: &str) -> (String, Option<String>) {
    let conn = Connection::open(workspace.join(".beads/beads.db")).unwrap();
    conn.query_row(
        "SELECT base_status, assignee FROM issues WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )
    .unwrap()
}

fn event_count(workspace: &Path) -> i64 {
    let conn = Connection::open(workspace.join(".beads/beads.db")).unwrap();
    conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn dry_run_reports_a_forced_release_without_mutating() {
    let temp = tempfile::tempdir().unwrap();
    let id = stale_claim(temp.path());
    let before = event_count(temp.path());

    let output = run(
        temp.path(),
        &[
            "watchdog",
            "--threshold",
            "1m",
            "--force",
            "--dry-run",
            "--json",
        ],
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert_eq!(report["released_beads"].as_array().unwrap().len(), 1);
    assert!(report["released_beads"][0]["reason"]
        .as_str()
        .unwrap()
        .contains("DRY-RUN"));
    assert_eq!(
        issue_state(temp.path(), &id),
        (
            "in_progress".to_string(),
            Some("watchdog-test-worker".to_string())
        )
    );
    assert_eq!(event_count(temp.path()), before);
    assert!(!temp.path().join(".beads/watchdog-releases.jsonl").exists());
}

#[test]
fn force_releases_a_stale_claim_and_audits_the_override() {
    let temp = tempfile::tempdir().unwrap();
    let id = stale_claim(temp.path());
    let before = event_count(temp.path());

    let output = run(
        temp.path(),
        &["watchdog", "--threshold", "1m", "--force", "--json"],
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();

    assert_eq!(report["released_beads"].as_array().unwrap().len(), 1);
    assert_eq!(issue_state(temp.path(), &id), ("open".to_string(), None));
    assert!(event_count(temp.path()) >= before + 2);

    let conn = Connection::open(temp.path().join(".beads/beads.db")).unwrap();
    let override_events: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE issue_id = ?1 AND kind = 'claim_override'",
            params![id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(override_events, 1);
    assert!(temp.path().join(".beads/watchdog-releases.jsonl").exists());
}

fn claim_with_ttl(workspace: &Path, assignee: &str, ttl: Option<&str>) -> Value {
    let mut args = vec!["claim", "--assignee", assignee, "--json"];
    if let Some(ttl) = ttl {
        args.extend(["--lease-ttl", ttl]);
    }
    serde_json::from_slice(&run(workspace, &args).stdout).unwrap()
}

fn new_target(workspace: &Path) -> String {
    run(workspace, &["init", "--prefix", "watchdog"]);
    String::from_utf8(run(workspace, &["create", "--title", "epoch watchdog target"]).stdout)
        .unwrap()
        .trim()
        .to_string()
}

fn watchdog_report(workspace: &Path, options: &[&str]) -> Value {
    let mut args = vec!["watchdog", "--threshold", "0h", "--json"];
    args.extend_from_slice(options);
    serde_json::from_slice(&run(workspace, &args).stdout).unwrap()
}

#[test]
fn expired_historical_lease_does_not_release_a_later_untimed_claim() {
    for assignee in ["old-worker", "new-worker"] {
        let temp = tempfile::tempdir().unwrap();
        let id = new_target(temp.path());
        let old = claim_with_ttl(temp.path(), "old-worker", Some("3600"));
        let old_epoch = old["claim_epoch"].as_i64().unwrap();
        lease_history_seeding::lapse_lease(temp.path(), &id, old_epoch, 2);
        assert_eq!(
            watchdog_report(temp.path(), &[])["released_beads"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "a genuinely expired current lease must still be recovered"
        );
        let current = claim_with_ttl(temp.path(), assignee, None);
        let current_epoch = current["claim_epoch"].as_i64().unwrap();
        assert!(current_epoch > old_epoch);
        let history = lease_history_seeding::lease_rows(temp.path(), &id);
        let before = event_count(temp.path());
        let held = issue_state(temp.path(), &id);

        for options in [&["--dry-run"][..], &[][..]] {
            let report = watchdog_report(temp.path(), options);
            assert_eq!(
                report["released_beads"].as_array().unwrap().len(),
                0,
                "historical expiry must not release untimed epoch {current_epoch} for {assignee}"
            );
            assert_eq!(report["lease_valid_but_stale"][0]["id"], id);
            assert_eq!(issue_state(temp.path(), &id), held);
            assert_eq!(event_count(temp.path()), before);
            assert_eq!(lease_history_seeding::lease_rows(temp.path(), &id), history);
        }

        assert_eq!(
            watchdog_report(temp.path(), &["--force"])["released_beads"]
                .as_array()
                .unwrap()
                .len(),
            1,
            "explicit administrator recovery must remain available"
        );
        assert_eq!(issue_state(temp.path(), &id), ("open".to_string(), None));
    }
}

#[test]
fn live_historical_lease_does_not_hide_the_current_expired_lease() {
    let temp = tempfile::tempdir().unwrap();
    let id = new_target(temp.path());
    let old = claim_with_ttl(temp.path(), "same-worker", Some("3600"));
    let old_epoch = old["claim_epoch"].as_i64().unwrap().to_string();
    run(
        temp.path(),
        &["release", &id, "--fencing-token", &old_epoch],
    );
    let current = claim_with_ttl(temp.path(), "same-worker", Some("3600"));
    let current_epoch = current["claim_epoch"].as_i64().unwrap();
    lease_history_seeding::lapse_lease(temp.path(), &id, current_epoch, 2);
    let history = lease_history_seeding::lease_rows(temp.path(), &id);
    assert_eq!(history.len(), 2);
    assert!(history[0].expires_at > history[1].expires_at);
    let before = event_count(temp.path());

    let report = watchdog_report(temp.path(), &["--dry-run"]);
    assert_eq!(report["released_beads"][0]["id"], id);
    assert_eq!(event_count(temp.path()), before);
    assert_eq!(issue_state(temp.path(), &id).0, "in_progress");

    let report = watchdog_report(temp.path(), &[]);
    assert_eq!(report["released_beads"][0]["id"], id);
    assert_eq!(issue_state(temp.path(), &id), ("open".to_string(), None));
    assert_eq!(lease_history_seeding::lease_rows(temp.path(), &id), history);
    let conn = Connection::open(temp.path().join(".beads/beads.db")).unwrap();
    let overrides: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM events WHERE issue_id = ?1 AND kind = 'claim_override'",
            [&id],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(overrides, 1);
}

#[test]
fn normal_watchdog_preserves_live_current_and_fresh_untimed_claims() {
    for ttl in [None, Some("3600")] {
        let temp = tempfile::tempdir().unwrap();
        let id = new_target(temp.path());
        claim_with_ttl(temp.path(), "current-worker", ttl);
        let held = issue_state(temp.path(), &id);
        let before = event_count(temp.path());
        for options in [&["--dry-run"][..], &[][..]] {
            let report = watchdog_report(temp.path(), options);
            assert_eq!(report["released_beads"].as_array().unwrap().len(), 0);
            assert_eq!(report["lease_valid_but_stale"][0]["id"], id);
            assert_eq!(issue_state(temp.path(), &id), held);
            assert_eq!(event_count(temp.path()), before);
        }
    }
}
#[test]
fn service_watchdog_preserves_a_reclaimed_untimed_epoch() {
    let temp = tempfile::tempdir().unwrap();
    let id = new_target(temp.path());
    let old = claim_with_ttl(temp.path(), "former-worker", Some("3600"));
    lease_history_seeding::lapse_lease(temp.path(), &id, old["claim_epoch"].as_i64().unwrap(), 2);
    watchdog_report(temp.path(), &[]);
    claim_with_ttl(temp.path(), "current-worker", None);
    let held = issue_state(temp.path(), &id);
    let before = event_count(temp.path());
    let conn = Connection::open(temp.path().join(".beads/beads.db")).unwrap();
    let config =
        bead_rs::service::watchdog::config_from_options("0h", false, false, temp.path()).unwrap();
    let report = bead_rs::service::watchdog::run_watchdog(&conn, config).unwrap();
    assert!(report.released_beads.is_empty());
    assert_eq!(report.lease_valid_but_stale[0].id, id);
    assert_eq!(issue_state(temp.path(), &id), held);
    assert_eq!(event_count(temp.path()), before);
}

thread_local! {
    static WATCHDOG_LOCK_WAIT: std::cell::RefCell<Option<std::sync::mpsc::Sender<i32>>> = const { std::cell::RefCell::new(None) };
}

fn observe_watchdog_lock_wait(attempt: i32) -> bool {
    WATCHDOG_LOCK_WAIT.with(|observer| {
        if let Some(sender) = observer.borrow().as_ref() {
            let _ = sender.send(attempt);
        }
    });
    std::thread::sleep(std::time::Duration::from_millis(10));
    attempt < 500
}

#[test]
fn watchdog_preserves_a_renewal_committed_while_it_waits_for_the_write_lock() {
    let temp = tempfile::tempdir().unwrap();
    let id = new_target(temp.path());
    let old = claim_with_ttl(temp.path(), "renewing-worker", Some("3600"));
    let writer = Connection::open(temp.path().join(".beads/beads.db")).unwrap();
    let old_expiry = chrono::Utc::now() + chrono::Duration::seconds(3);
    writer
        .execute(
            "UPDATE leases SET expires_at = ?1 WHERE issue_id = ?2",
            params![
                old_expiry.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                id
            ],
        )
        .unwrap();
    writer
        .execute(
            "UPDATE issues SET updated_at = '2020-01-01T00:00:00Z' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let held = issue_state(temp.path(), &id);
    let before = event_count(temp.path());
    let revision: i64 = writer
        .query_row("SELECT revision FROM issues WHERE id = ?1", [&id], |row| {
            row.get(0)
        })
        .unwrap();

    let renewal =
        rusqlite::Transaction::new_unchecked(&writer, rusqlite::TransactionBehavior::Immediate)
            .unwrap();
    let renewed = bead_rs::service::claim::claim_issue_with_lease(
        &renewal,
        "renewing-worker",
        Some(3600),
        true,
        None,
        false,
    )
    .unwrap();
    assert!(renewed.claim_epoch.unwrap() > old["claim_epoch"].as_i64().unwrap());
    assert_eq!(
        renewal
            .query_row("SELECT revision FROM issues WHERE id = ?1", [&id], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap(),
        revision
    );
    if let Ok(until_expiry) = (old_expiry - chrono::Utc::now()).to_std() {
        std::thread::sleep(until_expiry);
    }

    let (waiting, observed) = std::sync::mpsc::channel();
    let workspace = temp.path().to_path_buf();
    let watchdog = std::thread::spawn(move || {
        let conn = Connection::open(workspace.join(".beads/beads.db")).unwrap();
        WATCHDOG_LOCK_WAIT.with(|observer| *observer.borrow_mut() = Some(waiting));
        conn.busy_handler(Some(observe_watchdog_lock_wait)).unwrap();
        let config =
            bead_rs::service::watchdog::config_from_options("0h", false, false, &workspace)
                .unwrap();
        bead_rs::service::watchdog::run_watchdog(&conn, config).unwrap()
    });
    observed
        .recv_timeout(std::time::Duration::from_secs(5))
        .expect("watchdog must reach the held write lock");
    renewal.commit().unwrap();
    let report = watchdog.join().unwrap();
    assert!(
        report.released_beads.is_empty(),
        "watchdog must recheck expiry after the renewal commits"
    );
    assert_eq!(issue_state(temp.path(), &id), held);
    assert_eq!(
        event_count(temp.path()),
        before + 1,
        "only the real renewal may append an event"
    );
    assert_eq!(
        lease_history_seeding::lease_rows(temp.path(), &id)[0].fencing_token,
        renewed.claim_epoch.unwrap()
    );
}
