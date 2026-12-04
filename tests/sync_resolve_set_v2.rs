//! The R027 Git conflict recovery path on the native checkpoint set format.

use bead_rs::service::checkpoint::verify_restore_source;
use rusqlite::Connection;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::Write,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

fn bead(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bead"))
        .current_dir(dir)
        .env("BEAD_ORG_SECRET_SCANNER", "off")
        .args(args)
        .output()
        .unwrap()
}

fn ok(output: Output) -> String {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap().trim().to_owned()
}

fn git(dir: &Path, args: &[&str]) -> Output {
    Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args([
            "-c",
            "user.name=Test Operator",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap()
}

fn checkpoint(dir: &Path) -> std::path::PathBuf {
    dir.join(".beads/checkpoint")
}

fn pointer(dir: &Path) -> Value {
    serde_json::from_slice(&fs::read(checkpoint(dir).join("current.json")).unwrap()).unwrap()
}

fn copy_tree(source: &Path, target: &Path) {
    fs::create_dir_all(target).unwrap();
    for entry in fs::read_dir(source).unwrap() {
        let entry = entry.unwrap();
        let destination = target.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_tree(&entry.path(), &destination);
        } else {
            fs::copy(entry.path(), destination).unwrap();
        }
    }
}

fn describe_checkpoint(dir: &Path, phase: &str) {
    let checkpoint = checkpoint(dir);
    for name in ["current.json", "previous.json"] {
        let Ok(bytes) = fs::read(checkpoint.join(name)) else {
            println!("{phase}: {name} absent");
            continue;
        };
        let pointer: Value = serde_json::from_slice(&bytes).unwrap();
        let root = &pointer["active_root"];
        let path = root["path"].as_str().unwrap();
        let actual = fs::read(checkpoint.join(path))
            .map(|bytes| format!("{:x}", Sha256::digest(bytes)))
            .unwrap_or_else(|error| error.to_string());
        println!(
            "{phase}: {name} selects {} {path} at sequence {}; expected {}; observed {actual}",
            pointer["mode"], pointer["snapshot_sequence"], root["sha256"]
        );
    }
}

fn commit_checkpoint(dir: &Path, message: &str) {
    describe_checkpoint(dir, message);
    ok(git(dir, &["add", "--", ".beads/checkpoint"]));
    let pointers: Vec<_> = [
        ".beads/checkpoint/current.json",
        ".beads/checkpoint/previous.json",
    ]
    .into_iter()
    .filter(|path| dir.join(path).is_file())
    .collect();
    let mut args = vec!["add", "--renormalize", "--"];
    args.extend(pointers.iter().copied());
    // The ordinary add can leave a stale equal-size pointer on Windows.
    // Force Git to read these tracked native pointers before committing.
    ok(git(dir, &args));
    ok(git(dir, &["commit", "-m", message]));
    ok(git(
        dir,
        &[
            "diff",
            "--cached",
            "--quiet",
            "HEAD",
            "--",
            ".beads/checkpoint",
        ],
    ));
    for path in pointers {
        let expected = ok(git(dir, &["hash-object", "--", path]));
        let committed = ok(git(dir, &["rev-parse", &format!("HEAD:{path}")]));
        assert_eq!(
            committed, expected,
            "{message}: staged pointer does not equal {path}"
        );
    }

    // Verify the committed index bytes in a fresh directory, so an artifact
    // omitted from Git cannot silently enter a positive resolver fixture.
    let snapshot = tempfile::tempdir().unwrap();
    let prefix = format!(
        "--prefix={}/",
        snapshot.path().to_string_lossy().replace('\\', "/")
    );
    ok(git(dir, &["checkout-index", "--all", &prefix]));
    let committed = checkpoint(snapshot.path());
    for name in ["current.json", "previous.json"] {
        let path = committed.join(name);
        if name == "previous.json" && !checkpoint(dir).join(name).exists() {
            assert!(
                !path.exists(),
                "{message}: committed an unexpected retained pointer"
            );
            continue;
        }
        let bytes = fs::read(&path).unwrap_or_else(|error| {
            panic!("{message}: committed pointer {name} is missing: {error}")
        });
        let pointer: Value = serde_json::from_slice(&bytes).unwrap();
        let generation = pointer["generation_id"].as_str().unwrap();
        verify_restore_source(&path, generation).unwrap_or_else(|error| {
            panic!("{message}: committed pointer {name} does not verify: {error}")
        });
    }
}

struct Conflict {
    local: TempDir,
    physical: String,
    target: String,
    comment: String,
    peer_root_path: String,
    peer_root_sha: String,
    boundary: i64,
}

const BODY: &str = "The original finished at split search and did not produce a kit.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum FixtureMode {
    Merge,
    SparseRestore,
    OnePublication,
    Rebase,
    Reverse,
}

