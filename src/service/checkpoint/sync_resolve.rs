//! `bead sync resolve`: one-command recovery for a git-conflicted checkpoint
//! set. Normative source: the conflicted-checkpoint section of
//! `research/specs/remote-advanced-reconcile-v1.md`.
//!
//! A pull that stops on `.beads/checkpoint` leaves unmerged index entries
//! and marker text inside the published fileset. Every other bead command
//! fails closed on that state; this module is the one sanctioned recovery.
//! It restores the incoming side's verified pointer and objects, merges the
//! live store with them through the existing reconcile machinery, or — when
//! the two sides diverged — through the existing divergent-branch machinery
//! (`restored_branch`), so neither side's history is lost, and republishes
//! and stages exactly the checkpoint fileset so `git rebase --continue` or
//! `git commit` can proceed.
//!
//! Boundary: the command mutates checkpoint files, the live store, and the
//! Git index for checkpoint paths only. Unmerged entries and conflict
//! markers outside `.beads/checkpoint` are reported, never touched; the
//! caller's Git workflow still owns them.

use super::restored_branch::RestoredBranchReport;
use super::*;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Write;
use std::path::Path;

/// The remedy every conflicted-checkpoint report names.
pub const SYNC_RESOLVE_REMEDY: &str =
    "run `bead sync resolve` to restore the incoming checkpoint side and merge both histories";

/// The receipt extension naming a conflict-branch merge. Doctor's
/// foreign-origin recognition keys on this exact key, so the imported
/// branch stays doctor-clean (see [`import_conflict_branch`]).
const RECEIPT_EXTENSION: &str = "restored_branch_reconciliation";

/// The per-event extension recording a branch event's original identity —
/// the same key the restored-branch machinery uses, for the same reason.
const EVENT_ORIGIN_EXTENSION: &str = "restored_branch_origin";

/// Which side of a conflicted fileset [`resolve_conflicts`] restored.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum RestoredSide {
    /// The stage-2 ("ours" during a rebase, i.e. the pulled upstream)
    /// version verified and was not the locally recorded generation.
    Ours,
    /// The stage-3 ("theirs" during a merge, i.e. the pulled remote)
    /// version verified and was not the locally recorded generation.
    Theirs,
}

impl RestoredSide {
    pub fn as_str(&self) -> &'static str {
        match self {
            RestoredSide::Ours => "ours (stage 2)",
            RestoredSide::Theirs => "theirs (stage 3)",
        }
    }
}

/// What one [`resolve_conflicts`] run found and did.
#[derive(Debug, Default, serde::Serialize)]
pub struct ResolveReport {
    /// Unmerged index entries under the checkpoint pathspec before the run.
    pub unmerged_paths: Vec<String>,
    /// Checkpoint files whose worktree content carries conflict markers.
    pub marker_paths: Vec<String>,
    /// Which verified side was restored; absent when nothing was conflicted
    /// or the run is a dry run.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub restored_side: Option<RestoredSide>,
    /// The generation id of the restored incoming pointer.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub incoming_generation: Option<String>,
    /// Reconcile merge counts, when the non-divergent machinery merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reconciled: Option<serde_json::Value>,
    /// Divergent-branch import counts, when that machinery merged.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch_imported: Option<serde_json::Value>,
    /// Checkpoint-relative paths staged into the Git index.
    pub staged: Vec<String>,
    pub dry_run: bool,
}

impl ResolveReport {
    /// True when the workspace had no checkpoint conflict to resolve.
    pub fn nothing_to_resolve(&self) -> bool {
        self.unmerged_paths.is_empty() && self.marker_paths.is_empty()
    }
}

/// A `git` invocation that reads without taking a lock or spawning a daemon
/// (the ADR-013 read-only discipline; resolve's only index write goes
/// through the ADR-018 staging module).
fn read_only_git(workspace_root: &Path, args: &[&str]) -> Result<Vec<u8>, String> {
    let output = std::process::Command::new("git")
        .current_dir(workspace_root)
        .arg("--no-optional-locks")
        .args(["-c", "core.fsmonitor=false"])
        .args(["-c", "core.untrackedCache=false"])
        .args(args)
        .output()
        .map_err(|e| format!("git could not be executed: {}", e))?;
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr)
            .lines()
            .next()
            .unwrap_or("git failed")
            .trim()
            .to_string())
    }
}

/// Unmerged index entries under `pathspec`: (path, object sha, stage).
fn unmerged_entries(
    workspace_root: &Path,
    pathspec: &str,
) -> Result<Vec<(String, String, i64)>, String> {
    let raw = read_only_git(workspace_root, &["ls-files", "-u", "-z", "--", pathspec])?;
    let mut entries = Vec::new();
    for record in raw.split(|b| *b == 0) {
        if record.is_empty() {
            continue;
        }
        let text = String::from_utf8_lossy(record);
        let Some((meta, path)) = text.split_once('\t') else {
            continue;
        };
        let mut fields = meta.split_whitespace();
        let (_mode, sha, stage) = match (fields.next(), fields.next(), fields.next()) {
            (Some(m), Some(s), Some(st)) => (m, s.to_string(), st.parse::<i64>().unwrap_or(0)),
            _ => continue,
        };
        entries.push((path.to_string(), sha, stage));
    }
    Ok(entries)
}

/// The content of one index object.
fn blob_bytes(workspace_root: &Path, sha: &str) -> Result<Vec<u8>, String> {
    read_only_git(workspace_root, &["cat-file", "blob", sha])
}

/// Conflict markers in a file's bytes: a line beginning with a Git merge
/// conflict start or end marker. The `=======` midpoint is deliberately not
/// a signature — it appears in ordinary prose and JSONL prose fields.
fn has_conflict_markers(bytes: &[u8]) -> bool {
    bytes
        .split(|b| *b == b'\n')
        .any(|line| line.starts_with(b"<<<<<<<") || line.starts_with(b">>>>>>>"))
}

/// Every file under `dir`, as checkpoint-relative forward-slash paths.
fn collect_files(dir: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_files(&path, out);
        } else if let Ok(rel) = path.strip_prefix(dir) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

/// Scan the workspace for a git-conflicted checkpoint: unmerged index
/// entries under `.beads/checkpoint` plus marker text in the fileset's
/// worktree content. Read-only; never spawns a subprocess outside a
/// repository.
pub fn scan_conflicts(workspace_root: &Path, checkpoint_dir: &Path) -> ConflictScan {
    let mut scan = ConflictScan::default();
    if crate::service::git::repository_encloses(workspace_root) {
        scan.unmerged = unmerged_entries(workspace_root, crate::service::git::CHECKPOINT_PATHSPEC)
            .unwrap_or_default()
            .into_iter()
            .map(|(path, _, _)| path)
            .collect::<Vec<_>>();
        scan.unmerged.sort();
        scan.unmerged.dedup();
    }
    let mut files = Vec::new();
    collect_files(checkpoint_dir, &mut files);
    // Only the git-text-merged files can carry markers: pointers and the
    // monolithic view. Object files are content-addressed — a conflicted
    // object is an add/add without markers, covered by the unmerged scan,
    // and hashing catches tampering — so scanning them would read the
    // whole object store on every mutation for no signal.
    files.retain(|path| {
        matches!(
            path.as_str(),
            "current.json" | "previous.json" | "forensic.jsonl"
        )
    });
    for path in files {
        if let Ok(bytes) = std::fs::read(checkpoint_dir.join(&path)) {
            if has_conflict_markers(&bytes) {
                scan.markers.push(path);
            }
        }
    }
    scan
}

/// The conflict scan behind [`resolve_conflicts`], exposed for reporting.
#[derive(Debug, Default, Clone)]
pub struct ConflictScan {
    pub unmerged: Vec<String>,
    pub markers: Vec<String>,
}

impl ConflictScan {
    pub fn is_empty(&self) -> bool {
        self.unmerged.is_empty() && self.markers.is_empty()
    }
}

/// One candidate fileset reconstructed from one index stage.
#[derive(Clone)]
struct Candidate {
    side: RestoredSide,
    generation_id: String,
    root_sha256: String,
    /// checkpoint-relative path -> stage blob bytes.
    files: Vec<(String, Vec<u8>)>,
    /// Unmerged paths this side deleted (no blob at this stage).
    deleted: Vec<String>,
}

impl Candidate {
    fn pointer(&self) -> Result<serde_json::Value, String> {
        let bytes = &self
            .files
            .iter()
            .find(|(path, _)| path == "current.json")
            .ok_or("candidate has no current.json")?
            .1;
        serde_json::from_slice(bytes).map_err(|e| format!("current.json does not parse: {}", e))
    }
}

