//! Best-effort Git index staging of the published checkpoint fileset (ADR-018).
//!
//! Publishing is automatic since R026, but assembling the Git commit that
//! carries the published set stayed manual, and two failure modes are
//! structural rather than carelessness: `git commit <pathspec>` takes
//! tracked modifications but not freshly written untracked objects, and
//! compaction renames objects, so a hand-written pathspec is stale the
//! moment it is typed. Both leave a committed pointer selecting objects the
//! tree never carried. This module closes the class at the source: after a
//! successful publication, the exact fileset that publication made
//! authoritative is staged into the index, so whoever commits next picks up
//! a correct fileset no matter how they invoke Git.
//!
//! The boundary this module operates under (ADR-018, narrowing ADR-003 and
//! ADR-013 the way ADR-013 narrowed ADR-009):
//!
//! - **Staging, never committing.** A commit publishes history; staging
//!   only marks shared checkpoint state as ready for the commit that was
//!   always going to carry it. Branch policy, history shape, and commit
//!   message remain entirely the caller's business, and the rejection of
//!   automatic Git publication (ADR-003) stands.
//! - **Best-effort, never gating.** A staging failure cannot fail the
//!   mutation or the publication: the checkpoint is already durable, and
//!   publication decisions key on checkpoint internals alone (ADR-017).
//!   Workspaces outside any repository never spawn a subprocess; a failed
//!   or skipped attempt is visible through the ordinary `sync status`
//!   reachability buckets instead of an error path.
//! - **The staged set is exactly the published set** -- both pointers, the
//!   compatibility view when the generation wrote one, every object the new
//!   generation references, every retained object the outgoing pointer
//!   still references, and the removal of every tombstoned object Git
//!   tracks. Runtime files ([`crate::service::git::RUNTIME_CHECKPOINT_FILES`])
//!   are excluded: a pulled checkpoint carrying someone else's publication
//!   lock would be damage, not state (ADR-017's carve-out, applied to the
//!   write side).
//!
//! The mechanism is shelling out to `git`, per ADR-013's settled choice:
//! auto-staging is a `git add`, and the write side must not inherit a
//! library dependency adopted for the read side. fsmonitor and the
//! untracked cache stay disabled for the invocation so no daemon is spawned
//! and no index extension is written; `--no-optional-locks` is deliberately
//! *not* passed, because updating the index is the operation, not an
//! opportunistic side effect.
//!
//! The automatic half is wired to the `checkpoint.auto_stage` workspace key
//! (compiled default on, resolved by
//! [`crate::service::checkpoint::CheckpointConfig::auto_stage_enabled`]);
//! the capability document advertises the compiled default as `auto_stage`,
//! the same additive handshake R026 established for `auto_flush`.

use std::collections::BTreeSet;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use super::git;

/// Stage one publication's verified fileset into the Git index.
///
/// `present` holds checkpoint-relative paths of files on disk that the
/// publication made authoritative (both pointers, the generation's
/// referenced objects, the compatibility view when written); `deleted`
/// holds checkpoint-relative paths the publication tombstoned, which are
/// staged as removals when and only when Git tracks them -- a deletion
/// pathspec for a never-tracked path would abort the whole `git add`.
///
/// Returns the workspace-root-relative pathspecs handed to `git add`, empty
/// when there was nothing to do. `Err` carries a one-line reason suitable
/// for a warning; the caller decides that a staging failure is not a
/// publication failure.
#[allow(dead_code)]
pub fn stage_published_checkpoint(
    workspace_root: &Path,
    checkpoint_dir: &Path,
    present: &[String],
    deleted: &[String],
) -> Result<Vec<String>, String> {
    let lock = super::checkpoint::acquire_checkpoint_publication_lock(checkpoint_dir)
        .map_err(|error| error.to_string())?;
    stage_published_checkpoint_holding(&lock, workspace_root, checkpoint_dir, present, deleted)
}