fn conflict(same_issue: bool, release_claim: bool) -> Conflict {
    fixture(same_issue, release_claim, FixtureMode::Merge)
}

fn fixture(same_issue: bool, release_claim: bool, mode: FixtureMode) -> Conflict {
    let local = tempfile::tempdir().unwrap();
    let peer = tempfile::tempdir().unwrap();
    ok(bead(local.path(), &["init", "--prefix", "trial"]));
    let physical = ok(bead(
        local.path(),
        &[
            "create",
            "--title",
            "Physical test plan",
            "--priority",
            "0",
            "--resource-key",
            "qualification-stand",
        ],
    ));
    let model = ok(bead(
        local.path(),
        &["create", "--title", "Original model test"],
    ));
    let base = pointer(local.path());
    assert_eq!(base["mode"], "set-v2");
    let boundary = base["snapshot_sequence"].as_i64().unwrap() + 1;
    ok(git(local.path(), &["init", "--initial-branch=main"]));
    ok(git(
        local.path(),
        &["config", "--local", "core.autocrlf", "false"],
    ));
    if matches!(mode, FixtureMode::SparseRestore | FixtureMode::Reverse) {
        // These cases isolate receipt numbering and the unsupported inverse.
        // The dedicated rename case sets up a paired native artifact separately.
        ok(git(
            local.path(),
            &["config", "--local", "merge.renames", "false"],
        ));
    }
    commit_checkpoint(local.path(), "shared verified checkpoint");

    let local_checkpoint = checkpoint(local.path());
    let mut restore_args = vec![
        "restore",
        "--source",
        local_checkpoint.to_str().unwrap(),
        "--generation",
        base["generation_id"].as_str().unwrap(),
        "--actor",
        "peer-operator",
        "--prefix",
        "trial",
    ];
    if mode == FixtureMode::OnePublication {
        restore_args.push("--no-auto-flush");
    }
    ok(bead(peer.path(), &restore_args));
    if mode == FixtureMode::SparseRestore {
        for title in ["private first advance", "private second advance"] {
            ok(bead(peer.path(), &["create", "--title", title]));
        }
        ok(bead(
            peer.path(),
            &[
                "restore",
                "--source",
                checkpoint(local.path()).to_str().unwrap(),
                "--generation",
                base["generation_id"].as_str().unwrap(),
                "--actor",
                "peer-operator",
                "--allow-non-empty",
            ],
        ));
        assert!(pointer(peer.path())["snapshot_sequence"].as_i64().unwrap() > boundary);
    }
    let target = if same_issue { physical.clone() } else { model };
    let comment = ok(bead(
        peer.path(),
        &[
            "comment",
            "create",
            &target,
            "--body",
            BODY,
            "--actor",
            "peer-operator",
        ],
    ));
    let peer_pointer = pointer(peer.path());

    ok(git(local.path(), &["switch", "-c", "peer"]));
    copy_tree(&checkpoint(peer.path()), &checkpoint(local.path()));
    commit_checkpoint(local.path(), "peer restore and comment");
    ok(git(local.path(), &["switch", "main"]));
    describe_checkpoint(local.path(), "after returning to the local branch");
    let output = ok(bead(
        local.path(),
        &[
            "claim",
            "--assignee",
            "local-operator",
            "--lease-ttl",
            "3600",
            "--json",
        ],
    ));
    let claim: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(claim["bead_id"], physical);
    describe_checkpoint(local.path(), "after native claim");
    if release_claim {
        let token = claim["lease"]["fencing_token"]
            .as_i64()
            .unwrap()
            .to_string();
        ok(bead(
            local.path(),
            &[
                "update",
                &physical,
                "--notes",
                "Hold recorded by the local claimant",
                "--status",
                "blocked",
                "--fencing-token",
                &token,
            ],
        ));
        describe_checkpoint(local.path(), "after native hold");
        ok(bead(
            local.path(),
            &["release", &physical, "--fencing-token", &token],
        ));
        describe_checkpoint(local.path(), "after native release");
    }
    commit_checkpoint(local.path(), "independent leased claim");
    let incoming = if mode == FixtureMode::Reverse {
        ok(git(local.path(), &["switch", "peer"]));
        let peer_db = peer.path().join(".beads/beads.db");
        let local_db = local.path().join(".beads/beads.db");
        assert!(!peer_db.with_extension("db-wal").exists());
        assert!(!local_db.with_extension("db-wal").exists());
        fs::copy(peer_db, local_db).unwrap();
        "main"
    } else {
        "peer"
    };
    let merged = if mode == FixtureMode::Rebase {
        git(local.path(), &["rebase", "--merge", incoming])
    } else {
        git(local.path(), &["merge", "--no-commit", incoming])
    };
    assert_eq!(merged.status.code(), Some(1));
    assert!(
        ok(git(
            local.path(),
            &["ls-files", "-u", "--", ".beads/checkpoint/current.json"]
        ))
        .lines()
        .count()
            >= 2
    );
    Conflict {
        local,
        physical,
        target,
        comment,
        boundary,
        peer_root_path: peer_pointer["active_root"]["path"]
            .as_str()
            .unwrap()
            .to_owned(),
        peer_root_sha: peer_pointer["active_root"]["sha256"]
            .as_str()
            .unwrap()
            .to_owned(),
    }
}