/// Verify a candidate against the worktree checkpoint directory: pointer
/// shape, root hash, unresolved tombstones, and the monolithic view. Object
/// files are content-addressed, so they do not conflict; they are read
/// from the worktree.
fn verify_candidate(
    candidate: &mut Candidate,
    checkpoint_dir: &Path,
    first_recovered_object: usize,
) -> Result<(), String> {
    let pointer = candidate.pointer()?;
    let mode = pointer
        .get("mode")
        .and_then(|v| v.as_str())
        .ok_or("pointer declares no mode")?;
    if mode == "set-v2" {
        let staging = stage_candidate(candidate, checkpoint_dir).map_err(|e| e.to_string())?;
        let staged = staging.path().join("checkpoint");
        for name in ["current.json", "previous.json"] {
            let path = staged.join(name);
            if name == "previous.json" && !path.exists() {
                continue;
            }
            let pointer = read_restore_pointer(&path).map_err(|e| e.to_string())?;
            verify_restore_source(&path, &pointer.generation_id).map_err(|e| e.to_string())?;
        }
        if first_recovered_object < candidate.files.len() {
            let referenced = fileset_present(&staged).map_err(|e| e.to_string())?;
            let recovered = candidate.files.split_off(first_recovered_object);
            candidate.files.extend(
                recovered
                    .into_iter()
                    .filter(|(path, _)| referenced.contains(path)),
            );
        }
        return Ok(());
    }
    if mode != "monolithic" && mode != "sharded" {
        return Err(format!("unsupported pointer mode: {}", mode));
    }
    if pointer
        .get("store_uuid")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .is_empty()
    {
        return Err("pointer has an empty store UUID".to_string());
    }
    let root_path = pointer
        .get("active_root")
        .and_then(|r| r.get("path"))
        .and_then(|v| v.as_str())
        .ok_or("pointer declares no active root path")?;
    let root_sha = pointer
        .get("active_root")
        .and_then(|r| r.get("sha256"))
        .and_then(|v| v.as_str())
        .ok_or("pointer declares no active root hash")?;
    let root_bytes = match candidate.files.iter().find(|(path, _)| path == root_path) {
        Some((_, bytes)) => bytes.clone(),
        None => std::fs::read(checkpoint_dir.join(root_path))
            .map_err(|_| format!("root object {} missing from the worktree", root_path))?,
    };
    let actual = format!("{:x}", Sha256::digest(&root_bytes));
    if actual != root_sha {
        return Err(format!(
            "root object {} hashes to {} but the pointer declares {}",
            root_path, actual, root_sha
        ));
    }
    if let Some(deleted) = pointer.get("deleted_paths").and_then(|v| v.as_array()) {
        for path in deleted.iter().filter_map(|v| v.as_str()) {
            if checkpoint_dir.join(path).exists() && !candidate.deleted.iter().any(|d| d == path) {
                return Err(format!("unresolved tombstone: {}", path));
            }
        }
    }
    if mode == "monolithic" {
        let view = match candidate
            .files
            .iter()
            .find(|(path, _)| path == "forensic.jsonl")
        {
            Some((_, bytes)) => bytes.clone(),
            None => std::fs::read(checkpoint_dir.join("forensic.jsonl"))
                .map_err(|_| "monolithic view forensic.jsonl missing".to_string())?,
        };
        if view != root_bytes {
            return Err(
                "forensic.jsonl view is not byte-identical to the pointer-selected root"
                    .to_string(),
            );
        }
    }
    Ok(())
}

/// The locally recorded generation: (generation id, root hash). The side
/// matching it is the local flush, never the incoming side.
fn recorded_generation(conn: &rusqlite::Connection) -> Option<(String, String)> {
    conn.query_row(
        "SELECT current_generation_id, current_root_sha256 FROM checkpoint_state WHERE id = 1",
        [],
        |row| {
            Ok((
                row.get::<_, Option<String>>(0)?,
                row.get::<_, Option<String>>(1)?,
            ))
        },
    )
    .ok()
    .and_then(|(generation, hash)| match (generation, hash) {
        (Some(g), Some(h)) => Some((g, h)),
        _ => None,
    })
}