/// Stage a published fileset while the caller holds the checkpoint
/// publication lock. Automatic publication and explicit `sync commit` use
/// this seam so quarantine cannot change between the verdict and `git add`.
pub fn stage_published_checkpoint_holding(
    _publication_lock: &super::checkpoint::CheckpointPublicationLock,
    workspace_root: &Path,
    checkpoint_dir: &Path,
    present: &[String],
    deleted: &[String],
) -> Result<Vec<String>, String> {
    stage_published_checkpoint_with("git", workspace_root, checkpoint_dir, present, deleted)
}

/// [`stage_published_checkpoint`] with the git program named explicitly --
/// the seam that lets tests drive a failing or missing binary without
/// touching the real environment.
fn stage_published_checkpoint_with(
    program: &str,
    workspace_root: &Path,
    checkpoint_dir: &Path,
    present: &[String],
    deleted: &[String],
) -> Result<Vec<String>, String> {
    super::secret_maintenance::ensure_staging_allowed(workspace_root)
        .map_err(|error| error.to_string())?;
    // Outside any repository there is no index to stage into and no handoff
    // to serve; this is the common shape for tests and throwaway workspaces,
    // so it must stay a no-op that never spawns a subprocess (ADR-013's
    // discovery rule, reused for the write side).
    if !git::repository_encloses(workspace_root) {
        return Ok(Vec::new());
    }

    let plan = stage_plan(workspace_root, checkpoint_dir, present, deleted)?;

    // Only deletions of *tracked* paths can be staged; asking Git to add a
    // tombstoned object no commit ever carried would abort the invocation.
    let tracked_deletions = if plan.deletions.is_empty() {
        Vec::new()
    } else {
        let raw = run_git(
            program,
            workspace_root,
            &["ls-files".into(), "-z".into(), "--".into(), plan.checkpoint],
        )?;
        let mut tracked: BTreeSet<_> = raw.split(|byte| *byte == 0).collect();
        plan.deletions
            .into_iter()
            .filter(|path| tracked.remove(path.as_bytes()))
            .collect()
    };

    let mut pathspecs = plan.additions;
    pathspecs.extend(tracked_deletions);
    if pathspecs.is_empty() {
        return Ok(Vec::new());
    }

    // Windows limits child-process command lines. Stream the whole literal
    // path set to one Git add so additions and removals share an index lock.
    run_git_add_paths(program, workspace_root, &pathspecs)?;
    if !plan.pointers.is_empty() && !staged_pointers_match(program, workspace_root, &plan.pointers)?
    {
        // Git can reuse an old blob when a pointer is replaced with the
        // same size and a filesystem timestamp matching its index entry.
        // Renormalization forces a content read for these now-tracked files.
        let args = [
            "add".to_owned(),
            "--renormalize".to_owned(),
            "--".to_owned(),
        ]
        .into_iter()
        .chain(plan.pointers.iter().cloned())
        .collect::<Vec<_>>();
        run_git(program, workspace_root, &args)?;
        if !staged_pointers_match(program, workspace_root, &plan.pointers)? {
            return Err("Git index still differs from the published checkpoint pointers".into());
        }
    }
    Ok(pathspecs)
}

fn staged_pointers_match(
    program: &str,
    workspace_root: &Path,
    pointers: &[String],
) -> Result<bool, String> {
    let hashes = ["hash-object".to_owned(), "--".to_owned()]
        .into_iter()
        .chain(pointers.iter().cloned())
        .collect::<Vec<_>>();
    let working = run_git(program, workspace_root, &hashes)?;
    let working = std::str::from_utf8(&working).map_err(|error| error.to_string())?;
    let expected = working.split_whitespace();
    if expected.clone().count() != pointers.len() {
        return Err("Git did not return one digest for each published checkpoint pointer".into());
    }
    let index = [
        "ls-files".to_owned(),
        "--stage".to_owned(),
        "-z".to_owned(),
        "--".to_owned(),
    ]
    .into_iter()
    .chain(pointers.iter().cloned())
    .collect::<Vec<_>>();
    let indexed = run_git(program, workspace_root, &index)?;
    let indexed = std::str::from_utf8(&indexed).map_err(|error| error.to_string())?;
    Ok(pointers.iter().zip(expected).all(|(pointer, hash)| {
        indexed.split('\0').any(|entry| {
            let Some((fields, path)) = entry.split_once('\t') else {
                return false;
            };
            let mut fields = fields.split_whitespace().skip(1);
            path == pointer.as_str() && fields.next() == Some(hash) && fields.next() == Some("0")
        })
    }))
}