fn lease(db: &Connection, issue: &str) -> (String, i64, String) {
    db.query_row(
        "SELECT assignee,fencing_token,expires_at FROM leases WHERE issue_id=?1",
        [issue],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )
    .unwrap()
}

fn max_event(db: &Connection) -> i64 {
    db.query_row("SELECT MAX(sequence) FROM events", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn disjoint_root_comment_import_preserves_the_local_lease_and_both_origins() {
    let c = conflict(false, false);
    let dir = c.local.path();
    let current = checkpoint(dir).join("current.json");
    let previous = checkpoint(dir).join("previous.json");
    let incoming = git(dir, &["show", ":3:.beads/checkpoint/current.json"]);
    assert!(incoming.status.success());
    let incoming = incoming.stdout;
    let pointers_before = fs::read(&current).unwrap();
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let lease_before = lease(&db, &c.physical);
    let lock = || {
        db.query_row(
            "SELECT resource_key,lease_fencing_token,acquired_at FROM resource_locks WHERE issue_id=?1",
            [&c.physical],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?)),
        )
        .unwrap()
    };
    let lock_before = lock();
    let events_before = max_event(&db);
    let locks = [
        dir.join(".beads/operation.lock"),
        checkpoint(dir).join("publish.lock"),
    ];
    for path in &locks {
        fs::remove_file(path).unwrap();
    }
    let index_path = dir.join(".git/index");
    let index_before = fs::read(&index_path).unwrap();
    let database_before = fs::read(dir.join(".beads/beads.db")).unwrap();
    ok(bead(
        dir,
        &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
    ));
    assert_eq!(fs::read(&current).unwrap(), pointers_before);
    assert_eq!(max_event(&db), events_before);
    assert_eq!(lease(&db, &c.physical), lease_before);
    assert_eq!(lock(), lock_before);
    assert!(locks.iter().all(|path| !path.exists()));
    assert_eq!(fs::read(index_path).unwrap(), index_before);
    assert_eq!(
        fs::read(dir.join(".beads/beads.db")).unwrap(),
        database_before
    );

    ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    assert_eq!(lease(&db, &c.physical), lease_before);
    assert_eq!(lock(), lock_before);
    let stored: (String, String, String) = db
        .query_row(
            "SELECT issue_id,author,body FROM comments WHERE id=?1",
            [&c.comment],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(
        stored,
        (c.target.clone(), "peer-operator".into(), BODY.into())
    );
    let origin: (String, String) = db.query_row(
        "SELECT origin_store_uuid,extensions_json FROM events WHERE issue_id=?1 AND kind='comment_added'",
        [&c.target], |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap();
    let proof: Value = serde_json::from_str(&origin.1).unwrap();
    assert_ne!(
        origin.0,
        proof["restored_branch_origin"]["origin_store_uuid"]
    );
    assert_eq!(
        proof["restored_branch_origin"]["origin_event_sequence"],
        c.boundary + 1
    );
    assert_eq!(
        proof["restored_branch_origin"]["source_root_sha256"],
        c.peer_root_sha
    );
    let after = max_event(&db);
    assert!(after > events_before);
    assert_eq!(pointer(dir)["mode"], "set-v2");
    assert_eq!(fs::read(&previous).unwrap(), incoming);
    let merged = fs::read(&current).unwrap();
    ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    assert_eq!(max_event(&db), after);
    assert_eq!(fs::read(&current).unwrap(), merged);
    assert_eq!(fs::read(&previous).unwrap(), incoming);
}

#[test]
fn comment_import_preserves_a_completed_claim_hold_and_release() {
    let c = conflict(false, true);
    let dir = c.local.path();
    let previous: Value = serde_json::from_str(&ok(git(
        dir,
        &["show", ":3:.beads/checkpoint/previous.json"],
    )))
    .unwrap();
    let root = previous["active_root"]["path"].as_str().unwrap();
    let manifest: Value = serde_json::from_str(&ok(git(
        dir,
        &["show", &format!("MERGE_HEAD:.beads/checkpoint/{root}")],
    )))
    .unwrap();
    assert!(
        manifest["shards"]
            .as_array()
            .unwrap()
            .iter()
            .any(|artifact| {
                let path = artifact["path"].as_str().unwrap();
                !checkpoint(dir).join(path).exists()
                    && ok(git(
                        dir,
                        &["ls-files", "--", &format!(".beads/checkpoint/{path}")],
                    ))
                    .is_empty()
            }),
        "fixture should contain a peer-retained shard Git cleanly removed"
    );
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let local_history = || {
        let mut q = db.prepare("SELECT origin_store_uuid,origin_event_sequence,kind,detail FROM events WHERE issue_id=?1 ORDER BY sequence").unwrap();
        q.query_map([&c.physical], |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<i64>>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        })
        .unwrap()
        .collect::<Result<Vec<_>, _>>()
        .unwrap()
    };
    let before = local_history();
    let historical_lease = lease(&db, &c.physical);
    assert!(before.iter().any(|(_, _, kind, _)| kind == "claimed"));
    assert_eq!(before.last().unwrap().2, "released");
    ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    assert_eq!(local_history(), before);
    assert_eq!(lease(&db, &c.physical), historical_lease);
    let state: (String, String, Option<String>, bool, i64) = db
        .query_row(
            "SELECT base_status,notes,assignee,manual_blocked,
              (SELECT COUNT(*) FROM resource_locks WHERE issue_id=?1) FROM issues WHERE id=?1",
            [&c.physical],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap();
    assert_eq!(
        state,
        (
            "open".into(),
            "Hold recorded by the local claimant".into(),
            None,
            true,
            0
        )
    );
    let comment: String = db
        .query_row("SELECT body FROM comments WHERE id=?1", [&c.comment], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(comment, BODY);
}

#[test]
fn same_issue_conflict_refuses_both_modes_without_touching_working_state() {
    let c = conflict(true, false);
    let dir = c.local.path();
    let current = checkpoint(dir).join("current.json");
    let before = fs::read(&current).unwrap();
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let saved = (max_event(&db), lease(&db, &c.physical));
    for dry_run in [true, false] {
        let mut args = vec!["sync", "resolve", "--actor", "reviewer"];
        if dry_run {
            args.push("--dry-run");
        }
        let r = bead(dir, &args);
        assert!(!r.status.success());
        assert!(String::from_utf8_lossy(&r.stderr).contains("overlaps a locally changed issue"));
        assert_eq!(fs::read(&current).unwrap(), before);
        assert_eq!((max_event(&db), lease(&db, &c.physical)), saved);
    }
}

#[test]
fn missing_or_corrupt_set_v2_closure_is_rejected_in_preflight() {
    let c = conflict(false, false);
    let dir = c.local.path();
    let checkpoint = checkpoint(dir);
    let root = checkpoint.join(&c.peer_root_path);
    let current = checkpoint.join("current.json");
    let before = fs::read(&current).unwrap();
    let full_manifest: Value = serde_json::from_slice(&fs::read(&root).unwrap()).unwrap();
    let tail = checkpoint.join(full_manifest["tail"]["path"].as_str().unwrap());
    fs::remove_file(&tail).unwrap();
    for corrupt in [false, true] {
        if corrupt {
            fs::write(&tail, b"not the recorded event object\n").unwrap();
        }
        let r = bead(
            dir,
            &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
        );
        assert!(!r.status.success());
        assert_eq!(fs::read(&current).unwrap(), before);
    }
}

#[test]
fn missing_local_closure_cannot_fall_back_to_an_empty_working_view() {
    let c = conflict(false, true);
    let dir = c.local.path();
    let checkpoint = checkpoint(dir);
    let local_pointer: Value = serde_json::from_str(&ok(git(
        dir,
        &["show", ":2:.beads/checkpoint/current.json"],
    )))
    .unwrap();
    fs::remove_file(checkpoint.join(local_pointer["active_root"]["path"].as_str().unwrap()))
        .unwrap();
    for name in ["current.json", "previous.json"] {
        fs::remove_file(checkpoint.join(name)).unwrap();
    }
    let index = dir.join(".git/index");
    let saved_index = fs::read(&index).unwrap();
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let events_before = max_event(&db);
    for dry_run in [true, false] {
        let mut args = vec!["sync", "resolve", "--actor", "reviewer"];
        if dry_run {
            args.push("--dry-run");
        }
        let refused = bead(dir, &args);
        let failure = String::from_utf8_lossy(&refused.stderr);
        assert!(!refused.status.success());
        assert!(
            failure.contains("locally recorded checkpoint closure could not be verified"),
            "{failure}"
        );
        assert_eq!(max_event(&db), events_before);
        assert_eq!(fs::read(&index).unwrap(), saved_index);
        assert!(!checkpoint.join("current.json").exists());
        assert!(!checkpoint.join("previous.json").exists());
    }
}

#[test]
fn sparse_restore_receipt_retains_its_source_local_event_number() {
    let c = fixture(false, true, FixtureMode::SparseRestore);
    let dir = c.local.path();
    ok(bead(
        dir,
        &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
    ));
    ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let extensions: String = db.query_row(
        "SELECT extensions_json FROM provenance_receipts WHERE json_extract(extensions_json, '$.restored_branch_reconciliation.source_checkpoint_root_sha256')=?1 AND kind='merge'",
        [&c.peer_root_sha], |row| row.get(0),
    ).unwrap();
    let proof: Value = serde_json::from_str(&extensions).unwrap();
    let receipt = &proof["restored_branch_reconciliation"]["source_restore_receipt"];
    let receipt_number = receipt["summary_event_identity"]
        .as_str()
        .unwrap()
        .strip_prefix("local-")
        .unwrap()
        .parse::<i64>()
        .unwrap();
    assert!(receipt_number > c.boundary);
}

#[test]
fn paired_rename_conflict_recovers_checked_native_manifests() {
    let c = conflict(false, true);
    let dir = c.local.path();
    let [ours, theirs] = [2, 3].map(|stage| {
        let pointer: Value = serde_json::from_str(&ok(git(
            dir,
            &["show", &format!(":{stage}:.beads/checkpoint/previous.json")],
        )))
        .unwrap();
        let root = pointer["active_root"]["path"].as_str().unwrap();
        format!(".beads/checkpoint/{root}")
    });
    assert_ne!(ours, theirs);
    let merged = b"Git's paired rename conflict output\n";
    fs::write(dir.join(&ours), merged).unwrap();
    fs::write(dir.join(&theirs), merged).unwrap();
    let blob = ok(git(dir, &["hash-object", "-w", "--", &ours]));
    ok(git(
        dir,
        &["update-index", "--force-remove", "--", &ours, &theirs],
    ));
    let mut index = Command::new("git")
        .current_dir(dir)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = index.stdin.take().unwrap();
    writeln!(input, "100644 {blob} 2\t{ours}\n100644 {blob} 3\t{theirs}").unwrap();
    drop(input);
    assert!(index.wait().unwrap().success());

    let edited = b"An unstaged change to the native artifact\n";
    fs::write(dir.join(&theirs), edited).unwrap();
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let events = max_event(&db);
    let refused = bead(dir, &["sync", "resolve", "--actor", "reviewer"]);
    assert!(!refused.status.success());
    let error = String::from_utf8_lossy(&refused.stderr);
    assert!(
        error.contains("Checkpoint rename artifact has unstaged changes"),
        "{error}"
    );
    assert_eq!(fs::read(dir.join(&theirs)).unwrap(), edited);
    assert_eq!(max_event(&db), events);

    fs::write(dir.join(&theirs), merged).unwrap();
    let resolved = ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    let body: String = db
        .query_row(
            "SELECT body FROM comments WHERE id=?1",
            [&c.comment],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(body, BODY);
    let unresolved = ok(git(dir, &["ls-files", "-u", "--", ".beads/checkpoint"]));
    assert!(
        unresolved.is_empty(),
        "{resolved}\nUnmerged checkpoint entries:\n{unresolved}"
    );
}

#[test]
fn failed_index_stage_can_resume_without_reimporting_history() {
    let c = conflict(false, true);
    let dir = c.local.path();
    let lock = dir.join(".git/index.lock");
    let current = checkpoint(dir).join("current.json");
    let current_before = fs::read(&current).unwrap();

    let unrelated = "unrelated-conflict.txt";
    fs::write(
        dir.join(unrelated),
        b"The operator will resolve this file.\n",
    )
    .unwrap();
    let entries = ok(git(
        dir,
        &["ls-files", "-u", "--", ".beads/checkpoint/current.json"],
    ));
    let mut add_unrelated = Command::new("git")
        .current_dir(dir)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = add_unrelated.stdin.take().unwrap();
    for entry in entries.lines() {
        let (index_entry, _) = entry.split_once('\t').unwrap();
        writeln!(input, "{index_entry}\t{unrelated}").unwrap();
    }
    drop(input);
    assert!(add_unrelated.wait().unwrap().success());
    let unrelated_index = ok(git(dir, &["ls-files", "-u", "--", unrelated]));
    assert_eq!(unrelated_index.lines().count(), 3);

    let ordinary = "staged-work.txt";
    fs::write(dir.join(ordinary), b"Already staged work.\n").unwrap();
    ok(git(dir, &["add", "--", ordinary]));
    let ordinary_index = ok(git(dir, &["ls-files", "--stage", "--", ordinary]));
    fs::write(dir.join(ordinary), b"Independent unstaged work.\n").unwrap();

    fs::write(&lock, b"simulated index writer").unwrap();
    let first = bead(dir, &["sync", "resolve", "--actor", "reviewer"]);
    assert!(!first.status.success());
    let failure = String::from_utf8_lossy(&first.stderr);
    assert!(
        failure.contains("checkpoint were published, but Git staging failed"),
        "{failure}"
    );
    assert_ne!(fs::read(&current).unwrap(), current_before);
    assert_eq!(fs::read(&lock).unwrap(), b"simulated index writer");
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let published_events = max_event(&db);
    fs::remove_file(lock).unwrap();

    let retry = ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    assert_eq!(max_event(&db), published_events);
    let unresolved = ok(git(dir, &["ls-files", "-u", "--", ".beads/checkpoint"]));
    assert!(
        unresolved.is_empty(),
        "{retry}\nUnmerged checkpoint entries:\n{unresolved}"
    );
    let previous = fs::read_to_string(checkpoint(dir).join("previous.json")).unwrap();
    assert_eq!(
        ok(git(dir, &["show", ":0:.beads/checkpoint/previous.json"])),
        previous.trim()
    );
    assert_eq!(
        ok(git(dir, &["ls-files", "-u", "--", unrelated])),
        unrelated_index
    );
    assert_eq!(
        fs::read(dir.join(unrelated)).unwrap(),
        b"The operator will resolve this file.\n"
    );
    assert_eq!(
        ok(git(dir, &["ls-files", "--stage", "--", ordinary])),
        ordinary_index
    );
    assert_eq!(
        fs::read(dir.join(ordinary)).unwrap(),
        b"Independent unstaged work.\n"
    );
}

#[test]
fn a_conflicting_stage_one_pointer_cannot_attest_the_shared_root() {
    let c = conflict(false, true);
    let dir = c.local.path();
    let rel = ".beads/checkpoint/current.json";
    let incoming = ok(git(dir, &["rev-parse", &format!(":3:{rel}")]));
    let mut set_base = Command::new("git")
        .current_dir(dir)
        .args(["update-index", "--index-info"])
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    writeln!(set_base.stdin.take().unwrap(), "100644 {incoming} 1\t{rel}").unwrap();
    assert!(set_base.wait().unwrap().success());
    let refused = bead(
        dir,
        &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
    );
    assert!(!refused.status.success());
    let failure = String::from_utf8_lossy(&refused.stderr);
    assert!(
        failure.contains("does not attest the verified shared prefix"),
        "{failure}"
    );
}

#[test]
fn incoming_existing_issue_claim_and_release_are_refused() {
    let c = fixture(false, true, FixtureMode::Reverse);
    let dir = c.local.path();
    let current = checkpoint(dir).join("current.json");
    let before = fs::read(&current).unwrap();
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let events = max_event(&db);
    for args in [
        vec!["sync", "resolve", "--actor", "reviewer", "--dry-run"],
        vec!["sync", "resolve", "--actor", "reviewer"],
    ] {
        let refused = bead(dir, &args);
        assert!(!refused.status.success());
        let error = String::from_utf8_lossy(&refused.stderr);
        assert!(
            error.contains("edits an existing issue or uses an unsupported event kind"),
            "{error}"
        );
        assert_eq!(max_event(&db), events);
        assert_eq!(fs::read(&current).unwrap(), before);
    }
}

#[test]
fn stopped_rebase_proves_the_stopped_commits_parent() {
    let c = fixture(false, true, FixtureMode::Rebase);
    let dir = c.local.path();
    assert!(dir.join(".git/REBASE_HEAD").is_file());
    assert!(!dir.join(".git/MERGE_HEAD").exists());
    let dry = ok(bead(
        dir,
        &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
    ));
    assert!(dry.contains("ours (stage 2)"));
    ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let body: String = db
        .query_row(
            "SELECT body FROM comments WHERE id=?1",
            [&c.comment],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(body, BODY);
    assert!(ok(git(dir, &["ls-files", "-u", "--", ".beads/checkpoint"])).is_empty());
}

#[test]
fn dense_restore_and_comment_can_share_a_publication() {
    let c = fixture(false, true, FixtureMode::OnePublication);
    let dir = c.local.path();
    ok(bead(
        dir,
        &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
    ));
    ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let body: String = db
        .query_row(
            "SELECT body FROM comments WHERE id=?1",
            [&c.comment],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(body, BODY);
}

#[test]
fn stage_zero_retained_pointer_cannot_be_overwritten_with_unstaged_changes() {
    let c = fixture(false, false, FixtureMode::OnePublication);
    let dir = c.local.path();
    let path = checkpoint(dir).join("previous.json");
    let stage_zero = ok(git(dir, &["show", ":0:.beads/checkpoint/previous.json"]));
    let mut edited = fs::read(&path).unwrap();
    assert_eq!(String::from_utf8_lossy(&edited).trim(), stage_zero);
    edited.extend_from_slice(b"\n ");
    fs::write(&path, &edited).unwrap();
    let index = dir.join(".git/index");
    let saved_index = fs::read(&index).unwrap();
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let events = max_event(&db);
    for missing in [false, true] {
        if missing {
            fs::remove_file(&path).unwrap();
        }
        for dry_run in [true, false] {
            let mut args = vec!["sync", "resolve", "--actor", "reviewer"];
            if dry_run {
                args.push("--dry-run");
            }
            let refused = bead(dir, &args);
            let error = String::from_utf8_lossy(&refused.stderr);
            assert!(!refused.status.success());
            if missing {
                assert!(
                    error.contains("Cannot inspect tracked stage-0 checkpoint file"),
                    "{error}"
                );
                assert!(!path.exists());
            } else {
                assert!(
                    error.contains("Tracked stage-0 checkpoint file has unstaged changes"),
                    "{error}"
                );
                assert_eq!(fs::read(&path).unwrap(), edited);
            }
            assert_eq!(max_event(&db), events);
            assert_eq!(fs::read(&index).unwrap(), saved_index);
        }
    }
}

#[test]
fn an_unreadable_index_blob_cannot_be_treated_as_a_deletion() {
    let c = conflict(false, true);
    let dir = c.local.path();
    let rel = ".beads/checkpoint/previous.json";
    let oid = ok(git(dir, &["rev-parse", &format!(":3:{rel}")]));
    let (fanout, filename) = oid.split_at(2);
    let object = dir.join(".git/objects").join(fanout).join(filename);
    fs::remove_file(object).unwrap();
    for args in [
        vec!["sync", "resolve", "--actor", "reviewer", "--dry-run"],
        vec!["sync", "resolve", "--actor", "reviewer"],
    ] {
        let refused = bead(dir, &args);
        assert!(!refused.status.success());
        assert!(String::from_utf8_lossy(&refused.stderr)
            .contains(&format!("Cannot read checkpoint Git stage 3 at {rel}")));
    }
}

#[test]
fn remote_advanced_commit_can_resume_after_pointer_publication_failure() {
    let local = tempfile::tempdir().unwrap();
    let peer = tempfile::tempdir().unwrap();
    let dir = local.path();
    ok(bead(dir, &["init", "--prefix", "trial"]));
    ok(bead(dir, &["create", "--title", "Shared base issue"]));
    ok(git(dir, &["init", "--initial-branch=main"]));
    ok(git(dir, &["config", "--local", "core.autocrlf", "false"]));
    commit_checkpoint(dir, "shared Git base");
    ok(git(dir, &["branch", "peer"]));
    ok(bead(
        dir,
        &["create", "--title", "Local issue included upstream"],
    ));
    let local_generation = pointer(dir);
    commit_checkpoint(dir, "independently committed local prefix");
    ok(bead(
        peer.path(),
        &[
            "restore",
            "--source",
            checkpoint(dir).to_str().unwrap(),
            "--generation",
            local_generation["generation_id"].as_str().unwrap(),
            "--actor",
            "peer-operator",
            "--prefix",
            "trial",
        ],
    ));
    let peer_issue = ok(bead(
        peer.path(),
        &["create", "--title", "Remote-only issue"],
    ));
    ok(git(dir, &["switch", "peer"]));
    copy_tree(&checkpoint(peer.path()), &checkpoint(dir));
    commit_checkpoint(dir, "remote superset published independently");
    ok(git(dir, &["switch", "main"]));
    assert_eq!(
        git(dir, &["merge", "--no-commit", "peer"]).status.code(),
        Some(1)
    );
    let current = checkpoint(dir).join("current.json");
    let pointers_before = fs::read(&current).unwrap();
    let index_before = fs::read(dir.join(".git/index")).unwrap();
    let failed_path = checkpoint(dir).join("previous.tmp");
    fs::create_dir(&failed_path).unwrap();

    let first = bead(dir, &["sync", "resolve", "--actor", "reviewer"]);
    assert!(!first.status.success());
    let failure = String::from_utf8_lossy(&first.stderr);
    assert!(
        failure.contains("Merge committed, but checkpoint publication failed"),
        "{failure}"
    );
    assert!(!failure.contains("secret_quarantined"), "{failure}");
    assert_eq!(fs::read(&current).unwrap(), pointers_before);
    assert_eq!(fs::read(dir.join(".git/index")).unwrap(), index_before);
    let db = Connection::open(dir.join(".beads/beads.db")).unwrap();
    let merged_events = max_event(&db);
    let merged_title: String = db
        .query_row(
            "SELECT title FROM issues WHERE id=?1",
            [&peer_issue],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(merged_title, "Remote-only issue");
    fs::remove_dir(&failed_path).unwrap();

    let dry = ok(bead(
        dir,
        &["sync", "resolve", "--actor", "reviewer", "--dry-run"],
    ));
    assert!(dry.contains("already_merged"));
    assert_eq!(fs::read(&current).unwrap(), pointers_before);
    let retry = ok(bead(dir, &["sync", "resolve", "--actor", "reviewer"]));
    assert_eq!(max_event(&db), merged_events);
    assert_ne!(
        pointer(dir)["generation_id"],
        local_generation["generation_id"]
    );
    let unresolved = ok(git(dir, &["ls-files", "-u", "--", ".beads/checkpoint"]));
    assert!(
        unresolved.is_empty(),
        "{retry}\nUnmerged checkpoint entries:\n{unresolved}"
    );
}