/// Reconstruct the stage-2 and stage-3 candidates from the unmerged index
/// entries and keep the ones whose fileset verifies.
///
/// `git ls-files` reports paths relative to the repository root, so an
/// entry under `CHECKPOINT_PATHSPEC` carries the `.beads/checkpoint/`
/// prefix; the candidate fileset is checkpoint-relative (pointer lookups,
/// `apply_candidate` writes, and staging deletions all key on bare names
/// like `current.json`), so the prefix is stripped here.
fn index_candidates(
    workspace_root: &Path,
    entries: &[(String, String, i64)],
) -> Result<Vec<Candidate>> {
    let checkpoint_relative = |path: &str| {
        path.strip_prefix(crate::service::git::CHECKPOINT_PATHSPEC)
            .unwrap_or(path)
            .trim_start_matches('/')
            .to_string()
    };
    let mut candidates = Vec::new();
    for (side, stage) in [(RestoredSide::Ours, 2i64), (RestoredSide::Theirs, 3)] {
        let mut files = Vec::new();
        let mut deleted = Vec::new();
        for (path, sha, entry_stage) in entries {
            if *entry_stage == stage {
                let bytes = blob_bytes(workspace_root, sha).map_err(|error| {
                    anyhow!("Cannot read checkpoint Git stage {stage} at {path}: {error}")
                })?;
                files.push((checkpoint_relative(path), bytes));
            }
        }
        if files.is_empty() {
            continue;
        }
        for (path, _, _) in entries {
            let rel = checkpoint_relative(path);
            if !files.iter().any(|(p, _)| *p == rel) && !deleted.contains(&rel) {
                deleted.push(rel);
            }
        }
        let candidate = Candidate {
            side: side.clone(),
            generation_id: String::new(),
            root_sha256: String::new(),
            files,
            deleted,
        };
        if let Ok(pointer) = candidate.pointer() {
            candidates.push(Candidate {
                generation_id: pointer
                    .get("generation_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                root_sha256: pointer
                    .get("active_root")
                    .and_then(|r| r.get("sha256"))
                    .and_then(|v| v.as_str())
                    .unwrap_or_default()
                    .to_string(),
                side,
                ..candidate
            });
        }
    }
    Ok(candidates)
}

/// List the regular checkpoint artifacts in one committed Git tree.
fn checkpoint_git_tree(workspace_root: &Path, tree: &str) -> Result<BTreeMap<String, String>> {
    let listing = read_only_git(
        workspace_root,
        &["ls-tree", "-r", "-z", tree, "--", ".beads/checkpoint"],
    )
    .map_err(|error| anyhow!(error))?;
    let mut blobs = BTreeMap::new();
    for entry in std::str::from_utf8(&listing)?
        .split('\0')
        .filter(|entry| !entry.is_empty())
    {
        let (meta, path) = entry
            .split_once('\t')
            .ok_or_else(|| anyhow!("Malformed checkpoint Git tree row"))?;
        let path = path
            .strip_prefix(".beads/checkpoint/")
            .ok_or_else(|| anyhow!("Unexpected checkpoint Git path"))?;
        if !matches!(path, "current.json" | "previous.json" | "forensic.jsonl")
            && !is_generation_object_path(path)
        {
            continue;
        }
        let mut fields = meta.split_whitespace();
        if fields.next() != Some("100644") || fields.next() != Some("blob") {
            bail!("Checkpoint Git tree path is not a regular file: {path}");
        }
        let oid = fields
            .next()
            .ok_or_else(|| anyhow!("Missing checkpoint Git blob identity"))?;
        blobs.insert(path.to_owned(), oid.to_owned());
    }
    Ok(blobs)
}

/// A clean index entry is not proof that its separate worktree copy is
/// safe to replace. Accept both exact native bytes and Git's expected
/// checkout representation (for example, a configured CRLF conversion).
fn verify_stage_zero_retained(workspace_root: &Path, checkpoint_dir: &Path) -> Result<()> {
    let listing = read_only_git(
        workspace_root,
        &[
            "ls-files",
            "--stage",
            "-z",
            "--",
            ".beads/checkpoint/previous.json",
            ".beads/checkpoint/forensic.jsonl",
        ],
    )
    .map_err(|error| anyhow!(error))?;
    for row in std::str::from_utf8(&listing)?
        .split('\0')
        .filter(|row| !row.is_empty())
    {
        let (meta, git_path) = row
            .split_once('\t')
            .ok_or_else(|| anyhow!("Malformed retained checkpoint index row"))?;
        let mut fields = meta.split_whitespace();
        let (Some(mode), Some(oid), Some(stage)) = (fields.next(), fields.next(), fields.next())
        else {
            bail!("Malformed retained checkpoint index row");
        };
        if stage != "0" {
            continue;
        }
        let relative = git_path
            .strip_prefix(".beads/checkpoint/")
            .ok_or_else(|| anyhow!("Unexpected retained checkpoint index path"))?;
        let path = checkpoint_dir.join(relative);
        let metadata = std::fs::symlink_metadata(&path).map_err(|error| {
            anyhow!("Cannot inspect tracked stage-0 checkpoint file {git_path}: {error}")
        })?;
        if !matches!(mode, "100644" | "100755") || !metadata.file_type().is_file() {
            bail!("Tracked stage-0 checkpoint path is not a regular file: {git_path}");
        }
        let actual = std::fs::read(&path).map_err(|error| {
            anyhow!("Cannot read tracked stage-0 checkpoint file {git_path}: {error}")
        })?;
        let staged = blob_bytes(workspace_root, oid).map_err(|error| {
            anyhow!("Cannot read Git index content for stage-0 checkpoint file {git_path}: {error}")
        })?;
        if !matches_checkout_blob(workspace_root, git_path, oid, &actual, &staged) {
            bail!("Tracked stage-0 checkpoint file has unstaged changes: {git_path}");
        }
    }
    Ok(())
}

fn matches_checkout_blob(
    workspace_root: &Path,
    git_path: &str,
    oid: &str,
    actual: &[u8],
    indexed: &[u8],
) -> bool {
    actual == indexed
        || read_only_git(
            workspace_root,
            &["cat-file", "--filters", &format!("--path={git_path}"), oid],
        )
        .is_ok_and(|expected| actual == expected.as_slice())
}

fn authenticated_checkpoint_side(
    workspace_root: &Path,
    stage: i64,
    entries: &[(String, String, i64)],
) -> Result<Option<BTreeMap<String, String>>> {
    let reference = if stage == 2 {
        "HEAD"
    } else if read_only_git(
        workspace_root,
        &["rev-parse", "--verify", "--quiet", "REBASE_HEAD^{commit}"],
    )
    .is_ok()
    {
        "REBASE_HEAD"
    } else {
        "MERGE_HEAD"
    };
    let Ok(commit) = read_only_git(
        workspace_root,
        &["rev-parse", "--verify", "--quiet", reference],
    ) else {
        return Ok(None);
    };
    let Some((_, current_oid, _)) = entries
        .iter()
        .find(|(name, _, number)| name == ".beads/checkpoint/current.json" && *number == stage)
    else {
        return Ok(None);
    };
    let tree = checkpoint_git_tree(workspace_root, std::str::from_utf8(&commit)?.trim())?;
    Ok((tree.get("current.json") == Some(current_oid)).then_some(tree))
}

fn set_v2_selected_root(bytes: &[u8]) -> Option<RestorePointerRoot> {
    let pointer: RestorePointer = serde_json::from_slice(bytes).ok()?;
    (pointer.mode == "set-v2").then_some(pointer.active_root)
}

/// In a rename/rename conflict, Git can put the same merged blob at both
/// paths, once per side. A native pointer still names each original
/// immutable manifest. Verify the paired index and worktree evidence before
/// taking either original from the two authenticated side trees.
fn recover_rename_conflict_roots(
    candidate: &mut Candidate,
    workspace_root: &Path,
    checkpoint_dir: &Path,
    entries: &[(String, String, i64)],
    stage: i64,
    tree: &BTreeMap<String, String>,
) -> Result<()> {
    let roots: Vec<_> = candidate
        .files
        .iter()
        .filter(|(path, _)| matches!(path.as_str(), "current.json" | "previous.json"))
        .filter_map(|(_, data)| set_v2_selected_root(data))
        .collect();
    let opposite_stage = if stage == 2 { 3 } else { 2 };
    for (path, merged_bytes) in &mut candidate.files {
        let Some(root) = roots.iter().find(|root| root.path == *path) else {
            continue;
        };
        let git_path = format!(".beads/checkpoint/{path}");
        let mut own_entries = entries.iter().filter(|(name, _, _)| name == &git_path);
        let (Some((_, merged_oid, own_stage)), None) = (own_entries.next(), own_entries.next())
        else {
            continue;
        };
        let Some(original_oid) = tree.get(path) else {
            continue;
        };
        if *own_stage != stage || merged_oid == original_oid {
            continue;
        }
        let mut partners = entries.iter().filter(|(name, oid, number)| {
            name != &git_path && oid == merged_oid && *number == opposite_stage
        });
        let (Some((other_git_path, _, _)), None) = (partners.next(), partners.next()) else {
            continue;
        };
        if entries
            .iter()
            .filter(|(name, _, _)| name == other_git_path)
            .count()
            != 1
        {
            continue;
        }
        let Some(other_path) = other_git_path.strip_prefix(".beads/checkpoint/") else {
            continue;
        };
        let Some(other_tree) =
            authenticated_checkpoint_side(workspace_root, opposite_stage, entries)?
        else {
            continue;
        };
        if tree.contains_key(other_path) || other_tree.contains_key(path) {
            continue;
        }
        let Some(other_oid) = other_tree.get(other_path) else {
            continue;
        };
        if other_oid == merged_oid || other_oid == original_oid {
            continue;
        }
        let mut other_root = None;
        for pointer in ["current.json", "previous.json"] {
            if let Some(oid) = other_tree.get(pointer) {
                let data = blob_bytes(workspace_root, oid).map_err(|error| anyhow!(error))?;
                if let Some(root) =
                    set_v2_selected_root(&data).filter(|root| root.path == other_path)
                {
                    other_root = Some(root);
                    break;
                }
            }
        }
        let Some(other_root) = other_root else {
            continue;
        };
        let original = blob_bytes(workspace_root, original_oid).map_err(|error| anyhow!(error))?;
        let other = blob_bytes(workspace_root, other_oid).map_err(|error| anyhow!(error))?;
        if format!("{:x}", Sha256::digest(&original)) != root.sha256
            || format!("{:x}", Sha256::digest(&other)) != other_root.sha256
        {
            bail!("Authenticated checkpoint rename roots do not match their native digests");
        }
        for (relative, indexed_path) in [
            (path.as_str(), git_path.as_str()),
            (other_path, other_git_path.as_str()),
        ] {
            let working = checkpoint_dir.join(relative);
            if !std::fs::symlink_metadata(&working)?.file_type().is_file() {
                bail!("Checkpoint rename artifact is not a regular file: {indexed_path}");
            }
            let actual = std::fs::read(&working)?;
            if !matches_checkout_blob(
                workspace_root,
                indexed_path,
                merged_oid,
                &actual,
                merged_bytes,
            ) {
                bail!("Checkpoint rename artifact has unstaged changes: {indexed_path}");
            }
        }
        *merged_bytes = original;
    }
    Ok(())
}

/// Git may cleanly remove an unchanged artifact still referenced by the
/// other side's current or previous generation. Read such paths only from
/// that side's authenticated commit; tracked missing or corrupt files still
/// fail verification. The verified closures select which recovered blobs
/// the application actually needs.
fn recover_git_removed_objects(
    candidate: &mut Candidate,
    workspace_root: &Path,
    checkpoint_dir: &Path,
    entries: &[(String, String, i64)],
    indexed: &BTreeSet<&str>,
) -> Result<usize> {
    if candidate.pointer().map_err(|error| anyhow!(error))?["mode"] != "set-v2" {
        return Ok(candidate.files.len());
    }
    let stage = match &candidate.side {
        RestoredSide::Ours => 2,
        RestoredSide::Theirs => 3,
    };
    let Some(tree) = authenticated_checkpoint_side(workspace_root, stage, entries)? else {
        return Ok(candidate.files.len());
    };

    // Git may resolve a pointer without putting it in the conflict index.
    // Scan the authenticated side's retained view in that case.
    for name in ["previous.json", "forensic.jsonl"] {
        let git_path = format!(".beads/checkpoint/{name}");
        if entries.iter().any(|(path, _, _)| path == &git_path) {
            let staged = entries
                .iter()
                .find(|(path, _, number)| path == &git_path && *number == stage)
                .map(|(_, oid, _)| oid);
            if staged != tree.get(name) {
                bail!("Checkpoint Git stage {stage} at {git_path} does not match the authenticated side");
            }
            continue;
        }
        if let Some(oid) = tree.get(name) {
            let bytes = blob_bytes(workspace_root, oid).map_err(|error| anyhow!(error))?;
            candidate.files.push((name.to_owned(), bytes));
        } else {
            candidate.deleted.push(name.to_owned());
        }
    }
    recover_rename_conflict_roots(
        candidate,
        workspace_root,
        checkpoint_dir,
        entries,
        stage,
        &tree,
    )?;
    let first_recovered_object = candidate.files.len();
    for (path, oid) in tree {
        if !is_generation_object_path(&path)
            || indexed.contains(format!(".beads/checkpoint/{path}").as_str())
        {
            continue;
        }
        match std::fs::symlink_metadata(checkpoint_dir.join(&path)) {
            Ok(_) => continue,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        let bytes = blob_bytes(workspace_root, &oid).map_err(|error| {
            anyhow!("Cannot read Git-removed checkpoint artifact {path}: {error}")
        })?;
        candidate.files.push((path, bytes));
    }
    Ok(first_recovered_object)
}

/// Build a checkpoint view without touching the working pointers.
fn snapshot_checkpoint(checkpoint_dir: &Path) -> Result<tempfile::TempDir> {
    let temporary = tempfile::Builder::new()
        .prefix("bead-sync-resolve-")
        .tempdir()?;
    let staged = temporary.path().join("checkpoint");
    std::fs::create_dir(&staged)?;
    let mut paths = enumerate_generation_objects(checkpoint_dir)?;
    paths.extend(["current.json", "previous.json", "forensic.jsonl"].map(str::to_owned));
    for relative in paths {
        let source = checkpoint_dir.join(&relative);
        if !source.is_file() || source.is_symlink() {
            continue;
        }
        let target = staged.join(&relative);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(source, target)?;
    }
    Ok(temporary)
}

fn stage_candidate(candidate: &Candidate, checkpoint_dir: &Path) -> Result<tempfile::TempDir> {
    let temporary = snapshot_checkpoint(checkpoint_dir)?;
    apply_candidate(candidate, &temporary.path().join("checkpoint"))?;
    Ok(temporary)
}

fn replace_checkpoint_file(path: &Path, bytes: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow!("checkpoint file has no parent"))?;
    std::fs::create_dir_all(parent)?;
    let mut temporary = tempfile::Builder::new()
        .prefix(".resolve-")
        .tempfile_in(parent)?;
    temporary.write_all(bytes)?;
    temporary.as_file().sync_all()?;
    crate::service::checkpoint_io::replace_durable_file(temporary.path(), path)?;
    Ok(())
}

fn restore_working_checkpoint(snapshot: &Path, checkpoint_dir: &Path) -> Result<()> {
    for relative in enumerate_generation_objects(snapshot)? {
        replace_checkpoint_file(
            &checkpoint_dir.join(&relative),
            &std::fs::read(snapshot.join(relative))?,
        )?;
    }
    // The current pointer is the publication boundary and is installed last.
    for name in ["forensic.jsonl", "previous.json", "current.json"] {
        let target = checkpoint_dir.join(name);
        match std::fs::read(snapshot.join(name)) {
            Ok(bytes) => replace_checkpoint_file(&target, &bytes)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if target.is_file() {
                    std::fs::remove_file(target)?;
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    crate::service::checkpoint_io::sync_directory(checkpoint_dir)?;
    Ok(())
}

/// Verify the Git merge base's exact stage-one pointer and root from its
/// immutable tree. Older generation objects may have left the worktree.
fn verified_merge_ancestor(
    workspace_root: &Path,
    stage_one_oid: &str,
) -> Result<Option<RestorePointer>> {
    let bases = if let Ok(replayed) = read_only_git(
        workspace_root,
        &["rev-list", "--parents", "-n", "1", "REBASE_HEAD"],
    ) {
        // The three-way rebase reapplies the stopped commit against its own
        // parent. A multi-parent replay has no unique preimage here.
        let parents: Vec<_> = std::str::from_utf8(&replayed)?.split_whitespace().collect();
        let [_, parent] = parents.as_slice() else {
            return Ok(None);
        };
        parent.as_bytes().to_vec()
    } else if let Ok(bases) = read_only_git(
        workspace_root,
        &["merge-base", "--all", "HEAD", "MERGE_HEAD"],
    ) {
        bases
    } else {
        return Ok(None);
    };
    let bases = std::str::from_utf8(&bases)?;
    let mut lines = bases.lines();
    let Some(base) = lines.next() else {
        return Ok(None);
    };
    if lines.next().is_some() {
        return Ok(None);
    }
    let tree = checkpoint_git_tree(workspace_root, base)?;
    if tree.get("current.json").map(String::as_str) != Some(stage_one_oid) {
        return Ok(None);
    }
    let temporary = tempfile::Builder::new()
        .prefix("bead-sync-ancestor-")
        .tempdir()?;
    for (path, oid) in tree {
        if path == "previous.json" {
            continue;
        }
        let target = temporary.path().join(&path);
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(
            target,
            blob_bytes(workspace_root, &oid).map_err(|e| anyhow!(e))?,
        )?;
    }
    let path = temporary.path().join("current.json");
    if !path.is_file() {
        return Ok(None);
    }
    let pointer = read_restore_pointer(&path)?;
    verify_restore_source(&path, &pointer.generation_id)?;
    Ok(Some(pointer))
}

/// Apply the chosen candidate to the worktree checkpoint directory: write
/// its blobs, remove the paths it deletes, and remove the pointer's
/// tombstones. Returns checkpoint-relative deletions for staging.
fn candidate_removals(candidate: &Candidate, checkpoint_dir: &Path) -> Result<Vec<String>> {
    let allowed = |path: &str| {
        matches!(path, "current.json" | "previous.json" | "forensic.jsonl")
            || is_generation_object_path(path)
    };
    if candidate.files.iter().any(|(path, _)| !allowed(path))
        || candidate.deleted.iter().any(|path| !allowed(path))
    {
        bail!("unexpected path in the conflicted checkpoint fileset");
    }
    let mut removals = candidate.deleted.clone();
    if let Ok(pointer) = candidate.pointer() {
        if let Some(deleted) = pointer.get("deleted_paths").and_then(|v| v.as_array()) {
            for path in deleted.iter().filter_map(|v| v.as_str()) {
                if !is_generation_object_path(path) {
                    bail!("invalid checkpoint tombstone: {}", path);
                }
                if !removals.iter().any(|r| r == path) {
                    removals.push(path.to_string());
                }
            }
        }
    }
    for relative in candidate
        .files
        .iter()
        .map(|(path, _)| path)
        .chain(&removals)
    {
        let mut path = checkpoint_dir.to_path_buf();
        let mut components = Path::new(relative).components().peekable();
        while let Some(component) = components.next() {
            path.push(component);
            match std::fs::symlink_metadata(&path) {
                Ok(metadata)
                    if metadata.is_symlink()
                        || metadata.is_dir() != components.peek().is_some() =>
                {
                    bail!("checkpoint path has an unexpected file type: {}", relative);
                }
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => break,
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(removals)
}

fn apply_candidate(candidate: &Candidate, checkpoint_dir: &Path) -> Result<Vec<String>> {
    let removals = candidate_removals(candidate, checkpoint_dir)?;
    for (path, bytes) in candidate
        .files
        .iter()
        .filter(|(path, _)| path != "current.json")
    {
        replace_checkpoint_file(&checkpoint_dir.join(path), bytes)?;
    }
    for path in &removals {
        let target = checkpoint_dir.join(path);
        if target.is_file() {
            std::fs::remove_file(&target).map_err(|e| anyhow!("{}: {}", target.display(), e))?;
        }
    }
    if let Some((path, bytes)) = candidate
        .files
        .iter()
        .find(|(path, _)| path == "current.json")
    {
        replace_checkpoint_file(&checkpoint_dir.join(path), bytes)?;
    }
    Ok(removals)
}

/// Authenticate the last committed local merge against a verified source.
/// Both receipt families retain the existing staged-content digest. The
/// divergent resolver additionally records the verified manifest root.
fn completed_merge(
    conn: &rusqlite::Connection,
    source: &Path,
    pointer: &RestorePointer,
) -> Result<bool> {
    let staged = stage_pointer_checkpoint(source)?;
    let (sequence, uuid) = get_workspace_state(conn)?;
    if uuid != pointer.store_uuid || staged.store_uuid != uuid {
        return Ok(false);
    }
    let mut query = conn.prepare(
        "SELECT r.receipt_id, r.source_root_sha256, r.actor, r.created_at, r.receipt_sha256, e.detail
         FROM provenance_receipts r JOIN events e ON r.summary_event_identity = 'local-' || e.sequence
         WHERE e.sequence = ?1 AND e.issue_id IS NULL AND e.kind = ?2 AND e.actor = r.actor
           AND COALESCE(e.origin_store_uuid, ?3) = ?3
           AND r.kind = 'merge' AND r.result = 'success'
           AND r.source_store_uuid = ?3 AND r.target_store_uuid = ?3
           AND r.source_root_sha256 = ?4",
    )?;
    let mut rows = query.query(params![
        sequence,
        format!("checkpoint_{}", pointer.mode),
        uuid,
        &staged.input_hash
    ])?;
    let Some(row) = rows.next()? else {
        return Ok(false);
    };
    let id: String = row.get(0)?;
    let digest: String = row.get(1)?;
    let actor: String = row.get(2)?;
    let time: String = row.get(3)?;
    let receipt_hash: String = row.get(4)?;
    let detail: serde_json::Value = serde_json::from_str(&row.get::<_, String>(5)?)?;
    if rows.next()?.is_some() {
        bail!("Ambiguous local merge receipt for the verified checkpoint");
    }
    let mut hasher = Sha256::new();
    for field in [id.as_str(), "merge", &digest, &actor, &time, "success"] {
        hasher.update(field);
    }
    if format!("{:x}", hasher.finalize()) != receipt_hash {
        bail!("Local merge receipt digest does not verify");
    }
    let regular = digest == staged.input_hash
        && detail["source_root_hash"].as_str() == Some(digest.as_str())
        && detail["source_store_uuid"].as_str() == Some(uuid.as_str());
    let proof = &detail[RECEIPT_EXTENSION];
    let divergent = id == format!("resolved-branch-{digest}")
        && proof["source_root_sha256"].as_str() == Some(digest.as_str())
        && proof["source_checkpoint_root_sha256"]
            .as_str()
            .is_none_or(|root| root == pointer.active_root.sha256);
    Ok(regular || divergent)
}

/// If publication succeeded but Git staging failed, the working generation
/// and its stored merge receipt authenticate the one resolved incoming side.
fn published_resolution<'a>(
    conn: &rusqlite::Connection,
    checkpoint_base: &Path,
    candidates: &'a [Candidate],
    recorded: Option<&(String, String)>,
) -> Result<Option<&'a Candidate>> {
    let checkpoint_dir = checkpoint_base.join("checkpoint");
    let current_path = checkpoint_dir.join("current.json");
    let Ok(current) = read_restore_pointer(&current_path) else {
        return Ok(None);
    };
    if !recorded.is_some_and(|(generation, root)| {
        generation == &current.generation_id && root == &current.active_root.sha256
    }) {
        return Ok(None);
    }
    let previous_path = checkpoint_dir.join("previous.json");
    let previous = read_restore_pointer(&previous_path)?;
    let Some(incoming) = candidates.iter().find(|candidate| {
        candidate.generation_id == previous.generation_id
            && candidate.root_sha256 == previous.active_root.sha256
    }) else {
        return Ok(None);
    };
    verify_restore_source(&current_path, &current.generation_id)?;
    verify_restore_source(&previous_path, &previous.generation_id)?;
    if !completed_merge(conn, &previous_path, &previous)? {
        return Ok(None);
    }
    if crate::service::reconcile::classify(conn, checkpoint_base)?.relationship
        != crate::service::reconcile::SyncRelationship::Aligned
    {
        bail!("Published resolution no longer agrees with the live store");
    }
    Ok(Some(incoming))
}

fn stage_resolution(
    publication: &CheckpointPublicationLock,
    workspace_root: &Path,
    checkpoint_dir: &Path,
    removals: &[String],
    unmerged: &[(String, String, i64)],
) -> Result<Vec<String>> {
    let staged = (|| -> Result<Vec<String>> {
        let present = fileset_present(checkpoint_dir)?;
        let mut deleted = fileset_deleted(checkpoint_dir)?;
        deleted.extend(removals.iter().cloned());
        // Set v2 publishers prune unreferenced objects structurally instead
        // of carrying tombstone arrays. If a pruned native object still has
        // conflict-stage entries, stage just its observed deletion.
        for (path, _, _) in unmerged {
            if let Some(relative) = path.strip_prefix(".beads/checkpoint/") {
                if is_generation_object_path(relative)
                    && std::fs::symlink_metadata(checkpoint_dir.join(relative))
                        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
                {
                    deleted.push(relative.to_owned());
                }
            }
        }
        deleted.retain(|path| !present.contains(path));
        deleted.sort();
        deleted.dedup();
        crate::service::git_stage::stage_published_checkpoint_holding(
            publication,
            workspace_root,
            checkpoint_dir,
            &present,
            &deleted,
        )
        .map_err(|e| anyhow!(e))
    })();
    staged.map_err(|e| anyhow!("Merge and checkpoint were published, but Git staging failed: {}. Fix Git staging and rerun bead sync resolve.", e))
}

/// `bead sync resolve`: resolve a git-conflicted checkpoint set.
///
/// Requires `--actor` like every recovery input. Refuses when nothing is
/// conflicted only in the sense of doing nothing: a clean workspace gets an
/// exit-0 no-op report. Divergence follows the existing divergent-branch
/// rules; a suffix that edits an issue it did not create is refused and
/// nothing is silently dropped.
pub fn resolve_conflicts(
    store: &mut SqliteStore,
    workspace_root: &Path,
    checkpoint_base: &Path,
    actor: &str,
    dry_run: bool,
) -> Result<ResolveReport> {
    validate_restore_actor(actor)?;
    let checkpoint_dir = checkpoint_base.join("checkpoint");
    if [checkpoint_base, &checkpoint_dir]
        .into_iter()
        .any(Path::is_symlink)
    {
        bail!("sync resolve requires a regular workspace checkpoint directory");
    }
    let scan = scan_conflicts(workspace_root, &checkpoint_dir);
    let mut report = ResolveReport {
        unmerged_paths: scan.unmerged.clone(),
        marker_paths: scan.markers.clone(),
        dry_run,
        ..Default::default()
    };
    if scan.is_empty() {
        return Ok(report);
    }
    if !crate::service::git::repository_encloses(workspace_root) {
        return Err(anyhow!(
            "sync resolve refused: the checkpoint is conflicted but the workspace is not in a \
             Git repository, so there is no incoming side to restore"
        ));
    }

    // Serialize against publication and concurrent recovery, exactly like
    // the other explicit recovery paths.
    let preview_lock = dry_run.then(tempfile::tempdir).transpose()?;
    let lock_path = preview_lock
        .as_ref()
        .map_or(checkpoint_dir.as_path(), |directory| directory.path());
    let publication = acquire_checkpoint_publication_lock(lock_path)?;

    let entries = unmerged_entries(workspace_root, crate::service::git::CHECKPOINT_PATHSPEC)
        .map_err(|e| anyhow!("sync resolve: git ls-files failed: {}", e))?;
    if entries.is_empty() {
        // Marker-only conflict: committed marker text. Fail closed naming
        // the manual recipe; markers are damage, not a merge in progress.
        return Err(anyhow!(format!(
            "sync resolve refused: checkpoint files carry conflict markers without unmerged \
             index entries (markers: {}); the damage is already committed and needs operator \
             forensics, not an automated side choice",
            scan.markers.join(", ")
        )));
    }

    let mut candidates = index_candidates(workspace_root, &entries)?;
    let recorded = {
        let conn = store.conn();
        recorded_generation(conn)
    };
    let is_local = |c: &Candidate| {
        recorded.as_ref().is_some_and(|(generation, hash)| {
            c.generation_id == *generation && c.root_sha256 == *hash
        })
    };
    if !candidates.iter().any(is_local) {
        if let Some(incoming) = published_resolution(
            store.conn(),
            checkpoint_base,
            &candidates,
            recorded.as_ref(),
        )? {
            report.incoming_generation = Some(incoming.generation_id.clone());
            report.restored_side = Some(incoming.side.clone());
            if !dry_run {
                report.staged = stage_resolution(
                    &publication,
                    workspace_root,
                    &checkpoint_dir,
                    &incoming.deleted,
                    &entries,
                )?;
            }
            return Ok(report);
        }
    }
    if candidates.iter().any(|candidate| {
        candidate
            .pointer()
            .is_ok_and(|pointer| pointer["mode"] == "set-v2")
    }) {
        verify_stage_zero_retained(workspace_root, &checkpoint_dir)?;
    }
    let index_paths = read_only_git(
        workspace_root,
        &[
            "ls-files",
            "-z",
            "--",
            crate::service::git::CHECKPOINT_PATHSPEC,
        ],
    )
    .map_err(|error| anyhow!(error))?;
    let indexed = std::str::from_utf8(&index_paths)?
        .split('\0')
        .collect::<BTreeSet<_>>();
    let mut rejected = Vec::new();
    candidates.retain_mut(|candidate| {
        let verified = recover_git_removed_objects(
            candidate,
            workspace_root,
            &checkpoint_dir,
            &entries,
            &indexed,
        )
        .and_then(|first| {
            verify_candidate(candidate, &checkpoint_dir, first).map_err(|error| anyhow!(error))
        });
        if let Err(error) = verified {
            rejected.push(format!("{}: {error}", candidate.side.as_str()));
            false
        } else {
            true
        }
    });
    let local = candidates.iter().find(|candidate| is_local(candidate));
    let incoming: Candidate = match candidates
        .iter()
        .filter(|c| !is_local(c))
        .collect::<Vec<_>>()
        .as_slice()
    {
        [one] => (*one).clone(),
        [] => {
            return Err(anyhow!(format!(
                "sync resolve refused: neither conflicted side verifies as the incoming \
                 checkpoint (verified sides: {}; rejected sides: {}); the local generation is {:?} - recover with \
                 `bead restore --source .beads/checkpoint --generation <GEN> --actor <WHO>`",
                candidates
                    .iter()
                    .map(|c| c.side.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
                rejected.join("; "),
                recorded.as_ref().map(|(g, _)| g.as_str()).unwrap_or("none")
            )))
        }
        _ => {
            return Err(anyhow!(
                "sync resolve refused: both conflicted sides verify and neither is the \
                 locally recorded generation; which side is incoming cannot be proven, so \
                 nothing is restored"
            ))
        }
    };
    let local = local.ok_or_else(|| {
        anyhow!("sync resolve refused: the locally recorded checkpoint closure could not be verified for retained-generation inspection ({})", rejected.join("; "))
    })?;
    report.incoming_generation = Some(incoming.generation_id.clone());
    report.restored_side = Some(incoming.side.clone());
    let staged = stage_candidate(&incoming, &checkpoint_dir)?;
    let incoming_checkpoint = staged.path().join("checkpoint");
    // A marker-filled worktree supplies no trustworthy scan coverage. Scan
    // both authenticated sides, including their previous generations.
    let staged_local = stage_candidate(local, &checkpoint_dir)?;
    let local_checkpoint = staged_local.path().join("checkpoint");
    let retained = [incoming_checkpoint.as_path(), local_checkpoint.as_path()];
    candidate_removals(&incoming, &checkpoint_dir)?;
    let working_snapshot = (!dry_run)
        .then(|| snapshot_checkpoint(&checkpoint_dir))
        .transpose()?;
    let mut config = super::load_checkpoint_config(checkpoint_base)?;
    // The resolver stages once, with error reporting and an authenticated retry.
    config.auto_stage = Some(false);

    // Both modes reconcile the same isolated input. Only a successful live
    // merge may replace the working checkpoint pointers.
    let verdict = {
        let conn = store.conn();
        crate::service::reconcile::classify(conn, staged.path())?
    };
    match verdict.relationship {
        crate::service::reconcile::SyncRelationship::RemoteAdvanced => {
            // The same native merge used by reconcile, under the verdict
            // and publication lock already held by this command.
            let result = super::import_resolved_checkpoint_holding(
                &publication,
                store,
                &incoming_checkpoint,
                actor,
                dry_run,
                &retained,
            )?;
            report.reconciled = Some(serde_json::json!({
                "issues_inserted": result.inserted,
                "issues_updated": result.updated,
                "events_imported": result.events_imported,
            }));
        }
        crate::service::reconcile::SyncRelationship::CoveredAheadIntegrityFailure => {
            let qualifier = verdict.failed_qualifier.clone().unwrap_or_default();
            if !qualifier.contains("event-stream") {
                return Err(anyhow!(format!(
                    "sync resolve refused: the restored incoming checkpoint fails qualifier \
                     `{}` - this is not a merge shape; run `bead doctor`",
                    qualifier
                )));
            }
            let mut local_roots = Vec::new();
            for name in ["current.json", "previous.json"] {
                let path = local_checkpoint.join(name);
                if path.is_file() {
                    let pointer = read_restore_pointer(&path)?;
                    verify_restore_source(&path, &pointer.generation_id)?;
                    local_roots.push((
                        pointer.store_uuid,
                        pointer.snapshot_sequence,
                        pointer.active_root.sha256,
                    ));
                }
            }
            // More than one local mutation can rotate the shared ancestor
            // out of the current and previous pointers. Git's stage-one
            // current pointer still records the immutable common generation.
            if let Some((_, oid, _)) = entries
                .iter()
                .find(|(path, _, stage)| *stage == 1 && path == ".beads/checkpoint/current.json")
            {
                if let Some(ancestor) = verified_merge_ancestor(workspace_root, oid)? {
                    local_roots.push((
                        ancestor.store_uuid,
                        ancestor.snapshot_sequence,
                        ancestor.active_root.sha256,
                    ));
                }
            }
            let imported = import_conflict_branch(
                &publication,
                store,
                &incoming_checkpoint,
                actor,
                dry_run,
                &local_roots,
                &retained,
            )?;
            report.branch_imported = Some(serde_json::json!({
                "events_imported": imported.events_imported,
                "issues_inserted": imported.issues_inserted,
                "branch_origin": imported.branch_origin,
                "boundary": imported.first_original_sequence,
                "already_merged": imported.already_merged,
            }));
        }
        crate::service::reconcile::SyncRelationship::Behind
        | crate::service::reconcile::SyncRelationship::Aligned => {
            // The ordinary append already committed. Require the candidate
            // to be a verified live prefix and the locally issued merge
            // to be the most recent event before resuming publication.
            let path = staged.path().join("checkpoint/current.json");
            let pointer = read_restore_pointer(&path)?;
            verify_restore_source(&path, &pointer.generation_id)?;
            if !completed_merge(store.conn(), &path, &pointer)? {
                bail!("sync resolve refused: incoming history is already covered, but no matching last local merge receipt proves a pending publication");
            }
            report.reconciled = Some(serde_json::json!({"already_merged": true}));
        }
        other => {
            return Err(anyhow!(format!(
                "sync resolve refused: after restoring the incoming side the relationship is \
                 `{}`, which names no merge - run `bead sync status` and `bead doctor`",
                other.as_str()
            )));
        }
    }

    if dry_run {
        return Ok(report);
    }
    let working_snapshot = working_snapshot.expect("live resolution captured working files");
    let published = (|| -> Result<Vec<String>> {
        let removals = apply_candidate(&incoming, &checkpoint_dir)?;
        super::publish_forensic_checkpoint_holding(&publication, store, &config, checkpoint_base)?;
        Ok(removals)
    })();
    let removals = match published {
        Ok(removals) => removals,
        Err(error) => {
            let after = recorded_generation(store.conn());
            if after != recorded {
                // The publisher can report a late cleanup failure after
                // committing checkpoint_state. Reverting the pointers in
                // that state would detach them from their recorded root.
                let proven = published_resolution(
                    store.conn(),
                    checkpoint_base,
                    std::slice::from_ref(&incoming),
                    after.as_ref(),
                );
                if matches!(proven, Ok(Some(_))) {
                    bail!("Merge and checkpoint were published, but final publication cleanup failed: {error}. Fix cleanup and rerun bead sync resolve to stage the published files.");
                }
                let retained = working_snapshot.keep();
                bail!("Merge committed and checkpoint state advanced, but publication could not be confirmed after: {error}. Exact prior working files are retained at {}. Inspect the recorded generation before recovery.", retained.display());
            }
            if let Err(rollback) = restore_working_checkpoint(
                &working_snapshot.path().join("checkpoint"),
                &checkpoint_dir,
            ) {
                let retained = working_snapshot.keep();
                bail!("Merge committed, but checkpoint publication failed: {error}; working checkpoint recovery also failed: {rollback}. Exact working files are retained at {}", retained.display());
            }
            bail!("Merge committed, but checkpoint publication failed: {error}. The working checkpoint was restored. Fix publication and rerun bead sync resolve.");
        }
    };
    report.staged = stage_resolution(
        &publication,
        workspace_root,
        &checkpoint_dir,
        &removals,
        &entries,
    )?;
    Ok(report)
}

/// The present half of the published fileset: whatever either pointer
/// references (the same assembly `sync commit` stages, including the
/// set-v2 structural set), plus the compatibility view when one exists.
fn fileset_present(checkpoint_dir: &Path) -> Result<Vec<String>> {
    let mut present = BTreeSet::new();
    present.insert("current.json".to_string());
    for pointer in ["current.json", "previous.json"] {
        let path = checkpoint_dir.join(pointer);
        if !path.is_file() {
            continue;
        }
        present.insert(pointer.to_owned());
        present.extend(super::read_pointer_referenced_files(&path)?);
    }
    if checkpoint_dir.join("forensic.jsonl").is_file() {
        present.insert("forensic.jsonl".to_string());
    }
    present.retain(|path| !crate::service::git::is_runtime_checkpoint_file(path));
    Ok(present.into_iter().collect())
}

/// The deleted half of the published fileset: tombstones both pointers
/// declare.
fn fileset_deleted(checkpoint_dir: &Path) -> Result<Vec<String>> {
    let mut deleted = BTreeSet::new();
    for pointer in ["current.json", "previous.json"] {
        let path = checkpoint_dir.join(pointer);
        if !path.is_file() {
            continue;
        }
        let content =
            std::fs::read_to_string(&path).map_err(|e| anyhow!("{}: {}", path.display(), e))?;
        let pointer: serde_json::Value = serde_json::from_str(&content)
            .map_err(|e| anyhow!("{} does not parse: {}", pointer, e))?;
        if let Some(paths) = pointer.get("deleted_paths").and_then(|v| v.as_array()) {
            deleted.extend(paths.iter().filter_map(|v| v.as_str()).map(str::to_string));
        }
    }
    deleted.retain(|path| !crate::service::git::is_runtime_checkpoint_file(path));
    Ok(deleted.into_iter().collect())
}

/// A verified recovery event followed by one comment can be replayed without
/// importing the peer's issue rows or touching leases in the live store.
fn restored_comment(
    tx: &Transaction,
    staging: &ForensicStaging,
    source: &Path,
    live: &[EventRecord],
    boundary: i64,
    local_roots: &[(String, i64, String)],
) -> Result<Option<(Issue, SerializedReceipt)>> {
    let mut suffix = staging
        .events
        .iter()
        .filter(|e| e.origin_event_sequence >= boundary);
    let (Some(restore), Some(added), None) = (suffix.next(), suffix.next(), suffix.next()) else {
        return Ok(None);
    };
    if restore.kind != "checkpoint_restored"
        || restore.issue_id.is_some()
        || added.kind != "comment_added"
    {
        return Ok(None);
    }
    let root = restore.detail["source_root_sha256"]
        .as_str()
        .ok_or_else(|| anyhow!("missing restore source root"))?;
    let source_sequence = restore.detail["snapshot_sequence"].as_i64();
    let receipts: Vec<_> = staging
        .receipts
        .iter()
        .filter(|receipt| {
            receipt.kind == "restore"
                && receipt.result == "success"
                && receipt.source_store_uuid == staging.store_uuid
                && receipt.target_store_uuid == staging.store_uuid
                && receipt.source_root_sha256 == root
                && restore.actor.as_deref() == Some(receipt.actor.as_str())
                && restore.detail["issues_restored"].as_i64() == Some(receipt.counts.issues)
                && restore.detail["events_restored"].as_i64() == Some(receipt.counts.events)
                && restore.detail["provenance_receipts_restored"].as_i64()
                    == Some(receipt.counts.provenance_receipts)
        })
        .collect();
    let [receipt] = receipts.as_slice() else {
        bail!("Conflict branch recovery event requires exactly one matching restore receipt");
    };
    let dense_identity = format!("local-{}", restore.origin_event_sequence);
    if receipt.summary_event_identity.as_deref() != Some(dense_identity.as_str())
        || staging.snapshot_sequence != added.origin_event_sequence
    {
        // A sparse restore's receipt names the source's local ingestion
        // sequence. Prove it against the retained closure ending at restore.
        let previous_path = source.join("previous.json");
        let previous_pointer = read_restore_pointer(&previous_path)?;
        let previous = verify_restore_source(&previous_path, &previous_pointer.generation_id)?;
        let expected_previous = &staging.events[..staging.events.len() - 1];
        let receipt_in_previous = previous
            .staging
            .receipts
            .iter()
            .find(|prior| prior.receipt_id == receipt.receipt_id)
            .map(serde_json::to_value)
            .transpose()?;
        let source_ingestion = format!("local-{}", previous_pointer.snapshot_sequence);
        if previous_pointer.store_uuid != staging.store_uuid
            || previous_pointer.snapshot_sequence >= staging.snapshot_sequence
            || receipt.summary_event_identity.as_deref() != Some(source_ingestion.as_str())
            || serde_json::to_value(&previous.staging.events)?
                != serde_json::to_value(expected_previous)?
            || receipt_in_previous != Some(serde_json::to_value(receipt)?)
        {
            bail!("Conflict branch previous generation does not prove the source restore receipt and complete event prefix");
        }
    }
    let receipt_fields = [
        &receipt.receipt_id,
        &receipt.kind,
        &receipt.source_root_sha256,
        &receipt.actor,
        &receipt.created_at,
        &receipt.result,
    ];
    let mut receipt_hasher = Sha256::new();
    for field in receipt_fields {
        receipt_hasher.update(field);
    }
    if source_sequence != Some(boundary - 1)
        || !local_roots.iter().any(|(uuid, sequence, hash)| {
            uuid == &staging.store_uuid && Some(*sequence) == source_sequence && hash == root
        })
        || receipt.counts.events != boundary - 1
        || restore.detail["source_store_uuid"].as_str() != Some(staging.store_uuid.as_str())
        || !restore.detail["replaced_non_empty_target"].is_boolean()
        || root.len() != 64
        || !root.bytes().all(|b| b.is_ascii_hexdigit())
        || format!("{:x}", receipt_hasher.finalize()) != receipt.receipt_sha256
    {
        bail!("Conflict branch restore does not attest the verified shared prefix");
    }

    let id = added
        .issue_id
        .as_deref()
        .ok_or_else(|| anyhow!("Conflict branch comment has no issue"))?;
    let comment_id = added.detail["comment_id"]
        .as_str()
        .ok_or_else(|| anyhow!("Conflict branch comment has no ID"))?;
    if !added.detail["reply_to_id"].is_null() {
        bail!("Conflict branch recovery only supports a root comment");
    }
    if live
        .iter()
        .filter(|event| event.issue_id.as_deref() == Some(id))
        .any(|event| {
            !staging.events.iter().any(|source| {
                source.origin_store_uuid == event.origin_store_uuid
                    && source.origin_event_sequence == event.origin_event_sequence
                    && crate::service::reconcile::public_content_matches(event, source)
            })
        })
    {
        bail!(
            "Conflict branch comment overlaps a locally changed issue: {}",
            id
        );
    }
    let mut issue = staging
        .issues
        .iter()
        .find(|issue| issue.id == id)
        .cloned()
        .ok_or_else(|| anyhow!("Conflict branch comment refers to a missing source issue"))?;
    let live_revision: Option<i64> = tx
        .query_row("SELECT revision FROM issues WHERE id = ?1", [id], |row| {
            row.get(0)
        })
        .optional()?;
    if live_revision.is_none() || live_revision != issue.revision {
        bail!(
            "Conflict branch comment does not match the live issue revision: {}",
            id
        );
    }
    let comments = issue
        .extensions
        .get("comments")
        .and_then(serde_json::Value::as_array)
        .ok_or_else(|| anyhow!("Conflict branch comment is absent from its source issue"))?;
    let comments: Vec<_> = comments
        .iter()
        .filter(|comment| comment["id"].as_str() == Some(comment_id))
        .collect();
    let [comment] = comments.as_slice() else {
        bail!("Conflict branch source must have exactly one matching comment");
    };
    let known_comment_fields = |name: &str| {
        matches!(
            name,
            "id" | "author" | "body" | "reply_to_id" | "resolution_state" | "created_at"
        )
    };
    if !comment
        .as_object()
        .is_some_and(|fields| fields.keys().all(|key| known_comment_fields(key)))
        || comment["author"].as_str() != added.actor.as_deref()
        || !comment["reply_to_id"].is_null()
        || comment["resolution_state"].as_str() != Some("unresolved")
    {
        bail!("Conflict branch comment content disagrees with its creation event");
    }
    let exists: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM comments WHERE id = ?1)",
        [comment_id],
        |row| row.get(0),
    )?;
    if exists {
        bail!(
            "Conflict branch comment ID already exists in the live store: {}",
            comment_id
        );
    }
    let comment = serde_json::json!([comment]);
    issue.extensions.insert("comments".to_string(), comment);
    Ok(Some((issue, (*receipt).clone())))
}

/// The divergent-branch import for a resolved conflict: the restored
/// branch machinery of [`restored_branch::import_restored_branch`], with
/// the boundary derived from the first wire identity the incoming stream
/// does not share with the live store. The same rules hold: the shared
/// prefix must be identical, the incoming suffix may only create new
/// issues and update or label those, and a repeated merge of the same
/// immutable source is a no-op. Doctor recognizes the imported branch
/// through the same receipt contract as a restored branch.
///
/// The publication lock arrives as a parameter because the only caller,
/// [`resolve_conflicts`], already holds it across the whole recovery; a
/// nested acquisition on a second file description would self-deadlock.
fn import_conflict_branch(
    _publication: &CheckpointPublicationLock,
    store: &mut SqliteStore,
    source: &Path,
    actor: &str,
    dry_run: bool,
    local_roots: &[(String, i64, String)],
    retained: &[&Path],
) -> Result<RestoredBranchReport> {
    validate_restore_actor(actor)?;
    let source_pointer = source.join("current.json");
    let pointer = read_restore_pointer(&source_pointer)?;
    verify_restore_source(&source_pointer, &pointer.generation_id)?;
    let mut staging = stage_pointer_checkpoint(&source_pointer)?;
    let tx = Transaction::new_unchecked(store.conn(), TransactionBehavior::Immediate)?;
    let (_, target_uuid) = get_workspace_state(&tx)?;
    if staging.store_uuid != target_uuid
        || staging
            .events
            .iter()
            .any(|event| event.origin_store_uuid != target_uuid)
    {
        bail!("Conflict branch requires the same single native origin as the target");
    }
    if staging.redaction_record_count != 0 || !read_all_redaction_records(&tx)?.is_empty() {
        bail!("Conflict branch reconciliation does not reidentify redaction history");
    }

    // Derive the divergence boundary: the first incoming identity the live
    // store lacks or holds with different public content. Everything
    // before it must already exist identically, which the scan itself
    // guarantees.
    let live = read_all_events(&tx)?;
    let live_by_identity: HashMap<(&str, i64), &EventRecord> = live
        .iter()
        .map(|event| {
            (
                (
                    event.origin_store_uuid.as_str(),
                    event.origin_event_sequence,
                ),
                event,
            )
        })
        .collect();
    let boundary = staging
        .events
        .iter()
        .find(|event| {
            match live_by_identity.get(&(
                event.origin_store_uuid.as_str(),
                event.origin_event_sequence,
            )) {
                Some(local) => !crate::service::reconcile::public_content_matches(local, event),
                None => true,
            }
        })
        .ok_or_else(|| {
            anyhow!(
                "the restored incoming side adds no event the live store lacks; there is \
                 nothing to branch-import - verify which side is incoming with `bead sync \
                 status`"
            )
        })?
        .origin_event_sequence;

    let branch_origin = format!(
        "resolved-{:x}",
        Sha256::digest(serde_json::to_vec(
            &serde_json::json!({ "input_hash": staging.input_hash, "boundary": boundary }),
        )?)
    );
    let receipt_id = format!("resolved-branch-{}", staging.input_hash);
    let mut report = RestoredBranchReport {
        source_generation: String::new(),
        source_root_sha256: staging.input_hash.clone(),
        original_store_uuid: target_uuid.clone(),
        branch_origin: branch_origin.clone(),
        first_original_sequence: boundary,
        events_imported: 0,
        issues_inserted: 0,
        existing_issues_preserved: 0,
        dry_run,
        already_merged: false,
        receipt_id: receipt_id.clone(),
    };
    let prior: Option<String> = tx
        .query_row(
            "SELECT extensions_json FROM provenance_receipts WHERE receipt_id = ?1",
            [&receipt_id],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(prior) = prior {
        let prior: serde_json::Value = serde_json::from_str(&prior)?;
        let proof = &prior["restored_branch_reconciliation"];
        if proof["source_root_sha256"] != staging.input_hash
            || proof["branch_origin"] != branch_origin
            || proof["first_original_sequence"].as_i64() != Some(boundary)
        {
            bail!("Conflict branch reconciliation receipt identity conflict");
        }
        report.already_merged = true;
        return Ok(report);
    }

    let live_attempts: HashMap<String, serde_json::Value> = read_all_attempt_outcomes(&tx)?
        .into_iter()
        .map(|record| Ok((record.receipt_id.clone(), serde_json::to_value(record)?)))
        .collect::<Result<_>>()?;
    for outcome in &staging.attempt_outcomes {
        if live_attempts.get(&outcome.receipt_id) != Some(&serde_json::to_value(outcome)?) {
            bail!("Conflict branch requires attempt outcomes already present identically in the target");
        }
    }
    let replay = restored_comment(&tx, &staging, source, &live, boundary, local_roots)?;
    let mut new_ids = HashSet::new();
    for event in staging
        .events
        .iter()
        .filter(|event| event.origin_event_sequence >= boundary)
        .filter(|_| replay.is_none())
    {
        let id = event
            .issue_id
            .as_deref()
            .ok_or_else(|| anyhow!("Conflict branch contains an unsupported workspace event"))?;
        if event.kind == "created" {
            if !new_ids.insert(id.to_owned()) {
                bail!("Conflict branch repeats an issue creation");
            }
        } else if !new_ids.contains(id)
            || !matches!(
                event.kind.as_str(),
                "updated" | "label_added" | "label_removed"
            )
        {
            bail!(
                "Conflict branch edits an existing issue or uses an unsupported event kind \
                 ({}) - the same issue mutated on both sides follows the divergent-branch \
                 rules and is refused rather than silently dropped",
                event.kind
            );
        }
    }
    for issue in &staging.issues {
        let exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM issues WHERE id = ?1)",
            [&issue.id],
            |row| row.get(0),
        )?;
        if exists == new_ids.contains(&issue.id) {
            bail!(
                "Conflict branch issue identity conflict or missing shared issue: {}",
                issue.id
            );
        }
        if exists {
            report.existing_issues_preserved += 1;
        }
    }
    staging.issues.retain(|issue| new_ids.contains(&issue.id));
    staging.labels.retain(|(id, _)| new_ids.contains(id));
    staging
        .dependencies
        .retain(|edge| new_ids.contains(&edge.blocked));
    staging
        .events
        .retain(|event| event.origin_event_sequence >= boundary);
    for event in &mut staging.events {
        let mut origin = serde_json::json!({
            "origin_store_uuid": event.origin_store_uuid,
            "origin_event_sequence": event.origin_event_sequence,
        });
        if replay.is_some() {
            origin["source_root_sha256"] = serde_json::json!(pointer.active_root.sha256);
            origin["source_content_sha256"] = serde_json::json!(staging.input_hash);
            origin["source_event_sha256"] =
                serde_json::json!(format!("{:x}", Sha256::digest(serde_json::to_vec(event)?)));
        }
        if event
            .extensions
            .insert(EVENT_ORIGIN_EXTENSION.to_owned(), origin)
            .is_some()
        {
            bail!("Conflict branch event already uses the reserved provenance extension");
        }
        event.origin_store_uuid = branch_origin.clone();
        event.origin_event_sequence = event.origin_event_sequence - boundary + 1;
    }
    validate_event_prefix(&tx, &staging)?;
    staging.issue_count = staging.issues.len();
    staging.event_count = staging.events.len();
    report.issues_inserted = import_issues(&tx, &staging)?;
    import_dependencies(&tx, &staging)?;
    import_labels(&tx, &staging)?;
    if let Some((issue, source_receipt)) = &replay {
        import_comments(&tx, issue)?;
        // Preserve the source receipt under this merge's proof. Its local
        // summary sequence names an event in the original branch, not ours.
        staging
            .receipts
            .retain(|receipt| receipt.receipt_id != source_receipt.receipt_id);
    }
    import_events(&tx, &staging)?;
    import_receipts(&tx, &staging)?;
    reject_live_tombstoned_findings(&tx)?;
    report.events_imported = staging.events.len();
    let mut proof = serde_json::to_value(&report)?;
    proof["source_checkpoint_root_sha256"] = serde_json::json!(pointer.active_root.sha256);
    if let Some((_, source_receipt)) = replay {
        proof["source_restore_receipt"] = serde_json::to_value(source_receipt)?;
    }
    let sequence = create_merge_summary(&tx, &staging, actor)?;
    let receipt = create_merge_receipt(&tx, &staging, actor, sequence)?;
    let extensions = serde_json::json!({ RECEIPT_EXTENSION: proof });
    tx.execute(
        "UPDATE provenance_receipts SET receipt_id = ?1, extensions_json = ?2 WHERE receipt_id = ?3",
        params![receipt_id, extensions.to_string(), receipt.receipt_id],
    )?;
    // Receipt IDs participate in the native receipt hash recipe.
    let mut hasher = Sha256::new();
    for field in [
        &receipt_id,
        &receipt.kind,
        &receipt.source_root_sha256,
        &receipt.actor,
        &receipt.created_at,
        &receipt.result,
    ] {
        hasher.update(field);
    }
    tx.execute(
        "UPDATE provenance_receipts SET receipt_sha256 = ?1 WHERE receipt_id = ?2",
        params![format!("{:x}", hasher.finalize()), receipt_id],
    )?;
    tx.execute(
        "UPDATE events SET detail = ?1 WHERE sequence = ?2",
        params![extensions.to_string(), sequence],
    )?;
    crate::service::secret_boundary::quarantine_recovery_with_retained(
        &tx,
        retained.iter().copied(),
    )?;
    if dry_run {
        tx.rollback()?;
    } else {
        tx.commit()?;
    }
    Ok(report)
}