/// The workspace-root-relative pathspecs one staging attempt will use:
/// existing published files to add, plus tombstoned paths to consider for
/// removal staging.
struct StagePlan {
    checkpoint: String,
    additions: Vec<String>,
    deletions: Vec<String>,
    pointers: Vec<String>,
}

/// Resolve the staging set against the workspace: every candidate becomes a
/// workspace-root-relative pathspec, runtime files are carved out, and only
/// candidates that exist on disk are staged as additions. A path that the
/// publication recorded but that is already gone from the worktree (a
/// concurrent publisher's superseding generation) cannot be staged as
/// content; the next publication stages the set that replaced it.
fn stage_plan(
    workspace_root: &Path,
    checkpoint_dir: &Path,
    present: &[String],
    deleted: &[String],
) -> Result<StagePlan, String> {
    let checkpoint_rel = checkpoint_dir.strip_prefix(workspace_root).map_err(|_| {
        format!(
            "checkpoint directory {} is not inside workspace {}",
            checkpoint_dir.display(),
            workspace_root.display()
        )
    })?;

    let mut additions = Vec::new();
    let mut pointers = Vec::new();
    for candidate in present {
        // Runtime files are synchronization metadata, never published state
        // (ADR-017's carve-out); the computed set cannot contain one, so a
        // hit here would mean a caller bug -- exclude it all the same.
        if git::is_runtime_checkpoint_file(candidate) {
            continue;
        }
        let absolute = checkpoint_dir.join(candidate);
        if !absolute.is_file() {
            continue;
        }
        let pathspec = checkpoint_rel
            .join(candidate)
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/");
        if matches!(candidate.as_str(), "current.json" | "previous.json") {
            pointers.push(pathspec.clone());
        }
        additions.push(pathspec);
    }

    let deletions = deleted
        .iter()
        .filter(|candidate| !git::is_runtime_checkpoint_file(candidate))
        .map(|candidate| {
            checkpoint_rel
                .join(candidate)
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/")
        })
        .collect();

    Ok(StagePlan {
        checkpoint: checkpoint_rel
            .to_string_lossy()
            .replace(std::path::MAIN_SEPARATOR, "/"),
        additions,
        deletions,
        pointers,
    })
}

/// Run one Git command from the workspace root, returning stdout or a
/// one-line reason. The same invocation hygiene as the read-only probe
/// (fsmonitor and untracked cache disabled), minus `--no-optional-locks`:
/// staging writes the index on purpose.
fn run_git(program: &str, workspace_root: &Path, args: &[String]) -> Result<Vec<u8>, String> {
    let subcommand = args.first().map(String::as_str).unwrap_or("git");
    let output = git_command(program, workspace_root)
        .args(args)
        .output()
        .map_err(git_execution_error)?;
    git_stdout(subcommand, output)
}

fn run_git_add_paths(program: &str, workspace_root: &Path, paths: &[String]) -> Result<(), String> {
    let mut child = git_command(program, workspace_root)
        .args(["add", "--pathspec-from-file=-", "--pathspec-file-nul"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(git_execution_error)?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or("Git pathspec input is unavailable")?;
    // Drain Git's output while sending input, including when Git aborts
    // early or emits enough diagnostics to fill a pipe.
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || {
            for path in paths {
                stdin.write_all(path.as_bytes())?;
                stdin.write_all(&[0])?;
            }
            std::io::Result::Ok(())
        });
        let output = child.wait_with_output();
        let sent = writer
            .join()
            .map_err(|_| "Git pathspec input writer panicked")?;
        git_stdout("add", output.map_err(git_execution_error)?)?;
        sent.map_err(|error| format!("could not send Git staging paths: {error}"))
    })
}

fn git_command(program: &str, workspace_root: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .current_dir(workspace_root)
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.untrackedCache=false"])
        .arg("--literal-pathspecs");
    command
}

fn git_execution_error(error: std::io::Error) -> String {
    if error.kind() == std::io::ErrorKind::NotFound {
        "git binary not found on PATH".to_string()
    } else {
        format!("git could not be executed: {error}")
    }
}

fn git_stdout(subcommand: &str, output: Output) -> Result<Vec<u8>, String> {
    if output.status.success() {
        return Ok(output.stdout);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    let detail = stderr.lines().next().unwrap_or("").trim();
    if detail.is_empty() {
        Err(format!(
            "git {} failed with exit code {}",
            subcommand,
            output.status.code().unwrap_or(-1)
        ))
    } else {
        Err(format!("git {} failed: {}", subcommand, detail))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn write_file(base: &Path, rel: &str, contents: &str) {
        let path = base.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, contents).unwrap();
    }

    fn workspace_with_checkpoint() -> (tempfile::TempDir, std::path::PathBuf) {
        let root = tempfile::TempDir::new().unwrap();
        let checkpoint_dir = root.path().join(".beads/checkpoint");
        fs::create_dir_all(&checkpoint_dir).unwrap();
        (root, checkpoint_dir)
    }

    #[test]
    fn plan_maps_candidates_to_workspace_relative_pathspecs() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        write_file(&checkpoint_dir, "current.json", "{}");
        write_file(&checkpoint_dir, "objects/ab12.jsonl", "[]");

        let plan = stage_plan(
            root.path(),
            &checkpoint_dir,
            &["current.json".to_string(), "objects/ab12.jsonl".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(
            plan.additions,
            vec![
                ".beads/checkpoint/current.json",
                ".beads/checkpoint/objects/ab12.jsonl"
            ]
        );
        assert!(plan.deletions.is_empty());
    }

    #[test]
    fn plan_carves_runtime_files_out_of_both_inputs() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        write_file(&checkpoint_dir, "publish.lock", "locked");
        write_file(&checkpoint_dir, "current.json", "{}");

        let plan = stage_plan(
            root.path(),
            &checkpoint_dir,
            &["publish.lock".to_string(), "current.json".to_string()],
            &["publish.lock".to_string()],
        )
        .unwrap();
        assert_eq!(plan.additions, vec![".beads/checkpoint/current.json"]);
        assert!(plan.deletions.is_empty());
    }

    #[test]
    fn plan_skips_addition_candidates_that_are_not_on_disk() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        write_file(&checkpoint_dir, "current.json", "{}");

        let plan = stage_plan(
            root.path(),
            &checkpoint_dir,
            &[
                "current.json".to_string(),
                "objects/gone-before-stage.jsonl".to_string(),
            ],
            &[],
        )
        .unwrap();
        assert_eq!(plan.additions, vec![".beads/checkpoint/current.json"]);
    }

    #[test]
    fn plan_keeps_deletion_candidates_regardless_of_disk_state() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        let plan = stage_plan(
            root.path(),
            &checkpoint_dir,
            &[],
            &["objects/tombstoned.jsonl".to_string()],
        )
        .unwrap();
        assert!(plan.additions.is_empty());
        assert_eq!(
            plan.deletions,
            vec![".beads/checkpoint/objects/tombstoned.jsonl"]
        );
    }

    #[test]
    fn plan_rejects_a_checkpoint_dir_outside_the_workspace() {
        let (root, _checkpoint_dir) = workspace_with_checkpoint();
        let elsewhere = tempfile::TempDir::new().unwrap();
        let foreign = elsewhere.path().join(".beads/checkpoint");
        fs::create_dir_all(&foreign).unwrap();
        let err = stage_plan(root.path(), &foreign, &["current.json".to_string()], &[])
            .err()
            .expect("a foreign checkpoint dir must be rejected");
        assert!(err.contains("not inside workspace"), "{}", err);
    }

    #[test]
    fn repoless_workspace_is_a_noop_without_spawning_git() {
        // No `.git` anywhere above the workspace: must return Ok without
        // attempting an invocation (a missing binary would otherwise read
        // as an error here).
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        write_file(&checkpoint_dir, "current.json", "{}");
        let staged = stage_published_checkpoint(
            root.path(),
            &checkpoint_dir,
            &["current.json".to_string()],
            &[],
        )
        .unwrap();
        assert!(staged.is_empty());
    }

    #[test]
    fn staging_adds_published_files_to_the_index() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        let git = |args: &[&str]| {
            Command::new("git")
                .current_dir(root.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@invalid"])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        write_file(&checkpoint_dir, "current.json", "{}");
        write_file(&checkpoint_dir, "objects/ab12.jsonl", "[]");

        let staged = stage_published_checkpoint(
            root.path(),
            &checkpoint_dir,
            &["current.json".to_string(), "objects/ab12.jsonl".to_string()],
            &[],
        )
        .unwrap();
        assert_eq!(staged.len(), 2);

        let index =
            String::from_utf8_lossy(&git(&["diff", "--cached", "--name-only"]).stdout).to_string();
        assert!(
            index.contains(".beads/checkpoint/current.json"),
            "{}",
            index
        );
        assert!(
            index.contains(".beads/checkpoint/objects/ab12.jsonl"),
            "{}",
            index
        );
    }

    #[test]
    fn staging_rehashes_a_same_size_pointer_with_a_stale_git_stat_entry() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        let git = |args: &[&str]| {
            run_git(
                "git",
                root.path(),
                &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            )
            .unwrap()
        };
        git(&["init", "-q"]);
        git(&["config", "--local", "core.trustctime", "false"]);
        git(&["config", "--local", "core.checkStat", "minimal"]);
        let previous = ".beads/checkpoint/previous.json";
        let prior = checkpoint_dir.join("previous.json");
        let time = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_600_000_000);
        write_file(&checkpoint_dir, "previous.json", "{\"root\":1}\n");
        fs::File::options()
            .write(true)
            .open(&prior)
            .unwrap()
            .set_modified(time)
            .unwrap();
        write_file(root.path(), "work.txt", "staged work\n");
        git(&["add", "--", previous, "work.txt"]);
        write_file(root.path(), "work.txt", "unstaged work\n");

        write_file(&checkpoint_dir, "previous.json", "{\"root\":2}\n");
        fs::File::options()
            .write(true)
            .open(&prior)
            .unwrap()
            .set_modified(time)
            .unwrap();
        git(&["add", "--", previous]);
        assert_eq!(
            git(&["show", ":0:.beads/checkpoint/previous.json"]),
            b"{\"root\":1}\n"
        );

        let staged = stage_published_checkpoint(
            root.path(),
            &checkpoint_dir,
            &["previous.json".to_owned()],
            &[],
        )
        .unwrap();
        assert_eq!(staged, vec![previous]);
        assert_eq!(
            git(&["show", ":0:.beads/checkpoint/previous.json"]),
            b"{\"root\":2}\n"
        );
        assert_eq!(git(&["show", ":0:work.txt"]), b"staged work\n");
        assert_eq!(
            fs::read(root.path().join("work.txt")).unwrap(),
            b"unstaged work\n"
        );
    }

    #[test]
    fn staging_large_fileset_uses_literal_paths_and_preserves_unrelated_entries() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        let git = |args: &[&str]| {
            run_git(
                "git",
                root.path(),
                &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
            )
            .unwrap()
        };
        git(&["init", "-q"]);
        let removed: Vec<_> = (0..420)
            .map(|number| format!("objects/old-{number:064x}.jsonl"))
            .collect();
        let mut added: Vec<_> = (0..420)
            .map(|number| format!("objects/new-{number:064x}.jsonl"))
            .collect();
        added.push("objects/literal[1].jsonl".to_owned());
        let workspace_path = |path: &str| format!(".beads/checkpoint/{path}");
        assert!(
            removed
                .iter()
                .map(|path| workspace_path(path).len() + 1)
                .sum::<usize>()
                > 32767
        );

        for path in &removed {
            write_file(&checkpoint_dir, path, "old");
        }
        write_file(&checkpoint_dir, "objects/literal1.jsonl", "staged");
        write_file(root.path(), "work.txt", "staged");
        git(&["add", "--", ".beads/checkpoint", "work.txt"]);
        write_file(&checkpoint_dir, "objects/literal1.jsonl", "unstaged");
        write_file(root.path(), "work.txt", "unstaged");
        for path in &removed {
            fs::remove_file(checkpoint_dir.join(path)).unwrap();
        }
        for path in &added {
            write_file(&checkpoint_dir, path, "new");
        }

        let staged =
            stage_published_checkpoint(root.path(), &checkpoint_dir, &added, &removed).unwrap();
        assert_eq!(staged.len(), added.len() + removed.len());
        let expected: BTreeSet<_> = added
            .iter()
            .map(|path| workspace_path(path))
            .chain([
                workspace_path("objects/literal1.jsonl"),
                "work.txt".to_owned(),
            ])
            .collect();
        let indexed: BTreeSet<_> = String::from_utf8(git(&["ls-files", "-z"]))
            .unwrap()
            .split_terminator('\0')
            .map(str::to_owned)
            .collect();
        assert_eq!(indexed, expected);
        assert_eq!(
            git(&["show", ":0:.beads/checkpoint/objects/literal1.jsonl"]),
            b"staged"
        );
        assert_eq!(git(&["show", ":0:work.txt"]), b"staged");
        assert_eq!(fs::read(root.path().join("work.txt")).unwrap(), b"unstaged");
    }

    #[test]
    fn staging_removal_only_for_tracked_tombstones() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        let git = |args: &[&str]| {
            Command::new("git")
                .current_dir(root.path())
                .args(["-c", "user.name=t", "-c", "user.email=t@invalid"])
                .args(args)
                .output()
                .unwrap()
        };
        assert!(git(&["init", "-q"]).status.success());
        write_file(&checkpoint_dir, "current.json", "{}");
        write_file(&checkpoint_dir, "objects/kept.jsonl", "[]");
        write_file(&checkpoint_dir, "objects/tombstoned.jsonl", "old");
        assert_eq!(
            stage_published_checkpoint(
                root.path(),
                &checkpoint_dir,
                &[
                    "current.json".to_string(),
                    "objects/kept.jsonl".to_string(),
                    "objects/tombstoned.jsonl".to_string()
                ],
                &[],
            )
            .unwrap()
            .len(),
            3
        );
        assert!(git(&["commit", "-q", "-m", "checkpoint", "--allow-empty"])
            .status
            .success());

        // The publication tombstoned one object (gone from disk) while a
        // never-tracked deletion candidate also arrives.
        fs::remove_file(checkpoint_dir.join("objects/tombstoned.jsonl")).unwrap();

        let staged = stage_published_checkpoint(
            root.path(),
            &checkpoint_dir,
            &["current.json".to_string(), "objects/kept.jsonl".to_string()],
            &[
                "objects/tombstoned.jsonl".to_string(),
                "objects/never-tracked.jsonl".to_string(),
            ],
        )
        .unwrap();
        // The never-tracked deletion must not have aborted the invocation.
        assert_eq!(staged.len(), 3, "pathspecs: {:?}", staged);

        let index = String::from_utf8_lossy(&git(&["diff", "--cached", "--name-status"]).stdout)
            .to_string();
        assert!(
            index.contains("D\t.beads/checkpoint/objects/tombstoned.jsonl"),
            "{}",
            index
        );
        assert!(
            !index.contains("never-tracked"),
            "untracked deletion leaked into the index: {}",
            index
        );
    }

    #[test]
    fn missing_git_binary_is_an_error_reason_not_a_crash() {
        let (root, checkpoint_dir) = workspace_with_checkpoint();
        // A `.git` directory makes repository discovery pass, then the
        // named program cannot execute.
        fs::create_dir_all(root.path().join(".git")).unwrap();
        write_file(&checkpoint_dir, "current.json", "{}");
        let err = stage_published_checkpoint_with(
            "beadrs-no-such-git-binary",
            root.path(),
            &checkpoint_dir,
            &["current.json".to_string()],
            &[],
        )
        .expect_err("a missing binary must be an error reason");
        assert!(err.contains("git"), "{}", err);
    }
}
